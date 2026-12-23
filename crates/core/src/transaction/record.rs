use alloc::vec::Vec;
use core::fmt;

use miden_protocol::Word;
use miden_protocol::account::{AccountHeader, AccountId, AccountPatch};
use miden_protocol::block::BlockNumber;
use miden_protocol::transaction::{RawOutputNotes, TransactionId, TransactionScript};
use miden_protocol::utils::serde::DeserializationError;

// TRANSACTION RECORD
// ================================================================================================

/// Describes a transaction that has been executed and is being tracked on the Client.
#[derive(Debug, Clone)]
pub struct TransactionRecord {
    /// Unique identifier for the transaction.
    pub id: TransactionId,
    /// Details associated with the transaction.
    pub details: TransactionDetails,
    /// Script associated with the transaction, if no script is provided, only note scripts are
    /// executed.
    pub script: Option<TransactionScript>,
    /// Current status of the transaction.
    pub status: TransactionStatus,
}

impl TransactionRecord {
    /// Creates a new [`TransactionRecord`] instance.
    pub fn new(
        id: TransactionId,
        details: TransactionDetails,
        script: Option<TransactionScript>,
        status: TransactionStatus,
    ) -> TransactionRecord {
        TransactionRecord { id, details, script, status }
    }

    /// Updates (if necessary) the transaction status to signify that the transaction was committed.
    /// Will return true if the record was modified, false otherwise.
    pub fn commit_transaction(
        &mut self,
        commit_height: BlockNumber,
        commit_timestamp: u64,
    ) -> bool {
        match self.status {
            TransactionStatus::Pending => {
                self.status = TransactionStatus::Committed {
                    block_number: commit_height,
                    commit_timestamp,
                };
                true
            },
            // TODO: We need a better strategy here. If a transaction was discarded within this same
            // chain of updates, it would be better to pass the state to committed and then remove
            // the account invalid states and make them valid again
            TransactionStatus::Discarded(_) | TransactionStatus::Committed { .. } => false,
        }
    }

    /// Updates (if necessary) the transaction status to signify that the transaction was discarded.
    /// Will return true if the record was modified, false otherwise.
    pub fn discard_transaction(&mut self, cause: DiscardCause) -> bool {
        match self.status {
            TransactionStatus::Pending => {
                self.status = TransactionStatus::Discarded(cause);
                true
            },
            TransactionStatus::Discarded(_) | TransactionStatus::Committed { .. } => false,
        }
    }
}

/// Describes the details associated with a transaction.
#[derive(Debug, Clone)]
pub struct TransactionDetails {
    /// ID of the account that executed the transaction.
    pub account_id: AccountId,
    /// Initial state of the account before the transaction was executed.
    pub init_account_state: Word,
    /// Final state of the account after the transaction was executed.
    pub final_account_state: Word,
    /// Nullifiers of the input notes consumed in the transaction.
    pub input_note_nullifiers: Vec<Word>,
    /// Output notes generated as a result of the transaction.
    pub output_notes: RawOutputNotes,
    /// Block number for the block against which the transaction was executed.
    pub block_num: BlockNumber,
    /// Block number at which the transaction was submitted.
    pub submission_height: BlockNumber,
    /// Block number at which the transaction is set to expire.
    pub expiration_block_num: BlockNumber,
    /// Timestamp indicating when the transaction was created by the client.
    pub creation_timestamp: u64,
}

/// Represents the cause of the discarded transaction.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum DiscardCause {
    Expired,
    InputConsumed,
    DiscardedInitialState,
    Stale,
    /// Another transaction reached the same account nonce first, so this one can never commit.
    Superseded,
    /// The user discarded the transaction.
    Manual,
}

impl DiscardCause {
    pub fn from_string(cause: &str) -> Result<Self, DeserializationError> {
        match cause {
            "Expired" => Ok(DiscardCause::Expired),
            "InputConsumed" => Ok(DiscardCause::InputConsumed),
            "DiscardedInitialState" => Ok(DiscardCause::DiscardedInitialState),
            "Stale" => Ok(DiscardCause::Stale),
            "Superseded" => Ok(DiscardCause::Superseded),
            "Manual" => Ok(DiscardCause::Manual),
            _ => Err(DeserializationError::InvalidValue(format!("Invalid discard cause: {cause}"))),
        }
    }
}

impl fmt::Display for DiscardCause {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DiscardCause::Expired => write!(f, "Expired"),
            DiscardCause::InputConsumed => write!(f, "InputConsumed"),
            DiscardCause::DiscardedInitialState => write!(f, "DiscardedInitialState"),
            DiscardCause::Stale => write!(f, "Stale"),
            DiscardCause::Superseded => write!(f, "Superseded"),
            DiscardCause::Manual => write!(f, "Manual"),
        }
    }
}

/// Represents the status of a transaction.
#[derive(Debug, Clone, PartialEq)]
pub enum TransactionStatus {
    /// Transaction has been submitted but not yet committed.
    Pending,
    /// Transaction has been committed and included at the specified block number.
    Committed {
        /// Block number at which the transaction was committed.
        block_number: BlockNumber,
        /// Timestamp indicating when the transaction was committed.
        commit_timestamp: u64,
    },
    /// Transaction has been discarded and isn't included in the node.
    Discarded(DiscardCause),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransactionStatusVariant {
    Pending = 0,
    Committed = 1,
    Discarded = 2,
}

impl TransactionStatus {
    pub const fn variant(&self) -> TransactionStatusVariant {
        match self {
            TransactionStatus::Pending => TransactionStatusVariant::Pending,
            TransactionStatus::Committed { .. } => TransactionStatusVariant::Committed,
            TransactionStatus::Discarded(_) => TransactionStatusVariant::Discarded,
        }
    }
}

impl fmt::Display for TransactionStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            TransactionStatus::Pending => write!(f, "Pending"),
            TransactionStatus::Committed { block_number, .. } => {
                write!(f, "Committed (Block: {block_number})")
            },
            TransactionStatus::Discarded(cause) => write!(f, "Discarded ({cause})"),
        }
    }
}

// CONSUMER TRANSACTION
// ================================================================================================

/// The transaction of a tracked account that consumes a note.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConsumerTransaction {
    /// A transaction with a known ID.
    Known(TransactionId),
    /// The [`GuardedTransactionRecord`] of the account. Its ID is not known, and the account
    /// identifies it.
    Guarded,
}

impl ConsumerTransaction {
    /// Returns the transaction ID, or `None` for a guarded transaction.
    pub fn id(&self) -> Option<&TransactionId> {
        match self {
            Self::Known(transaction_id) => Some(transaction_id),
            Self::Guarded => None,
        }
    }
}

impl fmt::Display for ConsumerTransaction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Known(transaction_id) => write!(f, "transaction {transaction_id}"),
            Self::Guarded => write!(f, "a guarded transaction"),
        }
    }
}

// GUARDED TRANSACTION
// ================================================================================================

/// A transaction that a guardian executes and submits from its signed summary.
///
/// The client does not know the transaction ID until the sync finds the transaction in a block. So
/// the account identifies a guarded transaction, and an account has at most one. The account does
/// not hold the changes of the transaction, and the input notes of the transaction are reserved.
///
/// When the sync finds the transaction, a [`TransactionRecord`] with the transaction ID replaces
/// the guarded transaction.
#[derive(Debug, Clone)]
pub struct GuardedTransactionRecord {
    /// Details of the transaction. The final account state does not include the fee, and the
    /// submission height is the sync height at which the client saved the transaction.
    pub details: TransactionDetails,
    /// Commitment of the transaction summary that the guardian executes.
    pub summary_commitment: Word,
    /// Final account header of the transaction, without the fee.
    pub final_account_header: AccountHeader,
    /// Account change of the transaction, without the fee.
    pub account_patch: AccountPatch,
    /// Reason for which the transaction can no longer commit. `None` while the client waits for the
    /// transaction.
    pub discard_cause: Option<DiscardCause>,
}

impl GuardedTransactionRecord {
    /// Returns the ID of the account that the transaction changes.
    pub fn account_id(&self) -> AccountId {
        self.details.account_id
    }

    /// Returns `true` if the client waits for the transaction, and `false` if the transaction is
    /// discarded.
    pub fn is_waiting(&self) -> bool {
        self.discard_cause.is_none()
    }
}

/// What a sync found out about a [`GuardedTransactionRecord`].
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum GuardedOutcome {
    /// A block includes the transaction, and a [`TransactionRecord`] replaces it.
    Committed,
    /// The transaction can no longer commit.
    Discarded(DiscardCause),
}
