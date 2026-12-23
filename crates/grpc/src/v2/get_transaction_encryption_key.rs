use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::encryption::AttestedTransactionEncryptionKey;

use crate::{GrpcClient, RpcMethod, generated as proto, v1};

/// Fetches the key that encrypts transaction inputs for the node, with its validator attestations.
pub struct GetTransactionEncryptionKey;

impl RpcMethod for GetTransactionEncryptionKey {
    type Output = AttestedTransactionEncryptionKey;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let response = client
            .send_v2_with_retry(
                RpcEndpoint::GetTransactionEncryptionKey,
                |mut rpc_api| async move {
                    rpc_api
                        .v2
                        .get_transaction_encryption_key(
                            proto::node::v2::GetTransactionEncryptionKeyRequest {},
                        )
                        .await
                },
            )
            .await?;

        v1::GetTransactionEncryptionKey::decode(response.into_inner().key)
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        v1::GetTransactionEncryptionKey.validate(output)
    }
}
