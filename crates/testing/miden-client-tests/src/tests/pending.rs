//! Tests for pending transactions of guarded multisig summaries that another party executes, proves
//! and submits.

use std::env::temp_dir;
use std::num::NonZeroU32;
use std::sync::Arc;

use miden_client::ClientError;
use miden_client::account::component::FeeConversionInfo;
use miden_client::account::{Account, AccountId};
use miden_client::asset::{Asset, FungibleAsset};
use miden_client::auth::{AuthSchemeId, AuthSecretKey};
use miden_client::builder::ClientBuilder;
use miden_client::keystore::{FilesystemKeyStore, Keystore};
use miden_client::store::{NoteFilter, TransactionFilter};
use miden_client::testing::common::{TestClient, create_test_store_path};
use miden_client::testing::mock::MockRpcApi;
use miden_client::transaction::{
    DiscardCause,
    PswapTransactionData,
    TransactionExecutorError,
    TransactionId,
    TransactionRecord,
    TransactionRequest,
    TransactionRequestBuilder,
    TransactionStatus,
    TransactionSummary,
};
use miden_client_sqlite_store::ClientBuilderSqliteExt;
use miden_protocol::account::delta::{AccountDelta, AccountVaultDelta};
use miden_protocol::account::{AccountBuilder, AccountCodePatch, AccountStoragePatch, AccountType};
use miden_protocol::block::BlockNumber;
use miden_protocol::note::{Note, NoteType};
use miden_protocol::testing::account_id::{
    ACCOUNT_ID_FEE_FAUCET,
    ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET,
};
use miden_protocol::transaction::{InputNotes, RawOutputNotes, TransactionSummaryUserParams};
use miden_protocol::{Felt, Hasher, Word, ZERO};
use miden_standards::account::AccountBuilderSchemaCommitmentExt;
use miden_standards::account::auth::{
    Approver,
    ApproverSet,
    AuthGuardedMultisig,
    AuthGuardedMultisigConfig,
    GuardianConfig,
    MultisigAuthArgs,
};
use miden_standards::account::wallets::BasicWallet;
use miden_standards::note::{P2idNote, PswapNote};
use miden_testing::MockChainBuilder;

use super::{create_test_client, seed_mock_transaction_encryption_key};

const VERIFICATION_BASE_FEE: u32 = 500;
const FEE_ASSET_BALANCE: u64 = 1_000_000;
const APPROVAL_EXPIRATION_DELTA: u32 = 100;
const TX_DISCARD_DELTA: u32 = 20;

fn fee_faucet_id() -> AccountId {
    ACCOUNT_ID_FEE_FAUCET.try_into().unwrap()
}

/// Returns a client tracking a guarded multisig account of `account_type`, on a fee-charging chain.
/// The keystore holds the keys of the approver and of the guardian.
async fn guarded_multisig_client(
    account_type: AccountType,
) -> (TestClient, Arc<MockRpcApi>, Account) {
    Box::pin(guarded_multisig_client_with_discard_delta(account_type, None)).await
}

/// Like [`guarded_multisig_client`], with the client discarding pending transactions as stale
/// `tx_discard_delta` blocks after their submission.
async fn guarded_multisig_client_with_discard_delta(
    account_type: AccountType,
    tx_discard_delta: Option<u32>,
) -> (TestClient, Arc<MockRpcApi>, Account) {
    let approver_key = AuthSecretKey::new_falcon512_poseidon2();
    let guardian_key = AuthSecretKey::new_falcon512_poseidon2();
    let approver = |key: &AuthSecretKey| {
        Approver::new(key.public_key().to_commitment(), AuthSchemeId::Falcon512Poseidon2)
    };
    let approvers = ApproverSet::new(vec![approver(&approver_key)], 1).unwrap();
    let auth = AuthGuardedMultisig::new(
        AuthGuardedMultisigConfig::new(approvers, GuardianConfig::new(approver(&guardian_key)))
            .unwrap(),
    )
    .unwrap();

    let mut account = AccountBuilder::new([12u8; 32])
        .account_type(account_type)
        .with_component(auth)
        .with_component(BasicWallet)
        .build_with_schema_commitment()
        .unwrap();
    let fee_asset = FungibleAsset::new(fee_faucet_id(), FEE_ASSET_BALANCE).unwrap();
    account.vault_mut().add_asset(fee_asset.into()).unwrap();
    account.set_nonce(Felt::ONE).unwrap();

    let mut builder = MockChainBuilder::new().verification_base_fee(VERIFICATION_BASE_FEE);
    builder.add_account(account.clone()).unwrap();
    let rpc_api = Arc::new(MockRpcApi::new(builder.build().unwrap()));

    let keystore = FilesystemKeyStore::new(temp_dir()).unwrap();
    keystore.add_key(&approver_key, account.id()).await.unwrap();
    keystore.add_key(&guardian_key, account.id()).await.unwrap();

    let mut client = TestClient::from(
        ClientBuilder::new()
            .rpc(rpc_api.clone())
            .sqlite_store(create_test_store_path())
            .authenticator(Arc::new(keystore))
            .tx_discard_delta(tx_discard_delta)
            .build()
            .await
            .unwrap(),
    );
    client.ensure_genesis_in_place().await.unwrap();
    seed_mock_transaction_encryption_key(&mut client).await;
    client.add_account(&account, false).await.unwrap();
    client.sync_state().await.unwrap();

    (client, rpc_api, account)
}

/// Returns multisig auth args bound to the sync height, with an approval expiration if asked.
async fn auth_args(client: &TestClient, approval_expiration: bool) -> MultisigAuthArgs {
    let bound_block_num = client.get_sync_height().await.unwrap();
    let auth_args = MultisigAuthArgs::new(bound_block_num, Word::from([21u32, 22, 23, 24]))
        .with_conversion_info(FeeConversionInfo::one_to_one(fee_faucet_id()));
    if approval_expiration {
        auth_args
            .with_approval_expiration_delta(NonZeroU32::new(APPROVAL_EXPIRATION_DELTA).unwrap())
            .unwrap()
    } else {
        auth_args
    }
}

/// Returns a request that sends a private P2ID note with some of the fee asset back to the account.
fn payment_to_self(
    account_id: AccountId,
    auth_args: &MultisigAuthArgs,
) -> (TransactionRequest, Note) {
    let note: Note = P2idNote::builder()
        .sender(account_id)
        .target(account_id)
        .asset(Asset::from(FungibleAsset::new(fee_faucet_id(), 100).unwrap()))
        .note_type(NoteType::Private)
        .serial_number(Word::from([5u32, 6, 7, 8]))
        .build()
        .unwrap()
        .into();
    let request = TransactionRequestBuilder::new()
        .own_output_notes(vec![note.clone()])
        .auth_args(auth_args)
        .build()
        .unwrap();
    (request, note)
}

/// Executes `request` without signatures and returns the summary that the signers approve.
async fn summary_of(
    client: &mut TestClient,
    account_id: AccountId,
    request: TransactionRequest,
) -> TransactionSummary {
    match Box::pin(client.execute_transaction(account_id, request)).await {
        Err(ClientError::TransactionExecutorError(TransactionExecutorError::Unauthorized(
            summary,
        ))) => *summary,
        other => panic!("expected an unauthorized multisig summary, got {other:?}"),
    }
}

/// Adds the signatures of every key in the keystore over `summary` to `request`.
async fn sign(
    client: &TestClient,
    account_id: AccountId,
    summary: &TransactionSummary,
    request: &mut TransactionRequest,
) {
    let message = summary.to_commitment();
    for key in client.keystore().get_keys_for_account(&account_id).await.unwrap() {
        let public_key: Word = key.public_key().to_commitment().into();
        request.advice_map_mut().insert(
            Hasher::merge(&[public_key, message]),
            key.sign(message).to_encoded_signature(message),
        );
    }
}

async fn transaction_record(client: &TestClient, tx_id: TransactionId) -> TransactionRecord {
    client
        .get_transactions(TransactionFilter::Ids(vec![tx_id]))
        .await
        .unwrap()
        .pop()
        .expect("the client should hold the transaction")
}

/// The client records the summary as pending, another party executes and submits the transaction,
/// and a sync commits it.
#[rstest::rstest]
#[case::private(AccountType::Private)]
#[case::public(AccountType::Public)]
#[tokio::test]
async fn pending_summary_commits_on_sync(#[case] account_type: AccountType) {
    let (mut client, rpc_api, account) = Box::pin(guarded_multisig_client(account_type)).await;
    let auth_args = auth_args(&client, true).await;
    let (mut request, note) = payment_to_self(account.id(), &auth_args);
    let summary = summary_of(&mut client, account.id(), request.clone()).await;

    // Another party executes the signed transaction. The client does not apply it.
    sign(&client, account.id(), &summary, &mut request).await;
    let tx_result = Box::pin(client.execute_transaction(account.id(), request)).await.unwrap();

    let tx_id = client.insert_pending_transaction(&summary).await.unwrap();

    assert_eq!(tx_id, tx_result.id());
    let record = transaction_record(&client, tx_id).await;
    assert!(matches!(record.status, TransactionStatus::Pending));
    assert_eq!(
        record.details.expiration_block_num,
        BlockNumber::from(auth_args.bound_block_num().as_u32() + APPROVAL_EXPIRATION_DELTA),
    );
    assert_eq!(
        client.account_reader(account.id()).commitment().await.unwrap(),
        tx_result.executed_transaction().final_account().to_commitment(),
    );
    let output_notes = client.get_output_notes(NoteFilter::All).await.unwrap();
    assert!(output_notes.iter().any(|record| record.id() == note.id()));

    let proven = client.prove_transaction(&tx_result).await.unwrap();
    Box::pin(client.submit_proven_transaction(proven, &tx_result)).await.unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    assert!(matches!(
        transaction_record(&client, tx_id).await.status,
        TransactionStatus::Committed { .. }
    ));
    let status = client.account_reader(account.id()).status().await.unwrap();
    assert!(!status.is_locked(), "the account should match the committed state");
    let output = client
        .get_output_notes(NoteFilter::List(vec![note.id()]))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert!(output.inclusion_proof().is_some());
}

/// A pending summary is not discarded as stale, only at its expiration.
#[tokio::test]
async fn pending_summary_is_never_stale_and_expires_at_its_approval_expiration() {
    let (mut client, rpc_api, account) = Box::pin(guarded_multisig_client_with_discard_delta(
        AccountType::Private,
        Some(TX_DISCARD_DELTA),
    ))
    .await;
    let auth_args = auth_args(&client, true).await;
    let (request, note) = payment_to_self(account.id(), &auth_args);
    let summary = summary_of(&mut client, account.id(), request).await;
    let chain_tip = rpc_api.get_chain_tip_block_num();

    let tx_id = client.insert_pending_transaction(&summary).await.unwrap();

    let record = transaction_record(&client, tx_id).await;
    assert_eq!(record.details.submission_height, BlockNumber::MAX);
    let output = client
        .get_output_notes(NoteFilter::List(vec![note.id()]))
        .await
        .unwrap()
        .pop()
        .unwrap();
    assert_eq!(output.expected_height(), chain_tip);

    rpc_api.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert!(matches!(
        transaction_record(&client, tx_id).await.status,
        TransactionStatus::Pending
    ));

    let expiration = record.details.expiration_block_num.as_u32();
    rpc_api.advance_blocks(expiration - rpc_api.get_chain_tip_block_num().as_u32());
    client.sync_state().await.unwrap();
    assert!(matches!(
        transaction_record(&client, tx_id).await.status,
        TransactionStatus::Discarded(DiscardCause::Expired)
    ));
}

#[tokio::test]
async fn discarding_a_pending_summary_restores_the_account() {
    let (mut client, _, account) = Box::pin(guarded_multisig_client(AccountType::Private)).await;
    let commitment_before = client.account_reader(account.id()).commitment().await.unwrap();
    let auth_args = auth_args(&client, true).await;
    let (request, _) = payment_to_self(account.id(), &auth_args);
    let summary = summary_of(&mut client, account.id(), request).await;

    let tx_id = client.insert_pending_transaction(&summary).await.unwrap();
    assert_ne!(
        client.account_reader(account.id()).commitment().await.unwrap(),
        commitment_before
    );

    assert!(client.discard_pending_transaction(tx_id).await.unwrap());

    assert!(matches!(
        transaction_record(&client, tx_id).await.status,
        TransactionStatus::Discarded(DiscardCause::Stale)
    ));
    assert_eq!(
        client.account_reader(account.id()).commitment().await.unwrap(),
        commitment_before
    );
    assert!(!client.discard_pending_transaction(tx_id).await.unwrap());
}

#[tokio::test]
async fn summary_without_an_approval_expiration_is_rejected() {
    let (mut client, _, account) = Box::pin(guarded_multisig_client(AccountType::Private)).await;
    let auth_args = auth_args(&client, false).await;
    let (request, _) = payment_to_self(account.id(), &auth_args);
    let summary = summary_of(&mut client, account.id(), request).await;

    let err = client.insert_pending_transaction(&summary).await.unwrap_err();

    assert!(matches!(err, ClientError::AccountError(_)), "got: {err:?}");
    assert!(client.get_transactions(TransactionFilter::All).await.unwrap().is_empty());
}

#[tokio::test]
async fn summary_of_an_account_without_guarded_multisig_auth_is_rejected() {
    let (mut client, _) = Box::pin(create_test_client()).await;
    let (wallet, _) = client.setup_wallet_and_faucet(AccountType::Private).await.unwrap();
    let delta = AccountDelta::new(
        wallet.id(),
        AccountStoragePatch::new(),
        AccountVaultDelta::default(),
        AccountCodePatch::default(),
        Felt::ONE,
    )
    .unwrap();
    let mut user_params = [ZERO; TransactionSummaryUserParams::NUM_ELEMENTS];
    user_params[0] = Felt::from(100u32);
    let summary = TransactionSummary::new(
        delta,
        InputNotes::new(Vec::new()).unwrap(),
        RawOutputNotes::new(Vec::new()).unwrap(),
        BlockNumber::from(0),
        Word::empty(),
        0,
        TransactionSummaryUserParams::new(user_params),
    );

    let err = client.insert_pending_transaction(&summary).await.unwrap_err();

    assert!(matches!(err, ClientError::AccountError(_)), "got: {err:?}");
}

/// The transaction observers run for a pending transaction, so a PSWAP order that it creates is
/// tracked like one the client executes.
#[tokio::test]
async fn pending_summary_tracks_the_pswap_order_it_creates() {
    let (mut client, _, account) = Box::pin(guarded_multisig_client(AccountType::Private)).await;
    let auth_args = auth_args(&client, true).await;
    let offered = FungibleAsset::new(fee_faucet_id(), 100).unwrap();
    let requested =
        FungibleAsset::new(ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET.try_into().unwrap(), 50).unwrap();
    let request = TransactionRequestBuilder::new()
        .auth_args(&auth_args)
        .build_pswap_create(
            &PswapTransactionData::new(account.id(), offered, requested),
            NoteType::Public,
            NoteType::Private,
            None,
            client.rng(),
        )
        .unwrap();
    let order_id = PswapNote::try_from(&request.expected_output_own_notes()[0]).unwrap().order_id();
    let summary = summary_of(&mut client, account.id(), request).await;

    client.insert_pending_transaction(&summary).await.unwrap();

    let lineage = client
        .pswap_lineage(order_id)
        .await
        .unwrap()
        .expect("the PSWAP observer should track the order");
    assert_eq!(lineage.remaining_offered.as_u64(), 100);
}
