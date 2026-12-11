use alloc::vec::Vec;

use miden_protocol::account::delta::AssetDeltaOperation;
use miden_protocol::account::{
    Account,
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

/// The value that the multisig auth procedure stores for an executed transaction.
const EXECUTED_FLAG: Word = Word::new([Felt::ONE, ZERO, ZERO, ZERO]);

/// The index of the approval expiration block in the user params of a multisig summary.
const APPROVAL_EXPIRATION_USER_PARAM: usize = 0;

// PENDING TRANSACTION
// ================================================================================================

/// A transaction of a guarded multisig account that another party executes from its signed summary.
///
/// It is only for accounts with the [`AuthGuardedMultisig`] auth component. That auth procedure
/// records the transaction as executed after it computes the summary, so the summary does not
/// include that change, and the final state of the account is derived by applying it too. For an
/// account with another auth component, the derived state would not match the executed transaction.
/// [`PendingTransaction::from_summary`] is the only way to build one, and it rejects any other
/// account.
pub(super) struct PendingTransaction {
    account_patch: AccountPatch,
    input_notes: InputNotes<InputNote>,
    output_notes: RawOutputNotes,
    expiration_block_num: BlockNumber,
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
            expiration_block_num: approval_expiration(summary)?,
        })
    }

    pub(super) fn account_patch(&self) -> &AccountPatch {
        &self.account_patch
    }

    pub(super) fn input_notes(&self) -> &InputNotes<InputNote> {
        &self.input_notes
    }

    pub(super) fn output_notes(&self) -> &RawOutputNotes {
        &self.output_notes
    }

    pub(super) fn expiration_block_num(&self) -> BlockNumber {
        self.expiration_block_num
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
