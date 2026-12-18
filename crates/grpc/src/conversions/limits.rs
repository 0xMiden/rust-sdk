// RPC LIMITS
// ================================================================================================

use miden_client_core::errors::RpcConversionError;
use miden_client_core::rpc::{RpcEndpoint, RpcLimits};

use crate::generated as proto;

/// Extracts a parameter limit from the proto response for a given endpoint and parameter name.
fn get_param(
    proto: &proto::node::v1::GetLimitsResponse,
    entity: &'static str,
    endpoint: RpcEndpoint,
    param: &'static str,
) -> Result<u32, RpcConversionError> {
    let ep = proto.endpoints.get(endpoint.proto_name()).ok_or(
        RpcConversionError::MissingFieldInProtobufRepresentation { entity, field_name: param },
    )?;
    let limit = ep.parameters.get(param).ok_or(
        RpcConversionError::MissingFieldInProtobufRepresentation { entity, field_name: param },
    )?;
    if *limit == 0 {
        return Err(RpcConversionError::InvalidField(format!(
            "{}.{} must be greater than zero",
            endpoint.proto_name(),
            param
        )));
    }

    Ok(*limit)
}

impl TryFrom<proto::node::v1::GetLimitsResponse> for RpcLimits {
    type Error = RpcConversionError;

    fn try_from(proto: proto::node::v1::GetLimitsResponse) -> Result<Self, Self::Error> {
        Ok(Self {
            note_ids_limit: get_param(&proto, "RpcLimits", RpcEndpoint::GetNotesById, "note_id")?,
            nullifiers_limit: get_param(
                &proto,
                "RpcLimits",
                RpcEndpoint::SyncNullifiers,
                "nullifier_prefix",
            )?,
            account_ids_limit: get_param(
                &proto,
                "RpcLimits",
                RpcEndpoint::SyncTransactions,
                "account_id",
            )?,
            note_tags_limit: get_param(&proto, "RpcLimits", RpcEndpoint::SyncNotes, "note_tag")?,
            vault_assets_limit: get_param(
                &proto,
                "RpcLimits",
                RpcEndpoint::GetAccount,
                "vault_asset",
            )?,
        })
    }
}

impl TryFrom<proto::node::v2::GetLimitsResponse> for crate::v2::LimitsResponse {
    type Error = RpcConversionError;

    fn try_from(proto: proto::node::v2::GetLimitsResponse) -> Result<Self, Self::Error> {
        let proto = proto::node::v1::GetLimitsResponse::from(proto);
        Ok(Self {
            note_ids_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::GetNotesById,
                "note_id",
            )?,
            note_tags_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::SyncNotes,
                "note_tag",
            )?,
            nullifiers_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::SyncNullifiers,
                "nullifier_prefix",
            )?,
            account_ids_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::SyncTransactions,
                "account_id",
            )?,
            transaction_ids_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::GetTransactionsById,
                "transaction_id",
            )?,
            procedure_roots_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::GetCodeWitnesses,
                "procedure_root",
            )?,
            vault_assets_limit: get_param(
                &proto,
                "LimitsResponse",
                RpcEndpoint::GetAccountVaultWitnesses,
                "vault_asset",
            )?,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The `miden.node.v2` API reports only the limits of its own endpoints.
    #[test]
    fn decodes_v2_limits_without_the_v1_endpoints() {
        let mut proto = proto::node::v2::GetLimitsResponse::default();
        let limits = crate::v2::LimitsResponse::try_from(proto.clone());
        assert!(matches!(
            limits,
            Err(RpcConversionError::MissingFieldInProtobufRepresentation {
                entity: "LimitsResponse",
                field_name: "note_id",
            })
        ));

        for (endpoint, param, value) in [
            (RpcEndpoint::GetNotesById, "note_id", 100),
            (RpcEndpoint::SyncNotes, "note_tag", 1000),
            (RpcEndpoint::SyncNullifiers, "nullifier_prefix", 1000),
            (RpcEndpoint::SyncTransactions, "account_id", 1000),
            (RpcEndpoint::GetTransactionsById, "transaction_id", 1000),
            (RpcEndpoint::GetCodeWitnesses, "procedure_root", 200),
            (RpcEndpoint::GetAccountVaultWitnesses, "vault_asset", 64),
        ] {
            proto.endpoints.insert(
                endpoint.proto_name().into(),
                proto::node::v2::EndpointLimits {
                    parameters: [(String::from(param), value)].into(),
                },
            );
        }

        let limits = crate::v2::LimitsResponse::try_from(proto.clone()).unwrap();
        assert_eq!(limits.note_ids_limit, 100);
        assert_eq!(limits.note_tags_limit, 1000);
        assert_eq!(limits.nullifiers_limit, 1000);
        assert_eq!(limits.account_ids_limit, 1000);
        assert_eq!(limits.transaction_ids_limit, 1000);
        assert_eq!(limits.procedure_roots_limit, 200);
        assert_eq!(limits.vault_assets_limit, 64);

        proto
            .endpoints
            .get_mut(RpcEndpoint::GetTransactionsById.proto_name())
            .unwrap()
            .parameters
            .insert("transaction_id".into(), 0);
        let limits = crate::v2::LimitsResponse::try_from(proto);
        assert!(matches!(limits, Err(RpcConversionError::InvalidField(_))), "got {limits:?}");
    }

    #[test]
    fn rejects_zero_limits_from_rpc_response() {
        let mut proto = proto::node::v1::GetLimitsResponse::default();

        proto.endpoints.insert(
            RpcEndpoint::GetNotesById.proto_name().into(),
            proto::node::v1::EndpointLimits {
                parameters: [(String::from("note_id"), 0)].into(),
            },
        );
        proto.endpoints.insert(
            RpcEndpoint::SyncNullifiers.proto_name().into(),
            proto::node::v1::EndpointLimits {
                parameters: [(String::from("nullifier_prefix"), 1000)].into(),
            },
        );
        proto.endpoints.insert(
            RpcEndpoint::SyncTransactions.proto_name().into(),
            proto::node::v1::EndpointLimits {
                parameters: [(String::from("account_id"), 1000)].into(),
            },
        );
        proto.endpoints.insert(
            RpcEndpoint::SyncNotes.proto_name().into(),
            proto::node::v1::EndpointLimits {
                parameters: [(String::from("note_tag"), 1000)].into(),
            },
        );
        proto.endpoints.insert(
            RpcEndpoint::GetAccount.proto_name().into(),
            proto::node::v1::EndpointLimits {
                parameters: [(String::from("vault_asset"), 64)].into(),
            },
        );

        let err = RpcLimits::try_from(proto).expect_err("zero limit should be rejected");

        assert!(matches!(err, RpcConversionError::InvalidField(_)), "got {err:?}");
    }
}
