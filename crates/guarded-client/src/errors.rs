use miden_tx::AuthenticationError;
use thiserror::Error;

/// Errors of the Guardian client.
#[derive(Debug, Error)]
pub enum GuardedClientError {
    /// The authenticator does not hold the cosigner key.
    #[error("the authenticator does not hold the cosigner key")]
    CosignerKeyNotHeld,
    /// The cosigner key uses a signature scheme that Guardian does not read.
    #[error("the cosigner key uses a signature scheme that the client cannot send to Guardian")]
    UnsupportedKeyScheme,
    /// The authenticator failed to sign a Guardian request.
    #[error("failed to sign the Guardian request")]
    Signing(#[source] AuthenticationError),
    /// The connection to Guardian failed.
    #[error("failed to connect to Guardian")]
    Connection(#[source] tonic::transport::Error),
    /// Guardian refused the request.
    #[error("Guardian refused the request ({code}): {message}")]
    Refused {
        code: String,
        message: String,
        retryable: bool,
        retry_after_secs: Option<u64>,
    },
    /// Guardian returned a response that the client cannot read.
    #[error("Guardian returned an invalid response: {0}")]
    InvalidResponse(String),
}
