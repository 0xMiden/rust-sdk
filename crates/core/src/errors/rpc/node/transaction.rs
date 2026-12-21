use alloc::string::String;

use thiserror::Error;

// Error codes match `miden-node/crates/block-producer/src/errors.rs::MempoolSubmissionError`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum AddTransactionError {
    /// Internal server error (code 0)
    #[error("internal server error")]
    Internal,
    /// Transaction has expired
    #[error("transaction expired")]
    Expired,
    /// Transaction conflicts with the current state
    #[error("transaction conflicts with current state: {message}")]
    StateConflict { message: String },
    /// Mempool is at capacity
    #[error("the mempool is at capacity")]
    CapacityExceeded,
    /// Transaction does not contain a canonical fee output note
    #[error("transaction does not contain a canonical fee output note")]
    MissingFee,
    /// Transaction consumes fee notes that are not committed yet
    #[error("transaction consumes in-flight fee notes")]
    ConsumesInflightFeeNotes,
    /// Transaction fee output note contains an asset that is not the native asset
    #[error("transaction fee output note must use only the native asset")]
    InvalidFeeAsset,
    /// Batch proof ID does not match the batch ID
    #[error("batch proof ID does not match the batch ID")]
    BatchIdMismatch,
    /// Transaction authentication failed against the current state
    #[error("failed to authenticate transaction: {message}")]
    AuthenticationFailed { message: String },
    /// The code patch exceeds the size limit of the node.
    #[error("transaction code patch is too large: {message}")]
    CodePatchTooLarge { message: String },
    /// The node rejects code upgrades on existing public accounts.
    #[error("the node does not support public account code upgrades")]
    CodeUpgradeUnsupported,
    /// The node rejected the code patch. The patch exceeds the size limit of the node, or it
    /// upgrades the code of an existing public account. The `v2` API does not report which.
    #[error("the node rejected the transaction code patch")]
    InvalidCodePatch,
    /// A submitted transaction is already in the mempool. For a batch, this does not mean that the
    /// mempool holds every transaction of the batch.
    #[error("a submitted transaction is already pending")]
    AlreadyPending,
    /// The node does not hold the key that sealed the transaction inputs.
    #[error("transaction inputs were sealed with an encryption key the node does not hold")]
    EncryptionKeyUnavailable,
    /// The proof of the transaction or batch is not valid.
    #[error("the proof of the submission is not valid")]
    InvalidProof,
    /// The sealed transaction inputs are missing or empty.
    #[error("the submission does not contain valid sealed transaction inputs")]
    InvalidSealedInputs,
    /// The node does not accept submissions from the account.
    #[error("the account is not authorized to submit transactions: {message}")]
    NotAuthorized { message: String },
    /// The node does not have the reference block of the submission.
    #[error("the node does not have the reference block of the submission")]
    ReferenceBlockNotFound,
    /// The reference block commitment of the submission is not the commitment that the node has for
    /// that block.
    #[error("the reference block commitment does not match the chain of the node")]
    ReferenceCommitmentMismatch,
    /// Error code not recognized by this client version. This can happen if the node is newer than
    /// the client and has added new error variants.
    #[error("unknown error code {code}: {message}")]
    Unknown { code: u8, message: String },
}

impl AddTransactionError {
    pub fn from_code(code: u8, message: &str) -> Self {
        match code {
            0 => Self::Internal,
            1 => Self::Expired,
            2 => Self::StateConflict { message: String::from(message) },
            3 => Self::CapacityExceeded,
            4 => Self::MissingFee,
            5 => Self::ConsumesInflightFeeNotes,
            6 => Self::InvalidFeeAsset,
            7 => Self::BatchIdMismatch,
            8 => Self::AuthenticationFailed { message: String::from(message) },
            9 => Self::CodePatchTooLarge { message: String::from(message) },
            10 => Self::CodeUpgradeUnsupported,
            _ => Self::Unknown { code, message: String::from(message) },
        }
    }
}

// GET TRANSACTION LOGS ERROR
// ================================================================================================

// Error codes match `GetTransactionLogsErrorCode` in
// `miden-node/crates/rpc/src/server/api/error_codes.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GetTransactionLogsError {
    /// Internal server error (code 0)
    #[error("internal server error")]
    Internal,
    /// Failed to deserialize data
    #[error("deserialization failed")]
    DeserializationFailed,
    /// The node has no committed transaction with the requested ID for the requested account
    #[error("transaction not found for the account")]
    TransactionNotFound,
    /// Error code not recognized by this client version. This can happen if the node is newer than
    /// the client and has added new error variants.
    #[error("unknown error code {code}: {message}")]
    Unknown { code: u8, message: String },
}

impl GetTransactionLogsError {
    pub fn from_code(code: u8, message: &str) -> Self {
        match code {
            0 => Self::Internal,
            1 => Self::DeserializationFailed,
            2 => Self::TransactionNotFound,
            _ => Self::Unknown { code, message: String::from(message) },
        }
    }
}

// GET TRANSACTIONS BY ID ERROR
// ================================================================================================

/// Errors from the v2 transaction lookup stream.
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum GetTransactionsByIdError {
    #[error("internal server error")]
    Internal,
    #[error("missing target block number")]
    MissingTarget,
    #[error("requested target block is ahead of the node's chain tip")]
    FutureTarget,
}
