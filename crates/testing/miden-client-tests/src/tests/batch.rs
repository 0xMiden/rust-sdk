use std::collections::BTreeSet;
use std::sync::Arc;

use miden_client::ClientError;
use miden_client::account::standards::auth::AuthSingleSig;
use miden_client::account::{AccountBuilderSchemaCommitmentExt, AccountType, Address};
use miden_client::assembly::CodeBuilder;
use miden_client::asset::{Asset, AssetAmount, FungibleAsset};
use miden_client::auth::{AuthSchemeId, AuthSecretKey};
use miden_client::keystore::Keystore;
use miden_client::note::{NoteType, NoteUpdates};
use miden_client::rpc::{AddTransactionError, GrpcError, NodeRpcClient, RpcEndpoint, RpcError};
use miden_client::store::{StoreError, TransactionFilter};
use miden_client::sync::NoteTagRecord;
use miden_client::testing::common::{MINT_AMOUNT, TRANSFER_AMOUNT, TestClient};
use miden_client::testing::mock::MockRpcApi;
use miden_client::transaction::{
    BatchBuilderError,
    BatchStoreUpdate,
    LocalTransactionProver,
    PaymentNoteDescription,
    TransactionRequestBuilder,
    TransactionStoreUpdate,
};
use miden_protocol::account::{
    AccountBuilder,
    AccountComponent,
    AccountComponentMetadata,
    AccountId,
    StorageMap,
    StorageMapKey,
    StorageSlot,
    StorageSlotName,
};
use miden_protocol::note::{Note, NoteId};
use miden_protocol::transaction::{ProvenTransaction, TransactionInputs};
use miden_protocol::{Felt, Word};
use miden_standards::account::auth::Approver;
use miden_standards::account::wallets::BasicWallet;
use miden_testing::{Auth, MockChainBuilder, MockTransaction, MockTransactionInput};
use rand::Rng;

use crate::tests::{create_test_client, mock_client_builder};

/// Exercises the mock `submit_proven_batch` path end-to-end: build a real `ProvenBatch` from a
/// proven transaction produced against a `MockChain`, submit it via `MockRpcApi`, and verify the
/// returned block number equals the chain tip. The mock does not read `proposed_batch` and only
/// records `transaction_inputs`, so an empty inputs vector is good enough to exercise the trait
/// wiring.
#[tokio::test]
async fn submit_proven_batch_returns_chain_tip() {
    let (_client, rpc_api) = Box::pin(create_test_client()).await;

    let account_id = rpc_api.first_account_id();

    // Execute and prove a trivial transaction against that account.
    let tx_context = rpc_api
        .mock_chain
        .read()
        .build_transaction(MockTransactionInput::AccountId(account_id))
        .build()
        .unwrap();
    let executed_tx = Box::pin(tx_context.execute()).await.unwrap();

    let proven_tx = LocalTransactionProver::default().prove_dummy(executed_tx).unwrap();

    // Wrap the proven transaction into a ProvenBatch using MockChain helpers. ProposedBatch is
    // Clone, so we clone it before consuming the original to produce the ProvenBatch.
    let (proven_batch, proposed_for_submit) = {
        let chain = rpc_api.mock_chain.read();
        let proposed_batch = chain.propose_transaction_batch(vec![proven_tx]).unwrap();
        let proposed_for_submit = proposed_batch.clone();
        let proven_batch = chain.prove_transaction_batch(proposed_batch).unwrap();
        (proven_batch, proposed_for_submit)
    };

    let expected_tip = rpc_api.get_chain_tip_block_num();
    let returned =
        Box::pin(rpc_api.submit_proven_batch(&proven_batch, &proposed_for_submit, vec![]))
            .await
            .unwrap();

    assert_eq!(returned, expected_tip);
}

/// Build a 2-tx batch on one local account through `Client::new_transaction_batch`, submit it and
/// verify the returned block number matches the mock chain's tip and both transactions land in the
/// local store.
#[tokio::test]
async fn batch_builder_submits_two_txs_on_one_account() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    let account_id = register_mock_chain_account(&mut client, &rpc_api).await;

    // Build two minimal no-op TransactionRequests for the same account. The mock account uses
    // IncrNonce auth which requires no signing key — a bare
    // TransactionRequestBuilder::new().build() is sufficient.
    let req1 = TransactionRequestBuilder::new().build().unwrap();
    let req2 = TransactionRequestBuilder::new().build().unwrap();

    let block_num = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client.push_to_batch(&mut batch, account_id, req1).await?;
        client.push_to_batch(&mut batch, account_id, req2).await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .expect("batch submit should succeed");

    let expected_tip = rpc_api.get_chain_tip_block_num();
    assert_eq!(block_num, expected_tip);

    // Assert both transactions are in the local store.
    let transactions = client
        .get_transactions(TransactionFilter::All)
        .await
        .expect("transactions fetched");
    assert!(
        transactions.len() >= 2,
        "expected >= 2 transactions in the store after submitting a 2-tx batch, got {}",
        transactions.len()
    );
}

/// Verifies that `Store::apply_transaction_batch` is atomic across the account tables AND the SMT
/// forest tables. If any transaction in the batch fails, no earlier transaction is persisted, and a
/// follow-up `Store::update_account` on the affected account still works.
#[tokio::test]
async fn apply_transaction_batch_rolls_back_on_mid_batch_failure() {
    // Build a fresh mock chain with two existing accounts.
    let mut chain_builder = MockChainBuilder::new();
    let account_a = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let account_b = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let a_id = account_a.id();
    let b_id = account_b.id();
    let mock_chain = chain_builder.build().unwrap();

    // Build a client backed by the mock chain.
    let rpc_api = MockRpcApi::new(mock_chain);
    let mut client = mock_client_builder(Arc::new(rpc_api.clone())).await.build().await.unwrap();

    // Register ONLY account A. Account B stays unknown to the client store, so applying its patch
    // fails with `AccountDataNotFound` and poisons the batch.
    client.add_account(&account_a, false).await.unwrap();

    // Execute a trivial transaction against A and another against B, both via the mock chain. Both
    // produce valid `ExecutedTransaction`s; the failure happens only at store-apply time. Build
    // each `TxContext` in its own statement so the mock-chain read guard is dropped before
    // `.execute().await` is reached (otherwise clippy flags await_holding_lock).
    let tx_ctx_a = rpc_api
        .mock_chain
        .read()
        .build_transaction(MockTransactionInput::AccountId(a_id))
        .build()
        .unwrap();
    let executed_a = Box::pin(tx_ctx_a.execute()).await.unwrap();

    let tx_ctx_b = rpc_api
        .mock_chain
        .read()
        .build_transaction(MockTransactionInput::AccountId(b_id))
        .build()
        .unwrap();
    let executed_b = Box::pin(tx_ctx_b.execute()).await.unwrap();

    let chain_tip = rpc_api.get_chain_tip_block_num();
    let batch_update = BatchStoreUpdate::new(
        vec![executed_a, executed_b],
        chain_tip,
        NoteUpdates::default(),
        vec![],
    );

    // Snapshot A's stored state pre-batch so we can assert it didn't move.
    let a_before = client.get_account(a_id).await.unwrap().expect("A was registered");
    let a_commitment_before = a_before.to_commitment();

    let store = client.test_store().clone();
    let result = store.apply_transaction_batch(batch_update).await;

    match result {
        Err(StoreError::AccountDataNotFound(id)) if id == b_id => {},
        other => panic!("expected StoreError::AccountDataNotFound({b_id:?}), got {other:?}"),
    }

    // Rollback check: neither transaction record is visible.
    let transactions = client.get_transactions(TransactionFilter::All).await.unwrap();
    assert!(
        transactions.is_empty(),
        "expected 0 transactions after atomic rollback, got {}",
        transactions.len()
    );

    // Rollback check: A's commitment is still at the pre-batch value (the final state of A was not
    // applied).
    let a_after = client.get_account(a_id).await.unwrap().expect("A still registered");
    assert_eq!(
        a_after.to_commitment(),
        a_commitment_before,
        "account A state must be unchanged after atomic rollback"
    );

    // Forest rollback check. The failed batch's transaction was rolled back, so the forest tables
    // must still match A's stored state; a full-state update reconciles against them and would fail
    // on leftover partial writes.
    store
        .update_account(&account_a)
        .await
        .expect("update_account on A must succeed after the failed batch was rolled back");
}

/// Verifies that `Store::apply_transaction` rejects an update whose new tags contain an account
/// note tag, and that the store applies no part of that update.
#[tokio::test]
async fn apply_transaction_rejects_account_note_tag() {
    let mut chain_builder = MockChainBuilder::new();
    let account = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let account_id = account.id();
    let mock_chain = chain_builder.build().unwrap();

    let rpc_api = MockRpcApi::new(mock_chain);
    let mut client = mock_client_builder(Arc::new(rpc_api.clone())).await.build().await.unwrap();
    client.add_account(&account, false).await.unwrap();

    let tx_context = rpc_api
        .mock_chain
        .read()
        .build_transaction(MockTransactionInput::AccountId(account_id))
        .build()
        .unwrap();
    let executed_tx = Box::pin(tx_context.execute()).await.unwrap();

    let account_tag = Address::new(account_id).to_note_tag();
    let update = TransactionStoreUpdate::new(
        executed_tx,
        rpc_api.get_chain_tip_block_num(),
        NoteUpdates::default(),
        vec![],
        vec![NoteTagRecord::with_account_source(account_tag, account_id)],
    );

    let commitment_before = client
        .get_account(account_id)
        .await
        .unwrap()
        .expect("account is tracked")
        .to_commitment();

    let store = client.test_store().clone();
    match store.apply_transaction(update).await {
        Err(StoreError::AccountNoteTagNotStorable(id)) if id == account_id => {},
        other => {
            panic!("expected StoreError::AccountNoteTagNotStorable({account_id}), got {other:?}")
        },
    }

    assert!(client.get_transactions(TransactionFilter::All).await.unwrap().is_empty());
    assert_eq!(
        client
            .get_account(account_id)
            .await
            .unwrap()
            .expect("account is tracked")
            .to_commitment(),
        commitment_before,
    );
    assert!(store.get_note_tags().await.unwrap().is_empty());
    assert_eq!(
        store.get_account_note_tags().await.unwrap(),
        vec![NoteTagRecord::with_account_source(account_tag, account_id)],
    );
}

/// `BatchBuilder::push` must execute each transaction against the in-batch (stacked) account state,
/// not the persisted pre-batch state — otherwise a transaction that depends on state created by a
/// prior push in the same batch fails even though the stacked state satisfies it.
///
/// Setup: A starts with `MINT_AMOUNT` (consumed, also puts A on-chain). A second mint note also
/// worth `MINT_AMOUNT` is left UNCONSUMED.
///
/// - Push 1 consumes the second note → in-batch balance becomes `2 * MINT_AMOUNT`.
/// - Push 2 sends `MINT_AMOUNT + 1` to B → invalid against pre-batch (`MINT_AMOUNT`) but valid
///   against in-batch (`2 * MINT_AMOUNT`).
#[tokio::test]
async fn batch_builder_push_succeeds_when_balance_depends_on_prior_push() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let to_account_id = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Pre-batch: give A `MINT_AMOUNT` (also gets A on-chain so its first batch-tx delta is partial,
    // not full-state).
    client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Mint a second note worth `MINT_AMOUNT` for A — left UNCONSUMED, so push 1 can claim it.
    let (_mint_tx_id, second_note) = client
        .mint_note(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Push 1 consumes the second note → in-batch balance = 2 * MINT_AMOUNT.
    let push1 = TransactionRequestBuilder::new().build_consume_notes(vec![second_note]).unwrap();

    // Push 2 sends MINT_AMOUNT + 1 → exceeds pre-batch balance (MINT_AMOUNT) but valid against
    // in-batch balance (2 * MINT_AMOUNT).
    let oversend = FungibleAsset::new(faucet_account_id, MINT_AMOUNT + 1).unwrap();
    let push2 = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(
                vec![Asset::from(oversend)],
                from_account_id,
                to_account_id,
            ),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    let block_num = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client.push_to_batch(&mut batch, from_account_id, push1).await?;
        client.push_to_batch(&mut batch, from_account_id, push2).await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .expect("submit should succeed because execution uses in-batch state");

    assert!(block_num.as_u32() > 0);
}

/// MASM component code with a single account procedure that bumps the value stored under
/// `{map_key}` in the `{slot_name}` map slot. Parameterized so two independent components (each
/// owning its own map slot) can be installed on the same account.
const BATCH_BUMP_MAP_CODE: &str = r#"
    use miden::core::word

    const MAP_SLOT = word("{slot_name}")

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
    end"#;

const BATCH_MAP_MODULE: &str = "miden::testing::batch_bump";
const BATCH_MAP_SLOT: &str = "miden::testing::batch_bump::map";
const BATCH_MAP_KEY: [Felt; 4] = [
    Felt::new_unchecked(7),
    Felt::new_unchecked(7),
    Felt::new_unchecked(7),
    Felt::new_unchecked(7),
];

/// Renders [`BATCH_BUMP_MAP_CODE`] for the test's map slot and key.
fn batch_bump_map_code() -> String {
    BATCH_BUMP_MAP_CODE
        .replace("{slot_name}", BATCH_MAP_SLOT)
        .replace("{map_key}", &Word::from(BATCH_MAP_KEY).to_hex())
}

/// Builds a component owning [`BATCH_MAP_SLOT`] (a map seeded with [`BATCH_MAP_KEY`]) and a
/// `bump_map_item` procedure operating on it.
fn batch_bump_map_component() -> AccountComponent {
    let mut storage_map = StorageMap::new();
    storage_map
        .insert(
            StorageMapKey::new(BATCH_MAP_KEY.into()),
            [Felt::from(0u32), Felt::from(0u32), Felt::from(0u32), Felt::from(1u32)].into(),
        )
        .unwrap();

    let component_code = CodeBuilder::default()
        .compile_component_code(BATCH_MAP_MODULE, batch_bump_map_code())
        .unwrap();
    let map_slot =
        StorageSlot::with_map(StorageSlotName::new(BATCH_MAP_SLOT).unwrap(), storage_map);

    AccountComponent::new(
        component_code,
        vec![map_slot],
        AccountComponentMetadata::new(BATCH_MAP_MODULE),
    )
    .unwrap()
}

/// Builds a transaction request whose script calls the component's `bump_map_item` procedure.
fn batch_bump_map_request() -> TransactionRequestBuilder {
    let proc_module = BATCH_MAP_MODULE.rsplit("::").next().unwrap();
    let script_module = format!("external_contract::{proc_module}");
    let tx_script = CodeBuilder::new()
        .with_linked_module(script_module.as_str(), batch_bump_map_code())
        .unwrap()
        .compile_tx_script(format!(
            "use {script_module}
            @transaction_script
            pub proc main
                call.{proc_module}::bump_map_item
            end"
        ))
        .unwrap();

    TransactionRequestBuilder::new().custom_script(tx_script)
}

/// Every in-batch witness is built by anchoring the key with its committed-state proof and
/// replaying the batch's accumulated writes. This covers both cases that has to handle, for the
/// vault and for a storage map:
///
/// - Push 1 consumes a note → writes only the consumed faucet's vault key.
/// - Push 2 sends the held asset → that faucet's vault key was never written in-batch, yet the
///   vault is already ahead of its committed root, so the witness needs the committed proof
///   replayed with push 1's write.
/// - Push 3 bumps the map → the map is still at its committed root.
/// - Push 4 bumps the same key again → now the key is one the batch has already written, and it
///   must be opened at a root that differs from the committed one.
#[allow(clippy::too_many_lines)]
#[tokio::test]
async fn batch_builder_serves_witnesses_for_state_untouched_by_prior_push() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    // The executing account: a wallet that also owns a storage map.
    let map_component = batch_bump_map_component();

    let key_pair = AuthSecretKey::new_falcon512_eidos();
    let pub_key = key_pair.public_key();

    let mut init_seed = [0u8; 32];
    client.rng().fill_bytes(&mut init_seed);

    let from_account = AccountBuilder::new(init_seed)
        .account_type(AccountType::Private)
        .with_component(AuthSingleSig::new(Approver::new(
            pub_key.to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        )))
        .with_component(BasicWallet)
        .with_component(map_component)
        .build_with_schema_commitment()
        .unwrap();
    let from_id = from_account.id();

    client.keystore().add_key(&key_pair, from_id).await.unwrap();
    client.add_account(&from_account, false).await.unwrap();

    let to_account = client.insert_wallet(AccountType::Private).await.unwrap();
    let to_id = to_account.id();

    let consumed_faucet = client.insert_faucet(AccountType::Private).await.unwrap();
    let consumed_faucet_id = consumed_faucet.id();

    // A second, independent faucet whose balance `from` holds but never touches in push 1.
    let held_faucet = client.insert_faucet(AccountType::Private).await.unwrap();
    let held_faucet_id = held_faucet.id();
    client.sync_state().await.unwrap();

    // Give `from` a committed balance of the held faucet (this also puts it on-chain with nonce >
    // 0, so batch pushes run against committed partial state instead of the full-state new-account
    // path). The balance is part of the committed vault but is NOT touched by the first in-batch
    // transaction.
    client
        .mint_and_consume(from_id, held_faucet_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Mint a note from the consumed faucet for `from`, left UNCONSUMED so push 1 can claim it.
    let (_mint_tx_id, consumed_note) =
        client.mint_note(from_id, consumed_faucet_id, NoteType::Private).await.unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Push 1 consumes the note → touches only the consumed faucet's vault key.
    let push1 = TransactionRequestBuilder::new()
        .build_consume_notes(vec![consumed_note])
        .unwrap();

    // Push 2 sends the held asset to `to` → writes a vault key no earlier push wrote, on a vault
    // push 1 already changed.
    let held_asset = FungibleAsset::new(held_faucet_id, TRANSFER_AMOUNT).unwrap();
    let push2 = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(held_asset)], from_id, to_id),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();

    // Pushes 3 and 4 exercise the storage-map paths (see the doc comment).
    let push3 = batch_bump_map_request().build().unwrap();
    let push4 = batch_bump_map_request().build().unwrap();

    let block_num = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client.push_to_batch(&mut batch, from_id, push1).await?;
        client.push_to_batch(&mut batch, from_id, push2).await?;
        client.push_to_batch(&mut batch, from_id, push3).await?;
        client.push_to_batch(&mut batch, from_id, push4).await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .expect("submit should succeed: in-batch vault and map witnesses are served from the store");

    assert!(block_num.as_u32() > 0);
}

/// Verify that submitting an empty batch (no pushes) returns `BatchBuilderError::Empty`.
#[tokio::test]
async fn batch_builder_empty_submit_returns_empty_error() {
    let (mut client, _rpc_api) = Box::pin(create_test_client()).await;

    let batch = client.new_transaction_batch();
    assert_eq!(batch.len(), 0);
    assert!(batch.is_empty());

    let result = client.submit_transaction_batch(batch).await;

    // Verify we got the Empty error variant specifically.
    match result {
        Err(ClientError::BatchBuilder(BatchBuilderError::Empty)) => {},
        other => panic!("expected BatchBuilderError::Empty, got {other:?}"),
    }
}

/// Verify that pushing two transactions that consume the same input note in one batch fails the
/// second push with `BatchBuilderError::DuplicateInputNote(note_id)`, and that the rejected push
/// leaves the batch intact so it still submits the transaction pushed before it.
#[tokio::test]
async fn batch_builder_push_rejects_duplicate_input_note() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, _second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let from_account_id = first_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Get the account on-chain so its first batch-tx delta is partial, not full-state.
    client
        .mint_and_consume(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Mint a single note for `from_account` — left UNCONSUMED.
    let (_mint_tx_id, note) = client
        .mint_note(from_account_id, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let note_id = note.id();

    // Two requests that both reference the SAME note as their input.
    let req1 = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    let req2 = TransactionRequestBuilder::new().build_consume_notes(vec![note]).unwrap();

    // First push must succeed; second must fail with DuplicateInputNote(note_id).
    let mut batch = client.new_transaction_batch();
    client
        .push_to_batch(&mut batch, from_account_id, req1)
        .await
        .expect("first push should succeed");

    let result = client.push_to_batch(&mut batch, from_account_id, req2).await;
    match result {
        Err(ClientError::BatchBuilder(BatchBuilderError::DuplicateInputNote(id))) => {
            assert_eq!(id, note_id, "DuplicateInputNote should carry the duplicated note id");
        },
        Err(other) => {
            panic!("expected BatchBuilderError::DuplicateInputNote({note_id}), got {other:?}")
        },
        Ok(()) => {
            panic!("expected BatchBuilderError::DuplicateInputNote({note_id}), got Ok(_)")
        },
    }

    // The rejected push must leave the batch exactly as it was, so the transaction pushed before it
    // is still there and the batch still submits.
    assert_eq!(batch.len(), 1, "a rejected push must not drop the accumulated transaction");
    let block_num = client
        .submit_transaction_batch(batch)
        .await
        .expect("batch must submit after a rejected push");
    assert!(block_num.as_u32() > 0);
}

/// Build a 2-account batch (1 tx per account, both pushing trivial no-op `TransactionRequests`) and
/// verify both transactions reach the local store and the returned block number matches the mock
/// chain's tip.
#[tokio::test]
async fn batch_builder_submits_txs_across_multiple_accounts() {
    // Build a fresh mock chain with two existing IncrNonce accounts so we can execute a trivial
    // transaction against each without needing signing keys.
    let mut chain_builder = MockChainBuilder::new();
    let account_a = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let account_b = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let account_id_a = account_a.id();
    let account_id_b = account_b.id();
    let mock_chain = chain_builder.build().unwrap();

    let rpc_api = MockRpcApi::new(mock_chain);
    let mut client = mock_client_builder(Arc::new(rpc_api.clone())).await.build().await.unwrap();

    // Register both accounts with the client.
    client.add_account(&account_a, false).await.unwrap();
    client.add_account(&account_b, false).await.unwrap();

    client.sync_state().await.unwrap();

    let req_a = TransactionRequestBuilder::new().build().unwrap();
    let req_b = TransactionRequestBuilder::new().build().unwrap();

    let block_num = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client.push_to_batch(&mut batch, account_id_a, req_a).await?;
        client.push_to_batch(&mut batch, account_id_b, req_b).await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .expect("multi-account batch submit should succeed");

    let expected_tip = rpc_api.get_chain_tip_block_num();
    assert_eq!(block_num, expected_tip);

    let transactions = client
        .get_transactions(TransactionFilter::All)
        .await
        .expect("transactions fetched");
    assert!(
        transactions.len() >= 2,
        "expected >= 2 transactions in the store after a 2-account batch, got {}",
        transactions.len()
    );

    let touched: BTreeSet<_> = transactions.iter().map(|tx| tx.details.account_id).collect();
    assert!(touched.contains(&account_id_a), "tx for account A not recorded");
    assert!(touched.contains(&account_id_b), "tx for account B not recorded");
}

/// Verify that pushing a transaction for an account that's not tracked by the client's store fails
/// with `ClientError::AccountDataNotFound`.
#[tokio::test]
async fn batch_builder_push_for_unknown_account_returns_error() {
    let (client, rpc_api) = Box::pin(create_test_client()).await;

    // An account that EXISTS on the mock chain but is NOT registered with the client store (we
    // never call `client.add_account` for it).
    let account_id = rpc_api.first_account_id();

    // Build a no-op request; we never get to submission — the push itself must fail.
    let req = TransactionRequestBuilder::new().build().unwrap();

    let mut batch = client.new_transaction_batch();
    match client.push_to_batch(&mut batch, account_id, req).await {
        Err(ClientError::AccountDataNotFound(id)) => {
            assert_eq!(id, account_id, "AccountDataNotFound should carry the requested id");
        },
        Err(other) => {
            panic!("expected ClientError::AccountDataNotFound({account_id}), got {other:?}")
        },
        Ok(_) => {
            panic!("expected ClientError::AccountDataNotFound({account_id}), got Ok(_)")
        },
    }
}

/// A tx in the batch can consume a note produced by an earlier tx in the same batch when each tx
/// targets a different account. The expected output note is extracted from the producer's
/// `TransactionRequest::expected_output_own_notes` before pushing.
#[tokio::test]
async fn batch_builder_cross_account_note_flow() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let account_id_a = first_regular_account.id();
    let account_id_b = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Pre-batch: get both A and B on-chain (each with MINT_AMOUNT) so their first batch-tx deltas
    // are partial, not full-state — the batch apply path requires partial deltas.
    client
        .mint_and_consume(account_id_a, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();
    client
        .mint_and_consume(account_id_b, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // tx1 (account A): send MINT_AMOUNT to B via P2ID. Pre-extract the note we expect to create so
    // tx2 can consume it.
    let asset = FungibleAsset::new(faucet_account_id, MINT_AMOUNT).unwrap();
    let req_send = TransactionRequestBuilder::new()
        .build_pay_to_id(
            PaymentNoteDescription::new(vec![Asset::from(asset)], account_id_a, account_id_b),
            NoteType::Private,
            client.rng(),
        )
        .unwrap();
    let in_batch_note = req_send
        .expected_output_own_notes()
        .pop()
        .expect("pay_to_id should produce exactly one note");

    // tx2 (account B): consume the just-created note.
    let req_consume = TransactionRequestBuilder::new()
        .build_consume_notes(vec![in_batch_note])
        .unwrap();

    let block_num = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client.push_to_batch(&mut batch, account_id_a, req_send).await?;
        client.push_to_batch(&mut batch, account_id_b, req_consume).await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .expect("cross-account in-batch note flow should succeed");

    assert!(block_num.as_u32() > 0, "expected a positive block number");

    let transactions = client
        .get_transactions(TransactionFilter::All)
        .await
        .expect("transactions fetched");
    let touched: BTreeSet<_> = transactions.iter().map(|tx| tx.details.account_id).collect();
    assert!(touched.contains(&account_id_a), "send tx not recorded");
    assert!(touched.contains(&account_id_b), "consume tx not recorded");

    // After the batch: A sent its MINT_AMOUNT → 0. B started with MINT_AMOUNT (pre-batch mint
    // above) and received another MINT_AMOUNT from A → 2 * MINT_AMOUNT.
    let a_balance = client
        .account_reader(account_id_a)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    let b_balance = client
        .account_reader(account_id_b)
        .get_balance(faucet_account_id)
        .await
        .unwrap();
    assert_eq!(a_balance, AssetAmount::ZERO, "A should have sent all its balance");
    assert_eq!(
        b_balance,
        AssetAmount::new(2 * MINT_AMOUNT).unwrap(),
        "B should hold its prior MINT_AMOUNT + A's transfer"
    );
}

/// Registers the mock chain's first account with `client`, syncing so the store reflects the
/// on-chain state, and returns its id so a batch can be pushed against it. The account uses
/// `IncrNonce` auth, so no signing key is needed.
async fn register_mock_chain_account(client: &mut TestClient, rpc_api: &MockRpcApi) -> AccountId {
    let account_id = rpc_api.first_account_id();

    // The chain keeps only the procedure roots of the account code. The node returns the code with
    // the procedure bodies.
    client.sync_state().await.unwrap();
    client.import_account_by_id(account_id).await.unwrap();

    account_id
}

/// A batch submission that comes back without a definite outcome must hand the caller a payload
/// that submits again as-is, with nothing recorded locally in between.
#[tokio::test]
async fn indeterminate_batch_submission_is_retryable_with_the_attached_payload() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;
    let account_id = register_mock_chain_account(&mut client, &rpc_api).await;

    // The connection breaks while the response is in flight, so the node may or may not have taken
    // the batch.
    rpc_api.fail_next_call(
        RpcEndpoint::SubmitProvenBatch,
        RpcError::RequestError {
            endpoint: RpcEndpoint::SubmitProvenBatch,
            error_kind: GrpcError::Unknown("transport error".into()),
            endpoint_error: None,
            source: None,
        },
    );

    let err = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client
            .push_to_batch(
                &mut batch,
                account_id,
                TransactionRequestBuilder::new().build().unwrap(),
            )
            .await?;
        client
            .push_to_batch(
                &mut batch,
                account_id,
                TransactionRequestBuilder::new().build().unwrap(),
            )
            .await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .unwrap_err();

    let ClientError::BatchBuilder(BatchBuilderError::BatchSubmissionOutcomeUnknown {
        submission,
        ..
    }) = err
    else {
        panic!("expected BatchSubmissionOutcomeUnknown, got: {err:?}");
    };

    // The payload describes the whole batch, not just one of its transactions.
    assert_eq!(submission.transaction_count(), 2);
    let ids: BTreeSet<_> = submission.transaction_ids().collect();
    assert_eq!(ids.len(), 2, "the payload must expose one distinct id per transaction");

    // Nothing was recorded, so the payload is all the caller has left to work with.
    assert!(client.get_transactions(TransactionFilter::All).await.unwrap().is_empty());

    Box::pin(client.retry_proven_batch(&submission))
        .await
        .expect("the attached payload must be enough to submit again");

    // A retry the node accepted records the batch, so the ids the payload handed over are the ones
    // now in the store. Nothing else can write them: they have no record until this point.
    let recorded: BTreeSet<_> = client
        .get_transactions(TransactionFilter::All)
        .await
        .unwrap()
        .iter()
        .map(|tx| tx.id)
        .collect();
    assert_eq!(recorded, ids, "the retry must record exactly the payload's transactions");

    // The retry seals again rather than resending the ciphertext the first attempt sent, which is
    // what lets it survive a rotation of the validator set's encryption key.
    // `seal_transaction_inputs` draws a fresh ephemeral key per call, so the same inputs seal to
    // different bytes.
    let attempts = rpc_api.submitted_batch_sealed_inputs();
    assert_eq!(attempts.len(), 2, "the mock must have seen the lost attempt and the retry");
    assert_eq!(attempts[0].len(), 2, "one sealed entry per transaction in the batch");
    assert_eq!(attempts[1].len(), attempts[0].len());
    for (lost, retry) in attempts[0].iter().zip(attempts[1].iter()) {
        assert_eq!(lost.key_id(), retry.key_id(), "both attempts seal against the same key");
        assert_ne!(
            lost.ciphertext(),
            retry.ciphertext(),
            "the retry must seal again instead of reusing the first attempt's ciphertext"
        );
    }
}

/// A deliberate rejection stays a plain `ClientError::RpcError` instead of promoting to
/// `BatchSubmissionOutcomeUnknown`. A stale key rejection also evicts the cached encryption key.
#[tokio::test]
async fn deliberately_rejected_batch_submission_stays_an_rpc_error() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;
    let account_id = register_mock_chain_account(&mut client, &rpc_api).await;

    rpc_api.fail_next_call(
        RpcEndpoint::SubmitProvenBatch,
        RpcError::RequestError {
            endpoint: RpcEndpoint::SubmitProvenBatch,
            error_kind: GrpcError::FailedPrecondition,
            endpoint_error: Some(AddTransactionError::EncryptionKeyUnavailable.into()),
            source: None,
        },
    );

    let err = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client
            .push_to_batch(
                &mut batch,
                account_id,
                TransactionRequestBuilder::new().build().unwrap(),
            )
            .await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .unwrap_err();

    match err {
        ClientError::RpcError(RpcError::RequestError {
            error_kind: GrpcError::FailedPrecondition,
            ..
        }) => {},
        other => panic!("expected ClientError::RpcError(FailedPrecondition), got: {other:?}"),
    }

    // A stale key rejection from a submit endpoint evicts the cached encryption key.
    assert!(
        client.test_store().get_transaction_encryption_key().await.unwrap().is_none(),
        "a rejected submission must evict the stale encryption key"
    );
}

/// The duplicate-input-note check is global to the batch: a note consumed by `tx_a` (account A)
/// cannot also appear as an input to `tx_b` (account B). Second push fails with
/// `DuplicateInputNote(note_id)`.
#[tokio::test]
async fn batch_builder_dedup_rejects_duplicate_input_note_across_accounts() {
    let (mut client, rpc_api) = Box::pin(create_test_client()).await;

    let (first_regular_account, second_regular_account, faucet_account_header) =
        client.setup_two_wallets_and_faucet(AccountType::Private).await.unwrap();

    let account_id_a = first_regular_account.id();
    let account_id_b = second_regular_account.id();
    let faucet_account_id = faucet_account_header.id();

    // Get account A on-chain so its first batch-tx delta is partial, not full-state.
    client
        .mint_and_consume(account_id_a, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    // Mint a single shared note (created with A's recipient, but we'll try to feed the same note to
    // both pushes).
    let (_mint_tx_id, note) = client
        .mint_note(account_id_a, faucet_account_id, NoteType::Private)
        .await
        .unwrap();
    rpc_api.prove_block();
    client.sync_state().await.unwrap();

    let note_id = note.id();

    let req_a = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    let req_b = TransactionRequestBuilder::new().build_consume_notes(vec![note]).unwrap();

    let result = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client.push_to_batch(&mut batch, account_id_a, req_a).await?;
        client.push_to_batch(&mut batch, account_id_b, req_b).await?;
        Ok(())
    })
    .await;

    match result {
        Err(ClientError::BatchBuilder(BatchBuilderError::DuplicateInputNote(id))) => {
            assert_eq!(id, note_id, "DuplicateInputNote should carry the duplicated note id");
        },
        Err(other) => {
            panic!("expected BatchBuilderError::DuplicateInputNote({note_id}), got {other:?}")
        },
        Ok(_) => {
            panic!("expected BatchBuilderError::DuplicateInputNote({note_id}), got Ok(_)")
        },
    }
}

/// Builds a client on a mock chain with two `IncrNonce` accounts and one P2ANY note. The client
/// tracks only the first account. The second account belongs to another party.
async fn setup_client_with_untracked_account()
-> (TestClient, MockRpcApi, AccountId, AccountId, Note) {
    let mut chain_builder = MockChainBuilder::new();
    let local_account = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let other_account = chain_builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
    let note = chain_builder.add_p2any_note(other_account.id(), NoteType::Public, []).unwrap();
    let rpc_api = MockRpcApi::new(chain_builder.build().unwrap());

    let mut client = mock_client_builder(Arc::new(rpc_api.clone())).await.build().await.unwrap();

    client.add_account(&local_account, false).await.unwrap();
    client.sync_state().await.unwrap();

    (TestClient::from(client), rpc_api, local_account.id(), other_account.id(), note)
}

fn mock_transaction(
    rpc_api: &MockRpcApi,
    account_id: AccountId,
    notes: impl IntoIterator<Item = NoteId>,
) -> MockTransaction {
    rpc_api
        .mock_chain
        .read()
        .build_transaction(MockTransactionInput::AccountId(account_id))
        .authenticated_input_notes(notes)
        .build()
        .unwrap()
}

/// Keep the inputs for the batch because the prover consumes the transaction.
async fn prove_on_mock_chain(
    rpc_api: &MockRpcApi,
    account_id: AccountId,
    notes: impl IntoIterator<Item = NoteId>,
) -> (ProvenTransaction, TransactionInputs) {
    let tx = mock_transaction(rpc_api, account_id, notes);
    let provable = Box::pin(tx.execute_provable()).await.unwrap();
    let inputs = provable.executed_transaction().tx_inputs().clone();
    let proven = LocalTransactionProver::default().prove(provable).unwrap();
    (proven, inputs)
}

async fn prove_dummy_on_mock_chain(
    rpc_api: &MockRpcApi,
    account_id: AccountId,
    notes: impl IntoIterator<Item = NoteId>,
) -> (ProvenTransaction, TransactionInputs) {
    let tx = mock_transaction(rpc_api, account_id, notes);
    let executed = Box::pin(tx.execute()).await.unwrap();
    let inputs = executed.tx_inputs().clone();
    let proven = LocalTransactionProver::default().prove_dummy(executed).unwrap();
    (proven, inputs)
}

/// A batch submits a transaction that another party proved for an account that the client does not
/// track, next to a transaction of the client. The client syncs after the pushes, so the batch
/// references a later block than both transactions. Only the transaction of the client is recorded
/// locally, and the block commits both.
#[tokio::test]
async fn batch_builder_submits_proven_transaction_of_untracked_account() {
    let (mut client, rpc_api, local_id, other_id, _note) =
        Box::pin(setup_client_with_untracked_account()).await;

    let (proven, inputs) = prove_on_mock_chain(&rpc_api, other_id, []).await;
    let other_commitment =
        rpc_api.mock_chain.read().committed_account(other_id).unwrap().to_commitment();

    let block_num = Box::pin(async {
        let mut batch = client.new_transaction_batch();
        client
            .push_to_batch(&mut batch, local_id, TransactionRequestBuilder::new().build().unwrap())
            .await?;
        client.push_proven_transaction(&mut batch, proven, inputs).await?;
        assert_eq!(batch.len(), 2);

        rpc_api.prove_block();
        client.sync_state().await?;
        client.submit_transaction_batch(batch).await
    })
    .await
    .expect("a batch with a transaction of another party must submit");
    assert_eq!(block_num, rpc_api.get_chain_tip_block_num());

    let attempts = rpc_api.submitted_batch_sealed_inputs();
    assert_eq!(attempts.len(), 1);
    assert_eq!(
        attempts[0].len(),
        2,
        "the transaction of the other party needs sealed inputs too"
    );

    let recorded = client.get_transactions(TransactionFilter::All).await.unwrap();
    assert_eq!(recorded.len(), 1, "only the transaction of the client is recorded");
    assert_eq!(recorded[0].details.account_id, local_id);
    assert!(client.get_account(other_id).await.unwrap().is_none());

    rpc_api.prove_block();
    assert_ne!(
        rpc_api.mock_chain.read().committed_account(other_id).unwrap().to_commitment(),
        other_commitment,
        "the block must commit the transaction of the other party"
    );
}

/// A transaction that another party proved cannot consume a note that a transaction of the client
/// already consumes in the batch. The check runs before the proof check, so a dummy proof is
/// enough.
#[tokio::test]
async fn batch_builder_rejects_proven_transaction_with_consumed_nullifier() {
    let (client, rpc_api, local_id, other_id, note) =
        Box::pin(setup_client_with_untracked_account()).await;

    let mut batch = client.new_transaction_batch();
    let request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    Box::pin(client.push_to_batch(&mut batch, local_id, request)).await.unwrap();

    let (proven, inputs) = prove_dummy_on_mock_chain(&rpc_api, other_id, [note.id()]).await;
    match client.push_proven_transaction(&mut batch, proven, inputs).await {
        Err(ClientError::BatchBuilder(BatchBuilderError::DuplicateNullifier(nullifier))) => {
            assert_eq!(nullifier, note.nullifier());
        },
        other => panic!("expected DuplicateNullifier, got {other:?}"),
    }
    assert_eq!(batch.len(), 1);
}

/// A transaction of the client cannot consume a note that a transaction proven by another party
/// already consumes in the batch.
#[tokio::test]
async fn batch_builder_rejects_local_transaction_with_note_consumed_by_proven_transaction() {
    let (client, rpc_api, local_id, other_id, note) =
        Box::pin(setup_client_with_untracked_account()).await;

    let (proven, inputs) = prove_on_mock_chain(&rpc_api, other_id, [note.id()]).await;
    let mut batch = client.new_transaction_batch();
    client.push_proven_transaction(&mut batch, proven, inputs).await.unwrap();

    let request = TransactionRequestBuilder::new()
        .build_consume_notes(vec![note.clone()])
        .unwrap();
    match Box::pin(client.push_to_batch(&mut batch, local_id, request)).await {
        Err(ClientError::BatchBuilder(BatchBuilderError::DuplicateInputNote(note_id))) => {
            assert_eq!(note_id, note.id());
        },
        other => panic!("expected DuplicateInputNote, got {other:?}"),
    }
    assert_eq!(batch.len(), 1);
}

/// A transaction that another party proved cannot be pushed for an account that the client tracks.
#[tokio::test]
async fn batch_builder_rejects_proven_transaction_of_tracked_account() {
    let (client, rpc_api, local_id, _other_id, _note) =
        Box::pin(setup_client_with_untracked_account()).await;

    let (proven, inputs) = prove_on_mock_chain(&rpc_api, local_id, []).await;
    let mut batch = client.new_transaction_batch();
    match client.push_proven_transaction(&mut batch, proven, inputs).await {
        Err(ClientError::BatchBuilder(BatchBuilderError::ProvenTransactionOfTrackedAccount(
            id,
        ))) => {
            assert_eq!(id, local_id);
        },
        other => panic!("expected ProvenTransactionOfTrackedAccount, got {other:?}"),
    }
    assert!(batch.is_empty());
}

/// A transaction whose proof does not verify is rejected at the push.
#[tokio::test]
async fn batch_builder_rejects_proven_transaction_with_invalid_proof() {
    let (client, rpc_api, _local_id, other_id, _note) =
        Box::pin(setup_client_with_untracked_account()).await;

    let (proven, inputs) = prove_dummy_on_mock_chain(&rpc_api, other_id, []).await;
    let tx_id = proven.id();

    let mut batch = client.new_transaction_batch();
    match client.push_proven_transaction(&mut batch, proven, inputs).await {
        Err(ClientError::BatchBuilder(BatchBuilderError::InvalidTransactionProof {
            tx_id: id,
            ..
        })) => assert_eq!(id, tx_id),
        other => panic!("expected InvalidTransactionProof({tx_id}), got {other:?}"),
    }
    assert!(batch.is_empty());
}

/// A transaction that references a block above the sync height of the client fails the submission.
#[tokio::test]
async fn batch_builder_rejects_transaction_ahead_of_sync_height() {
    let (mut client, rpc_api, _local_id, other_id, _note) =
        Box::pin(setup_client_with_untracked_account()).await;

    // The chain moves on without a client sync, and the other party references the new tip.
    rpc_api.prove_block();
    let (proven, inputs) = prove_on_mock_chain(&rpc_api, other_id, []).await;
    let ref_block = proven.ref_block_num();

    let mut batch = client.new_transaction_batch();
    client.push_proven_transaction(&mut batch, proven, inputs).await.unwrap();
    match Box::pin(client.submit_transaction_batch(batch)).await {
        Err(ClientError::StoreError(StoreError::BlockHeaderNotFound(block_num))) => {
            assert_eq!(block_num, ref_block);
        },
        other => panic!("expected BlockHeaderNotFound({ref_block}), got {other:?}"),
    }
}
