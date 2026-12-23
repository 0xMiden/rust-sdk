use std::collections::BTreeSet;

use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::note::CommittedNote;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_objects::DecodeMessageExt;
use miden_protocol::Word;
use miden_protocol::block::{BlockHeader, BlockNumber};
use miden_protocol::crypto::merkle::MerklePath;
use miden_protocol::note::{NoteDetailsCommitment, NoteId, NoteTag};

use super::SyncRange;
use crate::{GrpcClient, RpcStreamMethod, generated as proto};

/// Streams committed notes that match a set of tags in a block range.
///
/// One [`NoteBlockStart`] frame precedes the matching notes of each block in ascending block order.
/// The number of tags must not exceed [`LimitsResponse::note_tags_limit`].
///
/// [`LimitsResponse::note_tags_limit`]: super::LimitsResponse::note_tags_limit
pub struct SyncNotes {
    /// The block range to scan.
    range: SyncRange,
    /// The tags of the notes to fetch.
    note_tags: BTreeSet<NoteTag>,
    /// The block number of the active block frame.
    current_block_num: Option<BlockNumber>,
}

/// Block header and MMR path that precede the notes committed in that block.
#[derive(Debug, Clone)]
pub struct NoteBlockStart {
    /// Header of the block that contains the following notes.
    pub block_header: BlockHeader,
    /// MMR path for verifying the block in the MMR at `to_block_inclusive + 1` leaves.
    pub mmr_path: MerklePath,
}

/// A committed note record emitted by [`SyncNotes`].
#[derive(Debug, Clone)]
pub struct SyncNoteRecord {
    /// The note metadata, inclusion proof, and any verbatim attachments.
    pub note: CommittedNote,
    /// The details commitment that combines with the metadata to produce `note.note_id()`.
    pub details_commitment: NoteDetailsCommitment,
}

/// One frame emitted by [`SyncNotes`].
#[derive(Debug, Clone)]
#[allow(clippy::large_enum_variant)]
pub enum SyncNotesItem {
    /// Starts a block that contains matching notes.
    Block(NoteBlockStart),
    /// A matching note in the active block.
    Note(SyncNoteRecord),
}

impl SyncNotes {
    /// Returns a stream request for notes matching `note_tags` in `range`.
    pub fn new(range: SyncRange, note_tags: BTreeSet<NoteTag>) -> Self {
        Self {
            range,
            note_tags,
            current_block_num: None,
        }
    }

    /// Decodes one frame of the `SyncNotes` stream.
    pub(crate) fn decode(
        response: proto::node::v2::SyncNotesResponse,
    ) -> Result<SyncNotesItem, RpcError> {
        let item = response
            .item
            .ok_or(RpcError::ExpectedDataMissing("SyncNotesResponse.item".to_string()))?;

        match item {
            proto::node::v2::sync_notes_response::Item::Block(block) => {
                let block_header: BlockHeader = block
                    .block_header
                    .ok_or(RpcError::ExpectedDataMissing(
                        "NoteBlockStart.block_header".to_string(),
                    ))?
                    .decode_and_build_unchecked()?;
                let mmr_path: MerklePath = block
                    .mmr_path
                    .ok_or(RpcError::ExpectedDataMissing("NoteBlockStart.mmr_path".to_string()))?
                    .decode_and_verify()?;

                Ok(SyncNotesItem::Block(NoteBlockStart { block_header, mmr_path }))
            },
            proto::node::v2::sync_notes_response::Item::Note(record) => {
                let proto::node::v2::NoteSyncRecord {
                    metadata,
                    inclusion_proof,
                    details_commitment,
                } = record;

                let details_commitment: Word = details_commitment
                    .ok_or(RpcError::ExpectedDataMissing(
                        "NoteSyncRecord.details_commitment".to_string(),
                    ))?
                    .try_into()?;
                let details_commitment = NoteDetailsCommitment::from_raw(details_commitment);

                let v1_record = proto::node::v1::NoteSyncRecord {
                    metadata: metadata.map(Into::into),
                    inclusion_proof,
                };
                let note = CommittedNote::try_from(v1_record)?;

                let expected_id = NoteId::new(details_commitment, note.metadata());
                if expected_id != *note.note_id() {
                    return Err(RpcError::InvalidResponse(format!(
                        "node returned note ID {} that does not match details commitment and metadata ({expected_id})",
                        note.note_id()
                    )));
                }

                Ok(SyncNotesItem::Note(SyncNoteRecord { note, details_commitment }))
            },
        }
    }
}

impl RpcStreamMethod for SyncNotes {
    type Item = SyncNotesItem;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::SyncNotesRequest {
            range: Some(self.range.into()),
            note_tags: self.note_tags.iter().map(|&tag| tag.into()).collect(),
        };

        client
            .open_v2_stream(
                RpcEndpoint::SyncNotes,
                move |mut rpc_api| {
                    let request = request.clone();
                    async move { rpc_api.v2.sync_notes(request).await }
                },
                Self::decode,
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        match item {
            SyncNotesItem::Block(block) => {
                let block_num = block.block_header.block_num();
                if !self.range.contains(block_num) {
                    return Err(RpcError::InvalidResponse(format!(
                        "node sent note block {block_num} outside requested range ({:?}, {}]",
                        self.range.from_block_exclusive, self.range.to_block_inclusive,
                    )));
                }
                if let Some(previous) = self.current_block_num
                    && block_num <= previous
                {
                    return Err(RpcError::InvalidResponse(format!(
                        "node sent note block {block_num} after block {previous}"
                    )));
                }
                self.current_block_num = Some(block_num);
            },
            SyncNotesItem::Note(record) => {
                let Some(current_block) = self.current_block_num else {
                    return Err(RpcError::InvalidResponse(
                        "node sent a note before its block frame".to_string(),
                    ));
                };
                if record.note.block_num() != current_block {
                    return Err(RpcError::InvalidResponse(format!(
                        "node sent note {} for block {} under block frame {current_block}",
                        record.note.note_id(),
                        record.note.block_num(),
                    )));
                }
                let tag = record.note.tag();
                if !self.note_tags.contains(&tag) {
                    let list = self
                        .note_tags
                        .iter()
                        .map(ToString::to_string)
                        .collect::<Vec<_>>()
                        .join(", ");
                    return Err(RpcError::InvalidResponse(format!(
                        "node returned note with tag {tag} but [{list}] were requested"
                    )));
                }
            },
        }

        Ok(())
    }
}
