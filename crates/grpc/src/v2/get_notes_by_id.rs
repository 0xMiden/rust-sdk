use miden_client_core::errors::{RpcConversionError, RpcError};
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::note::FetchedNote;
use miden_protocol::note::NoteId;

use crate::{GrpcClient, RpcMethod, generated as proto, v1};

/// Fetches notes by ID.
///
/// The node rejects a request that holds more IDs than [`LimitsResponse::note_ids_limit`].
///
/// [`LimitsResponse::note_ids_limit`]: super::LimitsResponse::note_ids_limit
pub struct GetNotesById<'a> {
    /// The IDs of the notes to fetch.
    pub note_ids: &'a [NoteId],
}

impl RpcMethod for GetNotesById<'_> {
    type Output = Vec<FetchedNote>;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        if self.note_ids.is_empty() {
            return Ok(Vec::new());
        }

        let request = proto::node::v2::GetNotesByIdRequest {
            note_ids: self.note_ids.iter().map(proto::note::NoteId::from).collect(),
        };

        let response = client
            .send_v2_with_retry(RpcEndpoint::GetNotesById, |mut rpc_api| {
                let request = request.clone();
                async move { rpc_api.v2.get_notes_by_id(request).await }
            })
            .await?;

        let notes = response
            .into_inner()
            .notes
            .into_iter()
            .map(|note| FetchedNote::try_from(proto::node::v1::CommittedNote::from(note)))
            .collect::<Result<Vec<FetchedNote>, RpcConversionError>>()?;

        Ok(notes)
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        v1::GetNotesById { note_ids: self.note_ids }.validate(output)
    }
}
