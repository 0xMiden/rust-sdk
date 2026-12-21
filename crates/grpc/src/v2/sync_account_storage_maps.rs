use miden_client_core::errors::RpcError;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_protocol::Word;
use miden_protocol::account::{AccountId, StorageMapKey, StorageSlotName};
use miden_protocol::block::BlockNumber;

use super::SyncRange;
use crate::{GrpcClient, RpcStreamMethod, generated as proto};

/// Streams storage-map changes of a public account in a block range.
///
/// Items arrive in nondecreasing `last_updated_at` order. An item from a later block confirms that
/// all items from earlier blocks have arrived.
pub struct SyncAccountStorageMaps {
    /// The block range to scan.
    range: SyncRange,
    /// The public account to sync.
    account_id: AccountId,
    /// The `last_updated_at` block of the previous validated item.
    previous_block_num: Option<BlockNumber>,
}

/// One storage-map change emitted by [`SyncAccountStorageMaps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StorageMapChange {
    /// Sets `key` to `value` at the target block. A zero word deletes the key.
    EntryUpdate { key: StorageMapKey, value: Word },
    /// Discards all cached entries for the slot.
    MapRemoved,
}

/// One item emitted by [`SyncAccountStorageMaps`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StorageMapUpdate {
    /// The storage map slot that changed.
    pub slot_name: StorageSlotName,
    /// The block that recorded this change.
    pub last_updated_at: BlockNumber,
    /// The change to apply to the slot.
    pub change: StorageMapChange,
}

impl SyncAccountStorageMaps {
    /// Returns a stream request for the storage-map updates of `account_id` in `range`.
    pub fn new(range: SyncRange, account_id: AccountId) -> Self {
        Self {
            range,
            account_id,
            previous_block_num: None,
        }
    }

    /// Decodes one item of the `SyncAccountStorageMaps` stream.
    pub(crate) fn decode(
        response: proto::node::v2::SyncAccountStorageMapsResponse,
    ) -> Result<StorageMapUpdate, RpcError> {
        let slot_name = StorageSlotName::new(response.slot_name)
            .map_err(|err| RpcError::InvalidResponse(err.to_string()))?;

        let change = match response.change.ok_or(RpcError::ExpectedDataMissing(
            "SyncAccountStorageMapsResponse.change".to_string(),
        ))? {
            proto::node::v2::sync_account_storage_maps_response::Change::EntryUpdate(entry) => {
                let key = Word::try_from(entry.key.ok_or(RpcError::ExpectedDataMissing(
                    "SyncAccountStorageMapsResponse.entry_update.key".to_string(),
                ))?)
                .map(StorageMapKey::new)?;
                let value: Word = entry
                    .value
                    .ok_or(RpcError::ExpectedDataMissing(
                        "SyncAccountStorageMapsResponse.entry_update.value".to_string(),
                    ))?
                    .try_into()?;
                StorageMapChange::EntryUpdate { key, value }
            },
            proto::node::v2::sync_account_storage_maps_response::Change::MapRemoved(_) => {
                StorageMapChange::MapRemoved
            },
        };

        Ok(StorageMapUpdate {
            slot_name,
            last_updated_at: BlockNumber::from(response.last_updated_at),
            change,
        })
    }
}

impl RpcStreamMethod for SyncAccountStorageMaps {
    type Item = StorageMapUpdate;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::SyncAccountStorageMapsRequest {
            range: Some(self.range.into()),
            account_id: Some(self.account_id.into()),
        };

        client
            .open_v2_stream(
                RpcEndpoint::SyncStorageMaps,
                move |mut rpc_api| async move {
                    rpc_api.v2.sync_account_storage_maps(request).await
                },
                Self::decode,
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        if !self.range.contains(item.last_updated_at) {
            return Err(RpcError::InvalidResponse(format!(
                "node sent storage map update at block {} outside requested range ({:?}, {}]",
                item.last_updated_at,
                self.range.from_block_exclusive,
                self.range.to_block_inclusive,
            )));
        }

        if let Some(previous) = self.previous_block_num
            && item.last_updated_at < previous
        {
            return Err(RpcError::InvalidResponse(format!(
                "node sent storage map update at block {} after block {previous}",
                item.last_updated_at
            )));
        }

        self.previous_block_num = Some(item.last_updated_at);
        Ok(())
    }
}
