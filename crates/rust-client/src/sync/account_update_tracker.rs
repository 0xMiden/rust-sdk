use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cmp::Ordering;

use miden_protocol::Word;
use miden_protocol::account::{AccountHeader, AccountId};
use miden_protocol::block::account_tree::AccountWitness;

use super::{AccountUpdates, PublicAccountUpdate, TransactionUpdateTracker};

/// State of a public account on the node, and the local state when the sync started.
struct PublicAccountCandidate {
    node_state: PublicAccountUpdate,
    local_header: AccountHeader,
}

impl PublicAccountCandidate {
    /// Returns `true` if the node state replaces the local state that is left after the store
    /// undoes the transactions that this sync discarded or made stale.
    fn replaces_local_state(&self, transaction_updates: &TransactionUpdateTracker) -> bool {
        let (local_commitment, num_undone) = transaction_updates
            .account_state_after_undo(self.local_header.id(), self.local_header.to_commitment());
        // Each transaction that changes an account increments the account nonce by one.
        let local_nonce = self.local_header.nonce().as_canonical_u64().saturating_sub(num_undone);
        let node_nonce = self.node_state.nonce().as_canonical_u64();

        match node_nonce.cmp(&local_nonce) {
            // The remaining local transactions are not on chain yet.
            Ordering::Less => false,
            Ordering::Greater => true,
            // The store accepts only a full state at the same nonce.
            Ordering::Equal => match &self.node_state {
                PublicAccountUpdate::Full(account) => account.to_commitment() != local_commitment,
                PublicAccountUpdate::Patch { .. } => false,
            },
        }
    }
}

/// Collects account changes and validated witnesses during one sync.
#[derive(Default)]
pub(super) struct AccountUpdateTracker {
    public_candidates: Vec<PublicAccountCandidate>,
    public_updates: Vec<PublicAccountUpdate>,
    private_mismatches: Vec<(AccountId, Word)>,
    witnesses: BTreeMap<AccountId, AccountWitness>,
}

impl AccountUpdateTracker {
    /// Adds the node state of a public account that differs from the local state. Call
    /// [`Self::resolve_public_updates`] to decide if it replaces the local state.
    pub(super) fn add_public_node_state(
        &mut self,
        node_state: PublicAccountUpdate,
        local_header: AccountHeader,
    ) {
        self.public_candidates.push(PublicAccountCandidate { node_state, local_header });
    }

    /// Keeps the node states that replace the local states. Call this after all the transactions of
    /// the sync have their status.
    pub(super) fn resolve_public_updates(
        &mut self,
        transaction_updates: &TransactionUpdateTracker,
    ) {
        self.public_updates.extend(
            core::mem::take(&mut self.public_candidates)
                .into_iter()
                .filter(|candidate| candidate.replaces_local_state(transaction_updates))
                .map(|candidate| candidate.node_state),
        );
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
