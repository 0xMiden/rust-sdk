//! Provides the client APIs for synchronizing the client's local state with the Miden network. It
//! ensures that the client maintains a valid, up-to-date view of the chain.
//!
//! ## Overview
//!
//! This module handles the synchronization process between the local client and the Miden network.
//! The sync operation involves:
//!
//! - Querying the Miden node for state updates using tracked account IDs, note tags, and nullifier
//!   prefixes.
//! - Processing the received data to update note inclusion proofs, reconcile note state (new,
//!   committed, or consumed), and update account states.
//! - Incorporating new block headers and updating the local Merkle Mountain Range (MMR) with new
//!   peaks and authentication nodes.
//! - Aggregating transaction updates to determine which transactions have been committed or
//!   discarded.
//!
//! The result of the synchronization process is captured in a [`SyncSummary`], which provides a
//! summary of the new block number along with lists of received, committed, and consumed note IDs,
//! updated account IDs, locked accounts, and committed transaction IDs.
//!
//! Once the data is requested and retrieved, updates are persisted in the client's store.
//!
//! ## Examples
//!
//! The following example shows how to initiate a state sync and handle the resulting summary:
//!
//! ```rust
//! # use miden_client::auth::TransactionAuthenticator;
//! # use miden_client::sync::SyncSummary;
//! # use miden_client::{Client, ClientError};
//! # use miden_protocol::{block::BlockHeader, Felt, Word};
//! # use rand::Rng;
//! # async fn run_sync<AUTH: TransactionAuthenticator + Sync + 'static>(client: &mut Client<AUTH>) -> Result<(), ClientError> {
//! // Attempt to synchronize the client's state with the Miden network.
//! // The requested data is based on the client's state: it gets updates for accounts, relevant
//! // notes, etc. For more information on the data that gets requested, see the doc comments for
//! // `sync_state()`.
//! let sync_summary: SyncSummary = client.sync_state().await?;
//!
//! println!("Synced up to block number: {}", sync_summary.block_num);
//! println!("New private notes: {}", sync_summary.new_private_notes.len());
//! println!("Committed notes: {}", sync_summary.committed_notes.len());
//! println!("Consumed notes: {}", sync_summary.consumed_notes.len());
//! println!("Updated accounts: {}", sync_summary.updated_accounts.len());
//! println!("Locked accounts: {}", sync_summary.locked_accounts.len());
//! println!("Committed transactions: {}", sync_summary.committed_transactions.len());
//!
//! Ok(())
//! # }
//! ```
//!
//! The `sync_state` method loops internally until the client is fully synced to the network tip.
//!
//! For more advanced usage, refer to the individual functions (such as `committed_note_updates` and
//! `consumed_note_updates`) to understand how the sync data is processed and applied to the local
//! store.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::sync::Arc;
use alloc::vec::Vec;
use alloc::{format, vec};
use core::cmp::max;

use futures::{StreamExt, TryStreamExt};
use miden_client_proto::{self as proto, ProtoDecodeError, ProtobufValue, decode_all, required};
use miden_objects::DecodeMessageExt;
use miden_protocol::account::AccountId;
use miden_protocol::assembly::mast::MastForest;
use miden_protocol::block::account_tree::AccountWitness;
use miden_protocol::block::code_tree::{CodeTree, CodeTreeRoot};
use miden_protocol::block::{BlockHeader, BlockNumber};
use miden_protocol::code::ProcedureRoot;
use miden_protocol::crypto::merkle::mmr::{InOrderIndex, PartialMmr};
use miden_protocol::note::NoteId;
use miden_protocol::transaction::TransactionId;
use miden_tx::auth::TransactionAuthenticator;
use tracing::{info, warn};

use crate::note::NoteScreener;
use crate::pswap::PswapChainObserver;
use crate::rpc::domain::account::GetAccountRequest;
use crate::rpc::{AccountStateAt, GrpcError, RpcError};
use crate::store::{NoteFilter, StaleUpdate, StoreError, TransactionFilter};
use crate::{Client, ClientError};
mod block_header;
pub use miden_client_core::sync::{NoteTagRecord, NoteTagSource};
mod tag;

mod note_sync;
pub use note_sync::SyncedNote;
pub(crate) use note_sync::{NoteContentFetch, ResolvedSyncNotesBlock, sync_notes_with_content};

mod note_observer;
pub use note_observer::NoteObserver;

mod state_sync;
pub use miden_client_core::sync::{
    AccountUpdates,
    CodeRegistryUpdate,
    PartialBlockchainUpdates,
    PublicAccountUpdate,
    StateSyncUpdate,
    TransactionUpdates,
};
pub use state_sync::{ChainSyncData, NoteUpdateAction, OnNoteReceived, StateSync, StateSyncInput};
pub(crate) use state_sync::{
    MAX_CONCURRENT_ACCOUNT_FETCHES,
    block_num_from_forest,
    validate_account_witness,
};
mod account_update_tracker;
mod state_sync_update;
mod transaction_update_tracker;
pub use transaction_update_tracker::TransactionUpdateTracker;

/// Untracks the given block leaves from `partial_mmr`, returning the authentication-node indices
/// that are no longer needed by any remaining tracked leaf.
///
/// Untracking a leaf frees an inner node only once no other tracked leaf still needs it, so the
/// returned indices are exactly the nodes that became removable.
fn untrack_blocks(
    partial_mmr: &mut PartialMmr,
    block_positions: impl IntoIterator<Item = usize>,
) -> Vec<InOrderIndex> {
    block_positions
        .into_iter()
        .flat_map(|block_pos| partial_mmr.untrack(block_pos))
        .map(|(index, _)| index)
        .collect()
}

/// Returns the error for state sync data that was built from `block_from` when the client is at
/// `sync_height`.
fn sync_height_mismatch(block_from: BlockNumber, sync_height: BlockNumber) -> ClientError {
    StoreError::from(StaleUpdate::SyncHeightMismatch { block_from, sync_height }).into()
}

/// Client synchronization methods.
impl<AUTH> Client<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    // SYNC STATE
    // --------------------------------------------------------------------------------------------

    /// Returns the block number of the last state sync block.
    pub async fn get_sync_height(&self) -> Result<BlockNumber, ClientError> {
        self.store.get_sync_height().await.map_err(Into::into)
    }

    /// Syncs the client's on-chain state with the current state of the Miden network and returns a
    /// [`SyncSummary`] corresponding to the local state update.
    ///
    /// Does **not** fetch private notes from the Note Transport Layer. Use [`Client::sync_state`]
    /// for the combined sync, or call [`Client::sync_note_transport`] separately.
    ///
    /// Fetches everything from the node first ([`Client::fetch_chain_updates`] and
    /// [`StateSync::fetch_nullifiers`]), then applies the result with
    /// [`Client::apply_chain_updates`], which also caches the partial MMR and prunes irrelevant
    /// blocks according to the configured cadence.
    pub async fn sync_chain(&mut self) -> Result<SyncSummary, ClientError> {
        self.ensure_genesis_in_place().await?;
        self.ensure_rpc_limits_in_place().await?;

        let note_screener = self.note_screener();
        let state_sync = self.state_sync(&note_screener);
        let mut chain_sync_data = self.fetch_chain_updates(&state_sync).await?;

        note_screener.set_registered_code(chain_sync_data.registered_code());
        state_sync.derive_state_updates(&mut chain_sync_data).await?;
        state_sync.fetch_nullifiers(&mut chain_sync_data).await?;

        self.apply_chain_updates(&state_sync, chain_sync_data).await
    }

    /// Fetches the node's view of everything that changed since the client's chain tip, without
    /// storing anything or modifying the partial MMR.
    ///
    /// Builds the default sync input and runs [`StateSync::fetch_state`], then adds the account
    /// witnesses the registered accounts still need and the code that the code registry of the
    /// store does not hold. The state updates must be derived with
    /// [`StateSync::derive_state_updates`]. The nullifier check is not part of this: run
    /// [`StateSync::fetch_nullifiers`] on the result before applying it, so it can also cover
    /// transport-delivered notes another sync path fetched in the same call.
    pub async fn fetch_chain_updates(
        &self,
        state_sync: &StateSync,
    ) -> Result<ChainSyncData, ClientError> {
        let input = self.build_sync_input().await?;
        let block_header = self.get_latest_block_header().await?;

        let mut chain_sync_data = state_sync.fetch_state(&block_header, input).await?;
        self.collect_account_witnesses(&mut chain_sync_data).await?;
        chain_sync_data.code_registry_update = Box::pin(
            self.fetch_code_registry_update(&block_header, chain_sync_data.chain_tip_header()),
        )
        .await?;

        Ok(chain_sync_data)
    }

    /// Builds the [`StateSync`] driving one chain sync.
    ///
    /// Each `NoteObserver` owns its own per-sync state, so this must be called once per sync rather
    /// than shared; `with_note_observer` just attaches it.
    ///
    /// `note_screener` screens the notes of the sync. The caller keeps it to give it the code of
    /// the sync, see [`NoteScreener::set_registered_code`].
    fn state_sync(&self, note_screener: &NoteScreener) -> StateSync {
        StateSync::new(self.rpc_api.clone(), Arc::new(note_screener.clone()), self.tx_discard_delta)
            .with_note_observer(Arc::new(PswapChainObserver::new(self.store.clone())))
    }

    /// Verifies fetched chain data against the client's partial MMR and saves the resulting update
    /// to the store.
    ///
    /// [`StateSync::derive_state_updates`] and [`StateSync::fetch_nullifiers`] must have run on the
    /// data first. Also caches the partial MMR and prunes irrelevant blocks.
    ///
    /// # Errors
    ///
    /// Returns [`StaleUpdate::SyncHeightMismatch`] if the client no longer starts where the data
    /// was fetched from, which means another sync advanced the store in between and the data is
    /// stale.
    pub async fn apply_chain_updates(
        &mut self,
        state_sync: &StateSync,
        chain_sync_data: ChainSyncData,
    ) -> Result<SyncSummary, ClientError> {
        let mut partial_mmr = self.get_current_partial_mmr().await?;

        let sync_height = block_num_from_forest(&partial_mmr)?;
        if sync_height != chain_sync_data.block_from {
            return Err(sync_height_mismatch(chain_sync_data.block_from, sync_height));
        }

        let state_sync_update = StateSync::build_update(chain_sync_data, &mut partial_mmr)?;

        let sync_summary: SyncSummary = (&state_sync_update).into();
        // Post-sync observer hooks; run before persisting. Per-observer errors are logged, not
        // propagated.
        state_sync.run_apply_hooks(&state_sync_update).await?;

        info!("Applying changes to the store.");

        // Apply received and computed updates to the store
        self.store
            .apply_state_sync(state_sync_update)
            .await
            .map_err(ClientError::StoreError)?;
        // Cache MMR so pruning can reuse in-memory MMR.
        self.cache_partial_mmr(partial_mmr).await?;

        self.maybe_untrack_and_prune_irrelevant_blocks().await?;

        Ok(sync_summary)
    }

    /// Fetches private notes from the Note Transport Layer for the tracked note tags.
    ///
    /// Returns the IDs of notes imported in this call. No-op (returns an empty vec) if note
    /// transport is disabled. A failed request returns an error after the fetched notes are
    /// imported.
    pub async fn sync_note_transport(&mut self) -> Result<Vec<NoteId>, ClientError> {
        if !self.is_note_transport_enabled() {
            return Ok(Vec::new());
        }
        self.ensure_genesis_in_place().await?;

        let mut note_transport_update = self.fetch_note_transport_updates().await?;
        let fetch_error = note_transport_update.fetch_error.take();
        let (imported_ids, _) = self.apply_note_transport_update(note_transport_update).await?;
        if let Some(error) = fetch_error {
            return Err(error);
        }
        Ok(imported_ids)
    }

    /// Runs the full client sync: private notes from the Note Transport Layer and the client's
    /// on-chain state with the Miden node.
    ///
    /// The NTL and the node are fetched concurrently, and everything that writes runs sequentially
    /// afterwards:
    ///
    /// 1. Concurrently: the note transport fetch and [`Client::fetch_chain_updates`]. Only node and
    ///    NTL calls happen here, which is all that benefits from overlapping.
    /// 2. The transport writes, when its fetch succeeded, whose records are then tracked in the
    ///    chain sync's note updates.
    /// 3. [`StateSync::derive_state_updates`], which screens the node's notes against the store —
    ///    hence after step 2, so a transport-delivered note is recognised rather than discarded —
    ///    and applies a commitment reported this sync to those records.
    /// 4. [`StateSync::fetch_nullifiers`], covering the tracked notes *and* the transport-delivered
    ///    ones, so a note delivered and consumed in the same window is reported as consumed by this
    ///    call.
    /// 5. The chain update, written last: a nullified transport-delivered note is saved as an
    ///    update to the row step 2 inserts.
    ///
    /// A transport failure is logged and the chain sync continues. The notes of successful
    /// transport pages are imported, and the next sync reads the failed tags again. The sync sends
    /// no notes to the transport.
    pub async fn sync_state(&mut self) -> Result<SyncSummary, ClientError> {
        // Both fetch phases need genesis in place, and connecting here means the two concurrent
        // futures never race on the RPC client's lazy connect.
        self.ensure_genesis_in_place().await?;
        self.ensure_rpc_limits_in_place().await?;

        let note_screener = self.note_screener();
        let state_sync = self.state_sync(&note_screener);
        let (note_transport_update, chain_sync_data) = futures::join!(
            self.fetch_note_transport_updates(),
            self.fetch_chain_updates(&state_sync),
        );

        // An NTL failure does not end the sync
        let (new_private_notes, imported_notes) = match note_transport_update {
            Ok(note_transport_update) => {
                self.apply_note_transport_update(note_transport_update).await?
            },
            Err(err) => {
                warn!(?err, "note transport fetch failed; syncing the chain without it");
                (Vec::new(), Vec::new())
            },
        };

        let mut chain_sync_data = chain_sync_data?;

        // The chain sync built its note updates from a store snapshot taken before the import, so
        // the imported records are added here. Without them this sync has no record to apply its
        // verdicts to, and a note committed within this sync's own block range stays expected.
        let imported_notes =
            self.get_input_notes(NoteFilter::DetailsCommitments(imported_notes)).await?;
        chain_sync_data.note_updates.track_existing_input_notes(imported_notes);

        note_screener.set_registered_code(chain_sync_data.registered_code());
        state_sync.derive_state_updates(&mut chain_sync_data).await?;
        state_sync.fetch_nullifiers(&mut chain_sync_data).await?;

        let mut summary = self.apply_chain_updates(&state_sync, chain_sync_data).await?;
        summary.new_private_notes = new_private_notes;
        Ok(summary)
    }

    /// Returns the code that the code registry of the store needs to reach the code tree root of
    /// the chain tip, or `None` if the code registry already has this root.
    ///
    /// `current_header` is the header of the sync height of the store. `chain_tip_header` is the
    /// authenticated header that the sync advances to, or `None` if the client is at the chain tip.
    /// The store writes the code with the rest of the sync, and it rejects code that does not
    /// produce the code tree root of the chain tip.
    async fn fetch_code_registry_update(
        &self,
        current_header: &BlockHeader,
        chain_tip_header: Option<&BlockHeader>,
    ) -> Result<Option<CodeRegistryUpdate>, ClientError> {
        let target_header = chain_tip_header.unwrap_or(current_header);
        let target_root = target_header.code_tree_root();

        let mut local_root = self.store.get_code_tree_root().await?;
        if local_root == target_root {
            return Ok(None);
        }

        let mut code = Vec::new();
        let genesis_root = self.genesis_code_root(local_root).await?;
        if let Some(genesis_root) = genesis_root {
            code.extend(self.genesis_code.iter().cloned());
            local_root = genesis_root;
        }

        if local_root != target_root {
            // The block that has the code registry that `code` produces. The request includes the
            // genesis block if no known block has this registry.
            let block_from = if local_root == current_header.code_tree_root() {
                Some(current_header.block_num())
            } else {
                genesis_root.map(|_| BlockNumber::GENESIS)
            };
            code.extend(self.fetch_registered_code(block_from, target_header.block_num()).await?);
        }

        Ok(Some(CodeRegistryUpdate::new(code, target_root)))
    }

    /// Returns the code tree root of the genesis block if the client has genesis code and the code
    /// registry with root `local_root` is empty.
    ///
    /// Returns `None` if the registry is not empty or if the client has no genesis code.
    ///
    /// # Errors
    ///
    /// Returns [`ClientError::ChainValidationError`] if the genesis code of the client does not
    /// produce the code tree root of the genesis block header.
    async fn genesis_code_root(
        &self,
        local_root: CodeTreeRoot,
    ) -> Result<Option<CodeTreeRoot>, ClientError> {
        if self.genesis_code.is_empty() || local_root != <CodeTree>::default().root() {
            return Ok(None);
        }
        let Some((genesis_header, _)) =
            self.store.get_block_header_by_num(BlockNumber::GENESIS).await?
        else {
            return Ok(None);
        };

        let procedure_roots: BTreeSet<ProcedureRoot> = self
            .genesis_code
            .iter()
            .flat_map(|code| code.local_procedure_digests())
            .map(ProcedureRoot::from_raw)
            .collect();
        let genesis_root = genesis_header.code_tree_root();
        let code_produces_genesis_root = CodeTree::with_entries(procedure_roots)
            .is_ok_and(|code_tree| code_tree.root() == genesis_root);
        if !code_produces_genesis_root {
            return Err(ClientError::ChainValidationError(format!(
                "the genesis code of the client does not produce the code tree root \
                 {genesis_root} of the genesis block"
            )));
        }

        Ok(Some(genesis_root))
    }

    /// Returns the code that the blocks in `(block_from, block_to]` registered. `None` as
    /// `block_from` includes the genesis block.
    ///
    /// The node merges the code of a range into one patch. The node fails the request if this patch
    /// exceeds the limits of a block patch. This function then requests the two halves of the
    /// range. The code of one block is always in the limits.
    async fn fetch_registered_code(
        &self,
        block_from: Option<BlockNumber>,
        block_to: BlockNumber,
    ) -> Result<Vec<Arc<MastForest>>, ClientError> {
        let mut code = Vec::new();
        let mut ranges = vec![(block_from, block_to)];
        while let Some((block_from, block_to)) = ranges.pop() {
            match self.rpc_api.sync_code_registry(block_from, block_to).await {
                Ok(patch) => code.push(patch.mast().clone()),
                Err(err) => {
                    // TODO: split the range only on the error that reports a patch over the limits.
                    // The node reports an internal error for such a patch, and it has no error that
                    // identifies the cause.
                    let is_internal_error = matches!(
                        err,
                        RpcError::RequestError { error_kind: GrpcError::Internal, .. }
                    );
                    let Some(middle) =
                        split_block(block_from, block_to).filter(|_| is_internal_error)
                    else {
                        return Err(err.into());
                    };
                    ranges.push((Some(middle), block_to));
                    ranges.push((block_from, middle));
                },
            }
        }

        Ok(code)
    }

    /// Builds a default [`StateSyncInput`] from the current client state.
    ///
    /// This includes all tracked account headers, all unique note tags, all unspent input and
    /// output notes, and all uncommitted transactions.
    pub async fn build_sync_input(&self) -> Result<StateSyncInput, ClientError> {
        let accounts = self
            .store
            .get_account_headers()
            .await?
            .into_iter()
            .map(|(header, _status)| header)
            .collect();

        let note_tags = self.store.get_unique_note_tags().await?;

        let input_notes = self.store.get_input_notes(NoteFilter::Unspent).await?;
        let output_notes = self.store.get_output_notes(NoteFilter::Unspent).await?;

        let uncommitted_transactions =
            self.store.get_transactions(TransactionFilter::Uncommitted).await?;

        Ok(StateSyncInput {
            accounts,
            note_tags,
            input_notes,
            output_notes,
            uncommitted_transactions,
        })
    }

    /// Applies the state sync update to the store and prunes irrelevant blocks according to the
    /// configured cadence.
    ///
    /// See [`crate::Store::apply_state_sync()`] for what the update implies.
    ///
    /// # Errors
    ///
    /// Returns [`StaleUpdate::SyncHeightMismatch`] if the sync height of the store is not the block
    /// that the update was built from. The store is not changed.
    pub async fn apply_state_sync(&mut self, update: StateSyncUpdate) -> Result<(), ClientError> {
        let sync_height = self.store.get_sync_height().await?;
        if sync_height != update.block_from() {
            return Err(sync_height_mismatch(update.block_from(), sync_height));
        }

        self.store.apply_state_sync(update).await?;

        self.maybe_untrack_and_prune_irrelevant_blocks().await?;

        Ok(())
    }

    /// Prunes irrelevant blocks and their MMR authentication nodes according to the configured
    /// cadence.
    async fn maybe_untrack_and_prune_irrelevant_blocks(&mut self) -> Result<(), ClientError> {
        let Some(interval) = self.irrelevant_block_prune_interval else {
            return Ok(());
        };

        let sync_height = self.store.get_sync_height().await?;

        if let Some(last_prune_height) = self.last_irrelevant_block_prune_sync_height
            && sync_height < last_prune_height + interval
        {
            return Ok(());
        }

        self.untrack_and_prune_irrelevant_blocks().await?;
        self.last_irrelevant_block_prune_sync_height = Some(sync_height);

        Ok(())
    }

    /// Prunes irrelevant block data from the store.
    ///
    /// Identifies tracked blocks whose input notes have all been consumed, untracks them from the
    /// `PartialMmr` to determine which authentication nodes are no longer needed, then delegates to
    /// [`Store::untrack_and_prune_irrelevant_blocks`] to atomically remove the stale nodes, mark
    /// the blocks as irrelevant, and delete irrelevant block headers. Any caller of this function
    /// should've cached the `PartialMmr` beforehand.
    async fn untrack_and_prune_irrelevant_blocks(&mut self) -> Result<(), ClientError> {
        let tracked_blocks = self.store.get_tracked_block_header_numbers().await?;
        let to_untrack: Vec<usize> = if tracked_blocks.is_empty() {
            // Do not early-return: even without blocks to untrack, old irrelevant tip headers may
            // need pruning.
            Vec::new()
        } else {
            // Blocks that still have at least one unspent note need to stay tracked.
            let unspent_notes = self.store.get_input_notes(NoteFilter::Unspent).await?;
            let live_blocks: BTreeSet<usize> = unspent_notes
                .iter()
                .filter_map(|n| n.inclusion_proof().map(|p| p.location().block_num().as_usize()))
                .collect();

            tracked_blocks.difference(&live_blocks).copied().collect()
        };

        let mut blocks_to_untrack = Vec::new();
        let mut nodes_to_remove = Vec::new();
        let mut updated_partial_mmr = None;

        if !to_untrack.is_empty() {
            // Rebuild the PartialMmr and untrack each block to collect the authentication node
            // indices that are no longer needed by any remaining tracked leaf.
            let mut partial_mmr = self.get_current_partial_mmr().await?;
            nodes_to_remove = untrack_blocks(&mut partial_mmr, to_untrack.iter().copied());

            blocks_to_untrack = to_untrack
                .iter()
                .map(|&b| BlockNumber::from(u32::try_from(b).expect("block number fits in u32")))
                .collect();
            updated_partial_mmr = Some(partial_mmr);
        }

        // Store deletes stale auth nodes, marks blocks as irrelevant, and removes irrelevant block
        // headers. Old irrelevant tip headers may still need pruning.
        self.store
            .untrack_and_prune_irrelevant_blocks(&blocks_to_untrack, &nodes_to_remove)
            .await?;

        if let Some(partial_mmr) = updated_partial_mmr {
            self.cache_partial_mmr(partial_mmr).await?;
        }

        Ok(())
    }

    /// Ensures that the RPC limits are set in the RPC client. If not already cached, fetches them
    /// from the node and persists them in the store.
    pub async fn ensure_rpc_limits_in_place(&mut self) -> Result<(), ClientError> {
        if self.rpc_api.has_rpc_limits().is_some() {
            return Ok(());
        }

        let limits = self.rpc_api.get_rpc_limits().await?;
        self.store.set_rpc_limits(limits).await?;
        Ok(())
    }

    // ACCOUNT WITNESS PREFETCHING
    // --------------------------------------------------------------------------------------------

    /// Adds to `chain_sync_data` the account witness of every registered account the sync did not
    /// already fetch one for, so that all of them are stored with the rest of the update.
    ///
    /// Every account needs a witness at the new chain tip, whether or not its own state changed,
    /// since a witness breaks when any other account in the tree moves.
    ///
    /// # Errors
    ///
    /// Fails if any witness cannot be fetched or validated. A successful sync therefore leaves a
    /// witness at the sync height for every registered account.
    async fn collect_account_witnesses(
        &self,
        chain_sync_data: &mut ChainSyncData,
    ) -> Result<(), ClientError> {
        let account_ids = self.store.tracked_account_witnesses().await?;
        if account_ids.is_empty() {
            return Ok(());
        }

        // The header of the block the witnesses must open under. The sync only carries it when it
        // advanced; otherwise the client is already at that block and the store holds its header.
        let chain_tip_header = match chain_sync_data.chain_tip_header() {
            Some(header) => header.clone(),
            None => self.get_latest_block_header().await?,
        };

        let mut to_fetch = Vec::new();
        for account_id in account_ids {
            if chain_sync_data.account_updates.has_account_witness(account_id) {
                continue;
            }
            // The chain did not advance, so the client is already synced to the chain tip. A stored
            // witness is therefore already the witness for this block.
            if chain_sync_data.chain_tip_header().is_none()
                && self.store.get_account_witness(account_id).await?.is_some()
            {
                continue;
            }
            to_fetch.push(account_id);
        }

        // Bounded fan-out, under the same limit the sync uses for its own `get_account` requests.
        let header = &chain_tip_header;
        let witnesses: Vec<(AccountId, AccountWitness)> = futures::stream::iter(to_fetch)
            .map(|account_id| async move {
                let witness = self.fetch_account_witness(account_id, header).await?;
                Ok::<_, ClientError>((account_id, witness))
            })
            .buffered(MAX_CONCURRENT_ACCOUNT_FETCHES)
            .try_collect()
            .await?;

        for (id, witness) in witnesses {
            chain_sync_data.account_updates.insert_account_witness(id, witness);
        }

        Ok(())
    }

    /// Fetches a single account's witness at `chain_tip_header`'s block.
    async fn fetch_account_witness(
        &self,
        account_id: AccountId,
        chain_tip_header: &BlockHeader,
    ) -> Result<AccountWitness, ClientError> {
        let chain_tip = chain_tip_header.block_num();

        // The minimal request: no vault, no storage map entries, only the witness is wanted.
        let (proof_block_num, proof) = self
            .rpc_api
            .get_account(GetAccountRequest::new(account_id).at(AccountStateAt::Block(chain_tip)))
            .await?;

        if proof_block_num != chain_tip {
            return Err(ClientError::ChainValidationError(format!(
                "get_account returned a proof at block {proof_block_num}, expected {chain_tip}"
            )));
        }

        let (witness, _) = proof.into_parts();
        validate_account_witness(&witness, account_id, chain_tip_header)?;

        Ok(witness)
    }
}

// SYNC SUMMARY
// ================================================================================================

/// Contains stats about the sync operation.
#[derive(Debug, PartialEq)]
pub struct SyncSummary {
    /// Block number up to which the client has been synced.
    pub block_num: BlockNumber,
    /// IDs of new public notes that the client has received.
    pub new_public_notes: Vec<NoteId>,
    /// IDs of private notes imported from the Note Transport Layer in this sync. They are still
    /// `Expected` until observed on-chain.
    ///
    /// Only populated by [`Client::sync_state`]; [`Client::sync_chain`] always leaves this empty
    /// because it does not touch the Note Transport Layer.
    pub new_private_notes: Vec<NoteId>,
    /// IDs of tracked notes that have been committed.
    pub committed_notes: Vec<NoteId>,
    /// IDs of notes that have been consumed.
    pub consumed_notes: Vec<NoteId>,
    /// IDs of on-chain accounts that have been updated.
    pub updated_accounts: Vec<AccountId>,
    /// IDs of private accounts that have been locked.
    pub locked_accounts: Vec<AccountId>,
    /// IDs of committed transactions.
    pub committed_transactions: Vec<TransactionId>,
}

impl SyncSummary {
    pub fn new(
        block_num: BlockNumber,
        new_public_notes: Vec<NoteId>,
        new_private_notes: Vec<NoteId>,
        committed_notes: Vec<NoteId>,
        consumed_notes: Vec<NoteId>,
        updated_accounts: Vec<AccountId>,
        locked_accounts: Vec<AccountId>,
        committed_transactions: Vec<TransactionId>,
    ) -> Self {
        Self {
            block_num,
            new_public_notes,
            new_private_notes,
            committed_notes,
            consumed_notes,
            updated_accounts,
            locked_accounts,
            committed_transactions,
        }
    }

    pub fn new_empty(block_num: BlockNumber) -> Self {
        Self {
            block_num,
            new_public_notes: vec![],
            new_private_notes: vec![],
            committed_notes: vec![],
            consumed_notes: vec![],
            updated_accounts: vec![],
            locked_accounts: vec![],
            committed_transactions: vec![],
        }
    }

    pub fn is_empty(&self) -> bool {
        self.new_public_notes.is_empty()
            && self.new_private_notes.is_empty()
            && self.committed_notes.is_empty()
            && self.consumed_notes.is_empty()
            && self.updated_accounts.is_empty()
            && self.locked_accounts.is_empty()
            && self.committed_transactions.is_empty()
    }

    pub fn combine_with(&mut self, mut other: Self) {
        self.block_num = max(self.block_num, other.block_num);
        self.new_public_notes.append(&mut other.new_public_notes);
        self.new_private_notes.append(&mut other.new_private_notes);
        self.committed_notes.append(&mut other.committed_notes);
        self.consumed_notes.append(&mut other.consumed_notes);
        self.updated_accounts.append(&mut other.updated_accounts);
        self.locked_accounts.append(&mut other.locked_accounts);
        self.committed_transactions.append(&mut other.committed_transactions);
    }
}

// SERIALIZATION
// ================================================================================================

impl ProtobufValue for SyncSummary {
    type Message = proto::SyncSummary;

    fn to_proto(&self) -> Self::Message {
        let note_ids = |ids: &[NoteId]| ids.iter().map(Into::into).collect();

        Self::Message {
            block_num: Some(self.block_num.into()),
            new_public_notes: note_ids(&self.new_public_notes),
            new_private_notes: note_ids(&self.new_private_notes),
            committed_notes: note_ids(&self.committed_notes),
            consumed_notes: note_ids(&self.consumed_notes),
            updated_accounts: self.updated_accounts.iter().map(|id| (*id).into()).collect(),
            locked_accounts: self.locked_accounts.iter().map(|id| (*id).into()).collect(),
            committed_transactions: self.committed_transactions.iter().map(Into::into).collect(),
        }
    }

    fn from_proto(summary: Self::Message) -> Result<Self, ProtoDecodeError> {
        Ok(SyncSummary::new(
            required(summary.block_num, "sync summary", "block number")?.decode_and_verify()?,
            decode_all(summary.new_public_notes)?,
            decode_all(summary.new_private_notes)?,
            decode_all(summary.committed_notes)?,
            decode_all(summary.consumed_notes)?,
            decode_all(summary.updated_accounts)?,
            decode_all(summary.locked_accounts)?,
            decode_all(summary.committed_transactions)?,
        ))
    }
}

/// Returns the block that splits `(block_from, block_to]` into two ranges that each hold a block,
/// or `None` if the range holds less than two blocks. `None` as `block_from` includes the genesis
/// block.
fn split_block(block_from: Option<BlockNumber>, block_to: BlockNumber) -> Option<BlockNumber> {
    let first_block = block_from.map_or(0, |block_from| block_from.as_u32().saturating_add(1));
    let last_block = block_to.as_u32();

    (first_block < last_block)
        .then(|| BlockNumber::from(first_block + (last_block - first_block) / 2))
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_client_proto::{ProtoDecodeError, ProtobufValue, decode, encode};
    use miden_objects::proto::{note, primitives};
    use miden_protocol::Word;
    use miden_protocol::account::AccountId;
    use miden_protocol::block::BlockNumber;
    use miden_protocol::note::NoteId;
    use miden_protocol::testing::account_id::{
        ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE,
        ACCOUNT_ID_SENDER,
    };
    use miden_protocol::transaction::TransactionId;

    use super::{SyncSummary, split_block};

    #[test]
    fn split_block_returns_two_ranges_that_each_hold_a_block() {
        let block = |num: u32| BlockNumber::from(num);

        // The range holds one block.
        assert_eq!(split_block(None, block(0)), None);
        assert_eq!(split_block(Some(block(4)), block(5)), None);

        // The range holds two blocks.
        assert_eq!(split_block(None, block(1)), Some(block(0)));
        assert_eq!(split_block(Some(block(4)), block(6)), Some(block(5)));

        assert_eq!(split_block(Some(block(0)), block(9)), Some(block(5)));
    }

    fn sync_summary() -> SyncSummary {
        let note_id = |seed: u32| NoteId::from_raw(Word::from([seed, 0, 0, 0]));
        SyncSummary::new(
            BlockNumber::from(9u32),
            vec![note_id(1)],
            vec![note_id(2)],
            vec![note_id(3)],
            vec![note_id(4)],
            vec![AccountId::try_from(ACCOUNT_ID_REGULAR_PUBLIC_ACCOUNT_IMMUTABLE_CODE).unwrap()],
            vec![AccountId::try_from(ACCOUNT_ID_SENDER).unwrap()],
            vec![TransactionId::from_raw(Word::from([5u32, 0, 0, 0]))],
        )
    }

    /// Each list holds a different ID, so a field mix-up causes a mismatch.
    #[test]
    fn sync_summary_round_trips() {
        let summary = sync_summary();
        assert_eq!(decode::<SyncSummary>(&encode(&summary)).unwrap(), summary);
    }

    #[test]
    fn sync_summary_rejects_a_malformed_note_id() {
        let mut message = sync_summary().to_proto();
        message.committed_notes[0] = note::NoteId {
            id: Some(primitives::Word { encoded: vec![0; 31] }),
        };

        assert!(matches!(SyncSummary::from_proto(message), Err(ProtoDecodeError::Conversion(_))));
    }
}
