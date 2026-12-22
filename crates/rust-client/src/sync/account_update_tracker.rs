use alloc::collections::BTreeMap;
use alloc::vec::Vec;
use core::cmp::Ordering;

use miden_protocol::Word;
use miden_protocol::account::{AccountHeader, AccountId};
use miden_protocol::block::account_tree::AccountWitness;

use super::{AccountUpdates, PublicAccountUpdate, TransactionUpdateTracker};

/// Collects account changes and validated witnesses during one sync.
///
/// Each network state is stored with the local header that the account had when the sync started.
#[derive(Default)]
pub(super) struct AccountUpdateTracker {
    public_states: Vec<(AccountHeader, PublicAccountUpdate)>,
    private_commitments: Vec<(AccountHeader, Word)>,
    witnesses: BTreeMap<AccountId, AccountWitness>,
}

impl AccountUpdateTracker {
    /// Adds the network state of a public account that differs from the local state.
    pub(super) fn add_public_state(
        &mut self,
        local_header: AccountHeader,
        network_state: PublicAccountUpdate,
    ) {
        self.public_states.push((local_header, network_state));
    }

    /// Adds the network commitment of a private account that differs from the local commitment.
    pub(super) fn add_private_commitment(&mut self, local_header: AccountHeader, commitment: Word) {
        self.private_commitments.push((local_header, commitment));
    }

    pub(super) fn has_account_witness(&self, id: AccountId) -> bool {
        self.witnesses.contains_key(&id)
    }

    pub(super) fn insert_account_witness(&mut self, id: AccountId, witness: AccountWitness) {
        self.witnesses.insert(id, witness);
    }

    /// Returns the public accounts that take the network state and the private accounts that do not
    /// match it.
    ///
    /// Call this after all the transactions of the sync have their status, because the local state
    /// of an account depends on the transactions that the store undoes and applies again.
    pub(super) fn into_account_updates(
        self,
        transaction_updates: &mut TransactionUpdateTracker,
    ) -> AccountUpdates {
        let public_updates = self
            .public_states
            .into_iter()
            .filter(|(local_header, network_state)| {
                let (commitment, nonce) =
                    transaction_updates.account_state_after_undo(local_header);
                match network_state.nonce().as_canonical_u64().cmp(&nonce) {
                    // The remaining local transactions are not on chain yet.
                    Ordering::Less => false,
                    Ordering::Greater => true,
                    // The store accepts only a full state at the same nonce.
                    Ordering::Equal => matches!(
                        network_state,
                        PublicAccountUpdate::Full(account) if account.to_commitment() != commitment
                    ),
                }
            })
            .map(|(_, network_state)| network_state)
            .collect();

        let private_mismatches = self
            .private_commitments
            .into_iter()
            .filter(|(local_header, commitment)| {
                !transaction_updates.reach_network_state(local_header, *commitment)
            })
            .map(|(local_header, commitment)| (local_header.id(), commitment))
            .collect();

        AccountUpdates::new(public_updates, private_mismatches)
            .with_account_witnesses(self.witnesses.into_iter().collect())
    }
}
