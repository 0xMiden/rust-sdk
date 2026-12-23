//! Provides APIs for creating, executing, proving, and submitting transactions to the Miden
//! network.
//!
//! ## Overview
//!
//! This module enables clients to:
//!
//! - Build transaction requests using the [`TransactionRequestBuilder`].
//!   - [`TransactionRequestBuilder`] contains simple builders for standard transaction types, such
//!     as `p2id` (pay-to-id)
//! - Execute transactions via the local transaction executor and generate a [`TransactionResult`]
//!   that includes execution details and relevant notes for state tracking.
//! - Prove transactions (locally or remotely) using a [`TransactionProver`] and submit the proven
//!   transactions to the network.
//! - Track and update the state of transactions, including their status (e.g., `Pending`,
//!   `Committed`, or `Discarded`).
//!
//! ## Example
//!
//! The following example demonstrates how to create and submit a transaction:
//!
//! ```rust
//! use miden_client::Client;
//! use miden_client::auth::TransactionAuthenticator;
//! use miden_client::crypto::Rng;
//! use miden_client::transaction::{PaymentNoteDescription, TransactionRequestBuilder};
//! use miden_protocol::account::AccountId;
//! use miden_protocol::asset::FungibleAsset;
//! use miden_protocol::note::NoteType;
//! # use std::error::Error;
//!
//! /// Executes, proves and submits a P2ID transaction.
//! ///
//! /// This transaction is executed by `sender_id`, and creates an output note
//! /// containing 100 tokens of `faucet_id`'s fungible asset.
//! async fn create_and_submit_transaction<
//!     R: rand::Rng,
//!     AUTH: TransactionAuthenticator + Sync + 'static,
//! >(
//!     client: &mut Client<AUTH>,
//!     sender_id: AccountId,
//!     target_id: AccountId,
//!     faucet_id: AccountId,
//! ) -> Result<(), Box<dyn Error>> {
//!     // Create an asset representing the amount to be transferred.
//!     let asset = FungibleAsset::new(faucet_id, 100)?;
//!
//!     // Build a transaction request for a pay-to-id transaction.
//!     let tx_request = TransactionRequestBuilder::new().build_pay_to_id(
//!         PaymentNoteDescription::new(vec![asset.into()], sender_id, target_id),
//!         NoteType::Private,
//!         client.rng(),
//!     )?;
//!
//!     // Execute, prove, and submit the transaction in a single call.
//!     let _tx_id = client.submit_new_transaction(sender_id, tx_request).await?;
//!
//!     Ok(())
//! }
//! ```
//!
//! For more detailed information about each function and error type, refer to the specific API
//! documentation.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::sync::Arc;
use alloc::vec::Vec;

use miden_client_core::store::AccountRecord;
use miden_protocol::account::{
    Account,
    AccountCode,
    AccountCodeInterface,
    AccountHeader,
    AccountId,
    PartialAccount,
};
use miden_protocol::assembly::mast::{MastForest, MastNodeId, SparseMastForest};
use miden_protocol::asset::Asset;
use miden_protocol::block::account_tree::AccountWitness;
use miden_protocol::block::{BlockHeader, BlockNumber};
use miden_protocol::code::ProcedureRoot;
use miden_protocol::crypto::SequentialCommit;
use miden_protocol::errors::AssetError;
use miden_protocol::note::{
    Note,
    NoteAttachments,
    NoteDetails,
    NoteId,
    NoteRecipient,
    NoteScript,
    NoteScriptRoot,
    NoteTag,
};
use miden_protocol::protocol_config::ProtocolConfig;
use miden_protocol::transaction::{PartialBlockchain, ToInputNoteCommitments};
use miden_protocol::vm::MIN_STACK_DEPTH;
#[cfg(feature = "trace")]
use miden_protocol::vm::Package;
use miden_protocol::{Felt, Word};
use miden_standards::account::auth::{
    FeeConversionInfo,
    MultisigAuthArgs,
    commit_fee_conversion_info,
};
use miden_standards::account::faucets::{FungibleFaucet, NonFungibleFaucet};
use miden_standards::account::interface::AccountComponentInterfaceExt;
use miden_standards::note::TxFeeNote;
use miden_tx::{DataStore, NoteConsumptionChecker, TransactionExecutor};
use tracing::info;

use super::Client;
use crate::ClientError;
use crate::note::{NoteScreenerError, NoteUpdates, StandardNote};
use crate::rpc::domain::account::{AccountFetch, GetAccountRequest, VaultFetch};
use crate::rpc::encryption::{TransactionEncryptionKey, seal_transaction_inputs};
use crate::rpc::{AccountStateAt, NodeRpcClient, RpcError};
use crate::store::data_store::{
    ClientDataStore,
    build_partial_mmr_and_headers_with_fallback,
    is_known_code,
};
use crate::store::input_note_states::ExpectedNoteState;
use crate::store::{
    InputNoteRecord,
    InputNoteState,
    NoteFilter,
    NoteRecordError,
    OutputNoteRecord,
    Store,
    StoreError,
    TransactionFilter,
};
use crate::sync::NoteTagRecord;

pub mod batch;
pub use batch::{BatchBuilder, BatchBuilderError, ProvenBatchSubmission};

#[cfg(feature = "dap")]
mod dap_executor;
mod guarded;
pub use guarded::{GuardedTransaction, multisig_approval_expiration};
pub(crate) use guarded::{derive_account_update, has_executed_transaction};
#[cfg(any(feature = "dap", feature = "trace"))]
mod package;
mod prover;
#[cfg(feature = "trace")]
pub mod trace;
pub use miden_client_core::transaction::{
    BatchStoreUpdate,
    ConsumerTransaction,
    DiscardCause,
    GuardedOutcome,
    GuardedTransactionRecord,
    TransactionDetails,
    TransactionRecord,
    TransactionStatus,
    TransactionStatusVariant,
    TransactionStoreUpdate,
};
pub use prover::TransactionProver;

mod request;
pub use request::{
    ForeignAccount,
    InputNoteAuthentication,
    NoteArgs,
    PaymentNoteDescription,
    PswapTransactionData,
    RequestAuthArgs,
    RequestInputNote,
    RequestTransactionScript,
    SwapTransactionData,
    TransactionRequest,
    TransactionRequestBuilder,
    TransactionRequestError,
    build_fpi_script,
};

mod observer;
pub use observer::TransactionObserver;

mod result;
// RE-EXPORTS
// ================================================================================================
pub use miden_protocol::transaction::{
    AccountInputs,
    ExecutedTransaction,
    InputNote,
    InputNotes,
    LogTopic,
    OutputNote,
    OutputNotes,
    ProvableTransaction,
    ProvenTransaction,
    PublicOutputNote,
    RawOutputNote,
    RawOutputNotes,
    TransactionArgs,
    TransactionCodePatch,
    TransactionFee,
    TransactionFeeError,
    TransactionId,
    TransactionInputs,
    TransactionKernel,
    TransactionLog,
    TransactionLogError,
    TransactionLogs,
    TransactionLogsCollection,
    TransactionScript,
    TransactionScriptRoot,
    TransactionSummary,
    TransactionWitness,
};
pub use miden_protocol::vm::{AdviceInputs, AdviceMap};
pub use miden_standards::account::interface::{AccountComponentInterface, AccountInterface};
pub use miden_standards::tx_script::{
    ExpirationTransactionScript,
    SendNotesTransactionScript,
    SendNotesTransactionScriptError,
};
pub use miden_tx::auth::TransactionAuthenticator;
pub use miden_tx::{
    DataStoreError,
    LocalTransactionProver,
    Prover,
    TransactionExecutorError,
    TransactionProverError,
};
pub use result::TransactionResult;

pub use crate::rpc::domain::transaction::TransactionLogsInfo;

// CONSTANTS
// ================================================================================================

/// Salt of the default single-sig auth args when the request declares none.
///
/// The signed transaction summary covers the auth args. A fixed salt makes repeated executions
/// produce the same summary, so a signature over it stays valid.
pub(crate) const NATIVE_FEE_CONVERSION_SALT: Word = Word::empty();

/// Transaction management methods
impl<AUTH> Client<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    // TRANSACTION DATA RETRIEVAL
    // --------------------------------------------------------------------------------------------

    /// Retrieves tracked transactions, filtered by [`TransactionFilter`].
    pub async fn get_transactions(
        &self,
        filter: TransactionFilter,
    ) -> Result<Vec<TransactionRecord>, ClientError> {
        self.store.get_transactions(filter).await.map_err(Into::into)
    }

    /// Returns the guarded transactions: at most one for each account.
    ///
    /// The client keeps a guarded transaction until the sync finds it in a block. Then
    /// [`Self::get_transactions`] returns it as a committed transaction. The result includes a
    /// guarded transaction that was discarded until its account saves another one.
    pub async fn get_guarded_transactions(
        &self,
    ) -> Result<Vec<GuardedTransactionRecord>, ClientError> {
        self.store.get_guarded_transactions().await.map_err(Into::into)
    }

    /// Returns the logs that a tracked transaction emitted, in emission order.
    ///
    /// The store records the logs when the transaction is applied, so this method does not contact
    /// the node. It returns `None` if the client does not track the transaction.
    ///
    /// The store keeps the logs of a discarded transaction, so this method also returns them. The
    /// network did not apply these logs.
    pub async fn get_transaction_logs(
        &self,
        transaction_id: TransactionId,
    ) -> Result<Option<TransactionLogs>, ClientError> {
        self.store.get_transaction_logs(transaction_id).await.map_err(Into::into)
    }

    // TRANSACTION
    // --------------------------------------------------------------------------------------------

    /// Executes a transaction specified by the request against the specified account, proves it,
    /// submits it to the network, and updates the local database.
    ///
    /// Uses the client's default prover (configured via [`crate::builder::ClientBuilder::prover`]).
    pub async fn submit_new_transaction(
        &mut self,
        account_id: AccountId,
        transaction_request: TransactionRequest,
    ) -> Result<TransactionId, ClientError> {
        let prover = self.tx_prover.clone();
        self.submit_new_transaction_with_prover(account_id, transaction_request, prover)
            .await
    }

    /// Executes a transaction specified by the request against the specified account, proves it
    /// with the provided prover, submits it to the network, and updates the local database.
    ///
    /// This is useful for falling back to a different prover (e.g., local) when the default prover
    /// (e.g., remote) fails with a [`ClientError::TransactionProvingError`].
    pub async fn submit_new_transaction_with_prover(
        &mut self,
        account_id: AccountId,
        transaction_request: TransactionRequest,
        tx_prover: Arc<dyn TransactionProver>,
    ) -> Result<TransactionId, ClientError> {
        // Fail before any proof if the account cannot take a new submission.
        self.ensure_no_guarded_transaction(&[account_id]).await?;

        // Register any missing NTX scripts before the main transaction. The registration path
        // contains its own full execute -> prove -> submit pipeline.
        if !transaction_request.expected_ntx_scripts().is_empty() {
            Box::pin(self.ensure_ntx_scripts_registered(
                account_id,
                transaction_request.expected_ntx_scripts(),
                tx_prover.clone(),
            ))
            .await?;
        }

        let tx_result = self.execute_transaction(account_id, transaction_request).await?;
        let tx_id = tx_result.executed_transaction().id();

        let proven_transaction = self.prove_transaction_with(&tx_result, tx_prover).await?;
        let submission_height =
            self.submit_proven_transaction(proven_transaction, &tx_result).await?;

        // The transaction has been accepted by the node; the local store update is a separate step
        // that can fail independently. On failure, return a distinct error carrying the pending
        // update so the caller can decide how to recover (re-apply later via
        // `apply_transaction_update`, persist for the next session, etc.).
        //
        // The update is boxed so it does not inflate the enclosing future across await points
        // (triggers clippy::large_futures).
        let tx_update =
            Box::new(self.get_transaction_store_update(&tx_result, submission_height).await?);

        if let Err(apply_err) = self.apply_transaction_update((*tx_update).clone()).await {
            info!(
                "apply_transaction_update failed for submitted tx {tx_id}; returning \
                 ApplyTransactionAfterSubmitFailed with the pending update attached: {apply_err}"
            );
            return Err(ClientError::ApplyTransactionAfterSubmitFailed {
                pending_update: tx_update,
                source: Box::new(apply_err),
            });
        }

        // Fire transaction observers (mirrors `apply_transaction`). Per-observer failures are
        // logged and never propagate — they're feature-specific side-channels, not part of the
        // submit contract.
        for observer in &self.transaction_observers {
            crate::errors::log_observer_failure(
                observer.name(),
                "TransactionObserver::apply",
                observer.apply(&tx_result).await,
            );
        }

        Ok(tx_id)
    }

    /// Saves the guarded transaction of a multisig account: a transaction that a guardian executes
    /// from its signed summary. The account must have one of the standard multisig auth components.
    ///
    /// Call this before the summary goes to the party that executes the transaction. The store
    /// reserves the input notes of the transaction and does not change the account. When a block
    /// includes a transaction that starts from the same account state and consumes the same input
    /// notes, the sync checks that it executed the summary, and records it as a committed
    /// transaction with its ID. For a private account, the sync derives the new account state from
    /// the summary and the fee that the transaction paid. If the result is not the state in the
    /// network, the sync discards the guarded transaction and locks the account.
    ///
    /// The account cannot submit another transaction until this one commits or is discarded. The
    /// sync discards it when it expires, or when another transaction changes the account or
    /// consumes one of its input notes. [`Self::discard_guarded_transaction`] discards it manually.
    /// [`Self::get_guarded_transactions`] returns the transaction until it commits or until the
    /// account saves another one.
    ///
    /// If you submit a transaction of the account in separate steps, call
    /// [`Self::apply_transaction`] before this method. The client does not know the submitted
    /// transaction until then.
    ///
    /// If another transaction changes the account first, the guardian can still execute the summary
    /// from the new account state. Save the summary again to track it.
    ///
    /// # Errors
    ///
    /// - Returns [`ClientError::AccountDataNotFound`] if the client does not track the account.
    /// - Returns [`ClientError::AccountLocked`] if the account is locked.
    /// - Returns [`ClientError::AccountAwaitsTransaction`] if the account has a pending transaction
    ///   or a guarded transaction.
    /// - Returns [`ClientError::TransactionExpired`] if the transaction expired at or before the
    ///   sync height of the client.
    /// - Returns [`ClientError::AccountError`] if the account does not have a multisig auth
    ///   component, if it is private and has the smart multisig auth component, or if the summary
    ///   does not apply to it.
    pub async fn save_guarded_transaction(
        &mut self,
        transaction: &GuardedTransaction,
    ) -> Result<(), ClientError> {
        let summary = transaction.summary();
        let account_id = summary.account_delta().id();

        let account_record = self
            .store
            .get_account(account_id)
            .await?
            .ok_or(ClientError::AccountDataNotFound(account_id))?;
        if account_record.is_locked() {
            return Err(ClientError::AccountLocked(account_id));
        }
        let account = Account::try_from(account_record)?;

        let pending = self.store.get_transactions(TransactionFilter::Uncommitted).await?;
        if let Some(pending) = pending.iter().find(|tx| tx.details.account_id == account_id) {
            return Err(ClientError::AccountAwaitsTransaction {
                account_id,
                transaction: ConsumerTransaction::Known(pending.id),
            });
        }
        self.ensure_no_guarded_transaction(&[account_id]).await?;

        let sync_height = self.store.get_sync_height().await?;
        let expiration_block_num = transaction.expiration_block_num();
        if expiration_block_num <= sync_height {
            return Err(ClientError::TransactionExpired { account_id, expiration_block_num });
        }

        let account_patch = transaction.account_patch(&account)?;
        let mut final_account = account.clone();
        final_account.apply_patch(&account_patch)?;

        let details = TransactionDetails {
            account_id,
            init_account_state: account.initial_commitment(),
            final_account_state: final_account.to_commitment(),
            input_note_nullifiers: summary
                .input_notes()
                .iter()
                .map(|note| note.nullifier().as_word())
                .collect(),
            output_notes: summary.output_notes().clone(),
            block_num: summary.block_number(),
            submission_height: sync_height,
            expiration_block_num,
            creation_timestamp: self.store.get_current_timestamp().unwrap_or_default(),
        };
        let guarded_transaction = GuardedTransactionRecord {
            details,
            summary_commitment: summary.to_commitment(),
            final_account_header: AccountHeader::from(&final_account),
            account_patch,
            discard_cause: None,
        };

        let note_updates = self
            .transaction_note_updates(
                account_id,
                ConsumerTransaction::Guarded,
                summary.input_notes(),
                summary.output_notes(),
                &[],
                sync_height,
            )
            .await?;
        let new_tags = expected_note_tags(&note_updates);

        self.store
            .insert_guarded_transaction(guarded_transaction, note_updates, new_tags)
            .await?;
        Ok(())
    }

    /// Discards the guarded transaction that `account_id` waits for, and releases its input notes.
    ///
    /// Use this if the guardian will not execute the transaction, for example because it rejects
    /// the summary. Without this call, the account waits until the transaction expires.
    ///
    /// The discard is local. If the guardian executes the summary later, the sync does not look for
    /// the transaction: a public account takes the network state, and a private account is locked.
    /// To track the transaction again, save the summary again.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::NoGuardedTransaction`] if the account does not wait for a guarded
    /// transaction.
    pub async fn discard_guarded_transaction(
        &mut self,
        account_id: AccountId,
    ) -> Result<(), ClientError> {
        let mut transaction = self
            .waiting_transactions()
            .await?
            .into_iter()
            .find(|guarded| guarded.account_id() == account_id)
            .ok_or(ClientError::NoGuardedTransaction(account_id))?;
        transaction.discard_cause = Some(DiscardCause::Manual);

        let mut released_notes = vec![];
        for mut note in self.store.get_input_notes(NoteFilter::Processing).await? {
            if note.transaction_discarded(account_id, ConsumerTransaction::Guarded)? {
                released_notes.push(note);
            }
        }
        let note_updates = NoteUpdates::from_records(vec![], released_notes, vec![]);

        self.store.insert_guarded_transaction(transaction, note_updates, vec![]).await?;
        Ok(())
    }

    /// Returns an error if the client waits for the guarded transaction of one of the accounts.
    ///
    /// The account does not hold the changes of a guarded transaction. So another transaction would
    /// start from the same account state, and only one of the two could commit.
    pub(crate) async fn ensure_no_guarded_transaction(
        &self,
        account_ids: &[AccountId],
    ) -> Result<(), ClientError> {
        let waiting = self.waiting_transactions().await?;
        match waiting.iter().find(|guarded| account_ids.contains(&guarded.account_id())) {
            Some(guarded) => Err(ClientError::AccountAwaitsTransaction {
                account_id: guarded.account_id(),
                transaction: ConsumerTransaction::Guarded,
            }),
            None => Ok(()),
        }
    }

    /// Returns the guarded transactions that are not discarded.
    pub(crate) async fn waiting_transactions(
        &self,
    ) -> Result<Vec<GuardedTransactionRecord>, ClientError> {
        let mut transactions = self.store.get_guarded_transactions().await?;
        transactions.retain(GuardedTransactionRecord::is_waiting);
        Ok(transactions)
    }

    /// Creates and executes a transaction specified by the request against the specified account,
    /// but doesn't change the local database.
    ///
    /// # Errors
    ///
    /// - Returns [`ClientError::MissingOutputRecipients`] if the [`TransactionRequest`] output
    ///   notes are not a subset of executor's output notes.
    /// - Returns a [`ClientError::TransactionExecutorError`] if the execution fails.
    /// - Returns a [`ClientError::TransactionRequestError`] if the request is invalid.
    pub async fn execute_transaction(
        &self,
        account_id: AccountId,
        transaction_request: TransactionRequest,
    ) -> Result<TransactionResult, ClientError> {
        Box::pin(self.execute_transaction_with_mode(
            account_id,
            transaction_request,
            TransactionExecutionMode::Standard,
        ))
        .await
    }

    /// Executes a transaction that needs signatures and returns the [`TransactionSummary`] that the
    /// signers sign. It does not change the local database.
    ///
    /// The auth procedure of the account stops the execution when the signatures are missing, and
    /// reports the summary of the transaction.
    ///
    /// # Errors
    ///
    /// - Returns [`ClientError::NoSignaturesRequired`] if the execution succeeds, because
    ///   the auth procedure of the account needs no more signatures.
    /// - Returns the errors of [`Self::execute_transaction`].
    pub async fn execute_for_summary(
        &self,
        account_id: AccountId,
        transaction_request: TransactionRequest,
    ) -> Result<TransactionSummary, ClientError> {
        match self.execute_transaction(account_id, transaction_request).await {
            Err(ClientError::TransactionExecutorError(TransactionExecutorError::Unauthorized(
                summary,
            ))) => Ok(*summary),
            Ok(_) => Err(ClientError::NoSignaturesRequired),
            Err(err) => Err(err),
        }
    }

    /// Returns the block header at the client's current sync height and a partial blockchain
    /// consistent with it, tracking the blocks in `tracked_blocks` (in addition to the reference
    /// block itself, which needs no tracking).
    async fn partial_blockchain_at_tip(
        &self,
        tracked_blocks: BTreeSet<BlockNumber>,
    ) -> Result<(BlockHeader, PartialBlockchain), ClientError> {
        let sync_height = self.store.get_sync_height().await?;

        let (header, _had_notes) = self
            .store
            .get_block_header_by_num(sync_height)
            .await?
            .ok_or(StoreError::BlockHeaderNotFound(sync_height))?;

        let mut tracked_blocks = tracked_blocks;
        // The kernel extends the MMR with the reference block itself, so it needs no path.
        tracked_blocks.remove(&sync_height);
        if let Some(&future_block) =
            tracked_blocks.iter().find(|&&block_num| block_num > sync_height)
        {
            return Err(StoreError::BlockHeaderNotFound(future_block).into());
        }

        let peaks = self.store.get_current_blockchain_peaks().await?;
        let (partial_mmr, block_headers) = build_partial_mmr_and_headers_with_fallback(
            &self.store,
            &self.rpc_api,
            peaks,
            &tracked_blocks,
        )
        .await?;

        let chain = PartialBlockchain::new(partial_mmr, block_headers)?;

        Ok((header, chain))
    }

    /// Executes `transaction_request` (e.g. consuming a note) through the DAP program executor, so
    /// a DAP client can attach and step through the whole transaction — kernel, note scripts, and
    /// account code — instead of only a standalone transaction script.
    ///
    /// The debug adapter does not record an execution witness. The client cannot prove this result.
    /// [`DapConfig`](miden_debug::DapConfig) sets the listen address and the optional replay
    /// snapshot path.
    ///
    /// # Errors
    ///
    /// This applies the same request preparation and output-recipient validation as
    /// [`Self::execute_transaction`], and returns the corresponding [`ClientError`] on failure.
    ///
    /// The debug adapter cannot wait for the store during the execution, so the transaction can
    /// only use code that is in memory: the transaction kernel, the libraries and the account code.
    /// Code that is only in the code registry is not available.
    #[cfg(feature = "dap")]
    pub async fn execute_transaction_with_dap(
        &self,
        account_id: AccountId,
        transaction_request: TransactionRequest,
    ) -> Result<TransactionResult, ClientError> {
        self.execute_transaction_with_mode(
            account_id,
            transaction_request,
            TransactionExecutionMode::Dap,
        )
        .await
    }

    /// Executes a prepared transaction with the selected program executor while keeping request
    /// preparation, data-store population, note filtering, and result validation identical across
    /// execution modes.
    async fn execute_transaction_with_mode(
        &self,
        account_id: AccountId,
        transaction_request: TransactionRequest,
        execution_mode: TransactionExecutionMode,
    ) -> Result<TransactionResult, ClientError> {
        let account: PartialAccount =
            self.get_native_account_record(account_id).await?.try_into()?;

        let prep = self.prepare_transaction(&account, transaction_request).await?;

        let data_store = ClientDataStore::new(self.store.clone(), self.rpc_api.clone());
        data_store.register_block_numbers(prep.block_numbers.iter().copied());
        for fpi_account in &prep.foreign_account_inputs {
            data_store.account_code().load_account_code(fpi_account.code());
        }
        data_store.register_foreign_account_inputs(prep.foreign_account_inputs);

        data_store.account_code().load_account_code(account.code());

        let mut notes = prep.notes;
        if prep.ignore_invalid_notes {
            notes = self
                .get_valid_input_notes(
                    &data_store,
                    account.id(),
                    prep.block_num,
                    notes,
                    prep.tx_args.clone(),
                )
                .await?;
        }

        let result = match execution_mode {
            TransactionExecutionMode::Standard => {
                let transaction = self
                    .build_executor(&data_store)?
                    .execute_provable_transaction(account_id, prep.block_num, notes, prep.tx_args)
                    .await?;
                TransactionResult::from_provable(transaction, prep.future_notes)
            },
            #[cfg(feature = "dap")]
            TransactionExecutionMode::Dap => {
                let transaction = self
                    .build_dap_executor(&data_store)?
                    .execute_transaction(account_id, prep.block_num, notes, prep.tx_args)
                    .await?;
                TransactionResult::new(transaction, prep.future_notes)
            },
        };

        validate_executed_transaction(result.executed_transaction(), &prep.output_recipients)?;
        Ok(result)
    }

    /// Performs the data-store-independent setup shared by `execute_transaction` and
    /// `execute_transaction_for_batch`: validates the request against the account's committed store
    /// state, loads/filters input notes, builds the transaction script and args, retrieves
    /// foreign-account inputs, and computes the reference block number.
    ///
    /// This method does not write to the store: any state produced by the transaction is persisted
    /// only after the transaction executes successfully.
    ///
    /// In batch execution, request validation is skipped: the committed store state does not
    /// reflect balances stacked by prior in-batch pushes, so validating against it would wrongly
    /// reject transactions the executor accepts.
    pub(crate) async fn prepare_transaction(
        &self,
        account: &PartialAccount,
        transaction_request: TransactionRequest,
    ) -> Result<PreparedTransaction, ClientError> {
        self.validate_account_request(
            &transaction_request,
            account.id(),
            &account.code_interface(),
        )
        .await?;

        self.prepare_transaction_inner(account.code_interface(), transaction_request)
            .await
    }

    pub(crate) async fn prepare_transaction_for_batch(
        &self,
        account: &PartialAccount,
        transaction_request: TransactionRequest,
    ) -> Result<PreparedTransaction, ClientError> {
        self.prepare_transaction_inner(account.code_interface(), transaction_request)
            .await
    }

    async fn prepare_transaction_inner(
        &self,
        account_code_interface: AccountCodeInterface,
        mut transaction_request: TransactionRequest,
    ) -> Result<PreparedTransaction, ClientError> {
        self.validate_recency().await?;

        // Retrieve all input notes from the store.
        let mut stored_note_records = self
            .store
            .get_input_notes(NoteFilter::List(transaction_request.input_note_ids().collect()))
            .await?;

        // Verify that none of the stored input notes are already consumed or held by a pending
        // local transaction. A processing note is rejected here, before anything is executed or
        // submitted: the store could not record a second consumer, so a transaction spending it
        // would reach the node without a local record of it.
        for note in &stored_note_records {
            if note.is_consumed() {
                return Err(ClientError::TransactionRequestError(
                    TransactionRequestError::InputNoteAlreadyConsumed(note.details_commitment()),
                ));
            }
            if let Some(consumer_transaction) = note.consumer_transaction()
                && note.is_processing()
            {
                return Err(ClientError::TransactionRequestError(
                    TransactionRequestError::InputNoteBeingProcessed {
                        note: note.details_commitment(),
                        consumer_transaction: *consumer_transaction,
                    },
                ));
            }
        }

        // Only keep authenticated input notes from the store.
        stored_note_records.retain(InputNoteRecord::is_authenticated);

        let notes = transaction_request.build_input_notes(stored_note_records)?;
        let notes = self.with_note_script_code(notes).await?;

        let output_recipients = transaction_request
            .expected_output_own_notes()
            .into_iter()
            .map(|note| note.recipient().clone())
            .chain(transaction_request.expected_output_recipients().cloned())
            .collect::<Vec<_>>();

        let future_notes: Vec<(NoteDetails, NoteTag)> =
            transaction_request.expected_future_notes().cloned().collect();

        let tx_script = transaction_request.build_transaction_script(&account_code_interface)?;

        let foreign_accounts = transaction_request.foreign_accounts().clone();

        // The reference block is the sync height. Foreign account proofs are fetched at this block
        // to stay consistent with it.
        let block_num = self.store.get_sync_height().await?;

        let foreign_account_inputs = self
            .get_foreign_account_inputs(foreign_accounts.into_values(), block_num)
            .await?;

        let ignore_invalid_notes = transaction_request.ignore_invalid_input_notes();
        let mut block_numbers = transaction_request.block_numbers().clone();
        block_numbers.extend(
            AuthArgsLayout::of(&account_code_interface)
                .bound_block(&transaction_request)
                .filter(|bound_block| *bound_block < block_num),
        );

        let reference_header = self
            .store
            .get_block_header_by_num(block_num)
            .await?
            .ok_or(StoreError::BlockHeaderNotFound(block_num))?
            .0;

        // A witness opens against the account tree of exactly one block. Rejecting a mismatch here
        // names the account and the block; inside the executor it would only be a kernel failure.
        for inputs in &foreign_account_inputs {
            if inputs.compute_account_root().ok() != Some(reference_header.account_root()) {
                return Err(TransactionRequestError::ForeignAccountNotAtReferenceBlock {
                    account_id: inputs.id(),
                    block_num,
                }
                .into());
            }
        }

        attach_default_auth_args(
            &mut transaction_request,
            &account_code_interface,
            &reference_header,
            &self.get_protocol_config(reference_header.protocol_config_commitment()).await?,
        )?;

        let tx_args = transaction_request.into_transaction_args(tx_script);

        Ok(PreparedTransaction {
            notes,
            output_recipients,
            future_notes,
            tx_args,
            foreign_account_inputs,
            block_numbers,
            block_num,
            ignore_invalid_notes,
        })
    }

    /// Returns `notes` with the code of each note script that holds only its root.
    ///
    /// The node returns a public note with the root of its script. The validators execute a
    /// transaction with the code in its inputs and in the built-in libraries. The inputs must hold
    /// the code of any other script, and the code registry of the store provides it. A script that
    /// the registry does not hold stays unchanged.
    async fn with_note_script_code(
        &self,
        notes: InputNotes<InputNote>,
    ) -> Result<InputNotes<InputNote>, ClientError> {
        let mut resolved_notes = Vec::with_capacity(notes.num_notes().into());
        for input_note in notes.into_vec() {
            let script = input_note.note().script();
            let root = script.root();
            let needs_code = script.mast().local_procedure_digests().next().is_none()
                && !is_known_code(root.as_word());
            let script = if needs_code {
                self.store
                    .get_procedure(root.into())
                    .await?
                    .and_then(|forest| note_script_from_forest(&forest, root))
            } else {
                None
            };
            let Some(script) = script else {
                resolved_notes.push(input_note);
                continue;
            };

            let proof = input_note.proof().cloned();
            let (assets, metadata, recipient, attachments) = input_note.into_note().into_parts();
            let (serial_num, _, storage) = recipient.into_parts();
            let note = Note::with_attachments(
                assets,
                metadata.into_partial_metadata(),
                NoteRecipient::new(serial_num, script, storage),
                attachments,
            );
            resolved_notes.push(match proof {
                Some(proof) => InputNote::authenticated(note, proof),
                None => InputNote::unauthenticated(note),
            });
        }

        Ok(InputNotes::new_unchecked(resolved_notes))
    }

    /// Proves the specified transaction using the prover configured for this client.
    ///
    /// Use [`Self::execute_transaction`] to record the execution witness that the prover needs.
    pub async fn prove_transaction(
        &self,
        tx_result: &TransactionResult,
    ) -> Result<ProvenTransaction, ClientError> {
        self.prove_transaction_with(tx_result, self.tx_prover.clone()).await
    }

    /// Proves the specified transaction using the provided prover.
    ///
    /// # Errors
    ///
    /// - Returns [`ClientError::TransactionProvingError`] for an invalid witness or a proof failure.
    /// - Returns a [`ClientError::MismatchedProvenTransaction`] if the prover returns a proof of a
    ///   transaction other than the requested one.
    pub async fn prove_transaction_with(
        &self,
        tx_result: &TransactionResult,
        tx_prover: Arc<dyn TransactionProver>,
    ) -> Result<ProvenTransaction, ClientError> {
        Self::prove_witness(tx_result.transaction_witness()?, tx_prover).await
    }

    async fn prove_witness(
        witness: TransactionWitness,
        tx_prover: Arc<dyn TransactionProver>,
    ) -> Result<ProvenTransaction, ClientError> {
        info!("Proving transaction...");

        let requested = witness.effects().transaction_id();
        let proven_transaction = tx_prover.prove(witness).await?;

        // The store applies the effects of the local execution. Reject a proof for a different
        // transaction before submission.
        if proven_transaction.id() != requested {
            return Err(ClientError::MismatchedProvenTransaction {
                requested,
                returned: proven_transaction.id(),
            });
        }

        info!("Transaction proven.");

        Ok(proven_transaction)
    }

    /// Submits a previously proven transaction to the RPC endpoint and returns the node’s chain tip
    /// upon mempool admission.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::AccountAwaitsTransaction`] if the account has a guarded transaction.
    ///
    /// Returns [`ClientError::SubmissionOutcomeUnknown`] when the submission came back without a
    /// definite answer. It carries the proven transaction and the inputs it was submitted with, so
    /// a retry does not have to execute or prove again. Every other failure is a rejection the node
    /// issued deliberately.
    pub async fn submit_proven_transaction(
        &mut self,
        proven_transaction: ProvenTransaction,
        transaction_inputs: impl Into<TransactionInputs>,
    ) -> Result<BlockNumber, ClientError> {
        // A transaction that creates an account is gated by the network allowlist.
        let account_id = proven_transaction.account_id();
        self.ensure_no_guarded_transaction(&[account_id]).await?;
        if self.is_allowlist_gated(account_id).await? {
            ensure_account_allowed(account_id, self.is_account_allowed(account_id).await)?;
        }

        info!("Submitting transaction to the network...");
        let tx_id = proven_transaction.id();
        let key = self.transaction_encryption_key().await?;

        // Both are kept so an indeterminate outcome can hand back everything a retry needs. The
        // inputs cannot be recovered from the proven transaction, which only commits to them, and
        // sealing draws fresh randomness so every attempt has to seal again.
        let transaction_inputs = transaction_inputs.into();

        let sealed_inputs =
            seal_transaction_inputs(&mut self.rng, &key, tx_id, &transaction_inputs)?;

        let result =
            self.rpc_api.submit_proven_transaction(&proven_transaction, sealed_inputs).await;
        if let Err(err) = &result {
            self.forget_stale_transaction_encryption_key(err).await;
        }

        let block_num = result.map_err(|err| {
            promote_indeterminate_submission(err, proven_transaction, transaction_inputs)
        })?;
        info!("Transaction submitted.");

        Ok(block_num)
    }

    /// Returns the validator set's transaction encryption key, fetching and verifying it on first
    /// use.
    ///
    /// The key is public data shared by the whole validator set, so it is cached in the store and
    /// reused across submissions and restarts. A freshly fetched key is verified against the
    /// validator set committed in the chain tip before it is cached or used: the endpoint is served
    /// by the RPC operator, which is the party the encryption keeps out.
    pub(crate) async fn transaction_encryption_key(
        &self,
    ) -> Result<TransactionEncryptionKey, ClientError> {
        if let Some(key) = self.store.get_transaction_encryption_key().await? {
            return Ok(key);
        }

        let attested = self.rpc_api.get_transaction_encryption_key().await?;

        // The genesis commitment scopes the attestation to this chain, and the chain tip carries
        // the validator set currently entitled to attest. Both come from the local store, so a
        // response cannot supply its own trust anchor.
        let genesis_commitment =
            self.trusted_block_header(BlockNumber::GENESIS).await?.commitment();
        let validator_keys = self.get_validator_config().await?;

        let key = attested.verify(genesis_commitment, &validator_keys)?;
        self.store.set_transaction_encryption_key(&key).await?;

        Ok(key)
    }

    /// Installs the transaction encryption key that submission seals against, skipping the fetch
    /// and its attestation check.
    #[cfg(feature = "testing")]
    pub async fn seed_transaction_encryption_key(
        &self,
        key: TransactionEncryptionKey,
    ) -> Result<(), ClientError> {
        Ok(self.store.set_transaction_encryption_key(&key).await?)
    }

    /// Evicts the cached encryption key when a submission was rejected for having been sealed
    /// against a key the validator does not hold, so the next submission fetches a fresh one.
    ///
    /// An eviction failure is logged rather than returned: the caller is already reporting the
    /// submission error, which the store error must not mask.
    pub(crate) async fn forget_stale_transaction_encryption_key(&self, err: &RpcError) {
        if err.is_stale_transaction_encryption_key()
            && let Err(err) = self.store.remove_transaction_encryption_key().await
        {
            tracing::warn!("failed to evict the stale transaction encryption key: {err}");
        }
    }

    /// Returns a locally stored block header, which the client has already authenticated during
    /// sync.
    ///
    /// # Errors
    /// Returns an error if the header is not stored locally, which means the client has not synced
    /// far enough to have a trust anchor.
    async fn trusted_block_header(
        &self,
        block_num: BlockNumber,
    ) -> Result<BlockHeader, ClientError> {
        self.store.get_block_header_by_num(block_num).await?.map(|(header, _)| header).ok_or_else(
            || {
                ClientError::ChainValidationError(alloc::format!(
                    "block header {block_num} is not tracked locally; sync the client before it can verify data against the chain"
                ))
            },
        )
    }

    /// Builds a [`TransactionStoreUpdate`] for the provided transaction result at the specified
    /// submission height.
    pub async fn get_transaction_store_update(
        &self,
        tx_result: &TransactionResult,
        submission_height: BlockNumber,
    ) -> Result<TransactionStoreUpdate, TransactionStoreUpdateError> {
        let note_updates = self.get_note_updates(submission_height, tx_result).await?;

        let new_tags = expected_note_tags(&note_updates);

        Ok(TransactionStoreUpdate::new(
            tx_result.executed_transaction().clone(),
            submission_height,
            note_updates,
            tx_result.future_notes().to_vec(),
            new_tags,
        ))
    }

    /// Persists the effects of a submitted transaction into the local store, updating account data,
    /// note metadata, and future note tracking.
    pub async fn apply_transaction(
        &self,
        tx_result: &TransactionResult,
        submission_height: BlockNumber,
    ) -> Result<(), ClientError> {
        let tx_update = self.get_transaction_store_update(tx_result, submission_height).await?;

        self.apply_transaction_update(tx_update).await?;

        // Fire transaction observers. Per-observer failures are logged.
        for observer in &self.transaction_observers {
            if let Err(err) = observer.apply(tx_result).await {
                tracing::warn!(
                    observer = observer.name(),
                    error = ?err,
                    "TransactionObserver::apply failed; continuing with remaining observers",
                );
            }
        }

        Ok(())
    }

    pub async fn apply_transaction_update(
        &self,
        tx_update: TransactionStoreUpdate,
    ) -> Result<(), ClientError> {
        // The transaction was proven and submitted to the node, so its note details and account
        // update can be persisted.
        info!("Applying transaction to the local store...");

        let executed_transaction = tx_update.executed_transaction();
        let account_id = executed_transaction.account_id();

        if self.account_reader(account_id).status().await?.is_locked() {
            return Err(ClientError::AccountLocked(account_id));
        }

        self.store.apply_transaction(tx_update).await?;
        info!("Transaction stored.");
        Ok(())
    }

    /// Executes the provided transaction script against the specified account, and returns the
    /// resulting stack. Advice inputs and foreign accounts can be provided for the execution.
    ///
    /// The transaction will use the current sync height as the block reference.
    pub async fn execute_program(
        &self,
        account_id: AccountId,
        tx_script: TransactionScript,
        advice_inputs: AdviceInputs,
        foreign_accounts: BTreeMap<AccountId, ForeignAccount>,
    ) -> Result<[Felt; MIN_STACK_DEPTH], ClientError> {
        let (data_store, block_ref) =
            self.prepare_program_execution(account_id, foreign_accounts).await?;

        Ok(self
            .build_executor(&data_store)?
            .execute_tx_view_script(account_id, block_ref, tx_script, advice_inputs)
            .await?)
    }

    /// Executes the provided transaction script with a DAP debug adapter listening for connections,
    /// allowing interactive debugging via any DAP-compatible client.
    #[cfg(feature = "dap")]
    pub async fn execute_program_with_dap(
        &self,
        account_id: AccountId,
        tx_script: TransactionScript,
        advice_inputs: AdviceInputs,
        foreign_accounts: BTreeMap<AccountId, ForeignAccount>,
    ) -> Result<[Felt; MIN_STACK_DEPTH], ClientError> {
        let (data_store, block_ref) =
            self.prepare_program_execution(account_id, foreign_accounts).await?;

        Ok(self
            .build_dap_executor(&data_store)?
            .execute_tx_view_script(account_id, block_ref, tx_script, advice_inputs)
            .await?)
    }

    /// Runs the transaction script and records it. [`trace::replay_call_trace`] replays the
    /// recording in the debug engine for the call tree. The replay blocks the thread until it ends.
    ///
    /// Returns a tuple containing:
    /// - The result of the run: the output stack, or the error that stopped the run.
    /// - The recording of the run. A failed run keeps the recording up to the failure. The
    ///   recording is `None` if the program never ran.
    ///
    /// `package` gives the replay the debug info that names the frames. The run does not load the
    /// package, so it executes the same account code as [`execute_program`](Self::execute_program).
    ///
    /// The recording is kept in one slot per process, so only one traced execution can run at a
    /// time. A second one fails with [`trace::TraceError::Busy`] and leaves no recording.
    #[cfg(feature = "trace")]
    pub async fn execute_program_with_trace(
        &self,
        account_id: AccountId,
        tx_script: TransactionScript,
        advice_inputs: AdviceInputs,
        foreign_accounts: BTreeMap<AccountId, ForeignAccount>,
        package: Option<&Package>,
    ) -> (Result<[Felt; MIN_STACK_DEPTH], ClientError>, Option<trace::ReplaySnapshot>) {
        let Some(slot) = trace::TraceSlot::acquire() else {
            return (Err(trace::TraceError::Busy.into()), None);
        };

        let outcome = async {
            let (data_store, block_ref) =
                self.prepare_program_execution(account_id, foreign_accounts).await?;

            Ok(self
                .build_executor(&data_store)?
                .with_program_executor::<trace::TraceProgramExecutor>()
                .execute_tx_view_script(account_id, block_ref, tx_script, advice_inputs)
                .await?)
        }
        .await;

        let recording = slot.take_recording().map(|mut recording| {
            // The recording can hold the account code from the store, which has no debug info. The
            // replay keeps the last forest for each procedure, so the package goes last.
            if let Some(package) = package {
                recording
                    .mast_forests
                    .push(miden_protocol::package::loaded_mast_forest_from_package(package));
            }
            recording
        });

        (outcome, recording)
    }

    // HELPERS
    // --------------------------------------------------------------------------------------------

    /// Validates that the specified transaction request can be executed by the specified account.
    ///
    /// This does't guarantee that the transaction will succeed, but it's useful to avoid submitting
    /// transactions that are guaranteed to fail. Some of the validations include:
    /// - That the account has enough balance to cover the outgoing assets.
    /// - That the client is not too far behind the chain tip.
    pub async fn validate_request(
        &self,
        account_id: AccountId,
        transaction_request: &TransactionRequest,
    ) -> Result<(), ClientError> {
        self.validate_recency().await?;
        validate_output_note_senders(transaction_request, account_id)?;
        let account: PartialAccount = self
            .store
            .get_minimal_partial_account(account_id)
            .await?
            .ok_or(ClientError::AccountDataNotFound(account_id))?
            .try_into()?;
        self.validate_account_request(transaction_request, account_id, &account.code_interface())
            .await
    }

    /// Validates the request against the account's committed store state: faucet accounts are
    /// accepted as-is, other accounts get their vault asset list checked against the request's
    /// outgoing assets. Only the asset list is loaded from the store; the account itself is not
    /// reconstructed.
    async fn validate_account_request(
        &self,
        transaction_request: &TransactionRequest,
        account_id: AccountId,
        account_code_interface: &AccountCodeInterface,
    ) -> Result<(), ClientError> {
        let is_faucet = account_code_interface.contains([FungibleFaucet::mint_and_send_root()])
            || account_code_interface.contains([NonFungibleFaucet::mint_and_send_root()]);

        if is_faucet {
            // TODO(#1266): Add faucet validations.
            Ok(())
        } else {
            let assets = self.account_reader(account_id).assets().await?;
            validate_basic_account_request(transaction_request, &assets)
        }
    }

    async fn validate_recency(&self) -> Result<(), ClientError> {
        if let Some(max_block_number_delta) = self.max_block_number_delta {
            let current_chain_tip =
                self.rpc_api.get_block_header_by_number(None, false).await?.0.block_num();

            if current_chain_tip > self.store.get_sync_height().await? + max_block_number_delta {
                return Err(ClientError::RecencyConditionError(
                    "The client is too far behind the chain tip to execute the transaction",
                ));
            }
        }
        Ok(())
    }

    /// Checks whether the node's `note_scripts` registry already has each of the expected NTX
    /// scripts. For any script that is missing, creates and submits a registration transaction that
    /// produces a public note carrying that script.
    ///
    /// `account_id` is the account that will execute the registration transaction.
    ///
    /// Standard note scripts are skipped — the NTX builder resolves those directly, so they never
    /// need registering. A missing non-standard script is registered, not an error.
    ///
    /// This method is called automatically by [`Self::submit_new_transaction_with_prover`] when the
    /// [`TransactionRequest`] contains expected NTX scripts. It can also be called directly if you
    /// want to register scripts ahead of time.
    pub async fn ensure_ntx_scripts_registered(
        &mut self,
        account_id: AccountId,
        scripts: &[NoteScript],
        tx_prover: Arc<dyn TransactionProver>,
    ) -> Result<(), ClientError> {
        let mut missing_scripts = Vec::new();

        for script in scripts {
            // Standard scripts are resolved by the NTX builder directly; no registration needed.
            if StandardNote::from_script(script).is_some() {
                continue;
            }

            let script_root = script.root();

            // Scripts the node doesn't have are queued for registration; only RPC errors abort.
            match self.rpc_api.get_note_script_by_root(script_root.into()).await {
                Ok(Some(_)) => {},
                Ok(None) => missing_scripts.push(script.clone()),
                Err(source) => {
                    return Err(ClientError::NtxScriptRegistrationFailed {
                        script_root: script_root.into(),
                        source,
                    });
                },
            }
        }

        if missing_scripts.is_empty() {
            return Ok(());
        }

        let registration_request = TransactionRequestBuilder::new().build_register_note_scripts(
            account_id,
            missing_scripts,
            self.rng(),
        )?;

        let tx_result = self.execute_transaction(account_id, registration_request).await?;
        let proven = self.prove_transaction_with(&tx_result, tx_prover).await?;
        let submission_height = self.submit_proven_transaction(proven, &tx_result).await?;
        self.apply_transaction(&tx_result, submission_height).await?;

        Ok(())
    }

    /// Filters the provided input notes down to the subset that can be consumed by the account.
    ///
    /// The provided data store must already have the account's code loaded and the request's output
    /// note scripts registered, so output note creation can resolve them without them being present
    /// in the store.
    ///
    /// The trial runs against `data_store` at `block_ref`, which must match the reference block the
    /// actual execution will use.
    pub(crate) async fn get_valid_input_notes<STORE: DataStore + Sync>(
        &self,
        data_store: &STORE,
        account_id: AccountId,
        block_ref: BlockNumber,
        mut input_notes: InputNotes<InputNote>,
        tx_args: TransactionArgs,
    ) -> Result<InputNotes<InputNote>, ClientError> {
        loop {
            // The consumption checker rejects a zero-note call; the set can be empty because the
            // request carried no notes or because screening removed them all.
            if input_notes.is_empty() {
                break;
            }

            let execution = NoteConsumptionChecker::new(&self.build_executor(data_store)?)
                .check_notes_consumability(
                    account_id,
                    block_ref,
                    input_notes.iter().map(|n| n.clone().into_note()).collect(),
                    tx_args.clone(),
                )
                .await?;

            if execution.failed().is_empty() {
                break;
            }

            let failed_note_ids: BTreeSet<NoteId> =
                execution.failed().iter().map(|n| n.note().id()).collect();
            let filtered_input_notes = InputNotes::new(
                input_notes
                    .into_iter()
                    .filter(|note| !failed_note_ids.contains(&note.id()))
                    .collect(),
            )
            .expect("Created from a valid input notes list");

            input_notes = filtered_input_notes;
        }

        Ok(input_notes)
    }

    /// Returns foreign account inputs for the required foreign accounts specified by the
    /// transaction request, with proofs anchored at `block_num` — the transaction's reference
    /// block, so that the fetched state is consistent with the block the transaction executes
    /// against.
    ///
    /// For any [`ForeignAccount::Public`] in `foreign_accounts`, these pieces of data are retrieved
    /// from the network. For any [`ForeignAccount::Private`] account, inner data is used and only a
    /// proof of the account's existence on the network is fetched. A [`ForeignAccount::Prefetched`]
    /// account is returned as is.
    ///
    /// Each witness opens against the account tree of `block_num`, so the results are valid only
    /// for a transaction whose reference block is exactly `block_num`. Declared as
    /// [`ForeignAccount::Prefetched`], they are served from the request instead of being fetched.
    /// The reference block is the sync height at execution time, so do not sync between fetching
    /// and executing. Only the given accounts are fetched; this method does not discover the
    /// accounts a transaction loads, such as faucets whose asset callbacks it triggers.
    ///
    /// # Errors
    ///
    /// Returns an error if account data cannot be fetched or converted to transaction inputs.
    pub async fn get_foreign_account_inputs(
        &self,
        foreign_accounts: impl IntoIterator<Item = ForeignAccount>,
        block_num: BlockNumber,
    ) -> Result<Vec<AccountInputs>, ClientError> {
        let foreign_accounts = foreign_accounts.into_iter();
        let mut return_foreign_account_inputs = Vec::with_capacity(foreign_accounts.size_hint().0);

        for foreign_account in foreign_accounts {
            let foreign_account_inputs = match foreign_account {
                ForeignAccount::Public(account_id, fetch) => {
                    fetch_public_account_inputs(
                        &self.store,
                        &self.rpc_api,
                        account_id,
                        fetch,
                        AccountStateAt::Block(block_num),
                    )
                    .await?
                },
                ForeignAccount::Private(partial_account) => {
                    // The caller already supplied the account data, so the witness is all that is
                    // missing.
                    let witness =
                        self.get_account_witness_at(partial_account.id(), block_num).await?;

                    AccountInputs::new(partial_account, witness)
                },
                ForeignAccount::Prefetched(inputs) => inputs,
            };

            return_foreign_account_inputs.push(foreign_account_inputs);
        }

        Ok(return_foreign_account_inputs)
    }

    /// Returns the account's witness at `block_num`, from the store when `block_num` is the sync
    /// height and the account is registered, and from the node otherwise.
    ///
    /// The sync keeps a witness at the sync height for every registered account, so the node serves
    /// only unregistered accounts and reference blocks other than the sync height. See
    /// [`Client::track_account_witness`] for how one gets cached.
    async fn get_account_witness_at(
        &self,
        account_id: AccountId,
        block_num: BlockNumber,
    ) -> Result<AccountWitness, ClientError> {
        // The store only holds witnesses at the sync height.
        if block_num == self.store.get_sync_height().await?
            && let Some(witness) = self.store.get_account_witness(account_id).await?
        {
            return Ok(witness);
        }

        let (_, account_proof) = self
            .rpc_api
            .get_account(GetAccountRequest::new(account_id).at(AccountStateAt::Block(block_num)))
            .await?;

        Ok(account_proof.into_parts().0)
    }

    /// Prepares the data store and block reference for program execution.
    ///
    /// This is shared setup for both `execute_program` and `execute_program_with_dap`.
    async fn prepare_program_execution(
        &self,
        account_id: AccountId,
        foreign_accounts: BTreeMap<AccountId, ForeignAccount>,
    ) -> Result<(ClientDataStore, BlockNumber), ClientError> {
        let block_ref = self.get_sync_height().await?;

        let foreign_account_inputs = self
            .get_foreign_account_inputs(foreign_accounts.into_values(), block_ref)
            .await?;

        let account_code = self
            .store
            .get_account_code(account_id)
            .await?
            .ok_or(ClientError::AccountDataNotFound(account_id))?;

        let data_store = ClientDataStore::new(self.store.clone(), self.rpc_api.clone());

        // Ensure code is loaded on MAST store
        data_store.account_code().load_account_code(&account_code);

        for fpi_account in &foreign_account_inputs {
            data_store.account_code().load_account_code(fpi_account.code());
        }

        data_store.register_foreign_account_inputs(foreign_account_inputs);

        Ok((data_store, block_ref))
    }

    /// Creates a transaction executor configured with the client's runtime options, authenticator,
    /// and source manager.
    pub(crate) fn build_executor<'store, 'auth, STORE: DataStore + Sync>(
        &'auth self,
        data_store: &'store STORE,
    ) -> Result<TransactionExecutor<'store, 'auth, STORE, AUTH>, TransactionExecutorError> {
        let mut executor = TransactionExecutor::new(data_store)
            .with_options(self.exec_options.clone())?
            .with_source_manager(self.source_manager.clone());
        if let Some(authenticator) = self.authenticator.as_deref() {
            executor = executor.with_authenticator(authenticator);
        }
        Ok(executor)
    }

    /// Loads a minimal partial [`AccountRecord`] for an account that must be usable as a
    /// transaction's native account. Errors out if the account is not tracked or if it is watched.
    /// The full account state is never loaded: the executor reads it lazily through the
    /// [`DataStore`].
    async fn get_native_account_record(
        &self,
        account_id: AccountId,
    ) -> Result<AccountRecord, ClientError> {
        let account_record = self
            .store
            .get_minimal_partial_account(account_id)
            .await?
            .ok_or(ClientError::AccountDataNotFound(account_id))?;
        if account_record.is_watched() {
            return Err(ClientError::AccountIsWatched(account_id));
        }
        Ok(account_record)
    }

    /// Creates a transaction executor configured for DAP (Debug Adapter Protocol) debugging.
    #[cfg(feature = "dap")]
    pub(crate) fn build_dap_executor<'store, 'auth, STORE: DataStore + Sync>(
        &'auth self,
        data_store: &'store STORE,
    ) -> Result<
        TransactionExecutor<'store, 'auth, STORE, AUTH, dap_executor::DapProgramExecutor>,
        TransactionExecutorError,
    > {
        Ok(self
            .build_executor(data_store)?
            .with_program_executor::<dap_executor::DapProgramExecutor>())
    }

    /// Returns [`NoteUpdates`] containing the note updates generated by an executed transaction.
    async fn get_note_updates(
        &self,
        submission_height: BlockNumber,
        tx_result: &TransactionResult,
    ) -> Result<NoteUpdates, TransactionStoreUpdateError> {
        let executed_tx = tx_result.executed_transaction();
        self.transaction_note_updates(
            executed_tx.account_id(),
            ConsumerTransaction::Known(executed_tx.id()),
            executed_tx.tx_inputs().input_notes(),
            executed_tx.output_notes(),
            tx_result.future_notes(),
            submission_height,
        )
        .await
    }

    /// Returns the note updates of a transaction of `account_id`: the new output notes, the output
    /// notes that the client can consume, the future notes, and the input notes that the
    /// transaction consumes.
    async fn transaction_note_updates(
        &self,
        account_id: AccountId,
        transaction: ConsumerTransaction,
        input_notes: &InputNotes<InputNote>,
        output_notes: &RawOutputNotes,
        future_notes: &[(NoteDetails, NoteTag)],
        submission_height: BlockNumber,
    ) -> Result<NoteUpdates, TransactionStoreUpdateError> {
        let current_timestamp = self.store.get_current_timestamp();
        let current_block_num = self.store.get_sync_height().await?;

        // New output notes
        //
        // The kernel's fee note is excluded. It is a bearer note for whoever builds the batch, so
        // tracking it would return it from `get_output_notes(NoteFilter::All)` as a note the user
        // created, list it in `miden-client notes`, and -- because `STATE_EXPECTED_FULL` is inside
        // the `Unspent` filter -- feed its nullifier prefix into `sync_nullifiers` on every sync,
        // making the client ask the node about a note it does not own once per fee-paying
        // transaction. Nothing is lost by excluding it: the complete raw output list is already
        // kept verbatim on the transaction record (`TransactionDetails.output_notes`).
        //
        // Same discriminator, same reason as the input-note loop below.
        let new_output_notes = output_notes
            .iter()
            .filter(|output_note| {
                output_note
                    .recipient()
                    .is_none_or(|recipient| recipient.script().root() != TxFeeNote::script_root())
            })
            .cloned()
            .filter_map(|output_note| {
                OutputNoteRecord::try_from_output_note(output_note, submission_height).ok()
            })
            .collect::<Vec<_>>();

        // New relevant input notes
        let mut new_input_notes = vec![];
        let output_notes: Vec<Note> = notes_from_output(output_notes).cloned().collect();
        let note_screener = self.note_screener().clone();
        let output_note_relevances = note_screener.get_batch_consumability(&output_notes).await?;

        for note in output_notes {
            // The fee note is a bearer note meant for whoever builds the batch, so the screener
            // wrongly reports it as consumable here. Tracking it would also register its tag, and
            // all TX_FEE notes share one chain-wide tag, so every later sync would pull in every
            // fee note the chain has produced.
            if note.script().root() == TxFeeNote::script_root() {
                continue;
            }

            if output_note_relevances.contains_key(&note.id()) {
                let metadata = *note.metadata();
                let tag = metadata.tag();
                let attachments = note.attachments().clone();

                new_input_notes.push(InputNoteRecord::new(
                    note.into(),
                    attachments,
                    current_timestamp,
                    ExpectedNoteState {
                        metadata: Some(metadata),
                        after_block_num: submission_height,
                        tag: Some(tag),
                    }
                    .into(),
                ));
            }
        }

        // Track future input notes described in the transaction result.
        new_input_notes.extend(future_notes.iter().map(|(note_details, tag)| {
            InputNoteRecord::new(
                note_details.clone(),
                NoteAttachments::empty(),
                None,
                ExpectedNoteState {
                    metadata: None,
                    after_block_num: current_block_num,
                    tag: Some(*tag),
                }
                .into(),
            )
        }));

        // Locally consumed notes. Notes already tracked by the store only need their state
        // advanced; the rest (the request's unauthenticated notes, which are not persisted before
        // the transaction succeeds) are tracked from this point on, so records for them are built
        // from the executed transaction's inputs.
        let consumed_note_ids = input_notes.iter().map(InputNote::id).collect();

        let consumed_notes =
            self.store.get_input_notes(NoteFilter::List(consumed_note_ids)).await?;

        let tracked_note_ids =
            consumed_notes.iter().filter_map(InputNoteRecord::id).collect::<BTreeSet<_>>();

        for input_note in input_notes {
            if !tracked_note_ids.contains(&input_note.id()) {
                let mut input_note_record = InputNoteRecord::from(input_note.clone());
                input_note_record.consumed_locally(account_id, transaction, current_timestamp)?;
                new_input_notes.push(input_note_record);
            }
        }

        let mut updated_input_notes = vec![];

        for mut input_note_record in consumed_notes {
            if input_note_record.consumed_locally(account_id, transaction, current_timestamp)? {
                updated_input_notes.push(input_note_record);
            }
        }

        Ok(NoteUpdates::from_records(
            new_input_notes,
            updated_input_notes,
            new_output_notes,
        ))
    }
}

// TRANSACTION STORE UPDATE ERROR
// ================================================================================================

/// Error returned by [`Client::get_transaction_store_update`] when building the store update for a
/// submitted transaction fails.
#[derive(Debug, thiserror::Error)]
pub enum TransactionStoreUpdateError {
    #[error("store error")]
    Store(#[from] StoreError),
    #[error("note screener error")]
    NoteScreener(#[from] NoteScreenerError),
    #[error("note record error")]
    NoteRecord(#[from] NoteRecordError),
}

// HELPERS
// ================================================================================================

#[derive(Clone, Copy, Debug)]
enum TransactionExecutionMode {
    Standard,
    #[cfg(feature = "dap")]
    Dap,
}

/// Data-store-independent state produced during transaction preparation.
pub(crate) struct PreparedTransaction {
    pub(crate) notes: InputNotes<InputNote>,
    pub(crate) output_recipients: Vec<NoteRecipient>,
    pub(crate) future_notes: Vec<(NoteDetails, NoteTag)>,
    pub(crate) tx_args: TransactionArgs,
    pub(crate) foreign_account_inputs: Vec<AccountInputs>,
    pub(crate) block_numbers: BTreeSet<BlockNumber>,
    pub(crate) block_num: BlockNumber,
    pub(crate) ignore_invalid_notes: bool,
}

/// Returns the tags of the expected input notes in `note_updates`.
///
/// Only expected input notes need tags. Output notes are committed (with proofs) via
/// account-matched transaction sync.
fn expected_note_tags(note_updates: &NoteUpdates) -> Vec<NoteTagRecord> {
    note_updates
        .input_notes()
        .iter()
        .filter_map(|note| {
            let note = note.inner();

            if let InputNoteState::Expected(ExpectedNoteState { tag: Some(tag), .. }) = note.state()
            {
                Some(NoteTagRecord::with_note_source(*tag, note.details_commitment()))
            } else {
                None
            }
        })
        .collect()
}

/// Returns the note script with root `root` and only the code that it reaches in `forest`.
fn note_script_from_forest(forest: &MastForest, root: NoteScriptRoot) -> Option<NoteScript> {
    let source_root = forest.find_procedure_root(root.as_word())?;
    let (mast, _) =
        SparseMastForest::from_procedure_roots_with_externals(forest, &[source_root], |_| false)
            .and_then(|selected| selected.to_mast_forest_with_externals())
            .ok()?;
    let entrypoint = mast.find_procedure_root(root.as_word())?;
    NoteScript::from_parts(Arc::new(mast), entrypoint).ok()
}

/// Helper to get the account outgoing assets.
///
/// Any outgoing assets resulting from executing note scripts but not present in expected output
/// notes wouldn't be included.
fn get_outgoing_assets(
    transaction_request: &TransactionRequest,
) -> (BTreeMap<AccountId, u64>, Vec<Asset>) {
    let own_notes = transaction_request.expected_output_own_notes();
    let outgoing_assets = own_notes.iter().flat_map(|note| note.assets().iter());

    miden_client_core::transaction::collect_assets(outgoing_assets)
}

/// Sets default auth args when the request defines none.
///
/// The default auth args depend on the layout that the auth component reads (see
/// [`AuthArgsLayout`]). They pay the fee in the chain's native fee asset at rate 1/1. On a chain
/// that charges a fee, signature-based auth components abort without them.
fn attach_default_auth_args(
    transaction_request: &mut TransactionRequest,
    account_code_interface: &AccountCodeInterface,
    reference_header: &BlockHeader,
    protocol_config: &ProtocolConfig,
) -> Result<(), ClientError> {
    let declared_salt = match transaction_request.auth_args() {
        // Auth args that the caller set are the caller's business.
        RequestAuthArgs::Explicit { .. } => return Ok(()),
        RequestAuthArgs::Default => None,
        RequestAuthArgs::DefaultWithSalt(salt) => Some(*salt),
    };

    if let Some((auth_arg, preimage)) = AuthArgsLayout::of(account_code_interface)
        .default_auth_args(declared_salt, reference_header, protocol_config)?
    {
        transaction_request.commit_auth_args(auth_arg, preimage);
    }

    Ok(())
}

/// The auth args layout that an account's auth component reads.
pub(crate) enum AuthArgsLayout {
    /// `[SALT, CONVERSION_INFO]`. The salt does not constrain anything, so the client's fixed
    /// default salt works where the caller declares none.
    SingleSig,
    /// `[[bound_block_num, approval_expiration_block_num, max_fee, 0], SALT, CONVERSION_INFO]`. The
    /// salt is the replay guard of the account, so the caller must declare it. Carries the
    /// component's name for the error.
    Multisig(String),
    /// The component does not read the auth args, and settles the fee some other way. Carries the
    /// auth component's name, or `"unrecognized"` when the client recognizes no auth component.
    Unsupported(String),
}

impl AuthArgsLayout {
    /// Classifies the auth component of the account. An account has exactly one auth component.
    ///
    /// The component list is inspected directly because `AccountInterface::new` panics on
    /// unrecognized components.
    pub(crate) fn of(account_code_interface: &AccountCodeInterface) -> Self {
        let procedures: Vec<_> = account_code_interface.procedures().iter().copied().collect();

        AccountComponentInterface::from_procedures(&procedures)
            .iter()
            .find_map(|component| match component {
                AccountComponentInterface::AuthSingleSig => Some(Self::SingleSig),
                AccountComponentInterface::AuthMultisig
                | AccountComponentInterface::AuthMultisigSmart
                | AccountComponentInterface::AuthGuardedMultisig => {
                    Some(Self::Multisig(component.name()))
                },
                AccountComponentInterface::AuthNoAuth
                | AccountComponentInterface::AuthNetworkAccount => {
                    Some(Self::Unsupported(component.name()))
                },
                _ => None,
            })
            .unwrap_or_else(|| Self::Unsupported("unrecognized".into()))
    }

    /// Returns the block that the auth args of `transaction_request` bind, or `None` when the
    /// layout binds no block or the request carries no explicit auth args.
    ///
    /// The kernel reads the commitment of this block, so the transaction must track it.
    fn bound_block(&self, transaction_request: &TransactionRequest) -> Option<BlockNumber> {
        if !matches!(self, Self::Multisig(_)) {
            return None;
        }

        let RequestAuthArgs::Explicit(commitment) = transaction_request.auth_args() else {
            return None;
        };
        let preimage = transaction_request.advice_map().get(commitment)?;
        let bound_block = u32::try_from(preimage.first()?.as_canonical_u64()).ok()?;

        Some(BlockNumber::from(bound_block))
    }

    /// Returns the default auth arg commitment and its preimage, or `None` when the component does
    /// not need auth args.
    ///
    /// The auth args pay the fee in the native fee asset of `protocol_config` at rate 1/1. Multisig
    /// auth args bind the block of `reference_header` and set no max fee, so the auth procedure
    /// estimates the fee on each execution and binds the estimate in the transaction summary.
    ///
    /// # Errors
    /// - If the component is a multisig and `declared_salt` is `None`. Multisig components always
    ///   load a preimage, also when the chain charges no fee.
    /// - If the component does not read the auth args and `declared_salt` is `Some`.
    pub(crate) fn default_auth_args(
        &self,
        declared_salt: Option<Word>,
        reference_header: &BlockHeader,
        protocol_config: &ProtocolConfig,
    ) -> Result<Option<(Word, Vec<Felt>)>, TransactionRequestError> {
        let fee_charged = reference_header.fee_parameters().verification_base_fee() != 0;
        let conversion_info =
            FeeConversionInfo::one_to_one(protocol_config.fee_asset_id().faucet_id());

        match (self, declared_salt) {
            (Self::SingleSig, None) if !fee_charged => Ok(None),
            (Self::SingleSig, salt) => Ok(Some(commit_fee_conversion_info(
                conversion_info,
                salt.unwrap_or(NATIVE_FEE_CONVERSION_SALT),
            ))),
            (Self::Multisig(_), Some(salt)) => {
                let auth_args = MultisigAuthArgs::new(reference_header.block_num(), salt)
                    .with_conversion_info(conversion_info);
                Ok(Some((auth_args.to_commitment(), auth_args.to_elements())))
            },
            (Self::Multisig(component), None) => {
                Err(TransactionRequestError::FeeConversionInfoRequired(component.clone()))
            },
            (Self::Unsupported(component), Some(_)) => {
                Err(TransactionRequestError::FeeConversionInfoUnsupported(component.clone()))
            },
            (Self::Unsupported(_), None) => Ok(None),
        }
    }
}

/// Verifies that every output note emitted directly by the transaction declares `account_id` as its
/// sender.
///
/// A note's sender is bound by the kernel to the account that emits it, and note scripts (e.g.
/// P2IDE reclaim) authorize on that field, so an output note declaring a foreign sender can never
/// be executed. Catching it here yields a clear, immediate error instead of a cryptic failure deep
/// in transaction script building.
fn validate_output_note_senders(
    transaction_request: &TransactionRequest,
    account_id: AccountId,
) -> Result<(), ClientError> {
    for note in transaction_request.expected_output_own_notes() {
        let sender = note.metadata().sender();
        if sender != account_id {
            return Err(ClientError::TransactionRequestError(
                TransactionRequestError::OutputNoteSenderMismatch {
                    expected: account_id,
                    actual: sender,
                },
            ));
        }
    }

    Ok(())
}

/// Ensures a transaction request is compatible with the account's committed vault assets, primarily
/// by checking asset balances against the requested transfers.
fn validate_basic_account_request(
    transaction_request: &TransactionRequest,
    vault_assets: &[Asset],
) -> Result<(), ClientError> {
    let (fungible_balance_map, non_fungible_set) = get_outgoing_assets(transaction_request);
    let (incoming_fungible_balance_map, incoming_non_fungible_balance_set) =
        transaction_request.incoming_assets();

    // Aggregate the account's fungible balance per faucet in one pass. A faucet's fungible asset
    // may occupy more than one callback-flag vault key, so all matching entries are summed.
    let mut available_fungible: BTreeMap<AccountId, u64> = BTreeMap::new();
    for asset in vault_assets {
        if let Some(fungible) = asset.as_fungible() {
            let balance = available_fungible.entry(fungible.faucet_id()).or_default();
            *balance = balance.saturating_add(fungible.amount().as_u64());
        }
    }

    // Check if the account balance plus incoming assets is greater than or equal to the outgoing
    // fungible assets
    for (faucet_id, amount) in fungible_balance_map {
        let account_asset_amount = available_fungible.get(&faucet_id).copied().unwrap_or(0);
        let incoming_balance = incoming_fungible_balance_map.get(&faucet_id).unwrap_or(&0);
        if account_asset_amount + incoming_balance < amount {
            return Err(ClientError::AssetError(AssetError::FungibleAssetAmountNotSufficient {
                minuend: account_asset_amount,
                subtrahend: amount,
            }));
        }
    }

    // Check if the account balance plus incoming assets is greater than or equal to the outgoing
    // non fungible assets
    for non_fungible in &non_fungible_set {
        let held = vault_assets.iter().any(|asset| asset == non_fungible);
        if !held && !incoming_non_fungible_balance_set.contains(non_fungible) {
            return Err(ClientError::TransactionRequestError(
                TransactionRequestError::MissingNonFungibleAsset(non_fungible.faucet_id()),
            ));
        }
    }

    Ok(())
}

/// Builds a foreign account's [`AccountInputs`] from the state in the store, or returns `None` when
/// the store does not hold the account at the reference block.
///
/// The store holds a tracked account at the sync height. The witness comes from the store when
/// [`Client::track_account_witness`] cached one, and from the node otherwise. Storage maps and
/// vault assets are carried root-only, and resolve against the store during execution.
///
/// Requires the local state to hash to the commitment the witness proves. Otherwise the local state
/// is not the one the chain committed at that block, and the kernel would reject it.
async fn local_account_inputs(
    store: &Arc<dyn Store>,
    rpc_api: &Arc<dyn NodeRpcClient>,
    account_id: AccountId,
    account_state_at: AccountStateAt,
) -> Result<Option<AccountInputs>, ClientError> {
    // The store only holds account state and witnesses at the sync height.
    let AccountStateAt::Block(block_num) = account_state_at else {
        return Ok(None);
    };
    if block_num != store.get_sync_height().await? {
        return Ok(None);
    }
    let Some(record) = store.get_minimal_partial_account(account_id).await? else {
        return Ok(None);
    };
    // Derived from the same read that gets handed to the kernel, so what is checked and what is
    // used cannot drift apart.
    let account: PartialAccount = record.try_into()?;

    let witness = if let Some(witness) = store.get_account_witness(account_id).await? {
        witness
    } else {
        // The store already holds the code, so the node omits it from the response.
        let (_, account_proof) = rpc_api
            .get_account(
                GetAccountRequest::new(account_id)
                    .at(account_state_at)
                    .with_known_code(Some(account.code().clone())),
            )
            .await?;
        account_proof.into_parts().0
    };

    if account.to_commitment() == witness.state_commitment() {
        return Ok(Some(AccountInputs::new(account, witness)));
    }

    Ok(None)
}

/// Builds a foreign account's [`AccountInputs`], from the store when [`local_account_inputs`] can
/// serve them and from the network otherwise, caching the returned code in the store for future
/// requests.
///
/// Storage maps the node caps as oversized (returned truncated) are carried root-only in the
/// inputs; reads from them resolve lazily as per-key witnesses during execution.
///
/// The request gets proofs for at most
/// [`RpcLimits::vault_assets_limit`](crate::rpc::RpcLimits::vault_assets_limit) of the assets in
/// [`VaultFetch::Assets`], because the node rejects a larger request. Reads of the other assets
/// resolve during execution.
///
/// # Errors
/// Fails if account data cannot be fetched or converted to transaction inputs.
pub(crate) async fn fetch_public_account_inputs(
    store: &Arc<dyn Store>,
    rpc_api: &Arc<dyn NodeRpcClient>,
    account_id: AccountId,
    mut fetch: AccountFetch,
    account_state_at: AccountStateAt,
) -> Result<AccountInputs, ClientError> {
    // Boxed because the local inputs hold the account state across the witness request.
    if let Some(inputs) =
        Box::pin(local_account_inputs(store, rpc_api, account_id, account_state_at)).await?
    {
        let (account, witness) = inputs.into_parts();
        return Ok(AccountInputs::new(
            Box::pin(with_account_procedure_code(store, account)).await?,
            witness,
        ));
    }

    if let VaultFetch::Assets(asset_ids) = fetch.vault() {
        let limit = rpc_api.get_rpc_limits().await?.vault_assets_limit as usize;
        if asset_ids.len() > limit {
            let prefetched = asset_ids.iter().copied().take(limit).collect();
            fetch = fetch.with_vault(VaultFetch::Assets(prefetched));
        }
    }

    let known_code: Option<AccountCode> =
        store.get_foreign_account_code(vec![account_id]).await?.into_values().next();

    let (_block_num, account_proof) = rpc_api
        .get_account(
            GetAccountRequest::new(account_id)
                .with_fetch(fetch)
                .at(account_state_at)
                .with_known_code(known_code),
        )
        .await?;

    let (account, witness) = account_proof.into_account_inputs()?.into_parts();
    let account_inputs =
        AccountInputs::new(Box::pin(with_account_procedure_code(store, account)).await?, witness);

    let _ = store
        .upsert_foreign_account_code(account_id, account_inputs.code().clone())
        .await
        .inspect_err(|err| {
            tracing::warn!(
                %account_id,
                %err,
                "Failed to persist foreign account code to store"
            );
        });

    Ok(account_inputs)
}

/// Returns `account` with the code of each procedure that its code holds only the root of.
///
/// The node sends the code of a public account as procedure roots. The validators execute a
/// transaction with the code in its inputs and in the built-in libraries. The inputs must hold the
/// code of any other procedure, and the code registry of the store provides it. The account stays
/// unchanged if the registry does not hold one of these procedures.
pub(crate) async fn with_account_procedure_code(
    store: &Arc<dyn Store>,
    account: PartialAccount,
) -> Result<PartialAccount, ClientError> {
    let code = account.code();
    let code_mast = code.mast();
    let local_roots: BTreeSet<Word> = code_mast.local_procedure_digests().collect();
    let missing_roots: Vec<Word> = code
        .procedure_roots()
        .filter(|root| !local_roots.contains(root) && !is_known_code(*root))
        .collect();
    if missing_roots.is_empty() {
        return Ok(account);
    }

    // The registry can hold the procedures in more than one forest.
    let mut sources: BTreeMap<Word, (Arc<MastForest>, Vec<MastNodeId>)> = BTreeMap::new();
    for root in missing_roots {
        let Some(forest) = store.get_procedure(ProcedureRoot::from_raw(root)).await? else {
            return Ok(account);
        };
        let Some(node_id) = forest.find_procedure_root(root) else {
            return Ok(account);
        };
        sources
            .entry(forest.commitment())
            .or_insert_with(|| (forest, Vec::new()))
            .1
            .push(node_id);
    }

    // Each forest holds only the code that the procedures reach.
    let mut forests = Vec::with_capacity(sources.len());
    for (forest, node_ids) in sources.into_values() {
        let Ok((mast, _)) =
            SparseMastForest::from_procedure_roots_with_externals(&forest, &node_ids, |_| false)
                .and_then(|selected| selected.to_mast_forest_with_externals())
        else {
            return Ok(account);
        };
        forests.push(mast);
    }

    // The merge replaces a reference to a procedure with the code of the procedure.
    let Ok((mast, _)) =
        MastForest::merge(core::iter::once(code_mast.as_ref()).chain(forests.iter()))
    else {
        return Ok(account);
    };
    let Ok(code) = AccountCode::from_parts(Arc::new(mast), code.procedures().to_vec()) else {
        return Ok(account);
    };

    let (id, vault, storage, _, nonce, seed) = account.into_parts();
    Ok(PartialAccount::new(id, nonce, code, storage, vault, seed)?)
}

/// Promotes a submission failure whose outcome is unknown, attaching everything a retry needs. Any
/// other failure is a rejection the node issued deliberately and passes through unchanged.
fn promote_indeterminate_submission(
    err: RpcError,
    transaction: ProvenTransaction,
    transaction_inputs: TransactionInputs,
) -> ClientError {
    if !err.is_indeterminate_submission() {
        return ClientError::RpcError(err);
    }

    ClientError::SubmissionOutcomeUnknown {
        transaction: Box::new(transaction),
        transaction_inputs: Box::new(transaction_inputs),
        source: err,
    }
}

/// Extracts notes from [`RawOutputNotes`].
/// Used for:
/// - Checking the relevance of notes to save them as input notes.
/// - Validate hashes versus expected output notes after a transaction is executed.
pub fn notes_from_output(output_notes: &RawOutputNotes) -> impl Iterator<Item = &Note> {
    output_notes.iter().filter_map(|n| match n {
        RawOutputNote::Full(n) => Some(n),
        RawOutputNote::Partial(_) => None,
    })
}

/// Validates that the executed transaction's output recipients match what was expected in the
/// transaction request.
pub(crate) fn validate_executed_transaction(
    executed_transaction: &ExecutedTransaction,
    expected_output_recipients: &[NoteRecipient],
) -> Result<(), ClientError> {
    let tx_output_recipient_digests = executed_transaction
        .output_notes()
        .iter()
        .filter_map(|n| n.recipient().map(NoteRecipient::digest))
        .collect::<Vec<_>>();

    let missing_recipient_digest: Vec<Word> = expected_output_recipients
        .iter()
        .filter_map(|recipient| {
            (!tx_output_recipient_digests.contains(&recipient.digest()))
                .then_some(recipient.digest())
        })
        .collect();

    if !missing_recipient_digest.is_empty() {
        return Err(ClientError::MissingOutputRecipients(missing_recipient_digest));
    }

    Ok(())
}

/// Turns the answer of [`Client::is_account_allowed`] for `account_id` into a submission check.
///
/// Returns [`ClientError::AccountNotAllowlisted`] if the network refuses to create the account. If
/// the check itself fails, the submission continues and the node decides.
fn ensure_account_allowed(
    account_id: AccountId,
    is_allowed: Result<bool, ClientError>,
) -> Result<(), ClientError> {
    match is_allowed {
        Ok(true) => Ok(()),
        Ok(false) => Err(ClientError::AccountNotAllowlisted(account_id)),
        Err(err) => {
            info!(
                "could not check whether account {account_id} is on the network allowlist, \
                 submitting anyway and letting the node decide: {err}"
            );
            Ok(())
        },
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use alloc::vec;

    use miden_protocol::Word;
    use miden_protocol::account::auth::AuthSecretKey;
    use miden_protocol::account::{
        Account,
        AccountBuilder,
        AccountComponent,
        AccountComponentMetadata,
        AccountId,
        AccountType,
    };
    use miden_protocol::asset::{AssetId, FungibleAsset};
    use miden_protocol::block::code_tree::CodeTreeRoot;
    use miden_protocol::block::{BlockHeader, BlockNumber, FeeParameters};
    use miden_protocol::crypto::SequentialCommit;
    use miden_protocol::note::{Note, NoteType};
    use miden_protocol::protocol_config::ProtocolConfig;
    use miden_protocol::testing::account_id::{
        ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET,
        ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET,
        ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE,
        ACCOUNT_ID_SENDER,
    };
    use miden_standards::account::AccountBuilderSchemaCommitmentExt;
    use miden_standards::account::auth::multisig_smart::DelayedExecutionPolicy;
    use miden_standards::account::auth::{
        Approver,
        ApproverSet,
        AuthGuardedMultisig,
        AuthGuardedMultisigConfig,
        AuthMultisig,
        AuthMultisigConfig,
        AuthMultisigSmart,
        AuthMultisigSmartConfig,
        AuthSingleSig,
        FeeConversionInfo,
        GuardianConfig,
        MultisigAuthArgs,
        NoAuth,
        commit_fee_conversion_info,
    };
    use miden_standards::account::wallets::BasicWallet;
    use miden_standards::note::P2idNote;
    use rand::{RngExt, SeedableRng};
    use rand_chacha::ChaCha20Rng;

    use super::{
        AccountComponentInterface,
        NATIVE_FEE_CONVERSION_SALT,
        RequestAuthArgs,
        TransactionRequest,
        TransactionRequestBuilder,
        attach_default_auth_args,
        validate_output_note_senders,
    };
    use crate::ClientError;
    use crate::assembly::CodeBuilder;
    use crate::auth::AuthSchemeId;
    use crate::transaction::TransactionRequestError;

    fn own_note_with_sender(sender: AccountId) -> Note {
        let faucet_id = AccountId::try_from(ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET).unwrap();
        let target_id =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
        let mut rng = ChaCha20Rng::seed_from_u64(0);

        P2idNote::builder()
            .sender(sender)
            .target(target_id)
            .asset(FungibleAsset::new(faucet_id, 100).unwrap())
            .note_type(NoteType::Public)
            .serial_number(rng.random())
            .build()
            .expect("note creation failed")
            .into()
    }

    #[test]
    fn output_note_with_foreign_sender_is_rejected() {
        let account_id =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
        let foreign_sender = AccountId::try_from(ACCOUNT_ID_SENDER).unwrap();
        assert_ne!(account_id, foreign_sender);

        let request = TransactionRequestBuilder::new()
            .own_output_notes(vec![own_note_with_sender(foreign_sender)])
            .build()
            .unwrap();

        let err = validate_output_note_senders(&request, account_id).unwrap_err();
        match err {
            ClientError::TransactionRequestError(
                TransactionRequestError::OutputNoteSenderMismatch { expected, actual },
            ) => {
                assert_eq!(expected, account_id);
                assert_eq!(actual, foreign_sender);
            },
            other => panic!("expected OutputNoteSenderMismatch, got {other:?}"),
        }
    }

    #[test]
    fn output_note_with_matching_sender_is_accepted() {
        let account_id =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();

        let request = TransactionRequestBuilder::new()
            .own_output_notes(vec![own_note_with_sender(account_id)])
            .build()
            .unwrap();

        validate_output_note_senders(&request, account_id).unwrap();
    }

    #[test]
    fn request_without_own_output_notes_is_accepted() {
        let account_id =
            AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap();
        let faucet_id = AccountId::try_from(ACCOUNT_ID_PRIVATE_FUNGIBLE_FAUCET).unwrap();

        // A consume-only request (input note, no own output notes) must pass the sender check.
        let request = TransactionRequestBuilder::new()
            .input_notes(vec![(own_note_with_sender(faucet_id), None)])
            .build()
            .unwrap();

        validate_output_note_senders(&request, account_id).unwrap();
    }

    /// Builds an account carrying `auth_component` and a basic wallet.
    fn account_with_auth(auth_component: impl Into<AccountComponent>) -> Account {
        AccountBuilder::new([7u8; 32])
            .account_type(AccountType::Public)
            .with_component(auth_component)
            .with_component(BasicWallet)
            .build_with_schema_commitment()
            .expect("account creation failed")
    }

    fn fee_conversion_request() -> TransactionRequest {
        TransactionRequestBuilder::new()
            .fee_conversion_salt(Word::from([13u32, 14, 15, 16]))
            .build()
            .unwrap()
    }

    #[test]
    fn fee_conversion_info_is_accepted_by_a_signature_authenticated_account() {
        let key = AuthSecretKey::new_falcon512_eidos();
        let auth = AuthSingleSig::new(Approver::new(
            key.public_key().to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        ));

        try_injected_auth_arg(fee_conversion_request(), &account_with_auth(auth), 500).unwrap();
    }

    #[test]
    fn fee_conversion_info_is_rejected_by_an_account_that_cannot_read_it() {
        let account = account_with_auth(NoAuth);

        let err = try_injected_auth_arg(fee_conversion_request(), &account, 500)
            .expect_err("NoAuth does not read the auth args");
        match err {
            ClientError::TransactionRequestError(
                TransactionRequestError::FeeConversionInfoUnsupported(auth_component),
            ) => assert_eq!(auth_component, AccountComponentInterface::AuthNoAuth.name()),
            other => panic!("expected FeeConversionInfoUnsupported, got {other:?}"),
        }
    }

    #[test]
    fn a_request_without_fee_conversion_info_skips_the_auth_component_check() {
        // `NoAuth` cannot read conversion info, but a request that declares none is unaffected.
        try_injected_auth_arg(
            TransactionRequestBuilder::new().build().unwrap(),
            &account_with_auth(NoAuth),
            500,
        )
        .unwrap();
    }

    // NATIVE FEE CONVERSION INFO INJECTION
    // --------------------------------------------------------------------------------------------

    /// Fee faucet the headers below name, distinct from the faucet [`fee_conversion_request`] pays
    /// in so the two can be told apart.
    const NATIVE_FEE_FAUCET: u128 = ACCOUNT_ID_PUBLIC_FUNGIBLE_FAUCET;

    fn test_protocol_config() -> ProtocolConfig {
        ProtocolConfig::current(AssetId::new_fungible(NATIVE_FEE_FAUCET.try_into().unwrap()))
            .unwrap()
    }

    /// Builds a block header with fees in the [`NATIVE_FEE_FAUCET`] asset.
    fn header_with_base_fee(verification_base_fee: u32) -> BlockHeader {
        let fee_parameters = FeeParameters::new(verification_base_fee);
        let (_, validator_keys) = miden_protocol::block::ValidatorConfig::random_with_signers(1);

        BlockHeader::new(
            Word::empty(),
            BlockNumber::from(1u32),
            Word::empty(),
            Word::empty(),
            Word::empty(),
            CodeTreeRoot::from_raw(Word::empty()),
            Word::empty(),
            Word::empty(),
            validator_keys,
            fee_parameters,
            test_protocol_config().to_commitment(),
            None,
            0,
        )
    }

    /// Returns the auth arg a request carries once the native conversion info has been attached
    /// against a header charging `verification_base_fee`.
    fn injected_auth_arg(
        mut request: TransactionRequest,
        account: &Account,
        verification_base_fee: u32,
    ) -> Option<Word> {
        let _ = attach_default_auth_args(
            &mut request,
            &account.code_interface(),
            &header_with_base_fee(verification_base_fee),
            &test_protocol_config(),
        );
        explicit_commitment(&request)
    }

    /// As [`injected_auth_arg`], but surfaces the attachment error instead of discarding it.
    fn try_injected_auth_arg(
        mut request: TransactionRequest,
        account: &Account,
        verification_base_fee: u32,
    ) -> Result<Option<Word>, ClientError> {
        attach_default_auth_args(
            &mut request,
            &account.code_interface(),
            &header_with_base_fee(verification_base_fee),
            &test_protocol_config(),
        )?;
        Ok(explicit_commitment(&request))
    }

    /// Returns the commitment of the explicit auth args of `request`, if it has explicit auth args.
    fn explicit_commitment(request: &TransactionRequest) -> Option<Word> {
        match request.auth_args() {
            RequestAuthArgs::Explicit(commitment) => Some(*commitment),
            _ => None,
        }
    }

    fn singlesig_account() -> Account {
        let key = AuthSecretKey::new_falcon512_eidos();
        account_with_auth(AuthSingleSig::new(Approver::new(
            key.public_key().to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        )))
    }

    fn guarded_multisig_account() -> Account {
        let approvers = ApproverSet::new(
            vec![Approver::new(
                AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
                AuthSchemeId::Falcon512Eidos,
            )],
            1,
        )
        .unwrap();

        let guardian = GuardianConfig::new(Approver::new(
            AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
            AuthSchemeId::Falcon512Eidos,
        ));

        account_with_auth(
            AuthGuardedMultisig::new(AuthGuardedMultisigConfig::new(approvers, guardian).unwrap())
                .unwrap(),
        )
    }

    #[test]
    fn native_fee_conversion_info_is_attached_on_a_fee_charging_chain() {
        let auth_arg = injected_auth_arg(
            TransactionRequestBuilder::new().build().unwrap(),
            &singlesig_account(),
            500,
        )
        .expect("a fee-charging chain should get conversion info attached");

        let (expected, _) = commit_fee_conversion_info(
            FeeConversionInfo::one_to_one(AccountId::try_from(NATIVE_FEE_FAUCET).unwrap()),
            NATIVE_FEE_CONVERSION_SALT,
        );
        assert_eq!(auth_arg, expected, "the fee should be paid in the native asset at rate 1/1");
    }

    #[test]
    fn an_explicit_auth_arg_is_not_overwritten() {
        let auth_args =
            MultisigAuthArgs::new(BlockNumber::from(1u32), Word::from([21u32, 22, 23, 24]));
        let auth_arg = auth_args.to_commitment();
        let request = TransactionRequestBuilder::new().auth_args(&auth_args).build().unwrap();

        assert_eq!(
            injected_auth_arg(request, &singlesig_account(), 500),
            Some(auth_arg),
            "a request that declares its own auth arg keeps it"
        );
    }

    /// Expected commitment for the native 1/1 conversion info under `salt`.
    fn native_commitment(salt: Word) -> Word {
        let (auth_arg, _) = commit_fee_conversion_info(
            FeeConversionInfo::one_to_one(AccountId::try_from(NATIVE_FEE_FAUCET).unwrap()),
            salt,
        );
        auth_arg
    }

    fn native_multisig_commitment(salt: Word) -> Word {
        MultisigAuthArgs::new(BlockNumber::from(1u32), salt)
            .with_conversion_info(FeeConversionInfo::one_to_one(
                AccountId::try_from(NATIVE_FEE_FAUCET).unwrap(),
            ))
            .to_commitment()
    }

    #[test]
    fn a_declared_salt_is_used_for_the_native_commitment() {
        let salt = Word::from([17u32, 18, 19, 20]);
        let request = TransactionRequestBuilder::new().fee_conversion_salt(salt).build().unwrap();

        let auth_arg = injected_auth_arg(request, &singlesig_account(), 500)
            .expect("a declared salt should still get native conversion info attached");

        assert_eq!(auth_arg, native_commitment(salt));
    }

    fn multisig_account() -> Account {
        let approvers = ApproverSet::new(
            vec![Approver::new(
                AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
                AuthSchemeId::Falcon512Eidos,
            )],
            1,
        )
        .unwrap();

        account_with_auth(AuthMultisig::new(AuthMultisigConfig::new(approvers)).unwrap())
    }

    #[test]
    fn nothing_is_attached_where_it_is_not_needed_or_not_readable() {
        for (case, account, base_fee) in [
            ("a zero base fee charges nothing", singlesig_account(), 0),
            ("NoAuth never reads the auth args", account_with_auth(NoAuth), 500),
            ("a multisig salt is its own replay guard", multisig_account(), 500),
        ] {
            assert_eq!(
                injected_auth_arg(
                    TransactionRequestBuilder::new().build().unwrap(),
                    &account,
                    base_fee
                ),
                None,
                "{case}"
            );
        }
    }

    // GUARDED MULTISIG
    // --------------------------------------------------------------------------------------------

    /// `guarded_multisig.masm` loads the conversion info out of the auth args and pays the fee with
    /// it, so a declared asset and rate are what the account pays with rather than something
    /// discarded and reinterpreted as the summary salt.
    #[test]
    fn fee_conversion_info_is_accepted_by_a_guarded_multisig_account() {
        try_injected_auth_arg(fee_conversion_request(), &guarded_multisig_account(), 500)
            .expect("a guarded multisig reads the auth args as conversion info");
    }

    /// Guarded multisig accounts require a caller-declared salt for replay protection.
    #[test]
    fn a_guarded_multisig_account_must_declare_its_own_fee_conversion_info() {
        let err = try_injected_auth_arg(
            TransactionRequestBuilder::new().build().unwrap(),
            &guarded_multisig_account(),
            500,
        )
        .expect_err("a guarded multisig account cannot inherit the fixed native salt");
        match err {
            ClientError::TransactionRequestError(
                TransactionRequestError::FeeConversionInfoRequired(auth_component),
            ) => {
                assert_eq!(auth_component, AccountComponentInterface::AuthGuardedMultisig.name());
            },
            other => panic!("expected FeeConversionInfoRequired, got {other:?}"),
        }

        let salt = Word::from([13u32, 14, 15, 16]);
        assert_eq!(
            try_injected_auth_arg(fee_conversion_request(), &guarded_multisig_account(), 500)
                .expect("a declared salt is accepted"),
            Some(native_multisig_commitment(salt)),
            "a guarded multisig account that declares a salt commits the native conversion info"
        );
    }

    // SMART MULTISIG
    // --------------------------------------------------------------------------------------------

    fn smart_multisig_account() -> Account {
        let approvers = ApproverSet::new(
            vec![Approver::new(
                AuthSecretKey::new_falcon512_eidos().public_key().to_commitment(),
                AuthSchemeId::Falcon512Eidos,
            )],
            1,
        )
        .unwrap();

        let delayed_execution = DelayedExecutionPolicy::new(1, 1, 1).unwrap();
        let config = AuthMultisigSmartConfig::new(approvers, delayed_execution);
        account_with_auth(AuthMultisigSmart::new(config).unwrap())
    }

    /// Multisig components load a preimage also when the chain charges no fee.
    #[test]
    fn a_multisig_account_must_declare_a_salt_on_a_chain_without_fees() {
        let err = try_injected_auth_arg(
            TransactionRequestBuilder::new().build().unwrap(),
            &guarded_multisig_account(),
            0,
        )
        .expect_err("a multisig account always reads auth args");
        assert!(matches!(
            err,
            ClientError::TransactionRequestError(
                TransactionRequestError::FeeConversionInfoRequired(_)
            )
        ));
    }

    /// Smart multisig accounts accept the standard multisig auth args.
    #[test]
    fn fee_conversion_info_is_accepted_by_a_smart_multisig_account() {
        try_injected_auth_arg(fee_conversion_request(), &smart_multisig_account(), 500)
            .expect("a smart multisig reads the auth args as conversion info");
    }

    /// Smart multisig accounts require a caller-declared salt for replay protection.
    #[test]
    fn a_smart_multisig_account_must_declare_its_own_fee_conversion_info() {
        let err = try_injected_auth_arg(
            TransactionRequestBuilder::new().build().unwrap(),
            &smart_multisig_account(),
            500,
        )
        .expect_err("a smart multisig account cannot inherit the fixed native salt");
        match err {
            ClientError::TransactionRequestError(
                TransactionRequestError::FeeConversionInfoRequired(auth_component),
            ) => {
                assert_eq!(auth_component, AccountComponentInterface::AuthMultisigSmart.name());
            },
            other => panic!("expected FeeConversionInfoRequired, got {other:?}"),
        }

        let salt = Word::from([13u32, 14, 15, 16]);
        assert_eq!(
            try_injected_auth_arg(fee_conversion_request(), &smart_multisig_account(), 500)
                .expect("a declared salt is accepted"),
            Some(native_multisig_commitment(salt)),
            "a smart multisig account that declares a salt commits the native conversion info"
        );
    }

    /// An account carrying a custom auth component names no recognized one, which
    /// `AccountInterface::new` asserts on rather than reports.
    #[test]
    fn an_unrecognized_auth_component_is_rejected_rather_than_panicking() {
        const CUSTOM_AUTH: &str = "
            use miden::protocol::native_account

            @auth_script
            pub proc auth_custom
                exec.native_account::incr_nonce
                drop
            end
        ";

        let code = CodeBuilder::default()
            .compile_component_code("miden::testing::custom_auth", CUSTOM_AUTH)
            .expect("custom auth component code should compile");
        let auth = AccountComponent::new(
            code,
            vec![],
            AccountComponentMetadata::new("miden::testing::custom_auth"),
        )
        .expect("custom auth component");

        let account = account_with_auth(auth);

        let err = try_injected_auth_arg(fee_conversion_request(), &account, 500)
            .expect_err("an account with no recognized auth component cannot read conversion info");
        assert!(matches!(
            err,
            ClientError::TransactionRequestError(
                TransactionRequestError::FeeConversionInfoUnsupported(_)
            )
        ));

        assert_eq!(
            try_injected_auth_arg(TransactionRequestBuilder::new().build().unwrap(), &account, 500)
                .expect("a request declaring nothing is left alone"),
            None,
            "an auth component nothing can reason about gets nothing attached"
        );
    }
}
