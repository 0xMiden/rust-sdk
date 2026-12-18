//! Defines the RPC types shared by the client and the store implementations.
//!
//! This module defines the [`NodeRpcClient`] trait which abstracts calls to the RPC protocol used
//! to:
//!
//! - Submit proven transactions.
//! - Submit proven batches.
//! - Retrieve block headers (optionally with MMR proofs).
//! - Sync state updates (including notes, nullifiers, and account updates).
//! - Fetch details for specific notes and accounts.

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, BTreeSet};
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::fmt;

use domain::account::{
    AccountDetails,
    AccountFetch,
    AccountProof,
    AccountStorageMapDetails,
    AccountVaultDetails,
    GetAccountRequest,
    StorageMapEntries,
    StorageMapEntry,
    StorageMapFetch,
    VaultFetch,
};
use domain::block::{SubscribedBlock, SubscribedProof};
use domain::note::{FetchedNote, SyncNotesBlock};
use domain::nullifier::NullifierUpdate;
use domain::status::{NetworkNoteStatusInfo, RpcStatusInfo};
use domain::sync::{ChainMmrInfo, SyncTarget};
use encryption::{AttestedTransactionEncryptionKey, SealedTransactionInputs};
use miden_protocol::Word;
use miden_protocol::account::{Account, AccountId};
use miden_protocol::address::NetworkId;
use miden_protocol::batch::{ProposedBatch, ProvenBatch};
use miden_protocol::block::account_tree::AccountWitness;
use miden_protocol::block::code_tree::{CodeTreeRoot, CodeWitness};
use miden_protocol::block::{BlockCodePatch, BlockHeader, BlockNumber, SignedBlock};
use miden_protocol::code::ProcedureRoot;
use miden_protocol::crypto::merkle::mmr::MmrProof;
use miden_protocol::note::{NoteId, NoteScript, NoteTag, Nullifier};
use miden_protocol::protocol_config::ProtocolConfig;
use miden_protocol::transaction::{ProvenTransaction, TransactionId};
use miden_protocol::vm::ExecutionProof;

use crate::errors::{GrpcError, RpcError};
use crate::rpc::domain::account_vault::AccountVaultInfo;
use crate::rpc::domain::storage_map::StorageMapInfo;
use crate::rpc::domain::transaction::{TransactionLogsInfo, TransactionRecord};

/// Contains domain types related to RPC requests and responses, as well as utility functions for
/// dealing with them.
pub mod domain;
pub mod encryption;

mod limits;
pub use limits::RpcLimits;

/// Represents the state that we want to retrieve from the network
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub enum AccountStateAt {
    /// Gets the latest state, for the current chain tip
    #[default]
    ChainTip,
    /// Gets the state at a specific block number
    Block(BlockNumber),
}

// RPC API ENDPOINT
// ================================================================================================
//
/// RPC methods for the Miden protocol.
#[derive(Debug, Clone, Copy)]
pub enum RpcEndpoint {
    Status,
    SyncNullifiers,
    GetAccount,
    GetAccountInfos,
    GetAccountStorageWitnesses,
    GetAccountVaultWitnesses,
    GetAccountWitnesses,
    SyncAccount,
    RegisterAccount,
    IsAccountAllowed,
    IsInvitationCodeValid,
    GetBlockByNumber,
    GetBlockHeaderByNumber,
    GetCodeWitnesses,
    GetNotesById,
    SyncChainMmr,
    SyncCodeRegistry,
    SubmitProvenTx,
    SubmitProvenBatch,
    SyncNotes,
    GetNoteScriptByRoot,
    SyncStorageMaps,
    SyncAccountVault,
    SyncTransactions,
    GetLimits,
    GetNetworkNoteStatus,
    GetTransactionEncryptionKey,
    GetTransactionLogs,
    GetTransactionsById,
    BlockSubscription,
    ProofSubscription,
}

impl RpcEndpoint {
    /// Returns the endpoint name as used in the RPC service definition.
    pub fn proto_name(&self) -> &'static str {
        match self {
            RpcEndpoint::Status => "Status",
            RpcEndpoint::SyncNullifiers => "SyncNullifiers",
            RpcEndpoint::GetAccount => "GetAccount",
            RpcEndpoint::GetAccountInfos => "GetAccountInfos",
            RpcEndpoint::GetAccountStorageWitnesses => "GetAccountStorageWitnesses",
            RpcEndpoint::GetAccountVaultWitnesses => "GetAccountVaultWitnesses",
            RpcEndpoint::GetAccountWitnesses => "GetAccountWitnesses",
            RpcEndpoint::SyncAccount => "SyncAccount",
            RpcEndpoint::RegisterAccount => "RegisterAccount",
            RpcEndpoint::IsAccountAllowed => "IsAccountAllowed",
            RpcEndpoint::IsInvitationCodeValid => "IsInvitationCodeValid",
            RpcEndpoint::GetBlockByNumber => "GetBlockByNumber",
            RpcEndpoint::GetBlockHeaderByNumber => "GetBlockHeaderByNumber",
            RpcEndpoint::GetCodeWitnesses => "GetCodeWitnesses",
            RpcEndpoint::GetNotesById => "GetNotesById",
            RpcEndpoint::SyncChainMmr => "SyncChainMmr",
            RpcEndpoint::SyncCodeRegistry => "SyncCodeRegistry",
            RpcEndpoint::GetTransactionEncryptionKey => "GetTransactionEncryptionKey",
            RpcEndpoint::SubmitProvenTx => "SubmitProvenTransaction",
            RpcEndpoint::SubmitProvenBatch => "SubmitProvenBatch",
            RpcEndpoint::SyncNotes => "SyncNotes",
            RpcEndpoint::GetNoteScriptByRoot => "GetNoteScriptByRoot",
            RpcEndpoint::SyncStorageMaps => "SyncStorageMaps",
            RpcEndpoint::SyncAccountVault => "SyncAccountVault",
            RpcEndpoint::SyncTransactions => "SyncTransactions",
            RpcEndpoint::GetLimits => "GetLimits",
            RpcEndpoint::GetNetworkNoteStatus => "GetNetworkNoteStatus",
            RpcEndpoint::GetTransactionLogs => "GetTransactionLogs",
            RpcEndpoint::GetTransactionsById => "GetTransactionsById",
            RpcEndpoint::BlockSubscription => "BlockSubscription",
            RpcEndpoint::ProofSubscription => "ProofSubscription",
        }
    }

    /// Returns whether repeating the call is safe when the outcome of the previous attempt is
    /// unknown.
    ///
    /// Calls that change state on the node are not: the node may have applied the change before the
    /// response was lost, so a repeat can come back as a conflict that cannot be told apart from a
    /// genuine one.
    ///
    /// The match is exhaustive on purpose, so a new endpoint has to be classified before it
    /// compiles.
    pub fn is_idempotent(self) -> bool {
        match self {
            RpcEndpoint::SubmitProvenTx
            | RpcEndpoint::SubmitProvenBatch
            | RpcEndpoint::RegisterAccount => false,
            RpcEndpoint::Status
            | RpcEndpoint::SyncNullifiers
            | RpcEndpoint::GetAccount
            | RpcEndpoint::GetAccountInfos
            | RpcEndpoint::GetAccountStorageWitnesses
            | RpcEndpoint::GetAccountVaultWitnesses
            | RpcEndpoint::GetAccountWitnesses
            | RpcEndpoint::SyncAccount
            | RpcEndpoint::IsAccountAllowed
            | RpcEndpoint::IsInvitationCodeValid
            | RpcEndpoint::GetBlockByNumber
            | RpcEndpoint::GetBlockHeaderByNumber
            | RpcEndpoint::GetCodeWitnesses
            | RpcEndpoint::GetNotesById
            | RpcEndpoint::SyncChainMmr
            | RpcEndpoint::SyncCodeRegistry
            | RpcEndpoint::SyncNotes
            | RpcEndpoint::GetNoteScriptByRoot
            | RpcEndpoint::SyncStorageMaps
            | RpcEndpoint::SyncAccountVault
            | RpcEndpoint::SyncTransactions
            | RpcEndpoint::GetLimits
            | RpcEndpoint::GetNetworkNoteStatus
            | RpcEndpoint::GetTransactionEncryptionKey
            | RpcEndpoint::GetTransactionLogs
            | RpcEndpoint::GetTransactionsById
            | RpcEndpoint::BlockSubscription
            | RpcEndpoint::ProofSubscription => true,
        }
    }
}

impl fmt::Display for RpcEndpoint {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RpcEndpoint::Status => write!(f, "status"),
            RpcEndpoint::SyncNullifiers => {
                write!(f, "sync_nullifiers")
            },
            RpcEndpoint::GetAccount => write!(f, "get_account"),
            RpcEndpoint::GetAccountInfos => write!(f, "get_account_infos"),
            RpcEndpoint::GetAccountStorageWitnesses => {
                write!(f, "get_account_storage_witnesses")
            },
            RpcEndpoint::GetAccountVaultWitnesses => write!(f, "get_account_vault_witnesses"),
            RpcEndpoint::GetAccountWitnesses => write!(f, "get_account_witnesses"),
            RpcEndpoint::SyncAccount => write!(f, "sync_account"),
            RpcEndpoint::RegisterAccount => write!(f, "register_account"),
            RpcEndpoint::IsAccountAllowed => write!(f, "is_account_allowed"),
            RpcEndpoint::IsInvitationCodeValid => write!(f, "is_invitation_code_valid"),
            RpcEndpoint::GetBlockByNumber => write!(f, "get_block_by_number"),
            RpcEndpoint::GetBlockHeaderByNumber => {
                write!(f, "get_block_header_by_number")
            },
            RpcEndpoint::GetCodeWitnesses => write!(f, "get_code_witnesses"),
            RpcEndpoint::GetNotesById => write!(f, "get_notes_by_id"),
            RpcEndpoint::SyncChainMmr => write!(f, "sync_chain_mmr"),
            RpcEndpoint::SyncCodeRegistry => write!(f, "sync_code_registry"),
            RpcEndpoint::GetTransactionEncryptionKey => {
                write!(f, "get_transaction_encryption_key")
            },
            RpcEndpoint::SubmitProvenTx => write!(f, "submit_proven_transaction"),
            RpcEndpoint::SubmitProvenBatch => write!(f, "submit_proven_batch"),
            RpcEndpoint::SyncNotes => write!(f, "sync_notes"),
            RpcEndpoint::GetNoteScriptByRoot => write!(f, "get_note_script_by_root"),
            RpcEndpoint::SyncStorageMaps => write!(f, "sync_storage_maps"),
            RpcEndpoint::SyncAccountVault => write!(f, "sync_account_vault"),
            RpcEndpoint::SyncTransactions => write!(f, "sync_transactions"),
            RpcEndpoint::GetLimits => write!(f, "get_limits"),
            RpcEndpoint::GetNetworkNoteStatus => write!(f, "get_network_note_status"),
            RpcEndpoint::GetTransactionLogs => write!(f, "get_transaction_logs"),
            RpcEndpoint::GetTransactionsById => write!(f, "get_transactions_by_id"),
            RpcEndpoint::BlockSubscription => write!(f, "block_subscription"),
            RpcEndpoint::ProofSubscription => write!(f, "proof_subscription"),
        }
    }
}

// RPC STREAM
// ================================================================================================

/// A stream of decoded items from a server-streaming node RPC endpoint.
///
/// The stream does not borrow the client that opens it.
#[cfg(not(target_arch = "wasm32"))]
pub type RpcStream<T> = futures::stream::BoxStream<'static, Result<T, RpcError>>;

/// A stream of decoded items from a server-streaming node RPC endpoint.
///
/// The stream does not borrow the client that opens it.
#[cfg(target_arch = "wasm32")]
pub type RpcStream<T> = futures::stream::LocalBoxStream<'static, Result<T, RpcError>>;

// NODE RPC CLIENT TRAIT
// ================================================================================================

/// Defines the interface for communicating with the Miden node.
///
/// The implementers are responsible for connecting to the Miden node, handling endpoint
/// requests/responses, and translating responses into domain objects relevant for each of the
/// endpoints. Implementations that talk to a remote node must check that each response corresponds
/// to the method's arguments, and reject a mismatch with [`RpcError::InvalidResponse`].
#[cfg_attr(not(target_arch = "wasm32"), async_trait::async_trait)]
#[cfg_attr(target_arch = "wasm32", async_trait::async_trait(?Send))]
pub trait NodeRpcClient: Send + Sync {
    /// Sets the genesis commitment for the client and reconnects to the node providing the genesis
    /// commitment in the request headers. If the genesis commitment is already set, this method
    /// does nothing.
    async fn set_genesis_commitment(&self, commitment: Word) -> Result<(), RpcError>;

    /// Returns one proof of presence or absence for each procedure root, in request order. The
    /// proofs must match the code tree root of the reference block.
    async fn get_code_witnesses(
        &self,
        code_tree_root: CodeTreeRoot,
        procedure_roots: &[ProcedureRoot],
    ) -> Result<Vec<CodeWitness>, RpcError>;

    /// Returns the code that the blocks in `(block_from, block_to]` registered, as one merged
    /// patch. `None` as `block_from` includes the genesis block.
    ///
    /// The node does not prove the patch. The caller must check the code tree root that the patch
    /// produces against the header of `block_to`.
    ///
    /// The node fails the request if the merged patch exceeds the limits of a block patch. See
    /// [`NodeRpcClient::sync_code_registry_in_block_ranges`].
    async fn sync_code_registry(
        &self,
        block_from: Option<BlockNumber>,
        block_to: BlockNumber,
    ) -> Result<BlockCodePatch, RpcError>;

    /// Returns the code that the blocks in `(block_from, block_to]` registered, as one patch for
    /// each block range that this method requests. `None` as `block_from` includes the genesis
    /// block.
    ///
    /// The default implementation of this method uses [`NodeRpcClient::sync_code_registry`]. If the
    /// node fails the request with an internal error, this method requests the two halves of the
    /// range. The code of one block is always in the limits of a block patch.
    ///
    /// The node does not prove the patches. The caller must check the code tree root that the
    /// patches produce against the header of `block_to`.
    async fn sync_code_registry_in_block_ranges(
        &self,
        block_from: Option<BlockNumber>,
        block_to: BlockNumber,
    ) -> Result<Vec<BlockCodePatch>, RpcError> {
        let mut patches = Vec::new();
        let mut ranges = vec![(block_from, block_to)];
        while let Some((block_from, block_to)) = ranges.pop() {
            match self.sync_code_registry(block_from, block_to).await {
                Ok(patch) => patches.push(patch),
                Err(err) => {
                    // TODO: split the range only on the error that reports a patch over the limits.
                    // The node reports an internal error for such a patch, and it has no error that
                    // identifies the cause.
                    let is_internal_error = matches!(
                        err,
                        RpcError::RequestError { error_kind: GrpcError::Internal, .. }
                    );
                    let Some(middle) =
                        bisect_block_range(block_from, block_to).filter(|_| is_internal_error)
                    else {
                        return Err(err);
                    };
                    ranges.push((Some(middle), block_to));
                    ranges.push((block_from, middle));
                },
            }
        }

        Ok(patches)
    }

    /// Fetches the validator set's transaction encryption key using the
    /// `/GetTransactionEncryptionKey` endpoint.
    ///
    /// The key arrives attested but untrusted: this endpoint is served by the RPC operator, so the
    /// response must be passed through [`AttestedTransactionEncryptionKey::verify`] before it is
    /// used to seal anything.
    async fn get_transaction_encryption_key(
        &self,
    ) -> Result<AttestedTransactionEncryptionKey, RpcError>;

    /// Given a Proven Transaction, send it to the node for it to be included in a future block
    /// using the `/SubmitProvenTransaction` RPC endpoint.
    ///
    /// The transaction inputs are passed already sealed, since sealing needs the client's RNG for
    /// the scheme's ephemeral key material. See [`encryption`] for how they are produced.
    ///
    /// Returns the node's chain tip at submission (not the block the transaction is committed in).
    async fn submit_proven_transaction(
        &self,
        proven_transaction: &ProvenTransaction,
        sealed_transaction_inputs: SealedTransactionInputs,
    ) -> Result<BlockNumber, RpcError>;

    /// Given a Proven Batch together with the corresponding [`ProposedBatch`] and the list of
    /// [`SealedTransactionInputs`] (one per transaction, matching the ordering of the batch), sends
    /// the batch to the node for inclusion in a future block using the `/SubmitProvenBatch` RPC
    /// endpoint. All transactions in the batch must build on the current mempool state following
    /// normal transaction submission rules.
    ///
    /// Each transaction's inputs are sealed independently against its own transaction ID, because
    /// the node fans the batch out into one validator submission per transaction. See
    /// [`encryption`] for how the sealed inputs are produced.
    ///
    /// Returns the node's chain tip at submission (not the block the batch is committed in).
    async fn submit_proven_batch(
        &self,
        proven_batch: &ProvenBatch,
        proposed_batch: &ProposedBatch,
        transaction_inputs: Vec<SealedTransactionInputs>,
    ) -> Result<BlockNumber, RpcError>;

    /// Given a block number, fetches the block header corresponding to that height from the node
    /// using the `/GetBlockHeaderByNumber` endpoint. If `include_mmr_proof` is set to true and the
    /// function returns an `Ok`, the second value of the return tuple should always be
    /// Some(MmrProof).
    ///
    /// When `None` is provided, returns info regarding the latest block.
    ///
    /// Implementations must reject a header for a block other than the requested `block_num`.
    async fn get_block_header_by_number(
        &self,
        block_num: Option<BlockNumber>,
        include_mmr_proof: bool,
    ) -> Result<(BlockHeader, Option<MmrProof>), RpcError>;

    /// Fetches the genesis block header and the protocol configuration that it commits to, using
    /// the `/GetBlockHeaderByNumber` endpoint.
    ///
    /// Implementations must reject a header for a block other than the genesis block.
    async fn get_genesis_block_header(&self) -> Result<(BlockHeader, ProtocolConfig), RpcError>;

    /// Given a block number, fetches the block corresponding to that height from the node using the
    /// `/GetBlockByNumber` RPC endpoint.
    ///
    /// The node returns the block and its proof in separate fields, so the proof is returned
    /// alongside the signed block. It is [`None`] when `include_proof` is false, and also when the
    /// node has not proven the block yet.
    ///
    /// Implementations must reject a block other than the requested `block_num`.
    async fn get_block_by_number(
        &self,
        block_num: BlockNumber,
        include_proof: bool,
    ) -> Result<(SignedBlock, Option<ExecutionProof>), RpcError>;

    /// Subscribes to the committed blocks of the node using the `/BlockSubscription` RPC endpoint.
    ///
    /// The stream yields the blocks from `block_from` (inclusive) in order. It first yields the
    /// blocks that are already committed, and then yields each new block when the node commits it.
    ///
    /// The stream yields the first error and then ends. It does not reconnect. To resume, subscribe
    /// again from the block after the last block that the stream yielded. The node ends the stream
    /// with [`RpcError::SubscriberLagged`] when the caller reads the blocks too slowly.
    async fn subscribe_blocks(
        &self,
        block_from: BlockNumber,
    ) -> Result<RpcStream<SubscribedBlock>, RpcError>;

    /// Subscribes to the block proofs of the node using the `/ProofSubscription` RPC endpoint.
    ///
    /// The stream yields the proofs from `block_from` (inclusive) in order. It first yields the
    /// proofs that are already available, and then yields each new proof when the node proves a
    /// block. The genesis block has no proof. Subscribing from [`BlockNumber::GENESIS`] ends the
    /// stream with an error.
    ///
    /// The stream yields the first error and then ends. It does not reconnect. To resume, subscribe
    /// again from the block after the last block that the stream yielded. The node ends the stream
    /// with [`RpcError::SubscriberLagged`] when the caller reads the proofs too slowly.
    async fn subscribe_proofs(
        &self,
        block_from: BlockNumber,
    ) -> Result<RpcStream<SubscribedProof>, RpcError>;

    /// Fetches note-related data for a list of [`NoteId`] using the `/GetNotesById` RPC endpoint.
    ///
    /// For [`miden_protocol::note::NoteType::Private`] notes, the response includes only the
    /// [`miden_protocol::note::NoteMetadata`].
    ///
    /// For [`miden_protocol::note::NoteType::Public`] notes, the response includes all note details
    /// (recipient, assets, script, etc.).
    ///
    /// In both cases, a [`miden_protocol::note::NoteInclusionProof`] is returned so the caller can
    /// verify that each note is part of the block's note tree.
    ///
    /// Implementations must reject a note that is not among the requested `note_ids`.
    async fn get_notes_by_id(&self, note_ids: &[NoteId]) -> Result<Vec<FetchedNote>, RpcError>;

    /// Fetches the MMR delta for a given block range using the `/SyncChainMmr` RPC endpoint.
    ///
    /// - `current_block_height` is the last block number already present in the caller's MMR.
    /// - `upper_bound` determines the upper bound of the sync range. Can be a specific block number
    ///   (`BlockNumber`), or a chain tip finality level: `CommittedChainTip` syncs up to the latest
    ///   committed block (the chain tip), while `ProvenChainTip` syncs up to the latest proven
    ///   block which may be behind the committed tip.
    async fn sync_chain_mmr(
        &self,
        current_block_height: BlockNumber,
        upper_bound: SyncTarget,
    ) -> Result<ChainMmrInfo, RpcError>;

    /// Fetches the full state of a public account from the node using the `/GetAccount` endpoint,
    /// and then resolves oversized vault and storage map entries via the `SyncVault` and
    /// `SyncStorageMap` endpoints when needed.
    ///
    /// - `account_id` is the ID of the wanted account.
    ///
    /// Returns `Ok(None)` for accounts without public state.
    ///
    /// The returned account is not tied to the chain; use [`NodeRpcClient::get_account_details_at`]
    /// to get the witness that does.
    async fn get_account_details(
        &self,
        account_id: AccountId,
    ) -> Result<Option<Account>, RpcError> {
        Ok(self
            .get_account_details_at(account_id, AccountStateAt::ChainTip)
            .await?
            .map(|(_, _, account)| account))
    }

    /// Like [`NodeRpcClient::get_account_details`], but at `at`, and also returning the block the
    /// state was read at and the [`AccountWitness`] that commits to it.
    ///
    /// The account commits to the witness's state commitment, but nothing here checks that the
    /// witness opens under a block header the caller trusts. The caller must do that, for example
    /// with the header of its sync height.
    async fn get_account_details_at(
        &self,
        account_id: AccountId,
        at: AccountStateAt,
    ) -> Result<Option<(BlockNumber, AccountWitness, Account)>, RpcError> {
        // Accounts without public state have no full state to fetch; only a commitment is on-chain.
        if !account_id.is_public() {
            return Ok(None);
        }

        // A single request fetches the full public state: every storage map's entries plus the
        // vault, with the storage layout discovered server-side.
        let (block_number, mut proof) = self
            .get_account(
                GetAccountRequest::new(account_id)
                    .with_fetch(
                        AccountFetch::new()
                            .with_storage(StorageMapFetch::All)
                            .with_vault(VaultFetch::Always),
                    )
                    .at(at),
            )
            .await?;

        if let Some(details) = proof.details_mut() {
            self.resolve_oversize_vault(account_id, block_number, details).await?;
            self.resolve_oversize_storage_maps(account_id, block_number, details).await?;
        }

        let (witness, details) = proof.into_parts();
        let details = details.ok_or(RpcError::ExpectedDataMissing(
            "public account returned without details".into(),
        ))?;

        Ok(Some((block_number, witness, Account::try_from(&details)?)))
    }

    /// Fetches notes related to the specified tags using the `/SyncNotes` RPC endpoint, paginating
    /// over the full block range and returning, in block-number order, every block in that range
    /// that contains at least one note matching the requested tags.
    ///
    /// - `block_from`: The starting block number for the range (inclusive).
    /// - `block_to`: The ending block number for the range (inclusive).
    /// - `note_tags` is the set of tags used to filter the notes the client is interested in.
    ///
    /// Every returned note carries its full metadata, and its attachment content when the response
    /// carried it. Use [`NodeRpcClient::get_notes_by_id`] to fetch the rest.
    ///
    /// Implementations must reject a note that does not carry one of the requested `note_tags`.
    async fn sync_notes(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        note_tags: &BTreeSet<NoteTag>,
    ) -> Result<Vec<SyncNotesBlock>, RpcError>;

    /// Fetches the nullifiers corresponding to a list of prefixes using the `/SyncNullifiers` RPC
    /// endpoint.
    ///
    /// - `prefix` is a list of nullifiers prefixes to search for.
    /// - `block_from`: The starting block number for the range (inclusive).
    /// - `block_to`: The ending block number for the range (inclusive).
    ///
    /// Implementations must reject a nullifier that does not carry one of the requested prefixes,
    /// or that is outside the requested block range.
    async fn sync_nullifiers(
        &self,
        prefix: &[u16],
        block_from: BlockNumber,
        block_to: BlockNumber,
    ) -> Result<Vec<NullifierUpdate>, RpcError>;

    /// Fetches the account from the node, using the `/GetAccount` endpoint.
    ///
    /// The response carries an [`AccountWitness`] and the target block. Public accounts
    /// additionally get [`AccountDetails`]; for private accounts the other `request` fields are
    /// ignored.
    ///
    /// For a fully oversize-resolved account, use [`NodeRpcClient::get_account_details`].
    ///
    /// Implementations must reject a proof for another account, or for a block other than the
    /// requested one.
    ///
    /// # Errors
    ///
    /// - If the account isn't found in the network
    async fn get_account(
        &self,
        request: GetAccountRequest,
    ) -> Result<(BlockNumber, AccountProof), RpcError>;

    /// Binds an invitation code to an account on the network, using the `/RegisterAccount`
    /// endpoint.
    ///
    /// A network that enforces an account allowlist creates an account on chain only when the
    /// account is registered. Registration does not create the account. The first transaction of
    /// the account does that, and the node rejects it when the account is not registered.
    ///
    /// When the network operator runs a funding service, the node pays the registered account a
    /// public P2ID note with the native asset. The node answers before that note is committed. The
    /// note is not part of the response. The caller must sync until the note arrives. A network
    /// that does not enforce the allowlist ignores the code, but still registers and funds the
    /// account.
    ///
    /// A retry with the same code and account succeeds without changes, and does not request
    /// funding again.
    ///
    /// # Errors
    ///
    /// The node rejects the registration with a [`RegisterAccountError`] when the code is unknown,
    /// when the code or the account is already registered, or when the request is malformed. A
    /// funding failure comes back as an `Unavailable` status. The account stays registered in that
    /// case, and a retry does not fund it.
    ///
    /// [`RegisterAccountError`]: crate::errors::RegisterAccountError
    async fn register_account(
        &self,
        invitation_code: &str,
        account_id: AccountId,
    ) -> Result<(), RpcError>;

    /// Returns whether the account may be created on chain, using the `/IsAccountAllowed` endpoint.
    ///
    /// The node answers `true` when it does not enforce an account allowlist, or when the account
    /// is registered. The allowlist gates account creation only, so an account that already exists
    /// on chain is not checked.
    async fn is_account_allowed(&self, account_id: AccountId) -> Result<bool, RpcError>;

    /// Returns whether the invitation code can be used, using the `/IsInvitationCodeValid`
    /// endpoint.
    ///
    /// The node answers `true` when it does not enforce an account allowlist, or when the code
    /// exists and is not registered to an account. Unknown and registered codes return `false`. An
    /// empty code returns `INVALID_ARGUMENT` when enforcement is enabled. This query does not
    /// consume the code or identify the account that holds it.
    async fn is_invitation_code_valid(&self, invitation_code: &str) -> Result<bool, RpcError>;

    /// Fills in the asset list when the vault came back as [`AccountVaultDetails::TooManyAssets`],
    /// by querying [`NodeRpcClient::sync_account_vault`] over `[GENESIS, block_to]`. No-op for the
    /// other variants.
    async fn resolve_oversize_vault(
        &self,
        account_id: AccountId,
        block_to: BlockNumber,
        details: &mut AccountDetails,
    ) -> Result<(), RpcError> {
        if !details.vault_details.is_too_many_assets() {
            return Ok(());
        }
        let vault_info =
            self.sync_account_vault(BlockNumber::GENESIS, block_to, account_id).await?;
        // Syncing from genesis merges the full vault history into an absolute patch, so its updated
        // (non-removed) assets are the account's current vault contents.
        details.vault_details =
            AccountVaultDetails::Assets(vault_info.vault_patch.updated_assets().collect());
        Ok(())
    }

    /// Fills in the entries of any storage map the node reported as oversize, by querying
    /// [`NodeRpcClient::sync_storage_maps`] over `[GENESIS, block_to]`. No-op when no map is
    /// oversize.
    async fn resolve_oversize_storage_maps(
        &self,
        account_id: AccountId,
        block_to: BlockNumber,
        details: &mut AccountDetails,
    ) -> Result<(), RpcError> {
        if !details
            .storage_details
            .map_details
            .iter()
            .any(AccountStorageMapDetails::is_limit_exceeded)
        {
            return Ok(());
        }
        let info = self.sync_storage_maps(BlockNumber::GENESIS, block_to, account_id).await?;
        for map_details in &mut details.storage_details.map_details {
            if !map_details.is_limit_exceeded() {
                continue;
            }
            // Syncing from genesis merges the full history of each slot into its absolute current
            // entries, so the result is the complete map content.
            let entries: Vec<StorageMapEntry> =
                info.map_entries.get(&map_details.slot_name).map_or_default(|entries| {
                    entries
                        .as_map()
                        .iter()
                        .map(|(key, value)| StorageMapEntry { key: *key, value: *value })
                        .collect()
                });
            map_details.entries = StorageMapEntries::AllEntries(entries);
        }
        Ok(())
    }

    /// Fetches the commit height where the nullifier was consumed. If the nullifier isn't found,
    /// then `None` is returned. The `block_num` parameter is the block number to start the search
    /// from (inclusive).
    ///
    /// The default implementation of this method makes two RPC requests: one to
    /// [`NodeRpcClient::get_block_header_by_number`] to resolve the chain tip, and one to
    /// [`NodeRpcClient::sync_nullifiers`] to search up to that tip.
    async fn get_nullifier_commit_heights(
        &self,
        requested_nullifiers: BTreeSet<Nullifier>,
        block_from: BlockNumber,
    ) -> Result<BTreeMap<Nullifier, Option<BlockNumber>>, RpcError> {
        let prefixes: Vec<u16> = requested_nullifiers.iter().map(Nullifier::prefix).collect();
        let (chain_tip, _) = self.get_block_header_by_number(None, false).await?;
        let retrieved_nullifiers =
            self.sync_nullifiers(&prefixes, block_from, chain_tip.block_num()).await?;

        let mut nullifiers_height = BTreeMap::new();
        for nullifier in requested_nullifiers {
            if let Some(update) =
                retrieved_nullifiers.iter().find(|update| update.nullifier == nullifier)
            {
                nullifiers_height.insert(nullifier, Some(update.block_num));
            } else {
                nullifiers_height.insert(nullifier, None);
            }
        }

        Ok(nullifiers_height)
    }

    /// Given a block number, fetches the block header corresponding to that height from the node
    /// along with the MMR proof.
    ///
    /// The default implementation of this method uses
    /// [`NodeRpcClient::get_block_header_by_number`].
    async fn get_block_header_with_proof(
        &self,
        block_num: BlockNumber,
    ) -> Result<(BlockHeader, MmrProof), RpcError> {
        let (header, proof) = self.get_block_header_by_number(Some(block_num), true).await?;
        Ok((header, proof.ok_or(RpcError::ExpectedDataMissing(String::from("MmrProof")))?))
    }

    /// Fetches the note with the specified ID.
    ///
    /// The default implementation of this method uses [`NodeRpcClient::get_notes_by_id`].
    ///
    /// Errors:
    /// - [`RpcError::NoteNotFound`] if the note with the specified ID is not found.
    async fn get_note_by_id(&self, note_id: NoteId) -> Result<FetchedNote, RpcError> {
        let notes = self.get_notes_by_id(&[note_id]).await?;
        notes.into_iter().next().ok_or(RpcError::NoteNotFound(note_id))
    }

    /// Fetches the note script with the specified root, returning `None` if the node has no script
    /// registered for that root.
    ///
    /// Implementations must reject a script whose root is not the requested `root`.
    async fn get_note_script_by_root(&self, root: Word) -> Result<Option<NoteScript>, RpcError>;

    /// Fetches storage map updates for specified account and storage slots within a block range,
    /// using the `/SyncStorageMaps` RPC endpoint.
    ///
    /// - `block_from`: The starting block number for the range (inclusive).
    /// - `block_to`: The ending block number for the range (inclusive). The node rejects values
    ///   greater than the chain tip.
    /// - `account_id`: The account ID for which to fetch storage map updates.
    async fn sync_storage_maps(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        account_id: AccountId,
    ) -> Result<StorageMapInfo, RpcError>;

    /// Fetches account vault updates for specified account within a block range, using the
    /// `/SyncAccountVault` RPC endpoint.
    ///
    /// - `block_from`: The starting block number for the range (inclusive).
    /// - `block_to`: The ending block number for the range (inclusive). The node rejects values
    ///   greater than the chain tip.
    /// - `account_id`: The account ID for which to fetch storage map updates.
    async fn sync_account_vault(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        account_id: AccountId,
    ) -> Result<AccountVaultInfo, RpcError>;

    /// Fetches transaction records for specific accounts within a block range using the
    /// `/SyncTransactions` RPC endpoint.
    ///
    /// - `block_from`: The starting block number for the range (inclusive).
    /// - `block_to`: The ending block number for the range (inclusive).
    /// - `account_ids`: The account IDs for which to fetch transactions.
    ///
    /// Implementations must reject a transaction record for an account that was not requested.
    async fn sync_transactions(
        &self,
        block_from: BlockNumber,
        block_to: BlockNumber,
        account_ids: Vec<AccountId>,
    ) -> Result<Vec<TransactionRecord>, RpcError>;

    /// Fetches the logs of a committed transaction, using the `/GetTransactionLogs` RPC endpoint.
    ///
    /// - `account_id`: The account that executed the transaction.
    /// - `transaction_id`: The transaction that emitted the logs.
    ///
    /// Returns `None` if the node has no committed transaction with this ID for this account. The
    /// node holds only the commitment to the logs of a private account.
    ///
    /// Implementations must reject a response for a different transaction or account. They must
    /// also reject logs that do not match the returned commitment.
    async fn get_transaction_logs(
        &self,
        account_id: AccountId,
        transaction_id: TransactionId,
    ) -> Result<Option<TransactionLogsInfo>, RpcError>;

    /// Fetches the network ID of the node.
    /// Errors:
    /// - [`RpcError::ExpectedDataMissing`] if the note with the specified root is not found.
    async fn get_network_id(&self) -> Result<NetworkId, RpcError>;

    /// Fetches the RPC limits configured on the node.
    ///
    /// Implementations may cache the result internally to avoid repeated network calls.
    async fn get_rpc_limits(&self) -> Result<RpcLimits, RpcError>;

    /// Returns the RPC limits if they have been set, without fetching from the node.
    fn has_rpc_limits(&self) -> Option<RpcLimits>;

    /// Sets the RPC limits internally to be used by the client.
    async fn set_rpc_limits(&self, limits: RpcLimits);

    /// Fetches the RPC status without requiring Accept header validation.
    ///
    /// This is useful for diagnostics when Accept header negotiation fails, as it allows retrieving
    /// node information even when the client's genesis commitment does not match the node's.
    async fn get_status_unversioned(&self) -> Result<RpcStatusInfo, RpcError>;

    /// Fetches the status of a specific network note ID.
    ///
    /// This is useful for debugging when a network note fails.
    async fn get_network_note_status(
        &self,
        note_id: NoteId,
    ) -> Result<NetworkNoteStatusInfo, RpcError>;
}

/// Returns the middle block of `(block_from, block_to]`. It splits the range into two halves that
/// each hold a block. Returns `None` if the range holds less than two blocks. `None` as
/// `block_from` includes the genesis block.
fn bisect_block_range(
    block_from: Option<BlockNumber>,
    block_to: BlockNumber,
) -> Option<BlockNumber> {
    let first_block = block_from.map_or(0, |block_from| block_from.as_u32().saturating_add(1));
    let last_block = block_to.as_u32();

    (first_block < last_block)
        .then(|| BlockNumber::from(first_block + (last_block - first_block) / 2))
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_protocol::block::BlockNumber;

    use super::bisect_block_range;

    #[test]
    fn bisect_block_range_returns_two_ranges_that_each_hold_a_block() {
        let block = |num: u32| BlockNumber::from(num);

        // The range holds one block.
        assert_eq!(bisect_block_range(None, block(0)), None);
        assert_eq!(bisect_block_range(Some(block(4)), block(5)), None);

        // The range holds two blocks.
        assert_eq!(bisect_block_range(None, block(1)), Some(block(0)));
        assert_eq!(bisect_block_range(Some(block(4)), block(6)), Some(block(5)));

        assert_eq!(bisect_block_range(Some(block(0)), block(9)), Some(block(5)));
    }
}
