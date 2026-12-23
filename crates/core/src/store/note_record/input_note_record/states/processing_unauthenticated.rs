use alloc::string::ToString;

use miden_protocol::account::AccountId;
use miden_protocol::block::{BlockHeader, BlockNumber};
use miden_protocol::note::{NoteId, NoteInclusionProof, NoteMetadata};
use miden_protocol::transaction::TransactionId;

use super::{
    ConsumedExternalNoteState,
    ConsumedUnauthenticatedLocalNoteState,
    ExpectedNoteState,
    InputNoteState,
    NoteStateHandler,
    NoteSubmissionData,
};
use crate::errors::NoteRecordError;
use crate::transaction::ConsumerTransaction;

/// Information related to notes in the [`InputNoteState::ProcessingUnauthenticated`] state.
#[derive(Clone, Debug, PartialEq)]
pub struct ProcessingUnauthenticatedNoteState {
    /// Metadata associated with the note, including sender, note type, tag and other additional
    /// information.
    pub metadata: NoteMetadata,
    /// Block height after which the note is expected to be committed.
    pub after_block_num: BlockNumber,
    /// Information about the submission of the note.
    pub submission_data: NoteSubmissionData,
}

impl NoteStateHandler for ProcessingUnauthenticatedNoteState {
    fn inclusion_proof_received(
        &self,
        _inclusion_proof: NoteInclusionProof,
        _metadata: NoteMetadata,
    ) -> Result<Option<InputNoteState>, NoteRecordError> {
        Ok(None)
    }

    fn consumed_externally(
        &self,
        nullifier_block_height: BlockNumber,
        consumer_account: Option<AccountId>,
    ) -> Result<Option<InputNoteState>, NoteRecordError> {
        Ok(Some(
            ConsumedExternalNoteState {
                nullifier_block_height,
                consumer_account,
                consumed_tx_order: None,
                metadata: Some(self.metadata),
            }
            .into(),
        ))
    }

    fn block_header_received(
        &self,
        _note_id: NoteId,
        _block_header: &BlockHeader,
    ) -> Result<Option<InputNoteState>, NoteRecordError> {
        Ok(None)
    }

    fn consumed_locally(
        &self,
        _consumer_account: miden_protocol::account::AccountId,
        _consumer_transaction: ConsumerTransaction,
        _current_timestamp: Option<u64>,
    ) -> Result<Option<InputNoteState>, NoteRecordError> {
        Err(NoteRecordError::NoteNotConsumable("Note being consumed".to_string()))
    }

    fn transaction_committed(
        &self,
        transaction_id: TransactionId,
        block_height: BlockNumber,
    ) -> Result<Option<InputNoteState>, NoteRecordError> {
        if self
            .submission_data
            .consumer_transaction
            .id()
            .is_some_and(|id| *id != transaction_id)
        {
            return Err(NoteRecordError::StateTransitionError(
                "Transaction ID does not match the expected value".to_string(),
            ));
        }

        Ok(Some(
            ConsumedUnauthenticatedLocalNoteState {
                metadata: self.metadata,
                nullifier_block_height: block_height,
                submission_data: NoteSubmissionData {
                    consumer_transaction: ConsumerTransaction::Known(transaction_id),
                    ..self.submission_data
                },
                consumed_tx_order: None,
            }
            .into(),
        ))
    }

    fn transaction_discarded(
        &self,
        consumer_account: AccountId,
        consumer_transaction: ConsumerTransaction,
    ) -> Result<Option<InputNoteState>, NoteRecordError> {
        if consumer_account != self.submission_data.consumer_account
            || consumer_transaction != self.submission_data.consumer_transaction
        {
            return Ok(None);
        }

        Ok(Some(
            ExpectedNoteState {
                metadata: Some(self.metadata),
                after_block_num: self.after_block_num,
                tag: Some(self.metadata.tag()),
            }
            .into(),
        ))
    }

    fn metadata(&self) -> Option<&NoteMetadata> {
        Some(&self.metadata)
    }

    fn inclusion_proof(&self) -> Option<&NoteInclusionProof> {
        None
    }

    fn consumer_transaction(&self) -> Option<&ConsumerTransaction> {
        Some(&self.submission_data.consumer_transaction)
    }
}

impl From<ProcessingUnauthenticatedNoteState> for InputNoteState {
    fn from(state: ProcessingUnauthenticatedNoteState) -> Self {
        InputNoteState::ProcessingUnauthenticated(state)
    }
}
