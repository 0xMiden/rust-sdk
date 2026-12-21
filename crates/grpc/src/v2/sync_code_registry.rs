use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::block::BlockCodePatch;

use super::SyncRange;
use crate::generated::node::v2::SyncCodeRegistryRequest;
use crate::{GrpcClient, RpcMethod};

/// Fetches the code that the blocks of a range registered, as one merged patch.
pub struct SyncCodeRegistry {
    /// The blocks to fetch the registered code of.
    pub range: SyncRange,
}

impl RpcMethod for SyncCodeRegistry {
    type Output = BlockCodePatch;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = SyncCodeRegistryRequest { range: Some(self.range.into()) };
        let response = client
            .send_v2_with_retry(RpcEndpoint::SyncCodeRegistry, |mut api| async move {
                api.v2.sync_code_registry(request).await
            })
            .await?;
        Ok(response
            .into_inner()
            .code_patch
            .ok_or_else(|| RpcError::ExpectedDataMissing("code_patch".into()))?
            .decode_and_verify()?)
    }

    /// The response does not identify its range. The caller checks the code tree root.
    fn validate(&self, _patch: &BlockCodePatch) -> Result<(), RpcError> {
        Ok(())
    }
}
