use std::collections::BTreeMap;
use std::sync::Arc;

use miden_client_core::errors::node::{EndpointError, GetAccountError};
use miden_client_core::errors::{GrpcError, RpcError};
use miden_client_core::rpc::domain::account::{
    AccountDetails,
    AccountProof,
    AccountStorageDetails,
    AccountStorageMapDetails,
    AccountVaultDetails,
    GetAccountRequest,
    StorageMapEntries,
    StorageMapEntry,
    StorageMapFetch,
    VaultFetch,
};
use miden_client_core::rpc::{AccountStateAt, RpcEndpoint};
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

use super::{
    AccountContents,
    AccountHeaders,
    AccountInfo,
    AccountSync,
    GetAccountInfos,
    GetAccountStorageWitnesses,
    GetAccountVaultWitnesses,
    GetAccountWitnesses,
    GetBlockHeaderByNumber,
    SyncAccount,
    SyncRange,
};
use crate::validation::verify_block_num;
use crate::{GrpcClient, RpcMethod};

/// Fetches the proof of an account and, for an account with public state, its details.
///
/// The `v2` API has no single endpoint for this data. This method sends these requests:
///
/// - [`GetBlockHeaderByNumber`], if the request reads the account at the chain tip.
/// - [`GetAccountWitnesses`].
/// - [`GetAccountInfos`], for a public account.
/// - [`SyncAccount`], if the request asks for all entries of a storage map or for all assets.
/// - [`GetAccountStorageWitnesses`], if the request holds keys of storage maps.
/// - [`GetAccountVaultWitnesses`], if the request holds asset IDs.
///
/// The node does not send an account that is over its entry limit in one response. For this
/// account, a request for all entries of a map gets [`StorageMapEntries::LimitExceeded`], and a
/// request for all assets gets [`AccountVaultDetails::TooManyAssets`].
///
/// The node sends the procedure roots of the account code. If the request holds code with the same
/// commitment, the response carries that code. If it does not, the response carries code that
/// refers to each procedure by its root. The code registry holds the code of these procedures.
pub struct GetAccount {
    /// The account, the block, and the details to fetch.
    pub request: GetAccountRequest,
}

impl RpcMethod for GetAccount {
    /// The block that the proof is for, and the proof.
    type Output = (BlockNumber, AccountProof);

    async fn execute(&self, client: &GrpcClient) -> Result<Self::Output, RpcError> {
        let GetAccountRequest { account_id, fetch, at, known_code } = &self.request;
        let account_id = *account_id;

        let block_num = match *at {
            AccountStateAt::Block(block_num) => block_num,
            AccountStateAt::ChainTip => client
                .call(GetBlockHeaderByNumber {
                    block_num: None,
                    include_mmr_proof: false,
                    include_protocol_config: false,
                })
                .await?
                .block_header
                .block_num(),
        };

        let witness = client
            .call(GetAccountWitnesses { block_num, account_ids: &[account_id] })
            .await?
            .pop()
            .ok_or_else(|| RpcError::ExpectedDataMissing("AccountWitness".into()))?;

        let details = if account_id.is_public() {
            let headers = match client
                .call(GetAccountInfos {
                    block_num,
                    accounts: &[(account_id, None)],
                })
                .await?
                .pop()
            {
                Some(AccountInfo::Headers(headers)) => headers,
                Some(AccountInfo::NotFound) => return Err(account_not_found()),
                Some(AccountInfo::Unchanged) | None => {
                    return Err(RpcError::ExpectedDataMissing("AccountHeaders".into()));
                },
            };
            let AccountHeaders {
                account_header,
                storage_header,
                procedure_roots,
            } = headers;

            let code = match known_code {
                Some(code) if code.commitment() == account_header.code_commitment() => code.clone(),
                _ => account_code_from_roots(&procedure_roots)?,
            };

            let changed_vault = match fetch.vault() {
                VaultFetch::Always => true,
                VaultFetch::IfChangedFrom(root) => *root != account_header.vault_root(),
                VaultFetch::Skip | VaultFetch::Assets(_) => false,
            };
            let contents =
                if changed_vault || requests_all_entries(&storage_header, fetch.storage()) {
                    fetch_snapshot(client, account_id, block_num).await?
                } else {
                    None
                };
            let (maps, vault) = contents.map(|contents| (contents.maps, contents.vault)).unzip();

            let map_details = fetch_map_details(
                client,
                account_id,
                block_num,
                &storage_header,
                fetch.storage(),
                maps,
            )
            .await?;
            let storage_details = AccountStorageDetails { header: storage_header, map_details };
            storage_details.validate_against_request(fetch.storage())?;

            let vault_root = account_header.vault_root();
            let vault_details = fetch_vault_details(
                client,
                account_id,
                block_num,
                vault_root,
                fetch.vault(),
                vault,
            )
            .await?
            .validate_against_request(vault_root, fetch.vault())?;

            Some(AccountDetails {
                header: account_header,
                storage_details,
                code,
                vault_details,
            })
        } else {
            None
        };

        let proof = AccountProof::new(witness, details)
            .map_err(|err| RpcError::InvalidResponse(err.to_string()))?;

        Ok((block_num, proof))
    }

    fn validate(&self, (block_num, proof): &Self::Output) -> Result<(), RpcError> {
        let requested = match self.request.at {
            AccountStateAt::Block(number) => Some(number),
            AccountStateAt::ChainTip => None,
        };
        verify_block_num(requested, *block_num)?;

        if proof.account_id() != self.request.account_id {
            return Err(RpcError::InvalidResponse(format!(
                "node returned proof for account {} but {} was requested",
                proof.account_id(),
                self.request.account_id,
            )));
        }
        Ok(())
    }
}

/// Returns all storage map entries and all assets of the account at `block_num`. Returns `None` for
/// an account that is over the entry limit of the node.
async fn fetch_snapshot(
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
async fn fetch_vault_details(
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
fn requests_all_entries(storage_header: &AccountStorageHeader, storage: &StorageMapFetch) -> bool {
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
async fn fetch_map_details(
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
fn account_code_from_roots(procedure_roots: &[Word]) -> Result<AccountCode, RpcError> {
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
fn account_not_found() -> RpcError {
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
