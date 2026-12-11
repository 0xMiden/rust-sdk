use miden_client_core::errors::RpcError;
use miden_client_core::rpc::{RpcEndpoint, RpcStream};
use miden_objects::DecodeMessageExt;
use miden_protocol::Word;
use miden_protocol::account::AccountId;
use miden_protocol::asset::{Asset, AssetId};
use miden_protocol::block::BlockNumber;

use super::SyncRange;
use crate::{GrpcClient, RpcStreamMethod, generated as proto};

/// Streams the final value of each vault key of a public account that changed in a block range.
///
/// Items arrive in nondecreasing `last_updated_at` order. An item from a later block confirms that
/// all items from earlier blocks have arrived.
pub struct SyncAccountVault {
    /// The block range to scan.
    range: SyncRange,
    /// The public account to sync.
    account_id: AccountId,
    /// The `last_updated_at` block of the previous validated item.
    previous_block_num: Option<BlockNumber>,
}

/// The value of one vault key at the target block of [`SyncAccountVault`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AccountVaultUpdate {
    /// The vault key that changed.
    pub asset_id: AssetId,
    /// The asset at the target block, or `None` when the account removed it.
    pub asset: Option<Asset>,
    /// The last block that set or removed this key.
    pub last_updated_at: BlockNumber,
}

impl SyncAccountVault {
    /// Returns a stream request for the vault updates of `account_id` in `range`.
    pub fn new(range: SyncRange, account_id: AccountId) -> Self {
        Self {
            range,
            account_id,
            previous_block_num: None,
        }
    }

    /// Decodes one item of the `SyncAccountVault` stream.
    pub(crate) fn decode(
        response: proto::node::v2::SyncAccountVaultResponse,
    ) -> Result<AccountVaultUpdate, RpcError> {
        let vault_key: Word = response
            .vault_key
            .ok_or(RpcError::ExpectedDataMissing("SyncAccountVaultResponse.vault_key".to_string()))?
            .try_into()?;
        let asset_id = AssetId::try_from(vault_key)
            .map_err(|err| RpcError::InvalidResponse(err.to_string()))?;

        let asset: Option<Asset> =
            response.asset.map(DecodeMessageExt::decode_and_verify).transpose()?;
        if let Some(ref asset) = asset
            && asset.id() != asset_id
        {
            return Err(RpcError::InvalidResponse(
                "account vault update returned mismatched asset key".to_string(),
            ));
        }

        Ok(AccountVaultUpdate {
            asset_id,
            asset,
            last_updated_at: BlockNumber::from(response.last_updated_at),
        })
    }
}

impl RpcStreamMethod for SyncAccountVault {
    type Item = AccountVaultUpdate;

    async fn open(&self, client: &GrpcClient) -> Result<RpcStream<Self::Item>, RpcError> {
        let request = proto::node::v2::SyncAccountVaultRequest {
            range: Some(self.range.into()),
            account_id: Some(self.account_id.into()),
        };

        client
            .open_v2_stream(
                RpcEndpoint::SyncAccountVault,
                move |mut rpc_api| async move { rpc_api.v2.sync_account_vault(request).await },
                Self::decode,
            )
            .await
    }

    fn validate(&mut self, item: &Self::Item) -> Result<(), RpcError> {
        if !self.range.contains(item.last_updated_at) {
            return Err(RpcError::InvalidResponse(format!(
                "node sent vault update at block {} outside requested range ({:?}, {}]",
                item.last_updated_at,
                self.range.from_block_exclusive,
                self.range.to_block_inclusive,
            )));
        }

        if let Some(previous) = self.previous_block_num
            && item.last_updated_at < previous
        {
            return Err(RpcError::InvalidResponse(format!(
                "node sent vault update at block {} after block {previous}",
                item.last_updated_at
            )));
        }

        self.previous_block_num = Some(item.last_updated_at);
        Ok(())
    }
}
