use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use miden_protocol::Word;
use miden_protocol::account::AccountId;
use miden_protocol::block::BlockNumber;
use miden_protocol::note::Nullifier;
use miden_protocol::transaction::{TransactionHeader, TransactionId};

use super::TransactionUpdates;
use crate::transaction::{DiscardCause, TransactionRecord, TransactionStatus};

/// Contains transaction changes to apply to the store.
///
/// The tracker holds the pending and the stale transactions. Only a pending transaction is applied
/// to its account.
#[derive(Default)]
pub struct TransactionUpdateTracker {
    /// Tracked transactions with their current status.
    transactions: BTreeMap<TransactionId, TransactionRecord>,
    /// Status that each tracked transaction had when the sync started.
    initial_statuses: BTreeMap<TransactionId, TransactionStatus>,
    /// Nullifier-to-account mappings from transactions by tracked accounts that the client does not
    /// hold as the consumer of their input notes.
    external_nullifier_accounts: BTreeMap<Nullifier, AccountId>,
    /// Final account states of the transactions that the chain included in this sync.
    included_states: BTreeSet<(AccountId, Word)>,
    /// Committed transactions whose account change the store must apply again, in order.
    reapplied: Vec<TransactionId>,
}

impl TransactionUpdateTracker {
    /// Creates a new [`TransactionUpdateTracker`]
    pub fn new(transactions: Vec<TransactionRecord>) -> Self {
        let initial_statuses = transactions.iter().map(|tx| (tx.id, tx.status.clone())).collect();
        let transactions =
            transactions.into_iter().map(|tx| (tx.id, tx)).collect::<BTreeMap<_, _>>();

        Self {
            transactions,
            initial_statuses,
            external_nullifier_accounts: BTreeMap::new(),
            included_states: BTreeSet::new(),
            reapplied: Vec::new(),
        }
    }

    /// Consumes the tracker and returns the transactions that need a store write.
    pub fn into_transaction_updates(self) -> TransactionUpdates {
        let Self {
            transactions,
            mut initial_statuses,
            included_states,
            reapplied,
            ..
        } = self;

        let records = transactions.into_values().map(|transaction| {
            let initial_status = initial_statuses
                .remove(&transaction.id)
                .expect("each tracked transaction has an initial status");
            (transaction, initial_status)
        });

        TransactionUpdates::new(records)
            .without_undo_of(&included_states)
            .with_reapplied_transactions(reapplied)
    }

    /// Returns a reference to committed transactions.
    pub fn committed_transactions(&self) -> impl Iterator<Item = &TransactionRecord> {
        self.transactions
            .values()
            .filter(|tx| matches!(tx.status, TransactionStatus::Committed { .. }))
    }

    /// Returns a reference to discarded transactions.
    pub fn discarded_transactions(&self) -> impl Iterator<Item = &TransactionRecord> {
        self.transactions
            .values()
            .filter(|tx| matches!(tx.status, TransactionStatus::Discarded(_)))
    }

    /// Returns the stale and the discarded transactions. Their input notes are free.
    pub fn released_transactions(&self) -> impl Iterator<Item = &TransactionRecord> {
        self.transactions.values().filter(|tx| {
            matches!(tx.status, TransactionStatus::Stale | TransactionStatus::Discarded(_))
        })
    }

    /// Returns a mutable reference to the transactions in the tracker that are not final.
    fn mutable_open_transactions(&mut self) -> impl Iterator<Item = &mut TransactionRecord> {
        self.transactions.values_mut().filter(|tx| !tx.status.is_final())
    }

    /// Returns a mutable reference to pending transactions in the tracker.
    fn mutable_pending_transactions(&mut self) -> impl Iterator<Item = &mut TransactionRecord> {
        self.transactions
            .values_mut()
            .filter(|tx| matches!(tx.status, TransactionStatus::Pending))
    }

    /// Returns the account ID that consumed the given nullifier in an external transaction, if
    /// available.
    pub fn external_nullifier_account(&self, nullifier: &Nullifier) -> Option<AccountId> {
        self.external_nullifier_accounts.get(nullifier).copied()
    }

    /// Applies the necessary state transitions to the [`TransactionUpdateTracker`] when a
    /// transaction is included in a block.
    ///
    /// The included transaction is matched to a local transaction by its ID only. The node reports
    /// the original transaction ID, so a record with an unknown ID is an external transaction of a
    /// tracked account.
    ///
    /// A stale transaction released its input notes, so the consumer of these notes is recorded by
    /// account, like for an external transaction.
    pub fn apply_transaction_inclusion(
        &mut self,
        block_num: BlockNumber,
        header: &TransactionHeader,
        timestamp: u64,
    ) {
        let account_id = header.account_id();
        self.included_states.insert((account_id, header.final_state_commitment()));

        if let Some(transaction) = self.transactions.get_mut(&header.id()) {
            let was_stale = transaction.status == TransactionStatus::Stale;
            transaction.commit_transaction(block_num, timestamp);
            if !was_stale {
                return;
            }
        }

        // The client does not hold a local transaction as the consumer of these notes. Record the
        // nullifier→account mappings so we can attribute note consumption to tracked accounts
        // during nullifier processing.
        for commitment in header.input_notes().iter() {
            self.external_nullifier_accounts.insert(commitment.nullifier(), account_id);
        }
    }

    /// Discards the other local transactions that start from the account state that the included
    /// transaction changed. They can never commit.
    ///
    /// Call this after [`Self::apply_transaction_inclusion`] ran for every included transaction, so
    /// that a transaction included in the same sync is committed and not discarded.
    pub fn apply_consumed_account_state(&mut self, header: &TransactionHeader) {
        if header.initial_state_commitment() == header.final_state_commitment() {
            return;
        }

        let account_id = header.account_id();
        let consumed_state = header.initial_state_commitment();
        let included_id = header.id();
        self.discard_transaction_with_predicate(
            |transaction| {
                transaction.id != included_id
                    && transaction.details.account_id == account_id
                    && transaction.details.init_account_state == consumed_state
            },
            DiscardCause::Superseded,
        );
    }

    /// Applies the necessary state transitions to the [`TransactionUpdateTracker`] when a the sync
    /// height of the client is updated. This may result in stale or expired transactions.
    ///
    /// An expired transaction is discarded. A transaction that stayed pending for more than
    /// `tx_discard_delta` blocks becomes stale, because the network can still include it.
    pub fn apply_sync_height_update(
        &mut self,
        new_sync_height: BlockNumber,
        tx_discard_delta: Option<u32>,
    ) {
        // NOTE: we check for <= new_sync height because at this point we would have committed the
        // transaction otherwise
        self.discard_transaction_with_predicate(
            |transaction| transaction.details.expiration_block_num <= new_sync_height,
            DiscardCause::Expired,
        );

        if let Some(tx_discard_delta) = tx_discard_delta {
            self.mark_stale_with_predicate(|transaction| {
                transaction.details.submission_height
                    < new_sync_height.checked_sub(tx_discard_delta).unwrap_or_default()
            });
        }
    }

    /// Applies the necessary state transitions to the [`TransactionUpdateTracker`] when a note is
    /// nullified. this may result in transactions being discarded because they were processing the
    /// nullified note.
    pub fn apply_input_note_nullified(&mut self, input_note_nullifier: Nullifier) {
        self.discard_transaction_with_predicate(
            |transaction| {
                // Check if the note was an input of a local transaction that didn't end up being
                // committed so it should be discarded
                transaction
                    .details
                    .input_note_nullifiers
                    .contains(&input_note_nullifier.as_word())
            },
            DiscardCause::InputConsumed,
        );
    }

    /// Discards the local transaction that produced this now-superseded account state.
    pub fn apply_superseded_account_state(&mut self, superseded_account_state: Word) {
        self.discard_transaction_with_predicate(
            |transaction| transaction.details.final_account_state == superseded_account_state,
            DiscardCause::Superseded,
        );
    }

    /// Discards transactions that have the same initial account state as the provided one.
    pub fn apply_invalid_initial_account_state(&mut self, invalid_account_state: Word) {
        self.discard_transaction_with_predicate(
            |transaction| transaction.details.init_account_state == invalid_account_state,
            DiscardCause::DiscardedInitialState,
        );
    }

    /// Marks the transactions of `account_id` that were stale and committed in this sync for
    /// re-application, if their account states form a chain that ends at `network_commitment`.
    /// Returns `false` and marks nothing if there is no such chain.
    ///
    /// The chain starts after the last state that the account already holds from another
    /// transaction with the same final state.
    ///
    /// The store checks that the chain starts at the local account state.
    pub fn reapply_promoted_transactions(
        &mut self,
        account_id: AccountId,
        network_commitment: Word,
    ) -> bool {
        let mut chain = Vec::new();
        let mut state = network_commitment;
        while let Some(promoted) = self.transactions.values().find(|transaction| {
            transaction.details.account_id == account_id
                && self.initial_statuses.get(&transaction.id) == Some(&TransactionStatus::Stale)
                && matches!(transaction.status, TransactionStatus::Committed { .. })
                && transaction.details.final_account_state == state
                && transaction.details.init_account_state != state
                && !self.is_applied_state(account_id, state)
        }) {
            chain.push(promoted.id);
            state = promoted.details.init_account_state;
        }

        chain.reverse();
        let found = !chain.is_empty();
        self.reapplied.extend(chain);
        found
    }

    /// Returns `true` if the account held `state` when the sync started, from a transaction of this
    /// tracker.
    fn is_applied_state(&self, account_id: AccountId, state: Word) -> bool {
        self.transactions.values().any(|transaction| {
            transaction.details.account_id == account_id
                && transaction.details.final_account_state == state
                && self.initial_statuses.get(&transaction.id) == Some(&TransactionStatus::Pending)
        })
    }

    /// Returns the account state that is left after the store undoes the transactions of this sync,
    /// and the number of undone transactions. `local_state` is the account state when the sync
    /// started.
    pub fn account_state_after_undo(
        &self,
        account_id: AccountId,
        local_state: Word,
    ) -> (Word, u64) {
        let mut state = local_state;
        let mut num_undone = 0;
        while !self.included_states.contains(&(account_id, state))
            && let Some(undone) = self.transactions.values().find(|transaction| {
                transaction.details.account_id == account_id
                    && transaction.details.final_account_state == state
                    && transaction.details.init_account_state != state
                    && self.initial_statuses.get(&transaction.id)
                        == Some(&TransactionStatus::Pending)
                    && matches!(
                        transaction.status,
                        TransactionStatus::Stale | TransactionStatus::Discarded(_)
                    )
            })
        {
            state = undone.details.init_account_state;
            num_undone += 1;
        }
        (state, num_undone)
    }

    /// Returns `true` if a transaction with the given status changes its account to `state`.
    fn has_transaction_to_state(&self, state: Word, status: &TransactionStatus) -> bool {
        self.transactions.values().any(|transaction| {
            transaction.status == *status
                && transaction.details.final_account_state == state
                && transaction.details.init_account_state != state
        })
    }

    /// Discards the transactions that match the predicate, and the transactions that start from
    /// their final account states.
    ///
    /// A final state stays valid if the chain included it or if a pending transaction also gives
    /// it. If only a stale transaction gives it, the transactions that start from it become stale.
    fn discard_transaction_with_predicate<F>(&mut self, predicate: F, discard_cause: DiscardCause)
    where
        F: Fn(&TransactionRecord) -> bool,
    {
        let mut new_invalid_account_states = vec![];

        for transaction in self.mutable_open_transactions() {
            // Discard transactions, and also push the invalid account state if the transaction got
            // correctly discarded
            // NOTE: previous updates in a chain of state syncs could have committed a transaction,
            // so we need to check that `discard_transaction` returns `true` here (aka, it got
            // discarded from a valid state)
            if predicate(transaction)
                && transaction.discard_transaction(discard_cause)
                && transaction.details.init_account_state != transaction.details.final_account_state
            {
                new_invalid_account_states.push((
                    transaction.details.account_id,
                    transaction.details.final_account_state,
                ));
            }
        }

        for (account_id, state) in new_invalid_account_states {
            if self.included_states.contains(&(account_id, state))
                || self.has_transaction_to_state(state, &TransactionStatus::Pending)
            {
                continue;
            }

            if self.has_transaction_to_state(state, &TransactionStatus::Stale) {
                self.mark_stale_with_predicate(|transaction| {
                    transaction.details.init_account_state == state
                });
            } else {
                self.apply_invalid_initial_account_state(state);
            }
        }
    }

    /// Marks the pending transactions that match the predicate as stale, and the pending
    /// transactions that start from their final account states.
    fn mark_stale_with_predicate<F>(&mut self, predicate: F)
    where
        F: Fn(&TransactionRecord) -> bool,
    {
        let mut removed_account_states = vec![];

        for transaction in self.mutable_pending_transactions() {
            if predicate(transaction)
                && transaction.mark_stale()
                && transaction.details.init_account_state != transaction.details.final_account_state
            {
                removed_account_states.push(transaction.details.final_account_state);
            }
        }

        while let Some(state) = removed_account_states.pop() {
            for transaction in self.mutable_pending_transactions() {
                if transaction.details.init_account_state == state
                    && transaction.mark_stale()
                    && transaction.details.final_account_state != state
                {
                    removed_account_states.push(transaction.details.final_account_state);
                }
            }
        }
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_protocol::Felt;
    use miden_protocol::testing::account_id::ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE;
    use miden_protocol::transaction::{
        InputNoteCommitment,
        InputNotes,
        RawOutputNotes,
        TransactionCodePatch,
    };

    use super::*;
    use crate::transaction::TransactionDetails;

    fn account_id() -> AccountId {
        ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE.try_into().unwrap()
    }

    fn word(n: u64) -> Word {
        Word::from([
            Felt::new_unchecked(n),
            Felt::new_unchecked(0),
            Felt::new_unchecked(0),
            Felt::new_unchecked(0),
        ])
    }

    // TRANSACTION INCLUSION TESTS
    // --------------------------------------------------------------------------------------------

    fn transaction_header(init_state: u64, final_state: u64, nullifier: u64) -> TransactionHeader {
        let input_notes = InputNotes::new_unchecked(vec![InputNoteCommitment::from(
            Nullifier::from_raw(word(nullifier)),
        )]);

        TransactionHeader::new(
            account_id(),
            word(init_state),
            word(final_state),
            input_notes,
            vec![],
            Word::empty(),
            TransactionCodePatch::default().commitment(),
        )
        .unwrap()
    }

    fn pending_transaction(init_state: u64, final_state: u64, nullifier: u64) -> TransactionRecord {
        let id = transaction_header(init_state, final_state, nullifier).id();
        let details = TransactionDetails {
            account_id: account_id(),
            init_account_state: word(init_state),
            final_account_state: word(final_state),
            input_note_nullifiers: vec![word(nullifier)],
            output_notes: RawOutputNotes::new(vec![]).unwrap(),
            block_num: BlockNumber::from(1u32),
            submission_height: BlockNumber::from(1u32),
            expiration_block_num: BlockNumber::from(100u32),
            creation_timestamp: 0,
        };

        TransactionRecord::new(id, details, None, TransactionStatus::Pending)
    }

    fn stale_transaction(init_state: u64, final_state: u64, nullifier: u64) -> TransactionRecord {
        let mut record = pending_transaction(init_state, final_state, nullifier);
        record.status = TransactionStatus::Stale;
        record
    }

    fn status_of(tracker: &TransactionUpdateTracker, id: TransactionId) -> TransactionStatus {
        tracker.transactions[&id].status.clone()
    }

    /// An included transaction with an unknown ID is external, even when it shares the account and
    /// the initial and final states with a local pending transaction. The local transaction can
    /// never commit, because the included transaction changed the account from the same state.
    #[test]
    fn inclusion_with_unknown_id_supersedes_the_local_transaction_from_the_same_state() {
        let local = pending_transaction(10, 11, 1);
        let local_id = local.id;
        let mut tracker = TransactionUpdateTracker::new(vec![local]);

        let included = transaction_header(10, 11, 2);
        assert_ne!(included.id(), local_id);
        tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &included, 0);
        tracker.apply_consumed_account_state(&included);

        assert!(tracker.committed_transactions().next().is_none());
        assert_eq!(
            status_of(&tracker, local_id),
            TransactionStatus::Discarded(DiscardCause::Superseded)
        );
        assert_eq!(
            tracker.external_nullifier_account(&Nullifier::from_raw(word(2))),
            Some(account_id())
        );
    }

    /// An included transaction that does not change the account state leaves the local transactions
    /// from that state open.
    #[test]
    fn inclusion_without_a_state_change_supersedes_nothing() {
        let local = pending_transaction(10, 11, 1);
        let local_id = local.id;
        let mut tracker = TransactionUpdateTracker::new(vec![local]);

        let included = transaction_header(10, 10, 2);
        tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &included, 0);
        tracker.apply_consumed_account_state(&included);

        assert_eq!(status_of(&tracker, local_id), TransactionStatus::Pending);
    }

    // STALE TRANSACTION TESTS
    // --------------------------------------------------------------------------------------------

    /// A transaction that stays pending for too many blocks becomes stale and is not discarded. A
    /// pending transaction that starts from its final state becomes stale too. The store must undo
    /// the account states of both.
    #[test]
    fn old_pending_transaction_becomes_stale_with_its_descendants() {
        let parent = pending_transaction(10, 11, 1);
        let mut child = pending_transaction(11, 12, 2);
        child.details.submission_height = BlockNumber::from(40u32);
        let unrelated = {
            let mut record = pending_transaction(20, 21, 3);
            record.details.submission_height = BlockNumber::from(40u32);
            record
        };
        let (parent_id, child_id, unrelated_id) = (parent.id, child.id, unrelated.id);
        let mut tracker = TransactionUpdateTracker::new(vec![parent, child, unrelated]);

        tracker.apply_sync_height_update(BlockNumber::from(50u32), Some(20));

        assert_eq!(status_of(&tracker, parent_id), TransactionStatus::Stale);
        assert_eq!(status_of(&tracker, child_id), TransactionStatus::Stale);
        assert_eq!(status_of(&tracker, unrelated_id), TransactionStatus::Pending);

        let updates = tracker.into_transaction_updates();
        assert_eq!(updates.stale_transactions().count(), 2);
        assert_eq!(updates.discarded_transactions().count(), 0);
        let mut undone = updates.undone_account_states().to_vec();
        undone.sort();
        assert_eq!(undone, vec![(account_id(), word(11)), (account_id(), word(12))]);
    }

    /// A stale transaction commits when the chain includes it. Its input notes are attributed to
    /// the account, because the client released them when the transaction became stale.
    #[test]
    fn included_stale_transaction_commits() {
        let stale = stale_transaction(10, 11, 1);
        let stale_id = stale.id;
        let mut tracker = TransactionUpdateTracker::new(vec![stale]);

        let included = transaction_header(10, 11, 1);
        assert_eq!(included.id(), stale_id);
        tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &included, 3);
        tracker.apply_consumed_account_state(&included);

        assert_eq!(
            status_of(&tracker, stale_id),
            TransactionStatus::Committed {
                block_number: BlockNumber::from(5u32),
                commit_timestamp: 3,
            }
        );
        assert_eq!(
            tracker.external_nullifier_account(&Nullifier::from_raw(word(1))),
            Some(account_id())
        );

        // The account does not hold the change of a stale transaction, so there is nothing to undo.
        let updates = tracker.into_transaction_updates();
        assert_eq!(updates.committed_transactions().count(), 1);
        assert!(updates.undone_account_states().is_empty());
    }

    /// A stale transaction that expires is discarded. The store already removed its account change,
    /// so it must not undo the account state again.
    #[test]
    fn expired_stale_transaction_is_discarded_without_an_undo() {
        let mut stale = stale_transaction(10, 11, 1);
        stale.details.expiration_block_num = BlockNumber::from(30u32);
        let stale_id = stale.id;
        let mut tracker = TransactionUpdateTracker::new(vec![stale]);

        tracker.apply_sync_height_update(BlockNumber::from(30u32), Some(20));

        assert_eq!(
            status_of(&tracker, stale_id),
            TransactionStatus::Discarded(DiscardCause::Expired)
        );
        let updates = tracker.into_transaction_updates();
        assert_eq!(updates.discarded_transactions().count(), 1);
        assert!(updates.undone_account_states().is_empty());
    }

    /// A pending transaction that is both too old and expired is discarded, because expiration is
    /// final. The store undoes its account state one time.
    #[test]
    fn expired_pending_transaction_is_discarded_and_not_stale() {
        let mut pending = pending_transaction(10, 11, 1);
        pending.details.expiration_block_num = BlockNumber::from(30u32);
        let pending_id = pending.id;
        let mut tracker = TransactionUpdateTracker::new(vec![pending]);

        tracker.apply_sync_height_update(BlockNumber::from(50u32), Some(20));

        assert_eq!(
            status_of(&tracker, pending_id),
            TransactionStatus::Discarded(DiscardCause::Expired)
        );
        let updates = tracker.into_transaction_updates();
        assert_eq!(updates.undone_account_states(), &[(account_id(), word(11))]);
    }

    /// A stale transaction is discarded when another transaction consumes one of its input notes.
    #[test]
    fn nullified_input_discards_a_stale_transaction() {
        let stale = stale_transaction(10, 11, 1);
        let stale_id = stale.id;
        let mut tracker = TransactionUpdateTracker::new(vec![stale]);

        tracker.apply_input_note_nullified(Nullifier::from_raw(word(1)));

        assert_eq!(
            status_of(&tracker, stale_id),
            TransactionStatus::Discarded(DiscardCause::InputConsumed)
        );
    }

    /// A stale transaction expires while a pending transaction with the same final state is
    /// applied. The transaction that starts from that state stays open.
    #[test]
    fn discard_keeps_the_children_of_an_equal_pending_transaction() {
        let mut stale = stale_transaction(10, 11, 1);
        stale.details.expiration_block_num = BlockNumber::from(30u32);
        let retry = pending_transaction(10, 11, 2);
        let child = pending_transaction(11, 12, 3);
        let (stale_id, retry_id, child_id) = (stale.id, retry.id, child.id);
        let mut tracker = TransactionUpdateTracker::new(vec![stale, retry, child]);

        tracker.apply_sync_height_update(BlockNumber::from(30u32), None);

        assert_eq!(
            status_of(&tracker, stale_id),
            TransactionStatus::Discarded(DiscardCause::Expired)
        );
        assert_eq!(status_of(&tracker, retry_id), TransactionStatus::Pending);
        assert_eq!(status_of(&tracker, child_id), TransactionStatus::Pending);
        assert!(tracker.into_transaction_updates().undone_account_states().is_empty());
    }

    /// A pending transaction is discarded and only a stale transaction has the same final state.
    /// The account loses that state, so the child becomes stale. It can commit if the stale parent
    /// commits.
    #[test]
    fn discard_makes_the_children_stale_if_only_a_stale_transaction_gives_their_state() {
        let stale = stale_transaction(10, 11, 1);
        let retry = pending_transaction(10, 11, 2);
        let child = pending_transaction(11, 12, 3);
        let (stale_id, child_id) = (stale.id, child.id);
        let mut tracker = TransactionUpdateTracker::new(vec![stale, retry, child]);

        tracker.apply_input_note_nullified(Nullifier::from_raw(word(2)));

        assert_eq!(status_of(&tracker, stale_id), TransactionStatus::Stale);
        assert_eq!(status_of(&tracker, child_id), TransactionStatus::Stale);
        let mut undone = tracker.into_transaction_updates().undone_account_states().to_vec();
        undone.sort();
        assert_eq!(undone, vec![(account_id(), word(11)), (account_id(), word(12))]);
    }

    /// A transaction that does not change the account state expires or becomes stale. The state is
    /// still valid, so the other transactions from it stay open and the store undoes nothing.
    #[test]
    fn transaction_without_a_state_change_does_not_affect_other_transactions() {
        for tx_discard_delta in [None, Some(20)] {
            let mut old = pending_transaction(10, 10, 1);
            if tx_discard_delta.is_none() {
                old.details.expiration_block_num = BlockNumber::from(50u32);
            }
            let mut other = pending_transaction(10, 11, 2);
            other.details.submission_height = BlockNumber::from(40u32);
            let (old_id, other_id) = (old.id, other.id);
            let mut tracker = TransactionUpdateTracker::new(vec![old, other]);

            tracker.apply_sync_height_update(BlockNumber::from(50u32), tx_discard_delta);

            assert_ne!(status_of(&tracker, old_id), TransactionStatus::Pending);
            assert_eq!(status_of(&tracker, other_id), TransactionStatus::Pending);
            assert!(tracker.into_transaction_updates().undone_account_states().is_empty());
        }
    }

    // RE-APPLICATION TESTS
    // --------------------------------------------------------------------------------------------

    /// A stale transaction commits while a pending transaction from the same state is applied to
    /// the account. The pending transaction is superseded and undone. The committed transaction
    /// then leads from the restored account state to the network state, so it is re-applied.
    #[test]
    fn promoted_transaction_is_reapplied_after_the_superseded_one_is_undone() {
        let stale = stale_transaction(10, 11, 1);
        let pending = pending_transaction(10, 12, 2);
        let (stale_id, pending_id) = (stale.id, pending.id);
        let mut tracker = TransactionUpdateTracker::new(vec![stale, pending]);

        let included = transaction_header(10, 11, 1);
        tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &included, 0);
        tracker.apply_consumed_account_state(&included);
        assert_eq!(
            status_of(&tracker, pending_id),
            TransactionStatus::Discarded(DiscardCause::Superseded)
        );

        assert!(tracker.reapply_promoted_transactions(account_id(), word(11)));

        let updates = tracker.into_transaction_updates();
        assert_eq!(updates.reapplied_transactions(), &[stale_id]);
        assert_eq!(updates.undone_account_states(), &[(account_id(), word(12))]);
    }

    /// Two stale transactions in a chain commit in the same sync. Both are re-applied in the order
    /// of the account states.
    #[test]
    fn promoted_chain_is_reapplied_in_state_order() {
        let second = stale_transaction(11, 12, 2);
        let first = stale_transaction(10, 11, 1);
        let (first_id, second_id) = (first.id, second.id);
        let mut tracker = TransactionUpdateTracker::new(vec![second, first]);

        for header in [transaction_header(10, 11, 1), transaction_header(11, 12, 2)] {
            tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &header, 0);
        }

        assert!(tracker.reapply_promoted_transactions(account_id(), word(12)));
        let updates = tracker.into_transaction_updates();
        assert_eq!(updates.reapplied_transactions(), &[first_id, second_id]);
    }

    /// The committed transactions do not explain the network state, because another party also
    /// changed the account. Nothing is re-applied, so the account is locked.
    #[test]
    fn promoted_transaction_is_not_reapplied_if_the_network_state_differs() {
        let stale = stale_transaction(10, 11, 1);
        let mut tracker = TransactionUpdateTracker::new(vec![stale]);

        let included = transaction_header(10, 11, 1);
        tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &included, 0);

        assert!(!tracker.reapply_promoted_transactions(account_id(), word(13)));
        assert!(tracker.into_transaction_updates().reapplied_transactions().is_empty());
    }
}
