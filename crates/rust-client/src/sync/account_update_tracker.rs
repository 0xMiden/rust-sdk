use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use miden_protocol::Word;
use miden_protocol::account::AccountId;
use miden_protocol::block::account_tree::AccountWitness;

use super::{AccountUpdates, PublicAccountUpdate};

/// Collects account changes and validated witnesses during one sync.
#[derive(Default)]
pub(super) struct AccountUpdateTracker {
    public_updates: Vec<PublicAccountUpdate>,
    private_mismatches: Vec<(AccountId, Word)>,
    witnesses: BTreeMap<AccountId, AccountWitness>,
}

impl AccountUpdateTracker {
    pub(super) fn apply_public_account_update(&mut self, update: PublicAccountUpdate) {
        self.public_updates.push(update);
    }

    pub(super) fn apply_private_account_commitment(&mut self, id: AccountId, commitment: Word) {
        self.private_mismatches.push((id, commitment));
    }

    /// Keeps only the private account mismatches for which `keep` returns `true`. The arguments of
    /// `keep` are the account ID and the account commitment on the network.
    pub(super) fn retain_private_mismatches(
        &mut self,
        mut keep: impl FnMut(AccountId, Word) -> bool,
    ) {
        self.private_mismatches.retain(|(id, commitment)| keep(*id, *commitment));
    }

    pub(super) fn has_account_witness(&self, id: AccountId) -> bool {
        self.witnesses.contains_key(&id)
    }

    pub(super) fn insert_account_witness(&mut self, id: AccountId, witness: AccountWitness) {
        self.witnesses.insert(id, witness);
    }

    pub(super) fn into_account_updates(self) -> AccountUpdates {
        AccountUpdates::new(self.public_updates, self.private_mismatches)
            .with_account_witnesses(self.witnesses.into_iter().collect())
    }
}
