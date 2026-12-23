use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use assert_matches::assert_matches;
use futures::StreamExt;
use miden_client::account::component::{AccountComponent, AccountComponentMetadata};
use miden_client::account::standards::auth::{Approver, AuthSingleSig};
use miden_client::account::standards::wallets::BasicWallet;
use miden_client::account::{
    Account,
    AccountBuilder,
    AccountBuilderSchemaCommitmentExt,
    AccountId,
    AccountType,
    StorageMap,
    StorageMapKey,
    StorageSlot,
    StorageSlotName,
};
use miden_client::assembly::CodeBuilder;
use miden_client::asset::{Asset, AssetAmount, FungibleAsset};
use miden_client::auth::{AuthSchemeId, AuthSecretKey, ECDSA_K256_KECCAK_SCHEME_ID};
use miden_client::builder::ClientBuilder;
use miden_client::keystore::FilesystemKeyStore;
use miden_client::note::{BlockNumber, NoteFile, NoteSyncHint, NoteTag, NoteType};
use miden_client::rpc::domain::account::{
    AccountFetch,
    AccountStorageRequirements,
    GetAccountRequest,
    StorageMapEntries,
    StorageMapFetch,
    VaultFetch,
};
use miden_client::rpc::domain::sync::SyncTarget;
use miden_client::rpc::node::{SyncAccountStorageMapsError, SyncAccountVaultError};
use miden_client::rpc::{
    AddTransactionError,
    EndpointError,
    GrpcClient,
    GrpcError,
    NodeRpcClient,
    RpcError,
};
use miden_client::store::{
    InputNoteRecord,
    InputNoteState,
    NoteFilter,
    OutputNoteState,
    TransactionFilter,
};
use miden_client::testing::account_id::AccountIdBuilder;
use miden_client::testing::common::*;
use miden_client::transaction::{
    DiscardCause,
    PaymentNoteDescription,
    TransactionRequest,
    TransactionRequestBuilder,
    TransactionStatus,
};
use miden_client::{ClientError, Felt, Word};
use miden_client_grpc::v2;
use miden_client_sqlite_store::SqliteStore;
use rand::Rng;
use tracing::info;

use crate::{ClientConfig, create_test_auth_path};

pub async fn test_client_builder_initializes_client_with_endpoint(
    client_config: ClientConfig,
) -> Result<()> {
    let store = SqliteStore::new(create_test_store_path()).await?;
    let mut client = ClientBuilder::<FilesystemKeyStore>::new()
        .grpc_client(&client_config.rpc_endpoint, Some(10_000))
        .filesystem_keystore(create_test_auth_path())?
        .store(Arc::new(store))
        .build()
        .await?;

    let sync_summary = client.sync_state().await?;

    assert!(sync_summary.block_num.as_u32() > 0);
    Ok(())
}

pub async fn test_multiple_tx_on_same_block(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await?;
    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // First Mint necessary token
    let tx_id = client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client.wait_for_tx(tx_id).await?;

    // Build two P2ID transfer requests of TRANSFER_AMOUNT each.
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    let tx_request_1 = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();
    let tx_request_2 = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let note_id_1 = tx_request_1
        .expected_output_own_notes()
        .pop()
        .expect("tx_request_1 should produce one P2ID note")
        .id();
    let note_id_2 = tx_request_2
        .expected_output_own_notes()
        .pop()
        .expect("tx_request_2 should produce one P2ID note")
        .id();

    info!(from = %from_account_id, to = %to_account_id, "Submitting 2-tx P2ID batch");

    // Submit both requests as a single proven batch via the node's `SubmitProvenBatch` path.
    let mut batch = client.new_transaction_batch();
    client.push_to_batch(&mut batch, from_account_id, tx_request_1).await?;
    client.push_to_batch(&mut batch, from_account_id, tx_request_2).await?;
    let block_num = client.submit_transaction_batch(batch).await?;

    info!(
        submitted_at = block_num.as_u32(),
        "batch submitted; submission_height returned (actual inclusion block may be later)"
    );

    let sender_committed = {
        let mut found: Vec<_> = Vec::new();
        for _ in 0..30 {
            client.wait_for_blocks(1).await?;
            client.sync_state().await?;
            found = client
                .get_transactions(TransactionFilter::All)
                .await?
                .into_iter()
                .filter(|tx| tx.details.account_id == from_account_id)
                .filter(|tx| matches!(tx.status, TransactionStatus::Committed { .. }))
                .collect();
            if found.len() >= 3 {
                break;
            }
        }
        found
    };
    assert!(
        sender_committed.len() >= 3,
        "expected at least 3 committed sender transactions (1 mint + 2 batch), got {}",
        sender_committed.len()
    );

    // Same-block guarantee: the 2 batch txs must share a committed block_number.
    let mut per_block: std::collections::BTreeMap<_, usize> = std::collections::BTreeMap::new();
    for tx in &sender_committed {
        if let TransactionStatus::Committed { block_number, .. } = tx.status {
            *per_block.entry(block_number).or_insert(0) += 1;
        }
    }
    assert!(
        per_block.values().any(|&count| count >= 2),
        "expected 2 batch txs to share a committed block_number, got per-block counts: {per_block:?}"
    );

    // Both P2ID output notes must be persisted as CommittedFull after apply.
    let note_1 = client.get_output_note(note_id_1).await?.expect("note 1 missing");
    let note_2 = client.get_output_note(note_id_2).await?.expect("note 2 missing");
    assert!(matches!(note_1.state(), OutputNoteState::CommittedFull { .. }));
    assert!(matches!(note_2.state(), OutputNoteState::CommittedFull { .. }));

    let sender_balance = client
        .account_reader(from_account_id)
        .get_balance(faucet_account_id)
        .await
        .context("failed to find sender account after transactions")?;
    assert_eq!(sender_balance, AssetAmount::new(MINT_AMOUNT - (TRANSFER_AMOUNT * 2)).unwrap());
    Ok(())
}

pub async fn test_import_expected_notes(client_config: ClientConfig) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;
    let (first_basic_account, faucet_account) =
        client_1.setup_wallet_and_faucet(AccountType::Private).await?;

    let mut client_2 = client_config.into_client().await?;
    let client_2_account = client_2.insert_wallet(AccountType::Private).await?;

    let tx_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet_account.id(), MINT_AMOUNT).unwrap(),
            client_2_account.id(),
            NoteType::Public,
            client_2.rng(),
        )
        .unwrap();
    let note: InputNoteRecord =
        tx_request.expected_output_own_notes().pop().unwrap().clone().into();
    client_2.sync_state().await.unwrap();

    // Importing a public note before it's committed onchain should fail
    assert_eq!(
        client_2
            .import_notes(&[NoteFile::NoteId(note.id().unwrap())])
            .await
            .unwrap_err()
            .to_string(),
        "note import error: No notes fetched from node".to_string()
    );
    client_1.execute_tx_and_sync(faucet_account.id(), tx_request).await?;

    // Use client 1 to wait until a couple of blocks have passed
    client_1.wait_for_blocks(3).await?;

    let new_sync_data = client_2.sync_state().await.unwrap();

    client_2.add_note_tag(note.metadata().unwrap().tag()).await.unwrap();
    client_2
        .import_notes(&[NoteFile::NoteId(note.clone().id().unwrap())])
        .await
        .unwrap();
    client_2.sync_state().await.unwrap();
    let input_note = client_2.get_input_note(note.id().unwrap()).await?.unwrap();
    // If imported after execution and syncing then the inclusion proof should be Some
    assert!(input_note.inclusion_proof().is_some(), "Expected inclusion proof to be present");

    assert!(
        new_sync_data.block_num > input_note.inclusion_proof().unwrap().location().block_num() + 1
    );

    // If client 2 successfully consumes the note, we confirm we have MMR and block header data
    client_2
        .consume_notes_and_wait(client_2_account.id(), &[input_note.try_into().unwrap()])
        .await?;

    let tx_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet_account.id(), MINT_AMOUNT).unwrap(),
            first_basic_account.id(),
            NoteType::Private,
            client_2.rng(),
        )
        .unwrap();
    let note: InputNoteRecord =
        tx_request.expected_output_own_notes().pop().unwrap().clone().into();

    // Import the node before it's committed onchain works if we have full `NoteDetails`
    client_2.add_note_tag(note.metadata().unwrap().tag()).await.unwrap();
    client_2
        .import_notes(&[NoteFile::ExpectedNote {
            details: note.clone().into(),
            sync_hint: NoteSyncHint::new(
                client_1.get_sync_height().await.unwrap(),
                note.metadata().unwrap().tag(),
            ),
        }])
        .await
        .unwrap();
    // Look up by details commitment: an `Expected` note has no metadata yet, so its `note_id` is
    // unset and it cannot be resolved via `get_input_note`.
    let input_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![note.details_commitment()]))
        .await?
        .pop()
        .unwrap();

    // If imported before execution, the note should be imported in `Expected` state
    assert!(matches!(input_note.state(), InputNoteState::Expected { .. }));

    client_1.execute_tx_and_sync(faucet_account.id(), tx_request).await?;
    client_2.sync_state().await.unwrap();

    // After sync, the imported note should have inclusion proof even if it's not relevant for its
    // accounts.
    let input_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![note.details_commitment()]))
        .await?
        .pop()
        .unwrap();
    assert!(input_note.inclusion_proof().is_some(), "Expected inclusion proof to be present");

    // If inclusion proof is invalid this should panic
    client_1
        .consume_notes_and_wait(first_basic_account.id(), &[input_note.try_into().unwrap()])
        .await?;
    Ok(())
}

pub async fn test_import_expected_note_uncommitted(client_config: ClientConfig) -> Result<()> {
    // No account transacts, so neither needs funds.
    let mut client_1 = client_config.clone().into_client().await?;
    let (faucet_account, _) = client_1
        .insert_account(AccountSetup::faucet(AccountType::Private).unfunded())
        .await?;

    let mut client_2 = client_config.clone().into_client().await?;
    let (client_2_account, _) = client_2
        .insert_account(AccountSetup::wallet(AccountType::Private).unfunded())
        .await?;

    let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
        FungibleAsset::new(faucet_account.id(), MINT_AMOUNT).unwrap(),
        client_2_account.id(),
        NoteType::Public,
        client_1.rng(),
    )?;

    let note: InputNoteRecord =
        tx_request.expected_output_own_notes().pop().unwrap().clone().into();
    client_2.sync_state().await.unwrap();

    // If the verification is requested before execution then the import should fail
    let imported_commitment = client_2
        .import_notes(&[NoteFile::ExpectedNote {
            details: note.clone().into(),
            sync_hint: NoteSyncHint::new(0.into(), note.metadata().unwrap().tag()),
        }])
        .await?[0];

    let imported_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![imported_commitment]))
        .await?
        .pop()
        .unwrap();

    assert!(matches!(imported_note.state(), InputNoteState::Expected { .. }));
    Ok(())
}

pub async fn test_import_expected_notes_from_the_past_as_committed(
    client_config: ClientConfig,
) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;
    let faucet_account = client_1.insert_faucet(AccountType::Private).await?;
    // The wallet only receives a note, so it needs no funds.
    let (first_basic_account, _) = client_1
        .insert_account(AccountSetup::wallet(AccountType::Private).unfunded())
        .await?;

    let mut client_2 = client_config.clone().into_client().await?;

    let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
        FungibleAsset::new(faucet_account.id(), MINT_AMOUNT).unwrap(),
        first_basic_account.id(),
        NoteType::Public,
        client_1.rng(),
    )?;
    let note: InputNoteRecord =
        tx_request.expected_output_own_notes().pop().unwrap().clone().into();

    let block_height_before = client_1.get_sync_height().await.unwrap();

    client_1.execute_tx_and_sync(faucet_account.id(), tx_request).await?;

    // importing the note before client_2 is synced will result in a note with `Expected` state
    let commitment = client_2
        .import_notes(&[NoteFile::ExpectedNote {
            details: note.clone().into(),
            sync_hint: NoteSyncHint::new(block_height_before, note.metadata().unwrap().tag()),
        }])
        .await?[0];

    let imported_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![commitment]))
        .await?
        .pop()
        .unwrap();

    assert!(matches!(imported_note.state(), InputNoteState::Expected { .. }));

    client_2.sync_state().await.unwrap();

    // Note already imported
    assert!(
        client_2
            .import_notes(&[NoteFile::ExpectedNote {
                details: note.clone().into(),
                sync_hint: NoteSyncHint::new(block_height_before, note.metadata().unwrap().tag()),
            }])
            .await?
            .is_empty()
    );

    let imported_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![commitment]))
        .await?
        .pop()
        .unwrap();

    // Get the note status in client 1
    let client_1_note = client_1
        .get_input_notes(NoteFilter::DetailsCommitments(vec![commitment]))
        .await?
        .pop()
        .unwrap();

    assert_eq!(imported_note.state(), client_1_note.state());
    assert!(matches!(imported_note.state(), InputNoteState::Committed { .. }));
    Ok(())
}

pub async fn test_get_account_update(client_config: ClientConfig) -> Result<()> {
    // Create a client with both public and private accounts.
    let mut client = client_config.clone().into_client().await?;

    let (basic_wallet_1, faucet_account) =
        client.setup_wallet_and_faucet(AccountType::Private).await?;

    let basic_wallet_2 = client.insert_wallet(AccountType::Public).await?;

    // Mint and consume notes with both accounts so they are included in the node.
    let tx_id_1 = client
        .mint_and_consume(basic_wallet_1.id(), faucet_account.id(), NoteType::Private)
        .await?;
    client.wait_for_tx(tx_id_1).await?;
    let tx_id_2 = client
        .mint_and_consume(basic_wallet_2.id(), faucet_account.id(), NoteType::Private)
        .await?;
    client.wait_for_tx(tx_id_2).await?;

    // Request updates from node for both accounts. The request should not fail and both types of
    // [`AccountDetails`] should be received.
    // TODO: should we expose the `get_account_update` endpoint from the Client?
    let rpc_api = client.test_rpc_api();
    let details1 = rpc_api.get_account_details(basic_wallet_1.id()).await.unwrap();
    let details2 = rpc_api.get_account_details(basic_wallet_2.id()).await.unwrap();

    assert!(details1.is_none());
    assert_matches!(details2, Some(account) if {
        account.vault().assets().any(|asset| matches!(
            asset.as_fungible(),
            Some(fa)
                if fa.faucet_id() == faucet_account.id() && fa.amount().as_u64() == MINT_AMOUNT
        ))
    });
    Ok(())
}

pub async fn test_sync_detail_values(client_config: ClientConfig) -> Result<()> {
    let mut client1 = client_config.clone().into_client().await?;
    let mut client2 = client_config.clone().into_client().await?;

    let (first_regular_account, faucet_account_header) =
        client1.setup_wallet_and_faucet(AccountType::Private).await?;

    let second_regular_account = client2.insert_wallet(AccountType::Private).await?;

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Settled before the syncs below are measured. The test asserts on exactly what each sync
    // reports, and a funding source that hands out public notes would otherwise have this account's
    // own funding note arrive in one of them.
    client2.deploy_account(to_account_id).await?;

    // First Mint necessary token
    let tx_id = client1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client1.wait_for_tx(tx_id).await?;

    // Second client sync shouldn't have any new changes
    let new_details = client2.sync_state().await.unwrap();
    assert!(new_details.is_empty());

    // Do a transfer with recall from first account to second account
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    let tx_request = TransactionRequestBuilder::new().build_pay_to_id(
        PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
            .with_reclaim_height(new_details.block_num + 5),
        NoteType::Public,
        client1.rng(),
    )?;
    let note = tx_request.expected_output_own_notes().pop().unwrap();
    client1.execute_tx_and_sync(from_account_id, tx_request).await?;

    // Second client sync should have new note
    let new_details = client2.sync_state().await.unwrap();
    assert_eq!(new_details.new_public_notes.len(), 1);
    assert_eq!(new_details.committed_notes.len(), 0);
    assert_eq!(new_details.consumed_notes.len(), 0);
    assert_eq!(new_details.updated_accounts.len(), 0);

    // Consume the note with the second account
    let tx_request = TransactionRequestBuilder::new().build_consume_notes(vec![note]).unwrap();
    client2.execute_tx_and_sync(to_account_id, tx_request).await?;

    // First client sync should have a new nullifier as the note was consumed
    let new_details = client1.sync_state().await.unwrap();
    assert_eq!(new_details.committed_notes.len(), 0);
    assert_eq!(new_details.consumed_notes.len(), 1);
    Ok(())
}

/// Verifies the client chunks for an over-the-limit `sync_notes` request
pub async fn test_sync_notes_chunks_when_exceeding_limits(
    client_config: ClientConfig,
) -> Result<()> {
    let rpc_endpoint = client_config.rpc_endpoint.clone();
    let rpc_timeout = client_config.rpc_timeout_ms;
    let mut client = client_config.into_client().await?;

    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Private).await?;

    let fungible_asset = FungibleAsset::new(faucet.id(), MINT_AMOUNT)?;
    let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
        fungible_asset,
        wallet.id(),
        NoteType::Public,
        client.rng(),
    )?;
    let minted_note = tx_request.expected_output_own_notes().pop().unwrap();
    client.execute_tx_and_sync(faucet.id(), tx_request).await?;

    let real_tag = minted_note.metadata().tag();

    let grpc = GrpcClient::new(&rpc_endpoint, rpc_timeout);
    let limits = grpc.get_rpc_limits().await?;
    let sync_height = client.get_sync_height().await?;

    let mut tags: BTreeSet<NoteTag> = (0..limits.note_tags_limit).map(NoteTag::new).collect();
    tags.insert(real_tag);
    let blocks = grpc.sync_notes(BlockNumber::from(0u32), sync_height, &tags).await?;
    assert!(tags.len() as u32 > limits.note_tags_limit);
    assert!(
        blocks.iter().any(|b| b.notes.contains_key(&minted_note.id())),
        "expected the minted note in the sync_notes response",
    );

    Ok(())
}

/// Verifies that a block subscription yields blocks from the requested block and stays open for
/// longer than the request timeout of the client.
pub async fn test_subscribe_blocks_streams_past_the_request_timeout(
    client_config: ClientConfig,
) -> Result<()> {
    const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
    let timeout_ms = u64::try_from(REQUEST_TIMEOUT.as_millis())?;
    let grpc = GrpcClient::new(&client_config.rpc_endpoint, timeout_ms);

    // The genesis block of the test node exceeds the default response size limit of the client.
    let block_from = BlockNumber::GENESIS.child();
    let mut blocks = grpc.subscribe_blocks(block_from).await?;
    let opened_at = Instant::now();
    let mut next_block_num = block_from;
    // The loop ends only with a block that arrives after the request timeout.
    while opened_at.elapsed() <= REQUEST_TIMEOUT {
        let item = tokio::time::timeout(Duration::from_secs(60), blocks.next())
            .await
            .context("no block arrived in time")?
            .context("the subscription ended")??;

        assert_eq!(item.block.header().block_num(), next_block_num);
        next_block_num = next_block_num.child();
    }

    Ok(())
}

/// Verifies that a proof subscription yields the proof of the requested block and that it matches
/// `get_block_by_number`.
pub async fn test_subscribe_proofs(client_config: ClientConfig) -> Result<()> {
    let grpc = GrpcClient::new(&client_config.rpc_endpoint, client_config.rpc_timeout_ms);

    let block_from = BlockNumber::GENESIS.child();
    let mut proofs = grpc.subscribe_proofs(block_from).await?;
    let item = tokio::time::timeout(Duration::from_secs(60), proofs.next())
        .await
        .context("no proof arrived in time")?
        .context("the subscription ended")??;

    assert_eq!(item.block_num, block_from);
    assert!(item.proven_chain_tip >= block_from);

    let (_, expected_proof) = grpc.get_block_by_number(block_from, true).await?;
    assert_eq!(Some(item.proof), expected_proof);

    Ok(())
}

/// Verifies that the `miden.node.v2` API syncs the chain MMR up to an explicit block, rejects a
/// block above the chain tip, and agrees with the `miden.node.v1` API on the shared endpoints.
pub async fn test_node_v2_api_syncs_chain_mmr_to_an_explicit_block(
    client_config: ClientConfig,
) -> Result<()> {
    let grpc = GrpcClient::new(&client_config.rpc_endpoint, client_config.rpc_timeout_ms);

    let status = grpc.call(v2::Status).await?;
    let chain_tip = BlockNumber::from(status.chain_tip);
    // A block below the chain tip shows that the node does not select the block.
    let target = chain_tip.parent().unwrap_or(chain_tip);

    let sync = |current_block_height, target_block_num| {
        grpc.call(v2::SyncChainMmr {
            current_block_height,
            upper_bound: SyncTarget::CommittedChainTip,
            target_block_num,
        })
    };

    // A validator change can end a checkpoint before the target.
    let mut current = BlockNumber::GENESIS;
    let info = loop {
        let response = sync(current, Some(target)).await?;
        assert!(response.chain_tip >= target);
        let info = response.checkpoint;
        assert_eq!(info.block_from, current);
        if current == BlockNumber::GENESIS {
            assert!(info.protocol_config.is_some());
        }
        if info.block_to == target {
            break info;
        }
        assert!(current < info.block_to && info.block_to < target);
        current = info.block_to;
    };

    let (expected_header, _) = grpc.get_block_header_by_number(Some(target), false).await?;
    assert_eq!(info.block_header.commitment(), expected_header.commitment());
    let header = grpc
        .call(v2::GetBlockHeaderByNumber {
            block_num: Some(target),
            include_mmr_proof: true,
            include_protocol_config: false,
        })
        .await?;
    assert_eq!(header.block_header.commitment(), expected_header.commitment());
    assert!(header.mmr_proof.is_some());

    let (block, _) = grpc
        .call(v2::GetBlockByNumber { block_num: target, include_proof: false })
        .await?;
    assert_eq!(block.header().commitment(), expected_header.commitment());

    let mut block_stream = grpc.subscribe(v2::BlockSubscription::new(target)).await?;
    let first_block = block_stream
        .next()
        .await
        .context("block subscription stream ended before returning the target block")??;
    assert_eq!(first_block.block.header().commitment(), expected_header.commitment());

    let response = sync(BlockNumber::GENESIS, None).await?;
    assert!(response.chain_tip >= chain_tip);
    assert!(response.checkpoint.block_to <= response.chain_tip);

    let above_tip = BlockNumber::from(response.chain_tip.as_u32() + 1_000_000);
    assert_matches!(
        sync(BlockNumber::GENESIS, Some(above_tip)).await.map(|_| ()),
        Err(RpcError::RequestError { error_kind: GrpcError::OutOfRange, .. })
    );

    let rpc_limits = grpc.get_rpc_limits().await?;
    let limits = grpc.call(v2::GetLimits).await?;
    assert_eq!(limits.note_ids_limit, rpc_limits.note_ids_limit);
    assert_eq!(limits.note_tags_limit, rpc_limits.note_tags_limit);
    assert_eq!(limits.nullifiers_limit, rpc_limits.nullifiers_limit);
    assert_eq!(limits.account_ids_limit, rpc_limits.account_ids_limit);
    assert!(limits.transaction_ids_limit > 0);
    assert!(limits.procedure_roots_limit > 0);

    Ok(())
}

/// Verifies the `miden.node.v2` streaming sync endpoints and transaction lookup against a live
/// node.
pub async fn test_node_v2_streaming_sync_and_transaction_lookup(
    client_config: ClientConfig,
) -> Result<()> {
    let rpc_endpoint = client_config.rpc_endpoint.clone();
    let rpc_timeout = client_config.rpc_timeout_ms;
    let mut client = client_config.into_client().await?;

    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Public).await?;
    let start_height = client.get_sync_height().await?;

    let (mint_tx_id, note) = client.mint_note(wallet.id(), faucet.id(), NoteType::Public).await?;
    client.wait_for_tx(mint_tx_id).await?;
    client.consume_notes_and_wait(wallet.id(), std::slice::from_ref(&note)).await?;

    let end_height = client.get_sync_height().await?;
    let range = v2::SyncRange::new(Some(start_height), end_height);
    let grpc = GrpcClient::new(&rpc_endpoint, rpc_timeout);

    // Fetch the minted note by ID over v2.
    let fetched_notes = grpc.call(v2::GetNotesById { note_ids: &[note.id()] }).await?;
    assert!(
        fetched_notes.iter().any(|fetched| fetched.id() == note.id()),
        "expected v2::GetNotesById to return the minted note"
    );

    // Stream matching notes and verify block framing precedes the note.
    let mut note_stream = grpc
        .subscribe(v2::SyncNotes::new(range, BTreeSet::from([note.metadata().tag()])))
        .await?;
    let mut saw_block = false;
    let mut saw_note = false;
    while let Some(item) = note_stream.next().await {
        match item? {
            v2::SyncNotesItem::Block(_) => saw_block = true,
            v2::SyncNotesItem::Note(record) if *record.note.note_id() == note.id() => {
                saw_note = true;
            },
            v2::SyncNotesItem::Note(_) => {},
        }
    }
    assert!(
        saw_block && saw_note,
        "expected v2::SyncNotes to emit the minted note and its block"
    );

    // Stream nullifiers and verify the consumed note's nullifier appears.
    let mut nullifier_stream = grpc
        .subscribe(v2::SyncNullifiers::new(range, vec![note.nullifier().prefix()]))
        .await?;
    let mut saw_nullifier = false;
    while let Some(update) = nullifier_stream.next().await {
        if update?.nullifier == note.nullifier() {
            saw_nullifier = true;
        }
    }
    assert!(saw_nullifier, "expected v2::SyncNullifiers to emit the consumed nullifier");

    // Stream account transactions and verify both the faucet mint and wallet consume appear.
    let mut tx_stream = grpc
        .subscribe(v2::SyncTransactions::new(range, vec![faucet.id(), wallet.id()]))
        .await?;
    let mut tx_records = Vec::new();
    while let Some(record) = tx_stream.next().await {
        tx_records.push(record?);
    }
    assert!(
        tx_records.iter().any(|record| record.transaction_header.id() == mint_tx_id),
        "expected v2::SyncTransactions to include the mint transaction"
    );
    assert!(
        tx_records
            .iter()
            .any(|record| record.transaction_header.account_id() == wallet.id()),
        "expected v2::SyncTransactions to include the wallet consume transaction"
    );

    // Look up the mint transaction by ID at the target block.
    let mut lookup_stream = grpc
        .subscribe(v2::GetTransactionsById::new(end_height, vec![mint_tx_id]))
        .await?;
    let mut looked_up = Vec::new();
    while let Some(record) = lookup_stream.next().await {
        looked_up.push(record?);
    }
    assert_eq!(looked_up.len(), 1);
    assert_eq!(looked_up[0].transaction_header.id(), mint_tx_id);

    // Stream public account vault updates and verify the minted fungible asset appears.
    let expected_asset = Asset::from(FungibleAsset::new(faucet.id(), MINT_AMOUNT)?);
    let mut vault_stream = grpc.subscribe(v2::SyncAccountVault::new(range, wallet.id())).await?;
    let mut saw_asset = false;
    while let Some(update) = vault_stream.next().await {
        if update?.asset == Some(expected_asset) {
            saw_asset = true;
        }
    }
    assert!(saw_asset, "expected v2::SyncAccountVault to include the minted asset");

    // Stream public account storage-map updates to completion.
    let mut map_stream =
        grpc.subscribe(v2::SyncAccountStorageMaps::new(range, wallet.id())).await?;
    while let Some(update) = map_stream.next().await {
        update?;
    }

    // Reject private accounts with the typed v2 AccountNotPublic error.
    let private_account = AccountIdBuilder::new()
        .account_type(AccountType::Private)
        .build_with_rng(client.rng());
    assert_matches!(
        grpc.subscribe(v2::SyncAccountVault::new(range, private_account))
            .await
            .map(|_| ()),
        Err(RpcError::RequestError {
            endpoint_error: Some(EndpointError::SyncAccountVault(
                SyncAccountVaultError::AccountNotPublic
            )),
            ..
        })
    );
    assert_matches!(
        grpc.subscribe(v2::SyncAccountStorageMaps::new(range, private_account))
            .await
            .map(|_| ()),
        Err(RpcError::RequestError {
            endpoint_error: Some(EndpointError::SyncStorageMaps(
                SyncAccountStorageMapsError::AccountNotPublic
            )),
            ..
        })
    );

    Ok(())
}

/// Verifies the client chunks for an over-the-limit `sync_transactions` request
pub async fn test_sync_transactions_chunks_when_exceeding_limits(
    client_config: ClientConfig,
) -> Result<()> {
    let rpc_endpoint = client_config.rpc_endpoint.clone();
    let rpc_timeout = client_config.rpc_timeout_ms;
    let mut client = client_config.into_client().await?;

    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Private).await?;

    // A mint cannot double as the account's deploy.
    client.deploy_account(faucet.id()).await?;

    let fungible_asset = FungibleAsset::new(faucet.id(), MINT_AMOUNT)?;
    let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
        fungible_asset,
        wallet.id(),
        NoteType::Public,
        client.rng(),
    )?;
    let tx_id = client.submit_new_transaction(faucet.id(), tx_request).await?;
    client.wait_for_tx(tx_id).await?;

    let grpc = GrpcClient::new(&rpc_endpoint, rpc_timeout);
    let limits = grpc.get_rpc_limits().await?;
    let sync_height = client.get_sync_height().await?;

    let rng = client.rng();
    let mut account_ids: Vec<AccountId> = (0..limits.account_ids_limit)
        .map(|_| AccountIdBuilder::new().build_with_rng(rng))
        .collect();
    account_ids.push(faucet.id());
    let txs = grpc
        .sync_transactions(BlockNumber::from(0u32), sync_height, account_ids.clone())
        .await?;
    assert!(account_ids.len() as u32 > limits.account_ids_limit);
    assert!(
        txs.iter().any(|t| t.transaction_header.id() == tx_id),
        "expected the executed transaction in the sync_transactions response",
    );

    Ok(())
}

/// This test runs 3 mint transactions that get included in different blocks so that once we sync we
/// can check that each transaction gets marked as committed in the corresponding block. It then
/// prunes the account history of the faucet and checks that the current state does not change.
pub async fn test_multiple_transactions_can_be_committed_in_different_blocks_without_sync(
    client_config: ClientConfig,
) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let faucet_account_header = client.insert_faucet(AccountType::Private).await?;
    // The wallet only receives notes, so it needs no funds.
    let (first_regular_account, _) = client
        .insert_account(AccountSetup::wallet(AccountType::Private).unfunded())
        .await?;

    let from_account_id = first_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Mint first note
    let (first_note_id, first_note_tx_id) = {
        // Create a Mint Tx for 1000 units of our fungible asset
        let fungible_asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT).unwrap();

        info!(faucet_id = %faucet_account_id, target = %from_account_id, "Minting first asset");
        let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
            fungible_asset,
            from_account_id,
            NoteType::Private,
            client.rng(),
        )?;

        info!("Executing first mint transaction");
        let transaction_id =
            client.submit_new_transaction(faucet_account_id, tx_request.clone()).await?;
        let note_id = tx_request.expected_output_own_notes().pop().unwrap().id();

        (note_id, transaction_id)
    };

    // Mint second note
    let (second_note_id, second_note_tx_id) = {
        // Create a Mint Tx for 1000 units of our fungible asset
        let fungible_asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT).unwrap();

        info!(faucet_id = %faucet_account_id, target = %from_account_id, "Minting second asset");
        let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
            fungible_asset,
            from_account_id,
            NoteType::Private,
            client.rng(),
        )?;

        info!("Executing second mint transaction");
        let transaction_result =
            client.execute_transaction(faucet_account_id, tx_request.clone()).await.unwrap();
        let transaction_id = transaction_result.id();

        info!(tx_id = %transaction_id, "Sending second transaction to node");
        // May need a few attempts until it gets included
        let note_id = tx_request.expected_output_own_notes().pop().unwrap().id();
        while client
            .test_rpc_api()
            .get_notes_by_id(&[first_note_id])
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let proven_transaction = client.prove_transaction(&transaction_result).await.unwrap();
        let submission_height = client
            .submit_proven_transaction(proven_transaction, &transaction_result)
            .await
            .unwrap();
        client.apply_transaction(&transaction_result, submission_height).await.unwrap();

        (note_id, transaction_id)
    };

    // Mint third note
    let (third_note_id, third_note_tx_id) = {
        // Create a Mint Tx for 1000 units of our fungible asset
        let fungible_asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT).unwrap();

        info!(faucet_id = %faucet_account_id, target = %from_account_id, "Minting third asset");
        let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
            fungible_asset,
            from_account_id,
            NoteType::Private,
            client.rng(),
        )?;

        info!("Executing third mint transaction");
        let transaction_result =
            client.execute_transaction(faucet_account_id, tx_request.clone()).await.unwrap();
        let transaction_id = transaction_result.id();

        info!(tx_id = %transaction_id, "Sending third transaction to node");
        // May need a few attempts until it gets included
        let note_id = tx_request.expected_output_own_notes().pop().unwrap().id();
        while client
            .test_rpc_api()
            .get_notes_by_id(&[second_note_id])
            .await
            .unwrap()
            .is_empty()
        {
            tokio::time::sleep(Duration::from_millis(500)).await;
        }
        let proven_transaction = client.prove_transaction(&transaction_result).await.unwrap();
        let submission_height = client
            .submit_proven_transaction(proven_transaction, &transaction_result)
            .await
            .unwrap();
        client.apply_transaction(&transaction_result, submission_height).await.unwrap();

        (note_id, transaction_id)
    };

    // Wait until the note gets committed in the node (without syncing)
    while client
        .test_rpc_api()
        .get_notes_by_id(&[third_note_id])
        .await
        .unwrap()
        .is_empty()
    {
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    client.sync_state().await.unwrap();

    let all_transactions = client.get_transactions(TransactionFilter::All).await.unwrap();
    let first_tx = all_transactions.iter().find(|tx| tx.id == first_note_tx_id).unwrap();
    let second_tx = all_transactions.iter().find(|tx| tx.id == second_note_tx_id).unwrap();
    let third_tx = all_transactions.iter().find(|tx| tx.id == third_note_tx_id).unwrap();

    match (first_tx.status.clone(), second_tx.status.clone(), third_tx.status.clone()) {
        (
            TransactionStatus::Committed { block_number: first_tx_commit_height, .. },
            TransactionStatus::Committed {
                block_number: second_tx_commit_height, ..
            },
            TransactionStatus::Committed { block_number: third_tx_commit_height, .. },
        ) => {
            assert!(first_tx_commit_height < second_tx_commit_height);
            assert!(second_tx_commit_height < third_tx_commit_height);
        },
        _ => {
            panic!("All three TXs should be committed in different blocks")
        },
    }

    // Each mint advanced the faucet nonce, so the store holds older committed states of the faucet.
    // Pruning up to nonce 1 deletes them and leaves the current state unchanged.
    let faucet_before = client.get_account(faucet_account_id).await?.unwrap();
    let deleted = client.prune_account_history(faucet_account_id, Felt::from(1u32)).await?;
    assert!(deleted > 0, "Should have pruned old committed states");

    let faucet_after = client.get_account(faucet_account_id).await?.unwrap();
    assert_eq!(
        faucet_before.to_commitment(),
        faucet_after.to_commitment(),
        "Account state should be identical after pruning"
    );
    assert!(client.get_account(from_account_id).await?.is_some());
    Ok(())
}

/// Test that checks multiple features:
/// - Consuming multiple notes in a single transaction.
/// - Consuming authenticated notes.
/// - Consuming unauthenticated notes.
pub async fn test_consume_multiple_expected_notes(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.clone().into_client().await?;
    let mut unauth_client = client_config.clone().into_client().await?;

    // Setup accounts
    let (target_basic_account_1, faucet_account_header) =
        client.setup_wallet_and_faucet(AccountType::Private).await?;
    let target_basic_account_2 = unauth_client.insert_wallet(AccountType::Private).await?;
    unauth_client.sync_state().await.unwrap();

    let faucet_account_id = faucet_account_header.id();
    let to_account_ids = [target_basic_account_1.id(), target_basic_account_2.id()];

    let fungible_asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();

    // Mint tokens to the accounts
    let mint_tx_request = client.mint_multiple_fungible_asset(
        fungible_asset,
        &[to_account_ids[0], to_account_ids[0], to_account_ids[1], to_account_ids[1]],
        NoteType::Private,
    )?;
    let all_expected_notes = mint_tx_request.expected_output_own_notes();
    client.execute_tx_and_sync(faucet_account_id, mint_tx_request).await?;

    unauth_client.sync_state().await.unwrap();

    // Filter notes by ownership
    let expected_notes = all_expected_notes.into_iter();
    let client_notes: Vec<_> = client.get_input_notes(NoteFilter::All).await.unwrap();
    let client_notes_ids: Vec<_> = client_notes.iter().filter_map(|note| note.id()).collect();

    let (client_owned_notes, unauth_owned_notes): (Vec<_>, Vec<_>) =
        expected_notes.partition(|note| client_notes_ids.contains(&note.id()));

    // Create and execute transactions
    let tx_request_1 = TransactionRequestBuilder::new()
        .input_notes(client_owned_notes.iter().map(|note| (note.clone(), None)))
        .build()?;

    let tx_request_2 = TransactionRequestBuilder::new()
        .input_notes(unauth_owned_notes.iter().map(|note| ((*note).clone(), None)))
        .build()?;

    let tx_id_1 = client.submit_new_transaction(to_account_ids[0], tx_request_1).await.unwrap();
    let tx_id_2 = unauth_client
        .submit_new_transaction(to_account_ids[1], tx_request_2)
        .await
        .unwrap();

    // Ensure notes are processed
    assert!(!client.get_input_notes(NoteFilter::Processing).await.unwrap().is_empty());
    assert!(!unauth_client.get_input_notes(NoteFilter::Processing).await.unwrap().is_empty());

    client.wait_for_tx(tx_id_1).await?;
    unauth_client.wait_for_tx(tx_id_2).await?;

    // Verify no remaining expected notes and all notes are consumed
    assert!(client.get_input_notes(NoteFilter::Expected).await.unwrap().is_empty());
    assert!(unauth_client.get_input_notes(NoteFilter::Expected).await.unwrap().is_empty());

    assert!(
        !client.get_input_notes(NoteFilter::Consumed).await.unwrap().is_empty(),
        "Authenticated notes are consumed"
    );
    assert!(
        !unauth_client.get_input_notes(NoteFilter::Consumed).await.unwrap().is_empty(),
        "Unauthenticated notes are consumed"
    );

    // Validate the final asset amounts in each account
    for (client, account_id) in [(client, to_account_ids[0]), (unauth_client, to_account_ids[1])] {
        client
            .assert_account_has_single_asset(account_id, faucet_account_id, TRANSFER_AMOUNT * 2)
            .await;
    }
    Ok(())
}

/// Submits `tx_request` from `account_id` and returns the client's record of the note it creates.
async fn submit_and_track_output_note(
    client: &mut TestClient,
    account_id: AccountId,
    tx_request: TransactionRequest,
) -> Result<InputNoteRecord> {
    let note_id = tx_request
        .expected_output_own_notes()
        .pop()
        .context("the transaction request creates no output note")?
        .id();

    client.execute_tx_and_sync(account_id, tx_request).await?;

    client
        .get_input_note(note_id)
        .await?
        .with_context(|| format!("note {note_id} is not tracked by the client"))
}

pub async fn test_import_consumed_note_with_proof(client_config: ClientConfig) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;
    let (first_regular_account, faucet_account_header) =
        client_1.setup_wallet_and_faucet(AccountType::Private).await?;

    let mut client_2 = client_config.clone().into_client().await?;
    let client_2_account = client_2.insert_wallet(AccountType::Private).await?;

    let from_account_id = first_regular_account.id();
    let to_account_id = client_2_account.id();
    let faucet_account_id = faucet_account_header.id();

    let tx_id = client_1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client_1.wait_for_tx(tx_id).await?;

    let current_block_num = client_1.get_sync_height().await.unwrap();
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();

    info!(from = %from_account_id, to = %to_account_id, "Running P2IDE transaction");
    let tx_request = TransactionRequestBuilder::new().build_pay_to_id(
        PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
            .with_reclaim_height(current_block_num),
        NoteType::Private,
        client_1.rng(),
    )?;
    let note = submit_and_track_output_note(&mut client_1, from_account_id, tx_request).await?;

    // Consume the note with the sender account

    info!(note_id = %note.id().unwrap(), account_id = %from_account_id, "Consuming note");
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone().try_into().unwrap()])
        .unwrap();
    client_1.execute_tx_and_sync(from_account_id, tx_request).await?;

    // Import the consumed note
    client_2
        .import_notes(&[NoteFile::Committed {
            note: note.clone().try_into().unwrap(),
            proof: note.inclusion_proof().unwrap().clone(),
        }])
        .await?;

    // Look up the consumed note by its details commitment, which is stable across state
    // transitions.
    let consumed_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![note.details_commitment()]))
        .await?
        .pop()
        .unwrap();
    assert!(matches!(consumed_note.state(), InputNoteState::ConsumedExternal { .. }));
    Ok(())
}

pub async fn test_import_consumed_note_with_id(client_config: ClientConfig) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;
    let (first_regular_account, second_regular_account, faucet_account_header) =
        client_1.setup_two_wallets_and_faucet(AccountType::Private).await?;

    let mut client_2 = client_config.clone().into_client().await?;

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    let tx_id = client_1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client_1.wait_for_tx(tx_id).await?;

    let current_block_num = client_1.get_sync_height().await.unwrap();
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();

    info!(from = %from_account_id, to = %to_account_id, "Running P2IDE transaction (public)");
    let tx_request = TransactionRequestBuilder::new().build_pay_to_id(
        PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
            .with_reclaim_height(current_block_num),
        NoteType::Public,
        client_1.rng(),
    )?;
    let note = submit_and_track_output_note(&mut client_1, from_account_id, tx_request).await?;

    // Consume the note with the sender account

    info!(note_id = %note.id().unwrap(), account_id = %from_account_id, "Consuming note");
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone().try_into().unwrap()])
        .unwrap();
    client_1.execute_tx_and_sync(from_account_id, tx_request).await?;
    client_2.sync_state().await.unwrap();

    // Import the consumed note
    client_2.import_notes(&[NoteFile::NoteId(note.id().unwrap())]).await.unwrap();

    // Look up the consumed note by its details commitment, which is stable across state
    // transitions.
    let consumed_note = client_2
        .get_input_notes(NoteFilter::DetailsCommitments(vec![note.details_commitment()]))
        .await?
        .pop()
        .unwrap();
    assert!(matches!(consumed_note.state(), InputNoteState::ConsumedExternal { .. }));
    Ok(())
}

pub async fn test_import_note_with_proof(client_config: ClientConfig) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;
    let (first_regular_account, second_regular_account, faucet_account_header) =
        client_1.setup_two_wallets_and_faucet(AccountType::Private).await?;

    let mut client_2 = client_config.clone().into_client().await?;

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    let tx_id = client_1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client_1.wait_for_tx(tx_id).await?;

    let current_block_num = client_1.get_sync_height().await.unwrap();
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();

    info!(from = %from_account_id, to = %to_account_id, "Running P2IDE transaction (with proof)");
    let tx_request = TransactionRequestBuilder::new().build_pay_to_id(
        PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
            .with_reclaim_height(current_block_num),
        NoteType::Private,
        client_1.rng(),
    )?;
    let note = submit_and_track_output_note(&mut client_1, from_account_id, tx_request).await?;

    // Import the consumed note
    client_2
        .import_notes(&[NoteFile::Committed {
            note: note.clone().try_into().unwrap(),
            proof: note.inclusion_proof().unwrap().clone(),
        }])
        .await?;

    let imported_note = client_2.get_input_note(note.id().unwrap()).await?.unwrap();
    assert!(matches!(imported_note.state(), InputNoteState::Unverified { .. }));

    client_2.sync_state().await.unwrap();
    let imported_note = client_2.get_input_note(note.id().unwrap()).await?.unwrap();
    assert!(matches!(imported_note.state(), InputNoteState::Committed { .. }));
    Ok(())
}

pub async fn test_discarded_transaction(client_config: ClientConfig) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;
    let (first_regular_account, faucet_account_header) =
        client_1.setup_wallet_and_faucet(AccountType::Private).await?;

    let mut client_2 = client_config.clone().into_client().await?;
    let second_regular_account = client_2.insert_wallet(AccountType::Private).await?;

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    let tx_id = client_1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client_1.wait_for_tx(tx_id).await?;

    let current_block_num = client_1.get_sync_height().await.unwrap();
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();

    info!(from = %from_account_id, to = %to_account_id, "Running P2IDE transaction (discarded)");
    let tx_request = TransactionRequestBuilder::new().build_pay_to_id(
        PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
            .with_reclaim_height(current_block_num),
        NoteType::Public,
        client_1.rng(),
    )?;

    let note = submit_and_track_output_note(&mut client_1, from_account_id, tx_request).await?;
    client_2.sync_state().await.unwrap();

    info!(note_id = %note.id().unwrap(), account_id = %from_account_id, "Consuming note (without submitting)");
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone().try_into().unwrap()])
        .unwrap();

    // Consume the note in client 1 but dont submit it to the node
    let transaction_result =
        client_1.execute_transaction(from_account_id, tx_request.clone()).await.unwrap();
    let tx_id = transaction_result.id();

    // Store the account state before applying the transaction
    let account_hash_before_tx =
        client_1.account_reader(from_account_id).commitment().await.unwrap();

    // Apply the transaction
    let submission_height = client_1.get_sync_height().await.unwrap();
    client_1
        .apply_transaction(&transaction_result, submission_height)
        .await
        .unwrap();

    // Check that the account state has changed after applying the transaction
    let account_hash_after_tx =
        client_1.account_reader(from_account_id).commitment().await.unwrap();

    assert_ne!(
        account_hash_before_tx, account_hash_after_tx,
        "Account hash should change after applying the transaction"
    );

    let note_record = client_1.get_input_note(note.id().unwrap()).await?.unwrap();
    assert!(matches!(note_record.state(), InputNoteState::ProcessingAuthenticated(_)));

    // Consume the note in client 2
    client_2.execute_tx_and_sync(to_account_id, tx_request).await?;

    let note_record = client_2.get_input_note(note.id().unwrap()).await?.unwrap();
    assert!(matches!(note_record.state(), InputNoteState::ConsumedAuthenticatedLocal(_)));

    // After sync the note in client 1 should be consumed externally and the transaction discarded.
    // Look the note up by its details commitment, which is stable across state transitions.
    client_1.sync_state().await.unwrap();
    let note_record = client_1
        .get_input_notes(NoteFilter::DetailsCommitments(vec![note.details_commitment()]))
        .await?
        .pop()
        .unwrap();
    assert!(matches!(note_record.state(), InputNoteState::ConsumedExternal(_)));
    let tx_record = client_1
        .get_transactions(TransactionFilter::All)
        .await
        .unwrap()
        .into_iter()
        .find(|tx| tx.id == tx_id)
        .with_context(|| {
            format!("Transaction with id {tx_id} not found in discarded transactions")
        })?;
    assert!(matches!(
        tx_record.status,
        TransactionStatus::Discarded(DiscardCause::InputConsumed)
    ));

    // Check that the account state has been rolled back after the transaction was discarded
    let account_hash_after_sync =
        client_1.account_reader(from_account_id).commitment().await.unwrap();

    assert_ne!(
        account_hash_after_sync, account_hash_after_tx,
        "Account hash should change after transaction was discarded"
    );
    assert_eq!(
        account_hash_after_sync, account_hash_before_tx,
        "Account hash should be rolled back to the value before the transaction"
    );
    Ok(())
}

pub async fn test_locked_account(client_config: ClientConfig) -> Result<()> {
    let mut client_1 = client_config.clone().into_client().await?;

    let faucet_account = client_1.insert_faucet(AccountType::Private).await?;

    let private_account = client_1.insert_wallet(AccountType::Private).await?;

    let from_account_id = private_account.id();
    let faucet_account_id = faucet_account.id();

    let tx_id = client_1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client_1.wait_for_tx(tx_id).await?;

    // Get full account from store for export to client_2
    let private_account: Account =
        client_1.get_account(from_account_id).await?.context("Account not found")?;

    let original_seed = private_account.seed();

    // Import private account in client 2
    let mut client_2 = client_config.clone().into_client().await?;
    client_2.add_account(&private_account, false).await.unwrap();

    // When imported the account shouldn't be locked
    assert!(!client_2.account_reader(from_account_id).status().await.unwrap().is_locked());

    // Consume note with private account in client 1
    let tx_id = client_1
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await?;
    client_1.wait_for_tx(tx_id).await?;

    // After sync the private account should be locked in client 2
    let summary = client_2.sync_state().await.unwrap();
    assert!(summary.locked_accounts.contains(&from_account_id));
    let status = client_2.account_reader(from_account_id).status().await.unwrap();
    assert!(status.is_locked());
    assert_eq!(status.seed(), original_seed.as_ref());

    // Get updated account from client 1 and import it in client 2 with `overwrite` flag
    let updated_private_account: Account =
        client_1.get_account(from_account_id).await?.context("Account not found")?;
    client_2.add_account(&updated_private_account, true).await.unwrap();

    // After sync the private account shouldn't be locked in client 2
    client_2.sync_state().await.unwrap();
    assert!(!client_2.account_reader(from_account_id).status().await.unwrap().is_locked());
    Ok(())
}

pub async fn test_expired_transaction_fails(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;
    let faucet_account = client.insert_faucet(AccountType::Private).await?;

    // The wallet only receives a note, so it needs no funds.
    let (private_account, _) = client
        .insert_account(AccountSetup::wallet(AccountType::Private).unfunded())
        .await?;

    let from_account_id = private_account.id();
    let faucet_account_id = faucet_account.id();

    let expiration_delta = 2;

    // Create a Mint Tx for 1000 units of our fungible asset
    let fungible_asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT).unwrap();
    info!(faucet_id = %faucet_account_id, target = %from_account_id, expiration_delta, "Minting asset with expiration");
    let tx_request = TransactionRequestBuilder::new()
        .expiration_delta(expiration_delta)
        .build_mint_fungible_asset(
            fungible_asset,
            from_account_id,
            NoteType::Public,
            client.rng(),
        )?;

    info!("Executing transaction");
    let transaction_result =
        client.execute_transaction(faucet_account_id, tx_request).await.unwrap();

    info!(tx_id = %transaction_result.id(), "Transaction executed, waiting for expiration");
    client.wait_for_blocks((expiration_delta + 1).into()).await?;

    info!("Sending expired transaction to node (expecting failure)");
    let proven_transaction = client.prove_transaction(&transaction_result).await.unwrap();
    let submit_result =
        client.submit_proven_transaction(proven_transaction, &transaction_result).await;

    let err = submit_result.expect_err("submitting an expired transaction must be rejected");
    let ClientError::RpcError(rpc_error) = &err else {
        panic!("expected an RPC error, got: {err:?}");
    };
    assert_matches!(
        rpc_error.endpoint_error(),
        Some(EndpointError::AddTransaction(AddTransactionError::Expired)),
        "expected an Expired error, got: {err:?}"
    );
    Ok(())
}

/// Tests that RPC methods that are not directly related to the client logic (like GetBlockByNumber)
/// work correctly
pub async fn test_unused_rpc_api(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let (first_basic_account, faucet_account) =
        client.setup_wallet_and_faucet(AccountType::Public).await?;

    client.sync_state().await.unwrap();

    let first_block_num = client.get_sync_height().await.unwrap();

    let (block_header, _) = client
        .test_rpc_api()
        .get_block_header_by_number(Some(first_block_num), false)
        .await?;
    let (block, _proof) =
        client.test_rpc_api().get_block_by_number(first_block_num, false).await.unwrap();

    assert_eq!(&block_header, block.header());

    let (tx_id, note) = client
        .mint_note(first_basic_account.id(), faucet_account.id(), NoteType::Public)
        .await?;
    client.wait_for_tx(tx_id).await?;

    client
        .consume_notes_and_wait(first_basic_account.id(), std::slice::from_ref(&note))
        .await?;

    // Test get_account retrieval (account must be deployed on-chain first)
    let (proof_block_num, account_proof) = client
        .test_rpc_api()
        .get_account(GetAccountRequest::new(first_basic_account.id()))
        .await?;
    assert!(proof_block_num >= first_block_num);
    assert_eq!(account_proof.account_id(), first_basic_account.id());
    assert!(account_proof.account_header().is_some());

    // The witness's merkle path should resolve to the account root committed in the block header
    // for `proof_block_num`.
    let (proof_block_header, _) = client
        .test_rpc_api()
        .get_block_header_by_number(Some(proof_block_num), false)
        .await?;
    let computed_account_root = account_proof.account_witness().clone().into_proof().compute_root();
    assert_eq!(computed_account_root, proof_block_header.account_root());

    // Define the account code for the custom library
    let custom_code = r#"
        use miden::protocol::native_account
        use miden::core::word

        const MAP_SLOT = word("miden::testing::client::map")

        @account_procedure
        pub proc update_map
            push.1.2.3.4
            # => [VALUE]
            push.0.0.0.0
            # => [KEY, VALUE]
            push.MAP_SLOT[0..2]
            exec.native_account::set_map_item
            dropw dropw dropw dropw
        end
    "#;

    let mut storage_map = StorageMap::new();
    storage_map.insert(
        StorageMapKey::new(
            [Felt::from(1u32), Felt::from(2u32), Felt::from(3u32), Felt::from(4u32)].into(),
        ),
        [Felt::from(1u32), Felt::from(0u32), Felt::from(0u32), Felt::from(0u32)].into(),
    )?;

    let map_slot_name =
        StorageSlotName::new("miden::testing::client::map").expect("slot name should be valid");
    let storage_slots = vec![StorageSlot::with_map(map_slot_name, storage_map)];
    let component_code = CodeBuilder::default()
        .compile_component_code("custom::component", custom_code)
        .context("failed to compile component code")?;
    let custom_component = AccountComponent::new(
        component_code,
        storage_slots,
        AccountComponentMetadata::new("miden::testing::custom_component"),
    )
    .map_err(|err| anyhow::anyhow!(err))?;
    // The account is built here rather than through a standard setup because it carries the custom
    // component above on top of a basic wallet.
    let (auth, key) = auth_component(ECDSA_K256_KECCAK_SCHEME_ID)?;
    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);
    let wallet = AccountBuilder::new(init_seed)
        .account_type(AccountType::Public)
        .with_component(auth)
        .with_component(BasicWallet)
        .with_component(custom_component)
        .build_with_schema_commitment()?;

    let (account_with_map_item, _) =
        client.insert_account(AccountSetup::prebuilt(wallet, key)).await?;

    client.sync_state().await.unwrap();

    let tx_script = CodeBuilder::new()
        .with_linked_module("custom_library::set_map_item_library", custom_code)?
        .compile_tx_script(
            "
        use custom_library::set_map_item_library

        @transaction_script

        pub proc main
             call.set_map_item_library::update_map
        end
        ",
        )?;

    let tx_request = TransactionRequestBuilder::new().custom_script(tx_script).build()?;
    client
        .execute_tx_and_sync(account_with_map_item.id(), tx_request.clone())
        .await?;

    // The public note minted and consumed above is what the nullifier, note script and vault
    // queries below look up.
    let nullifier = note.nullifier();

    let sync_height = client.get_sync_height().await?;
    let node_nullifier = client
        .test_rpc_api()
        .sync_nullifiers(&[nullifier.prefix()], 0.into(), sync_height)
        .await
        .unwrap()
        .pop()
        .with_context(|| "no nullifier found in sync_nullifiers response")?;
    let retrieved_note_script = client
        .test_rpc_api()
        .get_note_script_by_root(note.script().root().into())
        .await
        .unwrap()
        .expect("node should have the note script registered");
    let sync_storage_maps = client
        .test_rpc_api()
        .sync_storage_maps(0.into(), sync_height, account_with_map_item.id())
        .await
        .unwrap();
    let account_vault_info = client
        .test_rpc_api()
        .sync_account_vault(0.into(), sync_height, first_basic_account.id())
        .await
        .unwrap();
    let transactions = client
        .test_rpc_api()
        .sync_transactions(0.into(), sync_height, vec![first_basic_account.id()])
        .await
        .unwrap();

    assert_eq!(node_nullifier.nullifier, nullifier);
    assert_eq!(note.script().root(), retrieved_note_script.root());
    assert!(!sync_storage_maps.map_entries.is_empty());
    assert!(!account_vault_info.vault_patch.is_empty());
    assert!(!transactions.is_empty());

    Ok(())
}

pub async fn test_ignore_invalid_notes(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;
    let (faucet_account_header, _) = client
        .insert_account(AccountSetup::faucet(AccountType::Private).unfunded())
        .await?;
    let (regular_account, _) = client
        .insert_account(AccountSetup::wallet(AccountType::Private).unfunded())
        .await?;
    client
        .fund_if_needed(&[faucet_account_header.id(), regular_account.id()])
        .await?;
    // The second wallet only receives notes, so it needs no funds.
    let (second_regular_account, _) = client
        .insert_account(AccountSetup::wallet(AccountType::Private).unfunded())
        .await?;

    let account_id = regular_account.id();
    let second_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Mint 2 valid notes and 2 notes that target the other account, all in one transaction. The
    // test needs four distinct notes, not four distinct mint blocks.
    let fungible_asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT)?;
    let mint_tx_request = client.mint_multiple_fungible_asset(
        fungible_asset,
        &[account_id, account_id, second_account_id, second_account_id],
        NoteType::Private,
    )?;
    let minted_notes = mint_tx_request.expected_output_own_notes();
    let [note_1, note_2, note_3, note_4]: [_; 4] = minted_notes
        .try_into()
        .map_err(|_| anyhow::anyhow!("the mint request should produce four notes"))?;
    client.execute_tx_and_sync(faucet_account_id, mint_tx_request).await?;

    // Create a transaction to consume all 4 notes but ignore the invalid ones
    let tx_request = TransactionRequestBuilder::new()
        .ignore_invalid_input_notes()
        .build_consume_notes(vec![
            note_1.clone(),
            note_3.clone(),
            note_2.clone(),
            note_4.clone(),
        ])?;

    client.execute_tx_and_sync(account_id, tx_request).await?;

    let consumed_notes = client.get_input_notes(NoteFilter::Consumed).await.unwrap();
    // Checked by ID rather than by count: on a fee-charging chain the account also consumed its
    // funding note.
    let consumed = |id| consumed_notes.iter().any(|note| note.id() == Some(id));
    assert!(
        consumed(note_1.id()) && consumed(note_2.id()),
        "both valid notes should be consumed"
    );
    assert!(
        !consumed(note_3.id()) && !consumed(note_4.id()),
        "notes targeting another account should be ignored"
    );
    Ok(())
}

pub async fn test_output_only_note(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let faucet = client.insert_faucet(AccountType::Private).await?;

    let fungible_asset = FungibleAsset::new(faucet.id(), MINT_AMOUNT).unwrap();
    let tx_request = TransactionRequestBuilder::new().build_mint_fungible_asset(
        fungible_asset,
        AccountId::try_from(ACCOUNT_ID_REGULAR).unwrap(),
        NoteType::Public,
        client.rng(),
    )?;
    let note_id = tx_request.expected_output_own_notes().pop().unwrap().id();
    client
        .execute_tx_and_sync(fungible_asset.faucet_id(), tx_request.clone())
        .await?;

    // The created note should be an output only note because it is not consumable by any client
    // account.
    let input_note = client.get_input_note(note_id).await.unwrap();
    assert!(input_note.is_none());

    let output_note = client.get_output_note(note_id).await.unwrap();
    assert!(output_note.is_some());
    Ok(())
}

/// Tests that `get_account` with `AccountStorageRequirements` correctly filters storage map entries
/// by key.
///
/// Creates a public account with a map slot containing 2 entries, then verifies:
/// - Requesting with empty keys returns `AllEntries` with both entries.
/// - Requesting with one specific key returns `PartialMap` covering just that key.
/// - Requesting several keys, one of them absent from the map, returns a single `PartialMap`
///   covering all of them, proving the absent one holds no value.
pub async fn test_get_account_storage_map_key_filtering(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let map_slot_name =
        StorageSlotName::new("miden::testing::client::map").expect("valid slot name");
    let map_key_1 = StorageMapKey::new(
        [Felt::from(15u32), Felt::from(15u32), Felt::from(15u32), Felt::from(15u32)].into(),
    );
    let map_value_1 =
        Word::from([Felt::from(9u32), Felt::from(12u32), Felt::from(18u32), Felt::from(30u32)]);
    let map_key_2 = StorageMapKey::new(
        [Felt::from(20u32), Felt::from(20u32), Felt::from(20u32), Felt::from(20u32)].into(),
    );
    let map_value_2 =
        Word::from([Felt::from(1u32), Felt::from(2u32), Felt::from(3u32), Felt::from(4u32)]);

    let mut storage_map = StorageMap::new();
    storage_map.insert(map_key_1, map_value_1)?;
    storage_map.insert(map_key_2, map_value_2)?;

    let map_slot = StorageSlot::with_map(map_slot_name.clone(), storage_map);
    let component_code = CodeBuilder::default()
        .compile_component_code(
            "miden::testing::map_key_filtering",
            "pub proc dummy\n push.1\n end".to_string(),
        )
        .context("failed to compile component code")?;
    let component = AccountComponent::new(
        component_code,
        vec![map_slot],
        AccountComponentMetadata::new("miden::testing::map_key_filtering"),
    )
    .map_err(|err| anyhow::anyhow!(err))?;

    let key_pair = AuthSecretKey::new_falcon512_eidos();
    let auth_component: AccountComponent = AuthSingleSig::new(Approver::new(
        key_pair.public_key().to_commitment(),
        AuthSchemeId::Falcon512Eidos,
    ))
    .into();

    let account = AccountBuilder::new(Default::default())
        .with_component(component)
        .with_component(auth_component)
        .with_component(BasicWallet)
        .account_type(AccountType::Public)
        .build_with_schema_commitment()
        .context("failed to build account")?;
    let account_id = account.id();

    client
        .keystore()
        .add_key(&key_pair, account_id)
        .await
        .context("failed to add key")?;
    client.add_account(&account, false).await?;

    // Deploy the account (first tx updates nonce)
    client.deploy_account(account_id).await?;

    let rpc = client.test_rpc_api();

    // Request all entries (empty keys)
    let requirements_all = AccountStorageRequirements::new([(map_slot_name.clone(), [].iter())]);
    let (_, proof_all) =
        rpc.get_account(GetAccountRequest::new(account_id).with_fetch(
            AccountFetch::new().with_storage(StorageMapFetch::Slots(requirements_all)),
        ))
        .await?;
    let map_all = proof_all
        .find_map_details(&map_slot_name)
        .context("expected storage map details")?;

    assert!(
        matches!(map_all.entries, StorageMapEntries::AllEntries(ref e) if e.len() == 2),
        "expected AllEntries with 2 entries, got {:?}",
        map_all.entries,
    );

    // Request one specific key
    let requirements_one = AccountStorageRequirements::new([(map_slot_name.clone(), [&map_key_1])]);
    let (_, proof_one) =
        rpc.get_account(GetAccountRequest::new(account_id).with_fetch(
            AccountFetch::new().with_storage(StorageMapFetch::Slots(requirements_one)),
        ))
        .await?;
    let map_one = proof_one
        .find_map_details(&map_slot_name)
        .context("expected storage map details")?;

    match &map_one.entries {
        StorageMapEntries::PartialMap { map_keys, partial_smt } => {
            assert_eq!(map_keys, &[map_key_1], "expected only the requested key");
            let value = partial_smt.get_value(&map_key_1.hash().as_word())?;
            assert_eq!(value, map_value_1, "value should match the requested key's value");
        },
        other => anyhow::bail!("expected PartialMap, got {:?}", other),
    }

    // Request both keys plus one that is absent from the map. All three must be covered by a single
    // partial SMT anchored at the slot's root.
    let absent_key = StorageMapKey::new(
        [Felt::from(77u32), Felt::from(77u32), Felt::from(77u32), Felt::from(77u32)].into(),
    );
    let requirements_batch = AccountStorageRequirements::new([(
        map_slot_name.clone(),
        [&map_key_1, &map_key_2, &absent_key],
    )]);
    let (_, proof_batch) = rpc
        .get_account(GetAccountRequest::new(account_id).with_fetch(
            AccountFetch::new().with_storage(StorageMapFetch::Slots(requirements_batch)),
        ))
        .await?;
    let map_batch = proof_batch
        .find_map_details(&map_slot_name)
        .context("expected storage map details")?;

    match &map_batch.entries {
        StorageMapEntries::PartialMap { map_keys, partial_smt } => {
            assert_eq!(map_keys.len(), 3, "expected all three requested keys");
            assert_eq!(
                partial_smt.get_value(&map_key_1.hash().as_word())?,
                map_value_1,
                "the first key's value must be readable from the batched tree"
            );
            assert_eq!(
                partial_smt.get_value(&map_key_2.hash().as_word())?,
                map_value_2,
                "the second key's value must be readable from the batched tree"
            );
            assert_eq!(
                partial_smt.get_value(&absent_key.hash().as_word())?,
                Word::empty(),
                "a key absent from the map must be proven absent"
            );
        },
        other => anyhow::bail!("expected PartialMap, got {:?}", other),
    }

    Ok(())
}

/// Tests that `get_account` returns vault details based on the [`VaultFetch`] policy.
///
/// Creates a public faucet and wallet, mints tokens so the wallet holds assets, then calls
/// `get_account` three times with different vault policies:
/// - [`VaultFetch::Always`]: always fetches vault data.
/// - [`VaultFetch::IfChangedFrom`] with the current root: commitment matches the node's state, so
///   assets are empty.
/// - [`VaultFetch::Skip`] (default): vault data not requested, so assets are empty.
pub async fn test_get_account_returns_vault_details(client_config: ClientConfig) -> Result<()> {
    let mut client = client_config.into_client().await?;

    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Public).await?;

    // Mint tokens so the wallet has assets in its vault
    let tx_id = client.mint_and_consume(wallet.id(), faucet.id(), NoteType::Public).await?;
    client.wait_for_tx(tx_id).await?;

    let rpc = client.test_rpc_api();

    // Query 1: VaultFetch::Always — always fetches vault data
    let (_, proof) = rpc
        .get_account(
            GetAccountRequest::new(wallet.id())
                .with_fetch(AccountFetch::new().with_vault(VaultFetch::Always)),
        )
        .await?;

    let (_, details) = proof.into_parts();
    let details = details.context("expected account details for public account")?;
    let vault_root = details.header.vault_root();

    // The vault also holds the native fee asset where the chain charges one, so this checks for the
    // minted token rather than for it alone.
    let minted = Asset::from(FungibleAsset::new(faucet.id(), MINT_AMOUNT).unwrap());
    let Some(assets) = details.vault_details.assets() else {
        anyhow::bail!("expected the vault asset list, got {:?}", details.vault_details);
    };
    assert!(assets.contains(&minted), "expected the minted token in the vault");

    // Query 2: VaultFetch::IfChangedFrom(actual_root) — commitment matches, node returns empty
    // assets
    let (_, proof) = rpc
        .get_account(
            GetAccountRequest::new(wallet.id())
                .with_fetch(AccountFetch::new().with_vault(VaultFetch::IfChangedFrom(vault_root))),
        )
        .await?;

    let (_, details) = proof.into_parts();
    let details = details.context("expected account details for public account")?;

    let Some(assets) = details.vault_details.assets() else {
        anyhow::bail!("expected the vault asset list, got {:?}", details.vault_details);
    };
    assert!(assets.is_empty(), "expected empty assets when vault commitment matches");

    // Query 3: VaultFetch::Skip — vault data not requested, node returns empty assets
    let (_, proof) = rpc.get_account(GetAccountRequest::new(wallet.id())).await?;

    let (_, details) = proof.into_parts();
    let details = details.context("expected account details for public account")?;

    let Some(assets) = details.vault_details.assets() else {
        anyhow::bail!("expected the vault asset list, got {:?}", details.vault_details);
    };
    assert!(
        assets.is_empty(),
        "expected empty assets when vault commitment is not requested"
    );

    Ok(())
}
