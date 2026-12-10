//! The data that the guarded client reads from Guardian.

use miden_client::transaction::TransactionSummary;
use miden_protocol::Word;
use miden_protocol::account::AccountId;
use miden_protocol::account::auth::PublicKeyCommitment;
use miden_protocol::note::{NoteId, NoteType};
use serde::Deserialize;

// GUARDIAN EXECUTION
// ================================================================================================

/// A Guardian execution of a signed proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardianExecution {
    /// The commitment of the signed transaction summary.
    pub proposal_id: Word,
    pub state: GuardianExecutionState,
}

/// The state of a Guardian execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardianExecutionState {
    Pending,
    Proving,
    Submitted,
    Committed,
    Failed(ExecutionFailure),
}

/// Why a Guardian execution failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionFailure {
    /// A `GUARDIAN_EXECUTION_*` code.
    pub code: String,
    pub message: String,
    /// The details that Guardian attaches to some codes, as JSON.
    pub meta_json: Option<String>,
}

// PROPOSALS AND HISTORY
// ================================================================================================

/// A proposal of the account that Guardian has not executed or submitted yet.
#[derive(Clone, Debug)]
pub struct PendingProposal {
    /// The commitment of the transaction summary.
    pub proposal_id: Word,
    /// The account nonce after the transaction.
    pub nonce: u64,
    pub summary: TransactionSummary,
    /// The cosigner keys that signed the proposal.
    pub signers: Vec<PublicKeyCommitment>,
}

/// One page of the canonical transactions of the account, newest first.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryPage {
    pub entries: Vec<HistoryEntry>,
    /// The cursor of the next page, or `None` on the last page.
    pub next_cursor: Option<String>,
}

/// A canonical transaction of the account.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryEntry {
    /// The account nonce after the transaction.
    pub nonce: u64,
    /// When the transaction became canonical, in RFC 3339.
    pub timestamp: String,
    /// The account commitment after the transaction, if Guardian recorded it.
    pub new_commitment: Option<Word>,
    pub input_notes: Vec<HistoryNote>,
    pub output_notes: Vec<HistoryNote>,
}

/// A note that a transaction consumed or created.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HistoryNote {
    pub note_id: NoteId,
    pub note_type: NoteType,
    pub assets: Vec<HistoryAsset>,
    pub sender: Option<AccountId>,
    /// The target account of a P2ID or P2IDE note.
    pub recipient: Option<AccountId>,
}

/// An asset of a [`HistoryNote`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HistoryAsset {
    Fungible { faucet_id: AccountId, amount: u64 },
    NonFungible { faucet_id: AccountId },
}

// ABANDON
// ================================================================================================

/// Guardian's answer to a request to abandon a transaction.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct AbandonRequest {
    pub state: AbandonState,
    /// The account commitment after the transaction to abandon. Pass it to
    /// [`crate::GuardedClient::abandon_status`].
    pub commitment: Word,
}

/// The state of a request to abandon a transaction, when Guardian takes it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AbandonState {
    /// Guardian is checking that the transaction did not land.
    Pending,
    /// Guardian abandoned the transaction.
    Abandoned,
    /// Guardian released the account, but the transaction can still land.
    Retained,
}

/// How a request to abandon a transaction ended. See [`crate::GuardedClient::abandon_status`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbandonStatus {
    /// Guardian is still checking that the transaction did not land.
    Waiting,
    /// The transaction landed after all.
    Landed,
    /// Guardian abandoned the transaction, and the account is free for the next one.
    Abandoned,
    /// Guardian released the account, but the transaction can still land.
    Retained,
    /// Guardian holds no transaction or a state that the request does not explain.
    Unexpected,
}

// GUARDIAN STATUS
// ================================================================================================

/// The status of a Guardian server.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardianStatus {
    pub status: String,
    pub version: String,
    pub environment: String,
    /// Whether the server executes proposals.
    pub execution_enabled: bool,
}
