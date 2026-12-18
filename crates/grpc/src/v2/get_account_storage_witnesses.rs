use miden_client_core::errors::RpcError;
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::account::{AccountStorageMapDetails, StorageMapEntries};
use miden_objects::DecodeMessageExt;
use miden_protocol::Word;
use miden_protocol::account::{AccountId, StorageMapKey, StorageSlotName};
use miden_protocol::block::BlockNumber;
use miden_protocol::crypto::merkle::smt::PartialSmt;

use crate::generated::node::v2::get_account_storage_witnesses_request::MapQuery;
use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod, generated as proto};

/// Fetches proofs for keys of the storage maps of a public account at a block.
///
/// A proof also covers a requested key that the map does not hold.
pub struct GetAccountStorageWitnesses<'a> {
    /// The public account to read.
    pub account_id: AccountId,
    /// The block to read the account at.
    pub block_num: BlockNumber,
    /// The map slots and the keys to prove in each one. The slots must be distinct, and so must the
    /// keys of a slot.
    pub maps: &'a [(StorageSlotName, Vec<StorageMapKey>)],
}

impl RpcMethod for GetAccountStorageWitnesses<'_> {
    /// One [`StorageMapEntries::PartialMap`] per requested slot, in the order of the request.
    type Output = Vec<AccountStorageMapDetails>;

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let request = proto::node::v2::GetAccountStorageWitnessesRequest {
            account_id: Some(self.account_id.into()),
            block_num: self.block_num.as_u32(),
            maps: self
                .maps
                .iter()
                .map(|(slot_name, keys)| MapQuery {
                    slot_name: slot_name.to_string(),
                    keys: keys.iter().map(|key| Word::from(*key).into()).collect(),
                })
                .collect(),
        };
        let response = client
            .send_v2_with_retry(RpcEndpoint::GetAccountStorageWitnesses, |mut api| {
                let request = request.clone();
                async move { api.v2.get_account_storage_witnesses(request).await }
            })
            .await?
            .into_inner();
        verify_block_num(Some(self.block_num), response.block_num.into())?;

        if response.maps.len() != self.maps.len() {
            return Err(RpcError::InvalidResponse(format!(
                "node returned {} storage map witnesses but {} were requested",
                response.maps.len(),
                self.maps.len(),
            )));
        }

        response
            .maps
            .into_iter()
            .zip(self.maps)
            .map(|(witness, (slot_name, keys))| {
                if witness.slot_name != slot_name.as_str() {
                    return Err(RpcError::InvalidResponse(format!(
                        "node returned the storage map witness of slot '{}' but '{slot_name}' was \
                         requested",
                        witness.slot_name,
                    )));
                }
                let partial_smt: PartialSmt = witness
                    .map
                    .ok_or_else(|| RpcError::ExpectedDataMissing("MapWitness.map".into()))?
                    .decode_and_verify()?;

                Ok(AccountStorageMapDetails {
                    slot_name: slot_name.clone(),
                    entries: StorageMapEntries::PartialMap { map_keys: keys.clone(), partial_smt },
                })
            })
            .collect()
    }

    fn validate(&self, maps: &Self::Output) -> Result<(), RpcError> {
        for map_details in maps {
            let StorageMapEntries::PartialMap { map_keys, partial_smt } = &map_details.entries
            else {
                continue;
            };
            // The response sends the values only inside the tree. A key that the tree does not
            // track has no value.
            for key in map_keys {
                partial_smt.get_value(&key.hash().as_word()).map_err(|_| {
                    RpcError::InvalidResponse(format!(
                        "storage map witness for slot '{}' does not track key {}",
                        map_details.slot_name,
                        key.to_hex(),
                    ))
                })?;
            }
        }
        Ok(())
    }
}
