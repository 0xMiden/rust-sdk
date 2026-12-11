use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::block::SubscribedBlock;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_protocol::block::BlockNumber;

use crate::{GrpcClient, RpcStreamMethod, generated as proto, v1};

/// Subscribes to the committed blocks of the node.
///
/// The node first sends the blocks that are already committed, and then sends each new block when
/// it commits the block.
///
/// A block that exceeds the response size limit of the client ends the stream with an error. See
/// [`GrpcClient::with_max_decoding_message_size`].
pub struct BlockSubscription {
    /// The subscription of the previous API version. Both versions validate the stream in the same
    /// way.
    inner: v1::BlockSubscription,
}

impl BlockSubscription {
    /// Returns a subscription that starts at `block_from`.
    pub fn new(block_from: BlockNumber) -> Self {
        Self {
            inner: v1::BlockSubscription::new(block_from),
        }
    }
}

impl RpcStreamMethod for BlockSubscription {
    type Item = SubscribedBlock;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::BlockSubscriptionRequest {
            block_from: self.inner.block_from().as_u32(),
        };

        client
            .open_v2_stream(
                RpcEndpoint::BlockSubscription,
                move |mut rpc_api| async move { rpc_api.v2.block_subscription(request).await },
                |item: proto::node::v2::BlockSubscriptionResponse| {
                    v1::BlockSubscription::decode(item.into())
                },
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        self.inner.validate(item)
    }
}
