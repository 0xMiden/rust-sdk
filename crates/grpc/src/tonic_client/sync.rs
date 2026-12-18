//! The sync methods of [`NodeRpcClient`](miden_client_core::rpc::NodeRpcClient) over the streams of
//! the `miden.node.v2` API.
//!
//! Each method reads a stream to its end and returns the collected result. A stream that fails
//! gives no result.

use std::collections::{BTreeMap, BTreeSet};

use futures::{StreamExt, TryStreamExt};
use miden_client_core::errors::RpcError;
use miden_client_core::rpc::domain::account_vault::AccountVaultInfo;
use miden_client_core::rpc::domain::note::SyncNotesBlock;
use miden_client_core::rpc::domain::nullifier::NullifierUpdate;
use miden_client_core::rpc::domain::storage_map::StorageMapInfo;
use miden_client_core::rpc::domain::transaction::TransactionRecord;
use miden_protocol::account::{
    AccountId,
    AccountVaultPatch,
    StorageMapPatchEntries,
    StorageSlotName,
};
use miden_protocol::block::BlockNumber;
use miden_protocol::note::NoteTag;

use super::GrpcClient;
use crate::v2;

/// Returns the range that holds the blocks from `block_from` to `block_to`, both inclusive.
fn sync_range(block_from: BlockNumber, block_to: BlockNumber) -> v2::SyncRange {
    let from_block_exclusive = block_from.as_u32().checked_sub(1).map(BlockNumber::from);
    v2::SyncRange::new(from_block_exclusive, block_to)
}

impl GrpcClient {
    /// Fetches the blocks from `block_from` to `block_to` that hold a note with one of the tags.
    pub(super) async fn sync_notes_v2(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        note_tags: &BTreeSet<NoteTag>,
    ) -> Result<Vec<SyncNotesBlock>, RpcError> {
        if note_tags.is_empty() {
            return Ok(Vec::new());
        }

        let limits = self.get_v2_limits().await?;
        let range = sync_range(block_from, block_to);
        let tags: Vec<NoteTag> = note_tags.iter().copied().collect();

        // A block can hold notes whose tags are in different chunks, so more than one stream can
        // send the same block.
        let mut blocks: BTreeMap<BlockNumber, SyncNotesBlock> = BTreeMap::new();
        for chunk in tags.chunks(limits.note_tags_limit as usize) {
            let mut items = self
                .subscribe(v2::SyncNotes::new(range, chunk.iter().copied().collect()))
                .await?;
            let mut current_block_num = None;

            while let Some(item) = items.next().await {
                match item? {
                    v2::SyncNotesItem::Block(block) => {
                        let block_num = block.block_header.block_num();
                        blocks.entry(block_num).or_insert_with(|| SyncNotesBlock {
                            block_header: block.block_header,
                            mmr_path: block.mmr_path,
                            notes: BTreeMap::new(),
                        });
                        current_block_num = Some(block_num);
                    },
                    v2::SyncNotesItem::Note(record) => {
                        let block = current_block_num
                            .and_then(|block_num| blocks.get_mut(&block_num))
                            .ok_or_else(|| {
                                RpcError::InvalidResponse(
                                    "node sent a note before its block frame".into(),
                                )
                            })?;
                        block.notes.entry(*record.note.note_id()).or_insert(record.note);
                    },
                }
            }
        }

        Ok(blocks.into_values().collect())
    }

    /// Fetches the nullifiers with one of the prefixes that the blocks from `block_from` to
    /// `block_to` created.
    pub(super) async fn sync_nullifiers_v2(
        &self,
        prefixes: &[u16],
        block_from: BlockNumber,
        block_to: BlockNumber,
    ) -> Result<Vec<NullifierUpdate>, RpcError> {
        let limits = self.get_v2_limits().await?;
        let range = sync_range(block_from, block_to);

        let mut nullifiers = BTreeSet::new();
        for chunk in prefixes.chunks(limits.nullifiers_limit as usize) {
            let updates: Vec<NullifierUpdate> = self
                .subscribe(v2::SyncNullifiers::new(range, chunk.to_vec()))
                .await?
                .try_collect()
                .await?;
            nullifiers.extend(updates);
        }

        Ok(nullifiers.into_iter().collect())
    }

    /// Fetches the transactions of the accounts in the blocks from `block_from` to `block_to`.
    pub(super) async fn sync_transactions_v2(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        account_ids: &[AccountId],
    ) -> Result<Vec<TransactionRecord>, RpcError> {
        if account_ids.is_empty() {
            return Ok(Vec::new());
        }

        let limits = self.get_v2_limits().await?;
        let range = sync_range(block_from, block_to);

        let mut transactions = Vec::new();
        for chunk in account_ids.chunks(limits.account_ids_limit as usize) {
            let records: Vec<TransactionRecord> = self
                .subscribe(v2::SyncTransactions::new(range, chunk.to_vec()))
                .await?
                .try_collect()
                .await?;
            transactions.extend(records);
        }

        Ok(transactions)
    }

    /// Fetches the storage map entries of a public account that changed in the blocks from
    /// `block_from` to `block_to`. Each entry holds its value at `block_to`.
    pub(super) async fn sync_storage_maps_v2(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        account_id: AccountId,
    ) -> Result<StorageMapInfo, RpcError> {
        let range = sync_range(block_from, block_to);
        let mut updates =
            self.subscribe(v2::SyncAccountStorageMaps::new(range, account_id)).await?;

        // The stream sends the changes in block order, so the last value of a key is its value at
        // `block_to`.
        let mut map_entries: BTreeMap<StorageSlotName, StorageMapPatchEntries> = BTreeMap::new();
        while let Some(update) = updates.next().await {
            let v2::StorageMapUpdate { slot_name, change, .. } = update?;
            match change {
                v2::StorageMapChange::EntryUpdate { key, value } => {
                    map_entries.entry(slot_name).or_default().insert(key, value);
                },
                // TODO: report the removal to the caller. The result holds only the entries that
                // the stream sends after the removal, so a caller that applies it to older entries
                // keeps the keys that the removal deleted.
                v2::StorageMapChange::MapRemoved => {
                    map_entries.remove(&slot_name);
                },
            }
        }

        Ok(StorageMapInfo {
            chain_tip: block_to,
            block_number: block_to,
            map_entries,
        })
    }

    /// Fetches the assets of a public account that changed in the blocks from `block_from` to
    /// `block_to`. Each asset holds its value at `block_to`.
    pub(super) async fn sync_account_vault_v2(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        account_id: AccountId,
    ) -> Result<AccountVaultInfo, RpcError> {
        let range = sync_range(block_from, block_to);
        let mut updates = self.subscribe(v2::SyncAccountVault::new(range, account_id)).await?;

        let mut vault_patch = AccountVaultPatch::default();
        while let Some(update) = updates.next().await {
            let v2::AccountVaultUpdate { asset_id, asset, .. } = update?;
            match asset {
                Some(asset) => vault_patch.insert_asset(asset),
                None => vault_patch.remove_asset(asset_id),
            }
        }

        Ok(AccountVaultInfo {
            chain_tip: block_to,
            block_number: block_to,
            vault_patch,
        })
    }
}
