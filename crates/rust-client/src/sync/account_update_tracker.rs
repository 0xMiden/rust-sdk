use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use miden_protocol::Word;
use miden_protocol::account::{
    AccountHeader,
    AccountId,
    AccountPatch,
    StorageMapKey,
    StorageSlotPatch,
};
use miden_protocol::block::account_tree::AccountWitness;
use miden_standards::account::auth::AuthMultisig;

use super::{AccountUpdates, PublicAccountUpdate};

/// Collects account changes and validated witnesses during one sync.
#[derive(Default)]
pub(super) struct AccountUpdateTracker {
    public_updates: Vec<PublicAccountUpdate>,
    private_mismatches: Vec<(AccountId, Word)>,
    private_updates: Vec<(AccountHeader, AccountPatch)>,
    witnesses: BTreeMap<AccountId, AccountWitness>,
}

impl AccountUpdateTracker {
    pub(super) fn apply_public_account_update(&mut self, update: PublicAccountUpdate) {
        self.public_updates.push(update);
    }

    pub(super) fn apply_private_account_commitment(&mut self, id: AccountId, commitment: Word) {
        self.private_mismatches.push((id, commitment));
    }

    /// Adds the new state of a private account. The account no longer mismatches if the network has
    /// that state.
    pub(super) fn apply_private_account_update(
        &mut self,
        new_header: AccountHeader,
        patch: AccountPatch,
    ) {
        let new_state = (new_header.id(), new_header.to_commitment());
        self.private_mismatches.retain(|mismatch| *mismatch != new_state);
        self.private_updates.push((new_header, patch));
    }

    /// Returns `true` if the new state of the public multisig account `id` records the transaction
    /// with `summary_commitment` as executed.
    pub(super) fn has_executed_summary(&self, id: AccountId, summary_commitment: Word) -> bool {
        let slot = AuthMultisig::executed_transactions_slot();
        let key = StorageMapKey::new(summary_commitment);
        self.public_updates.iter().filter(|update| update.id() == id).any(|update| {
            let flag = match update {
                PublicAccountUpdate::Full(account) => {
                    account.storage().get_map_item(slot, key).ok()
                },
                PublicAccountUpdate::Patch { patch, .. } => match patch.storage().get(slot) {
                    Some(StorageSlotPatch::Map(map)) => {
                        map.entries().and_then(|entries| entries.as_map().get(&key).copied())
                    },
                    _ => None,
                },
            };
            flag.is_some_and(|flag| flag != Word::empty())
        })
    }

    pub(super) fn has_account_witness(&self, id: AccountId) -> bool {
        self.witnesses.contains_key(&id)
    }

    pub(super) fn insert_account_witness(&mut self, id: AccountId, witness: AccountWitness) {
        self.witnesses.insert(id, witness);
    }

    pub(super) fn into_account_updates(self) -> AccountUpdates {
        AccountUpdates::new(self.public_updates, self.private_mismatches)
            .with_updated_private_accounts(self.private_updates)
            .with_account_witnesses(self.witnesses.into_iter().collect())
    }
}
