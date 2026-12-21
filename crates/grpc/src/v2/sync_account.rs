use std::collections::BTreeMap;

use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::account::StorageMapEntry;
use miden_objects::DecodeMessageExt;
use miden_protocol::Word;
use miden_protocol::account::{AccountId, StorageMapKey, StorageSlotName};
use miden_protocol::asset::{Asset, AssetId};

use super::SyncRange;
use crate::generated::node::v2::sync_account_response::Update;
use crate::node_errors::is_account_too_large;
use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches the storage map entries and the assets of a public account in one response.
///
/// A range without a lower bound requests a snapshot. A range with a lower bound requests the
/// changes after that block, and the node can answer with a snapshot.
///
/// The node sends the headers of the account with [`GetAccountInfos`](super::GetAccountInfos).
pub struct SyncAccount {
    /// The public account to sync.
    pub account_id: AccountId,
    /// The block range to sync.
    pub range: SyncRange,
}

/// The storage map entries and the assets of an account.
#[derive(Debug, Clone, Default)]
pub struct AccountContents {
    /// The entries of each storage map, by slot name. In a delta, an entry with an empty value
    /// removes the key.
    pub maps: BTreeMap<StorageSlotName, Vec<StorageMapEntry>>,
    /// The assets, by asset ID. In a delta, `None` removes the asset.
    pub vault: BTreeMap<AssetId, Option<Asset>>,
}

/// The response to [`SyncAccount`].
#[derive(Debug, Clone)]
pub enum AccountSync {
    /// All storage map entries and all assets of the account at the target block. A map slot of the
    /// storage header without entries is an empty map.
    Snapshot(AccountContents),
    /// The storage map entries and the assets that changed in the range, with their values at the
    /// target block.
    Delta(AccountContents),
    /// The account holds more entries than the node sends in one response.
    /// [`SyncAccountStorageMaps`](super::SyncAccountStorageMaps) and
    /// [`SyncAccountVault`](super::SyncAccountVault) sync an account of this size.
    TooLarge,
}

impl RpcMethod for SyncAccount {
    type Output = AccountSync;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::SyncAccountRequest {
            account_id: Some(self.account_id.into()),
            range: Some(self.range.into()),
        };
        let response = client
            .send_v2_with_retry(RpcEndpoint::SyncAccount, |mut api| async move {
                match api.v2.sync_account(request).await {
                    // The retry policy repeats a call that fails with this status code. The size of
                    // the account does not change between the calls.
                    Err(status) if is_account_too_large(&status) => Ok(tonic::Response::new(None)),
                    result => result.map(|response| response.map(Some)),
                }
            })
            .await?
            .into_inner();
        let Some(response) = response else {
            return Ok(AccountSync::TooLarge);
        };
        verify_block_num(Some(self.range.to_block_inclusive), response.block_num.into())?;

        match response.update {
            Some(Update::Snapshot(contents)) => contents.try_into().map(AccountSync::Snapshot),
            Some(Update::Delta(contents)) => contents.try_into().map(AccountSync::Delta),
            None => Err(RpcError::ExpectedDataMissing("SyncAccountResponse.update".into())),
        }
    }

    fn validate(&self, _output: &Self::Output) -> Result<(), RpcError> {
        Ok(())
    }
}

impl TryFrom<proto::node::v2::AccountContents> for AccountContents {
    type Error = RpcError;

    fn try_from(contents: proto::node::v2::AccountContents) -> Result<Self, Self::Error> {
        let mut maps = BTreeMap::new();
        for map in contents.maps {
            let slot_name = StorageSlotName::new(map.slot_name)
                .map_err(|err| RpcError::InvalidResponse(err.to_string()))?;
            let entries = map
                .entries
                .into_iter()
                .map(|entry| {
                    let key: Word = entry
                        .key
                        .ok_or(RpcError::ExpectedDataMissing("StorageMapEntry.key".into()))?
                        .try_into()?;
                    let value: Word = entry
                        .value
                        .ok_or(RpcError::ExpectedDataMissing("StorageMapEntry.value".into()))?
                        .try_into()?;
                    Ok(StorageMapEntry { key: StorageMapKey::new(key), value })
                })
                .collect::<Result<Vec<_>, RpcError>>()?;
            if maps.insert(slot_name, entries).is_some() {
                return Err(RpcError::InvalidResponse(
                    "node returned a storage map more than once".into(),
                ));
            }
        }

        let mut vault = BTreeMap::new();
        for entry in contents.vault {
            let asset_id: AssetId = entry
                .asset_id
                .ok_or(RpcError::ExpectedDataMissing("VaultEntry.asset_id".into()))?
                .decode_and_verify()?;
            let asset: Option<Asset> =
                entry.asset.map(DecodeMessageExt::decode_and_verify).transpose()?;
            if asset.is_some_and(|asset| asset.id() != asset_id) {
                return Err(RpcError::InvalidResponse(
                    "node returned an asset with a mismatched asset ID".into(),
                ));
            }
            if vault.insert(asset_id, asset).is_some() {
                return Err(RpcError::InvalidResponse(
                    "node returned an asset ID more than once".into(),
                ));
            }
        }

        Ok(Self { maps, vault })
    }
}
