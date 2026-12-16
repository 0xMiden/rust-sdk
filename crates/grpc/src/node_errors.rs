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
use tonic::Status;
use tonic_types::StatusExt;

use crate::generated::node::v2::ErrorReason;

const NODE_ERROR_DOMAIN: &str = "miden.node.v2.NodeService";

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
    status: &Status,
) -> Option<EndpointError> {
    match version {
        ApiVersion::V1 => parse_node_error(endpoint, status.details(), status.message()),
        ApiVersion::V2 => parse_v2_node_error(endpoint, status),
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
        // These endpoints have no typed v1 errors.
        RpcEndpoint::Status
        | RpcEndpoint::GetTransactionsById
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

/// Decode the node's `google.rpc.ErrorInfo`. Keep the gRPC status for unknown reasons and domains.
fn parse_v2_node_error(endpoint: RpcEndpoint, status: &Status) -> Option<EndpointError> {
    use ErrorReason as Reason;
    use RpcEndpoint as Endpoint;

    let info = status.get_details_error_info()?;
    if info.domain != NODE_ERROR_DOMAIN {
        return None;
    }
    let reason = Reason::from_str_name(&info.reason)?;
    Some(match (endpoint, reason) {
        (Endpoint::SubmitProvenTx | Endpoint::SubmitProvenBatch, reason) => {
            use AddTransactionError as Error;

            let error = match reason {
                Reason::InternalError => Error::Internal,
                Reason::TransactionExpired => Error::Expired,
                Reason::TransactionStateConflict | Reason::AccountCommitmentMismatch => {
                    Error::StateConflict { message: status.message().into() }
                },
                Reason::TransactionAuthenticationFailed => {
                    Error::AuthenticationFailed { message: status.message().into() }
                },
                Reason::MempoolCapacityExceeded => Error::CapacityExceeded,
                Reason::MissingFee => Error::MissingFee,
                Reason::InvalidFeeAsset => Error::InvalidFeeAsset,
                Reason::InflightFeeNote => Error::ConsumesInflightFeeNotes,
                _ => return None,
            };
            error.into()
        },
        (Endpoint::GetBlockHeaderByNumber, Reason::InternalError) => {
            GetBlockHeaderError::Internal.into()
        },
        (Endpoint::GetBlockByNumber, Reason::InternalError) => {
            GetBlockByNumberError::Internal.into()
        },
        (Endpoint::GetNotesById, Reason::InternalError) => GetNotesByIdError::Internal.into(),
        (Endpoint::GetNoteScriptByRoot, Reason::InternalError) => {
            GetNoteScriptByRootError::Internal.into()
        },
        (Endpoint::GetTransactionsById, Reason::InternalError) => {
            GetTransactionsByIdError::Internal.into()
        },
        (Endpoint::GetTransactionsById, Reason::MissingTarget) => {
            GetTransactionsByIdError::MissingTarget.into()
        },
        (Endpoint::GetTransactionsById, Reason::FutureTarget) => {
            GetTransactionsByIdError::FutureTarget.into()
        },
        (Endpoint::SyncChainMmr, Reason::InternalError) => SyncChainMmrError::Internal.into(),
        (Endpoint::SyncChainMmr, Reason::FutureTarget) => SyncChainMmrError::FutureBlock.into(),
        (Endpoint::SyncNotes, Reason::InternalError) => NoteSyncError::Internal.into(),
        (Endpoint::SyncNotes, Reason::FutureTarget) => NoteSyncError::FutureBlock.into(),
        (Endpoint::SyncNotes, Reason::InvalidRange) => NoteSyncError::InvalidBlockRange.into(),
        (Endpoint::SyncNullifiers, Reason::InternalError) => SyncNullifiersError::Internal.into(),
        (Endpoint::SyncNullifiers, Reason::FutureTarget) => SyncNullifiersError::FutureBlock.into(),
        (Endpoint::SyncNullifiers, Reason::InvalidRange) => {
            SyncNullifiersError::InvalidBlockRange.into()
        },
        (Endpoint::SyncNullifiers, Reason::InvalidPrefixLength) => {
            SyncNullifiersError::InvalidPrefixLength.into()
        },
        (Endpoint::SyncTransactions, Reason::InternalError) => {
            SyncTransactionsError::Internal.into()
        },
        (Endpoint::SyncTransactions, Reason::FutureTarget) => {
            SyncTransactionsError::FutureBlock.into()
        },
        (Endpoint::SyncTransactions, Reason::InvalidRange) => {
            SyncTransactionsError::InvalidBlockRange.into()
        },
        (Endpoint::SyncAccountVault, Reason::InternalError) => {
            SyncAccountVaultError::Internal.into()
        },
        (Endpoint::SyncAccountVault, Reason::FutureTarget) => {
            SyncAccountVaultError::FutureBlock.into()
        },
        (Endpoint::SyncAccountVault, Reason::InvalidRange) => {
            SyncAccountVaultError::InvalidBlockRange.into()
        },
        (Endpoint::SyncAccountVault, Reason::HistoryUnavailable) => {
            SyncAccountVaultError::HistoryUnavailable.into()
        },
        (Endpoint::SyncAccountVault, Reason::AccountNotPublic) => {
            SyncAccountVaultError::AccountNotPublic.into()
        },
        (Endpoint::SyncStorageMaps, Reason::InternalError) => {
            SyncAccountStorageMapsError::Internal.into()
        },
        (Endpoint::SyncStorageMaps, Reason::FutureTarget) => {
            SyncAccountStorageMapsError::FutureBlock.into()
        },
        (Endpoint::SyncStorageMaps, Reason::InvalidRange) => {
            SyncAccountStorageMapsError::InvalidBlockRange.into()
        },
        (Endpoint::SyncStorageMaps, Reason::HistoryUnavailable) => {
            SyncAccountStorageMapsError::HistoryUnavailable.into()
        },
        (Endpoint::SyncStorageMaps, Reason::AccountNotPublic) => {
            SyncAccountStorageMapsError::AccountNotPublic.into()
        },
        _ => return None,
    })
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

    fn v2_status(domain: &str, reason: &str) -> Status {
        let details = tonic_types::ErrorDetails::with_error_info(reason, domain, []);
        Status::with_error_details(tonic::Code::OutOfRange, "message", details)
    }

    #[test]
    fn v2_unknown_or_missing_details_keep_the_grpc_status() {
        for status in [
            Status::out_of_range("plain status"),
            Status::with_details(tonic::Code::OutOfRange, "malformed", vec![3].into()),
            v2_status("another.service", "FUTURE_TARGET"),
            v2_status(NODE_ERROR_DOMAIN, "NEW_REASON"),
        ] {
            assert_eq!(parse_v2_node_error(RpcEndpoint::SyncNotes, &status), None);
        }
    }

    #[test]
    fn v2_account_sync_reasons_parse_as_typed_errors() {
        let cases = [
            (
                RpcEndpoint::SyncAccountVault,
                ErrorReason::InvalidRange,
                EndpointError::SyncAccountVault(SyncAccountVaultError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                ErrorReason::FutureTarget,
                EndpointError::SyncAccountVault(SyncAccountVaultError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                ErrorReason::HistoryUnavailable,
                EndpointError::SyncAccountVault(SyncAccountVaultError::HistoryUnavailable),
            ),
            (
                RpcEndpoint::SyncAccountVault,
                ErrorReason::AccountNotPublic,
                EndpointError::SyncAccountVault(SyncAccountVaultError::AccountNotPublic),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                ErrorReason::InvalidRange,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                ErrorReason::FutureTarget,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                ErrorReason::HistoryUnavailable,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::HistoryUnavailable),
            ),
            (
                RpcEndpoint::SyncStorageMaps,
                ErrorReason::AccountNotPublic,
                EndpointError::SyncStorageMaps(SyncAccountStorageMapsError::AccountNotPublic),
            ),
        ];

        for (endpoint, reason, expected) in cases {
            let status = v2_status(NODE_ERROR_DOMAIN, reason.as_str_name());
            assert_eq!(parse_v2_node_error(endpoint, &status), Some(expected));
        }
    }

    #[test]
    fn v2_note_nullifier_and_transaction_reasons_parse_as_typed_errors() {
        let cases = [
            (
                RpcEndpoint::SyncNotes,
                ErrorReason::InvalidRange,
                EndpointError::NoteSync(NoteSyncError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncNotes,
                ErrorReason::FutureTarget,
                EndpointError::NoteSync(NoteSyncError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncNullifiers,
                ErrorReason::InvalidRange,
                EndpointError::SyncNullifiers(SyncNullifiersError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncNullifiers,
                ErrorReason::FutureTarget,
                EndpointError::SyncNullifiers(SyncNullifiersError::FutureBlock),
            ),
            (
                RpcEndpoint::SyncNullifiers,
                ErrorReason::InvalidPrefixLength,
                EndpointError::SyncNullifiers(SyncNullifiersError::InvalidPrefixLength),
            ),
            (
                RpcEndpoint::SyncTransactions,
                ErrorReason::InvalidRange,
                EndpointError::SyncTransactions(SyncTransactionsError::InvalidBlockRange),
            ),
            (
                RpcEndpoint::SyncTransactions,
                ErrorReason::FutureTarget,
                EndpointError::SyncTransactions(SyncTransactionsError::FutureBlock),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                ErrorReason::InternalError,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::Internal),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                ErrorReason::MissingTarget,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::MissingTarget),
            ),
            (
                RpcEndpoint::GetTransactionsById,
                ErrorReason::FutureTarget,
                EndpointError::GetTransactionsById(GetTransactionsByIdError::FutureTarget),
            ),
        ];

        for (endpoint, reason, expected) in cases {
            let status = v2_status(NODE_ERROR_DOMAIN, reason.as_str_name());
            assert_eq!(parse_v2_node_error(endpoint, &status), Some(expected));
        }
    }
}
