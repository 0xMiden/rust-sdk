//! The Guardian responses that need more than decoding.

use miden_protocol::Word;
use miden_protocol::note::{NoteId, NoteType};
use serde::Deserialize;
use serde_json::Value;

use super::{invalid, parse_account_id, parse_word};
use crate::errors::GuardedClientError;
use crate::types::{
    AbandonStatus,
    ExecutionFailure,
    GuardianExecution,
    GuardianExecutionState,
    HistoryAsset,
    HistoryEntry,
    HistoryNote,
    HistoryPage,
};

/// Reason of a transaction that Guardian discarded at the request of a client.
const CLIENT_ABANDONED: &str = "client_abandoned";

#[derive(Deserialize)]
pub(super) struct HistoryResponse {
    items: Vec<HistoryItem>,
    next_cursor: Option<String>,
}

impl HistoryResponse {
    pub(super) fn parse(self) -> Result<HistoryPage, GuardedClientError> {
        Ok(HistoryPage {
            entries: self.items.into_iter().map(HistoryItem::parse).collect::<Result<_, _>>()?,
            next_cursor: self.next_cursor,
        })
    }
}

#[derive(Deserialize)]
struct HistoryItem {
    nonce: u64,
    timestamp: String,
    new_commitment: Option<String>,
    input_notes: Vec<HistoryNoteItem>,
    output_notes: Vec<HistoryNoteItem>,
}

impl HistoryItem {
    fn parse(self) -> Result<HistoryEntry, GuardedClientError> {
        let parse_notes = |notes: Vec<HistoryNoteItem>| {
            notes.into_iter().map(HistoryNoteItem::parse).collect::<Result<_, _>>()
        };
        Ok(HistoryEntry {
            nonce: self.nonce,
            timestamp: self.timestamp,
            new_commitment: self.new_commitment.as_deref().map(parse_word).transpose()?,
            input_notes: parse_notes(self.input_notes)?,
            output_notes: parse_notes(self.output_notes)?,
        })
    }
}

#[derive(Deserialize)]
struct HistoryNoteItem {
    note_id: String,
    note_type: NoteTypeItem,
    assets: Vec<HistoryAssetItem>,
    sender: Option<String>,
    recipient: Option<String>,
}

impl HistoryNoteItem {
    fn parse(self) -> Result<HistoryNote, GuardedClientError> {
        let parse_account = |id: Option<String>| id.as_deref().map(parse_account_id).transpose();
        Ok(HistoryNote {
            note_id: NoteId::try_from_hex(&self.note_id).map_err(invalid)?,
            note_type: match self.note_type {
                NoteTypeItem::Public => NoteType::Public,
                NoteTypeItem::Private => NoteType::Private,
            },
            assets: self
                .assets
                .into_iter()
                .map(HistoryAssetItem::parse)
                .collect::<Result<_, _>>()?,
            sender: parse_account(self.sender)?,
            recipient: parse_account(self.recipient)?,
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum NoteTypeItem {
    Public,
    Private,
}

#[derive(Deserialize)]
struct HistoryAssetItem {
    asset_id: String,
    kind: AssetKindItem,
    amount: Option<String>,
}

impl HistoryAssetItem {
    fn parse(self) -> Result<HistoryAsset, GuardedClientError> {
        let faucet_id = parse_account_id(&self.asset_id)?;
        Ok(match self.kind {
            AssetKindItem::Fungible => {
                let amount = self.amount.ok_or_else(|| invalid("fungible asset without amount"))?;
                HistoryAsset::Fungible {
                    faucet_id,
                    amount: amount.parse().map_err(invalid)?,
                }
            },
            AssetKindItem::NonFungible => HistoryAsset::NonFungible { faucet_id },
        })
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AssetKindItem {
    Fungible,
    NonFungible,
}

/// A transaction that Guardian holds, with the fields that tell how an abandon request ended.
#[derive(Deserialize)]
pub(super) struct DeltaRecord {
    new_commitment: Option<String>,
    status: DeltaStatus,
}

impl DeltaRecord {
    /// Returns how a request to abandon the transaction with account commitment `commitment` ended,
    /// given that Guardian holds this transaction at its nonce.
    pub(super) fn abandon_status(
        &self,
        commitment: Word,
    ) -> Result<AbandonStatus, GuardedClientError> {
        let same_transaction =
            self.new_commitment.as_deref().map(parse_word).transpose()? == Some(commitment);
        Ok(match (same_transaction, &self.status) {
            (_, DeltaStatus::Candidate) => AbandonStatus::Waiting,
            // Another transaction took the nonce.
            (false, DeltaStatus::Canonical) => AbandonStatus::Abandoned,
            (true, DeltaStatus::Canonical) => AbandonStatus::Landed,
            (true, DeltaStatus::Retained) => AbandonStatus::Retained,
            (true, DeltaStatus::Discarded { reason })
                if reason.as_deref() == Some(CLIENT_ABANDONED) =>
            {
                AbandonStatus::Abandoned
            },
            _ => AbandonStatus::Unexpected,
        })
    }
}

#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum DeltaStatus {
    Candidate,
    Canonical,
    Retained,
    Discarded {
        reason: Option<String>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
pub(super) struct ExecutionEnvelope {
    proposal_id: String,
    state: String,
    error: Option<ExecutionErrorBody>,
}

impl ExecutionEnvelope {
    pub(super) fn parse(self) -> Result<GuardianExecution, GuardedClientError> {
        let state = match self.state.as_str() {
            "pending" => GuardianExecutionState::Pending,
            "proving" => GuardianExecutionState::Proving,
            "submitted" => GuardianExecutionState::Submitted,
            "committed" => GuardianExecutionState::Committed,
            "failed" => {
                let error = self.error.ok_or_else(|| invalid("failed execution without error"))?;
                GuardianExecutionState::Failed(ExecutionFailure {
                    code: error.code,
                    message: error.message,
                    meta_json: error.meta.map(|meta| meta.to_string()),
                })
            },
            other => return Err(invalid(format_args!("unknown execution state {other}"))),
        };
        Ok(GuardianExecution {
            proposal_id: parse_word(&self.proposal_id)?,
            state,
        })
    }
}

#[derive(Deserialize)]
struct ExecutionErrorBody {
    code: String,
    message: String,
    meta: Option<Value>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn abandon_status_follows_the_transaction_at_the_nonce() {
        let abandoned = Word::from([1u32, 0, 0, 0]);
        let other = Word::from([2u32, 0, 0, 0]);
        let status = |new_commitment: Word, status: serde_json::Value| {
            let record: DeltaRecord = serde_json::from_value(
                json!({ "new_commitment": new_commitment.to_hex(), "status": status }),
            )
            .unwrap();
            record.abandon_status(abandoned).unwrap()
        };

        let candidate = json!({ "status": "candidate", "timestamp": "t" });
        assert_eq!(status(abandoned, candidate.clone()), AbandonStatus::Waiting);
        assert_eq!(status(other, candidate), AbandonStatus::Waiting);
        let canonical = json!({ "status": "canonical", "timestamp": "t" });
        assert_eq!(status(abandoned, canonical.clone()), AbandonStatus::Landed);
        assert_eq!(status(other, canonical), AbandonStatus::Abandoned);
        let retained = json!({ "status": "retained" });
        assert_eq!(status(abandoned, retained.clone()), AbandonStatus::Retained);
        assert_eq!(status(other, retained), AbandonStatus::Unexpected);
        assert_eq!(
            status(abandoned, json!({ "status": "discarded", "reason": "client_abandoned" })),
            AbandonStatus::Abandoned
        );
        assert_eq!(
            status(abandoned, json!({ "status": "discarded", "reason": "expired" })),
            AbandonStatus::Unexpected
        );
    }
}
