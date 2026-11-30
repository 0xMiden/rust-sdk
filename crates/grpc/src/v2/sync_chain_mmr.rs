use miden_client_core::errors::{GrpcError, RpcError};
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::sync::{ChainMmrInfo, SyncTarget};
use miden_protocol::block::BlockNumber;

use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches the chain MMR updates from the client's block height up to the target.
pub struct SyncChainMmr {
    /// The block height of the client.
    pub current_block_height: BlockNumber,
    /// The chain tip that is the highest block the node can sync to.
    pub upper_bound: SyncTarget,
    /// The block to sync up to. `None` syncs up to the chain tip that `upper_bound` selects.
    ///
    /// The client rejects a block below `current_block_height` with an `InvalidArgument` error and
    /// does not send the request. The node rejects a block above the selected chain tip with an
    /// `OutOfRange` status.
    pub target_block_num: Option<BlockNumber>,
}

impl SyncChainMmr {
    /// Returns an error if the explicit target is below the block height of the client.
    ///
    /// The node answers this request with the error code for a client height above the chain tip.
    /// The client error for that code says that a retry can succeed, but no retry of this request
    /// can succeed.
    fn check_target(&self) -> Result<(), RpcError> {
        match self.target_block_num {
            Some(target) if target < self.current_block_height => Err(RpcError::RequestError {
                endpoint: RpcEndpoint::SyncChainMmr,
                error_kind: GrpcError::InvalidArgument,
                endpoint_error: None,
                source: Some(
                    format!(
                        "target block {target} is below the current block height {}",
                        self.current_block_height
                    )
                    .into(),
                ),
            }),
            _ => Ok(()),
        }
    }
}

impl RpcMethod for SyncChainMmr {
    type Output = ChainMmrInfo;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        self.check_target()?;

        let finality_level: proto::node::v2::FinalityLevel = self.upper_bound.into();

        let request = proto::node::v2::SyncChainMmrRequest {
            current_client_block_height: self.current_block_height.as_u32(),
            finality_level: finality_level.into(),
            target_block_num: self.target_block_num.as_ref().map(BlockNumber::as_u32),
        };

        let response = client
            .send_with_retry(RpcEndpoint::SyncChainMmr, |mut rpc_api| async move {
                rpc_api.v2.sync_chain_mmr(request).await
            })
            .await?;

        proto::node::v1::SyncChainMmrResponse::from(response.into_inner()).try_into()
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        // The caller authenticates the header of an explicit target and then reads state at that
        // block, so a response for a different block is unusable.
        verify_block_num(self.target_block_num, output.block_to)?;
        verify_block_num(self.target_block_num, output.block_header.block_num())
    }
}

#[cfg(test)]
mod tests {
    use miden_client_core::errors::{GrpcError, RpcError};
    use miden_client_core::rpc::domain::sync::{ChainMmrInfo, SyncTarget};
    use miden_protocol::block::{BlockHeader, BlockNumber, BlockSignatures};
    use miden_protocol::crypto::merkle::mmr::{Forest, MmrDelta};

    use super::SyncChainMmr;
    use crate::{Endpoint, GrpcClient, RpcMethod};

    /// Returns a request from `current_block_height` up to `target_block_num`.
    fn method(current_block_height: u32, target_block_num: Option<u32>) -> SyncChainMmr {
        SyncChainMmr {
            current_block_height: current_block_height.into(),
            upper_bound: SyncTarget::CommittedChainTip,
            target_block_num: target_block_num.map(BlockNumber::from),
        }
    }

    #[tokio::test]
    async fn rejects_a_target_below_the_current_block_height_before_sending() {
        // Nothing listens on this port. A request that the client sends fails with a connection
        // error.
        let client =
            GrpcClient::new(&Endpoint::new("http".into(), "127.0.0.1".into(), Some(1)), 1_000);

        let res = client.call(method(10, Some(9))).await.map(|_| ());
        assert!(
            matches!(
                res,
                Err(RpcError::RequestError {
                    error_kind: GrpcError::InvalidArgument,
                    endpoint_error: None,
                    ..
                })
            ),
            "got {res:?}"
        );

        method(10, Some(10)).check_target().unwrap();
        method(10, None).check_target().unwrap();
    }

    /// Returns a response whose block range ends at `block_to` and whose header is the header of
    /// block `header_block_num`.
    fn response(block_to: u32, header_block_num: u32) -> ChainMmrInfo {
        ChainMmrInfo {
            block_from: BlockNumber::GENESIS,
            block_to: block_to.into(),
            mmr_delta: MmrDelta {
                forest: Forest::empty(),
                data: Vec::new(),
            },
            block_header: BlockHeader::mock(header_block_num, None, None, &[]),
            protocol_config: None,
            block_signatures: BlockSignatures::new(Vec::new()).unwrap(),
        }
    }

    #[test]
    fn validate_checks_the_response_against_an_explicit_target() {
        method(0, Some(5)).validate(&response(5, 5)).unwrap();
        // Without an explicit target, the node selects the block.
        method(0, None).validate(&response(7, 7)).unwrap();
        // Zero is an explicit target, which selects the genesis block.
        method(0, Some(0)).validate(&response(0, 0)).unwrap();

        let invalid = [
            (5, response(6, 5)),
            (5, response(5, 6)),
            (5, response(4, 4)),
            (0, response(1, 1)),
        ];
        for (target, response) in invalid {
            let res = method(0, Some(target)).validate(&response);
            assert!(matches!(res, Err(RpcError::InvalidResponse(_))), "got {res:?}");
        }
    }
}
