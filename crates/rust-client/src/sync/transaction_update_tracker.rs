use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;

use miden_protocol::Word;
use miden_protocol::account::AccountId;
use miden_protocol::block::BlockNumber;
use miden_protocol::note::{NoteHeader, NoteId, Nullifier};
use miden_protocol::transaction::{TransactionHeader, TransactionId};

use super::TransactionUpdates;
use crate::transaction::{DiscardCause, TransactionRecord, TransactionStatus};

/// Contains transaction changes to apply to the store.
#[derive(Default)]
pub struct TransactionUpdateTracker {
    /// Transactions that were committed in the block.
    transactions: BTreeMap<TransactionId, TransactionRecord>,
    /// Nullifier-to-account mappings from external transactions by tracked accounts.
    external_nullifier_accounts: BTreeMap<Nullifier, AccountId>,
    /// IDs of the transactions that were expected before this sync. The accounts do not hold their
    /// changes.
    initially_expected: BTreeSet<TransactionId>,
    /// Expected transactions that the sync found in a block. Each item is the provisional ID and
    /// the real ID of the transaction.
    replaced: Vec<(TransactionId, TransactionId)>,
    /// Expected transactions that an included transaction must not match.
    unmatchable: BTreeSet<TransactionId>,
}

impl TransactionUpdateTracker {
    /// Creates a new [`TransactionUpdateTracker`]
    pub fn new(transactions: Vec<TransactionRecord>) -> Self {
        let initially_expected = transactions
            .iter()
            .filter(|tx| tx.status == TransactionStatus::Expected)
            .map(|tx| tx.id)
            .collect();
        let transactions =
            transactions.into_iter().map(|tx| (tx.id, tx)).collect::<BTreeMap<_, _>>();

        Self {
            transactions,
            initially_expected,
            external_nullifier_accounts: BTreeMap::new(),
            replaced: Vec::new(),
            unmatchable: BTreeSet::new(),
        }
    }

    /// Consumes the tracker and returns the transactions that need a store write.
    pub fn into_transaction_updates(self) -> TransactionUpdates {
        let undone_account_states = self
            .discarded_transactions()
            .filter(|tx| !self.initially_expected.contains(&tx.id))
            .map(|tx| (tx.details.account_id, tx.details.final_account_state))
            .collect();
        let replaced =
            self.replaced.into_iter().map(|(provisional_id, _)| provisional_id).collect();
        TransactionUpdates::new(self.transactions.into_values())
            .with_replaced_transactions(replaced)
            .with_undone_account_states(undone_account_states)
    }

    /// Returns the expected transactions that the sync found in a block. Each item is the
    /// provisional ID and the committed record of the transaction.
    pub fn replaced_transactions(
        &self,
    ) -> impl Iterator<Item = (TransactionId, &TransactionRecord)> + '_ {
        self.replaced.iter().filter_map(|(provisional_id, real_id)| {
            self.transactions.get(real_id).map(|record| (*provisional_id, record))
        })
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

    /// Returns a mutable reference to the pending and the expected transactions in the tracker.
    fn mutable_uncommitted_transactions(&mut self) -> impl Iterator<Item = &mut TransactionRecord> {
        self.transactions.values_mut().filter(|tx| {
            matches!(tx.status, TransactionStatus::Pending | TransactionStatus::Expected)
        })
    }

    /// Returns transaction IDs of all transactions that have been updated.
    pub fn updated_transaction_ids(&self) -> impl Iterator<Item = TransactionId> {
        self.committed_transactions()
            .chain(self.discarded_transactions())
            .map(|tx| tx.id)
    }

    /// Returns the account ID that consumed the given nullifier in an external transaction, if
    /// available.
    pub fn external_nullifier_account(&self, nullifier: &Nullifier) -> Option<AccountId> {
        self.external_nullifier_accounts.get(nullifier).copied()
    }

    /// Applies the necessary state transitions to the [`TransactionUpdateTracker`] when a
    /// transaction is included in a block.
    ///
    /// The included transaction is matched to a local transaction by its ID. The node reports the
    /// original transaction ID. A transaction with an unknown ID matches an expected transaction if
    /// it has the account, the initial account state and the notes of that transaction. The
    /// expected transaction then takes the real ID and the final account state of the included
    /// transaction. Any other transaction with an unknown ID is an external transaction of a
    /// tracked account.
    ///
    /// An expected transaction can no longer commit if another transaction changes the account from
    /// its initial state, so it is discarded.
    pub fn apply_transaction_inclusion(
        &mut self,
        block_num: BlockNumber,
        header: &TransactionHeader,
        timestamp: u64,
    ) {
        let account_id = header.account_id();

        let changes_account = header.initial_state_commitment() != header.final_state_commitment();

        self.replace_expected_transaction(header);

        if let Some(transaction) = self.transactions.get_mut(&header.id()) {
            transaction.commit_transaction(block_num, timestamp);
        } else {
            // No local transaction has this ID. This is an external transaction by a tracked
            // account. Record the nullifier→account mappings so we can attribute note consumption
            // to tracked accounts during nullifier processing.
            for commitment in header.input_notes().iter() {
                self.external_nullifier_accounts.insert(commitment.nullifier(), account_id);
            }
        }

        if changes_account {
            self.discard_transaction_with_predicate(
                |transaction| {
                    transaction.status == TransactionStatus::Expected
                        && transaction.details.account_id == account_id
                        && transaction.details.init_account_state
                            == header.initial_state_commitment()
                },
                DiscardCause::Superseded,
            );
        }
    }

    /// Returns the ID of the expected transaction that `header` matches, if the transaction has no
    /// notes.
    ///
    /// Notes are unique, so they identify a transaction. Without them, the caller must check that
    /// the included transaction is the expected one.
    pub(super) fn match_without_notes(&self, header: &TransactionHeader) -> Option<TransactionId> {
        self.find_expected_transaction(header)
            .filter(|transaction| {
                transaction.details.input_note_nullifiers.is_empty()
                    && transaction.details.output_notes.is_empty()
            })
            .map(|transaction| transaction.id)
    }

    /// Prevents that an included transaction matches the expected transaction with this ID.
    pub(super) fn reject_match(&mut self, transaction_id: TransactionId) {
        self.unmatchable.insert(transaction_id);
    }

    /// Returns the expected transaction that has the account, the initial account state and the
    /// notes of `header`. An expected transaction always changes the account state.
    fn find_expected_transaction(&self, header: &TransactionHeader) -> Option<&TransactionRecord> {
        if header.initial_state_commitment() == header.final_state_commitment()
            || self.transactions.contains_key(&header.id())
        {
            return None;
        }
        self.transactions.values().find(|transaction| {
            transaction.status == TransactionStatus::Expected
                && !self.unmatchable.contains(&transaction.id)
                && transaction.details.account_id == header.account_id()
                && transaction.details.init_account_state == header.initial_state_commitment()
                && has_notes_of(transaction, header)
        })
    }

    /// Moves the expected transaction that `header` matches to the real ID of the transaction, and
    /// sets its final account state from `header`.
    ///
    /// The client knows the final account state of an expected transaction only without the fee, so
    /// the header gives the real one.
    fn replace_expected_transaction(&mut self, header: &TransactionHeader) {
        let Some(provisional_id) =
            self.find_expected_transaction(header).map(|transaction| transaction.id)
        else {
            return;
        };

        let mut transaction =
            self.transactions.remove(&provisional_id).expect("the transaction is tracked");
        transaction.id = header.id();
        transaction.details.final_account_state = header.final_state_commitment();
        self.transactions.insert(header.id(), transaction);
        self.replaced.push((provisional_id, header.id()));
    }

    /// Applies the necessary state transitions to the [`TransactionUpdateTracker`] when a the sync
    /// height of the client is updated. This may result in stale or expired transactions.
    ///
    /// An expected transaction does not become stale: the other party can execute it at any block
    /// before it expires.
    pub fn apply_sync_height_update(
        &mut self,
        new_sync_height: BlockNumber,
        tx_discard_delta: Option<u32>,
    ) {
        if let Some(tx_discard_delta) = tx_discard_delta {
            self.discard_transaction_with_predicate(
                |transaction| {
                    transaction.status != TransactionStatus::Expected
                        && transaction.details.submission_height
                            < new_sync_height.checked_sub(tx_discard_delta).unwrap_or_default()
                },
                DiscardCause::Stale,
            );
        }

        // NOTE: we check for <= new_sync height because at this point we would have committed the
        // transaction otherwise
        self.discard_transaction_with_predicate(
            |transaction| transaction.details.expiration_block_num <= new_sync_height,
            DiscardCause::Expired,
        );
    }

    /// Applies the necessary state transitions to the [`TransactionUpdateTracker`] when a note is
    /// nullified. this may result in transactions being discarded because they were processing the
    /// nullified note.
    pub fn apply_input_note_nullified(&mut self, input_note_nullifier: Nullifier) {
        self.discard_transaction_with_predicate(
            |transaction| {
                // Check if the note was being processed by a local transaction that didn't end up
                // being committed so it should be discarded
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

    /// Discards transactions that match the predicate and also applies the new invalid account
    /// states
    fn discard_transaction_with_predicate<F>(&mut self, predicate: F, discard_cause: DiscardCause)
    where
        F: Fn(&TransactionRecord) -> bool,
    {
        let mut new_invalid_account_states = vec![];

        for transaction in self.mutable_uncommitted_transactions() {
            // Discard transactions, and also push the invalid account state if the transaction got
            // correctly discarded
            // NOTE: previous updates in a chain of state syncs could have committed a transaction,
            // so we need to check that `discard_transaction` returns `true` here (aka, it got
            // discarded from a valid state)
            if predicate(transaction) && transaction.discard_transaction(discard_cause) {
                new_invalid_account_states.push(transaction.details.final_account_state);
            }
        }

        for state in new_invalid_account_states {
            self.apply_invalid_initial_account_state(state);
        }
    }
}

/// Returns `true` if the included transaction of `header` consumes the input notes of `transaction`
/// and creates all of its output notes.
///
/// The included transaction can create more output notes than the record, such as the fee note and
/// the fee sponsorship notes that the auth procedure creates after it computes the summary.
fn has_notes_of(transaction: &TransactionRecord, header: &TransactionHeader) -> bool {
    let included_nullifiers: BTreeSet<Word> =
        header.input_notes().iter().map(|note| note.nullifier().as_word()).collect();
    let nullifiers: BTreeSet<Word> =
        transaction.details.input_note_nullifiers.iter().copied().collect();
    if included_nullifiers != nullifiers {
        return false;
    }

    let included_notes: BTreeSet<NoteId> =
        header.output_notes().iter().map(NoteHeader::id).collect();
    transaction
        .details
        .output_notes
        .iter()
        .all(|note| included_notes.contains(&note.id()))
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

    /// An included transaction with an unknown ID is external, even when it shares the account and
    /// the initial and final states with a local pending transaction.
    #[test]
    fn inclusion_with_unknown_id_does_not_commit_local_transaction() {
        let local = pending_transaction(10, 11, 1);
        let local_id = local.id;
        let mut tracker = TransactionUpdateTracker::new(vec![local]);

        let included = transaction_header(10, 11, 2);
        assert_ne!(included.id(), local_id);
        tracker.apply_transaction_inclusion(BlockNumber::from(5u32), &included, 0);

        assert!(tracker.committed_transactions().next().is_none());
        assert_eq!(
            tracker.external_nullifier_account(&Nullifier::from_raw(word(2))),
            Some(account_id())
        );
    }
}
