use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::block::SubscribedProof;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_protocol::block::BlockNumber;

use crate::{GrpcClient, RpcStreamMethod, generated as proto, v1};

/// Subscribes to the block proofs of the node.
///
/// The node first sends the proofs that are already available, and then sends each new proof when
/// it proves a block. The genesis block has no proof. Subscribing from [`BlockNumber::GENESIS`]
/// ends the stream with an error.
pub struct ProofSubscription {
    /// The subscription of the previous API version. Both versions validate the stream in the same
    /// way.
    inner: v1::ProofSubscription,
}

impl ProofSubscription {
    /// Returns a subscription that starts at `block_from`.
    pub fn new(block_from: BlockNumber) -> Self {
        Self {
            inner: v1::ProofSubscription::new(block_from),
        }
    }
}

impl RpcStreamMethod for ProofSubscription {
    type Item = SubscribedProof;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::ProofSubscriptionRequest {
            block_from: self.inner.block_from().as_u32(),
        };

        client
            .open_v2_stream(
                RpcEndpoint::ProofSubscription,
                move |mut rpc_api| async move { rpc_api.v2.proof_subscription(request).await },
                |item: proto::node::v2::ProofSubscriptionResponse| {
                    v1::ProofSubscription::decode(item.into())
                },
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        self.inner.validate(item)
    }
}
