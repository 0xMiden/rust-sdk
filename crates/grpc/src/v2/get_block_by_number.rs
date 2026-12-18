use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_protocol::block::{BlockNumber, SignedBlock};
use miden_protocol::vm::ExecutionProof;

use crate::{GrpcClient, RpcMethod, generated as proto, v1};

/// Fetches a signed block and, optionally, its proof.
pub struct GetBlockByNumber {
    /// The block to fetch.
    pub block_num: BlockNumber,
    /// Requests the proof of the block.
    pub include_proof: bool,
}

impl RpcMethod for GetBlockByNumber {
    /// The block, and its proof if it was requested and the block is proven.
    type Output = (SignedBlock, Option<ExecutionProof>);

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetBlockByNumberRequest {
            block_num: self.block_num.as_u32(),
            include_proof: Some(self.include_proof),
        };

        let response = client
            .send_v2_with_retry(RpcEndpoint::GetBlockByNumber, |mut rpc_api| async move {
                rpc_api.v2.get_block_by_number(request).await
            })
            .await?;

        v1::GetBlockByNumber::decode(response.into_inner().into())
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        v1::GetBlockByNumber {
            block_num: self.block_num,
            include_proof: self.include_proof,
        }
        .validate(output)
    }
}
