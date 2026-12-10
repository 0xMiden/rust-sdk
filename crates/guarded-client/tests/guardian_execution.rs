//! Guardian execution against a local stack.
//!
//! The test needs a test node (`make start-node-background`) and a Guardian server with a
//! configured prover. Run it with `cargo test -p miden-guarded-client --test guardian_execution --
//! --ignored --nocapture`. `TEST_MIDEN_RPC_URL`, `TEST_GUARDIAN_URL` and
//! `MIDEN_FUNDING_SERVICE_URL` override the local endpoints.

use std::num::NonZeroU32;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use miden_client::account::standards::auth::{
    Approver,
    ApproverSet,
    AuthGuardedMultisig,
    AuthGuardedMultisigConfig,
    FeeConversionInfo,
    GuardianConfig,
    MultisigAuthArgs,
};
use miden_client::account::standards::wallets::BasicWallet;
use miden_client::account::{
    Account,
    AccountBuilder,
    AccountBuilderSchemaCommitmentExt,
    AccountId,
    AccountProcedureRoot,
    AccountType,
};
use miden_client::asset::{Asset, FungibleAsset};
use miden_client::auth::{AuthSchemeId, AuthSecretKey};
use miden_client::builder::ClientBuilder;
use miden_client::keystore::{FilesystemKeyStore, Keystore};
use miden_client::note::{Note, NoteType, P2idNote};
use miden_client::rpc::domain::account::GetAccountRequest;
use miden_client::rpc::{Endpoint, GrpcClient, NodeRpcClient};
use miden_client::store::TransactionFilter;
use miden_client::transaction::{
    InputNote,
    TransactionId,
    TransactionRequestBuilder,
    TransactionStatus,
};
use miden_client::{Client, Deserializable, Word};
use miden_client_sqlite_store::SqliteStore;
use miden_guarded_client::{
    AbandonStatus,
    GuardedClient,
    GuardedClientBuilder,
    GuardedClientError,
    guardian_status,
    procedure_root,
    refusal_codes,
};
use tempfile::TempDir;

/// Endpoints as `(environment variable, default)`. The defaults match `make start-node-background`
/// and `scripts/start-guardian.sh`.
const NODE_RPC_URL: (&str, &str) = ("TEST_MIDEN_RPC_URL", "http://127.0.0.1:57291");
const GUARDIAN_URL: (&str, &str) = ("TEST_GUARDIAN_URL", "http://127.0.0.1:3000");
const FUNDING_SERVICE_URL: (&str, &str) = ("MIDEN_FUNDING_SERVICE_URL", "http://127.0.0.1:50401");
const RPC_TIMEOUT_MS: u64 = 10_000;
/// Amount of the native fee asset, in base units, that the account receives.
const FUNDING_AMOUNT: u64 = 10_000_000;
/// Guardian refuses a proposal whose approval does not expire.
const APPROVAL_EXPIRATION_DELTA: u32 = 1_000;
const EXECUTION_TIMEOUT: Duration = Duration::from_secs(300);
/// Time for Guardian to abandon a transaction after the client asks it to. Its quarantine takes
/// well under a minute.
const ABANDON_TIMEOUT: Duration = Duration::from_secs(90);
/// Time for the funding service to prove its transaction and for the node to commit it.
const FUNDING_NOTE_TIMEOUT: Duration = Duration::from_secs(120);

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn guardian_executes_a_signed_proposal() {
    let Cosigners {
        // The `GuardedClient` of cosigner 1, which registered the account in Guardian.
        mut proposer,
        // The `GuardedClient` of cosigner 2, which imported the account from Guardian.
        mut requester,
        // A note on the chain that funds the account.
        funding_note,
        // The store and keystore directories. They stay alive until the test ends.
        _dirs,
        ..
    } = setup().await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let proposal_id = proposer.propose_transaction(request).await.unwrap().to_commitment();
    // Cosigner 2 knows only the proposal ID, and reads the summary from Guardian.
    let summary = requester.proposal_summary(proposal_id).await.unwrap();

    requester.request_guardian_execution(&summary).await.unwrap();
    requester.wait_for_execution(proposal_id, EXECUTION_TIMEOUT).await.unwrap();

    // Neither client executed the transaction, so sync gets the new state from Guardian.
    let expected_nonce = 1;
    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, expected_nonce).await;
    requester.sync_state().await.unwrap();
    assert_synced(&requester, expected_nonce).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn guardian_executes_a_proposal_with_an_output_note() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;
    let fee_asset = native_asset(&funding_note);

    // Any account can be the target. The note only needs to leave the account.
    let payment: Note = P2idNote::builder()
        .sender(proposer.account_id())
        .target(fee_asset.faucet_id())
        .asset(FungibleAsset::new(fee_asset.faucet_id(), 1_000).unwrap())
        .note_type(NoteType::Private)
        .serial_number(Word::from(rand::random::<[u32; 4]>()))
        .build()
        .unwrap()
        .into();
    let request = consume_note_request(&proposer, &funding_note)
        .await
        .own_output_notes([payment.clone()])
        .build()
        .unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    // The summary carries the output notes, so the caller keeps them.
    assert!(summary.output_notes().iter().any(|note| note.id() == payment.id()));
    let proposal_id = summary.to_commitment();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester.wait_for_execution(proposal_id, EXECUTION_TIMEOUT).await.unwrap();

    let expected_nonce = 1;
    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, expected_nonce).await;
    requester.sync_state().await.unwrap();
    assert_synced(&requester, expected_nonce).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn cosigners_converge_after_a_proposal_from_each() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    let proposal_id = summary.to_commitment();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester.wait_for_execution(proposal_id, EXECUTION_TIMEOUT).await.unwrap();

    // The cosigners swap roles. The requester proposes the next transaction from the state that its
    // sync gets from Guardian, and the proposer asks Guardian to execute it.
    requester.sync_state().await.unwrap();
    let second_note = request_funds(requester.account_id()).await;
    let request = consume_note_request(&requester, &second_note).await.build().unwrap();
    let summary = requester.propose_transaction(request).await.unwrap();
    let proposal_id = summary.to_commitment();
    proposer.request_guardian_execution(&summary).await.unwrap();
    proposer.wait_for_execution(proposal_id, EXECUTION_TIMEOUT).await.unwrap();

    let expected_nonce = 2;
    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, expected_nonce).await;
    requester.sync_state().await.unwrap();
    assert_synced(&requester, expected_nonce).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn a_cosigner_submits_a_transaction_signed_by_guardian() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;

    // The proposer executes, proves and submits the transaction itself. Guardian only signs it.
    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let transaction_id = Box::pin(proposer.submit_new_transaction(proposer.account_id(), request))
        .await
        .unwrap();
    wait_for_transaction(&mut proposer, transaction_id).await;

    let expected_nonce = 1;
    assert_synced(&proposer, expected_nonce).await;
    sync_once_guardian_has_the_state(&mut requester).await;
    assert_synced(&requester, expected_nonce).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn guardian_executes_a_proposal_of_an_ecdsa_account() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup_with(AuthSchemeId::EcdsaK256Keccak).await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester
        .wait_for_execution(summary.to_commitment(), EXECUTION_TIMEOUT)
        .await
        .unwrap();

    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, 1).await;
    sync_once_guardian_has_the_state(&mut requester).await;
    assert_synced(&requester, 1).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn an_ecdsa_cosigner_submits_a_transaction_signed_by_guardian() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup_with(AuthSchemeId::EcdsaK256Keccak).await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let transaction_id = Box::pin(proposer.submit_new_transaction(proposer.account_id(), request))
        .await
        .unwrap();
    wait_for_transaction(&mut proposer, transaction_id).await;

    assert_synced(&proposer, 1).await;
    sync_once_guardian_has_the_state(&mut requester).await;
    assert_synced(&requester, 1).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn a_wallet_shaped_account_transacts_from_either_key() {
    // The proposer holds the hot key and the requester the cold key.
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup_wallet_account().await;

    // The hot key submits a transaction itself, as the wallet does.
    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let transaction_id = Box::pin(proposer.submit_new_transaction(proposer.account_id(), request))
        .await
        .unwrap();
    wait_for_transaction(&mut proposer, transaction_id).await;
    sync_once_guardian_has_the_state(&mut requester).await;
    assert_synced(&requester, 1).await;

    // The cold key proposes the next transaction, and Guardian executes it.
    let second_note = request_funds(requester.account_id()).await;
    let request = consume_note_request(&requester, &second_note).await.build().unwrap();
    let summary = requester.propose_transaction(request).await.unwrap();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester
        .wait_for_execution(summary.to_commitment(), EXECUTION_TIMEOUT)
        .await
        .unwrap();

    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, 2).await;
    requester.sync_state().await.unwrap();
    assert_synced(&requester, 2).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn guardian_lists_pending_proposals_and_the_history() {
    let Cosigners {
        proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;

    let status = guardian_status(url(GUARDIAN_URL)).await.unwrap();
    assert!(status.execution.enabled, "{status:?}");

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    let proposal_id = summary.to_commitment();

    // The proposal is pending, signed by the proposer.
    let pending = requester.pending_proposals().await.unwrap();
    let proposal = pending.iter().find(|proposal| proposal.proposal_id == proposal_id).unwrap();
    assert_eq!(proposal.nonce, 1);
    assert_eq!(proposal.signers, vec![Word::from(proposer.cosigner())]);

    requester.request_guardian_execution(&summary).await.unwrap();
    requester.wait_for_execution(proposal_id, EXECUTION_TIMEOUT).await.unwrap();
    requester.sync_state().await.unwrap();

    // The executed transaction is in the history, and no longer pending.
    let history = requester.transaction_history(Some(10), None).await.unwrap();
    let entry = history.entries.iter().find(|entry| entry.nonce == 1).unwrap();
    assert!(entry.input_notes.iter().any(|note| note.note_id == funding_note.id().to_hex()));
    let pending = requester.pending_proposals().await.unwrap();
    assert!(pending.iter().all(|proposal| proposal.proposal_id != proposal_id));
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn guardian_refuses_to_abandon_a_transaction_that_landed() {
    let Cosigners {
        proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester
        .wait_for_execution(summary.to_commitment(), EXECUTION_TIMEOUT)
        .await
        .unwrap();
    requester.sync_state().await.unwrap();
    assert!(requester.current_execution().await.unwrap().is_none());

    let error = requester.abandon_transaction(1, None).await.unwrap_err();
    assert_eq!(error.refusal_code(), Some(refusal_codes::CANDIDATE_LANDED), "{error:?}");

    let commitment = requester.client().get_account(requester.account_id()).await.unwrap().unwrap();
    let status = requester.abandon_status(1, commitment.to_commitment()).await.unwrap();
    assert_eq!(status, AbandonStatus::Landed);
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn a_failed_submission_frees_the_account_in_guardian() {
    let Cosigners { mut proposer, funding_note, _dirs, .. } = setup().await;

    // The transaction expires one block after its reference block, before the client proves and
    // submits it, after Guardian signed it.
    let request = consume_note_request(&proposer, &funding_note)
        .await
        .expiration_delta(1)
        .build()
        .unwrap();
    Box::pin(proposer.submit_new_transaction(proposer.account_id(), request))
        .await
        .unwrap_err();

    // The client abandoned the transaction in Guardian, so Guardian takes the next one within its
    // abandon quarantine. Without the abandon, the account stays pending for minutes.
    let deadline = Instant::now() + ABANDON_TIMEOUT;
    loop {
        proposer.sync_state().await.unwrap();
        let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
        match Box::pin(proposer.submit_new_transaction(proposer.account_id(), request)).await {
            Ok(transaction_id) => {
                wait_for_transaction(&mut proposer, transaction_id).await;
                break;
            },
            Err(error) => {
                assert_eq!(
                    error.refusal_code(),
                    Some(refusal_codes::CONFLICT_PENDING_DELTA),
                    "{error:?}"
                );
                assert!(Instant::now() < deadline, "the account stays pending: {error:?}");
                tokio::time::sleep(Duration::from_secs(2)).await;
            },
        }
    }
    assert_synced(&proposer, 1).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn a_key_finds_its_account_and_opens_it_on_a_new_client() {
    find_and_open_on_a_new_client(AuthSchemeId::Falcon512Poseidon2).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn an_ecdsa_key_finds_its_account_and_opens_it_on_a_new_client() {
    find_and_open_on_a_new_client(AuthSchemeId::EcdsaK256Keccak).await;
}

/// The proposer submits a transaction, and a new client with the key of the requester finds the
/// account in Guardian, opens it and syncs it to the on-chain state, as a wallet that recovers its
/// account from a key does.
async fn find_and_open_on_a_new_client(scheme: AuthSchemeId) {
    let Cosigners {
        mut proposer, funding_note, keys, _dirs, ..
    } = setup_with(scheme).await;
    let account_id = proposer.account_id();

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let transaction_id =
        Box::pin(proposer.submit_new_transaction(account_id, request)).await.unwrap();
    wait_for_transaction(&mut proposer, transaction_id).await;

    let dir = tempfile::tempdir().unwrap();
    let key = keys[1].public_key().to_commitment();
    let client = plain_client(dir.path(), &keys[1], account_id).await;
    let found = GuardedClient::find_accounts(&client, &url(GUARDIAN_URL), key).await.unwrap();
    assert_eq!(found, vec![account_id]);

    let mut recovered =
        GuardedClient::open(client, &url(GUARDIAN_URL), key, account_id).await.unwrap();
    sync_once_guardian_has_the_state(&mut recovered).await;
    assert_synced(&recovered, 1).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn an_account_guarded_by_another_guardian_key_is_not_opened() {
    let key = AuthSecretKey::new_falcon512_poseidon2();
    let scheme = AuthSchemeId::Falcon512Poseidon2;
    let approvers =
        ApproverSet::new(vec![Approver::new(key.public_key().to_commitment(), scheme)], 1).unwrap();
    let other_guardian = AuthSecretKey::new_falcon512_poseidon2().public_key().to_commitment();
    let auth = AuthGuardedMultisig::new(
        AuthGuardedMultisigConfig::new(
            approvers,
            GuardianConfig::new(Approver::new(other_guardian, scheme)),
        )
        .unwrap(),
    )
    .unwrap();
    let account = AccountBuilder::new(rand::random())
        .account_type(AccountType::Private)
        .with_component(auth)
        .with_component(BasicWallet)
        .build_with_schema_commitment()
        .unwrap();

    let dir = tempfile::tempdir().unwrap();
    let mut client = plain_client(dir.path(), &key, account.id()).await;
    client.add_account(&account, false).await.unwrap();
    let error = GuardedClient::open(
        client,
        &url(GUARDIAN_URL),
        key.public_key().to_commitment(),
        account.id(),
    )
    .await
    .err()
    .unwrap();

    assert!(matches!(error, GuardedClientError::GuardianKeyMismatch), "{error:?}");
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn a_cosigner_catches_up_on_two_executions_in_one_sync() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester
        .wait_for_execution(summary.to_commitment(), EXECUTION_TIMEOUT)
        .await
        .unwrap();

    // The requester proposes and executes a second transaction while the proposer does not sync.
    requester.sync_state().await.unwrap();
    let second_note = request_funds(requester.account_id()).await;
    let request = consume_note_request(&requester, &second_note).await.build().unwrap();
    let summary = requester.propose_transaction(request).await.unwrap();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester
        .wait_for_execution(summary.to_commitment(), EXECUTION_TIMEOUT)
        .await
        .unwrap();

    // One sync of the proposer catches up on both transactions.
    let expected_nonce = 2;
    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, expected_nonce).await;
    requester.sync_state().await.unwrap();
    assert_synced(&requester, expected_nonce).await;
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn guardian_refuses_a_proposal_built_on_a_stale_state() {
    let Cosigners {
        mut proposer,
        mut requester,
        funding_note,
        _dirs,
        ..
    } = setup().await;

    let request = consume_note_request(&proposer, &funding_note).await.build().unwrap();
    let summary = proposer.propose_transaction(request).await.unwrap();
    requester.request_guardian_execution(&summary).await.unwrap();
    requester
        .wait_for_execution(summary.to_commitment(), EXECUTION_TIMEOUT)
        .await
        .unwrap();

    // The proposer has not synced, so it builds the next proposal on the state before the first
    // transaction.
    let second_note = request_funds(proposer.account_id()).await;
    let request = consume_note_request(&proposer, &second_note).await.build().unwrap();
    let error = proposer.propose_transaction(request).await.unwrap_err();
    // Guardian does not know the state that the proposal names as its base.
    assert!(
        matches!(&error, GuardedClientError::Refused { code, .. } if code == "commitment_mismatch"),
        "{error:?}"
    );

    // After a sync the proposer builds on the current state, and Guardian accepts the proposal.
    proposer.sync_state().await.unwrap();
    assert_synced(&proposer, 1).await;
    let request = consume_note_request(&proposer, &second_note).await.build().unwrap();
    proposer.propose_transaction(request).await.unwrap();
}

#[tokio::test]
#[ignore = "needs a local test node and a Guardian server"]
async fn a_request_without_explicit_auth_args_is_not_proposed() {
    let Cosigners { proposer, funding_note, _dirs, .. } = setup().await;

    let request = TransactionRequestBuilder::new()
        .explicit_input_notes([(InputNote::unauthenticated(funding_note), None)])
        .build()
        .unwrap();
    let error = proposer.propose_transaction(request).await.unwrap_err();

    assert!(matches!(error, GuardedClientError::RequestNotReproducible), "{error:?}");
}

/// Syncs `client` until the account is not locked. After another client submits a transaction,
/// Guardian holds the new state a few seconds after the node commits it. A sync in between leaves
/// the account locked.
async fn sync_once_guardian_has_the_state(client: &mut GuardedClient<FilesystemKeyStore>) {
    let deadline = Instant::now() + EXECUTION_TIMEOUT;
    while client
        .sync_state()
        .await
        .unwrap()
        .locked_accounts
        .contains(&client.account_id())
    {
        assert!(Instant::now() < deadline, "the account stays locked");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Syncs `client` until the node commits the transaction with `transaction_id`.
async fn wait_for_transaction(
    client: &mut GuardedClient<FilesystemKeyStore>,
    transaction_id: TransactionId,
) {
    let deadline = Instant::now() + EXECUTION_TIMEOUT;
    loop {
        client.sync_state().await.unwrap();
        let transactions = client
            .get_transactions(TransactionFilter::Ids(vec![transaction_id]))
            .await
            .unwrap();
        if transactions
            .iter()
            .any(|transaction| matches!(transaction.status, TransactionStatus::Committed { .. }))
        {
            return;
        }
        assert!(Instant::now() < deadline, "the transaction is not committed");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }
}

/// Checks that the account of `client` has `expected_nonce` and the state commitment on the chain.
async fn assert_synced(client: &GuardedClient<FilesystemKeyStore>, expected_nonce: u64) {
    let account = client.client().get_account(client.account_id()).await.unwrap().unwrap();

    let (_, proof) = node_rpc().get_account(GetAccountRequest::new(account.id())).await.unwrap();
    let (witness, _) = proof.into_parts();

    assert_eq!(account.nonce().as_canonical_u64(), expected_nonce);
    assert_eq!(account.to_commitment(), witness.state_commitment());
}

// SETUP
// ================================================================================================

/// Two cosigners of a funded guarded multisig account with a threshold of 1. Each cosigner has its
/// own `GuardedClient`, with its own store and key.
struct Cosigners {
    /// The cosigner that created the account and registered it in Guardian with
    /// `GuardedClientBuilder::register`.
    proposer: GuardedClient<FilesystemKeyStore>,
    /// The cosigner that imported the account from Guardian with `GuardedClientBuilder::open`.
    requester: GuardedClient<FilesystemKeyStore>,
    /// A P2ID note on the chain with the native fee asset.
    funding_note: Note,
    /// The keys of the proposer and of the requester.
    keys: [AuthSecretKey; 2],
    _dirs: [TempDir; 2],
}

/// Creates the account, builds a `GuardedClient` for each cosigner, syncs both, and funds the
/// account with a note on the chain.
async fn setup() -> Cosigners {
    setup_with(AuthSchemeId::Falcon512Poseidon2).await
}

/// [`setup`] with cosigner and Guardian keys of `scheme`.
async fn setup_with(scheme: AuthSchemeId) -> Cosigners {
    setup_account(scheme, Vec::new()).await
}

/// [`setup`] with an account shaped like the ones the wallet creates: ECDSA hot and cold keys with
/// a threshold of 1, and two signatures to change the Guardian or a procedure threshold.
async fn setup_wallet_account() -> Cosigners {
    let root = |name: &str| procedure_root(name).unwrap();
    let proc_thresholds =
        vec![(root("update_guardian_public_key"), 2), (root("set_procedure_threshold"), 2)];
    setup_account(AuthSchemeId::EcdsaK256Keccak, proc_thresholds).await
}

/// [`setup`] with keys of `scheme` and the per-procedure thresholds `proc_thresholds`.
async fn setup_account(
    scheme: AuthSchemeId,
    proc_thresholds: Vec<(AccountProcedureRoot, u32)>,
) -> Cosigners {
    let dirs = [tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap()];
    let new_key = || match scheme {
        AuthSchemeId::EcdsaK256Keccak => AuthSecretKey::new_ecdsa_k256_keccak(),
        _ => AuthSecretKey::new_falcon512_poseidon2(),
    };
    let key_1 = new_key();
    let key_2 = new_key();
    let account = guarded_account(&key_1, &key_2, scheme, proc_thresholds).await;
    let account_id = account.id();

    let mut proposer = builder(dirs[0].path(), &key_1, account_id)
        .await
        .register(account)
        .await
        .unwrap();
    let mut requester = builder(dirs[1].path(), &key_2, account_id)
        .await
        .open(account_id)
        .await
        .unwrap();
    proposer.sync_state().await.unwrap();
    requester.sync_state().await.unwrap();

    let funding_note = request_funds(account_id).await;
    Cosigners {
        proposer,
        requester,
        funding_note,
        keys: [key_1, key_2],
        _dirs: dirs,
    }
}

/// Builds a private guarded multisig wallet with the two cosigner keys, a threshold of 1 and the
/// per-procedure thresholds `proc_thresholds`. The random seed gives a new account ID on each run.
async fn guarded_account(
    key_1: &AuthSecretKey,
    key_2: &AuthSecretKey,
    scheme: AuthSchemeId,
    proc_thresholds: Vec<(AccountProcedureRoot, u32)>,
) -> Account {
    let guardian_key = miden_guarded_client::guardian_key(url(GUARDIAN_URL), scheme).await.unwrap();
    let approver = |key: &AuthSecretKey| Approver::new(key.public_key().to_commitment(), scheme);
    let approvers = ApproverSet::new(vec![approver(key_1), approver(key_2)], 1).unwrap();
    let guardian = GuardianConfig::new(Approver::new(guardian_key, scheme));
    let auth = AuthGuardedMultisig::new(
        AuthGuardedMultisigConfig::new(approvers, guardian)
            .unwrap()
            .with_proc_thresholds(proc_thresholds)
            .unwrap(),
    )
    .unwrap();

    AccountBuilder::new(rand::random())
        .account_type(AccountType::Private)
        .with_component(auth)
        .with_component(BasicWallet)
        .build_with_schema_commitment()
        .unwrap()
}

/// Returns a builder for a reproducible request that consumes `note` as unauthenticated and pays
/// the fee in the native asset.
async fn consume_note_request(
    proposer: &GuardedClient<FilesystemKeyStore>,
    note: &Note,
) -> TransactionRequestBuilder {
    let bound_block = proposer.client().get_sync_height().await.unwrap();
    let auth_args = MultisigAuthArgs::new(bound_block, Word::from(rand::random::<[u32; 4]>()))
        .with_approval_expiration_delta(NonZeroU32::new(APPROVAL_EXPIRATION_DELTA).unwrap())
        .unwrap()
        .with_conversion_info(FeeConversionInfo::one_to_one(native_asset(note).faucet_id()));

    TransactionRequestBuilder::new()
        .explicit_input_notes([(InputNote::unauthenticated(note.clone()), None)])
        .auth_args(&auth_args)
        .block_numbers([bound_block])
}

// HELPERS
// ================================================================================================

/// Returns a client in `dir` that holds `key` for the account with `account_id`, and that tracks no
/// account.
async fn plain_client(
    dir: &Path,
    key: &AuthSecretKey,
    account_id: AccountId,
) -> Client<FilesystemKeyStore> {
    let store = SqliteStore::new(dir.join("store.sqlite3")).await.unwrap();
    let keystore = Arc::new(FilesystemKeyStore::new(dir.join("keystore")).unwrap());
    keystore.add_key(key, account_id).await.unwrap();

    ClientBuilder::new()
        .rpc(Arc::new(node_rpc()))
        .store(Arc::new(store))
        .authenticator(keystore)
        .build()
        .await
        .unwrap()
}

/// Returns a builder for a client in `dir` that signs with `key`, the cosigner key of the account.
async fn builder(
    dir: &Path,
    key: &AuthSecretKey,
    account_id: AccountId,
) -> GuardedClientBuilder<FilesystemKeyStore> {
    let store = SqliteStore::new(dir.join("store.sqlite3")).await.unwrap();
    let keystore = Arc::new(FilesystemKeyStore::new(dir.join("keystore")).unwrap());
    keystore.add_key(key, account_id).await.unwrap();

    GuardedClientBuilder::new()
        .rpc(Arc::new(node_rpc()))
        .store(Arc::new(store))
        .authenticator(keystore)
        .guardian(url(GUARDIAN_URL))
        .cosigner(key.public_key().to_commitment())
}

/// Asks the funding service of the test node for a P2ID note to `account_id`, and waits until the
/// note is on the chain.
///
/// The service answers before the node knows the note. Guardian does not submit again a transaction
/// that the node rejects, so a proposal must not consume a note that the node does not know yet.
async fn request_funds(account_id: AccountId) -> Note {
    let body = serde_json::json!({ "account_id": account_id.to_hex(), "amount": FUNDING_AMOUNT });
    let response: serde_json::Value = reqwest::Client::new()
        .post(format!("{}/request-funds", url(FUNDING_SERVICE_URL)))
        .json(&body)
        .send()
        .await
        .unwrap()
        .error_for_status()
        .unwrap()
        .json()
        .await
        .unwrap();

    let note_hex = response["note"].as_str().expect("the answer carries the note");
    let note = Note::read_from_bytes(&hex::decode(note_hex).unwrap()).unwrap();

    let rpc = node_rpc();
    let deadline = Instant::now() + FUNDING_NOTE_TIMEOUT;
    while rpc.get_notes_by_id(&[note.id()]).await.unwrap().is_empty() {
        assert!(Instant::now() < deadline, "the funding note is not on the chain");
        tokio::time::sleep(Duration::from_millis(500)).await;
    }

    note
}

fn node_rpc() -> GrpcClient {
    GrpcClient::new(&Endpoint::try_from(url(NODE_RPC_URL).as_str()).unwrap(), RPC_TIMEOUT_MS)
}

/// Returns the value of the environment variable `env`, or `default` if it is not set.
fn url((env, default): (&str, &str)) -> String {
    std::env::var(env)
        .ok()
        .filter(|url| !url.trim().is_empty())
        .unwrap_or(default.into())
}

fn native_asset(funding_note: &Note) -> FungibleAsset {
    funding_note
        .assets()
        .iter()
        .find_map(Asset::as_fungible)
        .expect("the funding note carries the native fee asset")
}
