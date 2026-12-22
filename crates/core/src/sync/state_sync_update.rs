use alloc::collections::{BTreeMap, BTreeSet};
use alloc::sync::Arc;
use alloc::vec::Vec;

use miden_protocol::account::{Account, AccountHeader, AccountId, AccountPatch};
use miden_protocol::assembly::mast::MastForest;
use miden_protocol::block::account_tree::AccountWitness;
use miden_protocol::block::code_tree::CodeTreeRoot;
use miden_protocol::block::{BlockHeader, BlockNumber};
use miden_protocol::crypto::merkle::mmr::{InOrderIndex, MmrPeaks};
use miden_protocol::protocol_config::ProtocolConfig;
use miden_protocol::transaction::TransactionId;
use miden_protocol::{Felt, Word};

use crate::store::NoteUpdates;
use crate::transaction::{TransactionRecord, TransactionStatus};

// STATE SYNC UPDATE
// ================================================================================================

/// Contains all information needed to apply the update in the store after syncing with the node.
///
/// Immutable once built: `StateSync::sync_state` in the client assembles the individual trackers
/// and seals them into this type at the end of the sync pass. Use [`Self::from_parts`] to build one
/// directly.
pub struct StateSyncUpdate {
    /// The sync height of the client state that the update was built from.
    block_from: BlockNumber,
    /// The block number of the last block that was synced.
    block_num: BlockNumber,
    /// New blocks, authentication nodes and MMR peaks.
    partial_blockchain_updates: PartialBlockchainUpdates,
    /// New and updated notes to be upserted in the store.
    note_updates: NoteUpdates,
    /// Committed and discarded transactions after the sync.
    transaction_updates: TransactionUpdates,
    /// Public account updates and mismatched private accounts after the sync.
    account_updates: AccountUpdates,
    /// The protocol configuration active at `block_num`. The node sends it when the sync starts at
    /// genesis, or when the starting block and `block_num` commit to different configurations.
    protocol_config: Option<ProtocolConfig>,
    /// The code that the code registry of the store needs to reach the code tree root of
    /// `block_num`. It is `None` if the code registry is already at this root.
    code_registry_update: Option<CodeRegistryUpdate>,
}

impl StateSyncUpdate {
    /// Assembles an update from its constituent parts.
    ///
    /// `block_from` is the sync height of the client state that the update was built from.
    /// `block_num` is the last block that the update syncs. The two values are equal when the node
    /// reported no progress.
    pub fn from_parts(
        block_from: BlockNumber,
        block_num: BlockNumber,
        partial_blockchain_updates: PartialBlockchainUpdates,
        note_updates: NoteUpdates,
        transaction_updates: TransactionUpdates,
        account_updates: AccountUpdates,
        protocol_config: Option<ProtocolConfig>,
    ) -> Self {
        Self {
            block_from,
            block_num,
            partial_blockchain_updates,
            note_updates,
            transaction_updates,
            account_updates,
            protocol_config,
            code_registry_update: None,
        }
    }

    /// Sets the code that the store adds to its code registry with this update.
    #[must_use]
    pub fn with_code_registry_update(mut self, code_registry_update: CodeRegistryUpdate) -> Self {
        self.code_registry_update = Some(code_registry_update);
        self
    }

    /// Returns the sync height of the client state that the update was built from.
    ///
    /// The update is stale if the store is at a different sync height.
    pub fn block_from(&self) -> BlockNumber {
        self.block_from
    }

    /// Returns the block number of the last synced block.
    pub fn block_num(&self) -> BlockNumber {
        self.block_num
    }

    /// Returns the partial blockchain updates.
    pub fn partial_blockchain_updates(&self) -> &PartialBlockchainUpdates {
        &self.partial_blockchain_updates
    }

    /// Returns the note updates.
    pub fn note_updates(&self) -> &NoteUpdates {
        &self.note_updates
    }

    /// Returns the transaction updates.
    pub fn transaction_updates(&self) -> &TransactionUpdates {
        &self.transaction_updates
    }

    /// Returns the account updates.
    pub fn account_updates(&self) -> &AccountUpdates {
        &self.account_updates
    }

    /// Returns the protocol configuration the node sent with this sync, if any.
    pub fn protocol_config(&self) -> Option<&ProtocolConfig> {
        self.protocol_config.as_ref()
    }

    /// Returns the code that the store adds to its code registry with this update, if any.
    pub fn code_registry_update(&self) -> Option<&CodeRegistryUpdate> {
        self.code_registry_update.as_ref()
    }

    /// Decomposes this update into the parts that a store writes.
    ///
    /// The result does not include [`Self::block_from`].
    pub fn into_parts(
        self,
    ) -> (
        BlockNumber,
        PartialBlockchainUpdates,
        NoteUpdates,
        TransactionUpdates,
        AccountUpdates,
        Option<ProtocolConfig>,
        Option<CodeRegistryUpdate>,
    ) {
        (
            self.block_num,
            self.partial_blockchain_updates,
            self.note_updates,
            self.transaction_updates,
            self.account_updates,
            self.protocol_config,
            self.code_registry_update,
        )
    }
}

/// The code that a sync adds to the code registry of the store.
///
/// The code must be committed on-chain. A procedure that the code registry already holds keeps the
/// MAST forest that first registered it.
#[derive(Debug, Clone)]
pub struct CodeRegistryUpdate {
    /// The code to add. The code registry can already hold a part of it.
    code: Vec<Arc<MastForest>>,
    /// The code tree root of the code registry after the update.
    code_tree_root: CodeTreeRoot,
}

impl CodeRegistryUpdate {
    /// Creates an update that adds `code` to the code registry. `code_tree_root` is the code tree
    /// root of the block that the sync advances to.
    pub fn new(code: Vec<Arc<MastForest>>, code_tree_root: CodeTreeRoot) -> Self {
        Self { code, code_tree_root }
    }

    /// Returns the code to add to the code registry.
    pub fn code(&self) -> &[Arc<MastForest>] {
        &self.code
    }

    /// Returns the code tree root that the code registry must have after the update.
    pub fn code_tree_root(&self) -> CodeTreeRoot {
        self.code_tree_root
    }
}

/// Contains all the partial blockchain information that needs to be added in the client's store
/// after a sync: block headers, authentication nodes and the MMR peaks at the new sync height.
///
/// Insert-only: entries are staged once known to be worth keeping, never revised or removed.
#[derive(Debug, Clone, Default)]
pub struct PartialBlockchainUpdates {
    /// New block headers to be stored, keyed by block number. The value contains the block header
    /// and a flag indicating whether the block is relevant and should remain tracked.
    block_headers: BTreeMap<BlockNumber, (BlockHeader, bool)>,
    /// New authentication nodes that are meant to be stored in order to authenticate block headers.
    new_authentication_nodes: Vec<(InOrderIndex, Word)>,
    /// MMR peaks at the new sync height.
    pub new_peaks: MmrPeaks,
}

impl PartialBlockchainUpdates {
    /// Adds a block header to this [`PartialBlockchainUpdates`].
    ///
    /// On a repeated block number the `is_relevant` flag is OR-ed — the chain tip block may itself
    /// be relevant — so it only ever moves from `false` to `true`, matching
    /// [`Store::insert_block_header`](crate::store::Store::insert_block_header)'s one-way upgrade.
    pub fn insert(&mut self, block_header: BlockHeader, is_relevant: bool) {
        self.block_headers
            .entry(block_header.block_num())
            .and_modify(|(_, existing_is_relevant)| {
                *existing_is_relevant |= is_relevant;
            })
            .or_insert((block_header, is_relevant));
    }

    /// Stages authentication nodes for storage.
    ///
    /// Kept as one flat set rather than per-header, since tracked blocks' paths share internal
    /// nodes.
    pub fn extend_authentication_nodes(
        &mut self,
        nodes: impl IntoIterator<Item = (InOrderIndex, Word)>,
    ) {
        self.new_authentication_nodes.extend(nodes);
    }

    /// Returns the new block headers to be stored, along with a flag indicating whether each block
    /// is relevant and should remain tracked.
    pub fn block_headers(&self) -> impl Iterator<Item = &(BlockHeader, bool)> {
        self.block_headers.values()
    }

    /// Returns block headers that need to be persisted for this update.
    pub fn block_headers_to_store(
        &self,
        sync_height: BlockNumber,
    ) -> impl Iterator<Item = &(BlockHeader, bool)> {
        self.block_headers.values().filter(move |(header, is_relevant)| {
            *is_relevant
                || header.block_num() == BlockNumber::GENESIS
                || header.block_num() == sync_height
        })
    }

    /// Returns the new authentication nodes that are meant to be stored in order to authenticate
    /// block headers.
    pub fn new_authentication_nodes(&self) -> &[(InOrderIndex, Word)] {
        &self.new_authentication_nodes
    }
}

/// Transaction records that the store must write for one sync, and the account changes that follow
/// from them.
#[derive(Debug, Default)]
pub struct TransactionUpdates {
    committed: Vec<TransactionRecord>,
    discarded: Vec<TransactionRecord>,
    stale: Vec<TransactionRecord>,
    undone_account_states: Vec<(AccountId, Word)>,
    reapplied: Vec<TransactionId>,
}

impl TransactionUpdates {
    /// Collects the records that changed status in this sync. Each item is a record and the status
    /// that it had when the sync started.
    pub fn new(records: impl IntoIterator<Item = (TransactionRecord, TransactionStatus)>) -> Self {
        let mut updates = Self::default();
        for (record, initial_status) in records {
            if record.status == initial_status {
                continue;
            }

            // A transaction that does not change the account leaves nothing to undo.
            let was_applied = initial_status == TransactionStatus::Pending
                && record.details.init_account_state != record.details.final_account_state;
            let account_state = (record.details.account_id, record.details.final_account_state);

            match record.status {
                TransactionStatus::Committed { .. } => updates.committed.push(record),
                TransactionStatus::Discarded(_) => {
                    if was_applied {
                        updates.undone_account_states.push(account_state);
                    }
                    updates.discarded.push(record);
                },
                TransactionStatus::Stale => {
                    if was_applied {
                        updates.undone_account_states.push(account_state);
                    }
                    updates.stale.push(record);
                },
                TransactionStatus::Pending => {},
            }
        }
        updates
    }

    /// Removes the account states that the chain included from the states to undo. Two transactions
    /// can have the same final state, so the state of a discarded transaction can be valid.
    #[must_use]
    pub fn without_undo_of(mut self, included_states: &BTreeSet<(AccountId, Word)>) -> Self {
        self.undone_account_states.retain(|state| !included_states.contains(state));
        self
    }

    /// Sets the committed transactions whose account change the store must apply again, in order.
    #[must_use]
    pub fn with_reapplied_transactions(mut self, reapplied: Vec<TransactionId>) -> Self {
        self.reapplied = reapplied;
        self
    }

    /// Returns the transactions committed in this sync.
    pub fn committed_transactions(&self) -> impl Iterator<Item = &TransactionRecord> {
        self.committed.iter()
    }

    /// Returns the transactions discarded in this sync.
    pub fn discarded_transactions(&self) -> impl Iterator<Item = &TransactionRecord> {
        self.discarded.iter()
    }

    /// Returns the transactions that became stale in this sync.
    pub fn stale_transactions(&self) -> impl Iterator<Item = &TransactionRecord> {
        self.stale.iter()
    }

    /// Returns the account states that the store must undo. Each one is the final account state of
    /// a transaction that was applied to its account and is now stale or discarded.
    pub fn undone_account_states(&self) -> &[(AccountId, Word)] {
        &self.undone_account_states
    }

    /// Returns the transactions of private accounts that were stale and committed. The store must
    /// apply their account changes again, in order.
    pub fn reapplied_transactions(&self) -> &[TransactionId] {
        &self.reapplied
    }

    /// Returns the IDs of all transactions changed by this sync.
    pub fn updated_transaction_ids(&self) -> impl Iterator<Item = TransactionId> + '_ {
        self.committed.iter().chain(&self.discarded).chain(&self.stale).map(|tx| tx.id)
    }
}

// PUBLIC ACCOUNT UPDATE
// ================================================================================================

/// Update to a single tracked public account.
///
/// `StateSync` emits one of two variants depending on whether the node could return the account's
/// full state in a single response:
///
/// - [`PublicAccountUpdate::Full`] carries the new [`Account`] state directly (used when no storage
///   map is oversized and the vault fits in the response). The store applies it by replacing the
///   local state.
/// - [`PublicAccountUpdate::Patch`] carries the new account header plus the absolute
///   [`AccountPatch`] built from the node's incremental endpoints (`sync_storage_maps` and
///   `sync_account_vault`, used when any part of the account is oversized). The header is included
///   because the patch does not carry the final commitments.
#[derive(Debug, Clone)]
pub enum PublicAccountUpdate {
    /// The account fits in a single proof response — the new full state is carried as-is.
    Full(Account),
    /// The account is oversized in some dimension. The new state is described by the absolute
    /// patch, which advances the local state to `new_header`.
    Patch {
        /// The new account header after applying the patch.
        new_header: AccountHeader,
        /// The absolute patch to apply.
        patch: AccountPatch,
    },
}

impl PublicAccountUpdate {
    /// Returns the account ID for this update.
    pub fn id(&self) -> AccountId {
        match self {
            Self::Full(account) => account.id(),
            Self::Patch { new_header, .. } => new_header.id(),
        }
    }

    /// Returns the account nonce that this update advances the local state to.
    pub fn nonce(&self) -> Felt {
        match self {
            Self::Full(account) => account.nonce(),
            Self::Patch { new_header, .. } => new_header.nonce(),
        }
    }
}

// ACCOUNT UPDATES
// ================================================================================================

/// Contains account changes to apply to the store after a sync request.
#[derive(Debug, Clone, Default)]
#[allow(clippy::struct_field_names)]
pub struct AccountUpdates {
    /// Updated public accounts, either as full state replacements or incremental patches.
    updated_public_accounts: Vec<PublicAccountUpdate>,
    /// Account commitments received from the network that don't match the currently locally-tracked
    /// state of the private accounts.
    ///
    /// These updates may represent a stale account commitment (meaning that the latest local state
    /// hasn't been committed). If this is not the case, the account may be locked until the state
    /// is restored manually.
    mismatched_private_accounts: Vec<(AccountId, Word)>,
    /// Witnesses validated at the target block, for the accounts the sync queried anyway. Kept so
    /// that the witness refresh does not request them a second time.
    account_witnesses: Vec<(AccountId, AccountWitness)>,
}

impl AccountUpdates {
    /// Creates a new instance of `AccountUpdates`.
    pub fn new(
        updated_public_accounts: Vec<PublicAccountUpdate>,
        mismatched_private_accounts: Vec<(AccountId, Word)>,
    ) -> Self {
        Self {
            updated_public_accounts,
            mismatched_private_accounts,
            account_witnesses: Vec::new(),
        }
    }

    /// Attaches the account witnesses the sync validated at its target block.
    #[must_use]
    pub fn with_account_witnesses(
        mut self,
        account_witnesses: Vec<(AccountId, AccountWitness)>,
    ) -> Self {
        self.account_witnesses = account_witnesses;
        self
    }

    /// Returns the updated public accounts.
    pub fn updated_public_accounts(&self) -> &[PublicAccountUpdate] {
        &self.updated_public_accounts
    }

    /// Returns the mismatched private accounts.
    pub fn mismatched_private_accounts(&self) -> &[(AccountId, Word)] {
        &self.mismatched_private_accounts
    }

    /// Returns the account witnesses validated at the sync's target block.
    pub fn account_witnesses(&self) -> &[(AccountId, AccountWitness)] {
        &self.account_witnesses
    }
}
