use alloc::vec::Vec;

use miden_protocol::account::delta::AssetDeltaOperation;
use miden_protocol::account::{
    Account,
    AccountHeader,
    AccountPatch,
    AccountStoragePatch,
    AccountVaultPatch,
    StorageMapKey,
    StorageMapPatch,
    StorageMapPatchEntries,
    StorageSlotPatch,
};
use miden_protocol::block::BlockNumber;
use miden_protocol::errors::AccountError;
use miden_protocol::transaction::{InputNote, InputNotes, RawOutputNotes, TransactionSummary};
use miden_protocol::{Felt, Word, ZERO};
use miden_standards::account::auth::AuthGuardedMultisig;
use miden_standards::account::interface::{
    AccountComponentInterface,
    AccountComponentInterfaceExt,
};

use super::TransactionRecord;
use crate::note::NoteUpdateTracker;
use crate::sync::NoteTagRecord;

/// The value that the multisig auth procedure stores for an executed transaction.
const EXECUTED_FLAG: Word = Word::new([Felt::ONE, ZERO, ZERO, ZERO]);

/// The index of the approval expiration block in the user params of a multisig summary.
const APPROVAL_EXPIRATION_USER_PARAM: usize = 0;

// PENDING TRANSACTION
// ================================================================================================

/// A transaction that another party executes from a signed summary.
pub(super) struct PendingTransaction {
    pub(super) account_patch: AccountPatch,
    pub(super) input_notes: InputNotes<InputNote>,
    pub(super) output_notes: RawOutputNotes,
    pub(super) block_num: BlockNumber,
    pub(super) expiration_block_num: BlockNumber,
}

impl PendingTransaction {
    /// Builds the transaction of a guarded multisig `summary` signed against `account`.
    ///
    /// The transaction expires at the latest at the approval expiration block, which the summary
    /// must set.
    pub(super) fn from_summary(
        account: &Account,
        summary: &TransactionSummary,
    ) -> Result<Self, AccountError> {
        let delta = summary.account_delta();
        if delta.id() != account.id() {
            return Err(AccountError::other("the summary is for another account"));
        }
        if !is_guarded_multisig(account) {
            return Err(AccountError::other(
                "pending transactions are only supported for guarded multisig accounts",
            ));
        }

        let mut storage = delta.storage().clone();
        storage.merge(replay_protection(summary)).map_err(not_applicable)?;
        let account_patch = AccountPatch::new(
            account.id(),
            storage,
            vault_patch(account, summary)?,
            delta.code().clone(),
            Some(account.nonce() + delta.nonce_delta()),
        )
        .map_err(not_applicable)?;

        Ok(Self {
            account_patch,
            input_notes: summary.input_notes().clone(),
            output_notes: summary.output_notes().clone(),
            block_num: summary.block_number(),
            expiration_block_num: approval_expiration(summary)?,
        })
    }
}

fn is_guarded_multisig(account: &Account) -> bool {
    let interface = account.code().interface(account.id());
    let procedures: Vec<_> = interface.procedures().iter().copied().collect();
    AccountComponentInterface::from_procedures(&procedures)
        .contains(&AccountComponentInterface::AuthGuardedMultisig)
}

/// Returns the new values of the vault entries that `summary` changes. The delta records the assets
/// that the transaction adds and removes, and a patch records the resulting entries.
fn vault_patch(
    account: &Account,
    summary: &TransactionSummary,
) -> Result<AccountVaultPatch, AccountError> {
    let changes = summary.account_delta().vault();
    let mut vault = account.vault().clone();
    for change in changes.iter() {
        match change.delta_op() {
            AssetDeltaOperation::Add => vault.add_asset(change.asset()).map(drop),
            AssetDeltaOperation::Remove => vault.remove_asset(change.asset()).map(drop),
        }
        .map_err(not_applicable)?;
    }

    let mut patch = AccountVaultPatch::default();
    for change in changes.iter() {
        match vault.get(change.asset_id()) {
            Some(asset) => patch.insert_asset(asset),
            None => patch.remove_asset(change.asset_id()),
        }
    }
    Ok(patch)
}

/// Returns the storage change that marks the transaction of `summary` as executed, which the auth
/// procedure makes after it computes the summary.
fn replay_protection(summary: &TransactionSummary) -> AccountStoragePatch {
    let mut entries = StorageMapPatchEntries::new();
    entries.insert(StorageMapKey::new(summary.to_commitment()), EXECUTED_FLAG);
    AccountStoragePatch::from_entries([(
        AuthGuardedMultisig::executed_transactions_slot().clone(),
        StorageSlotPatch::Map(StorageMapPatch::Update { entries }),
    )])
    .expect("a patch of one map slot is valid")
}

fn not_applicable(err: impl core::error::Error + Send + Sync + 'static) -> AccountError {
    AccountError::other_with_source("the summary does not apply to the account", err)
}

fn approval_expiration(summary: &TransactionSummary) -> Result<BlockNumber, AccountError> {
    let block_num =
        summary.user_params().as_elements()[APPROVAL_EXPIRATION_USER_PARAM].as_canonical_u64();
    match u32::try_from(block_num) {
        Ok(0) => Err(AccountError::other("the summary does not set an approval expiration")),
        Ok(block_num) => Ok(BlockNumber::from(block_num)),
        Err(_) => Err(AccountError::other("the approval expiration is not a block number")),
    }
}

// PENDING TRANSACTION UPDATE
// ================================================================================================

/// The store changes for a transaction that another party executes.
// TODO: merge into `TransactionStoreUpdate` on the next breaking release, so it holds these parts
// instead of the `ExecutedTransaction`, and drop `Store::apply_pending_transaction`.
#[derive(Debug, Clone)]
pub struct PendingTransactionUpdate {
    record: TransactionRecord,
    initial_account: AccountHeader,
    final_account: AccountHeader,
    account_patch: AccountPatch,
    note_updates: NoteUpdateTracker,
    new_tags: Vec<NoteTagRecord>,
}

impl PendingTransactionUpdate {
    /// Creates a pending transaction update.
    pub fn new(
        record: TransactionRecord,
        initial_account: AccountHeader,
        final_account: AccountHeader,
        account_patch: AccountPatch,
        note_updates: NoteUpdateTracker,
        new_tags: Vec<NoteTagRecord>,
    ) -> Self {
        Self {
            record,
            initial_account,
            final_account,
            account_patch,
            note_updates,
            new_tags,
        }
    }

    /// Returns the transaction record.
    pub fn record(&self) -> &TransactionRecord {
        &self.record
    }

    /// Returns the initial account header.
    pub fn initial_account(&self) -> &AccountHeader {
        &self.initial_account
    }

    /// Returns the final account header.
    pub fn final_account(&self) -> &AccountHeader {
        &self.final_account
    }

    /// Returns the account patch.
    pub fn account_patch(&self) -> &AccountPatch {
        &self.account_patch
    }

    /// Returns the note updates.
    pub fn note_updates(&self) -> &NoteUpdateTracker {
        &self.note_updates
    }

    /// Returns the new note tags.
    pub fn new_tags(&self) -> &[NoteTagRecord] {
        &self.new_tags
    }
}
