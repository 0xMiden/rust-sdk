use miden_client_core::errors::{RpcConversionError, RpcError};
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::note::FetchedNote;
use miden_protocol::note::NoteId;

use crate::{GrpcClient, RpcMethod, generated as proto, v1};

/// Fetches notes by ID.
///
/// The IDs are sent in chunks of at most [`LimitsResponse::note_ids_limit`] per request. The client
/// gets this limit from [`GetLimits`] once and caches it.
///
/// [`LimitsResponse::note_ids_limit`]: super::LimitsResponse::note_ids_limit
/// [`GetLimits`]: super::GetLimits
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

        let limits = client.get_v2_limits().await?;
        let mut notes = Vec::with_capacity(self.note_ids.len());
        for chunk in self.note_ids.chunks(limits.note_ids_limit as usize) {
            let request = proto::node::v2::GetNotesByIdRequest {
                note_ids: chunk.iter().map(proto::note::NoteId::from).collect(),
            };

            let response = client
                .send_v2_with_retry(RpcEndpoint::GetNotesById, |mut rpc_api| {
                    let request = request.clone();
                    async move { rpc_api.v2.get_notes_by_id(request).await }
                })
                .await?;

            let response_notes = response
                .into_inner()
                .notes
                .into_iter()
                .map(|note| FetchedNote::try_from(proto::node::v1::CommittedNote::from(note)))
                .collect::<Result<Vec<FetchedNote>, RpcConversionError>>()?;

            notes.extend(response_notes);
        }
        Ok(notes)
    }

    fn validate(&self, output: &Self::Output) -> Result<(), RpcError> {
        v1::GetNotesById { note_ids: self.note_ids }.validate(output)
    }
}
