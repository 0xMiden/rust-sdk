use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::block::{BlockNumber, SignedBlock};
use miden_protocol::vm::ExecutionProof;

use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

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
        let request = proto::node::v1::GetBlockByNumberRequest {
            block_num: self.block_num.as_u32(),
            include_proof: Some(self.include_proof),
        };

        let response = client
            .send_with_retry(RpcEndpoint::GetBlockByNumber, |mut rpc_api| async move {
                rpc_api.get_block_by_number(request).await
            })
            .await?;

        Self::decode(response.into_inner())
    }

    fn validate(&self, (block, _proof): &Self::Output) -> Result<(), RpcError> {
        verify_block_num(Some(self.block_num), block.header().block_num())
    }
}

impl GetBlockByNumber {
    /// Decodes the response of `GetBlockByNumber`.
    ///
    /// The response carries the signed block and its proof in separate fields, so the block bytes
    /// decode as a [`SignedBlock`] and never as a `ProvenBlock`. The node omits the proof when it
    /// is not requested, and also when the block is not proven yet, so an absent proof is not an
    /// error.
    pub(crate) fn decode(
        response: proto::node::v1::GetBlockByNumberResponse,
    ) -> Result<(SignedBlock, Option<ExecutionProof>), RpcError> {
        let block: SignedBlock = response
            .block
            .ok_or(RpcError::ExpectedDataMissing("GetBlockByNumberResponse.block".to_string()))?
            .decode_and_build_unchecked()?;

        let proof = response.proof.map(ExecutionProof::try_from).transpose()?;

        Ok((block, proof))
    }
}

#[cfg(test)]
mod tests {
    use miden_client_core::errors::RpcError;
    use miden_protocol::block::SignedBlock;
    use miden_testing::MockChain;

    use super::{GetBlockByNumber, proto};

    /// Returns the signed block and proof messages of the mock chain's genesis block.
    fn genesis_block_messages()
    -> (proto::blockchain::SignedBlock, proto::primitives::ExecutionProof) {
        let chain = MockChain::new();
        let block = chain.proven_blocks().first().expect("the chain has a genesis block").clone();
        let (header, body, signatures, proof) = block.into_parts();

        (SignedBlock::new_unchecked(header, body, signatures).into(), proof.into())
    }

    #[test]
    fn decode_reads_a_requested_proof() {
        let (block, proof_message) = genesis_block_messages();
        let response = proto::node::v1::GetBlockByNumberResponse {
            block: Some(block),
            proof: Some(proof_message.clone()),
        };

        let (_block, proof) = GetBlockByNumber::decode(response).unwrap();

        let decoded: proto::primitives::ExecutionProof =
            proof.expect("the response carries a proof").into();
        assert_eq!(decoded, proof_message);
    }

    #[test]
    fn decode_omits_an_absent_proof() {
        let (block, _) = genesis_block_messages();
        let response =
            proto::node::v1::GetBlockByNumberResponse { block: Some(block), proof: None };

        let (_block, proof) = GetBlockByNumber::decode(response).unwrap();

        assert!(proof.is_none());
    }

    #[test]
    fn decode_rejects_malformed_proof_bytes() {
        let (block, _) = genesis_block_messages();
        let response = proto::node::v1::GetBlockByNumberResponse {
            block: Some(block),
            proof: Some(proto::primitives::ExecutionProof { encoded: vec![0xff; 32] }),
        };

        let res = GetBlockByNumber::decode(response);

        assert!(matches!(res, Err(RpcError::DeserializationError(_))));
    }

    #[test]
    fn decode_rejects_an_absent_block() {
        let response = proto::node::v1::GetBlockByNumberResponse { block: None, proof: None };

        let res = GetBlockByNumber::decode(response);

        assert!(matches!(res, Err(RpcError::ExpectedDataMissing(_))));
    }
}
