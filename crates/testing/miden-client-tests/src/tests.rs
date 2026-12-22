use std::boxed::Box;
use std::collections::{BTreeMap, BTreeSet};
use std::env::temp_dir;
use std::println;
use std::sync::Arc;

use miden_client::ClientError;
use miden_client::account::standards::auth::AuthSingleSig;
use miden_client::account::{Address, AddressInterface};
use miden_client::address::RoutingParameters;
use miden_client::assembly::CodeBuilder;
use miden_client::auth::{
    AuthSchemeId,
    AuthSecretKey,
    ECDSA_K256_KECCAK_SCHEME_ID,
    PublicKeyCommitment,
};
use miden_client::builder::{ClientBuilder, GenesisConfig};
use miden_client::keystore::{FilesystemKeyStore, Keystore};
use miden_client::note::{
    BlockNumber,
    NetworkAccountTarget,
    NoteExecutionHint,
    NoteFile,
    NoteSyncHint,
};
use miden_client::pswap::PswapLineageState;
use miden_client::rpc::domain::note::CommittedNote;
use miden_client::rpc::encryption::TransactionEncryptionKey;
use miden_client::rpc::{GrpcError, NodeRpcClient, RpcEndpoint, RpcError};
use miden_client::store::input_note_states::{
    CommittedNoteState,
    ConsumedAuthenticatedLocalNoteState,
};
use miden_client::store::{
    InputNoteRecord,
    InputNoteState,
    NoteFilter,
    OutputNoteState,
    Store,
    StoreError,
    TransactionFilter,
};
use miden_client::sync::{NoteTagRecord, NoteTagSource, NoteUpdateAction, OnNoteReceived};
use miden_client::testing::common::{
    ACCOUNT_ID_REGULAR,
    AccountSetup,
    MINT_AMOUNT,
    RECALL_HEIGHT_DELTA,
    TRANSFER_AMOUNT,
    TestClient,
    auth_component,
    create_test_store_path,
    fungible_faucet_component,
};
use miden_client::testing::mock::{MockClient, MockRpcApi};
use miden_client::transaction::{
    DiscardCause,
    PaymentNoteDescription,
    PswapTransactionData,
    SwapTransactionData,
    TransactionExecutorError,
    TransactionId,
    TransactionRequest,
    TransactionRequestBuilder,
    TransactionRequestError,
    TransactionResult,
    TransactionStatus,
};
use miden_client::utils::{Deserializable, Serializable};
use miden_client_core::store::{AccountStorageFilter, ClientAccountType};
use miden_client_sqlite_store::SqliteStore;
use miden_protocol::account::{
    Account,
    AccountBuilder,
    AccountCode,
    AccountComponent,
    AccountComponentMetadata,
    AccountHeader,
    AccountId,
    AccountIdVersion,
    AccountType,
    AssetCallbackFlag,
    StorageMap,
    StorageMapKey,
    StorageSlot,
    StorageSlotContent,
    StorageSlotName,
};
use miden_protocol::asset::{
    Asset,
    AssetAmount,
    AssetId,
    FungibleAsset,
    NonFungibleAsset,
    TokenSymbol,
};
use miden_protocol::crypto::dsa::eddsa_25519_sha512::KeyExchangeKey;
use miden_protocol::crypto::merkle::{MerklePath, SparseMerklePath};
use miden_protocol::note::{
    Note,
    NoteAssets,
    NoteAttachment,
    NoteAttachmentScheme,
    NoteAttachments,
    NoteDetails,
    NoteInclusionProof,
    NoteRecipient,
    NoteStorage,
    NoteTag,
    NoteType,
    PartialNoteMetadata,
};
use miden_protocol::testing::account_id::{
    ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET,
    ACCOUNT_ID_PRIVATE_SENDER,
    ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1,
    ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2,
    ACCOUNT_ID_PUBLIC_NON_FUNGIBLE_FAUCET,
    ACCOUNT_ID_REGULAR_PRIVATE_ACCOUNT_UPDATABLE_CODE,
    ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE,
    ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_UPDATABLE_CODE,
};
use miden_protocol::transaction::RawOutputNote;
use miden_protocol::vm::AdviceInputs;
use miden_protocol::{EMPTY_WORD, Felt, ONE, Word};
use miden_standards::account::AccountBuilderSchemaCommitmentExt;
use miden_standards::account::auth::Approver;
use miden_standards::account::faucets::{
    AssetStatus,
    FungibleFaucet,
    NonFungibleFaucet,
    TokenName,
};
use miden_standards::account::policies::{BurnPolicy, MintPolicy, TokenPolicyManager};
use miden_standards::account::wallets::BasicWallet;
use miden_standards::note::{
    NoteConsumptionStatus,
    P2idNote,
    P2idNoteStorage,
    PswapNote,
    PswapNoteAttachment,
    StandardNote,
};
use miden_standards::testing::mock_account::MockAccountExt;
use miden_standards::testing::note::NoteBuilder;
use miden_standards::tx_script::SendNotesTransactionScriptError;
use miden_testing::{MockChain, MockChainBuilder, MockTransactionInput};
use rand::rngs::StdRng;
use rand::{Rng, RngExt, SeedableRng};
use rand_chacha::ChaCha20Rng;
use rstest::rstest;

mod batch;
mod code_upgrade;
mod fees;
mod foreign_vault;
mod rpc;
pub mod store;
mod transaction;
mod transaction_logs;
mod transport;

/// Constant that represents the number of blocks until the transaction is considered stale.
const TX_DISCARD_DELTA: u32 = 20;

/// Number of storage map entries used to create accounts that exceed the oversize threshold.
const NUM_STORAGE_MAP_ENTRIES_LARGE_ACCOUNT: u64 = 2001;

/// Number of faucets (and therefore fungible assets) used in oversized-account tests.
const NUM_FAUCETS_LARGE_ACCOUNT: u64 = 10;

/// Oversize threshold used for the mock RPC in large-account tests. Both storage map entries and
/// vault assets must exceed this, so the maps come back as `StorageMapEntries::LimitExceeded` and
/// the vault as `AccountVaultDetails::TooManyAssets`.
const OVERSIZE_THRESHOLD: usize = 5;

// TESTS
// ================================================================================================

#[tokio::test]
async fn input_notes_round_trip() {
    // generate test client with a random store name
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    client.insert_wallet(AccountType::Private).await.unwrap();
    // generate test data
    let available_notes = rpc_api.get_public_available_notes();

    // insert notes into database
    for note in &available_notes {
        client
            .import_notes(&[NoteFile::Committed {
                note: note.note().unwrap().clone(),
                proof: note.inclusion_proof().clone(),
            }])
            .await
            .unwrap();
    }

    // retrieve notes from database
    assert_eq!(client.get_input_notes(NoteFilter::Unverified).await.unwrap().len(), 1);
    // NOTE: the following asserts involve the spawn notes
    assert_eq!(client.get_input_notes(NoteFilter::Consumed).await.unwrap().len(), 3);
    let retrieved_notes = client.get_input_notes(NoteFilter::All).await.unwrap();
    assert_eq!(retrieved_notes.len(), 4);

    // Compare by details commitment, which is always available regardless of note state (a `NoteId`
    // needs metadata, which some records don't carry).
    let chain_notes_commitments: std::collections::HashSet<_> =
        available_notes.iter().map(|n| n.note().unwrap().details_commitment()).collect();
    // compare notes
    assert_eq!(
        chain_notes_commitments,
        retrieved_notes.iter().map(InputNoteRecord::details_commitment).collect()
    );
}

#[tokio::test]
async fn get_input_note() {
    // generate test client with a random store name
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;
    // Get note from mocked RPC backend since any note works here
    let original_note = rpc_api.get_available_notes()[0].note().unwrap().clone();

    // insert Note into database
    let note: InputNoteRecord = original_note.clone().into();
    client
        .import_notes(&[NoteFile::ExpectedNote {
            details: note.clone().into(),
            sync_hint: NoteSyncHint::new(0.into(), note.metadata().unwrap().tag()),
        }])
        .await
        .unwrap();

    // The note is imported without metadata, so it's retrieved by its details commitment.
    let retrieved_note = client
        .get_input_notes(NoteFilter::DetailsCommitments(vec![original_note.details_commitment()]))
        .await
        .unwrap()
        .pop()
        .unwrap();

    let recorded_note: InputNoteRecord = original_note.into();
    assert_eq!(recorded_note.details_commitment(), retrieved_note.details_commitment());
}

/// Checks that the client reports back the account that was inserted into it.
async fn assert_account_inserted(client: &TestClient, account: &Account) {
    let account_reader = client.account_reader(account.id());

    // Verify account data via dedicated methods
    assert_eq!(account.nonce(), account_reader.nonce().await.unwrap());
    assert_eq!(account.vault().root(), account_reader.vault_root().await.unwrap());
    assert_eq!(account.code().commitment(), account_reader.code_commitment().await.unwrap());
    assert_eq!(
        account.storage().to_commitment(),
        account_reader.storage_commitment().await.unwrap()
    );

    // Verify seed
    let account_seed = account.seed();
    assert!(account_seed.is_some(), "newly built account should always contain a seed");
    assert_eq!(account_seed, account_reader.status().await.unwrap().seed().copied());
}

#[tokio::test]
async fn insert_basic_account() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = client.insert_wallet(AccountType::Private).await.unwrap();

    assert_account_inserted(&client, &account).await;
}

#[tokio::test]
async fn insert_ecdsa_account() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let (account, _) = client
        .insert_account(
            AccountSetup::wallet(AccountType::Private).auth_scheme(ECDSA_K256_KECCAK_SCHEME_ID),
        )
        .await
        .unwrap();

    assert_account_inserted(&client, &account).await;
}

#[tokio::test]
async fn insert_faucet_account() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = client.insert_faucet(AccountType::Private).await.unwrap();

    assert_account_inserted(&client, &account).await;
}

#[tokio::test]
async fn insert_ecdsa_faucet_account() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let (account, _) = client
        .insert_account(
            AccountSetup::faucet(AccountType::Private).auth_scheme(ECDSA_K256_KECCAK_SCHEME_ID),
        )
        .await
        .unwrap();

    assert_account_inserted(&client, &account).await;
}

#[tokio::test]
async fn insert_same_account_twice_fails() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = Account::mock(
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2,
        [AuthSingleSig::new(Approver::new(
            PublicKeyCommitment::from(EMPTY_WORD),
            AuthSchemeId::Falcon512Eidos,
        ))],
    );

    assert!(client.add_account(&account, false).await.is_ok());
    assert!(client.add_account(&account, false).await.is_err());
}

#[tokio::test]
async fn account_code() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = Account::mock(
        ACCOUNT_ID_REGULAR_PRIVATE_ACCOUNT_UPDATABLE_CODE,
        [AuthSingleSig::new(Approver::new(
            PublicKeyCommitment::from(EMPTY_WORD),
            AuthSchemeId::Falcon512Eidos,
        ))],
    );

    let account_code = account.code();

    let account_code_bytes = account_code.to_bytes();

    let reconstructed_code = AccountCode::read_from_bytes(&account_code_bytes).unwrap();
    assert_eq!(*account_code, reconstructed_code);

    client.add_account(&account, false).await.unwrap();
    let retrieved_code = client.get_account_code(account.id()).await.unwrap().unwrap();
    assert_eq!(*account.code(), retrieved_code);
}

#[tokio::test]
async fn get_account_by_id() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = Account::mock(
        ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_UPDATABLE_CODE,
        [AuthSingleSig::new(Approver::new(
            PublicKeyCommitment::from(EMPTY_WORD),
            AuthSchemeId::Falcon512Eidos,
        ))],
    );

    client.add_account(&account, false).await.unwrap();

    // Retrieving an existing account should succeed
    let (acc_from_db, _account_seed) = match client.account_reader(account.id()).header().await {
        Ok(header_and_status) => header_and_status,
        Err(err) => panic!("Error retrieving account: {err}"),
    };
    assert_eq!(AccountHeader::from(&account), acc_from_db);

    // Retrieving a non existing account should return error
    let invalid_id = AccountId::try_from(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2).unwrap();
    assert!(client.account_reader(invalid_id).header().await.is_err());
}

#[tokio::test]
async fn sync_state() {
    // generate test client with a random store name
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    // Import first mockchain note as expected
    let expected_notes = rpc_api
        .get_available_notes()
        .into_iter()
        .filter(|n| n.inclusion_proof().location().block_num() != BlockNumber::GENESIS)
        .map(|n| n.note().unwrap().clone())
        .collect::<Vec<Note>>();

    for note in &expected_notes {
        client
            .import_notes(&[NoteFile::ExpectedNote {
                details: note.clone().into(),
                sync_hint: NoteSyncHint::new(0.into(), note.metadata().tag()),
            }])
            .await
            .unwrap();
    }

    // assert that we have no consumed nor expected notes prior to syncing state
    assert_eq!(client.get_input_notes(NoteFilter::Consumed).await.unwrap().len(), 0);
    assert_eq!(
        client.get_input_notes(NoteFilter::Expected).await.unwrap().len(),
        expected_notes.len()
    );
    assert_eq!(client.get_input_notes(NoteFilter::Committed).await.unwrap().len(), 0);

    // sync state
    let sync_details = client.sync_state().await.unwrap();

    // verify that the client is synced to the latest block
    assert_eq!(sync_details.block_num, rpc_api.get_chain_tip_block_num());

    // verify that we now have one committed note after syncing state
    assert_eq!(client.get_input_notes(NoteFilter::Committed).await.unwrap().len(), 1);
    assert_eq!(client.get_input_notes(NoteFilter::Consumed).await.unwrap().len(), 1);
    assert_eq!(sync_details.consumed_notes.len(), 1);

    // verify that the latest block number has been updated
    assert_eq!(client.get_sync_height().await.unwrap(), rpc_api.get_chain_tip_block_num());
}

#[tokio::test]
async fn sync_state_mmr() {
    let rpc_api = prebuilt_rpc_api().await;
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(rpc_api.clone()))
            .await
            .irrelevant_block_prune_interval(None)
            .build()
            .await
            .unwrap(),
    );
    // Import note and create wallet so that synced notes do not get discarded (due to being
    // irrelevant)
    client.insert_wallet(AccountType::Private).await.unwrap();

    // Import only public notes
    let notes = rpc_api
        .get_public_available_notes()
        .into_iter()
        .filter_map(|n| n.note().cloned())
        .collect::<Vec<Note>>();

    for note in &notes {
        client
            .import_notes(&[NoteFile::ExpectedNote {
                details: note.clone().into(),
                sync_hint: NoteSyncHint::new(0.into(), note.metadata().tag()),
            }])
            .await
            .unwrap();
    }

    // sync state
    let sync_details = client.sync_state().await.unwrap();

    // verify that the client is synced to the latest block
    assert_eq!(sync_details.block_num, rpc_api.get_chain_tip_block_num());

    // verify that the latest block number has been updated
    assert_eq!(client.get_sync_height().await.unwrap(), rpc_api.get_chain_tip_block_num());

    assert!(!client.test_has_cached_partial_mmr());

    // verify that we inserted the latest block into the DB via the client
    let latest_block = client.get_sync_height().await.unwrap();
    assert_eq!(sync_details.block_num, latest_block);
    assert_eq!(
        rpc_api.get_block_header_by_number(None, false).await.unwrap().0.commitment(),
        client
            .test_store()
            .get_block_headers(&[latest_block].into_iter().collect())
            .await
            .unwrap()[0]
            .0
            .commitment()
    );

    // Try reconstructing the partial_mmr from what's in the database
    let partial_mmr = client.test_store().get_current_partial_mmr().await.unwrap();
    assert!(partial_mmr.forest().num_leaves() >= 6);
    // Block 1 holds the only unspent public note, so its leaf stays tracked.
    assert!(partial_mmr.open(1).unwrap().is_some());
    assert!(partial_mmr.open(2).unwrap().is_none());
    assert!(partial_mmr.open(3).unwrap().is_none());
    // Block 4's notes are all consumed externally, so its leaf is never persisted as tracked.
    assert!(partial_mmr.open(4).unwrap().is_none());
    assert!(partial_mmr.open(5).unwrap().is_none());

    // Ensure the proof for the remaining tracked leaf is valid
    let mmr_proof = partial_mmr.open(1).unwrap().unwrap();
    let (block_1, _) = rpc_api.get_block_header_by_number(Some(1.into()), false).await.unwrap();
    partial_mmr.peaks().verify(block_1.commitment(), mmr_proof).unwrap();

    // Automatic pruning is disabled: block 4 is absent because the sync update did not persist it.
    assert!(
        client
            .test_store()
            .get_tracked_block_headers()
            .await
            .unwrap()
            .iter()
            .all(|header| header.block_num() != BlockNumber::from(4u32))
    );
    assert!(
        client
            .test_store()
            .get_block_headers(&[BlockNumber::from(4u32)].into_iter().collect())
            .await
            .unwrap()
            .is_empty()
    );
}

/// A block that becomes irrelevant because all of its notes are consumed during the same sync must
/// still have its header and MMR path authenticated before it is omitted from storage.
#[tokio::test]
async fn sync_state_rejects_tampered_path_for_same_sync_consumed_note() {
    let rpc_api = prebuilt_rpc_api().await;
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(rpc_api.clone()))
            .await
            .irrelevant_block_prune_interval(None)
            .build()
            .await
            .unwrap(),
    );
    client.insert_wallet(AccountType::Private).await.unwrap();

    let notes = rpc_api
        .get_public_available_notes()
        .into_iter()
        .filter_map(|note| note.note().cloned())
        .collect::<Vec<Note>>();

    for note in &notes {
        client
            .import_notes(&[NoteFile::ExpectedNote {
                details: note.clone().into(),
                sync_hint: NoteSyncHint::new(0.into(), note.metadata().tag()),
            }])
            .await
            .unwrap();
    }

    // The prebuilt chain commits the second note in block 4 and consumes it in block 5.
    assert_eq!(rpc_api.get_chain_tip_block_num(), BlockNumber::from(5u32));
    rpc_api.set_sync_notes_mmr_path(BlockNumber::from(4u32), MerklePath::default());

    let result = client.sync_state().await;
    assert!(
        matches!(result, Err(ClientError::StoreError(StoreError::MmrError(_)))),
        "the invalid MMR path must be rejected, got {result:?}"
    );
}

#[tokio::test]
async fn sync_state_mmr_with_in_memory_cache() {
    let rpc_api = prebuilt_rpc_api().await;
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(rpc_api.clone()))
            .await
            .cache_partial_mmr_in_memory(true)
            .build()
            .await
            .unwrap(),
    );

    client.insert_wallet(AccountType::Private).await.unwrap();

    // First sync populates the cache.
    client.sync_state().await.unwrap();
    assert!(client.test_has_cached_partial_mmr());

    // Advance the chain and sync again to mutate the cached MMR.
    rpc_api.advance_blocks(2);
    client.sync_state().await.unwrap();

    // Cache must agree with the store.
    let cached = client.get_current_partial_mmr().await.unwrap();
    let stored = client.test_store().get_current_partial_mmr().await.unwrap();
    assert_eq!(cached.peaks(), stored.peaks());
    assert_eq!(cached.forest(), stored.forest());
}

/// Verifies the `get_current_partial_mmr` rebuild path: when the cache fingerprint diverges from
/// the store (here, by untracking a block directly via the store and bypassing
/// `cache_partial_mmr`), the next read must detect the divergence and return the rebuilt
/// store-backed MMR rather than the stale cache.
#[tokio::test]
async fn stale_cached_partial_mmr_is_rebuilt_from_store() {
    let rpc_api = prebuilt_rpc_api().await;
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(rpc_api.clone()))
            .await
            .cache_partial_mmr_in_memory(true)
            .build()
            .await
            .unwrap(),
    );
    client.insert_wallet(AccountType::Private).await.unwrap();

    // Import the mock chain's public notes so a block becomes tracked after sync.
    let notes: Vec<Note> = rpc_api
        .get_public_available_notes()
        .into_iter()
        .filter_map(|n| n.note().cloned())
        .collect();
    for note in &notes {
        client
            .import_notes(&[NoteFile::ExpectedNote {
                details: note.clone().into(),
                sync_hint: NoteSyncHint::new(0.into(), note.metadata().tag()),
            }])
            .await
            .unwrap();
    }
    client.sync_state().await.unwrap();
    assert!(client.test_has_cached_partial_mmr());

    // Pick any tracked block. The mock chain has an unspent public note in block 1, so the tracked
    // set is non-empty after the sync above.
    let tracked: Vec<usize> = client
        .test_store()
        .get_tracked_block_header_numbers()
        .await
        .unwrap()
        .into_iter()
        .collect();
    let to_untrack = BlockNumber::from(u32::try_from(tracked[0]).unwrap());

    // Confirm the cache currently sees the leaf as tracked.
    let cached_before = client.get_current_partial_mmr().await.unwrap();
    assert!(cached_before.open(to_untrack.as_usize()).unwrap().is_some());

    // Mutate the store directly to untrack the block. This bypasses `cache_partial_mmr`, so the
    // cached fingerprint stays stale.
    client
        .test_store()
        .untrack_and_prune_irrelevant_blocks(&[to_untrack], &[])
        .await
        .unwrap();

    // The freshness check must detect the tracked-set divergence and rebuild from the store. A
    // blind cache hit would still report the leaf as tracked.
    let after = client.get_current_partial_mmr().await.unwrap();
    let stored = client.test_store().get_current_partial_mmr().await.unwrap();

    assert_eq!(after.peaks(), stored.peaks());
    assert_eq!(after.forest(), stored.forest());
    assert!(
        after.open(to_untrack.as_usize()).unwrap().is_none(),
        "stale cache returned: rebuild path did not fire",
    );
}

/// Tests that MMR authentication nodes are persisted even when `include_block` is false (i.e., a
/// synced block has no relevant notes and is not the chain tip).
///
/// This covers the scenario where a browser extension popup is closed and reopened: the in-memory
/// `PartialMmr` is lost and must be fully reconstructable from the store. Without persisting auth
/// nodes for skipped blocks, the store would be missing nodes needed for Merkle authentication
/// paths, causing transaction execution to fail.
#[tokio::test]
async fn sync_persists_auth_nodes_for_skipped_blocks() {
    use miden_client::async_trait;
    use miden_client::rpc::domain::note::CommittedNote;
    use miden_client::store::InputNoteRecord;
    use miden_client::sync::{NoteUpdateAction, OnNoteReceived, StateSync, StateSyncInput};
    use miden_protocol::crypto::merkle::mmr::{Forest, MmrPeaks, PartialMmr};

    // A note screener that discards all notes, forcing `found_relevant_note = false` for every sync
    // step. This means only the chain tip will have `include_block = true`.
    struct DiscardAllNotes;

    #[async_trait(?Send)]
    impl OnNoteReceived for DiscardAllNotes {
        async fn on_note_received(
            &self,
            _committed_note: CommittedNote,
            _public_note: Option<InputNoteRecord>,
        ) -> Result<NoteUpdateAction, ClientError> {
            Ok(NoteUpdateAction::Discard)
        }
    }

    // Set up the mock chain (blocks 0-5, notes in blocks 1 and 4)
    let (_client, rpc_api) = Box::pin(create_test_client()).await;

    // Build a PartialMmr starting from an empty forest with the genesis block tracked. Tracking
    // genesis is critical: it means the MMR must produce authentication nodes for genesis whenever
    // the tree structure changes (i.e., when new blocks are added).
    let genesis = rpc_api.get_block_header_by_number(Some(0.into()), false).await.unwrap().0;
    let mut partial_mmr = PartialMmr::from_peaks(MmrPeaks::new(Forest::empty(), vec![]).unwrap());
    partial_mmr.add(genesis.commitment(), true).unwrap(); // track genesis

    // Create a StateSync that discards all notes so intermediate blocks are skipped
    let state_sync = StateSync::new(Arc::new(rpc_api.clone()), Arc::new(DiscardAllNotes), None);

    // Use the note tag from the prebuilt chain (tag 0) so the mock RPC returns blocks step-by-step
    // (block 1, then block 4, then the chain tip) instead of jumping directly to the chain tip.
    let note_tags = BTreeSet::from([NoteTag::new(0)]);

    let state_sync_update = state_sync
        .sync_state(
            &genesis,
            &mut partial_mmr,
            StateSyncInput {
                accounts: vec![],
                note_tags,
                input_notes: vec![],
                output_notes: vec![],
                uncommitted_transactions: vec![],
            },
        )
        .await
        .unwrap();

    // Only the chain tip block should be stored as a block header. Blocks 1 and 4 had matching note
    // tags but the screener discarded them, so `include_block` was false for those steps.
    assert_eq!(
        state_sync_update.partial_blockchain_updates().block_headers().count(),
        1,
        "expected only the chain tip block header to be stored"
    );
    let (tip_header, ..) =
        state_sync_update.partial_blockchain_updates().block_headers().next().unwrap();
    assert_eq!(tip_header.block_num(), rpc_api.get_chain_tip_block_num());

    // Authentication nodes must be non-empty: they include nodes produced by applying the MMR delta
    // and adding the chain tip leaf. These nodes are needed for the tracked genesis leaf's Merkle
    // proof path, which changes as the tree grows.
    assert!(
        !state_sync_update
            .partial_blockchain_updates()
            .new_authentication_nodes()
            .is_empty(),
        "expected authentication nodes from intermediate (skipped) blocks to be persisted"
    );
}

/// Tests that a public account modified across multiple sync steps only triggers a single
/// `/GetAccount` RPC call, not one per sync step.
#[tokio::test]
async fn sync_state_no_redundant_get_account_calls() {
    use miden_client::async_trait;
    use miden_client::rpc::domain::note::CommittedNote;
    use miden_client::store::InputNoteRecord;
    use miden_client::sync::{NoteUpdateAction, OnNoteReceived, StateSync, StateSyncInput};
    use miden_protocol::crypto::merkle::mmr::{Forest, MmrPeaks, PartialMmr};

    struct DiscardAllNotes;

    #[async_trait(?Send)]
    impl OnNoteReceived for DiscardAllNotes {
        async fn on_note_received(
            &self,
            _committed_note: CommittedNote,
            _public_note: Option<InputNoteRecord>,
        ) -> Result<NoteUpdateAction, ClientError> {
            Ok(NoteUpdateAction::Discard)
        }
    }

    // Set up the mock chain (blocks 0-5, account modified in blocks 1, 4, 5)
    let (_client, rpc_api) = Box::pin(create_test_client()).await;

    // Find the public account ID from the mock chain's proven blocks
    let account_id = {
        let mock_chain = rpc_api.mock_chain.read();
        mock_chain
            .proven_blocks()
            .iter()
            .flat_map(|b| b.body().updated_accounts().iter())
            .map(miden_protocol::block::BlockAccountUpdate::account_id)
            .find(|id| !id.is_private())
            .expect("prebuilt mock chain should have a public account")
    };

    // Create an AccountHeader with stale state (nonce 0, dummy commitments). Every sync step then
    // reports a commitment that differs from the local header, which is the case that must not
    // trigger a fetch per step.
    let account_header =
        AccountHeader::new(account_id, Felt::from(0u32), EMPTY_WORD, EMPTY_WORD, EMPTY_WORD);

    // Build a PartialMmr starting from genesis
    let genesis = rpc_api.get_block_header_by_number(Some(0.into()), false).await.unwrap().0;
    let mut partial_mmr = PartialMmr::from_peaks(MmrPeaks::new(Forest::empty(), vec![]).unwrap());
    partial_mmr.add(genesis.commitment(), true).unwrap();

    let state_sync = StateSync::new(Arc::new(rpc_api.clone()), Arc::new(DiscardAllNotes), None);

    // Use tag 0 to force multiple sync steps (notes exist in blocks 1 and 4)
    let note_tags = BTreeSet::from([NoteTag::new(0)]);

    let input = StateSyncInput {
        accounts: vec![account_header],
        note_tags,
        input_notes: vec![],
        output_notes: vec![],
        uncommitted_transactions: vec![],
    };
    let state_sync_update = state_sync.sync_state(&genesis, &mut partial_mmr, input).await.unwrap();

    // Only 1 updated public account entry, not N duplicates
    assert_eq!(
        state_sync_update.account_updates().updated_public_accounts().len(),
        1,
        "expected exactly 1 updated public account"
    );
}

/// Tests that the client applies a state sync update only if the store is at the sync height that
/// the update was built from.
#[tokio::test]
async fn apply_state_sync_rejects_update_built_from_another_sync_height() {
    use miden_client::store::StaleUpdate;
    use miden_client::sync::StateSync;

    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    let state_sync =
        StateSync::new(Arc::new(rpc_api.clone()), Arc::new(client.note_screener()), None);

    // Build two updates from the same client state.
    let block_from = client.get_sync_height().await.unwrap();
    let mut updates = vec![];
    for _ in 0..2 {
        let mut partial_mmr = client.get_current_partial_mmr().await.unwrap();
        let input = client.build_sync_input().await.unwrap();
        let block_header = client.get_latest_block_header().await.unwrap();
        let update = state_sync.sync_state(&block_header, &mut partial_mmr, input).await.unwrap();
        assert_eq!(update.block_from(), block_from);
        updates.push(update);
    }
    let stale_update = updates.pop().unwrap();
    let update = updates.pop().unwrap();

    let chain_tip = update.block_num();
    assert!(chain_tip > block_from);

    // The first update advances the store, so the second update is stale.
    client.apply_state_sync(update).await.unwrap();
    assert_eq!(client.get_sync_height().await.unwrap(), chain_tip);

    let err = client.apply_state_sync(stale_update).await.unwrap_err();
    assert!(
        matches!(
            err,
            ClientError::StoreError(StoreError::StaleUpdate(StaleUpdate::SyncHeightMismatch {
                block_from: from,
                sync_height,
            })) if from == block_from && sync_height == chain_tip
        ),
        "unexpected error: {err:?}"
    );
}

#[tokio::test]
async fn sync_state_tags() {
    // generate test client with a random store name
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    // Import first mockchain note as expected
    let expected_notes = rpc_api.get_available_notes();
    for tag in expected_notes.iter().map(|n| n.metadata().tag()) {
        client.add_note_tag(tag).await.unwrap();
    }

    // assert that we have no expected notes prior to syncing state
    assert!(client.get_input_notes(NoteFilter::Expected).await.unwrap().is_empty());

    // sync state The mockchain API has one public note and one private note, so in the end we will
    // have the public one in the client
    let sync_details = client.sync_state().await.unwrap();

    // verify that the client is synced to the latest block
    assert_eq!(
        sync_details.block_num,
        rpc_api.get_block_header_by_number(None, false).await.unwrap().0.block_num()
    );

    // as we are syncing with tags, the response should contain blocks for both notes
    assert_eq!(client.get_input_notes(NoteFilter::All).await.unwrap().len(), 2);
    // Only the public note is unspent; the private note is consumed externally, so its block is
    // pruned immediately after sync.
    assert_eq!(client.test_store().get_tracked_block_headers().await.unwrap().len(), 1);
}

#[tokio::test]
async fn get_latest_block_header_tracks_sync_height() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    client.sync_state().await.unwrap();

    let header = client
        .get_latest_block_header()
        .await
        .expect("a header should be stored at the sync height");

    assert_eq!(header.block_num(), client.get_sync_height().await.unwrap());
}

#[tokio::test]
async fn tags() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    // Assert that the store gets created with the tag 0 (used for notes consumable by any account)
    assert!(client.get_note_tags().await.unwrap().is_empty());

    // add a tag
    let tag_1: NoteTag = 1.into();
    let tag_2: NoteTag = 2.into();
    assert!(client.add_note_tag(tag_1).await.unwrap());
    assert!(client.add_note_tag(tag_2).await.unwrap());

    // verify that the tag is being tracked
    assert_eq!(client.get_note_tags().await.unwrap(), vec![tag_1, tag_2]);

    // attempt to add the same tag again
    assert!(!client.add_note_tag(tag_1).await.unwrap());

    // verify that the tag is still being tracked only once
    assert_eq!(client.get_note_tags().await.unwrap(), vec![tag_1, tag_2]);

    // Try removing non-existent tag
    let tag_4: NoteTag = 4.into();
    assert!(!client.remove_note_tag(tag_4).await.unwrap());

    // verify that the tracked tags are unchanged
    assert_eq!(client.get_note_tags().await.unwrap(), vec![tag_1, tag_2]);

    // remove second tag
    assert!(client.remove_note_tag(tag_1).await.unwrap());

    // verify that tag_1 is not tracked anymore
    assert_eq!(client.get_note_tags().await.unwrap(), vec![tag_2]);
}

#[tokio::test]
async fn mint_transaction() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    // Faucet account generation
    let faucet = client.insert_faucet(AccountType::Private).await.unwrap();

    client.sync_state().await.unwrap();

    // Test submitting a mint transaction
    let transaction_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet.id(), 5u64).unwrap(),
            AccountId::try_from(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1).unwrap(),
            miden_protocol::note::NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let transaction_result =
        Box::pin(client.execute_transaction(faucet.id(), transaction_request.clone()))
            .await
            .unwrap();
    let executed_tx = transaction_result.executed_transaction().clone();

    assert_eq!(executed_tx.account_patch().final_nonce(), Some(ONE));
}

#[tokio::test]
async fn mint_and_burn_non_fungible_transaction() {
    // generate test client with a random store name
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let faucet = client.insert_non_fungible_faucet(AccountType::Private).await.unwrap();
    let wallet = client.insert_wallet(AccountType::Private).await.unwrap();

    client.sync_state().await.unwrap();

    let user_data = b"token #1";
    let salt = Word::from([1, 2, 3, 4u32]);
    let commitment = NonFungibleFaucet::compute_asset_commitment(user_data, salt);
    let asset = NonFungibleAsset::from_parts(faucet.id(), commitment);

    // Mint the NFT to the wallet, and consume the mint note with the wallet.
    let mint_request = TransactionRequestBuilder::new()
        .build_mint_non_fungible_asset(asset, wallet.id(), NoteType::Private, client.rng())
        .unwrap();

    let mint_notes = mint_request.expected_output_own_notes();
    assert_eq!(mint_notes.len(), 1);
    let note_assets: Vec<Asset> = mint_notes[0].assets().iter().copied().collect();
    assert_eq!(note_assets, vec![Asset::from(asset)]);

    client
        .execute_tx_and_consume_output_notes(mint_request, faucet.id(), wallet.id())
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let wallet_account = client.get_account(wallet.id()).await.unwrap().unwrap();
    assert!(wallet_account.vault().assets().any(|vault_asset| vault_asset == asset.into()));

    let faucet_account = client.get_account(faucet.id()).await.unwrap().unwrap();
    assert_eq!(
        NonFungibleFaucet::get_asset_status(faucet_account.storage(), commitment).unwrap(),
        AssetStatus::Issued
    );

    // Send the NFT back to the faucet in a BURN note, and consume the note with the faucet.
    let burn_request = TransactionRequestBuilder::new()
        .build_burn_non_fungible_asset(asset, wallet.id(), client.rng())
        .unwrap();

    client
        .execute_tx_and_consume_output_notes(burn_request, wallet.id(), faucet.id())
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let wallet_account = client.get_account(wallet.id()).await.unwrap().unwrap();
    assert!(wallet_account.vault().assets().all(|vault_asset| vault_asset != asset.into()));

    let faucet_account = client.get_account(faucet.id()).await.unwrap().unwrap();
    assert_eq!(
        NonFungibleFaucet::get_asset_status(faucet_account.storage(), commitment).unwrap(),
        AssetStatus::Burned
    );
}

#[tokio::test]
async fn fetch_remote_non_fungible_faucet_symbol() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let public_faucet = client.insert_non_fungible_faucet(AccountType::Public).await.unwrap();
    let private_faucet = client.insert_non_fungible_faucet(AccountType::Private).await.unwrap();
    let wallet = client.insert_wallet(AccountType::Private).await.unwrap();

    client.sync_state().await.unwrap();

    // The node only knows a public account after a transaction of the account is committed.
    let user_data = b"token #1";
    let salt = Word::from([1, 2, 3, 4u32]);
    let commitment = NonFungibleFaucet::compute_asset_commitment(user_data, salt);
    let asset = NonFungibleAsset::from_parts(public_faucet.id(), commitment);
    let mint_request = TransactionRequestBuilder::new()
        .build_mint_non_fungible_asset(asset, wallet.id(), NoteType::Private, client.rng())
        .unwrap();
    Box::pin(client.submit_new_transaction(public_faucet.id(), mint_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let symbol = client
        .fetch_remote_non_fungible_faucet_symbol(public_faucet.id())
        .await
        .unwrap()
        .expect("the symbol of a public non-fungible faucet is fetched");
    assert_eq!(symbol, TokenSymbol::new("NFT").unwrap());

    // The node does not return the storage of a private account.
    let symbol = client
        .fetch_remote_non_fungible_faucet_symbol(private_faucet.id())
        .await
        .unwrap();
    assert!(symbol.is_none());

    // A public fungible faucet has no non-fungible symbol slot.
    let fungible_faucet = client.insert_faucet(AccountType::Public).await.unwrap();
    client
        .mint_and_consume(wallet.id(), fungible_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let symbol = client
        .fetch_remote_non_fungible_faucet_symbol(fungible_faucet.id())
        .await
        .unwrap();
    assert!(symbol.is_none());
}

#[tokio::test]
async fn import_note_validation() {
    // generate test client
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    // generate deterministic test data
    let available_notes = rpc_api.get_available_notes();
    let mut expected_note = None;
    let mut consumed_note = None;

    for note in &available_notes {
        let Some(public_note) = note.note() else { continue };
        let nullifiers = rpc_api
            .get_nullifier_commit_heights(
                BTreeSet::from([public_note.nullifier()]),
                note.inclusion_proof().location().block_num(),
            )
            .await
            .unwrap();

        let nullifier_consumed = nullifiers.get(&public_note.nullifier()).unwrap();
        if nullifier_consumed.is_some() {
            consumed_note = Some(note.clone());
        } else if expected_note.is_none() {
            expected_note = Some(note.clone());
        }

        if consumed_note.is_some() && expected_note.is_some() {
            break;
        }
    }

    let expected_note = expected_note.expect("expected to find at least one unconsumed note");
    let consumed_note = consumed_note.expect("expected to find at least one consumed note");

    client
        .import_notes(&[NoteFile::Committed {
            note: consumed_note.note().unwrap().clone(),
            proof: consumed_note.inclusion_proof().clone(),
        }])
        .await
        .unwrap();

    client
        .import_notes(&[NoteFile::ExpectedNote {
            details: expected_note.note().unwrap().into(),
            sync_hint: NoteSyncHint::new(0.into(), expected_note.note().unwrap().metadata().tag()),
        }])
        .await
        .unwrap();

    // The expected note was imported without metadata, so it's retrieved by its details commitment.
    let expected_note = Box::pin(client.get_input_notes(NoteFilter::DetailsCommitments(vec![
        expected_note.note().unwrap().details_commitment(),
    ])))
    .await
    .unwrap()
    .pop()
    .unwrap();

    // Retrieve the consumed note by its details commitment, which is stable across state
    // transitions.
    let consumed_note = client
        .get_input_notes(NoteFilter::DetailsCommitments(vec![
            consumed_note.note().unwrap().details_commitment(),
        ]))
        .await
        .unwrap()
        .pop()
        .unwrap();

    assert!(expected_note.inclusion_proof().is_none());
    assert!(consumed_note.is_consumed());
}

#[tokio::test]
async fn transaction_request_expiration() {
    let (mut client, _) = Box::pin(create_test_client()).await;
    client.sync_state().await.unwrap();

    let current_height = client.get_sync_height().await.unwrap();
    let faucet = client.insert_faucet(AccountType::Private).await.unwrap();

    let transaction_request = TransactionRequestBuilder::new()
        .expiration_delta(5)
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet.id(), 5u64).unwrap(),
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap(),
            miden_protocol::note::NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let transaction_result =
        Box::pin(client.execute_transaction(faucet.id(), transaction_request.clone()))
            .await
            .unwrap();

    let (_, tx_outputs, ..) = transaction_result.executed_transaction().clone().into_parts();

    assert_eq!(tx_outputs.expiration_block_num(), current_height + 5);
}

/// The expiration delta must bound every request it is set on, not only those that create notes. A
/// consume request has no output notes and therefore no `SendNotes` script, so the delta has to be
/// applied through a dedicated expiration script.
#[tokio::test]
async fn expiration_delta_applies_to_request_without_own_output_notes() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;
    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    client.sync_state().await.unwrap();

    let (_, note) = client.mint_note(wallet.id(), faucet.id(), NoteType::Private).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let current_height = client.get_sync_height().await.unwrap();
    let transaction_request = TransactionRequestBuilder::new()
        .expiration_delta(7)
        .build_consume_notes(vec![note])
        .unwrap();

    let transaction_result = Box::pin(client.execute_transaction(wallet.id(), transaction_request))
        .await
        .unwrap();

    assert_eq!(
        transaction_result.executed_transaction().expiration_block_num(),
        current_height + 7
    );
}

#[tokio::test]
async fn import_processing_note_returns_error() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;
    client.sync_state().await.unwrap();

    let account = client.insert_wallet(AccountType::Private).await.unwrap();

    // Faucet account generation
    let faucet = client.insert_faucet(AccountType::Private).await.unwrap();

    // Test submitting a mint transaction
    let transaction_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet.id(), 5u64).unwrap(),
            account.id(),
            miden_protocol::note::NoteType::Public,
            client.rng(),
        )
        .unwrap();

    Box::pin(client.submit_new_transaction(faucet.id(), transaction_request.clone()))
        .await
        .unwrap();

    let note_id = transaction_request.expected_output_own_notes().pop().unwrap().id();
    let note = client.get_input_note(note_id).await.unwrap().unwrap();

    let input = [(note.try_into().unwrap(), None)];
    let consume_note_request = TransactionRequestBuilder::new().input_notes(input).build().unwrap();
    Box::pin(client.submit_new_transaction(account.id(), consume_note_request))
        .await
        .unwrap();

    let processing_notes = client.get_input_notes(NoteFilter::Processing).await.unwrap();

    assert!(matches!(
        client
            .import_notes(&[NoteFile::NoteId(
                processing_notes[0].id().expect("processing note has metadata so id() is Some")
            )])
            .await
            .unwrap_err(),
        ClientError::NoteImportError { .. }
    ));
}

#[tokio::test]
async fn note_without_asset() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    // A faucet with no wallet component, so the zero-asset note below goes through the faucet
    // interface instead of being accepted by a wallet component's send path. The standard faucet
    // setup carries a basic wallet, so the account is built here instead.
    let (auth, key) = auth_component(ECDSA_K256_KECCAK_SCHEME_ID).unwrap();
    let (faucet_component, policy_manager) = fungible_faucet_component().unwrap();
    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);
    let faucet_account = AccountBuilder::new(init_seed)
        .account_type(AccountType::Private)
        .with_component(auth)
        .with_component(faucet_component)
        .with_components(policy_manager)
        .build_with_schema_commitment()
        .unwrap();

    let (faucet, _) = client
        .insert_account(AccountSetup::prebuilt(faucet_account, key))
        .await
        .unwrap();

    let wallet = client.insert_wallet(AccountType::Private).await.unwrap();

    client.sync_state().await.unwrap();

    // Create note without assets
    let serial_num = client.rng().random::<Word>();
    let recipient = P2idNoteStorage::new(wallet.id()).into_recipient(serial_num);
    let tag = NoteTag::with_account_target(wallet.id());
    let metadata = PartialNoteMetadata::new(wallet.id(), NoteType::Private).with_tag(tag);
    let vault = NoteAssets::new(vec![]).unwrap();

    let note = Note::new(vault.clone(), metadata, recipient.clone());

    // Create and execute transaction
    let transaction_request =
        TransactionRequestBuilder::new().own_output_notes(vec![note]).build().unwrap();

    let transaction =
        Box::pin(client.execute_transaction(wallet.id(), transaction_request.clone())).await;

    assert!(transaction.is_ok());

    // Create the same transaction for the faucet
    let metadata = PartialNoteMetadata::new(faucet.id(), NoteType::Private).with_tag(tag);
    let note = Note::new(vault, metadata, recipient);

    let transaction_request =
        TransactionRequestBuilder::new().own_output_notes(vec![note]).build().unwrap();

    let error = Box::pin(client.submit_new_transaction(faucet.id(), transaction_request))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ClientError::TransactionRequestError(
            TransactionRequestError::SendNotesTransactionScriptError(
                SendNotesTransactionScriptError::FaucetNoteUnexpectedNumAssets
            )
        )
    ));

    let error = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![], faucet.id(), wallet.id()),
            NoteType::Public,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::P2IDNoteWithoutAsset));

    let error = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(
                vec![Asset::from(FungibleAsset::new(faucet.id(), 0).unwrap())],
                faucet.id(),
                wallet.id(),
            ),
            NoteType::Public,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::P2IDNoteWithoutAsset));

    // Minting emits a P2ID note as well, so a zero-amount mint is turned away the same way.
    let error = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet.id(), 0).unwrap(),
            wallet.id(),
            NoteType::Public,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::P2IDNoteWithoutAsset));
}

#[tokio::test]
async fn swap_note_with_zero_asset() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    client.sync_state().await.unwrap();

    // A swap exchanges the offered asset for the requested one, and filling it emits a P2ID payback
    // carrying the requested asset, so neither side may be zero.
    let other_faucet = client.insert_faucet(AccountType::Private).await.unwrap();

    let zero_asset = Asset::from(FungibleAsset::new(faucet.id(), 0).unwrap());
    let some_asset = Asset::from(FungibleAsset::new(other_faucet.id(), 100).unwrap());

    let error = TransactionRequestBuilder::new()
        .build_swap(
            &SwapTransactionData::new(wallet.id(), zero_asset, some_asset),
            NoteType::Public,
            NoteType::Private,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::SwapNoteWithZeroAsset("offered")));

    let error = TransactionRequestBuilder::new()
        .build_swap(
            &SwapTransactionData::new(wallet.id(), some_asset, zero_asset),
            NoteType::Public,
            NoteType::Private,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::SwapNoteWithZeroAsset("requested")));

    // PSWAP carries the same exchange, fungible on both sides.
    let zero = FungibleAsset::new(faucet.id(), 0).unwrap();
    let some = FungibleAsset::new(other_faucet.id(), 100).unwrap();

    let error = TransactionRequestBuilder::new()
        .build_pswap_create(
            &PswapTransactionData::new(wallet.id(), zero, some),
            NoteType::Public,
            NoteType::Private,
            None,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::SwapNoteWithZeroAsset("offered")));

    let error = TransactionRequestBuilder::new()
        .build_pswap_create(
            &PswapTransactionData::new(wallet.id(), some, zero),
            NoteType::Public,
            NoteType::Private,
            None,
            client.rng(),
        )
        .unwrap_err();

    assert!(matches!(error, TransactionRequestError::SwapNoteWithZeroAsset("requested")));
}

#[tokio::test]
async fn execute_program() {
    let (mut client, _) = Box::pin(create_test_client()).await;
    let _ = client.sync_state().await.unwrap();

    let wallet = client.insert_wallet(AccountType::Private).await.unwrap();

    let code = "
        use miden::core::sys

        @transaction_script
        pub proc main
            push.16
            repeat.16
                dup push.1 sub
            end
            exec.sys::truncate_stack
        end
        ";

    let tx_script = client.code_builder().compile_tx_script(code).unwrap();

    let output_stack = Box::pin(client.execute_program(
        wallet.id(),
        tx_script,
        AdviceInputs::default(),
        BTreeMap::new(),
    ))
    .await
    .unwrap();

    let mut expected_stack = [Felt::from(0u32); 16];
    for (i, element) in expected_stack.iter_mut().enumerate() {
        *element = Felt::new_unchecked(i as u64);
    }

    assert_eq!(output_stack, expected_stack);
}

#[tokio::test]
async fn real_note_roundtrip() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;
    let wallet = client.insert_wallet(AccountType::Private).await.unwrap();
    let faucet = client.insert_faucet(AccountType::Private).await.unwrap();

    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Test submitting a mint transaction
    let transaction_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet.id(), 5u64).unwrap(),
            wallet.id(),
            miden_protocol::note::NoteType::Public,
            client.rng(),
        )
        .unwrap();

    let note_id = transaction_request.expected_output_own_notes().pop().unwrap().id();
    Box::pin(client.submit_new_transaction(faucet.id(), transaction_request))
        .await
        .unwrap();

    let note = client.get_input_note(note_id).await.unwrap().unwrap();
    assert!(matches!(note.state(), &InputNoteState::Expected(_)));

    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let note = client.get_input_note(note_id).await.unwrap().unwrap();
    assert!(matches!(note.state(), &InputNoteState::Committed(_)));

    // Consume note
    let transaction_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone().try_into().unwrap()])
        .unwrap();

    Box::pin(client.submit_new_transaction(wallet.id(), transaction_request))
        .await
        .unwrap();

    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let note = client.get_input_note(note_id).await.unwrap().unwrap();
    assert!(matches!(note.state(), &InputNoteState::ConsumedAuthenticatedLocal(_)));
}

#[tokio::test]
async fn added_notes() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let faucet_account_header = client.insert_faucet(AccountType::Private).await.unwrap();

    // Mint some asset for an account not tracked by the client. It should not be stored as an input
    // note afterwards since it is not being tracked by the client
    let fungible_asset = FungibleAsset::new(faucet_account_header.id(), MINT_AMOUNT).unwrap();
    let tx_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            fungible_asset,
            AccountId::try_from(ACCOUNT_ID_REGULAR).unwrap(),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();
    println!("Running Mint tx...");
    Box::pin(client.submit_new_transaction(faucet_account_header.id(), tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that no new notes were added
    println!("Fetching Committed Notes...");
    let notes = client.get_input_notes(NoteFilter::Committed).await.unwrap();
    assert!(notes.is_empty());
}

#[tokio::test]
async fn p2id_transfer() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // First Mint necessary token
    client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client
        .assert_account_has_single_asset(from_account_id, faucet_account_id, MINT_AMOUNT)
        .await;

    // Do a transfer from first account to second account
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    println!("Running P2ID tx...");
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let note = tx_request.expected_output_own_notes().pop().unwrap();
    Box::pin(client.submit_new_transaction(from_account_id, tx_request))
        .await
        .unwrap();

    // Check that a note tag started being tracked for this note.
    assert!(
        client
            .get_note_tags()
            .await
            .unwrap()
            .into_iter()
            .any(|tag| tag.source == NoteTagSource::Note(note.details_commitment()))
    );

    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that the tag is not longer being tracked
    assert!(
        !client
            .get_note_tags()
            .await
            .unwrap()
            .into_iter()
            .any(|tag| tag.source == NoteTagSource::Note(note.details_commitment()))
    );

    // Check that note is committed for the second account to consume
    println!("Fetching Committed Notes...");
    let notes = client.get_input_notes(NoteFilter::Committed).await.unwrap();
    assert!(!notes.is_empty());

    // Consume P2ID note
    println!("Consuming Note...");
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![notes[0].clone().try_into().unwrap()])
        .unwrap();
    Box::pin(client.submit_new_transaction(to_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Ensure we have nothing else to consume
    let current_notes = client.get_input_notes(NoteFilter::Committed).await.unwrap();
    assert!(current_notes.is_empty());

    let status = client.account_reader(from_account_id).status().await.unwrap();

    // The seed should not be retrieved due to the account not being new
    assert!(!status.is_new() && status.seed().is_none());

    // Validate the transferred amounts
    let from_balance = client
        .account_reader(from_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(from_balance, AssetAmount::new(MINT_AMOUNT - TRANSFER_AMOUNT).unwrap());

    let to_balance = client
        .account_reader(to_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(to_balance, AssetAmount::new(TRANSFER_AMOUNT).unwrap());

    client
        .assert_note_cannot_be_consumed_twice(to_account_id, notes[0].clone().try_into().unwrap())
        .await;
}

#[tokio::test]
async fn input_note_reader_finds_externally_consumed_notes() {
    let sender_id: AccountId = ACCOUNT_ID_PRIVATE_SENDER.try_into().unwrap();
    let faucet_id: AccountId = ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET.try_into().unwrap();

    // Build a MockChain with a sender, consumer, and a P2ID note from sender to consumer.
    let mut builder = MockChainBuilder::new();
    let consumer = builder.add_existing_mock_account(miden_testing::Auth::IncrNonce).unwrap();
    let consumer_id = consumer.id();

    let asset = Asset::from(FungibleAsset::new(faucet_id, 100u64).unwrap());
    let p2id_note = builder
        .add_p2id_note(sender_id, consumer_id, &[asset], NoteType::Public)
        .unwrap();
    let p2id_details_commitment = p2id_note.details_commitment();
    let p2id_tag = p2id_note.metadata().tag();

    let mut chain = builder.build().unwrap();
    // Block 1: makes the note consumable.
    chain.prove_next_block().unwrap();

    // Consumer consumes the note directly on the chain (bypassing any client).
    let tx = Box::pin(
        chain
            .build_transaction(miden_testing::MockTransactionInput::Account(consumer.clone()))
            .unauthenticated_input_note(p2id_note.clone())
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    chain.add_pending_executed_transaction(&tx).unwrap();
    // Block 2: includes the consume transaction.
    chain.prove_next_block().unwrap();

    // Build a client backed by this chain.
    let mock_rpc = MockRpcApi::new(chain);

    let mut client = mock_client_builder(Arc::new(mock_rpc)).await.build().await.unwrap();

    // Register the consumer account so sync_transactions returns its transactions.
    client.add_account(&consumer, false).await.unwrap();

    // Import the P2ID note as an input note so the client tracks it. The tag lets the import
    // resolve the note's on-chain commitment (and thus its metadata) so it can later be matched
    // when the external consumer's nullifier appears during sync.
    let note_file = NoteFile::ExpectedNote {
        details: p2id_note.into(),
        sync_hint: NoteSyncHint::new(BlockNumber::from(0u32), p2id_tag),
    };
    client.import_notes(&[note_file]).await.unwrap();

    // Sync: the client should discover the note was consumed externally by the tracked account.
    client.sync_state().await.unwrap();

    // Retrieve the note by its details commitment, which is stable across state transitions.
    let input_note = client
        .get_input_notes(NoteFilter::DetailsCommitments(vec![p2id_details_commitment]))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        matches!(input_note.state(), InputNoteState::ConsumedExternal(..)),
        "Note should be in ConsumedExternal state, got: {}",
        input_note.state(),
    );
    assert_eq!(
        input_note.consumer_account(),
        Some(consumer_id),
        "consumer_account should be set to the tracked account that consumed the note",
    );

    // InputNoteReader should surface the externally-consumed note.
    let mut reader = client.input_note_reader(consumer_id);
    let mut collected = Vec::new();
    while let Some(n) = reader.next().await.unwrap() {
        collected.push(n);
    }

    assert_eq!(
        collected.len(),
        1,
        "InputNoteReader should return the externally-consumed note for the tracked consumer",
    );
    assert_eq!(collected[0].details_commitment(), p2id_details_commitment);
    assert_eq!(collected[0].consumer_account(), Some(consumer_id));
}

// Regression: importing an already-consumed public note by id must leave a record that is findable
// by its `NoteId` (not only by details commitment). The consumed record retains its metadata, so it
// keeps a resolvable id.
#[tokio::test]
async fn import_by_id_already_consumed_note_is_findable_by_id() {
    let sender_id: AccountId = ACCOUNT_ID_PRIVATE_SENDER.try_into().unwrap();
    let faucet_id: AccountId = ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET.try_into().unwrap();

    // Build a MockChain with a consumer and a PUBLIC P2ID note from sender to consumer.
    let mut builder = MockChainBuilder::new();
    let consumer = builder.add_existing_mock_account(miden_testing::Auth::IncrNonce).unwrap();
    let consumer_id = consumer.id();

    let asset = Asset::from(FungibleAsset::new(faucet_id, 100u64).unwrap());
    let p2id_note = builder
        .add_p2id_note(sender_id, consumer_id, &[asset], NoteType::Public)
        .unwrap();
    let note_id = p2id_note.id();
    let details_commitment = p2id_note.details_commitment();

    let mut chain = builder.build().unwrap();
    // Block 1: makes the note consumable.
    chain.prove_next_block().unwrap();

    // Consumer consumes the note directly on the chain (bypassing any client).
    let tx = Box::pin(
        chain
            .build_transaction(miden_testing::MockTransactionInput::Account(consumer.clone()))
            .unauthenticated_input_note(p2id_note.clone())
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    chain.add_pending_executed_transaction(&tx).unwrap();
    // Block 2: includes the consume transaction (note is now spent on-chain).
    chain.prove_next_block().unwrap();

    // Build a client backed by this chain. This client never saw the note before.
    let mock_rpc = MockRpcApi::new(chain);

    let mut client = mock_client_builder(Arc::new(mock_rpc)).await.build().await.unwrap();

    // Import the already-consumed public note by id.
    let returned = client.import_notes(&[NoteFile::NoteId(note_id)]).await.unwrap();
    assert_eq!(returned.len(), 1, "import returns the note's details commitment");

    // The consumed record keeps its NoteId, so it is findable by an id-based filter.
    let by_id = client.get_input_notes(NoteFilter::List(vec![note_id])).await.unwrap();
    assert_eq!(by_id.len(), 1, "consumed note must be findable by NoteId");
    assert_eq!(by_id[0].id(), Some(note_id));
    assert!(by_id[0].is_consumed());

    // It remains findable by details commitment too.
    let by_commitment = client
        .get_input_notes(NoteFilter::DetailsCommitments(vec![details_commitment]))
        .await
        .unwrap();
    assert_eq!(by_commitment.len(), 1);
}

/// Builds a chain with two blocks relevant to a tracked account (blocks 1 and 4) and a client
/// synced up to block 4 with `prune_interval` configured. Returns the consuming pieces needed to
/// make block 4 irrelevant on demand.
async fn setup_prunable_block_scenario(
    prune_interval: Option<u32>,
) -> (TestClient, MockRpcApi, AccountId, Note) {
    let mut builder = MockChainBuilder::new();
    let mock_account = builder.add_existing_mock_account(miden_testing::Auth::IncrNonce).unwrap();

    let note_first = NoteBuilder::new(mock_account.id(), ChaCha20Rng::seed_from_u64(0))
        .note_type(NoteType::Public)
        .tag(NoteTag::new(0).into())
        .build()
        .unwrap();
    let note_second = NoteBuilder::new(mock_account.id(), ChaCha20Rng::seed_from_u64(1))
        .note_type(NoteType::Public)
        .tag(NoteTag::new(0).into())
        .build()
        .unwrap();

    let spawn_note_1 = builder.add_spawn_note(std::slice::from_ref(&note_first)).unwrap();
    let spawn_note_2 = builder.add_spawn_note(std::slice::from_ref(&note_second)).unwrap();

    let mut chain = builder.build().unwrap();

    // Block 1: create the first unspent note (keeps block 1 permanently relevant).
    let tx = Box::pin(
        chain
            .build_transaction(MockTransactionInput::AccountId(mock_account.id()))
            .unauthenticated_input_note(spawn_note_1)
            .expected_output_notes(vec![RawOutputNote::Full(note_first)])
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    chain.add_pending_executed_transaction(&tx).unwrap();
    chain.prove_next_block().unwrap();

    // Blocks 2 and 3: advance the chain without changing tracked notes.
    chain.prove_next_block().unwrap();
    chain.prove_next_block().unwrap();

    // Block 4: create the second note, which the caller will later consume to make block 4
    // irrelevant.
    let tx = Box::pin(
        chain
            .build_transaction(MockTransactionInput::AccountId(mock_account.id()))
            .unauthenticated_input_note(spawn_note_2)
            .expected_output_notes(vec![RawOutputNote::Full(note_second.clone())])
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    chain.add_pending_executed_transaction(&tx).unwrap();
    chain.prove_next_block().unwrap();

    let mock_rpc = MockRpcApi::new(chain);

    let mut client = mock_client_builder(Arc::new(mock_rpc.clone()))
        .await
        .irrelevant_block_prune_interval(prune_interval)
        .build()
        .await
        .unwrap();
    client.add_note_tag(NoteTag::new(0)).await.unwrap();

    client.sync_state().await.unwrap();
    assert_eq!(
        client.test_store().get_tracked_block_headers().await.unwrap().len(),
        2,
        "setup precondition: two relevant blocks tracked",
    );

    (TestClient::from(client), mock_rpc, mock_account.id(), note_second)
}

/// Consumes `note` against `account_id` on the mocked chain and proves the resulting block, so the
/// block that originally carried the note becomes irrelevant from the client's perspective.
async fn consume_note_and_prove(mock_rpc: &MockRpcApi, account_id: AccountId, note: Note) {
    let tx = {
        let tx_context = mock_rpc
            .mock_chain
            .write()
            .build_transaction(MockTransactionInput::AccountId(account_id))
            .unauthenticated_input_note(note)
            .build()
            .unwrap();
        Box::pin(tx_context.execute()).await.unwrap()
    };
    mock_rpc.mock_chain.write().add_pending_executed_transaction(&tx).unwrap();
    mock_rpc.prove_block();
}

#[tokio::test]
async fn irrelevant_block_pruning_respects_sync_interval() {
    let (mut client, mock_rpc, account_id, note_second) =
        setup_prunable_block_scenario(Some(2)).await;

    consume_note_and_prove(&mock_rpc, account_id, note_second).await;

    client.sync_state().await.unwrap();
    assert_eq!(
        client.test_store().get_tracked_block_headers().await.unwrap().len(),
        2,
        "pruning should be deferred until the configured sync interval elapses",
    );

    mock_rpc.prove_block();
    client.sync_state().await.unwrap();
    assert_eq!(
        client.test_store().get_tracked_block_headers().await.unwrap().len(),
        1,
        "the irrelevant block should be pruned once the sync interval is reached",
    );
}

#[tokio::test]
async fn irrelevant_block_pruning_disabled_when_interval_is_none() {
    let (mut client, mock_rpc, account_id, note_second) = setup_prunable_block_scenario(None).await;

    consume_note_and_prove(&mock_rpc, account_id, note_second).await;

    // With pruning disabled, both tracked blocks must remain across repeated syncs.
    for _ in 0..5 {
        mock_rpc.prove_block();
        client.sync_state().await.unwrap();
        assert_eq!(
            client.test_store().get_tracked_block_headers().await.unwrap().len(),
            2,
            "no pruning should occur when the prune interval is None",
        );
    }
}

#[tokio::test]
async fn p2id_transfer_failing_not_enough_balance() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // First Mint necessary token
    client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Do a transfer from first account to second account
    let asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT + 1).unwrap();
    println!("Running P2ID tx...");
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();
    client
        .execute_failing_tx(
            from_account_id,
            tx_request,
            ClientError::AssetError(
                miden_protocol::errors::AssetError::FungibleAssetAmountNotSufficient {
                    minuend: MINT_AMOUNT,
                    subtrahend: MINT_AMOUNT + 1,
                },
            ),
        )
        .await;
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn p2ide_transfer_consumed_by_target() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // First Mint necessary token
    let note = client
        .mint_note(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap()
        .1;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that the note is not consumed by the target account
    assert!(matches!(
        client.get_input_note(note.id()).await.unwrap().unwrap().state(),
        InputNoteState::Committed { .. }
    ));

    client
        .consume_notes(from_account_id, core::slice::from_ref(&note))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client
        .assert_account_has_single_asset(from_account_id, faucet_account_id, MINT_AMOUNT)
        .await;

    // Check that the note is consumed by the target account
    let input_note = client.get_input_note(note.id()).await.unwrap().unwrap();
    assert!(matches!(input_note.state(), InputNoteState::ConsumedAuthenticatedLocal { .. }));
    if let InputNoteState::ConsumedAuthenticatedLocal(ConsumedAuthenticatedLocalNoteState {
        submission_data,
        ..
    }) = input_note.state()
    {
        assert_eq!(submission_data.consumer_account, from_account_id);
    } else {
        panic!("Note should be consumed");
    }

    // Do a transfer from first account to second account with Recall. In this situation we'll do
    // the happy path where the `to_account_id` consumes the note
    let from_account_balance = client
        .account_reader(from_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    let to_account_balance = client
        .account_reader(to_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    let current_block_num = client.get_sync_height().await.unwrap();
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    println!("Running P2IDE tx...");
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
                .with_reclaim_height(current_block_num + RECALL_HEIGHT_DELTA),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    Box::pin(client.submit_new_transaction(from_account_id, tx_request.clone()))
        .await
        .unwrap();

    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that note is committed for the second account to consume
    let notes = client.get_input_notes(NoteFilter::Committed).await.unwrap();
    assert!(!notes.is_empty());

    // Make the `to_account_id` consume P2IDE note
    let note = tx_request.expected_output_own_notes().pop().unwrap();
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    Box::pin(client.submit_new_transaction(to_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let from_status = client.account_reader(from_account_id).status().await.unwrap();
    // The seed should not be retrieved due to the account not being new
    assert!(!from_status.is_new() && from_status.seed().is_none());

    // Validate the transferred amounts
    let new_from_balance = client
        .account_reader(from_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(
        new_from_balance,
        (from_account_balance - AssetAmount::new(TRANSFER_AMOUNT).unwrap()).unwrap()
    );

    let new_to_balance = client
        .account_reader(to_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(
        new_to_balance,
        (to_account_balance + AssetAmount::new(TRANSFER_AMOUNT).unwrap()).unwrap()
    );

    client.assert_note_cannot_be_consumed_twice(to_account_id, note).await;
}

#[tokio::test]
async fn p2ide_transfer_consumed_by_sender() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // First Mint necessary token
    client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Do a transfer from first account to second account with Recall. In this situation we'll do
    // the happy path where the `to_account_id` consumes the note
    let from_account_balance = client
        .account_reader(from_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    let current_block_num = client.get_sync_height().await.unwrap();
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    println!("Running P2IDE tx...");
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
                .with_reclaim_height(current_block_num + RECALL_HEIGHT_DELTA),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();
    Box::pin(client.submit_new_transaction(from_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that note is committed
    println!("Fetching Committed Notes...");
    let notes = client.get_input_notes(NoteFilter::Committed).await.unwrap();
    assert!(!notes.is_empty());

    // Check that it's still too early to consume
    println!("Consuming Note (too early)...");
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![notes[0].clone().try_into().unwrap()])
        .unwrap();
    let transaction_execution_result =
        Box::pin(client.execute_transaction(from_account_id, tx_request)).await;
    assert!(transaction_execution_result.is_err_and(|err| {
        matches!(
            err,
            ClientError::TransactionExecutorError(
                TransactionExecutorError::TransactionProgramExecutionFailed(_)
            )
        )
    }));

    // Wait to consume with the sender account
    println!("Waiting for note to be consumable by sender");
    mock_rpc_api.advance_blocks(RECALL_HEIGHT_DELTA);
    client.sync_state().await.unwrap();

    // Consume the note with the sender account
    println!("Consuming Note...");
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![notes[0].clone().try_into().unwrap()])
        .unwrap();
    Box::pin(client.submit_new_transaction(from_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let from_status = client.account_reader(from_account_id).status().await.unwrap();
    // The seed should not be retrieved due to the account not being new
    assert!(!from_status.is_new() && from_status.seed().is_none());

    // Validate the sender hasn't lost funds
    let new_from_balance = client
        .account_reader(from_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(new_from_balance, from_account_balance);

    // Validate the target has no funds
    let to_balance = client
        .account_reader(to_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(to_balance, AssetAmount::ZERO);

    // Check that the target can't consume the note anymore
    client
        .assert_note_cannot_be_consumed_twice(to_account_id, notes[0].clone().try_into().unwrap())
        .await;
}

#[tokio::test]
async fn p2ide_timelocked() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // First Mint necessary token
    client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Public)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let current_block_num = client.get_sync_height().await.unwrap();

    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
                .with_timelock_height(current_block_num + RECALL_HEIGHT_DELTA)
                .with_reclaim_height(current_block_num),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();
    let note = tx_request.expected_output_own_notes().pop().unwrap();

    Box::pin(client.submit_new_transaction(from_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that it's still too early to consume by both accounts
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    let results = [
        Box::pin(client.execute_transaction(from_account_id, tx_request.clone())).await,
        Box::pin(client.execute_transaction(to_account_id, tx_request)).await,
    ];
    assert!(results.iter().all(|result| {
        result.as_ref().is_err_and(|err| {
            matches!(
                err,
                ClientError::TransactionExecutorError(
                    TransactionExecutorError::TransactionProgramExecutionFailed(_)
                )
            )
        })
    }));

    // Wait to consume with the target account
    mock_rpc_api.advance_blocks(RECALL_HEIGHT_DELTA);
    client.sync_state().await.unwrap();

    // Consume the note with the target account
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    Box::pin(client.submit_new_transaction(to_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let target_balance = client
        .account_reader(to_account_id)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(target_balance, AssetAmount::new(TRANSFER_AMOUNT).unwrap());
}

#[tokio::test]
async fn get_consumable_notes() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // No consumable notes initially
    assert!(Box::pin(client.get_consumable_notes(None)).await.unwrap().is_empty());

    // First Mint necessary token
    let note = client
        .mint_note(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap()
        .1;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that note is consumable by the account that minted
    assert!(!Box::pin(client.get_consumable_notes(None)).await.unwrap().is_empty());
    assert!(
        !Box::pin(client.get_consumable_notes(Some(from_account_id)))
            .await
            .unwrap()
            .is_empty()
    );
    assert!(
        Box::pin(client.get_consumable_notes(Some(to_account_id)))
            .await
            .unwrap()
            .is_empty()
    );

    client.consume_notes(from_account_id, &[note]).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // After consuming there are no more consumable notes
    assert!(Box::pin(client.get_consumable_notes(None)).await.unwrap().is_empty());

    // Do a transfer from first account to second account
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    println!("Running P2IDE tx...");
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], from_account_id, to_account_id)
                .with_reclaim_height(100.into()),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    Box::pin(client.submit_new_transaction(from_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that note is consumable by both accounts
    let consumable_notes = Box::pin(client.get_consumable_notes(None)).await.unwrap();
    let relevant_accounts = &consumable_notes.first().unwrap().1;
    assert_eq!(relevant_accounts.len(), 2);
    let from_consumable =
        Box::pin(client.get_consumable_notes(Some(from_account_id))).await.unwrap();
    assert!(!from_consumable.is_empty());
    for (_, relevances) in &from_consumable {
        let accounts: Vec<_> = relevances.iter().map(|(id, _)| *id).collect();
        assert_eq!(accounts, vec![from_account_id]);
    }

    let to_consumable = Box::pin(client.get_consumable_notes(Some(to_account_id))).await.unwrap();
    assert!(!to_consumable.is_empty());
    for (_, relevances) in &to_consumable {
        let accounts: Vec<_> = relevances.iter().map(|(id, _)| *id).collect();
        assert_eq!(accounts, vec![to_account_id]);
    }

    // Check that the note is only consumable after block 100 for the account that sent the
    // transaction
    let from_account_relevance = &relevant_accounts
        .iter()
        .find(|relevance| relevance.0 == from_account_id)
        .unwrap()
        .1;
    match from_account_relevance {
        NoteConsumptionStatus::ConsumableAfter(value) => {
            assert_eq!(value, &(100u32.into()));
        },
        _ => panic!("Unexpected NoteConsumptionStatus"),
    }

    // Check that the note is always consumable for the account that received the transaction
    let to_account_relevance = &relevant_accounts
        .iter()
        .find(|relevance| relevance.0 == to_account_id)
        .unwrap()
        .1;

    match to_account_relevance {
        NoteConsumptionStatus::Consumable
        | NoteConsumptionStatus::ConsumableAfter(..)
        | NoteConsumptionStatus::ConsumableWithAuthorization => {},
        _ => panic!("Unexpected NoteConsumptionStatus"),
    }
}

/// A note script that only the account whose ID is in the note's storage can consume. It is not a
/// standard note script and its consumability cannot be determined statically, so the screener
/// falls back to a trial transaction per (account, note) pair, which is the path the
/// execution-input cache serves. Being account-bound, its verdict differs per tracked account, so
/// serving one account's execution inputs for another changes the screening result.
const TARGET_BOUND_NOTE_SCRIPT: &str = r#"
    use miden::protocol::active_account
    use miden::protocol::account_id
    use miden::protocol::active_note

    @note_script
    pub proc main
        # drop the note arguments
        dropw

        # write the note storage to memory starting at address 0
        push.0 exec.active_note::get_storage
        # => [num_storage_items]

        # this script expects exactly the 2 storage items of an account id (suffix, prefix)
        eq.2 assert.err="target-bound note expects exactly 2 storage items"
        # => []

        # address 0 holds the suffix and address 1 the prefix, so load the prefix first to leave
        # [suffix, prefix] on the stack
        mem_load.1 mem_load.0
        # => [target_account_id_suffix, target_account_id_prefix]

        exec.active_account::get_id
        # => [account_id_suffix, account_id_prefix, target_suffix, target_prefix]

        exec.account_id::eq assert.err="consumer is not the note's target account"
        # => []
    end
"#;

/// Screens committed notes that only one of the three tracked accounts can consume, so the
/// screening result depends on which account's state each trial execution runs against. The
/// execution inputs memoized across the pass must therefore stay separated per account: serving one
/// account's inputs for another changes which accounts are reported as able to consume.
#[tokio::test]
async fn note_screening_reports_only_the_account_bound_by_the_note() {
    use std::collections::BTreeSet;

    use miden_client::note::Note;
    use miden_client::store::InputNoteRecord;
    use miden_client::store::input_note_states::CommittedNoteState;
    use miden_protocol::account::AccountId;
    use miden_protocol::crypto::merkle::SparseMerklePath;
    use miden_protocol::note::{NoteDetails, NoteId, NoteInclusionProof};

    const NOTE_COUNT: usize = 3;

    let (mut client, _mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_wallet, _second_wallet, faucet) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let target = first_wallet.id();
    let faucet_id = faucet.id();

    let script = client.code_builder().compile_note_script(TARGET_BOUND_NOTE_SCRIPT).unwrap();

    // Screening an unauthenticated note does not verify the inclusion proof, so a dummy proof and
    // an empty block note root are enough to make the records committed.
    let block_num = client.get_sync_height().await.unwrap();
    let dummy_proof = NoteInclusionProof::new(block_num, 0, SparseMerklePath::default()).unwrap();

    let mut records = Vec::with_capacity(NOTE_COUNT);
    let mut expected_ids = BTreeSet::new();
    for i in 0..NOTE_COUNT {
        let note = NoteBuilder::new(faucet_id, ChaCha20Rng::seed_from_u64(i as u64))
            .script(script.clone())
            .note_storage([target.suffix(), target.prefix().as_felt()])
            .unwrap()
            .build()
            .unwrap();
        expected_ids.insert(note.id());

        let metadata = *note.metadata();
        let attachments = note.attachments().clone();
        let details = NoteDetails::from(note);
        let state = CommittedNoteState {
            metadata,
            inclusion_proof: dummy_proof.clone(),
            block_note_root: EMPTY_WORD,
        }
        .into();
        records.push(InputNoteRecord::new(details, attachments, None, state));
    }
    client.test_store().upsert_input_notes(&records).await.unwrap();

    let notes = records
        .into_iter()
        .map(TryInto::try_into)
        .collect::<Result<Vec<Note>, _>>()
        .unwrap();

    let screened = Box::pin(client.note_screener().get_batch_consumability(&notes)).await.unwrap();

    assert_eq!(screened.keys().copied().collect::<BTreeSet<NoteId>>(), expected_ids);
    for relevances in screened.values() {
        let accounts: Vec<AccountId> = relevances.iter().map(|(id, _)| *id).collect();
        assert_eq!(accounts, vec![target]);
    }
}

/// A public note that carries a tracked account's tag but no tracked account can consume is
/// discarded, while the same note is kept once the user adds its tag.
#[tokio::test]
async fn note_screening_is_skipped_for_user_tags() {
    let (mut client, _mock_rpc_api) = Box::pin(create_test_client()).await;
    let (wallet, ..) = client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let account_tag = client
        .test_store()
        .get_account_note_tags()
        .await
        .unwrap()
        .into_iter()
        .find(|record| record.source == NoteTagSource::Account(wallet.id()))
        .unwrap()
        .tag;

    let untracked = AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
    let script = client.code_builder().compile_note_script(TARGET_BOUND_NOTE_SCRIPT).unwrap();
    let note = NoteBuilder::new(untracked, ChaCha20Rng::seed_from_u64(0))
        .script(script)
        .note_storage([untracked.suffix(), untracked.prefix().as_felt()])
        .unwrap()
        .tag(account_tag.as_u32())
        .build()
        .unwrap();

    let block_num = client.get_sync_height().await.unwrap();
    let proof = NoteInclusionProof::new(block_num, 0, SparseMerklePath::default()).unwrap();
    let committed = CommittedNote::new(note.id(), *note.metadata(), proof.clone());
    let state = CommittedNoteState {
        metadata: *note.metadata(),
        inclusion_proof: proof,
        block_note_root: EMPTY_WORD,
    }
    .into();
    let record = InputNoteRecord::new(
        NoteDetails::from(note.clone()),
        note.attachments().clone(),
        None,
        state,
    );

    let screener = client.note_screener();
    let action = Box::pin(screener.on_note_received(committed.clone(), Some(record.clone())))
        .await
        .unwrap();
    assert!(matches!(action, NoteUpdateAction::Discard));

    client.add_note_tag(account_tag).await.unwrap();
    let action = Box::pin(screener.on_note_received(committed, Some(record))).await.unwrap();
    assert!(matches!(action, NoteUpdateAction::Insert(_)));
}

/// Reads transaction inputs straight from the data store the screener runs its trial executions
/// against, without going through a screening pass.
///
/// Checks the properties the memoization depends on: a cache miss serves what a plain store read
/// would have returned, a repeated read is served from the cache rather than from the store
/// (observable as a stale read after the account state changes in the store), and entries stay
/// separated per account so one account never receives another's state.
#[tokio::test]
async fn execution_input_cache_matches_uncached_reads() {
    use miden_client::testing::{ClientDataStore, DataStore};

    let (mut client, _mock_rpc_api) = Box::pin(create_test_client()).await;

    let (first_wallet, second_wallet, _faucet) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let first = first_wallet.id();
    let second = second_wallet.id();

    let blocks = BTreeSet::from([client.get_sync_height().await.unwrap()]);
    let store = client.test_store().clone();
    let rpc_api = client.test_rpc_api().clone();

    let cached = ClientDataStore::new(store.clone(), rpc_api.clone()).with_execution_input_cache();
    let uncached = ClientDataStore::new(store.clone(), rpc_api);

    let miss = cached.get_transaction_inputs(first, blocks.clone()).await.unwrap();
    let fresh = uncached.get_transaction_inputs(first, blocks.clone()).await.unwrap();
    assert_eq!(miss, fresh);

    let mut account = client.get_account(first).await.unwrap().unwrap();
    account.increment_nonce(ONE).unwrap();
    store.update_account(&account).await.unwrap();

    let hit = cached.get_transaction_inputs(first, blocks.clone()).await.unwrap();
    let updated = uncached.get_transaction_inputs(first, blocks.clone()).await.unwrap();
    assert_ne!(updated, miss);
    assert_eq!(hit, miss);

    let other = cached.get_transaction_inputs(second, blocks).await.unwrap();
    assert_eq!(other.0.id(), second);
}

/// A MAST forest that is not in memory is read from the code registry of the store. The transaction
/// kernel and the libraries are served from memory with their debug info. Account code is served
/// from the data store.
#[tokio::test]
async fn data_store_reads_mast_forests_from_the_store() {
    use miden_client::note::NoteUpdates;
    use miden_client::sync::{
        AccountUpdates,
        CodeRegistryUpdate,
        PartialBlockchainUpdates,
        StateSyncUpdate,
        TransactionUpdates,
    };
    use miden_client::testing::{ClientDataStore, DataStore};
    use miden_protocol::ProtocolLib;
    use miden_protocol::block::code_tree::CodeTree;
    use miden_protocol::code::ProcedureRoot;

    let (mut client, _mock_rpc_api) = Box::pin(create_test_client()).await;
    let (wallet, _faucet) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    let data_store =
        ClientDataStore::new(client.test_store().clone(), client.test_rpc_api().clone());

    let protocol_root =
        ProtocolLib::default().mast_forest().local_procedure_digests().next().unwrap();
    let forest = data_store
        .get_mast_forest(ProcedureRoot::from_raw(protocol_root))
        .await
        .unwrap()
        .unwrap();
    assert!(forest.package_debug_info().unwrap().is_some());

    let registered = client
        .code_builder()
        .compile_tx_script("@transaction_script pub proc main push.1 drop end")
        .unwrap()
        .mast();
    let expected_root =
        CodeTree::with_entries(registered.local_procedure_digests().map(ProcedureRoot::from_raw))
            .unwrap()
            .root();
    let sync_height = client.get_sync_height().await.unwrap();
    let update = StateSyncUpdate::from_parts(
        sync_height,
        sync_height,
        PartialBlockchainUpdates::default(),
        NoteUpdates::default(),
        TransactionUpdates::default(),
        AccountUpdates::default(),
        None,
    )
    .with_code_registry_update(CodeRegistryUpdate::new(vec![registered.clone()], expected_root));
    client.test_store().apply_state_sync(update).await.unwrap();
    let registered_root = registered.local_procedure_digests().next().unwrap();

    let forest = data_store
        .get_mast_forest(ProcedureRoot::from_raw(registered_root))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(forest.mast_forest().commitment(), registered.commitment());

    let account_code = wallet.code();
    let account_root = account_code.mast().local_procedure_digests().next().unwrap();
    data_store.account_code().load_account_code(account_code);
    let forest = data_store
        .get_mast_forest(ProcedureRoot::from_raw(account_root))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(forest.mast_forest().commitment(), account_code.mast().commitment());

    let missing_root = ProcedureRoot::from_raw(Word::from([1u32, 2, 3, 4]));
    assert!(data_store.get_mast_forest(missing_root).await.unwrap().is_none());
}

/// The data store opens code witnesses against the code tree of the last synced block from the
/// store. It does not request them from the node.
#[tokio::test]
async fn data_store_opens_code_witnesses_of_the_synced_code_tree_from_the_store() {
    use miden_client::testing::{ClientDataStore, DataStore};
    use miden_protocol::ProtocolLib;
    use miden_protocol::code::ProcedureRoot;

    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();
    let data_store =
        ClientDataStore::new(client.test_store().clone(), client.test_rpc_api().clone());

    let code_tree_root = client.get_latest_block_header().await.unwrap().code_tree_root();
    let protocol_root =
        ProtocolLib::default().mast_forest().local_procedure_digests().next().unwrap();

    // The call fails if the data store requests the witnesses from the node.
    mock_rpc_api.fail_next_call(
        RpcEndpoint::GetCodeWitnesses,
        RpcError::InvalidResponse("the data store requested the code witnesses".into()),
    );
    let witnesses = data_store
        .get_code_witnesses(code_tree_root, vec![ProcedureRoot::from_raw(protocol_root)])
        .await
        .unwrap();
    assert_eq!(witnesses.len(), 1);
}

#[tokio::test]
async fn get_output_notes() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;
    let _ = client.sync_state().await.unwrap();
    let (first_regular_account, faucet_account_header) =
        client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let faucet_account_id = faucet_account_header.id();
    let random_account_id = AccountId::try_from(ACCOUNT_ID_REGULAR).unwrap();

    // No output notes initially
    assert!(client.get_output_notes(NoteFilter::All).await.unwrap().is_empty());

    // First Mint necessary token
    let note = client
        .mint_note(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap()
        .1;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that there was an output note but it wasn't consumed
    assert!(client.get_output_notes(NoteFilter::Consumed).await.unwrap().is_empty());
    assert!(!client.get_output_notes(NoteFilter::All).await.unwrap().is_empty());

    client.consume_notes(from_account_id, &[note]).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // After consuming, the note is returned when using the [NoteFilter::Consumed] filter
    assert!(!client.get_input_notes(NoteFilter::Consumed).await.unwrap().is_empty());

    // Do a transfer from first account to second account
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    println!("Running P2ID tx...");
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(
                vec![Asset::from(asset)],
                from_account_id,
                random_account_id,
            ),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let output_note_id = tx_request.expected_output_own_notes().pop().unwrap().id();

    // Before executing, the output note is not found
    assert!(client.get_output_note(output_note_id).await.unwrap().is_none());

    Box::pin(client.submit_new_transaction(from_account_id, tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // After executing, the note is only found in output notes
    assert!(client.get_output_note(output_note_id).await.unwrap().is_some());
    assert!(client.get_input_note(output_note_id).await.unwrap().is_none());
}

#[tokio::test]
#[allow(clippy::too_many_lines)]
async fn account_rollback() {
    let mock_rpc_api = prebuilt_rpc_api().await;
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(mock_rpc_api.clone()))
            .await
            .tx_discard_delta(Some(TX_DISCARD_DELTA))
            .build()
            .await
            .unwrap(),
    );

    client.sync_state().await.unwrap();

    let (regular_account, faucet_account_header) =
        client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    let account_id = regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Mint a note
    let note = client
        .mint_note(account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap()
        .1;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client.consume_notes(account_id, &[note]).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Create a transaction but don't submit it to the node
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();

    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();

    // Execute the transaction but don't submit it to the node
    let transaction_result =
        Box::pin(client.execute_transaction(account_id, tx_request)).await.unwrap();
    let tx_id = transaction_result.id();

    // Store the account state before applying the transaction
    let account_commitment_before_tx =
        client.account_reader(account_id).commitment().await.unwrap();

    // Apply the transaction
    let submission_height = client.get_sync_height().await.unwrap();
    Box::pin(client.apply_transaction(&transaction_result, submission_height))
        .await
        .unwrap();

    // Check that the account state has changed after applying the transaction
    let account_commitment_after_tx = client.account_reader(account_id).commitment().await.unwrap();

    assert_ne!(
        account_commitment_before_tx, account_commitment_after_tx,
        "Account commitment should change after applying the transaction"
    );

    // Verify the transaction is in pending state
    let tx_record = client
        .get_transactions(TransactionFilter::All)
        .await
        .unwrap()
        .into_iter()
        .find(|tx| tx.id == tx_id)
        .unwrap();
    assert!(matches!(tx_record.status, TransactionStatus::Pending));

    // Sync the state, which should discard the old pending transaction
    mock_rpc_api.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();

    // Verify the transaction is now discarded
    let tx_record = client
        .get_transactions(TransactionFilter::All)
        .await
        .unwrap()
        .into_iter()
        .find(|tx| tx.id == tx_id)
        .unwrap();

    assert!(matches!(tx_record.status, TransactionStatus::Stale));

    // Check that the account state has been rolled back after the transaction was discarded
    let account_commitment_after_sync =
        client.account_reader(account_id).commitment().await.unwrap();

    assert_ne!(
        account_commitment_after_sync, account_commitment_after_tx,
        "Account commitment should change after transaction was discarded"
    );
    assert_eq!(
        account_commitment_after_sync, account_commitment_before_tx,
        "Account commitment should be rolled back to the value before the transaction"
    );

    // Submit a new transaction after the rollback

    // Store the account state before applying the transaction
    let account_commitment_before_tx =
        client.account_reader(account_id).commitment().await.unwrap();

    // Apply a new transaction
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();
    let transaction_result =
        Box::pin(client.execute_transaction(account_id, tx_request)).await.unwrap();
    let tx_id = transaction_result.id();
    let submission_height = client.get_sync_height().await.unwrap();
    Box::pin(client.apply_transaction(&transaction_result, submission_height))
        .await
        .unwrap();

    // Check that the account state has changed after applying the transaction
    let account_commitment_after_tx = client.account_reader(account_id).commitment().await.unwrap();

    assert_ne!(
        account_commitment_after_tx, account_commitment_before_tx,
        "Account commitment should have changed after applying the new transaction"
    );

    // Submit the transaction
    let proven_transaction = client.prove_transaction(&transaction_result).await.unwrap();
    Box::pin(client.submit_proven_transaction(proven_transaction, &transaction_result))
        .await
        .unwrap();
    mock_rpc_api.prove_block();

    mock_rpc_api.advance_blocks(1);
    client.sync_state().await.unwrap();

    // Verify the transaction is now committed
    let tx_record = client
        .get_transactions(TransactionFilter::All)
        .await
        .unwrap()
        .into_iter()
        .find(|tx| tx.id == tx_id)
        .unwrap();

    assert!(matches!(tx_record.status, TransactionStatus::Committed { .. }));

    // Check that the account state has not been updated
    let account_commitment_after_sync =
        client.account_reader(account_id).commitment().await.unwrap();

    assert_ne!(
        account_commitment_after_sync, account_commitment_before_tx,
        "Account commitment should not have been rolled back after sync"
    );

    assert_eq!(
        account_commitment_after_sync, account_commitment_after_tx,
        "Account commitment should not have changed after sync"
    );
}

/// Builds a client that marks a pending transaction as stale after [`TX_DISCARD_DELTA`] blocks,
/// with a funded wallet of the given type.
async fn client_with_funded_wallet(
    account_type: AccountType,
) -> (TestClient, MockRpcApi, AccountId, AccountId) {
    let mock_rpc_api = prebuilt_rpc_api().await;
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(mock_rpc_api.clone()))
            .await
            .tx_discard_delta(Some(TX_DISCARD_DELTA))
            .build()
            .await
            .unwrap(),
    );
    client.sync_state().await.unwrap();

    let (wallet, faucet) = client.setup_wallet_and_faucet(account_type).await.unwrap();
    let note = client.mint_note(wallet.id(), faucet.id(), NoteType::Private).await.unwrap().1;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client.consume_notes(wallet.id(), &[note]).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    (client, mock_rpc_api, wallet.id(), faucet.id())
}

/// Builds a request that pays `amount` from the account to itself.
fn pay_to_self(
    client: &mut TestClient,
    account_id: AccountId,
    faucet_id: AccountId,
    amount: u64,
) -> TransactionRequest {
    let asset = FungibleAsset::new(faucet_id, amount).unwrap();
    TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap()
}

/// Executes the request and applies the transaction to the store. The node does not receive it.
async fn apply_locally(
    client: &mut TestClient,
    account_id: AccountId,
    request: TransactionRequest,
) -> TransactionResult {
    let result = Box::pin(client.execute_transaction(account_id, request)).await.unwrap();
    let submission_height = client.get_sync_height().await.unwrap();
    Box::pin(client.apply_transaction(&result, submission_height)).await.unwrap();
    result
}

/// Proves the transaction, submits it to the node, and syncs past its block.
async fn submit_and_sync(client: &mut TestClient, rpc: &MockRpcApi, result: &TransactionResult) {
    let proven = client.prove_transaction(result).await.unwrap();
    Box::pin(client.submit_proven_transaction(proven, result)).await.unwrap();
    rpc.prove_block();
    client.sync_state().await.unwrap();
}

async fn transaction_status(client: &TestClient, tx_id: TransactionId) -> TransactionStatus {
    client
        .get_transactions(TransactionFilter::Ids(vec![tx_id]))
        .await
        .unwrap()
        .pop()
        .unwrap()
        .status
}

async fn is_committed(client: &TestClient, tx_id: TransactionId) -> bool {
    matches!(transaction_status(client, tx_id).await, TransactionStatus::Committed { .. })
}

/// A stale transaction commits if the chain includes it later. The account gets the transaction
/// changes again and is not locked.
#[rstest]
#[case::private_account(AccountType::Private)]
#[case::public_account(AccountType::Public)]
#[tokio::test]
async fn stale_transaction_commits_when_the_chain_includes_it(#[case] account_type: AccountType) {
    let (mut client, rpc, account_id, faucet_id) = client_with_funded_wallet(account_type).await;
    let account = client.account_reader(account_id);

    let commitment_before_tx = account.commitment().await.unwrap();
    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT);
    let result = apply_locally(&mut client, account_id, request).await;
    let commitment_after_tx = account.commitment().await.unwrap();

    // The transaction becomes stale and the account returns to the state before it.
    rpc.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert_eq!(transaction_status(&client, result.id()).await, TransactionStatus::Stale);
    assert_eq!(account.commitment().await.unwrap(), commitment_before_tx);

    submit_and_sync(&mut client, &rpc, &result).await;
    assert!(is_committed(&client, result.id()).await);
    assert_eq!(account.commitment().await.unwrap(), commitment_after_tx);
    assert!(!account.status().await.unwrap().is_locked());

    // The account is usable: a new transaction commits.
    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT);
    let next_tx_id = Box::pin(client.submit_new_transaction(account_id, request)).await.unwrap();
    rpc.prove_block();
    client.sync_state().await.unwrap();
    assert!(is_committed(&client, next_tx_id).await);
}

/// A stale transaction commits while a newer pending transaction from the same account state is
/// applied to the account. The pending transaction is discarded.
#[rstest]
#[case::private_account(AccountType::Private)]
#[case::public_account(AccountType::Public)]
#[tokio::test]
async fn stale_transaction_commits_over_a_newer_pending_transaction(
    #[case] account_type: AccountType,
) {
    let (mut client, rpc, account_id, faucet_id) = client_with_funded_wallet(account_type).await;
    let account = client.account_reader(account_id);

    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT);
    let first = apply_locally(&mut client, account_id, request).await;
    let commitment_after_first = account.commitment().await.unwrap();

    rpc.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert_eq!(transaction_status(&client, first.id()).await, TransactionStatus::Stale);

    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT + 1);
    let second = apply_locally(&mut client, account_id, request).await;
    assert_ne!(account.commitment().await.unwrap(), commitment_after_first);

    submit_and_sync(&mut client, &rpc, &first).await;
    assert!(is_committed(&client, first.id()).await);
    assert_eq!(
        transaction_status(&client, second.id()).await,
        TransactionStatus::Discarded(DiscardCause::Superseded)
    );
    assert_eq!(account.commitment().await.unwrap(), commitment_after_first);
    assert!(!account.status().await.unwrap().is_locked());
}

/// A stale transaction that commits consumes its input note, also if a newer pending transaction
/// took the note after the stale transaction released it.
#[rstest]
#[case::note_is_free(false)]
#[case::note_is_taken_by_a_newer_transaction(true)]
#[tokio::test]
async fn stale_transaction_that_commits_consumes_its_input_note(#[case] with_newer_tx: bool) {
    let (mut client, rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;

    let note = client.mint_note(account_id, faucet_id, NoteType::Private).await.unwrap().1;
    rpc.prove_block();
    let other_note = client.mint_note(account_id, faucet_id, NoteType::Private).await.unwrap().1;
    rpc.prove_block();
    client.sync_state().await.unwrap();

    let request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    let first = apply_locally(&mut client, account_id, request).await;
    let commitment_after_first = client.account_reader(account_id).commitment().await.unwrap();

    rpc.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert_eq!(transaction_status(&client, first.id()).await, TransactionStatus::Stale);
    assert!(client.get_input_note(note.id()).await.unwrap().unwrap().is_committed());

    // The second transaction also consumes another note, so that it has another ID.
    let second = if with_newer_tx {
        let request = TransactionRequestBuilder::new()
            .build_consume_notes(vec![note.clone(), other_note.clone()])
            .unwrap();
        Some(apply_locally(&mut client, account_id, request).await)
    } else {
        None
    };

    submit_and_sync(&mut client, &rpc, &first).await;
    assert!(is_committed(&client, first.id()).await);
    if let Some(second) = second {
        assert!(matches!(
            transaction_status(&client, second.id()).await,
            TransactionStatus::Discarded(_)
        ));
    }
    let account = client.account_reader(account_id);
    assert_eq!(account.commitment().await.unwrap(), commitment_after_first);
    assert!(!account.status().await.unwrap().is_locked());

    let record = client.get_input_note(note.id()).await.unwrap().unwrap();
    assert!(record.is_consumed(), "the note should be consumed, got: {}", record.state());
    assert_eq!(record.consumer_transaction_id(), Some(&first.id()));

    // The discarded transaction releases the note that only it consumed.
    let other_record = client.get_input_note(other_note.id()).await.unwrap().unwrap();
    assert!(other_record.is_committed(), "got: {}", other_record.state());
}

/// A stale transaction that expires is discarded. The account stays on the state before it.
#[tokio::test]
async fn stale_transaction_is_discarded_when_it_expires() {
    let (mut client, rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;
    let account = client.account_reader(account_id);

    let asset = FungibleAsset::new(faucet_id, TRANSFER_AMOUNT).unwrap();
    let request = TransactionRequestBuilder::new()
        .expiration_delta(u16::try_from(TX_DISCARD_DELTA).unwrap() + 10)
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();
    let commitment_before_tx = account.commitment().await.unwrap();
    let result = apply_locally(&mut client, account_id, request).await;

    rpc.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert_eq!(transaction_status(&client, result.id()).await, TransactionStatus::Stale);

    rpc.advance_blocks(10);
    client.sync_state().await.unwrap();
    assert_eq!(
        transaction_status(&client, result.id()).await,
        TransactionStatus::Discarded(DiscardCause::Expired)
    );
    assert_eq!(account.commitment().await.unwrap(), commitment_before_tx);
    assert!(!account.status().await.unwrap().is_locked());
}

// DRAFT TRANSACTIONS
// ================================================================================================

fn submission_error(endpoint: RpcEndpoint, error_kind: GrpcError) -> RpcError {
    RpcError::RequestError {
        endpoint,
        error_kind,
        endpoint_error: None,
        source: None,
    }
}

fn transport_error(endpoint: RpcEndpoint) -> RpcError {
    submission_error(endpoint, GrpcError::Unknown("transport error".into()))
}

/// Runs the submit pipeline of [`Client`]. [`TestClient`] shadows it with a pipeline of its own.
async fn submit_without_funding(
    client: &mut TestClient,
    account_id: AccountId,
    request: TransactionRequest,
) -> Result<TransactionId, ClientError> {
    let client: &mut MockClient<FilesystemKeyStore> = client;
    client.submit_new_transaction(account_id, request).await
}

/// Submits the request while the node accepts the transaction and its response is lost. Returns the
/// ID of the draft that the client keeps.
async fn submit_with_lost_response(
    client: &mut TestClient,
    rpc: &MockRpcApi,
    account_id: AccountId,
    request: TransactionRequest,
) -> TransactionId {
    rpc.lose_next_response(
        RpcEndpoint::SubmitProvenTx,
        transport_error(RpcEndpoint::SubmitProvenTx),
    );
    let err = Box::pin(submit_without_funding(client, account_id, request)).await.unwrap_err();
    let ClientError::SubmissionOutcomeUnknown { transaction, .. } = err else {
        panic!("expected SubmissionOutcomeUnknown, got: {err:?}");
    };
    assert_eq!(transaction_status(client, transaction.id()).await, TransactionStatus::Draft);
    transaction.id()
}

/// A submission without a definite outcome leaves a draft: the account does not change and takes no
/// other transaction. The network included the transaction, so sync commits the draft with its
/// private output note, and the account is not locked.
#[rstest]
#[case::private_account(AccountType::Private)]
#[case::public_account(AccountType::Public)]
#[tokio::test]
async fn draft_commits_when_a_submission_with_unknown_outcome_landed(
    #[case] account_type: AccountType,
) {
    let (mut client, rpc, account_id, faucet_id) = client_with_funded_wallet(account_type).await;
    let account = client.account_reader(account_id);
    let commitment_before_tx = account.commitment().await.unwrap();

    let asset = FungibleAsset::new(faucet_id, TRANSFER_AMOUNT).unwrap();
    let request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();
    let output_note_id = request.expected_output_own_notes().pop().unwrap().id();
    let tx_id = submit_with_lost_response(&mut client, &rpc, account_id, request).await;
    assert_eq!(account.commitment().await.unwrap(), commitment_before_tx);

    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT);
    let err = Box::pin(submit_without_funding(&mut client, account_id, request))
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::AccountHasDraftTransaction { .. }), "got: {err:?}");

    rpc.prove_block();
    client.sync_state().await.unwrap();

    assert!(is_committed(&client, tx_id).await);
    assert_ne!(account.commitment().await.unwrap(), commitment_before_tx);
    assert!(!account.status().await.unwrap().is_locked());
    assert!(client.get_output_note(output_note_id).await.unwrap().is_some());
    assert!(client.get_input_note(output_note_id).await.unwrap().is_some());

    // The account takes a new transaction.
    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT);
    let next_tx_id = Box::pin(submit_without_funding(&mut client, account_id, request))
        .await
        .unwrap();
    rpc.prove_block();
    client.sync_state().await.unwrap();
    assert!(is_committed(&client, next_tx_id).await);
}

/// A draft reserves its input note. When sync commits the draft, the note is consumed by it.
#[tokio::test]
async fn draft_that_commits_consumes_its_input_note() {
    let (mut client, rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;
    let note = client.mint_note(account_id, faucet_id, NoteType::Private).await.unwrap().1;
    rpc.prove_block();
    client.sync_state().await.unwrap();

    let request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    let tx_id = submit_with_lost_response(&mut client, &rpc, account_id, request).await;
    let record = client.get_input_note(note.id()).await.unwrap().unwrap();
    assert!(record.is_processing());

    rpc.prove_block();
    client.sync_state().await.unwrap();

    assert!(is_committed(&client, tx_id).await);
    let record = client.get_input_note(note.id()).await.unwrap().unwrap();
    assert!(record.is_consumed(), "the note should be consumed, got: {}", record.state());
    assert_eq!(record.consumer_transaction_id(), Some(&tx_id));
    assert!(!client.account_reader(account_id).status().await.unwrap().is_locked());
}

/// A batch with two transactions of one private account is saved as drafts. The network included
/// the batch, so sync commits both and applies them to the account in order.
#[tokio::test]
async fn batch_drafts_commit_when_a_submission_with_unknown_outcome_landed() {
    let (mut client, rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;
    let account = client.account_reader(account_id);

    rpc.lose_next_response(
        RpcEndpoint::SubmitProvenBatch,
        transport_error(RpcEndpoint::SubmitProvenBatch),
    );
    let mut batch = client.new_transaction_batch();
    for amount in [TRANSFER_AMOUNT, TRANSFER_AMOUNT + 1] {
        let request = pay_to_self(&mut client, account_id, faucet_id, amount);
        Box::pin(client.push_to_batch(&mut batch, account_id, request)).await.unwrap();
    }
    Box::pin(client.submit_transaction_batch(batch)).await.unwrap_err();

    let drafts = client.get_transactions(TransactionFilter::Uncommitted).await.unwrap();
    assert_eq!(drafts.len(), 2);
    assert!(drafts.iter().all(|transaction| transaction.status == TransactionStatus::Draft));
    let commitment_before_batch = account.commitment().await.unwrap();
    assert!(
        drafts
            .iter()
            .all(|transaction| transaction.details.final_account_state != commitment_before_batch)
    );

    rpc.prove_block();
    client.sync_state().await.unwrap();

    for draft in &drafts {
        assert!(is_committed(&client, draft.id).await);
    }
    let commitment = account.commitment().await.unwrap();
    assert_ne!(commitment, commitment_before_batch);
    assert!(
        drafts
            .iter()
            .any(|transaction| transaction.details.final_account_state == commitment)
    );
    assert!(!account.status().await.unwrap().is_locked());
}

/// A transaction that the node rejects becomes stale. Its input note is free, and the account takes
/// a new transaction.
#[tokio::test]
async fn rejected_draft_becomes_stale_and_releases_its_input_note() {
    let (mut client, rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;

    let note = client.mint_note(account_id, faucet_id, NoteType::Private).await.unwrap().1;
    rpc.prove_block();
    client.sync_state().await.unwrap();

    rpc.fail_next_call(
        RpcEndpoint::SubmitProvenTx,
        submission_error(RpcEndpoint::SubmitProvenTx, GrpcError::InvalidArgument),
    );
    let request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    Box::pin(submit_without_funding(&mut client, account_id, request))
        .await
        .unwrap_err();

    let transactions = client.get_transactions(TransactionFilter::Uncommitted).await.unwrap();
    let [rejected] = transactions.as_slice() else {
        panic!("expected one open transaction, got: {transactions:?}");
    };
    assert_eq!(rejected.status, TransactionStatus::Stale);
    assert!(client.get_input_note(note.id()).await.unwrap().unwrap().is_committed());

    let tx_id = client.consume_notes(account_id, std::slice::from_ref(&note)).await.unwrap();
    rpc.prove_block();
    client.sync_state().await.unwrap();
    assert!(is_committed(&client, tx_id).await);
}

/// A draft that the network never includes becomes stale and then expires. The account never held
/// its changes, so the account state does not change.
#[tokio::test]
async fn draft_that_never_lands_becomes_stale_and_expires() {
    let (mut client, rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;
    let account = client.account_reader(account_id);
    let commitment_before_tx = account.commitment().await.unwrap();

    let asset = FungibleAsset::new(faucet_id, TRANSFER_AMOUNT).unwrap();
    let request = TransactionRequestBuilder::new()
        .expiration_delta(u16::try_from(TX_DISCARD_DELTA).unwrap() + 10)
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();
    rpc.fail_next_call(RpcEndpoint::SubmitProvenTx, transport_error(RpcEndpoint::SubmitProvenTx));
    let err = Box::pin(submit_without_funding(&mut client, account_id, request))
        .await
        .unwrap_err();
    let ClientError::SubmissionOutcomeUnknown { transaction, .. } = err else {
        panic!("expected SubmissionOutcomeUnknown, got: {err:?}");
    };
    let tx_id = transaction.id();

    rpc.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert_eq!(transaction_status(&client, tx_id).await, TransactionStatus::Stale);

    rpc.advance_blocks(10);
    client.sync_state().await.unwrap();
    assert_eq!(
        transaction_status(&client, tx_id).await,
        TransactionStatus::Discarded(DiscardCause::Expired)
    );
    assert_eq!(account.commitment().await.unwrap(), commitment_before_tx);
    assert!(!account.status().await.unwrap().is_locked());
}

/// A transaction that is already pending is not saved as a draft again. Its record and the account
/// do not change.
#[tokio::test]
async fn pending_transaction_is_not_saved_as_a_draft_again() {
    let (mut client, _rpc, account_id, faucet_id) =
        client_with_funded_wallet(AccountType::Private).await;

    let request = pay_to_self(&mut client, account_id, faucet_id, TRANSFER_AMOUNT);
    let result = Box::pin(client.execute_transaction(account_id, request)).await.unwrap();
    let proven = client.prove_transaction(&result).await.unwrap();
    Box::pin(client.submit_and_apply_transaction(proven.clone(), &result))
        .await
        .unwrap();
    let commitment = client.account_reader(account_id).commitment().await.unwrap();

    let err = Box::pin(client.submit_and_apply_transaction(proven, &result))
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::TransactionAlreadyTracked(_)), "got: {err:?}");
    assert_eq!(transaction_status(&client, result.id()).await, TransactionStatus::Pending);
    assert_eq!(client.account_reader(account_id).commitment().await.unwrap(), commitment);
}

#[tokio::test]
async fn subsequent_discarded_transactions() {
    let (mut client, mock_rpc_api) = create_test_client().await;

    let (regular_account, faucet_account_header) =
        client.setup_wallet_and_faucet(AccountType::Public).await.unwrap();

    let account_id = regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    let note = client
        .mint_note(account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap()
        .1;
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client.consume_notes(account_id, &[note]).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Create a transaction that will expire in 2 blocks
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    let tx_request = TransactionRequestBuilder::new()
        .expiration_delta(2)
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();

    // Execute the transaction but don't submit it to the node
    let transaction_result =
        Box::pin(client.execute_transaction(account_id, tx_request)).await.unwrap();
    let first_tx_id = transaction_result.id();

    let account_commitment_before_tx =
        client.account_reader(account_id).commitment().await.unwrap();

    let submission_height = client.get_sync_height().await.unwrap();
    Box::pin(client.apply_transaction(&transaction_result, submission_height))
        .await
        .unwrap();

    // Create a second transaction that will not expire
    let asset = FungibleAsset::new(faucet_account_id, TRANSFER_AMOUNT).unwrap();
    let tx_request = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id, account_id),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();

    // Execute the transaction but don't submit it to the node
    let transaction_result =
        Box::pin(client.execute_transaction(account_id, tx_request)).await.unwrap();
    let second_tx_id = transaction_result.id();
    let submission_height = client.get_sync_height().await.unwrap();
    Box::pin(client.apply_transaction(&transaction_result, submission_height))
        .await
        .unwrap();

    // Sync the state, which should discard the first transaction
    mock_rpc_api.advance_blocks(3);
    client.sync_state().await.unwrap();

    let account_commitment_after_sync =
        client.account_reader(account_id).commitment().await.unwrap();

    // Verify the first transaction is now discarded
    let first_tx_record = client
        .get_transactions(TransactionFilter::Ids(vec![first_tx_id]))
        .await
        .unwrap()
        .pop()
        .unwrap();

    assert!(matches!(
        first_tx_record.status,
        TransactionStatus::Discarded(DiscardCause::Expired)
    ));

    // Verify the second transaction is also discarded
    let second_tx_record = client
        .get_transactions(TransactionFilter::Ids(vec![second_tx_id]))
        .await
        .unwrap()
        .pop()
        .unwrap();

    println!("Second tx record: {:?}", second_tx_record.status);

    assert!(matches!(
        second_tx_record.status,
        TransactionStatus::Discarded(DiscardCause::DiscardedInitialState)
    ));

    // Check that the account state has been rolled back to the value before both transactions
    assert_eq!(account_commitment_after_sync, account_commitment_before_tx);
}

#[tokio::test]
async fn missing_recipient_digest() {
    let (mut client, _) = create_test_client().await;

    let faucet = client.insert_faucet(AccountType::Private).await.unwrap();

    let dummy_recipient = NoteRecipient::new(
        Word::default(),
        StandardNote::SWAP.script(),
        NoteStorage::new(vec![]).unwrap(),
    );

    let dummy_recipient_digest = dummy_recipient.digest();

    let tx_request = TransactionRequestBuilder::new()
        .expected_output_recipients(vec![dummy_recipient])
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet.id(), 5u64).unwrap(),
            AccountId::try_from(ACCOUNT_ID_PRIVATE_SENDER).unwrap(),
            NoteType::Public,
            client.rng(),
        )
        .unwrap();

    let error = Box::pin(client.submit_new_transaction(faucet.id(), tx_request))
        .await
        .unwrap_err();

    if let ClientError::MissingOutputRecipients(digests) = error {
        assert_eq!(digests, vec![dummy_recipient_digest]);
    }
}

#[tokio::test]
async fn input_note_checks() {
    let (mut client, mock_rpc_api) = create_test_client().await;

    let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    let mut mint_notes = vec![];

    for _ in 0..5 {
        mint_notes
            .push(client.mint_note(wallet.id(), faucet.id(), NoteType::Public).await.unwrap().1);
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();
    }

    let duplicate_note_tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![mint_notes[0].clone(), mint_notes[0].clone()]);

    assert!(matches!(
        duplicate_note_tx_request,
        Err(TransactionRequestError::DuplicateInputNote(note_id)) if note_id == mint_notes[0].id()
    ));

    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(mint_notes.clone())
        .unwrap();

    let transaction_result =
        Box::pin(client.execute_transaction(wallet.id(), tx_request)).await.unwrap();
    let transaction = transaction_result.executed_transaction().clone();

    let input_notes = transaction.input_notes().iter();

    // Check that the input notes have the same order as the original notes
    for (i, input_note) in input_notes.enumerate() {
        assert_eq!(input_note.id(), mint_notes[i].id());
    }

    let proven_transaction = client.prove_transaction(&transaction_result).await.unwrap();
    let submission_height = client
        .submit_proven_transaction(proven_transaction, &transaction_result)
        .await
        .unwrap();
    Box::pin(client.apply_transaction(&transaction_result, submission_height))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Check that using consumed notes will return an error
    let consumed_note_tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![mint_notes[0].clone()])
        .unwrap();
    let error = Box::pin(client.submit_new_transaction(wallet.id(), consumed_note_tx_request))
        .await
        .unwrap_err();

    assert!(matches!(
        error,
        ClientError::TransactionRequestError(TransactionRequestError::InputNoteAlreadyConsumed(_))
    ));
}

#[tokio::test]
async fn swap_chain_test() {
    // This test simulates a "swap chain" scenario with multiple wallets and fungible assets.
    // 1. It creates a number wallet/faucet pairs, each wallet holding an asset minted by its paired
    //    faucet.
    // 2. For each consecutive pair, it creates a swap transaction where wallet N offers its asset
    //    and requests the asset of wallet N+1.
    // 3. The last wallet, which didn't generate any swaps, holds the asset that the wallet N-1
    //    requested, which in turn was the asset requested by wallet N-2, and so on.
    // 4. The test then consumes all swap notes (in reverse order) in a single transaction against
    //    the last wallet.
    // 5. Although the last wallet doesn't contain any of the intermediate requested assets, it
    //    should be able to consume the swap notes because it will hold the requested asset for each
    //    step and gain the needed asset for the next. This can only happen if the notes are
    //    consumed in the specified order.
    // 6. Finally, it asserts that the last wallet now owns the asset originally held by the first
    //    wallet, verifying that the whole swap chain was successful.

    let (mut client, mock_rpc_api) = create_test_client().await;

    // Generate a few account pairs with a fungible asset that can be used for swaps.
    let mut account_pairs = vec![];
    for _ in 0..3 {
        let (wallet, faucet) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
        client
            .mint_and_consume(wallet.id(), faucet.id(), NoteType::Private)
            .await
            .unwrap();
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();

        account_pairs.push((wallet, faucet));
    }

    // Generate swap notes. Except for the last, each wallet N will offer it's faucet N asset and
    // request a faucet N+1 asset.
    let mut swap_notes = vec![];
    for pairs in account_pairs.windows(2) {
        let tx_request = TransactionRequestBuilder::new()
            .build_swap(
                &SwapTransactionData::new(
                    pairs[0].0.id(),
                    Asset::from(FungibleAsset::new(pairs[0].1.id(), 1).unwrap()),
                    Asset::from(FungibleAsset::new(pairs[1].1.id(), 1).unwrap()),
                ),
                NoteType::Private,
                NoteType::Private,
                client.rng(),
            )
            .unwrap();

        // The notes are inserted in reverse order because the first note to be consumed will be the
        // last one generated.
        swap_notes.insert(0, tx_request.expected_output_own_notes()[0].clone());
        Box::pin(client.submit_new_transaction(pairs[0].0.id(), tx_request))
            .await
            .unwrap();
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();
    }

    // The last wallet didn't generate any swap notes and has the asset needed to start the swap
    // chain.
    let last_wallet = account_pairs.last().unwrap().0.id();

    // Trying to consume the notes in another order will fail.
    let tx_request = TransactionRequestBuilder::new()
        .build_consume_notes(swap_notes.iter().rev().cloned().collect())
        .unwrap();
    let error = Box::pin(client.submit_new_transaction(last_wallet, tx_request))
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        ClientError::TransactionExecutorError(
            TransactionExecutorError::TransactionProgramExecutionFailed(_)
        )
    ));

    let tx_request = TransactionRequestBuilder::new().build_consume_notes(swap_notes).unwrap();
    Box::pin(client.submit_new_transaction(last_wallet, tx_request)).await.unwrap();

    // At the end, the last wallet should have the asset of the first wallet.
    let last_wallet_balance = client
        .account_reader(last_wallet)
        .get_balance(account_pairs[0].1.id())
        .await
        .unwrap();
    assert_eq!(last_wallet_balance, AssetAmount::new(1).unwrap());
}

#[tokio::test]
async fn swap_public_payback_test() {
    let (mut client, mock_rpc_api) = create_test_client().await;

    let (wallet_a, faucet_a) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    client
        .mint_and_consume(wallet_a.id(), faucet_a.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let (wallet_b, faucet_b) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    client
        .mint_and_consume(wallet_b.id(), faucet_b.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // wallet_a offers asset_a and requests asset_b, with PUBLIC payback.
    let tx_request = TransactionRequestBuilder::new()
        .build_swap(
            &SwapTransactionData::new(
                wallet_a.id(),
                Asset::from(FungibleAsset::new(faucet_a.id(), 1).unwrap()),
                Asset::from(FungibleAsset::new(faucet_b.id(), 1).unwrap()),
            ),
            NoteType::Private,
            NoteType::Public,
            client.rng(),
        )
        .unwrap();

    let swap_note = tx_request.expected_output_own_notes()[0].clone();
    let payback_commitment = tx_request.expected_future_notes().next().unwrap().0.commitment();
    Box::pin(client.submit_new_transaction(wallet_a.id(), tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // wallet_b consumes the swap, producing a public P2ID payback to wallet_a with no off-band
    // data.
    let tx_request = TransactionRequestBuilder::new().build_consume_notes(vec![swap_note]).unwrap();
    Box::pin(client.submit_new_transaction(wallet_b.id(), tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // The payback note's committed metadata must show it was emitted as a public note.
    let payback_record = client
        .get_input_notes(NoteFilter::DetailsCommitments(vec![payback_commitment]))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(payback_record.metadata().unwrap().note_type(), NoteType::Public);

    // wallet_b ended up with asset_a, wallet_a will receive asset_b via the public payback note.
    let wallet_b_balance =
        client.account_reader(wallet_b.id()).get_balance(faucet_a.id()).await.unwrap();
    assert_eq!(wallet_b_balance, AssetAmount::new(1).unwrap());
}

/// Tests that partial output notes (created when a SWAP note is consumed) are correctly included in
/// `NoteFilter::Unspent` and receive inclusion proofs during sync, transitioning from
/// `ExpectedPartial` to `CommittedPartial` state.
///
/// This is a regression test for a bug where `NoteFilter::Unspent` for output notes did not include
/// `ExpectedPartial` and `CommittedPartial` states, causing partial output notes to be excluded
/// from sync operations and never receiving their inclusion proofs.
#[tokio::test]
async fn partial_output_note_receives_inclusion_proof_after_sync() {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;
    client.sync_state().await.unwrap();

    // Set up two wallet-faucet pairs for the swap scenario.
    let (wallet_a, faucet_a) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    let (wallet_b, faucet_b) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    // Mint and consume tokens so each wallet holds assets for the swap.
    client
        .mint_and_consume(wallet_a.id(), faucet_a.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client
        .mint_and_consume(wallet_b.id(), faucet_b.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Wallet A creates a SWAP note: offers 1 unit of faucet_a, requests 1 unit of faucet_b.
    let offered_asset = Asset::from(FungibleAsset::new(faucet_a.id(), 1).unwrap());
    let requested_asset = Asset::from(FungibleAsset::new(faucet_b.id(), 1).unwrap());

    let swap_tx_request = TransactionRequestBuilder::new()
        .build_swap(
            &SwapTransactionData::new(wallet_a.id(), offered_asset, requested_asset),
            NoteType::Private,
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let swap_note = swap_tx_request.expected_output_own_notes()[0].clone();

    Box::pin(client.submit_new_transaction(wallet_a.id(), swap_tx_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Wallet B consumes the SWAP note. The SWAP script derives the payback recipient at consume
    // time (P2ID to the creator with serial = SWAP_serial with element 0 + 1) and emits the payback
    // note. From the VM's perspective this payback note is an OutputNote::Partial, which gets
    // stored as ExpectedPartial.
    let consume_tx_request =
        TransactionRequestBuilder::new().build_consume_notes(vec![swap_note]).unwrap();

    Box::pin(client.submit_new_transaction(wallet_b.id(), consume_tx_request))
        .await
        .unwrap();

    // Before the block is proven and synced, the payback note should be tracked as ExpectedPartial.
    // `NoteFilter::Unspent` includes ExpectedPartial notes, so the query must report it.
    let unspent_before_sync = client.get_output_notes(NoteFilter::Unspent).await.unwrap();
    let expected_partial_count = unspent_before_sync
        .iter()
        .filter(|n| matches!(n.state(), OutputNoteState::ExpectedPartial))
        .count();
    assert!(
        expected_partial_count > 0,
        "Expected at least one output note in ExpectedPartial state before sync, found 0"
    );

    // Prove the block (commits wallet B's transaction with the partial payback note).
    mock_rpc_api.prove_block();

    // Sync to receive inclusion proofs. The ExpectedPartial output note is included in the
    // NoteFilter::Unspent query used by sync, so it receives an inclusion proof and transitions to
    // CommittedPartial.
    client.sync_state().await.unwrap();

    // After sync, the partial note should have an inclusion proof (CommittedPartial) and still
    // appear under NoteFilter::Unspent.
    let unspent_after_sync = client.get_output_notes(NoteFilter::Unspent).await.unwrap();
    let committed_partial_count = unspent_after_sync
        .iter()
        .filter(|n| matches!(n.state(), OutputNoteState::CommittedPartial { .. }))
        .count();
    assert!(
        committed_partial_count > 0,
        "Expected at least one output note in CommittedPartial state after sync, found 0"
    );

    // The note must no longer be stuck in ExpectedPartial — it received its inclusion proof.
    let remaining_expected_partial = unspent_after_sync
        .iter()
        .filter(|n| matches!(n.state(), OutputNoteState::ExpectedPartial))
        .count();
    assert_eq!(
        remaining_expected_partial, 0,
        "All ExpectedPartial notes should have transitioned to CommittedPartial after sync"
    );
}

// Verifies that Alice can create a PSWAP note offering ETH for USD, and Bob can fill it. With a
// full fill (`account_fill_amount == requested_amount`) no remainder is produced; with a partial
// fill, Bob receives a proportional payout and a remainder PSWAP note is produced carrying the
// unfilled amounts.
#[rstest]
#[case::full_fill(100, 50, 50, 100, None)]
#[case::partial_fill(100, 50, 25, 50, Some((50, 25)))]
#[tokio::test]
async fn pswap_fill_test(
    #[case] offered_amount: u64,
    #[case] requested_amount: u64,
    #[case] account_fill_amount: u64,
    #[case] expected_payout: u64,
    #[case] expected_remainder: Option<(u64, u64)>,
) {
    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    // Setup Alice's wallet and the ETH faucet (offered asset).
    let (alice_wallet, eth_faucet) =
        client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    // Setup Bob's wallet and the USD faucet (requested asset).
    let (bob_wallet, usd_faucet) =
        client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    client
        .mint_and_consume(alice_wallet.id(), eth_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    client
        .mint_and_consume(bob_wallet.id(), usd_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Step 1: Alice creates a PSWAP note offering ETH for USD.
    let pswap_data = PswapTransactionData::new(
        alice_wallet.id(),
        FungibleAsset::new(eth_faucet.id(), offered_amount).unwrap(),
        FungibleAsset::new(usd_faucet.id(), requested_amount).unwrap(),
    );

    let create_request = TransactionRequestBuilder::new()
        .build_pswap_create(&pswap_data, NoteType::Private, NoteType::Private, None, client.rng())
        .unwrap();

    let pswap_note = create_request.expected_output_own_notes()[0].clone();
    Box::pin(client.submit_new_transaction(alice_wallet.id(), create_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Alice's ETH balance should decrease by the full offered amount regardless of fill.
    let alice_account = client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(eth_faucet.id()))
            .unwrap(),
        AssetAmount::new(MINT_AMOUNT - offered_amount).unwrap(),
        "Alice's ETH balance should decrease by the offered amount"
    );

    // Step 2: Bob fills the PSWAP note.
    let consume_request = TransactionRequestBuilder::new()
        .build_pswap_consume(
            &pswap_note,
            bob_wallet.id(),
            AssetAmount::new(account_fill_amount).unwrap(),
            AssetAmount::ZERO,
        )
        .unwrap();

    Box::pin(client.submit_new_transaction(bob_wallet.id(), consume_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let bob_account = client.get_account(bob_wallet.id()).await.unwrap().unwrap();

    // Bob spent exactly the fill amount — proves NOTE_ARGS were honored (a wrong layout would fall
    // back to the script's full-fill default path).
    assert_eq!(
        bob_account.vault().get_balance(AssetId::new_fungible(usd_faucet.id())).unwrap(),
        AssetAmount::new(MINT_AMOUNT - account_fill_amount).unwrap(),
        "Bob's USD balance should decrease by exactly the fill amount"
    );

    // Bob received the proportional payout.
    assert_eq!(
        bob_account.vault().get_balance(AssetId::new_fungible(eth_faucet.id())).unwrap(),
        AssetAmount::new(expected_payout).unwrap(),
        "Bob should have received the expected ETH payout"
    );

    // The remainder note is produced only on partial fills.
    let all_notes = client.get_input_notes(NoteFilter::All).await.unwrap();
    let remainder = all_notes.iter().find_map(|record| {
        let note: Note = record.try_into().ok()?;
        if note.id() == pswap_note.id() {
            return None;
        }
        PswapNote::try_from(&note).ok()
    });

    match expected_remainder {
        Some((rem_offered, rem_requested)) => {
            let remainder =
                remainder.expect("remainder PSWAP note should exist after partial fill");
            assert_eq!(
                remainder.offered_asset().amount().as_u64(),
                rem_offered,
                "remainder offered amount should reflect the unfilled portion"
            );
            assert_eq!(
                remainder.storage().min_requested_amount(),
                rem_requested,
                "remainder requested amount should reflect the unfilled portion"
            );
        },
        None => {
            assert!(remainder.is_none(), "no remainder PSWAP note should exist after a full fill");
        },
    }
}

#[tokio::test]
async fn pswap_cancel_test() {
    // This test verifies that:
    // 1. Alice creates a PSWAP note (balance decreases).
    // 2. Alice cancels the PSWAP note (balance restored).

    let (mut client, mock_rpc_api) = Box::pin(create_test_client()).await;

    let (alice_wallet, eth_faucet) =
        client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    let (_bob_wallet, usd_faucet) =
        client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    client
        .mint_and_consume(alice_wallet.id(), eth_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Step 1: Alice creates a PSWAP note offering ETH for USD.
    let offered_amount = 100u64;
    let requested_amount = 50u64;
    let pswap_data = PswapTransactionData::new(
        alice_wallet.id(),
        FungibleAsset::new(eth_faucet.id(), offered_amount).unwrap(),
        FungibleAsset::new(usd_faucet.id(), requested_amount).unwrap(),
    );

    let create_request = TransactionRequestBuilder::new()
        .build_pswap_create(&pswap_data, NoteType::Private, NoteType::Private, None, client.rng())
        .unwrap();

    let pswap_note = create_request.expected_output_own_notes()[0].clone();
    Box::pin(client.submit_new_transaction(alice_wallet.id(), create_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Verify Alice's balance decreased after creating the PSWAP note.
    let alice_account = client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(eth_faucet.id()))
            .unwrap(),
        AssetAmount::new(MINT_AMOUNT - offered_amount).unwrap(),
        "Alice's ETH balance should decrease by the offered amount"
    );

    // Step 2: Alice cancels the PSWAP note.
    let cancel_request = TransactionRequestBuilder::new()
        .build_pswap_cancel(pswap_note, alice_wallet.id())
        .unwrap();

    Box::pin(client.submit_new_transaction(alice_wallet.id(), cancel_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Verify Alice's balance is restored after canceling the PSWAP note.
    let alice_account = client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(eth_faucet.id()))
            .unwrap(),
        AssetAmount::new(MINT_AMOUNT).unwrap(),
        "Alice's ETH balance should be fully restored after canceling the PSWAP note"
    );
}

// Builds a client backed by the given shared mock chain. Cloning a `MockRpcApi` shares its
// `Arc<RwLock<MockChain>>`, so every client built this way transacts against — and syncs from — the
// same chain while keeping its own store and keystore. This is what lets the PSWAP lineage test
// model Alice and Bob as two genuinely separate clients (as they are in production), rather than
// two accounts colocated on one store.
async fn create_pswap_test_client(mock_rpc_api: &MockRpcApi) -> TestClient {
    let client = mock_client_builder(Arc::new(mock_rpc_api.clone())).await.build().await.unwrap();

    TestClient::from(client)
}

/// Two-client mock-chain test: Alice creates a PSWAP, Bob partial-fills, Alice reclaims the
/// remainder and consumes the payback. Runs as `#[rstest]` cases for `NoteType::Public` and
/// `NoteType::Private`. PSWAP attachments are single words, so they reach both clients on the sync
/// window itself.
#[rstest]
#[case::public_pswap(NoteType::Public)]
#[case::private_pswap(NoteType::Private)]
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn pswap_chain_tracking_test(#[case] note_type: NoteType) {
    // One shared chain, two independent clients.
    let mock_rpc_api = prebuilt_rpc_api().await;
    let mut alice_client = create_pswap_test_client(&mock_rpc_api).await;
    let mut bob_client = create_pswap_test_client(&mock_rpc_api).await;

    let (alice_wallet, btc_faucet) =
        alice_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    let (bob_wallet, eth_faucet) =
        bob_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    alice_client
        .mint_and_consume(alice_wallet.id(), btc_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    bob_client
        .mint_and_consume(bob_wallet.id(), eth_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();

    // ── Alice creates the PSWAP offering 100 BTC for 50 ETH (2:1 rate). ──
    let offered_amount = 100u64;
    let requested_amount = 50u64;
    let offered_asset = FungibleAsset::new(btc_faucet.id(), offered_amount).unwrap();
    let requested_asset = FungibleAsset::new(eth_faucet.id(), requested_amount).unwrap();
    let pswap_data = PswapTransactionData::new(alice_wallet.id(), offered_asset, requested_asset);

    let create_request = TransactionRequestBuilder::new()
        .build_pswap_create(&pswap_data, note_type, note_type, None, alice_client.rng())
        .unwrap();

    let pswap_note = create_request.expected_output_own_notes()[0].clone();
    let pswap_typed = PswapNote::try_from(&pswap_note).unwrap();
    let order_id = pswap_typed.order_id();

    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), create_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    // Public-only: Bob discovers the order via the asset-pair tag. Private orders are exchanged
    // off-chain (the test hands `pswap_note` to Bob directly).
    if note_type == NoteType::Public {
        let pswap_tag = PswapNote::create_tag(note_type, &offered_asset, &requested_asset);
        bob_client.add_note_tag(pswap_tag).await.unwrap();
        bob_client.sync_state().await.unwrap();
    }

    // The creation hook installs a depth-0 Active lineage with the full amounts.
    let lineage = alice_client
        .pswap_lineage(order_id)
        .await
        .unwrap()
        .expect("creating a PSWAP should install a lineage row");
    assert_eq!(lineage.current_depth, 0);
    assert_eq!(lineage.state, PswapLineageState::Active);
    assert_eq!(lineage.remaining_offered.as_u64(), offered_amount);
    assert_eq!(lineage.remaining_requested.as_u64(), requested_amount);

    // A PSWAP attachment is a single word, so payback and remainder notes carry theirs on the sync
    // window. Nothing needs pre-registering on the mock.

    // ── Bob partial-fills: 25 ETH → 50 BTC payout, leaving 50 BTC / 25 ETH. ──
    let consume_request = TransactionRequestBuilder::new()
        .build_pswap_consume(
            &pswap_note,
            bob_wallet.id(),
            AssetAmount::new(25).unwrap(),
            AssetAmount::ZERO,
        )
        .unwrap();
    Box::pin(bob_client.submit_new_transaction(bob_wallet.id(), consume_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();
    alice_client.sync_state().await.unwrap();

    let lineage = alice_client.pswap_lineage(order_id).await.unwrap().unwrap();
    assert_eq!(lineage.current_depth, 1, "fill should advance the tip to depth 1");
    assert_eq!(lineage.state, PswapLineageState::Active);
    assert_eq!(lineage.remaining_offered.as_u64(), 50);
    assert_eq!(lineage.remaining_requested.as_u64(), 25);

    // Payback must land `Committed` (not `Unverified`) on Alice's side. For the public case the
    // standard screener path inserts it; for the private case the at_block_header path in
    // apply_pswap_round does. Either way, the row should be immediately consumable.
    let payback_attachment = PswapNoteAttachment::new(AssetAmount::new(25).unwrap(), order_id, 1);
    let payback_id = pswap_typed.payback_note(bob_wallet.id(), &payback_attachment).unwrap().id();
    let payback_record = alice_client
        .get_input_notes(NoteFilter::Unique(payback_id))
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("payback must be tracked in alice's input_notes");
    assert!(payback_record.is_committed(), "payback must land Committed");

    // ── Reclaim: Alice cancels the depth-1 tip via the order id. ──
    let cancel_request = alice_client.build_pswap_cancel_by_order(order_id).await.unwrap();
    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), cancel_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    let lineage = alice_client.pswap_lineage(order_id).await.unwrap().unwrap();
    assert_eq!(
        lineage.state,
        PswapLineageState::Reclaimed,
        "reclaiming the depth-1 tip should terminate the lineage"
    );

    // Terminal state must drop the asset-pair subscription.
    let asset_pair_tag = PswapNote::create_tag(note_type, &offered_asset, &requested_asset);
    assert!(
        !alice_client
            .get_note_tags()
            .await
            .unwrap()
            .iter()
            .any(|r| r.tag == asset_pair_tag),
        "asset-pair tag should be unsubscribed after Reclaimed"
    );

    // Alice consumes the ETH payback Bob's fill produced.
    let consumable = alice_client.get_consumable_notes(Some(alice_wallet.id())).await.unwrap();
    let payback_notes: Vec<Note> =
        consumable.iter().map(|(record, _)| record.try_into().unwrap()).collect();
    assert_eq!(payback_notes.len(), 1, "Alice should hold one ETH payback note");
    alice_client.consume_notes(alice_wallet.id(), &payback_notes).await.unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    let alice_account = alice_client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(eth_faucet.id()))
            .unwrap(),
        AssetAmount::new(25).unwrap(),
        "Alice should have received 25 ETH from the fill"
    );

    // BTC: 100 locked − 50 to Bob + 50 reclaimed = MINT − 50.
    let alice_account = alice_client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(btc_faucet.id()))
            .unwrap(),
        AssetAmount::new(MINT_AMOUNT - 50).unwrap(),
        "Alice's BTC should reflect 50 paid out and 50 reclaimed"
    );
}

/// Full-fill counterpart to [`pswap_chain_tracking_test`]. Bob consumes the entire requested side
/// in one transaction, so the script emits ONLY a payback (no remainder). Lineage moves `Active →
/// FullyFilled`, the asset-pair tag drops, and Alice consumes the full payback.
#[rstest]
#[case::public_pswap(NoteType::Public)]
#[case::private_pswap(NoteType::Private)]
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn pswap_full_fill_chain_tracking_test(#[case] note_type: NoteType) {
    let mock_rpc_api = prebuilt_rpc_api().await;
    let mut alice_client = create_pswap_test_client(&mock_rpc_api).await;
    let mut bob_client = create_pswap_test_client(&mock_rpc_api).await;

    let (alice_wallet, btc_faucet) =
        alice_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    let (bob_wallet, eth_faucet) =
        bob_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    alice_client
        .mint_and_consume(alice_wallet.id(), btc_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();
    bob_client
        .mint_and_consume(bob_wallet.id(), eth_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();

    let offered_amount = 100u64;
    let requested_amount = 50u64;
    let offered_asset = FungibleAsset::new(btc_faucet.id(), offered_amount).unwrap();
    let requested_asset = FungibleAsset::new(eth_faucet.id(), requested_amount).unwrap();
    let pswap_data = PswapTransactionData::new(alice_wallet.id(), offered_asset, requested_asset);

    let create_request = TransactionRequestBuilder::new()
        .build_pswap_create(&pswap_data, note_type, note_type, None, alice_client.rng())
        .unwrap();
    let pswap_note = create_request.expected_output_own_notes()[0].clone();
    let pswap_typed = PswapNote::try_from(&pswap_note).unwrap();
    let order_id = pswap_typed.order_id();

    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), create_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    if note_type == NoteType::Public {
        let pswap_tag = PswapNote::create_tag(note_type, &offered_asset, &requested_asset);
        bob_client.add_note_tag(pswap_tag).await.unwrap();
        bob_client.sync_state().await.unwrap();
    }

    // Bob full-fills: consumes the entire 50 ETH side → only a payback note is emitted.
    let consume_request = TransactionRequestBuilder::new()
        .build_pswap_consume(
            &pswap_note,
            bob_wallet.id(),
            AssetAmount::new(requested_amount).unwrap(),
            AssetAmount::ZERO,
        )
        .unwrap();
    Box::pin(bob_client.submit_new_transaction(bob_wallet.id(), consume_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();
    alice_client.sync_state().await.unwrap();

    let lineage = alice_client.pswap_lineage(order_id).await.unwrap().unwrap();
    assert_eq!(lineage.current_depth, 1, "full fill is a single round");
    assert_eq!(lineage.state, PswapLineageState::FullyFilled);
    assert_eq!(lineage.remaining_offered.as_u64(), 0);
    assert_eq!(lineage.remaining_requested.as_u64(), 0);

    // FullyFilled must drop the asset-pair subscription (same code path as Reclaimed).
    let asset_pair_tag = PswapNote::create_tag(note_type, &offered_asset, &requested_asset);
    assert!(
        !alice_client
            .get_note_tags()
            .await
            .unwrap()
            .iter()
            .any(|r| r.tag == asset_pair_tag),
        "asset-pair tag should be unsubscribed after FullyFilled"
    );

    // Alice consumes the full ETH payback (50 ETH — the full requested side).
    let consumable = alice_client.get_consumable_notes(Some(alice_wallet.id())).await.unwrap();
    let payback_notes: Vec<Note> =
        consumable.iter().map(|(record, _)| record.try_into().unwrap()).collect();
    assert_eq!(payback_notes.len(), 1, "Alice should hold one ETH payback note");
    alice_client.consume_notes(alice_wallet.id(), &payback_notes).await.unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    let alice_account = alice_client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(eth_faucet.id()))
            .unwrap(),
        AssetAmount::new(requested_amount).unwrap(),
        "Alice should have received the full 50 ETH"
    );
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(btc_faucet.id()))
            .unwrap(),
        AssetAmount::new(MINT_AMOUNT - offered_amount).unwrap(),
        "Alice's BTC should reflect the full 100 paid out"
    );
}

/// Cross-sync multi-round lineage tracking. Bob fills the same order twice in *separate* blocks,
/// consuming his own round-1 remainder as the round-2 input. This is the scenario the
/// `build_pswap_consume` fix unblocks: a consumer's fill registers no expected future notes, so the
/// remainder is no longer left in Bob's store as a proofless, un-consumable duplicate. After round
/// 1 it instead lands in Bob's store as a Committed note via the output-note screening path, which
/// makes it cleanly consumable in round 2. Alice's lineage must walk depth 0 → 1 → 2 and then
/// Reclaim the final tip.
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn pswap_multi_round_chain_tracking_test() {
    let note_type = NoteType::Public;
    let mock_rpc_api = prebuilt_rpc_api().await;
    let mut alice_client = create_pswap_test_client(&mock_rpc_api).await;
    let mut bob_client = create_pswap_test_client(&mock_rpc_api).await;

    let (alice_wallet, btc_faucet) =
        alice_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    let (bob_wallet, eth_faucet) =
        bob_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    alice_client
        .mint_and_consume(alice_wallet.id(), btc_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();
    bob_client
        .mint_and_consume(bob_wallet.id(), eth_faucet.id(), NoteType::Private)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();

    // ── Alice creates the PSWAP offering 100 BTC for 50 ETH (2:1 rate). ──
    let offered_amount = 100u64;
    let requested_amount = 50u64;
    let offered_asset = FungibleAsset::new(btc_faucet.id(), offered_amount).unwrap();
    let requested_asset = FungibleAsset::new(eth_faucet.id(), requested_amount).unwrap();
    let pswap_data = PswapTransactionData::new(alice_wallet.id(), offered_asset, requested_asset);

    let create_request = TransactionRequestBuilder::new()
        .build_pswap_create(&pswap_data, note_type, note_type, None, alice_client.rng())
        .unwrap();
    let pswap_note = create_request.expected_output_own_notes()[0].clone();
    let pswap_typed = PswapNote::try_from(&pswap_note).unwrap();
    let order_id = pswap_typed.order_id();

    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), create_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    // Bob discovers the public order via the asset-pair tag.
    let pswap_tag = PswapNote::create_tag(note_type, &offered_asset, &requested_asset);
    bob_client.add_note_tag(pswap_tag).await.unwrap();
    bob_client.sync_state().await.unwrap();

    // ── Round 1: Bob fills 25 ETH → 50 BTC payout, leaving 50 BTC / 25 ETH. ──
    let consume_request = TransactionRequestBuilder::new()
        .build_pswap_consume(
            &pswap_note,
            bob_wallet.id(),
            AssetAmount::new(25).unwrap(),
            AssetAmount::ZERO,
        )
        .unwrap();
    Box::pin(bob_client.submit_new_transaction(bob_wallet.id(), consume_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();
    alice_client.sync_state().await.unwrap();

    let lineage = alice_client.pswap_lineage(order_id).await.unwrap().unwrap();
    assert_eq!(lineage.current_depth, 1, "round 1 advances the tip to depth 1");
    assert_eq!(lineage.state, PswapLineageState::Active);
    assert_eq!(lineage.remaining_offered.as_u64(), 50);
    assert_eq!(lineage.remaining_requested.as_u64(), 25);

    // Bob's round-1 remainder must be tracked as a consumable note in his own store. A proofless
    // `expected_future_notes` duplicate could never be consumed and would block round 2.
    let bob_consumable = bob_client.get_consumable_notes(Some(bob_wallet.id())).await.unwrap();
    let remainder_r1 = bob_consumable
        .iter()
        .find_map(|(record, _)| {
            let note: Note = record.try_into().ok()?;
            PswapNote::try_from(&note).ok()?;
            Some(note)
        })
        .expect("Bob should hold his round-1 remainder as a consumable PSWAP note");

    // ── Round 2 (separate block): Bob consumes his own remainder, filling 10 ETH → 20 BTC,
    //    leaving 30 BTC / 15 ETH. ──
    let consume_request = TransactionRequestBuilder::new()
        .build_pswap_consume(
            &remainder_r1,
            bob_wallet.id(),
            AssetAmount::new(10).unwrap(),
            AssetAmount::ZERO,
        )
        .unwrap();
    Box::pin(bob_client.submit_new_transaction(bob_wallet.id(), consume_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    bob_client.sync_state().await.unwrap();
    alice_client.sync_state().await.unwrap();

    let lineage = alice_client.pswap_lineage(order_id).await.unwrap().unwrap();
    assert_eq!(lineage.current_depth, 2, "round 2 advances the tip to depth 2");
    assert_eq!(lineage.state, PswapLineageState::Active);
    assert_eq!(lineage.remaining_offered.as_u64(), 30);
    assert_eq!(lineage.remaining_requested.as_u64(), 15);

    // ── Reclaim: Alice cancels the depth-2 tip via the order id. ──
    let cancel_request = alice_client.build_pswap_cancel_by_order(order_id).await.unwrap();
    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), cancel_request))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    let lineage = alice_client.pswap_lineage(order_id).await.unwrap().unwrap();
    assert_eq!(
        lineage.state,
        PswapLineageState::Reclaimed,
        "reclaiming the depth-2 tip should terminate the lineage"
    );

    // Alice consumes both ETH paybacks (25 + 10 = 35 ETH).
    let consumable = alice_client.get_consumable_notes(Some(alice_wallet.id())).await.unwrap();
    let payback_notes: Vec<Note> =
        consumable.iter().map(|(record, _)| record.try_into().unwrap()).collect();
    assert_eq!(payback_notes.len(), 2, "Alice should hold two ETH paybacks (one per round)");
    alice_client.consume_notes(alice_wallet.id(), &payback_notes).await.unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    let alice_account = alice_client.get_account(alice_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(eth_faucet.id()))
            .unwrap(),
        AssetAmount::new(35).unwrap(),
        "Alice should have received 25 + 10 = 35 ETH across both rounds"
    );
    // BTC: 100 locked − 70 paid out (50 + 20) + 30 reclaimed = MINT − 70.
    assert_eq!(
        alice_account
            .vault()
            .get_balance(AssetId::new_fungible(btc_faucet.id()))
            .unwrap(),
        AssetAmount::new(MINT_AMOUNT - 70).unwrap(),
        "Alice's BTC should reflect 70 paid out and 30 reclaimed"
    );

    // Bob received 50 + 20 = 70 BTC and paid 25 + 10 = 35 ETH across both fills.
    let bob_account = bob_client.get_account(bob_wallet.id()).await.unwrap().unwrap();
    assert_eq!(
        bob_account.vault().get_balance(AssetId::new_fungible(btc_faucet.id())).unwrap(),
        AssetAmount::new(70).unwrap(),
        "Bob should have received 70 BTC across both fills"
    );
    assert_eq!(
        bob_account.vault().get_balance(AssetId::new_fungible(eth_faucet.id())).unwrap(),
        AssetAmount::new(MINT_AMOUNT - 35).unwrap(),
        "Bob should have paid 35 ETH across both fills"
    );
}

/// Two PSWAP orders for the same asset pair share one asset-pair tag (one `Subscription` row per
/// order). Terminating one must not cancel the other's subscription; only when the LAST order on
/// the pair terminates does the tag drop out of the client's tracked-tag set.
#[tokio::test]
async fn pswap_asset_pair_tag_isolated_per_order() {
    let mock_rpc_api = prebuilt_rpc_api().await;
    let mut alice_client = create_pswap_test_client(&mock_rpc_api).await;

    let (alice_wallet, btc_faucet) =
        alice_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    // Second faucet only — its `_throwaway_wallet` is unused; we just need the ETH faucet id.
    let (_throwaway_wallet, eth_faucet) =
        alice_client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();

    alice_client
        .mint_and_consume(alice_wallet.id(), btc_faucet.id(), NoteType::Public)
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();

    // Helper: build, submit, and sync one PSWAP. Returns the order id.
    let mut create_order = async |offered: u64, requested: u64| -> Felt {
        let data = PswapTransactionData::new(
            alice_wallet.id(),
            FungibleAsset::new(btc_faucet.id(), offered).unwrap(),
            FungibleAsset::new(eth_faucet.id(), requested).unwrap(),
        );
        let request = TransactionRequestBuilder::new()
            .build_pswap_create(&data, NoteType::Public, NoteType::Public, None, alice_client.rng())
            .unwrap();
        let note = request.expected_output_own_notes()[0].clone();
        let order_id = PswapNote::try_from(&note).unwrap().order_id();
        Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), request))
            .await
            .unwrap();
        mock_rpc_api.prove_block();
        alice_client.sync_state().await.unwrap();
        order_id
    };

    let order_id_a = create_order(40, 20).await;
    let order_id_b = create_order(30, 15).await;

    // Same (note_type, offered_faucet, requested_faucet) → same tag for both orders.
    let asset_pair_tag = PswapNote::create_tag(
        NoteType::Public,
        &FungibleAsset::new(btc_faucet.id(), 40).unwrap(),
        &FungibleAsset::new(eth_faucet.id(), 20).unwrap(),
    );
    let pair_subscriptions = async |client: &TestClient| -> usize {
        client
            .get_note_tags()
            .await
            .unwrap()
            .into_iter()
            .filter(|r| {
                r.tag == asset_pair_tag && matches!(r.source, NoteTagSource::Subscription(_))
            })
            .count()
    };
    assert_eq!(pair_subscriptions(&alice_client).await, 2, "both orders subscribe the tag");

    // Reclaim order A.
    let cancel_a = alice_client.build_pswap_cancel_by_order(order_id_a).await.unwrap();
    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), cancel_a))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();
    assert_eq!(
        pair_subscriptions(&alice_client).await,
        1,
        "order B's subscription must survive order A's reclaim",
    );

    // Reclaim order B.
    let cancel_b = alice_client.build_pswap_cancel_by_order(order_id_b).await.unwrap();
    Box::pin(alice_client.submit_new_transaction(alice_wallet.id(), cancel_b))
        .await
        .unwrap();
    mock_rpc_api.prove_block();
    alice_client.sync_state().await.unwrap();
    assert_eq!(
        pair_subscriptions(&alice_client).await,
        0,
        "tag must be fully unsubscribed once the last order terminates",
    );
}

#[tokio::test]
async fn empty_storage_map() {
    let (mut client, _) = create_test_client().await;

    let storage_map = StorageMap::new();

    let component_code = CodeBuilder::default()
        .compile_component_code(
            "miden::testing::dummy_component",
            "pub proc dummy
                nop
            end",
        )
        .unwrap();
    let map_slot_name = StorageSlotName::new(EMPTY_STORAGE_MAP_SLOT_NAME).unwrap();
    let map_slot = StorageSlot::with_map(map_slot_name, storage_map);
    let component = AccountComponent::new(
        component_code,
        vec![map_slot],
        AccountComponentMetadata::new("miden::testing::dummy_component"),
    )
    .unwrap();

    let key_pair = AuthSecretKey::new_falcon512_eidos();
    let pub_key = key_pair.public_key();

    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);

    let account = AccountBuilder::new(init_seed)
        .account_type(AccountType::Public)
        .with_component(AuthSingleSig::new(Approver::new(
            pub_key.to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        )))
        .with_component(BasicWallet)
        .with_component(component)
        .build_with_schema_commitment()
        .unwrap();

    let account_id = account.id();

    client.keystore().add_key(&key_pair, account_id).await.unwrap();

    client.add_account(&account, false).await.unwrap();

    let fetched_storage_commitment =
        client.account_reader(account_id).storage_commitment().await.unwrap();

    assert_eq!(account.storage().to_commitment(), fetched_storage_commitment);
}

const MAP_KEY: [Felt; 4] = [
    Felt::new_unchecked(42),
    Felt::new_unchecked(42),
    Felt::new_unchecked(42),
    Felt::new_unchecked(42),
];
const BUMP_MAP_SLOT_NAME: &str = "miden::testing::bump_map::map";
const EMPTY_STORAGE_MAP_SLOT_NAME: &str = "miden::testing::empty_storage_map::map";
// MASM code used by `storage_and_vault_proofs*` tests to mutate a storage map.
const BUMP_MAP_CODE: &str = r#"
                use miden::core::word

                const MAP_SLOT = word("miden::testing::bump_map::map")

                @account_procedure
                pub proc bump_map_item
                    # map key
                    push.{map_key}

                    # push slot_id_prefix, slot_id_suffix for the map slot
                    push.MAP_SLOT[0..2]

                    exec.::miden::protocol::active_account::get_map_item
                    add.1
                    push.{map_key}

                    # push slot_id_prefix, slot_id_suffix for the map slot
                    push.MAP_SLOT[0..2]
                    exec.::miden::protocol::native_account::set_map_item
                    dropw
                    # => [OLD_VALUE]

                    dupw

                    # push slot_id_prefix, slot_id_suffix for the map slot
                    push.MAP_SLOT[0..2]

                    # Set a new item each time as the value keeps changing
                    exec.::miden::protocol::native_account::set_map_item
                    dropw dropw
                end"#;

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn storage_and_vault_proofs() {
    let (mut client, mock_rpc_api) = create_test_client().await;

    // Create an account that will accept assets (basic wallet) but also that has a storage map that
    // can be updated.
    let mut storage_map = StorageMap::new();
    storage_map
        .insert(
            StorageMapKey::new(MAP_KEY.into()),
            [Felt::from(0u32), Felt::from(0u32), Felt::from(0u32), Felt::from(1u32)].into(),
        )
        .unwrap();

    let bump_component_code = CodeBuilder::default()
        .compile_component_code(
            "miden::testing::bump_map_component",
            BUMP_MAP_CODE.replace("{map_key}", &Word::from(MAP_KEY).to_hex()),
        )
        .unwrap();
    let bump_map_slot_name = StorageSlotName::new(BUMP_MAP_SLOT_NAME).unwrap();
    let bump_map_slot = StorageSlot::with_map(bump_map_slot_name.clone(), storage_map);
    let bump_item_component = AccountComponent::new(
        bump_component_code,
        vec![bump_map_slot],
        AccountComponentMetadata::new("miden::testing::bump_map_component"),
    )
    .unwrap();

    // Build script that bumps the storage map item and adds a new one each time.
    let tx_script = CodeBuilder::new()
        .with_linked_module(
            "external_contract::bump_item_contract",
            BUMP_MAP_CODE.replace("{map_key}", &Word::from(MAP_KEY).to_hex()),
        )
        .unwrap()
        .compile_tx_script(
            "use external_contract::bump_item_contract
            @transaction_script
            pub proc main
                call.bump_item_contract::bump_map_item
            end",
        )
        .unwrap();

    let key_pair = AuthSecretKey::new_falcon512_eidos();
    let pub_key = key_pair.public_key();

    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);

    let account = AccountBuilder::new(init_seed)
        .account_type(AccountType::Public)
        .with_component(AuthSingleSig::new(Approver::new(
            pub_key.to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        )))
        .with_component(BasicWallet)
        .with_component(bump_item_component)
        .build_with_schema_commitment()
        .unwrap();

    client.keystore().add_key(&key_pair, account.id()).await.unwrap();

    client.add_account(&account, false).await.unwrap();

    let account_id = account.id();

    // Add assets and modify storage map multiple times
    for _ in 0..5 {
        let faucet_account = client.insert_faucet(AccountType::Public).await.unwrap();

        let faucet_account_id = faucet_account.id();

        client
            .mint_and_consume(account_id, faucet_account_id, NoteType::Private)
            .await
            .unwrap();
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();

        let tx_request = TransactionRequestBuilder::new()
            .custom_script(tx_script.clone())
            .build()
            .unwrap();
        Box::pin(client.submit_new_transaction(account_id, tx_request)).await.unwrap();
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();

        // Check that retrieved vault and storage match with the account.
        let account_reader = client.account_reader(account_id);
        let account_storage_commitment = account_reader.storage_commitment().await.unwrap();
        let account_vault_root = account_reader.vault_root().await.unwrap();

        let storage = client
            .test_store()
            .get_account_storage(account_id, AccountStorageFilter::All)
            .await
            .unwrap();
        let vault = client.test_store().get_account_vault(account_id).await.unwrap();

        assert_eq!(account_storage_commitment, storage.to_commitment());
        assert_eq!(account_vault_root, vault.root());

        // Check that specific asset proof matches the one in the vault
        let asset_id = AssetId::new_fungible(faucet_account_id);
        let (asset, witness) = client
            .test_store()
            .get_account_asset(account_id, asset_id)
            .await
            .unwrap()
            .unwrap();

        let expected_witness = vault.open(asset.id());
        assert_eq!(witness, expected_witness);

        // Check that specific map item proof matches the one in the storage
        let (value, proof) = client
            .test_store()
            .get_account_map_item(
                account_id,
                bump_map_slot_name.clone(),
                StorageMapKey::new(MAP_KEY.into()),
            )
            .await
            .unwrap();

        let map_slot = storage
            .slots()
            .iter()
            .find(|slot| slot.name() == &bump_map_slot_name)
            .expect("storage should contain bump map slot");
        let StorageSlotContent::Map(map) = map_slot.content() else {
            panic!("Expected bump map slot content to be a map");
        };

        assert_eq!(value, map.get(&StorageMapKey::new(MAP_KEY.into())));
        assert_eq!(proof, map.open(&StorageMapKey::new(MAP_KEY.into())));
    }
}

#[tokio::test]
async fn account_addresses_basic_wallet() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = Account::mock(
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2,
        [AuthSingleSig::new(Approver::new(
            PublicKeyCommitment::from(EMPTY_WORD),
            AuthSchemeId::Falcon512Eidos,
        ))],
    );

    client.add_account(&account, false).await.unwrap();
    let addresses = client.account_reader(account.id()).addresses().await.unwrap();

    let unspecified_default_address = Address::new(account.id());
    assert!(addresses.contains(&unspecified_default_address));

    // Even when the account has a basic wallet, the address list should not contain it by default
    let routing_params = RoutingParameters::new(AddressInterface::BasicWallet);
    let basic_wallet_address = Address::new(account.id()).with_routing_parameters(routing_params);
    assert!(!addresses.contains(&basic_wallet_address));
}

#[tokio::test]
async fn account_addresses_non_basic_wallet() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = Account::mock_non_fungible_faucet(ACCOUNT_ID_PUBLIC_NON_FUNGIBLE_FAUCET);

    client.add_account(&account, false).await.unwrap();
    let addresses = client.account_reader(account.id()).addresses().await.unwrap();

    let unspecified_default_address = Address::new(account.id());
    assert!(addresses.contains(&unspecified_default_address));

    let routing_params = RoutingParameters::new(AddressInterface::BasicWallet);
    let basic_wallet_address = Address::new(account.id()).with_routing_parameters(routing_params);
    assert!(!addresses.contains(&basic_wallet_address));
}

#[tokio::test]
async fn account_add_address_after_creation() {
    // generate test client with a random store name
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let account = Account::mock(
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_2,
        [AuthSingleSig::new(Approver::new(
            PublicKeyCommitment::from(EMPTY_WORD),
            AuthSchemeId::Falcon512Eidos,
        ))],
    );

    client.add_account(&account, false).await.unwrap();

    let default_address = Address::new(account.id());

    // The address cannot be added again as it is already present after account creation
    assert!(client.add_address(default_address.clone(), account.id()).await.is_err());

    // An address with different routing parameters can be added
    let routing_params = RoutingParameters::new(AddressInterface::BasicWallet);
    let basic_wallet_address = Address::new(account.id()).with_routing_parameters(routing_params);
    assert!(client.add_address(basic_wallet_address.clone(), account.id()).await.is_ok());

    // We can remove the default address and the note tag is still present
    assert!(client.remove_address(default_address.clone()).await.unwrap());
    let derived_note_tag = default_address.to_note_tag();
    let note_tag_record = NoteTagRecord::with_account_source(derived_note_tag, account.id());
    let note_tags = client.get_note_tags().await.unwrap();
    assert!(note_tags.contains(&note_tag_record));

    // If we remove all addresses, note tag should be removed
    assert!(client.remove_address(basic_wallet_address.clone()).await.unwrap());
    let note_tags = client.get_note_tags().await.unwrap();
    assert!(!note_tags.contains(&note_tag_record));
    assert!(
        !client
            .test_store()
            .get_unique_note_tags()
            .await
            .unwrap()
            .contains(&derived_note_tag)
    );

    // Removing an address that isn't tracked reports that nothing was removed
    assert!(!client.remove_address(basic_wallet_address).await.unwrap());

    // Then add it again
    assert!(client.add_address(default_address, account.id()).await.is_ok());

    // Derived note tag should now be available
    let note_tags = client.get_note_tags().await.unwrap();
    assert!(note_tags.contains(&note_tag_record));
    assert!(
        client
            .test_store()
            .get_unique_note_tags()
            .await
            .unwrap()
            .contains(&derived_note_tag)
    );
}

async fn insert_random_account(client: &mut TestClient) -> Result<AccountId, ClientError> {
    let mut init_seed = [0u8; 32];

    loop {
        client.rng().fill_bytes(&mut init_seed);

        let account = AccountBuilder::new(init_seed)
            .account_type(AccountType::Private)
            .with_component(AuthSingleSig::new(Approver::new(
                PublicKeyCommitment::from(EMPTY_WORD),
                AuthSchemeId::Falcon512Eidos,
            )))
            .with_component(BasicWallet)
            .build()
            .unwrap();

        let tag = Address::new(account.id()).to_note_tag();
        if client.get_note_tags().await?.iter().any(|record| record.tag == tag) {
            continue;
        }

        match client.add_account(&account, false).await {
            Err(ClientError::AccountAlreadyTracked(_)) => {},
            result => return result.map(|()| account.id()),
        }
    }
}

async fn fill_account_tags(client: &mut TestClient) -> AccountId {
    let mut account_id = None;
    for _ in 0..MockClient::<()>::MAX_NOTE_TAGS_PER_TRANSPORT_REQUEST {
        account_id = Some(insert_random_account(client).await.unwrap());
    }
    account_id.unwrap()
}

#[tokio::test]
async fn account_add_allows_tags_beyond_transport_request_limit() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    client.add_note_tag(NoteTag::new(u32::MAX)).await.unwrap();
    let account_id = fill_account_tags(&mut client).await;

    insert_random_account(&mut client).await.unwrap();

    let routing_params = RoutingParameters::new(AddressInterface::BasicWallet)
        .with_note_tag_len(NoteTag::MAX_ACCOUNT_TARGET_TAG_LENGTH)
        .unwrap();
    let address = Address::new(account_id).with_routing_parameters(routing_params);
    client.add_address(address, account_id).await.unwrap();
}

#[tokio::test]
async fn import_watched_account_by_id_ignores_tag_limit() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let rpc_api = MockRpcApi::new(mock_chain_builder.build().unwrap());
    let mut client =
        TestClient::from(mock_client_builder(Arc::new(rpc_api)).await.build().await.unwrap());

    fill_account_tags(&mut client).await;

    client.import_watched_account_by_id(account.id()).await.unwrap();
}

/// Builds a client on a mock chain with one public account, plus a second chain that holds the same
/// account under a different account root. Swapping the second chain into the RPC afterwards
/// simulates a node serving a witness that does not open under the header the client synced.
async fn client_with_forgeable_account_root() -> (TestClient, MockRpcApi, MockChain, Account) {
    let mut honest_builder = MockChainBuilder::new();
    let account = honest_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let honest_chain = honest_builder.build().unwrap();

    // The builder derives its accounts deterministically, so the first account of this chain is the
    // honest chain's account, and the second one changes the account root.
    let mut forged_builder = MockChainBuilder::new();
    let same_account = forged_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    assert_eq!(same_account.to_commitment(), account.to_commitment());
    forged_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let forged_chain = forged_builder.build().unwrap();
    assert_ne!(
        honest_chain.latest_block_header().account_root(),
        forged_chain.latest_block_header().account_root(),
    );

    let rpc_api = MockRpcApi::new(honest_chain);
    let client = mock_client_builder(Arc::new(rpc_api.clone())).await.build().await.unwrap();
    let client = TestClient::from(client);

    (client, rpc_api, forged_chain, account)
}

#[tokio::test]
async fn import_account_by_id_rejects_witness_not_under_the_synced_header() {
    let (mut client, rpc_api, forged_chain, account) = client_with_forgeable_account_root().await;

    // The node now answers from a chain whose account root is not the one the client synced. The
    // account is the same, so only the witness gives the forgery away.
    *rpc_api.mock_chain.write() = forged_chain;

    let err = client
        .import_account_by_id(account.id())
        .await
        .expect_err("a witness that does not open under the synced header must be rejected");
    assert!(matches!(err, ClientError::ChainValidationError(_)), "unexpected error: {err:?}");
    assert!(client.get_account(account.id()).await.unwrap().is_none());
}

#[tokio::test]
async fn import_watched_account_by_id_rejects_already_tracked_native_account() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let account_id = account.id();
    let rpc_api = MockRpcApi::new(mock_chain_builder.build().unwrap());
    let arc_rpc_api = Arc::new(rpc_api);
    let mut client = mock_client_builder(arc_rpc_api).await.build().await.unwrap();

    client.add_account(&account, false).await.unwrap();

    let default_note_tag_record =
        NoteTagRecord::with_account_source(Address::new(account_id).to_note_tag(), account_id);
    let routing_params = RoutingParameters::new(AddressInterface::BasicWallet)
        .with_note_tag_len(NoteTag::MAX_ACCOUNT_TARGET_TAG_LENGTH)
        .unwrap();
    let extra_address = Address::new(account_id).with_routing_parameters(routing_params);
    let extra_address_note_tag_record =
        NoteTagRecord::with_account_source(extra_address.to_note_tag(), account_id);

    client.add_address(extra_address, account_id).await.unwrap();

    let note_tags = client.get_note_tags().await.unwrap();
    assert!(note_tags.contains(&default_note_tag_record));
    assert!(note_tags.contains(&extra_address_note_tag_record));

    let err = client
        .import_watched_account_by_id(account_id)
        .await
        .expect_err("watched import must reject already-tracked native account");
    assert!(matches!(err, ClientError::AccountWatchedMismatch(id) if id == account_id));

    // Native tags must still be there and the account must still be native.
    let note_tags = client.get_note_tags().await.unwrap();
    assert!(note_tags.contains(&default_note_tag_record));
    assert!(note_tags.contains(&extra_address_note_tag_record));
    let account_record = client.test_store().get_account(account_id).await.unwrap().unwrap();
    assert!(!account_record.is_watched());
}

#[tokio::test]
async fn add_address_to_watched_account_does_not_track_its_tag() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let account_id = account.id();
    let rpc_api = MockRpcApi::new(mock_chain_builder.build().unwrap());
    let mut client =
        TestClient::from(mock_client_builder(Arc::new(rpc_api)).await.build().await.unwrap());

    client.import_watched_account_by_id(account_id).await.unwrap();

    let routing_params = RoutingParameters::new(AddressInterface::BasicWallet)
        .with_note_tag_len(NoteTag::MAX_ACCOUNT_TARGET_TAG_LENGTH)
        .unwrap();
    let address = Address::new(account_id).with_routing_parameters(routing_params);
    client.add_address(address.clone(), account_id).await.unwrap();

    let addresses = client.test_store().get_addresses_by_account_id(account_id).await.unwrap();
    assert!(addresses.contains(&address));

    let note_tags = client.get_note_tags().await.unwrap();
    assert!(
        !note_tags
            .iter()
            .any(|record| matches!(record.source, NoteTagSource::Account(_))),
        "a watched account must not have account note tags, got {note_tags:?}"
    );
    let unique_tags = client.test_store().get_unique_note_tags().await.unwrap();
    assert!(!unique_tags.contains(&address.to_note_tag()));
    assert!(!unique_tags.contains(&Address::new(account_id).to_note_tag()));
}

#[tokio::test]
async fn removing_user_tag_keeps_equal_account_tag() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;
    let account_id = insert_random_account(&mut client).await.unwrap();
    let account_tag = Address::new(account_id).to_note_tag();
    let account_record = NoteTagRecord::with_account_source(account_tag, account_id);
    let user_record = NoteTagRecord {
        tag: account_tag,
        source: NoteTagSource::User,
    };

    assert!(client.add_note_tag(account_tag).await.unwrap());
    let note_tags = client.get_note_tags().await.unwrap();
    assert!(note_tags.contains(&account_record));
    assert!(note_tags.contains(&user_record));

    assert!(client.remove_note_tag(account_tag).await.unwrap());
    let note_tags = client.get_note_tags().await.unwrap();
    assert!(note_tags.contains(&account_record));
    assert!(!note_tags.contains(&user_record));
    assert!(client.test_store().get_unique_note_tags().await.unwrap().contains(&account_tag));

    // The user API cannot remove an account tag.
    assert!(!client.remove_note_tag(account_tag).await.unwrap());
    assert!(client.get_note_tags().await.unwrap().contains(&account_record));
}

#[tokio::test]
async fn consume_note_with_custom_script() {
    let (mut client, mock_rpc_api) = create_test_client().await;

    let (sender_account, receiver_account, faucet_account) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let sender_id = sender_account.id();
    let receiver_id = receiver_account.id();
    let faucet_id = faucet_account.id();

    client.mint_and_consume(sender_id, faucet_id, NoteType::Private).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let custom_note_script = "
        use miden::core::sys
        @note_script
        pub proc main
            exec.sys::truncate_stack
        end
    ";
    let note_script = client.code_builder().compile_note_script(custom_note_script).unwrap();

    let note_storage = NoteStorage::new(vec![]).unwrap();
    let serial_num = client.rng().random::<Word>();
    let note_metadata = PartialNoteMetadata::new(sender_id, NoteType::Private)
        .with_tag(NoteTag::with_account_target(receiver_id));
    let note_assets = NoteAssets::new(vec![]).unwrap();
    let note_recipient = NoteRecipient::new(serial_num, note_script.clone(), note_storage);
    let custom_note = Note::new(note_assets, note_metadata, note_recipient);

    // At this point, the note script should no be stored locally
    assert!(client.test_store().get_note_script(note_script.root().into()).await.is_err());

    let tx_request = TransactionRequestBuilder::new()
        .own_output_notes(vec![custom_note.clone()])
        .build()
        .unwrap();
    let _tx_id = Box::pin(client.submit_new_transaction(sender_id, tx_request)).await.unwrap();
    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // At this point, the note script should be stored locally
    let stored_script =
        client.test_store().get_note_script(note_script.root().into()).await.unwrap();
    assert_eq!(stored_script.root().to_hex(), note_script.root().to_hex());

    // Consume note
    let transaction_request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![custom_note.clone()])
        .unwrap();

    // The transaction should be submitted successfully
    let _transaction = Box::pin(client.submit_new_transaction(receiver_id, transaction_request))
        .await
        .unwrap();

    mock_rpc_api.prove_block();
    client.sync_state().await.unwrap();
}

/// The chain keeps only the script root of a public note, and the code registry holds the code. A
/// client that never held the script syncs the registry and consumes the note.
#[tokio::test]
async fn synced_public_note_with_custom_script_is_consumed() {
    let (mut sender, mock_rpc_api) = create_test_client().await;
    let mut receiver = TestClient::from(
        mock_client_builder(Arc::new(mock_rpc_api.clone())).await.build().await.unwrap(),
    );

    let sender_id = sender.insert_wallet(AccountType::Private).await.unwrap().id();
    let receiver_id = receiver.insert_wallet(AccountType::Private).await.unwrap().id();

    let note_script = sender
        .code_builder()
        .compile_note_script(
            "
            use miden::core::sys
            @note_script
            pub proc main
                push.1 drop
                exec.sys::truncate_stack
            end
            ",
        )
        .unwrap();
    let note = Note::new(
        NoteAssets::new(vec![]).unwrap(),
        PartialNoteMetadata::new(sender_id, NoteType::Public)
            .with_tag(NoteTag::with_account_target(receiver_id)),
        NoteRecipient::new(
            sender.rng().random::<Word>(),
            note_script.clone(),
            NoteStorage::new(vec![]).unwrap(),
        ),
    );

    let tx_request = TransactionRequestBuilder::new()
        .own_output_notes(vec![note.clone()])
        .build()
        .unwrap();
    Box::pin(sender.submit_new_transaction(sender_id, tx_request)).await.unwrap();
    mock_rpc_api.prove_block();

    receiver.sync_state().await.unwrap();
    let synced_note: Note = receiver
        .get_input_note(note.id())
        .await
        .unwrap()
        .expect("the receiver should track the note")
        .try_into()
        .unwrap();
    assert!(
        synced_note.script().mast().local_procedure_digests().next().is_none(),
        "the node should return only the script root"
    );

    let tx_request =
        TransactionRequestBuilder::new().build_consume_notes(vec![synced_note]).unwrap();
    let result = Box::pin(receiver.execute_transaction(receiver_id, tx_request)).await.unwrap();

    // The validators need the script code in the transaction inputs.
    let executed_script = result
        .executed_transaction()
        .tx_inputs()
        .input_notes()
        .get_note(0)
        .note()
        .script();
    assert_eq!(executed_script.root(), note_script.root());
    assert!(executed_script.mast().local_procedure_digests().next().is_some());
}

/// The node fails a code registry request if the merged code of the range exceeds the limits of a
/// patch. The client then requests the range in parts.
#[tokio::test]
async fn code_registry_sync_splits_a_range_that_the_node_rejects() {
    let (mut client, mock_rpc_api) = create_test_client().await;
    mock_rpc_api.prove_block();
    mock_rpc_api.prove_block();

    mock_rpc_api.fail_next_call(
        RpcEndpoint::SyncCodeRegistry,
        RpcError::RequestError {
            endpoint: RpcEndpoint::SyncCodeRegistry,
            error_kind: GrpcError::Internal,
            endpoint_error: None,
            source: None,
        },
    );
    client.sync_state().await.unwrap();

    let chain_tip_header = client.get_latest_block_header().await.unwrap();
    assert_eq!(
        client.test_store().get_code_tree_root().await.unwrap(),
        chain_tip_header.code_tree_root()
    );
}

/// The first sync inserts the code of the genesis configuration into the code registry, and the
/// client does not request this code from the node.
#[tokio::test]
async fn seeded_genesis_code_is_not_requested_from_the_node() {
    use miden_protocol::transaction::TransactionKernel;
    use miden_protocol::{CoreLibrary, ProtocolLib};
    use miden_standards::StandardsLib;

    // The genesis block of the default mock chain registers the code of these libraries.
    let genesis_code = [
        TransactionKernel::package(),
        CoreLibrary::default().package(),
        ProtocolLib::default().package(),
        StandardsLib::default().package(),
    ]
    .map(|library| library.mast_forest().clone());

    let rpc_api = MockRpcApi::default();
    rpc_api.prove_block();
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(rpc_api.clone()))
            .await
            .genesis(GenesisConfig::new().with_code(genesis_code))
            .build()
            .await
            .unwrap(),
    );

    // The sync fails if the client requests the code registry.
    rpc_api.fail_next_call(
        RpcEndpoint::SyncCodeRegistry,
        RpcError::InvalidResponse("the client requested the code registry".into()),
    );
    client.sync_state().await.unwrap();

    let chain_tip_header = client.get_latest_block_header().await.unwrap();
    assert_eq!(
        client.test_store().get_code_tree_root().await.unwrap(),
        chain_tip_header.code_tree_root()
    );
}

/// The sync fails if the code of the genesis configuration does not produce the code tree root of
/// the genesis block.
#[tokio::test]
async fn genesis_code_that_does_not_match_the_genesis_block_fails_the_sync() {
    use miden_protocol::ProtocolLib;

    // The genesis block of the default mock chain registers more code than this library.
    let genesis_code = [ProtocolLib::default().package().mast_forest().clone()];

    let rpc_api = MockRpcApi::default();
    let mut client = TestClient::from(
        mock_client_builder(Arc::new(rpc_api))
            .await
            .genesis(GenesisConfig::new().with_code(genesis_code))
            .build()
            .await
            .unwrap(),
    );

    let err = client.sync_state().await.unwrap_err();
    assert!(matches!(err, ClientError::StoreError(_)));
}

// PAGINATION TESTS
// ================================================================================================

#[tokio::test]
async fn sync_storage_maps_pagination() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let _mock_account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    for _ in 0..12 {
        mock_chain.prove_next_block().unwrap();
    }

    let rpc_api = MockRpcApi::new(mock_chain);
    let chain_tip = rpc_api.get_chain_tip_block_num();

    assert!(chain_tip.as_u32() >= 12);

    let account_id = AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
    let result = rpc_api.sync_storage_maps(0.into(), chain_tip, account_id).await.unwrap();

    // Verify we got a response covering the full range
    assert_eq!(result.chain_tip, chain_tip);
    assert_eq!(result.block_number, chain_tip);
}

/// Tests that `sync_account_vault` correctly accumulates data across multiple pagination pages.
#[tokio::test]
async fn sync_account_vault_pagination() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let _mock_account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    for _ in 0..12 {
        mock_chain.prove_next_block().unwrap();
    }

    let rpc_api = MockRpcApi::new(mock_chain);
    let chain_tip = rpc_api.get_chain_tip_block_num();

    // Chain should have at least 12 blocks
    assert!(chain_tip.as_u32() >= 12);

    // Sync from block 0 to chain tip - this should require multiple pagination calls internally
    let account_id = AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
    let result = rpc_api.sync_account_vault(0.into(), chain_tip, account_id).await.unwrap();

    // Verify we got a response covering the full range
    assert_eq!(result.chain_tip, chain_tip);
    assert_eq!(result.block_number, chain_tip);
}

/// Tests `sync_storage_maps` pagination with a specific `block_to` parameter.
#[tokio::test]
async fn sync_storage_maps_pagination_with_block_to() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let _mock_account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    for _ in 0..15 {
        mock_chain.prove_next_block().unwrap();
    }

    let rpc_api = MockRpcApi::new(mock_chain);

    let account_id = AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
    let result = rpc_api.sync_storage_maps(0.into(), 10.into(), account_id).await.unwrap();

    // Verifies we stopped at block 10, not chain tip
    assert_eq!(result.block_number.as_u32(), 10);
}

/// Tests `sync_account_vault` pagination with a specific `block_to` parameter.
#[tokio::test]
async fn sync_account_vault_pagination_with_block_to() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let _mock_account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    for _ in 0..15 {
        mock_chain.prove_next_block().unwrap();
    }

    let rpc_api = MockRpcApi::new(mock_chain);

    let account_id = AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
    let result = rpc_api.sync_account_vault(0.into(), 10.into(), account_id).await.unwrap();

    // Verify we stopped at block 10, not chain tip
    assert_eq!(result.block_number.as_u32(), 10);
}

/// Tests that pagination works correctly when starting from a non-zero block.
#[tokio::test]
async fn sync_storage_maps_pagination_from_middle() {
    let mut mock_chain_builder = MockChainBuilder::new();
    let _mock_account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    // Create 15 blocks
    for _ in 0..15 {
        mock_chain.prove_next_block().unwrap();
    }

    let rpc_api = MockRpcApi::new(mock_chain);
    let chain_tip = rpc_api.get_chain_tip_block_num();

    let account_id = AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
    let result = rpc_api.sync_storage_maps(7.into(), chain_tip, account_id).await.unwrap();

    assert_eq!(result.chain_tip, chain_tip);
    assert_eq!(result.block_number, chain_tip);
}

// PRIVATE NOTE ATTACHMENT SYNC TESTS
// ================================================================================================

/// Commits a PRIVATE note carrying `build_attachments`, tracks it as expected, then syncs. Returns
/// the record, the on-chain note, and the `GetNotesById` count.
async fn sync_committed_private_note_with_attachments(
    build_attachments: impl FnOnce(AccountId) -> NoteAttachments,
    serve_attachments: bool,
) -> (InputNoteRecord, Note, usize) {
    // 1. Build a mock chain with a sender and a public target account (an attachment target must be
    //    public).
    let mut mock_chain_builder = MockChainBuilder::new();
    let faucet_id = AccountId::dummy(
        [7u8; 15],
        AccountIdVersion::Version1,
        AccountType::Public,
        AssetCallbackFlag::Disabled,
    );
    let note_asset = FungibleAsset::new(faucet_id, 100).unwrap();
    let sender = mock_chain_builder
        .add_existing_mock_account_with_assets(miden_testing::Auth::IncrNonce, [note_asset.into()])
        .unwrap();
    let target = mock_chain_builder.add_existing_wallet(miden_testing::Auth::IncrNonce).unwrap();

    // 2. Build a PRIVATE P2ID note carrying the attachments.
    let attachments = build_attachments(target.id());
    let mut note_rng = ChaCha20Rng::seed_from_u64(1234);
    let private_note: Note = P2idNote::builder()
        .sender(sender.id())
        .target(target.id())
        .asset(note_asset)
        .note_type(NoteType::Private)
        .attachments(attachments.clone().into_vec())
        .serial_number(note_rng.random())
        .build()
        .unwrap()
        .into();

    // Declare the note as a spawn note (not yet committed) and build the chain at genesis.
    let spawn_note =
        mock_chain_builder.add_spawn_note(std::slice::from_ref(&private_note)).unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    // 3. Commit the private note at block 1, then advance a few blocks.
    let tx = Box::pin(
        mock_chain
            .build_transaction(MockTransactionInput::AccountId(sender.id()))
            .unauthenticated_input_note(spawn_note)
            .expected_output_notes(vec![RawOutputNote::Full(private_note.clone())])
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    mock_chain.add_pending_executed_transaction(&tx).unwrap();
    mock_chain.prove_next_block().unwrap();
    for _ in 0..3 {
        mock_chain.prove_next_block().unwrap();
    }

    // 4. Build a client backed by this chain.
    let rpc_api = Arc::new(MockRpcApi::new(mock_chain));
    if serve_attachments {
        rpc_api.register_private_note_attachments(private_note.id(), attachments.clone());
    }
    let rng = ChaCha20Rng::seed_from_u64(1234);
    let mut client = mock_client_builder(rpc_api.clone())
        .await
        .rng(Box::new(rng))
        .build()
        .await
        .unwrap();

    // 5. Track the note as an expected input note (no metadata, empty attachments) and register its
    //    tag so the chain sync sees the note's block. The client has not synced past block 1, so
    //    the import leaves the note in the Expected state rather than committing it.
    let note_tag = private_note.metadata().tag();
    client.add_note_tag(note_tag).await.unwrap();
    client
        .import_notes(&[NoteFile::ExpectedNote {
            details: private_note.clone().into(),
            sync_hint: NoteSyncHint::new(BlockNumber::from(0u32), note_tag),
        }])
        .await
        .unwrap();

    let expected = client
        .get_input_notes(NoteFilter::DetailsCommitments(vec![private_note.details_commitment()]))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(
        expected.attachments().is_empty(),
        "imported expected note should start with empty attachments"
    );

    // 6. Sync: the note commits via the regular note-state sync path, which resolves the
    //    attachments and stores them on the record.
    client.sync_state().await.unwrap();

    let committed = client
        .get_input_notes(NoteFilter::Committed)
        .await
        .unwrap()
        .into_iter()
        .find(|n| n.id() == Some(private_note.id()))
        .expect("private note should be committed after sync");

    (committed, private_note, rpc_api.get_notes_by_id_call_count())
}

/// A single-word attachment is carried verbatim by the `SyncNotes` response, so the client must
/// reconstruct it locally, with no `GetNotesById` request and no help from the node.
#[tokio::test]
async fn sync_stores_private_note_attachments_carried_by_the_sync_response() {
    let (committed, private_note, get_notes_by_id_calls) =
        sync_committed_private_note_with_attachments(
            |target_id| {
                let ntx_target =
                    NetworkAccountTarget::new(target_id, NoteExecutionHint::Always).unwrap();
                NoteAttachments::new(vec![ntx_target.into()]).unwrap()
            },
            false,
        )
        .await;

    assert_eq!(
        committed.attachments(),
        private_note.attachments(),
        "sync should store the private note's attachments on the record"
    );
    assert_eq!(
        get_notes_by_id_calls, 0,
        "a single-word attachment arrives with the sync record, so no note has to be fetched"
    );

    let reconstructed: Note = (&committed).try_into().unwrap();
    assert_eq!(
        reconstructed.id(),
        private_note.id(),
        "reconstructed note must match the on-chain note ID (attachments feed the ID)"
    );
}

/// An attachment spanning more than one word reaches the client as a commitment only, so its
/// content still has to be fetched via `GetNotesById` before the note can be stored.
#[tokio::test]
async fn sync_fetches_private_note_attachments_sent_as_a_commitment() {
    let (committed, private_note, get_notes_by_id_calls) =
        sync_committed_private_note_with_attachments(
            |_| {
                let attachment = NoteAttachment::with_words(
                    NoteAttachmentScheme::new(100).unwrap(),
                    vec![Word::from([1u32, 2, 3, 4]), Word::from([5u32, 6, 7, 8])],
                )
                .unwrap();
                NoteAttachments::new(vec![attachment]).unwrap()
            },
            true,
        )
        .await;

    assert_eq!(
        committed.attachments(),
        private_note.attachments(),
        "sync should store the fetched attachments on the record"
    );
    assert_eq!(
        get_notes_by_id_calls, 1,
        "a multi-word attachment has to be fetched, since the sync record only commits to it"
    );

    let reconstructed: Note = (&committed).try_into().unwrap();
    assert_eq!(
        reconstructed.id(),
        private_note.id(),
        "reconstructed note must match the on-chain note ID (attachments feed the ID)"
    );
}

// LARGE PUBLIC ACCOUNT SYNC TESTS
// ================================================================================================

/// Tests that syncing a public account with a large storage map works correctly. The account is
/// synced via full-state replacement after `get_account_details` internally handles the oversized
/// storage maps.
#[tokio::test]
async fn sync_large_public_account() {
    // 1. Create a public account with a large storage map and many vault assets.
    let map_slot = StorageSlot::with_map(
        StorageSlotName::new("test::large_map").unwrap(),
        StorageMap::with_entries(
            (1..=NUM_STORAGE_MAP_ENTRIES_LARGE_ACCOUNT)
                .map(|i| {
                    let w = Word::from([
                        Felt::new_unchecked(i),
                        Felt::from(0u32),
                        Felt::from(0u32),
                        Felt::from(0u32),
                    ]);
                    (StorageMapKey::new(w), w)
                })
                .collect::<Vec<_>>(),
        )
        .unwrap(),
    );

    let mut builder = MockChainBuilder::new();

    // Create faucets so we can give the account enough assets to exceed the oversize threshold.
    let faucets: Vec<Account> = (0..NUM_FAUCETS_LARGE_ACCOUNT)
        .map(|i| {
            // TokenSymbol requires uppercase ASCII letters only.
            let symbol = format!("TK{}", (b'A' + u8::try_from(i).unwrap()) as char);
            builder
                .add_existing_basic_faucet(miden_testing::Auth::IncrNonce, &symbol, 1_000_000, None)
                .unwrap()
        })
        .collect();

    let assets: Vec<Asset> = faucets
        .iter()
        .map(|faucet| Asset::from(FungibleAsset::new(faucet.id(), 100).unwrap()))
        .collect();

    let mock_account = builder
        .add_existing_mock_account_with_storage_and_assets(
            miden_testing::Auth::IncrNonce,
            [map_slot],
            assets,
        )
        .unwrap();
    let original_account = mock_account.clone();
    let mut mock_chain = builder.build().unwrap();

    // 2. Execute a transaction that increments the account's nonce.
    // This changes the on-chain commitment so sync detects a mismatch.
    let tx = Box::pin(
        mock_chain
            .build_transaction(MockTransactionInput::AccountId(mock_account.id()))
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    mock_chain.add_pending_executed_transaction(&tx).unwrap();
    mock_chain.prove_next_block().unwrap();

    // 3. Create MockRpcApi with a low oversize threshold so the storage map comes back as
    // `LimitExceeded` and the vault as `TooManyAssets`.
    let rpc_api = MockRpcApi::new(mock_chain).with_oversize_threshold(OVERSIZE_THRESHOLD);
    let arc_rpc_api = Arc::new(rpc_api.clone());

    // 4. Build a client and add the ORIGINAL (pre-tx) account.
    // The pre-tx commitment differs from on-chain, which triggers sync.

    let mut client = mock_client_builder(arc_rpc_api).await.build().await.unwrap();
    client.add_account(&original_account, false).await.unwrap();

    // 5. Sync — the client detects a commitment mismatch, fetches full account state.
    client.sync_state().await.unwrap();

    // 6. Verify the synced account matches the on-chain state.
    let synced_account: Account = client.get_account(mock_account.id()).await.unwrap().unwrap();
    let on_chain_account =
        rpc_api.mock_chain.read().committed_account(mock_account.id()).unwrap().clone();

    assert_eq!(
        synced_account.to_commitment(),
        on_chain_account.to_commitment(),
        "client should have the updated account state after sync"
    );

    // Verify the storage map entries are preserved.
    let map_name = StorageSlotName::new("test::large_map").unwrap();
    let map_slot = synced_account
        .storage()
        .slots()
        .iter()
        .find(|s| *s.name() == map_name)
        .expect("large map slot should exist after sync");
    let StorageSlotContent::Map(map) = map_slot.content() else {
        panic!("expected map slot content");
    };
    assert_eq!(
        map.entries().count(),
        usize::try_from(NUM_STORAGE_MAP_ENTRIES_LARGE_ACCOUNT).unwrap(),
        "all map entries should be preserved after sync"
    );

    // Verify the vault assets are preserved.
    let synced_assets: Vec<Asset> = synced_account.vault().assets().collect();
    assert_eq!(
        synced_assets.len(),
        usize::try_from(NUM_FAUCETS_LARGE_ACCOUNT).unwrap(),
        "all vault assets should be preserved after sync"
    );
}

#[tokio::test]
async fn prepare_offline_bootstrap_inserts_mock_chain_genesis() {
    use miden_protocol::block::account_tree::AccountTree;
    use miden_protocol::crypto::merkle::smt::Smt;

    let reference_rpc = MockRpcApi::default();
    let (expected_genesis, _) = reference_rpc
        .get_block_header_by_number(Some(BlockNumber::GENESIS), false)
        .await
        .unwrap();

    let mut client = ClientBuilder::new()
        .rpc(Arc::new(MockRpcApi::default()))
        .store(Arc::new(SqliteStore::new(create_test_store_path()).await.unwrap()))
        .authenticator(Arc::new(FilesystemKeyStore::new(temp_dir()).unwrap()))
        .build()
        .await
        .unwrap();

    client.prepare_offline_bootstrap().await.unwrap();

    let (stored_genesis, _) = client
        .get_block_header_by_num(BlockNumber::GENESIS)
        .await
        .unwrap()
        .expect("genesis should be stored after offline bootstrap");

    assert_eq!(stored_genesis.block_num(), BlockNumber::GENESIS);
    assert_eq!(stored_genesis.account_root(), expected_genesis.account_root());
    assert_eq!(
        stored_genesis.protocol_config_commitment(),
        expected_genesis.protocol_config_commitment()
    );
    assert_eq!(stored_genesis.account_root(), AccountTree::<Smt>::default().root());
    assert_eq!(
        stored_genesis.protocol_config_commitment(),
        reference_rpc.protocol_config().to_commitment()
    );
}

// HELPERS
// ================================================================================================

pub async fn create_test_client() -> (TestClient, MockRpcApi) {
    let rpc_api = prebuilt_rpc_api().await;
    let client = mock_client_builder(Arc::new(rpc_api.clone())).await.build().await.unwrap();
    (TestClient::from(client), rpc_api)
}

/// Opens the SQLite file of the store of `client`.
///
/// The `Store` trait does not expose the `client_config` rows. Tests use this connection to remove
/// or damage them.
pub fn open_store_file(client: &mut TestClient) -> rusqlite::Connection {
    rusqlite::Connection::open(client.test_store().identifier()).unwrap()
}

/// Returns a mock node over the prebuilt chain (see [`create_prebuilt_mock_chain`]).
pub async fn prebuilt_rpc_api() -> MockRpcApi {
    MockRpcApi::new(Box::pin(create_prebuilt_mock_chain()).await)
}

/// Returns a builder for a client backed by `rpc_api`, with a fresh keystore and no transaction
/// discard delta.
///
/// The store is a fresh SQLite database that already holds what the client needs before its first
/// sync or submission: the genesis header, the chain's protocol configuration and a transaction
/// encryption key. The key is a fixed unattested one because the mock node does not serve any.
pub async fn mock_client_builder(rpc_api: Arc<MockRpcApi>) -> ClientBuilder<FilesystemKeyStore> {
    let store = SqliteStore::new(create_test_store_path()).await.unwrap();

    let (genesis, _) = rpc_api
        .get_block_header_by_number(Some(BlockNumber::GENESIS), false)
        .await
        .unwrap();
    store.insert_block_header(&genesis, &[], false).await.unwrap();

    store.insert_protocol_config(&rpc_api.protocol_config()).await.unwrap();

    store
        .set_transaction_encryption_key(&TransactionEncryptionKey::new_unattested(
            b"mock-key-id".to_vec(),
            KeyExchangeKey::with_rng(&mut StdRng::seed_from_u64(0xface)).public_key(),
            genesis.commitment(),
        ))
        .await
        .unwrap();

    ClientBuilder::new()
        .rpc(rpc_api)
        .store(Arc::new(store))
        .authenticator(Arc::new(FilesystemKeyStore::new(temp_dir()).unwrap()))
        .tx_discard_delta(None)
}

async fn create_prebuilt_mock_chain() -> MockChain {
    let mut mock_chain_builder = MockChainBuilder::new();
    let mock_account = mock_chain_builder
        .add_existing_mock_account(miden_testing::Auth::IncrNonce)
        .unwrap();

    let note_first = NoteBuilder::new(mock_account.id(), ChaCha20Rng::seed_from_u64(0))
        .note_type(NoteType::Public)
        .tag(NoteTag::new(0).into())
        .build()
        .unwrap();

    let note_second = NoteBuilder::new(mock_account.id(), ChaCha20Rng::seed_from_u64(1))
        .note_type(NoteType::Public)
        .tag(NoteTag::new(0).into())
        .build()
        .unwrap();
    let spawn_note_1 =
        mock_chain_builder.add_spawn_note(std::slice::from_ref(&note_first)).unwrap();
    let spawn_note_2 =
        mock_chain_builder.add_spawn_note(std::slice::from_ref(&note_second)).unwrap();
    let mut mock_chain = mock_chain_builder.build().unwrap();

    // Block 1: Create first note
    let tx = Box::pin(
        mock_chain
            .build_transaction(MockTransactionInput::AccountId(mock_account.id()))
            .unauthenticated_input_note(spawn_note_1)
            .expected_output_notes(vec![RawOutputNote::Full(note_first)])
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    mock_chain.add_pending_executed_transaction(&tx).unwrap();
    mock_chain.prove_next_block().unwrap();

    // Block 2
    mock_chain.prove_next_block().unwrap();

    // Block 3
    mock_chain.prove_next_block().unwrap();

    // Block 4: Create second note

    let tx = Box::pin(
        mock_chain
            .build_transaction(mock_account.id())
            .unauthenticated_input_note(spawn_note_2)
            .expected_output_notes(vec![RawOutputNote::Full(note_second.clone())])
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();
    mock_chain.add_pending_executed_transaction(&tx).unwrap();

    mock_chain.prove_next_block().unwrap();

    let transaction = Box::pin(
        mock_chain
            .build_transaction(mock_account.id())
            .unauthenticated_input_note(note_second)
            .build()
            .unwrap()
            .execute(),
    )
    .await
    .unwrap();

    // Block 5: Consume (nullify) second note
    mock_chain.add_pending_executed_transaction(&transaction).unwrap();
    mock_chain.prove_next_block().unwrap();

    mock_chain
}

#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn storage_and_vault_proofs_ecdsa() {
    let (mut client, mock_rpc_api) = create_test_client().await;

    // Create an account that will accept assets (basic wallet) but also that has a storage map that
    // can be updated.
    //
    // Same setup as `storage_and_vault_proofs`, but using ECDSA auth instead of RPO Falcon. The
    // storage map is still updated via named-slot access in `BUMP_MAP_CODE`.
    let mut storage_map = StorageMap::new();
    storage_map
        .insert(
            StorageMapKey::new(MAP_KEY.into()),
            [Felt::from(0u32), Felt::from(0u32), Felt::from(0u32), Felt::from(1u32)].into(),
        )
        .unwrap();

    let bump_component_code = CodeBuilder::default()
        .compile_component_code(
            "miden::testing::bump_map_component",
            BUMP_MAP_CODE.replace("{map_key}", &Word::from(MAP_KEY).to_hex()),
        )
        .unwrap();
    let bump_map_slot_name = StorageSlotName::new(BUMP_MAP_SLOT_NAME).unwrap();
    let bump_map_slot = StorageSlot::with_map(bump_map_slot_name.clone(), storage_map);
    let bump_item_component = AccountComponent::new(
        bump_component_code,
        vec![bump_map_slot],
        AccountComponentMetadata::new("miden::testing::bump_map_component"),
    )
    .unwrap();

    // Build script that bumps the storage map item and adds a new one each time.
    let tx_script = CodeBuilder::new()
        .with_linked_module(
            "external_contract::bump_item_contract",
            BUMP_MAP_CODE.replace("{map_key}", &Word::from(MAP_KEY).to_hex()),
        )
        .unwrap()
        .compile_tx_script(
            "use external_contract::bump_item_contract
            @transaction_script
            pub proc main
                call.bump_item_contract::bump_map_item
            end",
        )
        .unwrap();

    let key_pair = AuthSecretKey::new_ecdsa_k256_keccak();
    let pub_key = key_pair.public_key();

    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);

    let account = AccountBuilder::new(init_seed)
        .account_type(AccountType::Public)
        .with_component(AuthSingleSig::new(Approver::new(
            pub_key.to_commitment(),
            AuthSchemeId::EcdsaK256Keccak,
        )))
        .with_component(BasicWallet)
        .with_component(bump_item_component)
        .build_with_schema_commitment()
        .unwrap();

    client.keystore().add_key(&key_pair, account.id()).await.unwrap();

    client.add_account(&account, false).await.unwrap();

    let account_id = account.id();

    // Add assets and modify storage map multiple times
    for _ in 0..5 {
        let faucet_account = client.insert_faucet(AccountType::Public).await.unwrap();

        let faucet_account_id = faucet_account.id();

        client
            .mint_and_consume(account_id, faucet_account_id, NoteType::Private)
            .await
            .unwrap();
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();

        let tx_request = TransactionRequestBuilder::new()
            .custom_script(tx_script.clone())
            .build()
            .unwrap();
        Box::pin(client.submit_new_transaction(account_id, tx_request)).await.unwrap();
        mock_rpc_api.prove_block();
        client.sync_state().await.unwrap();

        // Check that retrieved vault and storage match with the account.
        let account_reader = client.account_reader(account_id);
        let account_storage_commitment = account_reader.storage_commitment().await.unwrap();
        let account_vault_root = account_reader.vault_root().await.unwrap();

        let storage = client
            .test_store()
            .get_account_storage(account_id, AccountStorageFilter::All)
            .await
            .unwrap();
        let vault = client.test_store().get_account_vault(account_id).await.unwrap();

        assert_eq!(account_storage_commitment, storage.to_commitment());
        assert_eq!(account_vault_root, vault.root());

        // Check that specific asset proof matches the one in the vault
        let asset_id = AssetId::new_fungible(faucet_account_id);
        let (asset, witness) = client
            .test_store()
            .get_account_asset(account_id, asset_id)
            .await
            .unwrap()
            .unwrap();

        let expected_witness = vault.open(asset.id());
        assert_eq!(witness, expected_witness);

        // Check that specific map item proof matches the one in the storage
        let (value, proof) = client
            .test_store()
            .get_account_map_item(
                account_id,
                bump_map_slot_name.clone(),
                StorageMapKey::new(MAP_KEY.into()),
            )
            .await
            .unwrap();

        let map_slot = storage
            .slots()
            .iter()
            .find(|slot| slot.name() == &bump_map_slot_name)
            .expect("storage should contain bump map slot");
        let StorageSlotContent::Map(map) = map_slot.content() else {
            panic!("Expected bump map slot content to be a map");
        };

        assert_eq!(value, map.get(&StorageMapKey::new(MAP_KEY.into())));
        assert_eq!(proof, map.open(&StorageMapKey::new(MAP_KEY.into())));
    }
}

#[tokio::test]
async fn execute_transaction_fails_for_watched_account() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    // Build a faucet locally and insert it directly as watched via the store. Bypasses the public
    // `add_account`/`import_watched_account_by_id` paths so we don't need a mock RPC round-trip.
    let key_pair = AuthSecretKey::new_falcon512_eidos();
    let auth_component = AuthSingleSig::new(Approver::new(
        key_pair.public_key().to_commitment(),
        AuthSchemeId::Falcon512Eidos,
    ));

    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);

    let symbol = TokenSymbol::new("WTCH").unwrap();
    let name = TokenName::new(&symbol.to_string()).expect("token symbol is a valid token name");
    let max_supply = 9_999_999_u64;
    let token = FungibleFaucet::builder()
        .name(name)
        .symbol(symbol)
        .decimals(10)
        .max_supply(AssetAmount::new(max_supply).unwrap())
        .build()
        .unwrap();
    let policy_manager = TokenPolicyManager::builder()
        .active_mint_policy(MintPolicy::allow_all())
        .active_burn_policy(BurnPolicy::allow_all())
        .build();
    let faucet = AccountBuilder::new(init_seed)
        .account_type(AccountType::Public)
        .with_component(auth_component)
        .with_component(token)
        .with_components(policy_manager)
        .build_with_schema_commitment()
        .unwrap();
    let faucet_id = faucet.id();
    let address = Address::new(faucet_id);

    client
        .test_store()
        .insert_account(&faucet, address, ClientAccountType::Watched)
        .await
        .expect("watched account should insert via the store");

    let target_account_id = AccountId::try_from(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1).unwrap();
    let tx_request = TransactionRequestBuilder::new()
        .build_mint_fungible_asset(
            FungibleAsset::new(faucet_id, 1u64).unwrap(),
            target_account_id,
            miden_protocol::note::NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let result = Box::pin(client.execute_transaction(faucet_id, tx_request)).await;

    match result {
        Err(ClientError::AccountIsWatched(id)) => assert_eq!(id, faucet_id),
        other => panic!("expected AccountIsWatched, got {other:?}"),
    }
}

mod protocol_config;
