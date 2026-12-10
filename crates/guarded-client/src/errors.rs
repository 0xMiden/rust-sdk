use miden_client::ClientError;
use miden_protocol::account::AccountId;
use miden_protocol::block::BlockNumber;
use miden_tx::AuthenticationError;
use thiserror::Error;

use crate::{ExecutionFailure, MAX_DECLARED_BLOCKS};

/// Errors of a [`GuardedClient`](crate::GuardedClient).
#[derive(Debug, Error)]
pub enum GuardedClientError {
    /// The underlying client failed.
    #[error("client operation failed")]
    Client(#[from] ClientError),
    /// The client does not track the account.
    #[error("the client does not track account {0}")]
    AccountNotTracked(AccountId),
    /// The auth component of the account is not `AuthGuardedMultisig`.
    #[error("account {0} is not a guarded multisig account")]
    AccountNotGuarded(AccountId),
    /// The builder does not set a required setting.
    #[error("the builder does not set the {0}")]
    MissingSetting(&'static str),
    /// The authenticator does not hold the cosigner key.
    #[error("the authenticator does not hold the cosigner key")]
    CosignerKeyNotHeld,
    /// The cosigner key is not an approver of the account.
    #[error("the cosigner key is not an approver of the account")]
    CosignerNotApprover,
    /// The cosigner key uses a signature scheme that Guardian does not read.
    #[error("the cosigner key uses a signature scheme that the client cannot send to Guardian")]
    UnsupportedKeyScheme,
    /// The authenticator failed to sign a Guardian request.
    #[error("failed to sign the Guardian request")]
    Signing(#[source] AuthenticationError),
    /// The request does not set explicit auth args, or consumes an input note without an explicit
    /// authentication, so Guardian could compute another summary when it executes it.
    #[error("the request is not reproducible: it needs explicit auth args and input notes")]
    RequestNotReproducible,
    /// The transaction needs no signatures, so it has no summary to propose.
    #[error("the transaction needs no signatures, so it has no summary to propose")]
    NoSignaturesRequired,
    /// The auth args set no approval expiration. Guardian does not execute a proposal whose
    /// approval does not expire.
    #[error("the auth args set no approval expiration, so Guardian does not execute the proposal")]
    ApprovalExpirationMissing,
    /// The request does not declare the block that the summary binds. Guardian needs the header of
    /// that block to execute the proposal.
    #[error("the request does not declare block {0}, which the transaction summary binds")]
    BoundBlockNotDeclared(BlockNumber),
    /// The request declares more blocks than Guardian accepts.
    #[error("the request declares {0} blocks, and Guardian accepts at most {MAX_DECLARED_BLOCKS}")]
    TooManyDeclaredBlocks(usize),
    /// The transaction summary is for another account.
    #[error("the transaction summary is for account {0}, not for the account of the client")]
    SummaryAccountMismatch(AccountId),
    /// The account stores another Guardian key than the one of the Guardian that the client talks
    /// to.
    #[error("the account is guarded by another Guardian key than the one of this Guardian")]
    GuardianKeyMismatch,
    /// The transaction changes the Guardian of the account. Guardian does not execute it.
    #[error("the transaction changes the Guardian of the account, so the client must prove it")]
    GuardianSwitchExecutesLocally,
    /// The HTTP request to Guardian failed.
    #[error("failed to reach Guardian")]
    Connection(#[source] reqwest::Error),
    /// Guardian refused the request.
    #[error("Guardian refused the request ({code}): {message}")]
    Refused {
        code: String,
        message: String,
        retryable: bool,
        retry_after_secs: Option<u64>,
    },
    /// Guardian accepted the execution, and the execution failed.
    #[error("Guardian execution failed ({}): {}", .0.code, .0.message)]
    ExecutionFailed(ExecutionFailure),
    /// Guardian returned a response that the client cannot read.
    #[error("Guardian returned an invalid response: {0}")]
    InvalidResponse(String),
    /// The execution did not end before the timeout.
    #[error("the Guardian execution did not end before the timeout")]
    WaitTimedOut,
}

impl GuardedClientError {
    /// Returns the code of a Guardian refusal, which [`refusal_codes`] lists in part.
    pub fn refusal_code(&self) -> Option<&str> {
        match self {
            Self::Refused { code, .. } => Some(code),
            _ => None,
        }
    }

    /// Returns `true` if the request did not reach Guardian or Guardian was unavailable, so that
    /// retrying it later can succeed.
    pub fn is_network(&self) -> bool {
        match self {
            Self::Connection(_) => true,
            Self::Refused { code, .. } => matches!(
                code.as_str(),
                "502"
                    | "503"
                    | "504"
                    | refusal_codes::NETWORK_ERROR
                    | refusal_codes::RPC_UNAVAILABLE
            ),
            _ => false,
        }
    }
}

/// Codes of the Guardian refusals that a caller acts on.
pub mod refusal_codes {
    /// The request names a state that Guardian does not hold, for example a proposal built on a
    /// state before the latest transaction.
    pub const COMMITMENT_MISMATCH: &str = "commitment_mismatch";
    /// Another transaction of the account is pending in Guardian.
    pub const CONFLICT_PENDING_DELTA: &str = "conflict_pending_delta";
    /// Another proposal of the account is pending in Guardian.
    pub const CONFLICT_PENDING_PROPOSAL: &str = "conflict_pending_proposal";
    /// Guardian holds no transaction at the requested nonce.
    pub const DELTA_NOT_FOUND: &str = "delta_not_found";
    /// Guardian holds no proposal with the requested ID.
    pub const PROPOSAL_NOT_FOUND: &str = "proposal_not_found";
    /// The cosigner already signed the proposal.
    pub const PROPOSAL_ALREADY_SIGNED: &str = "proposal_already_signed";
    /// The proposal does not hold the signatures of enough cosigners to execute.
    pub const PROPOSAL_NOT_READY: &str = "GUARDIAN_PROPOSAL_NOT_READY";
    /// Guardian is executing another proposal of the account.
    pub const EXECUTION_CONFLICT: &str = "GUARDIAN_EXECUTION_CONFLICT";
    /// Guardian is busy and asks the client to retry later.
    pub const EXECUTION_BUSY: &str = "GUARDIAN_EXECUTION_BUSY";
    /// The transaction to abandon already landed.
    pub const CANDIDATE_LANDED: &str = "GUARDIAN_CANDIDATE_LANDED";
    /// The account is paused in Guardian.
    pub const ACCOUNT_PAUSED: &str = "GUARDIAN_ACCOUNT_PAUSED";
    /// Guardian does not know the account.
    pub const ACCOUNT_NOT_FOUND: &str = "account_not_found";
    /// Guardian could not reach the network.
    pub const NETWORK_ERROR: &str = "network_error";
    /// Guardian could not reach the node.
    pub const RPC_UNAVAILABLE: &str = "rpc_unavailable";
}
