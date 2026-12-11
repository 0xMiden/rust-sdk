use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::status::RpcStatusInfo;

use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches the version, the genesis commitment, the chain tip and the component status of the node.
///
/// The request carries the `accept` header of the client. After
/// [`set_genesis_commitment`](miden_client_core::rpc::NodeRpcClient::set_genesis_commitment), the
/// header carries the genesis commitment, and a node of a different network rejects the request.
/// See [`GrpcClient::get_status_unversioned`] for a request without the header.
pub struct Status;

impl RpcMethod for Status {
    type Output = RpcStatusInfo;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let response = client
            .send_v2_with_retry(RpcEndpoint::Status, |mut rpc_api| async move {
                rpc_api.v2.status(proto::node::v2::StatusRequest {}).await
            })
            .await?;

        proto::node::v1::StatusResponse::from(response.into_inner()).try_into()
    }

    fn validate(&self, _output: &Self::Output) -> Result<(), RpcError> {
        Ok(())
    }
}
