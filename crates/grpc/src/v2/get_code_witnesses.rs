use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::block::code_tree::{CodeTreeRoot, PartialCodeTree};
use miden_protocol::code::ProcedureRoot;

use crate::generated::node::v2::GetCodeWitnessesRequest;
use crate::{GrpcClient, RpcMethod};

/// Fetches the partial code tree for one request. Use [`NodeRpcClient::get_code_witnesses`] to
/// split a large request at the limit of the node.
///
/// [`NodeRpcClient::get_code_witnesses`]: miden_client_core::rpc::NodeRpcClient::get_code_witnesses
pub struct GetCodeWitnesses<'a> {
    /// The code tree root in the reference block header.
    pub code_tree_root: CodeTreeRoot,
    /// The procedures to prove present or absent.
    pub procedure_roots: &'a [ProcedureRoot],
}

impl RpcMethod for GetCodeWitnesses<'_> {
    type Output = PartialCodeTree;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = GetCodeWitnessesRequest {
            code_tree_root: Some(self.code_tree_root.as_word().into()),
            procedure_roots: self
                .procedure_roots
                .iter()
                .map(|root| root.as_word().into())
                .collect(),
        };
        let response = client
            .send_v2_with_retry(RpcEndpoint::GetCodeWitnesses, |mut api| {
                let request = request.clone();
                async move { api.v2.get_code_witnesses(request).await }
            })
            .await?;
        let smt = response
            .into_inner()
            .partial_smt
            .ok_or_else(|| RpcError::ExpectedDataMissing("partial_smt".into()))?
            .decode_and_verify()?;
        PartialCodeTree::from_partial_smt(smt)
            .map_err(|err| RpcError::InvalidResponse(err.to_string()))
    }

    fn validate(&self, tree: &PartialCodeTree) -> Result<(), RpcError> {
        if tree.root() != self.code_tree_root {
            return Err(RpcError::InvalidResponse(format!(
                "expected code tree root {}, got {}",
                self.code_tree_root,
                tree.root()
            )));
        }
        for root in self.procedure_roots {
            if !tree.is_tracked(root) {
                return Err(RpcError::InvalidResponse(format!("missing code witness for {root}")));
            }
        }
        Ok(())
    }
}
