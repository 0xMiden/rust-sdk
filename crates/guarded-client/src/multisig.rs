//! Reads the multisig configuration that a guarded account stores, and checks transactions against
//! it.

use miden_client::transaction::TransactionSummary;
use miden_protocol::Word;
use miden_protocol::account::auth::{AuthScheme, PublicKeyCommitment};
use miden_protocol::account::{
    Account,
    AccountProcedureRoot,
    PartialAccount,
    StorageMapKey,
    StorageMapPatch,
    StorageSlotName,
    StorageSlotPatch,
};
use miden_standards::account::auth::AuthGuardedMultisig;
use miden_standards::account::interface::{
    AccountComponentInterface,
    AccountComponentInterfaceExt,
};

use crate::errors::GuardedClientError;

/// Returns the number of approvals that a transaction of `account` needs when it calls no procedure
/// with a threshold of its own.
///
/// # Errors
///
/// - Returns [`GuardedClientError::AccountNotGuarded`] if `account` stores no threshold.
pub fn default_threshold(account: &Account) -> Result<u32, GuardedClientError> {
    let config = account
        .storage()
        .get_item(AuthGuardedMultisig::threshold_config_slot())
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))?;
    threshold(account, config)
}

/// Returns the threshold of the procedure with root `procedure` of `account`, or the default
/// threshold if the procedure has none. A transaction needs the highest threshold of the procedures
/// it calls.
///
/// # Errors
///
/// - Returns [`GuardedClientError::AccountNotGuarded`] if `account` stores no thresholds.
pub fn procedure_threshold(
    account: &Account,
    procedure: AccountProcedureRoot,
) -> Result<u32, GuardedClientError> {
    let value = account
        .storage()
        .get_map_item(
            AuthGuardedMultisig::procedure_thresholds_slot(),
            StorageMapKey::from_raw(procedure.as_word()),
        )
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))?;
    if value == Word::empty() {
        return default_threshold(account);
    }
    threshold(account, value)
}

/// Returns the root of the procedure `name` of the guarded multisig auth component, for example
/// `update_guardian_public_key`, `set_procedure_threshold` or `update_signers_and_threshold`.
pub fn procedure_root(name: &str) -> Option<AccountProcedureRoot> {
    let code = AuthGuardedMultisig::code();
    let export = code
        .exports()
        .find(|export| export.path.to_string().rsplit("::").next() == Some(name))?;
    code.get_procedure_root_by_path(&*export.path)
}

/// Returns the commitment of the Guardian key that `account` stores.
pub(crate) fn guardian_commitment(account: &Account) -> Result<Word, GuardedClientError> {
    account
        .storage()
        .get_map_item(
            AuthGuardedMultisig::guardian_public_key_slot(),
            StorageMapKey::new(Word::empty()),
        )
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))
}

/// Checks that the auth component of the account is `AuthGuardedMultisig`, and that `cosigner` is
/// one of its approvers.
///
/// # Errors
///
/// - Returns [`GuardedClientError::AccountNotGuarded`] if the auth component of the account is not
///   `AuthGuardedMultisig`.
/// - Returns [`GuardedClientError::CosignerNotApprover`] if `cosigner` is not an approver of the
///   account.
pub(crate) fn check_account(
    account: &Account,
    cosigner: PublicKeyCommitment,
) -> Result<(), GuardedClientError> {
    if !is_guarded(account) {
        return Err(GuardedClientError::AccountNotGuarded(account.id()));
    }
    if !cosigner_commitments(account).contains(&cosigner) {
        return Err(GuardedClientError::CosignerNotApprover);
    }
    Ok(())
}

/// Returns `true` if the auth component of the account is `AuthGuardedMultisig`.
pub(crate) fn is_guarded(account: &Account) -> bool {
    let code_interface = PartialAccount::from(account).code_interface();
    let procedures: Vec<_> = code_interface.procedures().iter().copied().collect();

    AccountComponentInterface::from_procedures(&procedures)
        .contains(&AccountComponentInterface::AuthGuardedMultisig)
}

/// Returns the key commitments of the approvers of the account, in the order of the storage map.
/// The map keys are the indexes `[0, 0, 0, 0]`, `[1, 0, 0, 0]`, and so on.
pub(crate) fn cosigner_commitments(account: &Account) -> Vec<PublicKeyCommitment> {
    let slot = AuthGuardedMultisig::approver_public_keys_slot();
    (0u32..)
        .map(|index| {
            account
                .storage()
                .get_map_item(slot, StorageMapKey::new(Word::from([index, 0, 0, 0])))
        })
        .map_while(|item| item.ok().filter(|commitment| *commitment != Word::empty()))
        .map(PublicKeyCommitment::from)
        .collect()
}

/// Returns the approvers of `account` in the order of the account storage, each with the signature
/// scheme of its key.
pub(crate) fn cosigners(
    account: &Account,
) -> Result<Vec<(PublicKeyCommitment, AuthScheme)>, GuardedClientError> {
    let slot = AuthGuardedMultisig::approver_scheme_ids_slot();
    (0u32..)
        .zip(cosigner_commitments(account))
        .map(|(index, commitment)| {
            let key = StorageMapKey::new(Word::from([index, 0, 0, 0]));
            Ok((commitment, stored_scheme(account, slot, key)?))
        })
        .collect()
}

/// Returns the signature scheme of the Guardian key that `account` stores.
pub(crate) fn guardian_scheme(account: &Account) -> Result<AuthScheme, GuardedClientError> {
    stored_scheme(
        account,
        AuthGuardedMultisig::guardian_scheme_id_slot(),
        StorageMapKey::new(Word::empty()),
    )
}

/// Reads the scheme id that `account` stores at `key` of the map in `slot`.
fn stored_scheme(
    account: &Account,
    slot: &StorageSlotName,
    key: StorageMapKey,
) -> Result<AuthScheme, GuardedClientError> {
    let value = account
        .storage()
        .get_map_item(slot, key)
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))?;
    u8::try_from(value[0].as_canonical_u64())
        .ok()
        .and_then(|id| AuthScheme::try_from(id).ok())
        .ok_or(GuardedClientError::UnsupportedKeyScheme)
}

/// Returns `true` if the transaction changes the Guardian key of the account.
///
/// The first transaction of a new account creates the Guardian key slot, and that is not a change.
pub(crate) fn changes_guardian(summary: &TransactionSummary) -> bool {
    match summary
        .account_delta()
        .storage()
        .get(AuthGuardedMultisig::guardian_public_key_slot())
    {
        None | Some(StorageSlotPatch::Map(StorageMapPatch::Create { .. })) => false,
        Some(
            StorageSlotPatch::Map(StorageMapPatch::Update { .. } | StorageMapPatch::Remove)
            | StorageSlotPatch::Value(_),
        ) => true,
    }
}

/// Reads the threshold in the first element of `value`.
fn threshold(account: &Account, value: Word) -> Result<u32, GuardedClientError> {
    u32::try_from(value[0].as_canonical_u64())
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))
}

#[cfg(test)]
mod tests {
    use miden_client::account::{
        AccountBuilderSchemaCommitmentExt,
        AccountCodePatch,
        AccountStoragePatch,
    };
    use miden_client::auth::AuthSchemeId;
    use miden_protocol::account::{
        AccountBuilder,
        AccountDelta,
        AccountId,
        AccountType,
        AccountVaultDelta,
        StorageMapPatchEntries,
    };
    use miden_protocol::block::BlockNumber;
    use miden_protocol::transaction::{InputNotes, RawOutputNotes, TransactionSummaryUserParams};
    use miden_protocol::{Felt, ZERO};
    use miden_standards::account::auth::{
        Approver,
        ApproverSet,
        AuthGuardedMultisigConfig,
        GuardianConfig,
    };
    use miden_standards::account::wallets::BasicWallet;

    use super::*;

    fn wallet_shaped_account() -> Account {
        let approver = |index: u32| {
            Approver::new(
                PublicKeyCommitment::from(Word::from([index, 0, 0, 0])),
                AuthScheme::EcdsaK256Keccak,
            )
        };
        let approvers = ApproverSet::new(vec![approver(1), approver(2)], 1).unwrap();
        let config = AuthGuardedMultisigConfig::new(approvers, GuardianConfig::new(approver(99)))
            .unwrap()
            .with_proc_thresholds(vec![
                (procedure_root("update_guardian_public_key").unwrap(), 2),
                (procedure_root("set_procedure_threshold").unwrap(), 2),
            ])
            .unwrap();

        AccountBuilder::new([2; 32])
            .account_type(AccountType::Private)
            .with_component(AuthGuardedMultisig::new(config).unwrap())
            .with_component(BasicWallet)
            .build()
            .unwrap()
    }

    #[test]
    fn thresholds_read_the_default_and_the_procedure_overrides() {
        let account = wallet_shaped_account();

        assert_eq!(default_threshold(&account).unwrap(), 1);
        let update_guardian = procedure_root("update_guardian_public_key").unwrap();
        assert_eq!(procedure_threshold(&account, update_guardian).unwrap(), 2);
        let update_signers = procedure_root("update_signers_and_threshold").unwrap();
        assert_eq!(procedure_threshold(&account, update_signers).unwrap(), 1);
    }

    #[test]
    fn procedure_root_is_none_for_an_unknown_procedure() {
        assert!(procedure_root("not_a_procedure").is_none());
    }

    fn commitment(index: u32) -> PublicKeyCommitment {
        PublicKeyCommitment::from(Word::from([index, 0, 0, 0]))
    }

    fn guarded_account(approvers: &[PublicKeyCommitment]) -> Account {
        let approver = |commitment| Approver::new(commitment, AuthSchemeId::Falcon512Poseidon2);
        let approvers =
            ApproverSet::new(approvers.iter().copied().map(approver).collect(), 1).unwrap();
        let guardian = GuardianConfig::new(approver(commitment(99)));
        let auth =
            AuthGuardedMultisig::new(AuthGuardedMultisigConfig::new(approvers, guardian).unwrap())
                .unwrap();

        AccountBuilder::new([0; 32])
            .account_type(AccountType::Private)
            .with_component(auth)
            .with_component(BasicWallet)
            .build_with_schema_commitment()
            .unwrap()
    }

    fn summary(
        account_id: AccountId,
        guardian_slot: Option<StorageMapPatch>,
    ) -> TransactionSummary {
        let entries = guardian_slot.map(|patch| {
            (
                AuthGuardedMultisig::guardian_public_key_slot().clone(),
                StorageSlotPatch::Map(patch),
            )
        });
        let storage = AccountStoragePatch::from_entries(entries).unwrap();
        let delta = AccountDelta::new(
            account_id,
            storage,
            AccountVaultDelta::default(),
            AccountCodePatch::default(),
            Felt::from(1u32),
        )
        .unwrap();

        TransactionSummary::new(
            delta,
            InputNotes::new(Vec::new()).unwrap(),
            RawOutputNotes::new(Vec::new()).unwrap(),
            BlockNumber::from(0),
            Word::empty(),
            0,
            TransactionSummaryUserParams::new([ZERO; 6]),
        )
    }

    fn guardian_key_entries() -> StorageMapPatchEntries {
        let mut entries = StorageMapPatchEntries::new();
        entries.insert(StorageMapKey::new(Word::empty()), Word::from(commitment(100)));
        entries
    }

    #[test]
    fn cosigner_commitments_returns_the_approvers_in_order() {
        let approvers = [commitment(1), commitment(2)];

        assert_eq!(cosigner_commitments(&guarded_account(&approvers)), approvers);
    }

    #[test]
    fn changes_guardian_detects_a_guardian_key_update() {
        let account_id = guarded_account(&[commitment(1)]).id();
        let update = StorageMapPatch::Update { entries: guardian_key_entries() };
        let create = StorageMapPatch::Create { entries: guardian_key_entries() };

        assert!(!changes_guardian(&summary(account_id, None)));
        assert!(changes_guardian(&summary(account_id, Some(update))));
        assert!(!changes_guardian(&summary(account_id, Some(create))));
    }
}
