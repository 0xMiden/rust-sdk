use miden_client_core::errors::GrpcError;
use miden_client_core::errors::node::{
    AddTransactionError,
    EndpointError,
    GetAccountError,
    GetBlockByNumberError,
    GetBlockHeaderError,
    GetNoteScriptByRootError,
    GetNotesByIdError,
    GetTransactionLogsError,
    GetTransactionsByIdError,
    NoteSyncError,
    RegisterAccountError,
    SyncAccountStorageMapsError,
    SyncAccountVaultError,
    SyncChainMmrError,
    SyncNullifiersError,
    SyncTransactionsError,
};
use miden_client_core::rpc::RpcEndpoint;

/// Node RPC API version that issued a status error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ApiVersion {
    V1,
    V2,
}

/// Parses the application-level error code into a typed error for the given endpoint and API
/// version.
///
/// Returns `None` if details are empty or if the endpoint does not define typed errors.
pub(crate) fn parse_node_error_for_version(
    version: ApiVersion,
    endpoint: RpcEndpoint,
    details: &[u8],
    message: &str,
) -> Option<EndpointError> {
    match version {
        ApiVersion::V1 => parse_node_error(endpoint, details, message),
        ApiVersion::V2 => parse_v2_node_error(endpoint, details, message),
    }
}

/// Parses the application-level error code into a typed error for the given `v1` endpoint.
///
/// Returns `None` if details are empty or if the endpoint doesn't have typed errors.
pub(crate) fn parse_node_error(
    endpoint: RpcEndpoint,
    details: &[u8],
    message: &str,
) -> Option<EndpointError> {
    let code = *details.first()?;

    match endpoint {
        RpcEndpoint::SubmitProvenTx | RpcEndpoint::SubmitProvenBatch => {
            Some(EndpointError::AddTransaction(AddTransactionError::from_code(code, message)))
        },
        RpcEndpoint::GetBlockHeaderByNumber => {
            Some(EndpointError::GetBlockHeader(GetBlockHeaderError::from_code(code, message)))
        },
        RpcEndpoint::GetBlockByNumber => {
            Some(EndpointError::GetBlockByNumber(GetBlockByNumberError::from_code(code, message)))
        },
        RpcEndpoint::SyncNotes => {
            Some(EndpointError::NoteSync(NoteSyncError::from_code(code, message)))
        },
        RpcEndpoint::SyncNullifiers => {
            Some(EndpointError::SyncNullifiers(SyncNullifiersError::from_code(code, message)))
        },
        RpcEndpoint::SyncAccountVault => {
            Some(EndpointError::SyncAccountVault(SyncAccountVaultError::from_code(code, message)))
        },
        RpcEndpoint::SyncStorageMaps => Some(EndpointError::SyncStorageMaps(
            SyncAccountStorageMapsError::from_code(code, message),
        )),
        RpcEndpoint::SyncTransactions => {
            Some(EndpointError::SyncTransactions(SyncTransactionsError::from_code(code, message)))
        },
        RpcEndpoint::GetNotesById => {
            Some(EndpointError::GetNotesById(GetNotesByIdError::from_code(code, message)))
        },
        RpcEndpoint::GetNoteScriptByRoot => Some(EndpointError::GetNoteScriptByRoot(
            GetNoteScriptByRootError::from_code(code, message),
        )),
        RpcEndpoint::GetAccount => {
            Some(EndpointError::GetAccount(GetAccountError::from_code(code, message)))
        },
        RpcEndpoint::SyncChainMmr => {
            Some(EndpointError::SyncChainMmr(SyncChainMmrError::from_code(code, message)))
        },
        RpcEndpoint::GetTransactionLogs => Some(EndpointError::GetTransactionLogs(
            GetTransactionLogsError::from_code(code, message),
        )),
        RpcEndpoint::GetTransactionsById => Some(EndpointError::GetTransactionsById(
            GetTransactionsByIdError::from_code(code, message),
        )),
        // These endpoints don't have typed errors from the node
        RpcEndpoint::Status
        | RpcEndpoint::GetCodeWitnesses
        | RpcEndpoint::GetLimits
        | RpcEndpoint::GetNetworkNoteStatus
        | RpcEndpoint::GetTransactionEncryptionKey
        | RpcEndpoint::BlockSubscription
        | RpcEndpoint::ProofSubscription
        | RpcEndpoint::RegisterAccount
        | RpcEndpoint::IsAccountAllowed
        | RpcEndpoint::IsInvitationCodeValid => None,
    }
}

/// Parses the application-level error code into a typed error for the given `v2` endpoint.
///
/// The finite `v2` synchronization streams number their codes independently of the `v1` unary
/// methods.
pub(crate) fn parse_v2_node_error(
    endpoint: RpcEndpoint,
    details: &[u8],
    message: &str,
) -> Option<EndpointError> {
    let code = *details.first()?;

    match endpoint {
        RpcEndpoint::SyncNotes => {
            Some(EndpointError::NoteSync(NoteSyncError::from_v2_code(code, message)))
        },
        RpcEndpoint::SyncNullifiers => {
            Some(EndpointError::SyncNullifiers(SyncNullifiersError::from_v2_code(code, message)))
        },
        RpcEndpoint::SyncAccountVault => Some(EndpointError::SyncAccountVault(
            SyncAccountVaultError::from_v2_code(code, message),
        )),
        RpcEndpoint::SyncStorageMaps => Some(EndpointError::SyncStorageMaps(
            SyncAccountStorageMapsError::from_v2_code(code, message),
        )),
        RpcEndpoint::SyncTransactions => Some(EndpointError::SyncTransactions(
            SyncTransactionsError::from_v2_code(code, message),
        )),
        RpcEndpoint::GetTransactionsById => Some(EndpointError::GetTransactionsById(
            GetTransactionsByIdError::from_code(code, message),
        )),
        other => parse_node_error(other, details, message),
    }
}

/// Parses the gRPC status code into a typed error for the given endpoint.
pub(crate) fn parse_status_error(
    endpoint: RpcEndpoint,
    error_kind: &GrpcError,
    message: &str,
) -> Option<EndpointError> {
    // The match is exhaustive on purpose, so a new endpoint has to be classified before it
    // compiles.
    match endpoint {
        RpcEndpoint::RegisterAccount => RegisterAccountError::from_grpc_error(error_kind, message)
            .map(EndpointError::RegisterAccount),
        RpcEndpoint::SubmitProvenTx
        | RpcEndpoint::GetBlockHeaderByNumber
        | RpcEndpoint::GetBlockByNumber
        | RpcEndpoint::SyncNotes
        | RpcEndpoint::SyncNullifiers
        | RpcEndpoint::SyncAccountVault
        | RpcEndpoint::SyncStorageMaps
        | RpcEndpoint::SyncTransactions
        | RpcEndpoint::GetNotesById
        | RpcEndpoint::GetNoteScriptByRoot
        | RpcEndpoint::GetAccount
        | RpcEndpoint::SyncChainMmr
        | RpcEndpoint::Status
        | RpcEndpoint::GetCodeWitnesses
        | RpcEndpoint::GetLimits
        | RpcEndpoint::GetNetworkNoteStatus
        | RpcEndpoint::GetTransactionEncryptionKey
        | RpcEndpoint::GetTransactionLogs
        | RpcEndpoint::GetTransactionsById
        | RpcEndpoint::BlockSubscription
        | RpcEndpoint::ProofSubscription
        | RpcEndpoint::IsAccountAllowed
        | RpcEndpoint::IsInvitationCodeValid
        | RpcEndpoint::SubmitProvenBatch => None,
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn submissions_report_code_patch_and_upgrade_errors() {
        for endpoint in [RpcEndpoint::SubmitProvenTx, RpcEndpoint::SubmitProvenBatch] {
            assert_eq!(
                parse_node_error(endpoint, &[9], "size limit exceeded"),
                Some(EndpointError::AddTransaction(AddTransactionError::CodePatchTooLarge {
                    message: "size limit exceeded".to_string(),
                }))
            );
            assert_eq!(
                parse_node_error(endpoint, &[10], "unsupported upgrade"),
                Some(EndpointError::AddTransaction(AddTransactionError::CodeUpgradeUnsupported))
            );
        }
    }

    /// `RegisterAccount` is the only endpoint that classifies a status code into a typed error. The
    /// other endpoints must return `None` for the same code, so a rejection from one of them is
    /// never reported as a registration decision.
    #[test]
    fn only_the_register_account_endpoint_classifies_a_status_code() {
        let registration =
            parse_status_error(RpcEndpoint::RegisterAccount, &GrpcError::NotFound, "unknown");

        assert!(matches!(
            registration,
            Some(EndpointError::RegisterAccount(RegisterAccountError::InvitationNotFound))
        ));

        for endpoint in [
            RpcEndpoint::GetAccount,
            RpcEndpoint::SubmitProvenTx,
            RpcEndpoint::GetNotesById,
            RpcEndpoint::Status,
        ] {
            assert!(
                parse_status_error(endpoint, &GrpcError::NotFound, "unknown").is_none(),
                "{endpoint:?} must not classify a status code"
            );
        }
    }

    /// A transport failure on the registration endpoint carries no decision about the code, so it
    /// must stay unclassified.
    #[test]
    fn a_transport_failure_on_the_registration_endpoint_stays_unclassified() {
        assert!(
            parse_status_error(
                RpcEndpoint::RegisterAccount,
                &GrpcError::Unavailable,
                "node is down"
            )
            .is_none()
        );
    }

    /// A request for a block after the chain tip must parse as `FutureBlock` on every sync
    /// endpoint.
    #[test]
    fn a_block_after_the_chain_tip_parses_as_future_block() {
        let message = "block_to (5) is greater than chain tip (4)";
        assert_eq!(
            parse_node_error(RpcEndpoint::SyncNotes, &[2], message),
            Some(EndpointError::NoteSync(NoteSyncError::FutureBlock))
        );
        assert_eq!(
            parse_node_error(RpcEndpoint::SyncChainMmr, &[2], message),
            Some(EndpointError::SyncChainMmr(SyncChainMmrError::FutureBlock))
        );
        assert_eq!(
            parse_node_error(RpcEndpoint::SyncNullifiers, &[4], message),
            Some(EndpointError::SyncNullifiers(SyncNullifiersError::FutureBlock))
        );
        assert_eq!(
            parse_node_error(RpcEndpoint::SyncAccountVault, &[4], message),
            Some(EndpointError::SyncAccountVault(SyncAccountVaultError::FutureBlock))
        );
        assert_eq!(
            parse_node_error(RpcEndpoint::SyncStorageMaps, &[5], message),
            Some(EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::FutureBlock))
        );
        assert_eq!(
            parse_node_error(RpcEndpoint::SyncTransactions, &[5], message),
            Some(EndpointError::SyncTransactions(SyncTransactionsError::FutureBlock))
        );
    }

    /// The codes of `GetTransactionLogs` must parse as the errors that the node defines for them.
    #[test]
    fn get_transaction_logs_codes_parse_as_typed_errors() {
        let parse = |code| parse_node_error(RpcEndpoint::GetTransactionLogs, &[code], "message");

        assert_eq!(
            parse(0),
            Some(EndpointError::GetTransactionLogs(GetTransactionLogsError::Internal))
        );
        assert_eq!(
            parse(1),
            Some(EndpointError::GetTransactionLogs(
                GetTransactionLogsError::DeserializationFailed
            ))
        );
        assert_eq!(
            parse(2),
            Some(EndpointError::GetTransactionLogs(GetTransactionLogsError::TransactionNotFound))
        );
        assert_eq!(
            parse(3),
            Some(EndpointError::GetTransactionLogs(GetTransactionLogsError::Unknown {
                code: 3,
                message: "message".to_string(),
            }))
        );
        assert_eq!(parse_node_error(RpcEndpoint::GetTransactionLogs, &[], "message"), None);
    }

    /// Account state `v2` streams number their error codes independently of `v1`.
    #[test]
    fn v2_account_sync_error_codes_parse_as_typed_errors() {
        let cases = [
            (
                RpcEndpoint::SyncAccountVault,
                1,
                EndpointError::SyncAccountVault(SyncAccountVaultError::DeserializationFailed),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                2,
                EndpointError::SyncAccountVault(SyncAccountVaultError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                3,
                EndpointError::SyncAccountVault(SyncAccountVaultError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                4,
                EndpointError::SyncAccountVault(SyncAccountVaultError::HistoryUnavailable),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                6,
                EndpointError::SyncAccountVault(SyncAccountVaultError::AccountNotPublic),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                1,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::DeserializationFailed),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                2,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                3,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                4,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::HistoryUnavailable),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                6,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::AccountNotPublic),
            ),
        ];

        for (endpoint, code, expected) in cases {
            assert_eq!(parse_v2_node_error(endpoint, &[code], "message"), Some(expected));
        }
    }

    /// Note, nullifier, and transaction `v2` streams parse their typed error codes.
    #[test]
    fn v2_note_nullifier_and_transaction_error_codes_parse_as_typed_errors() {
        let cases = [
            (
                RpcEndpoint::SyncNotes,
                1,
                EndpointError::NoteSync(NoteSyncError::DeserializationFailed),
            ),
            (
                RpcEndpoint::SyncNotes,
                2,
                EndpointError::NoteSync(NoteSyncError::InvalidBlockRange),
            ),
            (RpcEndpoint::SyncNotes, 3, EndpointError::NoteSync(NoteSyncError::FutureBlock)),
            (
                RpcEndpoint::SyncNullifiers,
                1,
                EndpointError::SyncNullifiers(SyncNullifiersError::DeserializationFailed),
            ),
            (
                RpcEndpoint::SyncNullifiers,
                2,
                EndpointError::SyncNullifiers(SyncNullifiersError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncNullifiers,
                3,
                EndpointError::SyncNullifiers(SyncNullifiersError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncNullifiers,
                6,
                EndpointError::SyncNullifiers(SyncNullifiersError::InvalidPrefixLength),
            ),
            (
                RpcEndpoint::SyncTransactions,
                1,
                EndpointError::SyncTransactions(SyncTransactionsError::DeserializationFailed),
            ),
            (
                RpcEndpoint::SyncTransactions,
                2,
                EndpointError::SyncTransactions(SyncTransactionsError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncTransactions,
                3,
                EndpointError::SyncTransactions(SyncTransactionsError::FutureBlock),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                0,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::Internal),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                1,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::DeserializationFailed),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                2,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::MissingTarget),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                3,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::FutureTarget),
            ),
        ];

        for (endpoint, code, expected) in cases {
            assert_eq!(parse_v2_node_error(endpoint, &[code], "message"), Some(expected));
        }
    }
}
