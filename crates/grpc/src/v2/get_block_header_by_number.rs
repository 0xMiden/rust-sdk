use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_protocol::block::BlockNumber;

use crate::{GrpcClient, RpcMethod, generated as proto, v1};

/// Fetches a block header.
pub struct GetBlockHeaderByNumber {
    /// The block to fetch. `None` fetches the latest block.
    pub block_num: Option<BlockNumber>,
    /// Requests the MMR proof of the block against the current chain.
    pub include_mmr_proof: bool,
    /// Requests the protocol configuration that the block header commits to.
    pub include_protocol_config: bool,
}

impl GetBlockHeaderByNumber {
    /// Returns the same request for the previous API version. Both versions decode and validate the
    /// response in the same way.
    fn as_v1(&self) -> v1::GetBlockHeaderByNumber {
        v1::GetBlockHeaderByNumber {
            block_num: self.block_num,
            include_mmr_proof: self.include_mmr_proof,
            include_protocol_config: self.include_protocol_config,
        }
    }
}

impl RpcMethod for GetBlockHeaderByNumber {
    type Output = v1::BlockHeaderResponse;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetBlockHeaderByNumberRequest {
            block_num: self.block_num.as_ref().map(BlockNumber::as_u32),
            include_mmr_proof: Some(self.include_mmr_proof),
            include_protocol_config: Some(self.include_protocol_config),
        };

        let response = client
            .send_v2_with_retry(RpcEndpoint::GetBlockHeaderByNumber, |mut rpc_api| async move {
                rpc_api.v2.get_block_header_by_number(request).await
            })
            .await?;

        self.as_v1().decode(response.into_inner().into())
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        self.as_v1().validate(output)
    }
}
