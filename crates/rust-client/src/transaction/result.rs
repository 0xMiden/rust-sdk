use alloc::string::ToString;
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::fmt;

use miden_client_proto::{self as proto, ProtoDecodeError, ProtobufValue, required};
use miden_objects::proto::primitives;
use miden_protocol::account::AccountPatch;
use miden_protocol::block::BlockNumber;
use miden_protocol::note::{NoteDetails, NoteTag};
use miden_protocol::transaction::{
    ExecutedTransaction,
    InputNote,
    InputNotes,
    ProvableTransaction,
    RawOutputNotes,
    TransactionArgs,
    TransactionId,
    TransactionInputs,
    TransactionWitness,
};
use miden_protocol::vm::ExecutionWitness;
use miden_tx::TransactionProverError;

// TRANSACTION RESULT
// ================================================================================================

/// Contains the executed transaction and the notes that the client expects to receive.
///
/// [`Client::execute_transaction`](crate::Client::execute_transaction) also records the execution
/// witness that the prover needs.
#[derive(Clone, PartialEq)]
pub struct TransactionResult {
    transaction: ExecutedTransaction,
    future_notes: Vec<(NoteDetails, NoteTag)>,
    // The prover consumes the witness. Keep the encoded form so a caller can retry a proof.
    execution_witness: Option<Arc<primitives::ExecutionWitness>>,
}

impl fmt::Debug for TransactionResult {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("TransactionResult")
            .field("transaction", &self.transaction)
            .field("future_notes", &self.future_notes)
            .field("has_execution_witness", &self.execution_witness.is_some())
            .finish()
    }
}

impl TransactionResult {
    /// Wraps an executed transaction without a witness. The client cannot prove this result.
    pub fn new(
        transaction: ExecutedTransaction,
        future_notes: Vec<(NoteDetails, NoteTag)>,
    ) -> Self {
        Self {
            transaction,
            future_notes,
            execution_witness: None,
        }
    }

    /// Keeps the execution witness so that the client can prove the transaction.
    pub fn from_provable(
        transaction: ProvableTransaction,
        future_notes: Vec<(NoteDetails, NoteTag)>,
    ) -> Self {
        let (transaction, witness) = transaction.into_parts();
        Self {
            transaction,
            future_notes,
            execution_witness: Some(Arc::new(witness.into())),
        }
    }

    /// Checks that the recorded execution matches the effects of the transaction.
    pub fn transaction_witness(&self) -> Result<TransactionWitness, TransactionProverError> {
        let encoded = self.execution_witness.as_deref().ok_or_else(|| {
            TransactionProverError::other("the transaction result has no execution witness")
        })?;
        let witness = ExecutionWitness::try_from(encoded).map_err(|err| {
            TransactionProverError::other_with_source("invalid execution witness", err)
        })?;
        TransactionWitness::new(self.transaction.clone().into(), witness).map_err(|err| {
            TransactionProverError::other_with_source(
                "execution witness does not match the transaction",
                err,
            )
        })
    }

    /// Returns a unique identifier of this transaction.
    pub fn id(&self) -> TransactionId {
        self.transaction.id()
    }

    /// Returns the [`ExecutedTransaction`].
    pub fn executed_transaction(&self) -> &ExecutedTransaction {
        &self.transaction
    }

    /// Returns the output notes that were generated as a result of the transaction execution.
    pub fn created_notes(&self) -> &RawOutputNotes {
        self.transaction.output_notes()
    }

    /// Returns the list of notes that might be created in the future as a result of the transaction
    /// execution.
    pub fn future_notes(&self) -> &[(NoteDetails, NoteTag)] {
        &self.future_notes
    }

    /// Returns the block against which the transaction was executed.
    pub fn block_num(&self) -> BlockNumber {
        self.transaction.block_header().block_num()
    }

    /// Returns transaction's [`TransactionArgs`].
    pub fn transaction_arguments(&self) -> &TransactionArgs {
        self.transaction.tx_args()
    }

    /// Returns a reference to the [`TransactionInputs`].
    pub fn tx_inputs(&self) -> &TransactionInputs {
        self.transaction.tx_inputs()
    }

    /// Returns the [`AccountPatch`] that describes the change of state for the executing account.
    pub fn account_patch(&self) -> &AccountPatch {
        self.transaction.account_patch()
    }

    /// Returns input notes that were consumed as part of the transaction.
    pub fn consumed_notes(&self) -> &InputNotes<InputNote> {
        self.transaction.tx_inputs().input_notes()
    }
}

impl From<&TransactionResult> for TransactionInputs {
    fn from(value: &TransactionResult) -> Self {
        value.executed_transaction().tx_inputs().clone()
    }
}

impl From<TransactionResult> for TransactionInputs {
    fn from(value: TransactionResult) -> Self {
        let (inputs, ..) = value.transaction.into_parts();
        inputs
    }
}

impl From<TransactionResult> for ExecutedTransaction {
    fn from(tx_result: TransactionResult) -> ExecutedTransaction {
        tx_result.transaction
    }
}

// SERIALIZATION
// ================================================================================================

impl ProtobufValue for TransactionResult {
    type Message = proto::TransactionResult;

    fn to_proto(&self) -> Self::Message {
        Self::Message {
            executed_transaction: Some(self.transaction.to_proto()),
            future_notes: self.future_notes.iter().map(ProtobufValue::to_proto).collect(),
            execution_witness: self.execution_witness.as_deref().cloned(),
        }
    }

    fn from_proto(result: Self::Message) -> Result<Self, ProtoDecodeError> {
        let result = Self {
            transaction: ExecutedTransaction::from_proto(required(
                result.executed_transaction,
                "transaction result",
                "executed transaction",
            )?)?,
            future_notes: result
                .future_notes
                .into_iter()
                .map(<(NoteDetails, NoteTag)>::from_proto)
                .collect::<Result<Vec<_>, _>>()?,
            execution_witness: result.execution_witness.map(Arc::new),
        };
        if result.execution_witness.is_some() {
            result
                .transaction_witness()
                .map_err(|err| ProtoDecodeError::InvalidValue(err.to_string()))?;
        }
        Ok(result)
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use alloc::boxed::Box;

    use miden_client_proto::{ProtobufValue, decode, encode};
    use miden_protocol::account::AccountId;
    use miden_protocol::asset::{Asset, FungibleAsset};
    use miden_protocol::note::{NoteDetails, NoteTag, NoteType};
    use miden_protocol::testing::account_id::{
        ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET,
        ACCOUNT_ID_SENDER,
    };
    use miden_testing::{Auth, MockChainBuilder, MockTransactionInput};

    use super::TransactionResult;

    /// The executed transaction consumes a P2ID note, and the result expects the same note as a
    /// future note, so both fields carry data.
    #[tokio::test]
    async fn transaction_result_round_trips() {
        let sender_id = AccountId::try_from(ACCOUNT_ID_SENDER).unwrap();
        let faucet_id = AccountId::try_from(ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET).unwrap();
        let asset = Asset::from(FungibleAsset::new(faucet_id, 100).unwrap());

        let mut builder = MockChainBuilder::new();
        let account = builder.add_existing_mock_account(Auth::IncrNonce).unwrap();
        let note = builder
            .add_p2id_note(sender_id, account.id(), &[asset], NoteType::Public)
            .unwrap();
        let mut chain = builder.build().unwrap();
        chain.prove_next_block().unwrap();

        let executed_transaction = Box::pin(
            chain
                .build_transaction(MockTransactionInput::Account(account.clone()))
                .unauthenticated_input_note(note.clone())
                .build()
                .unwrap()
                .execute_provable(),
        )
        .await
        .unwrap();

        let future_notes =
            vec![(NoteDetails::from(note), NoteTag::with_account_target(account.id()))];
        let result = TransactionResult::from_provable(executed_transaction, future_notes);

        let decoded = decode::<TransactionResult>(&encode(&result)).unwrap();
        assert_eq!(decoded, result);
        assert_eq!(decoded.transaction_witness().unwrap().effects().transaction_id(), result.id());

        let mut encoded = result.to_proto();
        encoded.execution_witness = Some(super::primitives::ExecutionWitness::default());
        assert!(TransactionResult::from_proto(encoded).is_err());

        let mut encoded = result.to_proto();
        encoded.execution_witness = None;
        let unprovable = TransactionResult::from_proto(encoded).unwrap();
        assert_eq!(unprovable.id(), result.id());
        assert!(unprovable.transaction_witness().is_err());
    }
}
