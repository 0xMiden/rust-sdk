//! The parts of [`NodeRpcClient::get_account`](miden_client_core::rpc::NodeRpcClient::get_account)
//! over the `miden.node.v2` API.

use std::collections::BTreeMap;
use std::sync::Arc;

use miden_client_core::errors::node::{EndpointError, GetAccountError};
use miden_client_core::errors::{GrpcError, RpcError};
use miden_client_core::rpc::RpcEndpoint;
use miden_client_core::rpc::domain::account::{
    AccountStorageMapDetails,
    AccountVaultDetails,
    StorageMapEntries,
    StorageMapEntry,
    StorageMapFetch,
    VaultFetch,
};
use miden_protocol::Word;
use miden_protocol::account::{
    AccountCode,
    AccountId,
    AccountProcedureRoot,
    AccountStorageHeader,
    StorageMapKey,
    StorageSlotName,
    StorageSlotType,
};
use miden_protocol::assembly::mast::{ExternalNodeBuilder, MastForest, MastNode, MastNodeId};
use miden_protocol::asset::{Asset, AssetId, PartialVault};
use miden_protocol::block::BlockNumber;
use miden_protocol::utils::IndexVec;
use miden_protocol::vm::AdviceMap;

use super::GrpcClient;
use crate::v2::{
    AccountContents,
    AccountSync,
    GetAccountStorageWitnesses,
    GetAccountVaultWitnesses,
    SyncAccount,
    SyncRange,
};

/// Returns all storage map entries and all assets of the account at `block_num`. Returns `None` for
/// an account that is over the entry limit of the node.
pub(super) async fn fetch_snapshot(
    client: &GrpcClient,
    account_id: AccountId,
    block_num: BlockNumber,
) -> Result<Option<AccountContents>, RpcError> {
    let range = SyncRange::new(None, block_num);
    match client.call(SyncAccount { account_id, range }).await? {
        AccountSync::Snapshot(contents) => Ok(Some(contents)),
        AccountSync::TooLarge => Ok(None),
        AccountSync::Delta(_) => {
            Err(RpcError::InvalidResponse("node returned a delta for a snapshot request".into()))
        },
    }
}

/// Returns the vault details that answer `vault_fetch`.
///
/// `assets` holds all assets of the account. `None` stands for an account that is over the entry
/// limit of the node, or for a request that does not ask for all assets.
pub(super) async fn fetch_vault_details(
    client: &GrpcClient,
    account_id: AccountId,
    block_num: BlockNumber,
    vault_root: Word,
    vault_fetch: &VaultFetch,
    assets: Option<BTreeMap<AssetId, Option<Asset>>>,
) -> Result<AccountVaultDetails, RpcError> {
    Ok(match vault_fetch {
        VaultFetch::Skip => AccountVaultDetails::Assets(Vec::new()),
        VaultFetch::IfChangedFrom(root) if *root == vault_root => {
            AccountVaultDetails::Assets(Vec::new())
        },
        VaultFetch::Always | VaultFetch::IfChangedFrom(_) => match assets {
            Some(assets) => AccountVaultDetails::Assets(
                assets.into_values().collect::<Option<Vec<_>>>().ok_or_else(|| {
                    RpcError::InvalidResponse(
                        "node returned a snapshot with a removed asset".into(),
                    )
                })?,
            ),
            None => AccountVaultDetails::TooManyAssets,
        },
        // The node does not prove an empty list of assets.
        VaultFetch::Assets(asset_ids) if asset_ids.is_empty() => {
            AccountVaultDetails::Partial(PartialVault::new(vault_root))
        },
        VaultFetch::Assets(asset_ids) => {
            let asset_ids: Vec<_> = asset_ids.iter().copied().collect();
            AccountVaultDetails::Partial(
                client
                    .call(GetAccountVaultWitnesses {
                        account_id,
                        block_num,
                        asset_ids: &asset_ids,
                    })
                    .await?,
            )
        },
    })
}

/// Returns `true` if `storage` asks for all entries of a storage map.
pub(super) fn requests_all_entries(
    storage_header: &AccountStorageHeader,
    storage: &StorageMapFetch,
) -> bool {
    match storage {
        StorageMapFetch::Skip => false,
        StorageMapFetch::All => {
            storage_header.slots().any(|slot| slot.slot_type() == StorageSlotType::Map)
        },
        StorageMapFetch::Slots(requirements) => {
            requirements.inner().iter().any(|(_, keys)| keys.is_empty())
        },
    }
}

/// Returns the map details that answer `storage`.
///
/// A slot with keys gets a proof for these keys. A slot without keys stands for all entries of the
/// map, which come from `maps`. `maps` holds the entries of the maps that are not empty. `None`
/// stands for an account that is over the entry limit of the node.
pub(super) async fn fetch_map_details(
    client: &GrpcClient,
    account_id: AccountId,
    block_num: BlockNumber,
    storage_header: &AccountStorageHeader,
    storage: &StorageMapFetch,
    mut maps: Option<BTreeMap<StorageSlotName, Vec<StorageMapEntry>>>,
) -> Result<Vec<AccountStorageMapDetails>, RpcError> {
    let mut all_entries = |slot_name: StorageSlotName| {
        let entries = match &mut maps {
            Some(maps) => {
                StorageMapEntries::AllEntries(maps.remove(&slot_name).unwrap_or_default())
            },
            None => StorageMapEntries::LimitExceeded,
        };
        AccountStorageMapDetails { slot_name, entries }
    };

    let requirements = match storage {
        StorageMapFetch::Skip => return Ok(Vec::new()),
        StorageMapFetch::All => {
            return Ok(storage_header
                .slots()
                .filter(|slot| slot.slot_type() == StorageSlotType::Map)
                .map(|slot| all_entries(slot.name().clone()))
                .collect());
        },
        StorageMapFetch::Slots(requirements) => requirements,
    };

    let mut map_details = Vec::with_capacity(requirements.inner().len());
    let mut maps: Vec<(StorageSlotName, Vec<StorageMapKey>)> = Vec::new();
    for (slot_name, keys) in requirements.inner() {
        if keys.is_empty() {
            map_details.push(all_entries(slot_name.clone()));
        } else {
            maps.push((slot_name.clone(), keys.clone()));
        }
    }
    if !maps.is_empty() {
        map_details.extend(
            client
                .call(GetAccountStorageWitnesses { account_id, block_num, maps: &maps })
                .await?,
        );
    }

    Ok(map_details)
}

/// Returns account code that refers to each procedure by its root.
///
/// The code does not hold the code of the procedures.
pub(super) fn account_code_from_roots(procedure_roots: &[Word]) -> Result<AccountCode, RpcError> {
    let invalid_code = |err: &dyn core::fmt::Display| {
        RpcError::InvalidResponse(format!("invalid account code: {err}"))
    };

    let mut nodes: IndexVec<MastNodeId, MastNode> = IndexVec::new();
    let mut roots = Vec::with_capacity(procedure_roots.len());
    for root in procedure_roots {
        let node_id = nodes
            .push(ExternalNodeBuilder::new(*root).build().into())
            .map_err(|err| invalid_code(&err))?;
        roots.push(node_id);
    }
    let mast = MastForest::from_raw_parts(nodes, roots, AdviceMap::default())
        .map_err(|err| invalid_code(&err))?;
    let procedures = procedure_roots.iter().copied().map(AccountProcedureRoot::from_raw).collect();

    AccountCode::from_parts(Arc::new(mast), procedures).map_err(|err| invalid_code(&err))
}

/// Returns the error for a public account that does not exist at the requested block.
pub(super) fn account_not_found() -> RpcError {
    RpcError::RequestError {
        endpoint: RpcEndpoint::GetAccountInfos,
        error_kind: GrpcError::NotFound,
        endpoint_error: Some(EndpointError::GetAccount(GetAccountError::AccountNotFound)),
        source: None,
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_protocol::account::AccountCode;
    use miden_protocol::utils::serde::{Deserializable, Serializable};

    use super::account_code_from_roots;

    #[test]
    fn account_code_from_roots_has_the_commitment_of_the_full_code() {
        let full_code = AccountCode::mock();
        let procedure_roots: Vec<_> = full_code.procedure_roots().collect();

        let code = account_code_from_roots(&procedure_roots).unwrap();

        assert_eq!(code.commitment(), full_code.commitment());
        assert!(code.mast().local_procedure_digests().next().is_none());
        // The store writes the code as bytes.
        assert_eq!(AccountCode::read_from_bytes(&code.to_bytes()).unwrap(), code);
    }
}
