use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_objects::DecodeMessageExt;
use miden_protocol::Word;
use miden_protocol::note::NoteScript;

use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches a note script by its root.
pub struct GetNoteScriptByRoot {
    /// The root of the script.
    pub root: Word,
}

impl RpcMethod for GetNoteScriptByRoot {
    /// The script, or `None` if the node has no script registered for the root.
    type Output = Option<NoteScript>;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v1::GetNoteScriptByRootRequest { root: Some(self.root.into()) };

        let response = client
            .send_with_retry(RpcEndpoint::GetNoteScriptByRoot, |mut rpc_api| {
                let request = request.clone();
                async move { rpc_api.get_note_script_by_root(request).await }
            })
            .await?;

        Self::decode(response.into_inner().script)
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        if let Some(script) = output {
            let fetched_root = script.root();
            if Word::from(fetched_root) != self.root {
                return Err(RpcError::InvalidResponse(format!(
                    "node returned note script with root {fetched_root} for requested root {}",
                    self.root
                )));
            }
        }
        Ok(())
    }
}

impl GetNoteScriptByRoot {
    /// Decodes the script of a `GetNoteScriptByRoot` response.
    ///
    /// The node returns no script when it has no script registered for the root.
    pub(crate) fn decode(
        script: Option<proto::note::NoteScript>,
    ) -> Result<Option<NoteScript>, RpcError> {
        Ok(script.map(DecodeMessageExt::decode_and_verify).transpose()?)
    }
}
