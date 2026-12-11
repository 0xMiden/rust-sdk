use std::collections::BTreeSet;

use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::nullifier::NullifierUpdate;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_protocol::block::BlockNumber;

use super::SyncRange;
use crate::conversions::nullifier_from_proto;
use crate::{GrpcClient, RpcStreamMethod, generated as proto};

/// Streams nullifiers that match a set of 16-bit prefixes in a block range.
///
/// The number of prefixes must not exceed [`LimitsResponse::nullifiers_limit`].
///
/// [`LimitsResponse::nullifiers_limit`]: super::LimitsResponse::nullifiers_limit
pub struct SyncNullifiers {
    /// The block range to scan.
    range: SyncRange,
    /// The 16-bit nullifier prefixes to match.
    prefixes: BTreeSet<u16>,
}

impl SyncNullifiers {
    /// Returns a stream request for nullifiers matching `prefixes` in `range`.
    pub fn new(range: SyncRange, prefixes: Vec<u16>) -> Self {
        Self {
            range,
            prefixes: prefixes.into_iter().collect(),
        }
    }

    /// Decodes one item of the `SyncNullifiers` stream.
    pub(crate) fn decode(
        response: proto::node::v2::SyncNullifiersResponse,
    ) -> Result<NullifierUpdate, RpcError> {
        let nullifier = nullifier_from_proto(response.nullifier.ok_or(
            RpcError::ExpectedDataMissing("SyncNullifiersResponse.nullifier".to_string()),
        )?)?;

        Ok(NullifierUpdate {
            nullifier,
            block_num: BlockNumber::from(response.last_updated_at),
        })
    }
}

impl RpcStreamMethod for SyncNullifiers {
    type Item = NullifierUpdate;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::SyncNullifiersRequest {
            range: Some(self.range.into()),
            prefix_len: 16,
            prefixes: self.prefixes.iter().copied().map(u32::from).collect(),
        };

        client
            .open_v2_stream(
                RpcEndpoint::SyncNullifiers,
                move |mut rpc_api| {
                    let request = request.clone();
                    async move { rpc_api.v2.sync_nullifiers(request).await }
                },
                Self::decode,
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        let prefix = item.nullifier.prefix();
        if !self.prefixes.contains(&prefix) {
            let requested =
                self.prefixes.iter().map(ToString::to_string).collect::<Vec<_>>().join(", ");
            return Err(RpcError::InvalidResponse(format!(
                "node returned nullifier with prefix {prefix} but [{requested}] were requested"
            )));
        }

        if !self.range.contains(item.block_num) {
            return Err(RpcError::InvalidResponse(format!(
                "node returned nullifier {} at block {} outside requested range ({:?}, {}]",
                item.nullifier.to_hex(),
                item.block_num,
                self.range.from_block_exclusive,
                self.range.to_block_inclusive,
            )));
        }

        Ok(())
    }
}
