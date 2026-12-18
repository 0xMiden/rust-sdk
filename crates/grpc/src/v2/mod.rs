//! Methods of the `miden.node.v2` RPC API.
//!
//! The node serves this API at the same address as the `miden.node.v1` API. A node that does not
//! serve it answers each call with an `Unimplemented` status.

mod block_subscription;
mod get_account;
mod get_account_infos;
mod get_account_storage_witnesses;
mod get_account_vault_witnesses;
mod get_account_witnesses;
mod get_block_by_number;
mod get_block_header_by_number;
mod get_code_witnesses;
mod get_limits;
mod get_network_note_status;
mod get_note_script_by_root;
mod get_notes_by_id;
mod get_transaction_encryption_key;
mod get_transactions_by_id;
mod proof_subscription;
mod status;
mod submit_proven_tx;
mod submit_proven_tx_batch;
mod sync_account;
mod sync_account_storage_maps;
mod sync_account_vault;
mod sync_chain_mmr;
mod sync_code_registry;
mod sync_notes;
mod sync_nullifiers;
mod sync_range;
mod sync_transactions;

pub use block_subscription::BlockSubscription;
pub use get_account::GetAccount;
pub use get_account_infos::{AccountHeaders, AccountInfo, GetAccountInfos};
pub use get_account_storage_witnesses::GetAccountStorageWitnesses;
pub use get_account_vault_witnesses::GetAccountVaultWitnesses;
pub use get_account_witnesses::GetAccountWitnesses;
pub use get_block_by_number::GetBlockByNumber;
pub use get_block_header_by_number::GetBlockHeaderByNumber;
pub use get_code_witnesses::GetCodeWitnesses;
pub use get_limits::{GetLimits, LimitsResponse};
pub use get_network_note_status::GetNetworkNoteStatus;
pub use get_note_script_by_root::GetNoteScriptByRoot;
pub use get_notes_by_id::GetNotesById;
pub use get_transaction_encryption_key::GetTransactionEncryptionKey;
pub use get_transactions_by_id::GetTransactionsById;
pub use proof_subscription::ProofSubscription;
pub use status::Status;
pub use submit_proven_tx::SubmitProvenTx;
pub use submit_proven_tx_batch::SubmitProvenTxBatch;
pub use sync_account::{AccountContents, AccountSync, SyncAccount};
pub use sync_account_storage_maps::{StorageMapChange, StorageMapUpdate, SyncAccountStorageMaps};
pub use sync_account_vault::{AccountVaultUpdate, SyncAccountVault};
pub use sync_chain_mmr::{ChainMmrResponse, SyncChainMmr};
pub use sync_code_registry::SyncCodeRegistry;
pub use sync_notes::{NoteBlockStart, SyncNoteRecord, SyncNotes, SyncNotesItem};
pub use sync_nullifiers::SyncNullifiers;
pub use sync_range::SyncRange;
pub use sync_transactions::SyncTransactions;

// TODO: Move this type to a module that `v1` and `v2` share.
pub use crate::v1::BlockHeaderResponse;

#[cfg(test)]
mod tests;
