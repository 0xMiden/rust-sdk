//! Reads the multisig configuration that a guarded account stores.

use miden_protocol::Word;
use miden_protocol::account::{Account, AccountProcedureRoot, StorageMapKey};
use miden_standards::account::auth::AuthGuardedMultisig;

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

/// Returns the number of approvals that a transaction of `account` needs when it calls the
/// procedure with root `procedure`: the threshold of the procedure, or the default threshold if the
/// procedure has none.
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

/// Reads the threshold in the first element of `value`.
fn threshold(account: &Account, value: Word) -> Result<u32, GuardedClientError> {
    u32::try_from(value[0].as_canonical_u64())
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))
}

#[cfg(test)]
mod tests {
    use miden_protocol::account::auth::{AuthScheme, PublicKeyCommitment};
    use miden_protocol::account::{AccountBuilder, AccountType};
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
}
