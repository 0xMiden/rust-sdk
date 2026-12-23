use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_protocol::Word;
use miden_protocol::note::NoteScript;

use crate::{GrpcClient, RpcMethod, generated as proto, v1};

/// Fetches a note script by its root.
pub struct GetNoteScriptByRoot {
    /// The root of the script.
    pub root: Word,
}

impl RpcMethod for GetNoteScriptByRoot {
    /// The script, or `None` if the node has no script registered for the root.
    type Output = Option<NoteScript>;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetNoteScriptByRootRequest { root: Some(self.root.into()) };

        let response = client
            .send_v2_with_retry(RpcEndpoint::GetNoteScriptByRoot, |mut rpc_api| {
                let request = request.clone();
                async move { rpc_api.v2.get_note_script_by_root(request).await }
            })
            .await?;

        v1::GetNoteScriptByRoot::decode(response.into_inner().script)
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        v1::GetNoteScriptByRoot { root: self.root }.validate(output)
    }
}
