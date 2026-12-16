use miden_client_core::errors::{GrpcError, RpcError};
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::sync::{ChainMmrInfo, SyncTarget};
use miden_protocol::block::BlockNumber;

use crate::{GrpcClient, RpcMethod, generated as proto};

/// The node stops at the first validator configuration change or at the requested target.
pub struct ChainMmrResponse {
    /// Verify this checkpoint with the trusted quorum before advancing to the next one.
    pub checkpoint: ChainMmrInfo,
    /// The tip for the selected finality level. Use this as the target for subsequent calls if the
    /// first request omitted the target.
    pub chain_tip: BlockNumber,
}

/// Fetches one chain MMR checkpoint from the current block height toward the target.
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
    type Output = ChainMmrResponse;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        self.check_target()?;

        let finality_level: proto::node::v2::FinalityLevel = self.upper_bound.into();

        let request = proto::node::v2::SyncChainMmrRequest {
            current_client_block_height: self.current_block_height.as_u32(),
            finality_level: finality_level.into(),
            target_block_num: self.target_block_num.as_ref().map(BlockNumber::as_u32),
        };

        let response = client
            .send_v2_with_retry(RpcEndpoint::SyncChainMmr, |mut rpc_api| async move {
                rpc_api.v2.sync_chain_mmr(request).await
            })
            .await?;

        let proto::node::v2::SyncChainMmrResponse {
            block_range,
            mmr_delta,
            block_header,
            block_signatures,
            protocol_config,
            chain_tip,
        } = response.into_inner();
        let checkpoint = proto::node::v1::SyncChainMmrResponse {
            block_range: block_range.map(Into::into),
            mmr_delta,
            block_header,
            block_signatures,
            protocol_config,
        }
        .try_into()?;
        Ok(ChainMmrResponse { checkpoint, chain_tip: chain_tip.into() })
    }

    fn validate(&self, response: &Self::Output) -> Result<(), RpcError> {
        let output = &response.checkpoint;
        let target = self.target_block_num.unwrap_or(response.chain_tip);
        if target > response.chain_tip || output.block_to > target {
            return Err(RpcError::InvalidResponse(format!(
                "checkpoint {} exceeds target {target} or target exceeds chain tip {}",
                output.block_to, response.chain_tip
            )));
        }
        if output.block_to < target && output.block_to == self.current_block_height {
            return Err(RpcError::InvalidResponse("chain checkpoint did not advance".into()));
        }
        if output.block_from != self.current_block_height {
            return Err(RpcError::InvalidResponse(format!(
                "node returned block_from {} for current block height {}",
                output.block_from, self.current_block_height
            )));
        }
        if output.block_to < self.current_block_height {
            return Err(RpcError::InvalidResponse(format!(
                "node returned block_to {} below current block height {}",
                output.block_to, self.current_block_height
            )));
        }
        if output.block_header.block_num() != output.block_to {
            return Err(RpcError::InvalidResponse(format!(
                "node returned block header {} for block_to {}",
                output.block_header.block_num(),
                output.block_to
            )));
        }

        if self.current_block_height == BlockNumber::GENESIS && output.protocol_config.is_none() {
            return Err(RpcError::ExpectedDataMissing(
                "SyncChainMmrResponse.protocol_config".to_string(),
            ));
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use miden_client_core::errors::{GrpcError, RpcError};
    use miden_client_core::rpc::domain::sync::{ChainMmrInfo, SyncTarget};
    use miden_protocol::asset::AssetId;
    use miden_protocol::block::{BlockHeader, BlockNumber, BlockSignatures};
    use miden_protocol::crypto::merkle::mmr::{Forest, MmrDelta};
    use miden_protocol::protocol_config::ProtocolConfig;
    use miden_protocol::testing::account_id::ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1;

    use super::{ChainMmrResponse, SyncChainMmr};
    use crate::{Endpoint, GrpcClient, RpcMethod};

    /// Returns a request from `current_block_height` up to `target_block_num`.
    fn method(current_block_height: u32, target_block_num: Option<u32>) -> SyncChainMmr {
        SyncChainMmr {
            current_block_height: current_block_height.into(),
            upper_bound: SyncTarget::CommittedChainTip,
            target_block_num: target_block_num.map(BlockNumber::from),
        }
    }

    fn protocol_config() -> ProtocolConfig {
        ProtocolConfig::current(AssetId::new_fungible(
            ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET_1.try_into().unwrap(),
        ))
        .unwrap()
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

    /// Returns a response whose block range covers `block_from..=block_to` and whose header is the
    /// header of block `header_block_num`.
    fn response(
        block_from: u32,
        block_to: u32,
        header_block_num: u32,
        include_config: bool,
    ) -> ChainMmrResponse {
        let checkpoint = ChainMmrInfo {
            block_from: block_from.into(),
            block_to: block_to.into(),
            mmr_delta: MmrDelta {
                forest: Forest::empty(),
                data: Vec::new(),
            },
            block_header: BlockHeader::mock(header_block_num, None, None, &[]),
            protocol_config: include_config.then(protocol_config),
            block_signatures: BlockSignatures::new(Vec::new()).unwrap(),
        };
        ChainMmrResponse { checkpoint, chain_tip: block_to.into() }
    }

    #[test]
    fn validate_checks_the_response_against_the_request() {
        method(0, Some(5)).validate(&response(0, 5, 5, true)).unwrap();
        // Without an explicit target, the node selects the block.
        method(0, None).validate(&response(0, 7, 7, true)).unwrap();
        // Zero is an explicit target, which selects the genesis block.
        method(0, Some(0)).validate(&response(0, 0, 0, true)).unwrap();
        // A non-genesis sync does not require a protocol configuration.
        method(3, Some(5)).validate(&response(3, 5, 5, false)).unwrap();
        method(3, None).validate(&response(3, 7, 7, false)).unwrap();

        let mut intermediate = response(0, 4, 4, true);
        intermediate.chain_tip = 7u32.into();
        method(0, Some(5)).validate(&intermediate).unwrap();
        method(0, None).validate(&intermediate).unwrap();

        let mut stalled = response(3, 3, 3, false);
        stalled.chain_tip = 5u32.into();
        let invalid = [
            (method(3, None), stalled),
            (method(0, Some(5)), response(0, 6, 6, true)),
            (method(0, Some(5)), response(0, 6, 5, true)),
            (method(0, Some(5)), response(0, 5, 6, true)),
            (method(0, Some(5)), response(0, 4, 4, true)),
            (method(0, Some(0)), response(0, 1, 1, true)),
            // Wrong `block_from`.
            (method(3, Some(5)), response(0, 5, 5, false)),
            (method(3, None), response(2, 5, 5, false)),
            // Header does not match `block_to` when no explicit target is set.
            (method(3, None), response(3, 6, 5, false)),
            // `block_to` falls below `current_block_height` when no explicit target is set.
            (method(5, None), response(5, 4, 4, false)),
        ];
        for (request, response) in invalid {
            let res = request.validate(&response);
            assert!(matches!(res, Err(RpcError::InvalidResponse(_))), "got {res:?}");
        }

        // Syncing from genesis requires the active protocol configuration.
        let res = method(0, Some(5)).validate(&response(0, 5, 5, false));
        assert!(matches!(res, Err(RpcError::ExpectedDataMissing(_))), "got {res:?}");
    }
}
