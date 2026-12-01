//! A client for guarded multisig accounts that works with Guardian.
//!
//! Guardian keeps the state of a guarded multisig account, collects the proposals of its cosigners,
//! and can execute, prove and submit a signed proposal.

use miden_protocol::Word;
use miden_protocol::account::auth::PublicKeyCommitment;

mod errors;
#[allow(dead_code)]
mod grpc;

pub use errors::GuardedClientError;

#[allow(clippy::all, clippy::pedantic, dead_code)]
mod generated {
    tonic::include_proto!("guardian");
}

// GUARDIAN EXECUTION
// ================================================================================================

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

/// A Guardian execution of a signed proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardianExecution {
    /// The commitment of the signed transaction summary.
    pub proposal_id: Word,
    pub state: GuardianExecutionState,
}

// GUARDIAN KEY
// ================================================================================================

/// Returns the commitment of the key that the Guardian at `guardian_endpoint` signs with. A guarded
/// account stores it, so the account is built with it.
pub async fn guardian_key(
    guardian_endpoint: String,
) -> Result<PublicKeyCommitment, GuardedClientError> {
    grpc::guardian_key(guardian_endpoint).await
}
