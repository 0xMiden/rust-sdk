//! Methods of the `miden.node.v2` RPC API.
//!
//! The node serves this API at the same address as the `miden.node.v1` API. A node that does not
//! serve it answers each call with an `Unimplemented` status.

mod block_subscription;
mod get_block_by_number;
mod get_block_header_by_number;
mod get_limits;
mod get_network_note_status;
mod get_note_script_by_root;
mod get_notes_by_id;
mod get_transaction_encryption_key;
mod proof_subscription;
mod status;
mod submit_proven_tx;
mod submit_proven_tx_batch;
mod sync_chain_mmr;

pub use block_subscription::BlockSubscription;
pub use get_block_by_number::GetBlockByNumber;
pub use get_block_header_by_number::GetBlockHeaderByNumber;
pub use get_limits::{GetLimits, LimitsResponse};
pub use get_network_note_status::GetNetworkNoteStatus;
pub use get_note_script_by_root::GetNoteScriptByRoot;
pub use get_notes_by_id::GetNotesById;
pub use get_transaction_encryption_key::GetTransactionEncryptionKey;
pub use proof_subscription::ProofSubscription;
pub use status::Status;
pub use submit_proven_tx::SubmitProvenTx;
pub use submit_proven_tx_batch::SubmitProvenTxBatch;
pub use sync_chain_mmr::SyncChainMmr;

// TODO: Move this type to a module that `v1` and `v2` share.
pub use crate::v1::BlockHeaderResponse;

#[cfg(test)]
mod tests;
