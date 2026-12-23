use alloc::vec::Vec;

use miden_protocol::account::{AccountHeader, AccountPatch};
use miden_protocol::block::BlockNumber;
use miden_protocol::note::{NoteDetails, NoteTag};
use miden_protocol::transaction::ExecutedTransaction;

use super::TransactionRecord;
use crate::store::NoteUpdates;
use crate::sync::NoteTagRecord;

// EXPECTED TRANSACTION STORE UPDATE
// ================================================================================================

/// The data that the store writes to save an expected transaction.
#[derive(Debug, Clone)]
pub struct ExpectedTransactionStoreUpdate {
    /// Record of the transaction, under its provisional ID.
    record: TransactionRecord,
    /// Final account header of the transaction, as far as the client knows it before the
    /// transaction commits.
    final_account_state: AccountHeader,
    /// Account change that leads to `final_account_state`.
    account_patch: AccountPatch,
    /// Note changes of the transaction.
    note_updates: NoteUpdates,
    /// New note tags to track.
    new_tags: Vec<NoteTagRecord>,
}

impl ExpectedTransactionStoreUpdate {
    /// Creates a new [`ExpectedTransactionStoreUpdate`].
    pub fn new(
        record: TransactionRecord,
        final_account_state: AccountHeader,
        account_patch: AccountPatch,
        note_updates: NoteUpdates,
        new_tags: Vec<NoteTagRecord>,
    ) -> Self {
        Self {
            record,
            final_account_state,
            account_patch,
            note_updates,
            new_tags,
        }
    }

    /// Returns the record of the transaction.
    pub fn record(&self) -> &TransactionRecord {
        &self.record
    }

    /// Returns the final account header of the transaction, as far as the client knows it before
    /// the transaction commits.
    pub fn final_account_state(&self) -> &AccountHeader {
        &self.final_account_state
    }

    /// Returns the account change that leads to [`Self::final_account_state`].
    pub fn account_patch(&self) -> &AccountPatch {
        &self.account_patch
    }

    /// Returns the note changes of the transaction.
    pub fn note_updates(&self) -> &NoteUpdates {
        &self.note_updates
    }

    /// Returns the new note tags to track.
    pub fn new_tags(&self) -> &[NoteTagRecord] {
        &self.new_tags
    }
}

// TRANSACTION STORE UPDATE
// ================================================================================================

/// Represents the changes that need to be applied to the client store as a result of a transaction
/// execution.
#[derive(Debug, Clone, PartialEq)]
pub struct TransactionStoreUpdate {
    /// Details of the executed transaction to be inserted.
    executed_transaction: ExecutedTransaction,
    /// Block number at which the transaction was submitted.
    submission_height: BlockNumber,
    /// Future notes that are expected to be created as a result of the transaction.
    future_notes: Vec<(NoteDetails, NoteTag)>,
    /// Information about note changes after the transaction execution.
    note_updates: NoteUpdates,
    /// New note tags to be tracked.
    new_tags: Vec<NoteTagRecord>,
}

impl TransactionStoreUpdate {
    /// Creates a new [`TransactionStoreUpdate`] instance populated with all relevant note data.
    ///
    /// # Arguments
    /// - `executed_transaction`: The executed transaction details.
    /// - `submission_height`: The block number at which the transaction was submitted.
    /// - `note_updates`: The note updates that need to be applied to the store after the
    ///   transaction execution.
    /// - `future_notes`: Notes expected to be received in follow-up transactions (e.g. swap
    ///   paybacks).
    /// - `new_tags`: New note tags that need to be tracked because of created notes. A tag with a
    ///   [`NoteTagSource::Account`](crate::sync::NoteTagSource::Account) source makes
    ///   [`Store::apply_transaction`](crate::store::Store::apply_transaction) fail, because the
    ///   store derives these tags from the addresses of the native accounts.
    pub fn new(
        executed_transaction: ExecutedTransaction,
        submission_height: BlockNumber,
        note_updates: NoteUpdates,
        future_notes: Vec<(NoteDetails, NoteTag)>,
        new_tags: Vec<NoteTagRecord>,
    ) -> Self {
        Self {
            executed_transaction,
            submission_height,
            future_notes,
            note_updates,
            new_tags,
        }
    }
    /// Returns the executed transaction.
    pub fn executed_transaction(&self) -> &ExecutedTransaction {
        &self.executed_transaction
    }

    /// Returns the block number at which the transaction was submitted.
    pub fn submission_height(&self) -> BlockNumber {
        self.submission_height
    }

    /// Returns the future notes that should be tracked as a result of the transaction.
    pub fn future_notes(&self) -> &[(NoteDetails, NoteTag)] {
        &self.future_notes
    }

    /// Returns the note updates that need to be applied after the transaction execution.
    pub fn note_updates(&self) -> &NoteUpdates {
        &self.note_updates
    }

    /// Returns the new tags that were created as part of the transaction.
    pub fn new_tags(&self) -> &[NoteTagRecord] {
        &self.new_tags
    }
}

// BATCH STORE UPDATE
// ================================================================================================

/// Represents the changes that need to be applied to the client store as a result of a submitted
/// transaction batch.
///
/// The store records each transaction and applies its account patch in batch order. The note
/// updates and the tags of all the transactions are merged, so the store writes each note once, in
/// its final in-batch state.
#[derive(Debug, Clone, PartialEq)]
pub struct BatchStoreUpdate {
    /// The executed transactions of the batch, in batch order.
    executed_transactions: Vec<ExecutedTransaction>,
    /// Block number at which the batch was submitted.
    submission_height: BlockNumber,
    /// Merged information about note changes after the execution of the transactions.
    note_updates: NoteUpdates,
    /// New note tags to be tracked.
    new_tags: Vec<NoteTagRecord>,
}

impl BatchStoreUpdate {
    /// Creates a new [`BatchStoreUpdate`] instance.
    pub fn new(
        executed_transactions: Vec<ExecutedTransaction>,
        submission_height: BlockNumber,
        note_updates: NoteUpdates,
        new_tags: Vec<NoteTagRecord>,
    ) -> Self {
        Self {
            executed_transactions,
            submission_height,
            note_updates,
            new_tags,
        }
    }

    /// Returns the executed transactions of the batch, in batch order.
    pub fn executed_transactions(&self) -> &[ExecutedTransaction] {
        &self.executed_transactions
    }

    /// Returns the block number at which the batch was submitted.
    pub fn submission_height(&self) -> BlockNumber {
        self.submission_height
    }

    /// Returns the merged note updates of the batch.
    pub fn note_updates(&self) -> &NoteUpdates {
        &self.note_updates
    }

    /// Returns the new tags that were created as part of the batch.
    pub fn new_tags(&self) -> &[NoteTagRecord] {
        &self.new_tags
    }
}
