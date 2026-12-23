//! Transactions of a tracked account that a guardian executes.
//!
//! The client executes the transaction only until the auth procedure reports its
//! [`TransactionSummary`]. The signers sign the summary, and a guardian executes, proves and
//! submits the transaction. The client cannot know the transaction ID in advance, because the fee
//! is part of what determines it.
//!
//! [`Client::save_guarded_transaction`](crate::Client::save_guarded_transaction) saves the
//! transaction as expected under the commitment of its summary. The sync finds the transaction in a
//! block by its account, its initial account state and its notes, and then keeps the transaction
//! under its real ID.

use miden_protocol::account::delta::AssetDeltaOperation;
use miden_protocol::account::{
    Account,
    AccountHeader,
    AccountId,
    AccountPatch,
    AccountStoragePatch,
    AccountVaultPatch,
    StorageMapKey,
    StorageMapPatch,
    StorageMapPatchEntries,
    StorageSlotPatch,
};
use miden_protocol::asset::{AssetId, AssetVault, FungibleAsset};
use miden_protocol::block::BlockNumber;
use miden_protocol::errors::AccountError;
use miden_protocol::transaction::{TransactionId, TransactionLogs, TransactionSummary};
use miden_protocol::{Felt, Word, ZERO};
use miden_standards::account::auth::{AuthMultisig, AuthMultisigSmart};

use crate::sync::{ExpectedTransactionState, PublicAccountUpdate};

/// The value that the multisig auth procedure stores for an executed transaction.
const MULTISIG_EXECUTED_FLAG: Word = Word::new([Felt::ONE, ZERO, ZERO, ZERO]);

/// The index of the approval expiration block in the user params of a multisig summary.
const MULTISIG_APPROVAL_EXPIRATION_USER_PARAM: usize = 0;

// GUARDED TRANSACTION
// ================================================================================================

/// A transaction of a tracked multisig account that a guardian executes from its signed summary.
///
/// The account changes of the transaction are the changes of the summary and the storage change
/// that the multisig auth procedure makes after it computes the summary. The auth procedure must be
/// one of the standard multisig components, because the sync reads the fee from the log that they
/// emit. A private account cannot use [`AuthMultisigSmart`], because this component makes more
/// storage changes after it computes the summary.
#[derive(Debug, Clone)]
pub struct GuardedTransaction {
    summary: TransactionSummary,
    expiration_block_num: BlockNumber,
}

impl GuardedTransaction {
    /// Creates a guarded transaction from the summary that the signers signed.
    ///
    /// Use the summary that the signers signed, after any change to its max fee. The provisional ID
    /// of the transaction is the commitment of this summary. The transaction expires at the
    /// approval expiration block of the summary.
    ///
    /// # Errors
    ///
    /// Returns an error if the summary does not set an approval expiration.
    pub fn from_multisig_summary(summary: TransactionSummary) -> Result<Self, AccountError> {
        let expiration_block_num = multisig_approval_expiration(&summary).ok_or_else(|| {
            AccountError::other("the multisig summary does not set an approval expiration")
        })?;
        Ok(Self { summary, expiration_block_num })
    }

    /// Returns the provisional ID of the transaction: the commitment of its summary.
    pub fn provisional_id(&self) -> TransactionId {
        TransactionId::from_raw(self.summary.to_commitment())
    }

    /// Returns the summary of the transaction.
    pub fn summary(&self) -> &TransactionSummary {
        &self.summary
    }

    /// Returns the block at which the transaction expires.
    pub fn expiration_block_num(&self) -> BlockNumber {
        self.expiration_block_num
    }

    /// Returns the account change of the transaction without the fee, applied to `account`.
    ///
    /// The account vault does not include the fee payment, because the auth procedure pays the fee
    /// after it computes the summary.
    ///
    /// # Errors
    ///
    /// Returns an error if:
    /// - the summary is for another account.
    /// - the account does not have a multisig auth component.
    /// - the account is private and has the smart multisig auth component.
    /// - the account already executed the transaction.
    /// - the transaction does not change the account state. The sync finds the transaction by its
    ///   initial account state, so it cannot track such a transaction.
    /// - the changes of the summary do not apply to `account`.
    pub(crate) fn account_patch(&self, account: &Account) -> Result<AccountPatch, AccountError> {
        let delta = self.summary.account_delta();
        if delta.id() != account.id() {
            return Err(AccountError::other("the summary is for another account"));
        }
        let executed_flag = account
            .storage()
            .get_map_item(
                AuthMultisig::executed_transactions_slot(),
                StorageMapKey::new(self.summary.to_commitment()),
            )
            .map_err(|_| {
                AccountError::other("the account does not have a multisig auth component")
            })?;
        if executed_flag != Word::empty() {
            return Err(AccountError::other("the account already executed the transaction"));
        }
        if account.id().is_private()
            && account.storage().get(AuthMultisigSmart::tx_proposals_slot()).is_some()
        {
            return Err(AccountError::other(
                "a private account with the smart multisig auth component is not supported",
            ));
        }
        if delta.nonce_delta() == ZERO {
            return Err(AccountError::other("the transaction does not change the account state"));
        }

        let mut storage = delta.storage().clone();
        storage
            .merge(multisig_replay_protection(&self.summary))
            .map_err(not_applicable)?;
        AccountPatch::new(
            account.id(),
            storage,
            vault_patch(account, &self.summary)?,
            delta.code().clone(),
            Some(account.nonce() + delta.nonce_delta()),
        )
        .map_err(not_applicable)
    }
}

// MULTISIG HELPERS
// ================================================================================================

/// Returns the storage change that marks the transaction of `summary` as executed. The multisig
/// auth procedure makes this change after it computes the summary.
fn multisig_replay_protection(summary: &TransactionSummary) -> AccountStoragePatch {
    let mut entries = StorageMapPatchEntries::new();
    entries.insert(StorageMapKey::new(summary.to_commitment()), MULTISIG_EXECUTED_FLAG);
    AccountStoragePatch::from_entries([(
        AuthMultisig::executed_transactions_slot().clone(),
        StorageSlotPatch::Map(StorageMapPatch::Update { entries }),
    )])
    .expect("a patch of one map slot is valid")
}

/// Returns the approval expiration block of a multisig `summary`, or `None` if the approval does
/// not expire.
///
/// The executed transaction expires at this block at the latest.
pub fn multisig_approval_expiration(summary: &TransactionSummary) -> Option<BlockNumber> {
    let block_num = summary.user_params().as_elements()[MULTISIG_APPROVAL_EXPIRATION_USER_PARAM]
        .as_canonical_u64();
    u32::try_from(block_num)
        .ok()
        .filter(|block_num| *block_num != 0)
        .map(BlockNumber::from)
}

// FEE AND ACCOUNT DERIVATION
// ================================================================================================

/// Returns the account update of an expected transaction whose real final state is
/// `final_account_state`. Returns `None` if the client cannot derive this state.
///
/// Without `logs`, the function assumes that the transaction paid no fee.
pub(crate) fn derive_account_update(
    transaction: &ExpectedTransactionState,
    final_account_state: Word,
    logs: Option<&TransactionLogs>,
) -> Option<(AccountHeader, AccountPatch)> {
    let fee = logs.map_or(0, |logs| paid_fee(transaction.final_account_state.id(), logs));
    apply_fee(
        &transaction.final_account_state,
        &transaction.account_patch,
        &transaction.initial_vault,
        transaction.fee_asset_id,
        fee,
    )
    .filter(|(header, _)| header.to_commitment() == final_account_state)
}

/// Returns `true` if `update` records that the account executed the transaction with
/// `provisional_id`. The multisig auth procedure records the commitment of each executed summary.
pub(crate) fn has_executed_transaction(
    update: &PublicAccountUpdate,
    provisional_id: TransactionId,
) -> bool {
    let slot = AuthMultisig::executed_transactions_slot();
    let key = StorageMapKey::new(provisional_id.as_word());
    let flag = match update {
        PublicAccountUpdate::Full(account) => account.storage().get_map_item(slot, key).ok(),
        PublicAccountUpdate::Patch { patch, .. } => match patch.storage().get(slot) {
            Some(StorageSlotPatch::Map(map)) => {
                map.entries().and_then(|entries| entries.as_map().get(&key).copied())
            },
            _ => None,
        },
    };
    flag.is_some_and(|flag| flag != Word::empty())
}

/// Returns the total fee that `account_id` paid in a transaction with `logs`.
///
/// The fee is in the last fee log that the account emitted, because other components of the account
/// can emit logs with the same topic. Returns zero if the account emitted no fee log.
fn paid_fee(account_id: AccountId, logs: &TransactionLogs) -> u64 {
    let topic = AuthMultisig::fee_paid_topic();
    logs.iter()
        .filter(|log| log.emitter() == account_id && log.topic() == topic)
        .last()
        .and_then(|log| log.content().first().map(|content| content[0].as_canonical_u64()))
        .unwrap_or(0)
}

/// Returns the final account header and account patch of a guarded transaction that paid `fee` in
/// the asset `fee_asset_id`.
///
/// `final_account_state` and `account_patch` are the final state and the account change without the
/// fee. `initial_vault` is the account vault at the initial state of the transaction. Returns
/// `None` if the fee does not apply to the account.
fn apply_fee(
    final_account_state: &AccountHeader,
    account_patch: &AccountPatch,
    initial_vault: &AssetVault,
    fee_asset_id: AssetId,
    fee: u64,
) -> Option<(AccountHeader, AccountPatch)> {
    if fee == 0 {
        return Some((final_account_state.clone(), account_patch.clone()));
    }

    let mut vault = initial_vault.clone();
    vault.apply_patch(account_patch.vault()).ok()?;
    let balance = vault.get_balance(fee_asset_id).ok()?.as_u64();

    let mut fee_patch = AccountVaultPatch::default();
    match balance.checked_sub(fee)? {
        0 => fee_patch.remove_asset(fee_asset_id),
        remaining => fee_patch
            .insert_asset(FungibleAsset::new(fee_asset_id.faucet_id(), remaining).ok()?.into()),
    }
    vault.apply_patch(&fee_patch).ok()?;

    let mut vault_patch = account_patch.vault().clone();
    match vault.get(fee_asset_id) {
        Some(asset) => vault_patch.insert_asset(asset),
        None => vault_patch.remove_asset(fee_asset_id),
    }
    let account_patch = AccountPatch::new(
        account_patch.id(),
        account_patch.storage().clone(),
        vault_patch,
        account_patch.code().clone(),
        account_patch.final_nonce(),
    )
    .ok()?;
    let final_account_state = AccountHeader::new(
        final_account_state.id(),
        final_account_state.nonce(),
        vault.root(),
        final_account_state.storage_commitment(),
        final_account_state.code_commitment(),
    );
    Some((final_account_state, account_patch))
}

// HELPERS
// ================================================================================================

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

fn not_applicable(err: impl core::error::Error + Send + Sync + 'static) -> AccountError {
    AccountError::other_with_source("the summary does not apply to the account", err)
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use alloc::string::ToString;

    use miden_protocol::account::delta::{AccountDelta, AccountVaultDelta};
    use miden_protocol::account::{AccountBuilder, AccountCodePatch, AccountType};
    use miden_protocol::asset::Asset;
    use miden_protocol::testing::account_id::ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET;
    use miden_protocol::transaction::{
        InputNotes,
        LogTopic,
        RawOutputNotes,
        TransactionCodePatch,
        TransactionLog,
        TransactionSummaryUserParams,
    };
    use miden_standards::account::AccountBuilderSchemaCommitmentExt;
    use miden_standards::account::auth::multisig_smart::DelayedExecutionPolicy;
    use miden_standards::account::auth::{
        Approver,
        ApproverSet,
        AuthMultisigConfig,
        AuthMultisigSmartConfig,
        AuthSingleSig,
    };
    use miden_standards::account::wallets::BasicWallet;

    use super::*;
    use crate::auth::{AuthSchemeId, AuthSecretKey};

    fn fee_faucet_id() -> AccountId {
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET.try_into().unwrap()
    }

    fn fee_asset_id() -> AssetId {
        AssetId::new_fungible(fee_faucet_id())
    }

    /// Returns a deployed multisig account that holds `balance` of the fee asset.
    fn account_with_fee_balance(balance: u64) -> Account {
        let approvers = ApproverSet::new(
            vec![Approver::new(
                AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
                AuthSchemeId::Falcon512Eidos,
            )],
            1,
        )
        .unwrap();
        let mut account = AccountBuilder::new([7u8; 32])
            .account_type(AccountType::Private)
            .with_component(AuthMultisig::new(AuthMultisigConfig::new(approvers)).unwrap())
            .with_component(BasicWallet)
            .build_with_schema_commitment()
            .unwrap();
        let fee_asset: Asset = FungibleAsset::new(fee_faucet_id(), balance).unwrap().into();
        account.vault_mut().add_asset(fee_asset).unwrap();
        account.set_nonce(Felt::ONE).unwrap();
        account
    }

    /// Returns a guarded transaction of `account_id` that only adds `nonce_delta` to the nonce.
    fn guarded_transaction(account_id: AccountId, nonce_delta: Felt) -> GuardedTransaction {
        let delta = AccountDelta::new(
            account_id,
            AccountStoragePatch::default(),
            AccountVaultDelta::default(),
            AccountCodePatch::default(),
            nonce_delta,
        )
        .unwrap();
        let mut user_params = [ZERO; TransactionSummaryUserParams::NUM_ELEMENTS];
        user_params[MULTISIG_APPROVAL_EXPIRATION_USER_PARAM] = Felt::from(100u32);
        let summary = TransactionSummary::new(
            delta,
            InputNotes::default(),
            RawOutputNotes::new(vec![]).unwrap(),
            TransactionCodePatch::default(),
            BlockNumber::GENESIS,
            Word::empty(),
            0,
            TransactionSummaryUserParams::new(user_params),
            TransactionLogs::default(),
        );
        GuardedTransaction::from_multisig_summary(summary).unwrap()
    }

    /// Only a multisig account can have a guarded transaction, and the transaction must change the
    /// account state.
    #[test]
    fn account_patch_rejects_other_accounts_and_unchanged_states() {
        let multisig = account_with_fee_balance(0);
        assert!(guarded_transaction(multisig.id(), Felt::ONE).account_patch(&multisig).is_ok());

        let err = guarded_transaction(multisig.id(), ZERO).account_patch(&multisig).unwrap_err();
        assert!(err.to_string().contains("does not change the account state"));

        let approver = Approver::new(
            AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        );
        let wallet = AccountBuilder::new([8u8; 32])
            .account_type(AccountType::Private)
            .with_component(AuthSingleSig::new(approver))
            .with_component(BasicWallet)
            .build_with_schema_commitment()
            .unwrap();
        let err = guarded_transaction(wallet.id(), Felt::ONE).account_patch(&wallet).unwrap_err();
        assert!(err.to_string().contains("does not have a multisig auth component"));
    }

    /// The smart multisig makes storage changes that are not in the summary. The network gives the
    /// state of a public account, so only a private account is rejected.
    #[test]
    fn account_patch_rejects_a_private_smart_multisig() {
        let smart_multisig = |account_type| {
            let approver = Approver::new(
                AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
                AuthSchemeId::Falcon512Eidos,
            );
            let config = AuthMultisigSmartConfig::new(
                ApproverSet::new(vec![approver], 1).unwrap(),
                DelayedExecutionPolicy::new(1, 1, 1).unwrap(),
            );
            let mut account = AccountBuilder::new([9u8; 32])
                .account_type(account_type)
                .with_component(AuthMultisigSmart::new(config).unwrap())
                .with_component(BasicWallet)
                .build_with_schema_commitment()
                .unwrap();
            account.set_nonce(Felt::ONE).unwrap();
            account
        };

        let private = smart_multisig(AccountType::Private);
        let err = guarded_transaction(private.id(), Felt::ONE)
            .account_patch(&private)
            .unwrap_err();
        assert!(err.to_string().contains("smart multisig"));

        let public = smart_multisig(AccountType::Public);
        guarded_transaction(public.id(), Felt::ONE).account_patch(&public).unwrap();
    }

    /// Returns a patch that only increments the nonce of `account`.
    fn nonce_patch(account: &Account) -> AccountPatch {
        AccountPatch::new(
            account.id(),
            AccountStoragePatch::default(),
            AccountVaultPatch::default(),
            AccountCodePatch::default(),
            Some(account.nonce() + Felt::ONE),
        )
        .unwrap()
    }

    fn fee_log(emitter: AccountId, fee: u64) -> TransactionLog {
        TransactionLog::new(
            emitter,
            AuthMultisig::fee_paid_topic(),
            vec![Word::new([Felt::new_unchecked(fee), ZERO, ZERO, ZERO])],
        )
        .unwrap()
    }

    /// The fee is in the last fee log of the account. Logs of other accounts and other topics do
    /// not count, and no readable log means no fee.
    #[test]
    fn paid_fee_reads_the_last_fee_log_of_the_account() {
        let account_id = account_with_fee_balance(0).id();
        let other_log =
            TransactionLog::new(account_id, LogTopic::from_name("other"), vec![Word::empty()])
                .unwrap();
        let logs = TransactionLogs::new(vec![
            fee_log(account_id, 5),
            fee_log(account_id, 7),
            fee_log(fee_faucet_id(), 9),
            other_log,
        ])
        .unwrap();

        assert_eq!(paid_fee(account_id, &logs), 7);
        assert_eq!(paid_fee(account_id, &TransactionLogs::default()), 0);
    }

    /// The derived account change withdraws the fee from the vault. A fee that takes the whole
    /// balance removes the asset, and a fee above the balance does not apply.
    #[test]
    fn derived_account_update_withdraws_the_fee() {
        let account = account_with_fee_balance(100);
        let patch = nonce_patch(&account);
        let mut final_account = account.clone();
        final_account.apply_patch(&patch).unwrap();
        let final_state = AccountHeader::from(&final_account);
        let derive = |fee| apply_fee(&final_state, &patch, account.vault(), fee_asset_id(), fee);

        let (header, fee_patch) = derive(30).expect("the fee applies to the account");
        let mut derived = account.clone();
        derived.apply_patch(&fee_patch).unwrap();
        assert_eq!(header, AccountHeader::from(&derived));
        let balance = derived.vault().get(fee_asset_id()).unwrap().unwrap_fungible().amount();
        assert_eq!(balance.as_u64(), 70);

        let (_, full_fee_patch) = derive(100).unwrap();
        let mut derived = account.clone();
        derived.apply_patch(&full_fee_patch).unwrap();
        assert!(derived.vault().get(fee_asset_id()).is_none());

        assert!(derive(101).is_none());
    }
}
