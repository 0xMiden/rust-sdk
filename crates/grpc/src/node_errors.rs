use miden_client_core::errors::node::{
    AddTransactionError,
    EndpointError,
    GetAccountError,
    GetBlockByNumberError,
    GetBlockHeaderError,
    GetCodeWitnessesError,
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
use miden_client_core::errors::{AcceptHeaderContext, AcceptHeaderError, GrpcError};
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
        // The `v1` API reports a stale transaction encryption key only with the status code.
        ApiVersion::V1
            if matches!(endpoint, RpcEndpoint::SubmitProvenTx | RpcEndpoint::SubmitProvenBatch)
                && status.code() == tonic::Code::FailedPrecondition =>
        {
            Some(AddTransactionError::EncryptionKeyUnavailable.into())
        },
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
        | RpcEndpoint::GetAccountInfos
        | RpcEndpoint::GetAccountStorageWitnesses
        | RpcEndpoint::GetAccountVaultWitnesses
        | RpcEndpoint::GetAccountWitnesses
        | RpcEndpoint::SyncAccount
        | RpcEndpoint::GetTransactionsById
        | RpcEndpoint::GetCodeWitnesses
        | RpcEndpoint::SyncCodeRegistry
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

/// Returns the error for a `v2` call that the node rejects because of its `accept` header.
///
/// A missing genesis commitment and a genesis commitment of a different network give the same error
/// as an unsupported media type. The `v1` API reports these cases in the same way.
pub(crate) fn parse_v2_accept_header_error(
    status: &Status,
    context: AcceptHeaderContext,
) -> Option<AcceptHeaderError> {
    let info = status.get_details_error_info()?;
    if info.domain != NODE_ERROR_DOMAIN {
        return None;
    }
    match ErrorReason::from_str_name(&info.reason)? {
        ErrorReason::GenesisRequired
        | ErrorReason::GenesisMismatch
        | ErrorReason::UnsupportedAcceptMediaType => {
            Some(AcceptHeaderError::NoSupportedMediaRange(context))
        },
        ErrorReason::InvalidAcceptHeader => {
            Some(AcceptHeaderError::ParsingError(status.message().to_string()))
        },
        _ => None,
    }
}

/// Returns `true` if the node rejects a `SyncAccount` request because the account holds more
/// entries than the node sends in one response.
pub(crate) fn is_account_too_large(status: &Status) -> bool {
    status.get_details_error_info().is_some_and(|info| {
        info.domain == NODE_ERROR_DOMAIN
            && info.reason == ErrorReason::AccountTooLarge.as_str_name()
    })
}

/// Decode the node's `google.rpc.ErrorInfo`. Keep the gRPC status for unknown reasons and domains.
fn parse_v2_node_error(endpoint: RpcEndpoint, status: &Status) -> Option<EndpointError> {
    use ErrorReason::{
        AccountNotPublic,
        CodeTreeRootUnavailable,
        FutureTarget,
        HistoryUnavailable,
        InternalError,
        InvalidPrefixLength,
        InvalidRange,
        MissingTarget,
    };
    use RpcEndpoint::{
        GetAccountInfos,
        GetAccountStorageWitnesses,
        GetAccountVaultWitnesses,
        GetAccountWitnesses,
        GetBlockByNumber,
        GetBlockHeaderByNumber,
        GetCodeWitnesses,
        GetNoteScriptByRoot,
        GetNotesById,
        GetTransactionsById,
        SubmitProvenBatch,
        SubmitProvenTx,
        SyncAccount,
        SyncAccountVault,
        SyncChainMmr,
        SyncNotes,
        SyncNullifiers,
        SyncStorageMaps,
        SyncTransactions,
    };

    let info = status.get_details_error_info()?;
    if info.domain != NODE_ERROR_DOMAIN {
        return None;
    }
    let reason = ErrorReason::from_str_name(&info.reason)?;
    Some(match (endpoint, reason) {
        (SubmitProvenTx | SubmitProvenBatch, reason) => {
            let field = info.metadata.get("field").map(String::as_str);
            parse_v2_submission_error(reason, field, status.message())?.into()
        },
        (
            GetAccountInfos
            | GetAccountStorageWitnesses
            | GetAccountVaultWitnesses
            | GetAccountWitnesses
            | SyncAccount,
            reason,
        ) => parse_v2_account_error(reason)?.into(),
        (GetCodeWitnesses, InternalError) => GetCodeWitnessesError::Internal.into(),
        (GetCodeWitnesses, CodeTreeRootUnavailable) => {
            GetCodeWitnessesError::CodeTreeRootUnavailable.into()
        },
        (GetBlockHeaderByNumber, InternalError) => GetBlockHeaderError::Internal.into(),
        (GetBlockByNumber, InternalError) => GetBlockByNumberError::Internal.into(),
        (GetNotesById, InternalError) => GetNotesByIdError::Internal.into(),
        (GetNoteScriptByRoot, InternalError) => GetNoteScriptByRootError::Internal.into(),
        (GetTransactionsById, InternalError) => GetTransactionsByIdError::Internal.into(),
        (GetTransactionsById, MissingTarget) => GetTransactionsByIdError::MissingTarget.into(),
        (GetTransactionsById, FutureTarget) => GetTransactionsByIdError::FutureTarget.into(),
        (SyncChainMmr, InternalError) => SyncChainMmrError::Internal.into(),
        (SyncChainMmr, FutureTarget) => SyncChainMmrError::FutureBlock.into(),
        (SyncNotes, InternalError) => NoteSyncError::Internal.into(),
        (SyncNotes, FutureTarget) => NoteSyncError::FutureBlock.into(),
        (SyncNotes, InvalidRange) => NoteSyncError::InvalidBlockRange.into(),
        (SyncNullifiers, InternalError) => SyncNullifiersError::Internal.into(),
        (SyncNullifiers, FutureTarget) => SyncNullifiersError::FutureBlock.into(),
        (SyncNullifiers, InvalidRange) => SyncNullifiersError::InvalidBlockRange.into(),
        (SyncNullifiers, InvalidPrefixLength) => SyncNullifiersError::InvalidPrefixLength.into(),
        (SyncTransactions, InternalError) => SyncTransactionsError::Internal.into(),
        (SyncTransactions, FutureTarget) => SyncTransactionsError::FutureBlock.into(),
        (SyncTransactions, InvalidRange) => SyncTransactionsError::InvalidBlockRange.into(),
        (SyncAccountVault, InternalError) => SyncAccountVaultError::Internal.into(),
        (SyncAccountVault, FutureTarget) => SyncAccountVaultError::FutureBlock.into(),
        (SyncAccountVault, InvalidRange) => SyncAccountVaultError::InvalidBlockRange.into(),
        (SyncAccountVault, HistoryUnavailable) => SyncAccountVaultError::HistoryUnavailable.into(),
        (SyncAccountVault, AccountNotPublic) => SyncAccountVaultError::AccountNotPublic.into(),
        (SyncStorageMaps, InternalError) => SyncAccountStorageMapsError::Internal.into(),
        (SyncStorageMaps, FutureTarget) => SyncAccountStorageMapsError::FutureBlock.into(),
        (SyncStorageMaps, InvalidRange) => SyncAccountStorageMapsError::InvalidBlockRange.into(),
        (SyncStorageMaps, HistoryUnavailable) => {
            SyncAccountStorageMapsError::HistoryUnavailable.into()
        },
        (SyncStorageMaps, AccountNotPublic) => SyncAccountStorageMapsError::AccountNotPublic.into(),
        _ => return None,
    })
}

/// Returns the account error for a reason that the `v2` account endpoints report.
fn parse_v2_account_error(reason: ErrorReason) -> Option<GetAccountError> {
    Some(match reason {
        ErrorReason::InternalError => GetAccountError::Internal,
        ErrorReason::AccountNotFound => GetAccountError::AccountNotFound,
        ErrorReason::AccountNotPublic => GetAccountError::AccountNotPublic,
        ErrorReason::FutureTarget => GetAccountError::UnknownBlock,
        ErrorReason::HistoryUnavailable => GetAccountError::BlockPruned,
        ErrorReason::StorageSlotNotFound => GetAccountError::StorageSlotNotFound,
        ErrorReason::StorageSlotNotMap => GetAccountError::StorageSlotNotMap,
        _ => return None,
    })
}

/// `field` is the request field that the node names for an invalid request.
fn parse_v2_submission_error(
    reason: ErrorReason,
    field: Option<&str>,
    message: &str,
) -> Option<AddTransactionError> {
    use AddTransactionError as Error;

    Some(match reason {
        ErrorReason::InternalError => Error::Internal,
        ErrorReason::InvalidRequest if field == Some("code_patch") => Error::InvalidCodePatch,
        ErrorReason::TransactionAlreadyPending => Error::AlreadyPending,
        ErrorReason::TransactionEncryptionKeyUnavailable => Error::EncryptionKeyUnavailable,
        ErrorReason::InvalidProof => Error::InvalidProof,
        ErrorReason::InvalidSealedInputs => Error::InvalidSealedInputs,
        ErrorReason::SubmissionNotAuthorized => Error::NotAuthorized { message: message.into() },
        ErrorReason::ReferenceBlockNotFound => Error::ReferenceBlockNotFound,
        ErrorReason::ReferenceCommitmentMismatch => Error::ReferenceCommitmentMismatch,
        ErrorReason::TransactionExpired => Error::Expired,
        ErrorReason::TransactionStateConflict | ErrorReason::AccountCommitmentMismatch => {
            Error::StateConflict { message: message.into() }
        },
        ErrorReason::TransactionAuthenticationFailed => {
            Error::AuthenticationFailed { message: message.into() }
        },
        ErrorReason::MempoolCapacityExceeded => Error::CapacityExceeded,
        ErrorReason::MissingFee => Error::MissingFee,
        ErrorReason::InvalidFeeAsset => Error::InvalidFeeAsset,
        ErrorReason::InflightFeeNote => Error::ConsumesInflightFeeNotes,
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
        | RpcEndpoint::GetAccountInfos
        | RpcEndpoint::GetAccountStorageWitnesses
        | RpcEndpoint::GetAccountVaultWitnesses
        | RpcEndpoint::GetAccountWitnesses
        | RpcEndpoint::SyncAccount
        | RpcEndpoint::SyncChainMmr
        | RpcEndpoint::Status
        | RpcEndpoint::GetCodeWitnesses
        | RpcEndpoint::SyncCodeRegistry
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
    fn v2_accept_header_reasons_are_accept_header_errors() {
        let context = || AcceptHeaderContext { genesis_commitment: "none".to_string() };

        for reason in [
            ErrorReason::GenesisRequired,
            ErrorReason::GenesisMismatch,
            ErrorReason::UnsupportedAcceptMediaType,
        ] {
            let status = v2_status(NODE_ERROR_DOMAIN, reason.as_str_name());
            assert!(matches!(
                parse_v2_accept_header_error(&status, context()),
                Some(AcceptHeaderError::NoSupportedMediaRange(_))
            ));
        }

        let status = v2_status(NODE_ERROR_DOMAIN, ErrorReason::InvalidAcceptHeader.as_str_name());
        assert!(matches!(
            parse_v2_accept_header_error(&status, context()),
            Some(AcceptHeaderError::ParsingError(_))
        ));

        let status = v2_status(NODE_ERROR_DOMAIN, ErrorReason::FutureTarget.as_str_name());
        assert!(parse_v2_accept_header_error(&status, context()).is_none());
    }

    #[test]
    fn v1_failed_precondition_on_a_submission_is_a_stale_encryption_key() {
        let status = Status::failed_precondition("unknown key");
        let stale_key = Some(AddTransactionError::EncryptionKeyUnavailable.into());

        for endpoint in [RpcEndpoint::SubmitProvenTx, RpcEndpoint::SubmitProvenBatch] {
            assert_eq!(parse_node_error_for_version(ApiVersion::V1, endpoint, &status), stale_key);
        }
        assert_eq!(
            parse_node_error_for_version(ApiVersion::V1, RpcEndpoint::SyncNotes, &status),
            None
        );
    }

    #[test]
    fn v2_submission_reasons_parse_as_typed_errors() {
        use AddTransactionError as Error;

        let cases = [
            (ErrorReason::TransactionAlreadyPending, Error::AlreadyPending),
            (
                ErrorReason::TransactionEncryptionKeyUnavailable,
                Error::EncryptionKeyUnavailable,
            ),
            (ErrorReason::InvalidProof, Error::InvalidProof),
            (ErrorReason::InvalidSealedInputs, Error::InvalidSealedInputs),
            (
                ErrorReason::SubmissionNotAuthorized,
                Error::NotAuthorized { message: "message".into() },
            ),
            (ErrorReason::ReferenceBlockNotFound, Error::ReferenceBlockNotFound),
            (ErrorReason::ReferenceCommitmentMismatch, Error::ReferenceCommitmentMismatch),
        ];

        for (reason, expected) in cases {
            let status = v2_status(NODE_ERROR_DOMAIN, reason.as_str_name());
            for endpoint in [RpcEndpoint::SubmitProvenTx, RpcEndpoint::SubmitProvenBatch] {
                assert_eq!(parse_v2_node_error(endpoint, &status), Some(expected.clone().into()));
            }
        }
    }

    /// The node reports a rejected code patch as an invalid request for the `code_patch` field.
    #[test]
    fn v2_invalid_code_patch_field_parses_as_a_typed_error() {
        let invalid_request = |field: &str| {
            let details = tonic_types::ErrorDetails::with_error_info(
                ErrorReason::InvalidRequest.as_str_name(),
                NODE_ERROR_DOMAIN,
                [("field".to_string(), field.to_string())],
            );
            Status::with_error_details(tonic::Code::InvalidArgument, "message", details)
        };

        assert_eq!(
            parse_v2_node_error(RpcEndpoint::SubmitProvenTx, &invalid_request("code_patch")),
            Some(AddTransactionError::InvalidCodePatch.into())
        );
        assert_eq!(
            parse_v2_node_error(RpcEndpoint::SubmitProvenTx, &invalid_request("submission")),
            None
        );
    }

    #[test]
    fn v2_unavailable_code_tree_root_parses_as_a_typed_error() {
        let status =
            v2_status(NODE_ERROR_DOMAIN, ErrorReason::CodeTreeRootUnavailable.as_str_name());
        assert_eq!(
            parse_v2_node_error(RpcEndpoint::GetCodeWitnesses, &status),
            Some(GetCodeWitnessesError::CodeTreeRootUnavailable.into())
        );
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
