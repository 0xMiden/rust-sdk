use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;

use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches the request limits of the `miden.node.v2` endpoints.
pub struct GetLimits;

/// The response to [`GetLimits`].
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitsResponse {
    /// The maximum number of note IDs in one `GetNotesById` request.
    pub note_ids_limit: u32,
    /// The maximum number of note tags in one `SyncNotes` request.
    pub note_tags_limit: u32,
    /// The maximum number of nullifier prefixes in one `SyncNullifiers` request.
    pub nullifiers_limit: u32,
    /// The maximum number of account IDs in one `SyncTransactions` request.
    pub account_ids_limit: u32,
    /// The maximum number of transaction IDs in one `GetTransactionsById` request.
    pub transaction_ids_limit: u32,
    /// The maximum number of procedure roots in one `GetCodeWitnesses` request.
    pub procedure_roots_limit: u32,
    /// The maximum number of asset IDs in one `GetAccountVaultWitnesses` request.
    pub vault_assets_limit: u32,
}

impl RpcMethod for GetLimits {
    type Output = LimitsResponse;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let response = client
            .send_v2_with_retry(RpcEndpoint::GetLimits, |mut rpc_api| async move {
                rpc_api.v2.get_limits(proto::node::v2::GetLimitsRequest {}).await
            })
            .await?;

        LimitsResponse::try_from(response.into_inner()).map_err(RpcError::from)
    }

    fn validate(&self, _output: &Self::Output) -> Result<(), RpcError> {
        Ok(())
    }
}
