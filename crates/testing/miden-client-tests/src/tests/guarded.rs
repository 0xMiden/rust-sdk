//! Tests for transactions that a guardian executes from their signed summary.
//!
//! The client gets the summary of a multisig transaction, saves it as a guarded transaction, and
//! then plays the role of the guardian: it signs the summary, executes and proves the transaction,
//! and submits it without a local store update. The sync must find the transaction and record it
//! with its ID.

use core::num::NonZeroU32;
use std::sync::Arc;

use miden_client::ClientError;
use miden_client::account::standards::auth::{AuthNetworkAccount, FeeConversionInfo};
use miden_client::account::standards::fees::{BasicConstantFeePolicy, FeePolicy, FeePolicyManager};
use miden_client::account::{Account, AccountId};
use miden_client::asset::{AssetAmount, FungibleAsset};
use miden_client::auth::{AuthSchemeId, AuthSecretKey};
use miden_client::keystore::Keystore;
use miden_client::note::{FeeSponsorshipNote, NetworkAccountTarget, Note, NoteExecutionHint};
use miden_client::rpc::domain::account::AccountFetch;
use miden_client::store::{NoteFilter, TransactionFilter};
use miden_client::testing::common::TestClient;
use miden_client::testing::mock::MockRpcApi;
use miden_client::transaction::{
    ConsumerTransaction,
    DiscardCause,
    ForeignAccount,
    GuardedTransaction,
    TransactionId,
    TransactionRecord,
    TransactionRequest,
    TransactionRequestBuilder,
    TransactionResult,
    TransactionStatus,
    TransactionSummary,
};
use miden_protocol::account::{AccountBuilder, AccountType};
use miden_protocol::note::NoteType;
use miden_protocol::testing::account_id::ACCOUNT_ID_FEE_FAUCET;
use miden_protocol::{Felt, Word};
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
use miden_standards::note::P2idNote;
use miden_testing::MockChainBuilder;
use rstest::rstest;

use super::fees::{
    multisig_client_with_fee_balance,
    private_multisig_client_with_fee_balance,
    sign_summary,
};
use super::{TX_DISCARD_DELTA, mock_client_builder};

/// The number of blocks after which the approval of a summary of the tests expires.
const APPROVAL_DELTA: u32 = 2 * TX_DISCARD_DELTA;

/// The fee that the network account of the tests charges to consume a P2ID note.
const SPONSORED_FEE: u64 = 100;

// HELPERS
// ================================================================================================

/// Builds a new guarded multisig account of `account_type` with one approver. Returns the account,
/// the key of the approver and the key of the guardian.
fn guarded_account(account_type: AccountType) -> (Account, [AuthSecretKey; 2]) {
    let keys = [AuthSecretKey::new_falcon512_eidos(), AuthSecretKey::new_falcon512_eidos()];
    let [approver, guardian] = keys
        .each_ref()
        .map(|key| Approver::new(key.public_key().to_commitment(), AuthSchemeId::Falcon512Eidos));
    let config = AuthGuardedMultisigConfig::new(
        ApproverSet::new(vec![approver], 1).unwrap(),
        GuardianConfig::new(guardian),
    )
    .unwrap();
    let account = AccountBuilder::new([7u8; 32])
        .account_type(account_type)
        .with_component(AuthGuardedMultisig::new(config).unwrap())
        .with_component(BasicWallet)
        .build_with_schema_commitment()
        .unwrap();
    (account, keys)
}

/// Builds a client on a chain that charges no fee. The client tracks a multisig account of
/// `account_type` with one approver, and a committed note that the account can consume. Returns the
/// client, the RPC, the account ID, the ID of the faucet of the note, and the note.
async fn multisig_client(
    account_type: AccountType,
) -> (TestClient, Arc<MockRpcApi>, AccountId, AccountId, Note) {
    let (mut account, keys) = guarded_account(account_type);
    // The chain takes an account with a non-zero nonce as already deployed.
    account.set_nonce(Felt::ONE).unwrap();

    let mut builder = MockChainBuilder::new();
    builder.add_account(account.clone()).unwrap();
    let rpc = Arc::new(MockRpcApi::new(builder.build().unwrap()));

    let mut client = TestClient::from(
        mock_client_builder(rpc.clone())
            .await
            .tx_discard_delta(Some(TX_DISCARD_DELTA))
            .build()
            .await
            .unwrap(),
    );
    for key in &keys {
        client.keystore().add_key(key, account.id()).await.unwrap();
    }
    client.add_account(&account, false).await.unwrap();
    client.sync_state().await.unwrap();

    let (_, faucet) = client.setup_wallet_and_faucet(AccountType::Public).await.unwrap();
    let note = client.mint_note(account.id(), faucet.id(), NoteType::Private).await.unwrap().1;
    rpc.prove_block();
    client.sync_state().await.unwrap();

    (client, rpc, account.id(), faucet.id(), note)
}

/// Returns multisig auth args with `salt`, which makes the summary unique. The approval expires
/// `APPROVAL_DELTA` blocks after the sync height of the client.
async fn auth_args(client: &TestClient, salt: u32) -> MultisigAuthArgs {
    let bound_block = client.get_sync_height().await.unwrap();
    let conversion_info = FeeConversionInfo::one_to_one(client.fee_faucet_id().await.unwrap());
    MultisigAuthArgs::new(bound_block, Word::from([salt, 0, 0, 0]))
        .with_conversion_info(conversion_info)
        .with_approval_expiration_delta(NonZeroU32::new(APPROVAL_DELTA).unwrap())
        .unwrap()
}

/// Returns a multisig request that consumes `note` and sends 10 units of the faucet asset back to
/// the faucet in a private note.
fn consume_and_pay_request(
    account_id: AccountId,
    faucet_id: AccountId,
    note: &Note,
    auth_args: &MultisigAuthArgs,
) -> TransactionRequest {
    let payment = P2idNote::builder()
        .sender(account_id)
        .target(faucet_id)
        .asset(FungibleAsset::new(faucet_id, 10).unwrap())
        .note_type(NoteType::Private)
        .serial_number(Word::from([1u32, 1, 2, 3]))
        .build()
        .unwrap();
    TransactionRequestBuilder::new()
        .input_notes([(note.clone(), None)])
        .own_output_notes([payment.into()])
        .auth_args(auth_args)
        .build()
        .unwrap()
}

/// Returns a multisig request that only increments the nonce.
fn empty_request(auth_args: &MultisigAuthArgs) -> TransactionRequest {
    TransactionRequestBuilder::new().auth_args(auth_args).build().unwrap()
}

/// Gets the summary of `request`, signs it, and executes, proves and submits the transaction as the
/// guardian. The local store does not change, and the transaction waits for the next block.
///
/// The client of the test is also the guardian. So it submits the transaction before a guarded
/// transaction reserves the account and the input notes.
async fn submit_as_guardian(
    client: &mut TestClient,
    account_id: AccountId,
    mut request: TransactionRequest,
) -> (TransactionSummary, TransactionResult) {
    let summary = Box::pin(client.execute_for_summary(account_id, request.clone())).await.unwrap();
    sign_summary(client, account_id, &mut request, &summary).await;
    let result = Box::pin(client.execute_transaction(account_id, request)).await.unwrap();
    let proven = client.prove_transaction(&result).await.unwrap();
    Box::pin(client.submit_proven_transaction(proven, &result)).await.unwrap();
    (summary, result)
}

async fn prove_block_and_sync(client: &mut TestClient, rpc: &MockRpcApi) {
    rpc.prove_block();
    client.sync_state().await.unwrap();
}

async fn transaction(client: &TestClient, id: TransactionId) -> Option<TransactionRecord> {
    client.get_transactions(TransactionFilter::Ids(vec![id])).await.unwrap().pop()
}

async fn status(client: &TestClient, id: TransactionId) -> Option<TransactionStatus> {
    transaction(client, id).await.map(|record| record.status)
}

async fn note_consumer(client: &TestClient, note: &Note) -> Option<TransactionId> {
    let note = client.get_input_note(note.id()).await.unwrap().unwrap();
    note.consumer_transaction_id().copied()
}

/// Checks that the client waits for the guarded transaction of `account_id`.
async fn assert_waiting(client: &TestClient, account_id: AccountId) {
    let transactions = client.get_guarded_transactions().await.unwrap();
    assert_eq!(transactions.len(), 1);
    assert_eq!(transactions[0].account_id(), account_id);
    assert!(transactions[0].is_waiting());
}

/// Returns the discard cause of the guarded transaction of `account_id`.
async fn discard_cause(client: &TestClient, account_id: AccountId) -> Option<DiscardCause> {
    let transactions = client.get_guarded_transactions().await.unwrap();
    let transaction = transactions.iter().find(|tx| tx.account_id() == account_id).unwrap();
    transaction.discard_cause
}

/// Checks that the guarded transaction of `account_id` reserves `note`. The client does not know
/// the ID of the consumer transaction.
async fn assert_note_reserved(client: &TestClient, note: &Note, account_id: AccountId) {
    let note = client.get_input_note(note.id()).await.unwrap().unwrap();
    assert!(note.is_processing());
    assert_eq!(note.consumer_account(), Some(account_id));
    assert_eq!(note.processing_transaction(), Some(ConsumerTransaction::Guarded));
}

async fn assert_note_available(client: &TestClient, note: &Note) {
    let note = client.get_input_note(note.id()).await.unwrap().unwrap();
    assert!(!note.is_processing() && !note.is_consumed());
}

async fn is_locked(client: &TestClient, account_id: AccountId) -> bool {
    client.account_reader(account_id).status().await.unwrap().is_locked()
}

// TESTS
// ================================================================================================

/// The sync finds the transaction that executed the summary of a guarded transaction. It records
/// the committed transaction with its ID, the account gets the network state, the input note is
/// consumed by the transaction, and the output note is tracked. For a private account, the client
/// derives the new state from the summary.
#[rstest]
#[case::private_account(AccountType::Private)]
#[case::public_account(AccountType::Public)]
#[tokio::test]
async fn guarded_transaction_commits_with_its_id(#[case] account_type: AccountType) {
    let (mut client, rpc, account_id, faucet_id, note) = multisig_client(account_type).await;
    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 1).await);
    let payment_id = request.expected_output_own_notes()[0].id();
    let (summary, result) = submit_as_guardian(&mut client, account_id, request).await;
    let final_commitment = result.executed_transaction().final_account().to_commitment();

    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    assert_waiting(&client, account_id).await;
    assert!(transaction(&client, result.id()).await.is_none());
    assert_note_reserved(&client, &note, account_id).await;

    prove_block_and_sync(&mut client, &rpc).await;

    assert!(client.get_guarded_transactions().await.unwrap().is_empty());
    let record = transaction(&client, result.id()).await.unwrap();
    assert!(matches!(record.status, TransactionStatus::Committed { .. }));
    assert_eq!(record.details.final_account_state, final_commitment);

    assert!(!is_locked(&client, account_id).await);
    assert_eq!(client.account_reader(account_id).commitment().await.unwrap(), final_commitment);
    assert_eq!(note_consumer(&client, &note).await, Some(result.id()));
    assert!(client.get_input_note(note.id()).await.unwrap().unwrap().is_consumed());
    let payment = client.get_output_notes(NoteFilter::List(vec![payment_id])).await.unwrap();
    assert_eq!(payment.len(), 1);

    // The account does not wait for a summary that it already executed.
    let err = Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap_err();
    assert!(matches!(err, ClientError::AccountError(_)), "got: {err:?}");
}

/// On a chain that charges a fee, the executed transaction creates the fee note, which is not in
/// the summary. The sync still finds the guarded transaction and records it with its ID. The public
/// account gets the network state.
#[tokio::test]
async fn guarded_transaction_matches_a_transaction_that_pays_a_fee() {
    let (mut client, rpc, account) = Box::pin(multisig_client_with_fee_balance(1_000_000)).await;
    let fee_faucet_id: AccountId = ACCOUNT_ID_FEE_FAUCET.try_into().unwrap();
    let payment = P2idNote::builder()
        .sender(account.id())
        .target(fee_faucet_id)
        .asset(FungibleAsset::new(fee_faucet_id, 10).unwrap())
        .note_type(NoteType::Private)
        .serial_number(Word::from([1u32, 2, 3, 4]))
        .build()
        .unwrap();
    let request = TransactionRequestBuilder::new()
        .own_output_notes([payment.into()])
        .auth_args(&auth_args(&client, 1).await)
        .build()
        .unwrap();
    let (summary, result) = submit_as_guardian(&mut client, account.id(), request).await;
    assert_eq!(summary.output_notes().num_notes(), 1);
    assert_eq!(result.executed_transaction().output_notes().num_notes(), 2);
    let final_commitment = result.executed_transaction().final_account().to_commitment();

    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    prove_block_and_sync(&mut client, &rpc).await;

    assert!(client.get_guarded_transactions().await.unwrap().is_empty());
    assert!(matches!(
        status(&client, result.id()).await,
        Some(TransactionStatus::Committed { .. })
    ));
    assert!(!is_locked(&client, account.id()).await);
    assert_eq!(
        client.account_reader(account.id()).commitment().await.unwrap(),
        final_commitment
    );
}

/// Returns a public network account that charges `SPONSORED_FEE` to consume a P2ID note.
fn network_account_with_p2id_fee() -> Account {
    let fee_faucet_id: AccountId = ACCOUNT_ID_FEE_FAUCET.try_into().unwrap();
    let fee_policy: FeePolicy = BasicConstantFeePolicy::new()
        .with_fees([
            (P2idNote::script_root(), AssetAmount::new(SPONSORED_FEE).unwrap()),
            (FeeSponsorshipNote::script_root(), AssetAmount::ZERO),
        ])
        .into();
    let fee_policy_manager = FeePolicyManager::builder()
        .fee_faucet_id(fee_faucet_id)
        .active_fee_policy(fee_policy)
        .build();
    let auth = AuthNetworkAccount::new(
        [P2idNote::script_root(), FeeSponsorshipNote::script_root()].into(),
        fee_policy_manager,
    )
    .unwrap();

    let mut account = AccountBuilder::new([13u8; 32])
        .account_type(AccountType::Public)
        .with_components(auth)
        .with_component(BasicWallet)
        .build_with_schema_commitment()
        .unwrap();
    account.set_nonce(Felt::ONE).unwrap();
    account
}

/// A private account pays the fee of a transaction that a guardian executes. With
/// `sponsors_a_network_note`, the account also pays the fee sponsorship of the network note that
/// the transaction creates. The fee and the sponsorship are not in the summary. The sync derives
/// the new account state from the summary and the total fee in the transaction logs, so it does not
/// lock the account.
#[rstest]
#[case::fee(false)]
#[case::fee_and_sponsorship(true)]
#[tokio::test]
async fn private_account_derives_its_state_from_the_paid_fee(
    #[case] sponsors_a_network_note: bool,
) {
    let target = network_account_with_p2id_fee();
    let (mut client, rpc, account) = Box::pin(private_multisig_client_with_fee_balance(
        1_000_000,
        core::slice::from_ref(&target),
    ))
    .await;
    let fee_faucet_id: AccountId = ACCOUNT_ID_FEE_FAUCET.try_into().unwrap();

    let mut payment = P2idNote::builder()
        .sender(account.id())
        .target(target.id())
        .asset(FungibleAsset::new(fee_faucet_id, 10).unwrap())
        .note_type(NoteType::Public)
        .serial_number(Word::from([1u32, 2, 3, 4]));
    let mut request = TransactionRequestBuilder::new();
    if sponsors_a_network_note {
        payment = payment
            .attachment(NetworkAccountTarget::new(target.id(), NoteExecutionHint::Always).unwrap());
        request =
            request.foreign_accounts([
                ForeignAccount::public(target.id(), AccountFetch::new()).unwrap()
            ]);
    }
    let request = request
        .own_output_notes([payment.build().unwrap().into()])
        .auth_args(&auth_args(&client, 1).await)
        .build()
        .unwrap();

    let (summary, result) = submit_as_guardian(&mut client, account.id(), request).await;
    // The executed transaction creates the fee note, and the sponsorship note if it sponsors.
    let extra_notes = if sponsors_a_network_note { 2 } else { 1 };
    assert_eq!(
        result.executed_transaction().output_notes().num_notes(),
        summary.output_notes().num_notes() + extra_notes
    );
    let final_commitment = result.executed_transaction().final_account().to_commitment();

    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    prove_block_and_sync(&mut client, &rpc).await;

    assert!(matches!(
        status(&client, result.id()).await,
        Some(TransactionStatus::Committed { .. })
    ));
    assert!(!is_locked(&client, account.id()).await);
    assert_eq!(
        client.account_reader(account.id()).commitment().await.unwrap(),
        final_commitment
    );
}

/// Another transaction changes the account from the initial state of the guarded transaction. The
/// sync discards the guarded transaction and releases its input note. The client cannot know the
/// new state of a private account, so it locks the account. A public account takes the network
/// state, and the client can save the summary again, because it can still execute from that state.
#[rstest]
#[case::private_account(AccountType::Private)]
#[case::public_account(AccountType::Public)]
#[tokio::test]
async fn guarded_transaction_is_superseded_by_another_transaction(
    #[case] account_type: AccountType,
) {
    let (mut client, rpc, account_id, faucet_id, note) = multisig_client(account_type).await;
    // The approvers also sign another transaction from the same state, without the note.
    let other_request = empty_request(&auth_args(&client, 2).await);
    let (_, other_result) = submit_as_guardian(&mut client, account_id, other_request).await;
    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 1).await);
    let summary = Box::pin(client.execute_for_summary(account_id, request)).await.unwrap();

    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    prove_block_and_sync(&mut client, &rpc).await;

    assert_eq!(discard_cause(&client, account_id).await, Some(DiscardCause::Superseded));
    assert_note_available(&client, &note).await;
    assert_eq!(is_locked(&client, account_id).await, account_type == AccountType::Private);

    if account_type == AccountType::Public {
        assert_eq!(
            client.account_reader(account_id).commitment().await.unwrap(),
            other_result.executed_transaction().final_account().to_commitment()
        );
        Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
        assert_waiting(&client, account_id).await;
    }
}

/// Another transaction changes a public account first, and then the guardian executes the saved
/// summary from the new state. One sync covers both blocks. The account state records the summary
/// as executed, but the sync must not take the first transaction for the guarded one.
#[tokio::test]
async fn guarded_transaction_does_not_match_an_earlier_transaction_of_the_same_sync() {
    let (mut guardian, rpc, account_id, faucet_id, note) =
        multisig_client(AccountType::Public).await;
    let mut client =
        TestClient::from(mock_client_builder(rpc.clone()).await.build().await.unwrap());
    client.sync_state().await.unwrap();
    client.import_account_by_id(account_id).await.unwrap();

    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&guardian, 1).await);
    let summary = Box::pin(guardian.execute_for_summary(account_id, request.clone()))
        .await
        .unwrap();
    let guarded = GuardedTransaction::from_multisig_summary(summary.clone()).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();

    let other_request = empty_request(&auth_args(&guardian, 2).await);
    let (_, other_result) = submit_as_guardian(&mut guardian, account_id, other_request).await;
    prove_block_and_sync(&mut guardian, &rpc).await;
    let (executed_summary, result) = submit_as_guardian(&mut guardian, account_id, request).await;
    assert_eq!(executed_summary.to_commitment(), summary.to_commitment());
    prove_block_and_sync(&mut client, &rpc).await;

    assert!(transaction(&client, other_result.id()).await.is_none());
    assert_eq!(discard_cause(&client, account_id).await, Some(DiscardCause::Superseded));
    assert_eq!(
        client.account_reader(account_id).commitment().await.unwrap(),
        result.executed_transaction().final_account().to_commitment()
    );
    assert!(client.get_input_note(note.id()).await.unwrap().unwrap().is_consumed());
}

/// Two summaries with the same notes start from the same account state. The sync commits the
/// guarded transaction only if the included transaction executed its summary.
#[rstest]
#[tokio::test]
async fn guarded_transaction_matches_only_its_summary(
    #[values(AccountType::Private, AccountType::Public)] account_type: AccountType,
    #[values(true, false)] executes_the_summary: bool,
) {
    let (mut client, rpc, account_id, faucet_id, note) = multisig_client(account_type).await;
    let other_request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 2).await);
    let other_summary =
        Box::pin(client.execute_for_summary(account_id, other_request)).await.unwrap();
    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 1).await);
    let (summary, result) = submit_as_guardian(&mut client, account_id, request).await;

    let saved_summary = if executes_the_summary { summary } else { other_summary };
    let guarded = GuardedTransaction::from_multisig_summary(saved_summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    prove_block_and_sync(&mut client, &rpc).await;

    if executes_the_summary {
        assert!(matches!(
            status(&client, result.id()).await,
            Some(TransactionStatus::Committed { .. })
        ));
    } else {
        assert!(transaction(&client, result.id()).await.is_none());
        assert_eq!(discard_cause(&client, account_id).await, Some(DiscardCause::Superseded));
        assert_eq!(is_locked(&client, account_id).await, account_type == AccountType::Private);
    }
    assert!(client.get_input_note(note.id()).await.unwrap().unwrap().is_consumed());
}

/// The first transaction of a new private account is executed by a guardian. It starts from the
/// empty state, and the sync derives the state of the deployed account.
#[tokio::test]
async fn guarded_transaction_deploys_a_new_account() {
    let (account, keys) = guarded_account(AccountType::Private);
    let rpc = Arc::new(MockRpcApi::new(MockChainBuilder::new().build().unwrap()));
    let mut client =
        TestClient::from(mock_client_builder(rpc.clone()).await.build().await.unwrap());
    for key in &keys {
        client.keystore().add_key(key, account.id()).await.unwrap();
    }
    client.add_account(&account, false).await.unwrap();
    client.sync_state().await.unwrap();

    let request = empty_request(&auth_args(&client, 1).await);
    let (summary, result) = submit_as_guardian(&mut client, account.id(), request).await;
    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    prove_block_and_sync(&mut client, &rpc).await;

    assert!(matches!(
        status(&client, result.id()).await,
        Some(TransactionStatus::Committed { .. })
    ));
    assert!(!is_locked(&client, account.id()).await);
    assert_eq!(
        client.account_reader(account.id()).commitment().await.unwrap(),
        result.executed_transaction().final_account().to_commitment()
    );
}

/// A guarded transaction keeps the account and its input note after the stale delta, because the
/// guardian can still execute it. When it expires, the sync discards it and releases the note. The
/// account state does not change.
#[tokio::test]
async fn guarded_transaction_that_never_lands_waits_and_expires() {
    let (mut client, rpc, account_id, faucet_id, note) =
        multisig_client(AccountType::Private).await;
    let commitment_before = client.account_reader(account_id).commitment().await.unwrap();
    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 1).await);
    let summary = Box::pin(client.execute_for_summary(account_id, request)).await.unwrap();

    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();

    rpc.advance_blocks(TX_DISCARD_DELTA + 1);
    client.sync_state().await.unwrap();
    assert_waiting(&client, account_id).await;
    assert_note_reserved(&client, &note, account_id).await;

    rpc.advance_blocks(TX_DISCARD_DELTA);
    client.sync_state().await.unwrap();
    assert_eq!(discard_cause(&client, account_id).await, Some(DiscardCause::Expired));
    assert_note_available(&client, &note).await;
    assert_eq!(client.account_reader(account_id).commitment().await.unwrap(), commitment_before);
    assert!(!is_locked(&client, account_id).await);
}

/// A manual discard releases the account and the input note of a guarded transaction. The client
/// can then save the summary again and find the transaction.
#[tokio::test]
async fn discarded_guarded_transaction_releases_the_account_and_its_note() {
    let (mut client, rpc, account_id, faucet_id, note) =
        multisig_client(AccountType::Private).await;
    let err = client.discard_guarded_transaction(account_id).await.unwrap_err();
    assert!(matches!(err, ClientError::NoGuardedTransaction(_)), "got: {err:?}");

    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 1).await);
    let (summary, result) = submit_as_guardian(&mut client, account_id, request).await;
    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();

    client.discard_guarded_transaction(account_id).await.unwrap();
    assert_eq!(discard_cause(&client, account_id).await, Some(DiscardCause::Manual));
    assert_note_available(&client, &note).await;

    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
    assert_note_reserved(&client, &note, account_id).await;
    prove_block_and_sync(&mut client, &rpc).await;
    assert!(matches!(
        status(&client, result.id()).await,
        Some(TransactionStatus::Committed { .. })
    ));
    assert!(!is_locked(&client, account_id).await);
}

/// The client rejects a transaction whose approval expired, because the network can no longer
/// include it.
#[tokio::test]
async fn expired_guarded_transaction_is_rejected() {
    let (mut client, rpc, account_id, ..) = multisig_client(AccountType::Private).await;
    let request = empty_request(&auth_args(&client, 1).await);
    let summary = Box::pin(client.execute_for_summary(account_id, request)).await.unwrap();
    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();

    rpc.advance_blocks(APPROVAL_DELTA);
    client.sync_state().await.unwrap();

    let err = Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap_err();
    assert!(matches!(err, ClientError::TransactionExpired { .. }), "got: {err:?}");
    assert!(client.get_guarded_transactions().await.unwrap().is_empty());
}

/// While a guarded transaction is open, the account cannot start another transaction: a local
/// submission and the registration of a summary fail.
#[tokio::test]
async fn open_guarded_transaction_blocks_other_transactions_of_the_account() {
    let (mut client, _, account_id, faucet_id, note) = multisig_client(AccountType::Private).await;
    let request =
        consume_and_pay_request(account_id, faucet_id, &note, &auth_args(&client, 1).await);
    let summary = Box::pin(client.execute_for_summary(account_id, request)).await.unwrap();
    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();

    let other_summary = Box::pin(
        client.execute_for_summary(account_id, empty_request(&auth_args(&client, 2).await)),
    )
    .await
    .unwrap();
    let other = GuardedTransaction::from_multisig_summary(other_summary).unwrap();
    let err = Box::pin(client.save_guarded_transaction(&other)).await.unwrap_err();
    assert!(matches!(
        err,
        ClientError::AccountAwaitsTransaction {
            transaction: ConsumerTransaction::Guarded,
            ..
        }
    ));

    // Execute and prove before the check, as a caller of the separate steps does.
    let mut local_request = empty_request(&auth_args(&client, 3).await);
    let local_summary = Box::pin(client.execute_for_summary(account_id, local_request.clone()))
        .await
        .unwrap();
    sign_summary(&client, account_id, &mut local_request, &local_summary).await;
    let result = Box::pin(client.execute_transaction(account_id, local_request.clone()))
        .await
        .unwrap();
    let proven = client.prove_transaction(&result).await.unwrap();
    let err = Box::pin(client.submit_proven_transaction(proven, &result)).await.unwrap_err();
    assert!(matches!(err, ClientError::AccountAwaitsTransaction { .. }));

    let err = Box::pin((*client).submit_new_transaction(account_id, local_request))
        .await
        .unwrap_err();
    assert!(matches!(err, ClientError::AccountAwaitsTransaction { .. }));
}

/// The client cannot save a guarded transaction while the account has a pending transaction,
/// because the pending transaction can still be discarded.
#[tokio::test]
async fn pending_transaction_blocks_a_guarded_transaction() {
    let (mut client, rpc, account_id, ..) = multisig_client(AccountType::Private).await;
    let mut request = empty_request(&auth_args(&client, 1).await);
    let summary = Box::pin(client.execute_for_summary(account_id, request.clone())).await.unwrap();
    sign_summary(&client, account_id, &mut request, &summary).await;
    let pending_id = Box::pin((*client).submit_new_transaction(account_id, request)).await.unwrap();

    let request = empty_request(&auth_args(&client, 2).await);
    let summary = Box::pin(client.execute_for_summary(account_id, request)).await.unwrap();
    let guarded = GuardedTransaction::from_multisig_summary(summary).unwrap();
    let err = Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap_err();
    assert!(matches!(
        err,
        ClientError::AccountAwaitsTransaction { transaction: ConsumerTransaction::Known(id), .. } if id == pending_id
    ));

    prove_block_and_sync(&mut client, &rpc).await;
    Box::pin(client.save_guarded_transaction(&guarded)).await.unwrap();
}
