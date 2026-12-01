//! A wrapper client for one guarded multisig account that orchestrates the interaction between
//! `miden-client` and Guardian.
//!
//! [`GuardedClient`] owns a [`Client`] and keeps its store up to date for the account. The account
//! transactions follow one of two paths:
//!
//! - Self-executed: the client proves and submits a request that carries every signature.
//! - Guardian-executed: Guardian executes, proves and submits a proposal that the cosigners signed.
//!   The client never proves it. After Guardian commits the transaction, [`GuardedClient::sync`]
//!   updates the account and the output notes.

use std::time::Duration;

use miden_client::sync::SyncSummary;
use miden_client::transaction::{
    RequestAuthArgs,
    TransactionId,
    TransactionRequest,
    TransactionSummary,
};
use miden_client::{Client, ClientError};
use miden_protocol::account::auth::PublicKeyCommitment;
use miden_protocol::account::{
    Account,
    AccountId,
    PartialAccount,
    StorageMapKey,
    StorageMapPatch,
    StorageSlotPatch,
};
use miden_protocol::{Felt, Word};
use miden_standards::account::auth::AuthGuardedMultisig;
use miden_standards::account::interface::{
    AccountComponentInterface,
    AccountComponentInterfaceExt,
};
use miden_tx::auth::TransactionAuthenticator;
use tokio::time::Instant;

mod builder;
mod errors;
mod grpc;

pub use builder::GuardedClientBuilder;
pub use errors::GuardedClientError;
use grpc::GrpcGuardianClient;
pub use miden_client;

#[allow(clippy::all, clippy::pedantic, dead_code)]
mod generated {
    tonic::include_proto!("guardian");
}

/// The maximum number of blocks that a request for Guardian can declare.
const MAX_DECLARED_BLOCKS: usize = 16;

/// The index of the approval expiration block in the user params of a multisig summary.
const APPROVAL_EXPIRATION_USER_PARAM: usize = 0;
/// The index of the max fee in the multisig auth args preimage.
const MAX_FEE_AUTH_ARG: usize = 2;

const INITIAL_POLL_DELAY: Duration = Duration::from_secs(1);
const MAX_POLL_DELAY: Duration = Duration::from_secs(10);

// GUARDIAN EXECUTION
// ================================================================================================

/// The state of a Guardian execution.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum GuardianExecutionState {
    Pending,
    Proving,
    Submitted,
    Committed,
    Failed(ExecutionFailure),
}

/// Why a Guardian execution failed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExecutionFailure {
    /// A `GUARDIAN_EXECUTION_*` code.
    pub code: String,
    pub message: String,
    /// The details that Guardian attaches to some codes, as JSON.
    pub meta_json: Option<String>,
}

/// A Guardian execution of a signed proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardianExecution {
    /// The commitment of the signed transaction summary.
    pub proposal_id: Word,
    pub state: GuardianExecutionState,
}

/// The result of [`GuardedClient::sync`].
#[derive(Debug)]
pub struct GuardedSyncSummary {
    /// The result of the sync with the node.
    pub sync: SyncSummary,
    /// The error that stops the client from tracking the output notes of the transactions that
    /// Guardian committed. The sync does not commit those notes, and a later sync tries again.
    pub output_notes_error: Option<GuardedClientError>,
    /// The error that stops the client from taking the Guardian state of a locked account. The
    /// account stays locked, and a later sync tries again.
    pub guardian_error: Option<GuardedClientError>,
}

// GUARDED CLIENT
// ================================================================================================

/// A client for one guarded multisig account.
///
/// It signs the Guardian requests with the cosigner key that the client authenticator holds.
pub struct GuardedClient<AUTH> {
    client: Client<AUTH>,
    account_id: AccountId,
    guardian: GrpcGuardianClient<AUTH>,
}

impl<AUTH> GuardedClient<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    /// Creates a client for `account_id`, which `client` tracks.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::AccountNotTracked`] if `client` does not track the account.
    /// - Returns the errors of [`check_account`].
    pub(crate) async fn new(
        client: Client<AUTH>,
        account_id: AccountId,
        guardian: GrpcGuardianClient<AUTH>,
    ) -> Result<Self, GuardedClientError> {
        let account = client
            .get_account(account_id)
            .await?
            .ok_or(GuardedClientError::AccountNotTracked(account_id))?;
        check_account(&account, guardian.cosigner())?;

        Ok(Self { client, account_id, guardian })
    }

    // TRANSACTIONS
    // --------------------------------------------------------------------------------------------

    /// Submits a Guardian proposal for `request`, signed with the cosigner key. Returns the summary
    /// of the transaction. Its commitment is the ID of the proposal.
    ///
    /// Guardian executes the proposal again from `request`, so the request must be reproducible
    /// (see [`TransactionRequest::check_reproducible`]) and must declare the block that the summary
    /// binds. The client sends `request` without changes.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Client`] if `request` is not reproducible or its execution
    ///   fails.
    /// - Returns [`GuardedClientError::ApprovalExpirationMissing`] if the multisig auth args set no
    ///   approval expiration.
    /// - Returns [`GuardedClientError::MaxFeeMissing`] if the multisig auth args set no max fee.
    /// - Returns [`GuardedClientError::BoundBlockNotDeclared`] if `request` does not declare the
    ///   block that the summary binds.
    /// - Returns [`GuardedClientError::TooManyDeclaredBlocks`] if `request` declares more blocks
    ///   than Guardian accepts.
    /// - Returns [`GuardedClientError::UnsupportedKeyScheme`] if the cosigner key is not a Falcon
    ///   key.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the proposal.
    pub async fn propose_transaction(
        &self,
        request: TransactionRequest,
    ) -> Result<TransactionSummary, GuardedClientError> {
        request.check_reproducible().map_err(ClientError::from)?;
        let summary = self.client.execute_for_summary(self.account_id, request.clone()).await?;
        check_approval_expiration(&summary)?;
        check_max_fee(&request)?;
        check_bound_block(&request, &summary)?;
        check_declared_blocks(&request)?;

        // A proposal names the nonce that the account has after the transaction.
        let nonce = self.account().await?.nonce().as_canonical_u64() + 1;
        self.guardian.push_delta_proposal(nonce, &summary, &request).await?;

        Ok(summary)
    }

    /// Returns the summary of the proposal with ID `proposal_id`.
    pub async fn proposal_summary(
        &self,
        proposal_id: Word,
    ) -> Result<TransactionSummary, GuardedClientError> {
        self.guardian.get_delta_proposal(proposal_id).await
    }

    /// Proves and submits `request` with the client. The request must carry every signature that
    /// the auth procedure of the account needs.
    pub async fn submit_transaction(
        &mut self,
        request: TransactionRequest,
    ) -> Result<TransactionId, GuardedClientError> {
        Ok(self.client.submit_new_transaction(self.account_id, request).await?)
    }

    /// Asks Guardian to execute, prove and submit the proposal with `summary`, after the cosigners
    /// signed it.
    ///
    /// The client stores the output notes of `summary` as expected notes, so that sync commits them
    /// when Guardian commits the transaction.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::SummaryAccountMismatch`] if `summary` is for another
    ///   account.
    /// - Returns [`GuardedClientError::GuardianSwitchExecutesLocally`] if the transaction changes
    ///   the Guardian of the account. Use [`Self::submit_transaction`] for it.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the execution.
    pub async fn request_guardian_execution(
        &mut self,
        summary: &TransactionSummary,
    ) -> Result<GuardianExecution, GuardedClientError> {
        let summary_account = summary.account_delta().id();
        if summary_account != self.account_id {
            return Err(GuardedClientError::SummaryAccountMismatch(summary_account));
        }
        if changes_guardian(summary) {
            return Err(GuardedClientError::GuardianSwitchExecutesLocally);
        }

        let execution = self.guardian.execute_delta_proposal(summary.to_commitment()).await?;
        // Guardian executes the proposal in the background, so a failure shows only later. If the
        // execution fails, the notes stay expected, like the output notes of a discarded
        // transaction.
        self.client
            .track_expected_output_notes(summary.output_notes().iter().cloned())
            .await?;

        Ok(execution)
    }

    /// Returns the latest Guardian execution of the proposal with ID `proposal_id`.
    pub async fn execution_status(
        &self,
        proposal_id: Word,
    ) -> Result<GuardianExecution, GuardedClientError> {
        self.guardian.get_delta_proposal_execution(proposal_id).await
    }

    /// Waits until the Guardian execution of the proposal with ID `proposal_id` is committed.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::ExecutionFailed`] if the execution fails.
    /// - Returns [`GuardedClientError::WaitTimedOut`] if the execution does not end within
    ///   `timeout`.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses a status request.
    pub async fn wait_for_execution(
        &self,
        proposal_id: Word,
        timeout: Duration,
    ) -> Result<GuardianExecution, GuardedClientError> {
        let deadline = Instant::now() + timeout;
        let mut delay = INITIAL_POLL_DELAY;

        loop {
            let execution = self.guardian.get_delta_proposal_execution(proposal_id).await?;
            if execution.state == GuardianExecutionState::Committed {
                return Ok(execution);
            }
            if let GuardianExecutionState::Failed(failure) = execution.state {
                return Err(GuardedClientError::ExecutionFailed(failure));
            }

            let remaining = deadline.saturating_duration_since(Instant::now());
            if remaining.is_zero() {
                return Err(GuardedClientError::WaitTimedOut);
            }
            tokio::time::sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(MAX_POLL_DELAY);
        }
    }

    // SYNC
    // --------------------------------------------------------------------------------------------

    /// Syncs the client with the network, and then updates a locked account with the state that
    /// Guardian holds.
    ///
    /// Before the sync with the node, the client tracks the output notes of the transactions that
    /// Guardian committed after the account state in the store, so that the sync commits them. A
    /// cosigner that did not ask for the execution gets the notes this way.
    ///
    /// Sync locks a private account when another party commits a transaction of the account, for
    /// example Guardian. The client accepts the Guardian state only if its commitment is the
    /// on-chain commitment at the sync height.
    ///
    /// The store keeps the sync with the node also when a Guardian step fails. The summary then
    /// carries the Guardian error, and a later sync tries again. For example, the Guardian state
    /// can be ahead of the chain at the sync height
    /// ([`miden_client::ClientError::AccountCommitmentMismatch`]).
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Client`] if the sync with the node fails.
    pub async fn sync(&mut self) -> Result<GuardedSyncSummary, GuardedClientError> {
        let output_notes_error = self.track_guardian_output_notes().await.err();
        let sync = self.client.sync_state().await?;

        let (_, status) = self
            .client
            .get_account_header(self.account_id)
            .await?
            .ok_or(GuardedClientError::AccountNotTracked(self.account_id))?;
        let guardian_error = if status.is_locked() {
            self.take_guardian_state().await.err()
        } else {
            None
        };

        Ok(GuardedSyncSummary { sync, output_notes_error, guardian_error })
    }

    /// Tracks the output notes of the transactions that Guardian committed after the account state
    /// in the store.
    async fn track_guardian_output_notes(&mut self) -> Result<(), GuardedClientError> {
        let nonce = self.account().await?.nonce().as_canonical_u64();
        if let Some(summary) = self.guardian.get_delta_since(nonce).await? {
            self.client
                .track_expected_output_notes(summary.output_notes().iter().cloned())
                .await?;
        }
        Ok(())
    }

    /// Updates the locked account with the state that Guardian holds.
    async fn take_guardian_state(&mut self) -> Result<(), GuardedClientError> {
        // `add_account` checks the state against the chain only for a tracked locked account.
        let account = self.guardian.get_state().await?;
        self.client.add_account(&account, true).await?;
        Ok(())
    }

    // READS
    // --------------------------------------------------------------------------------------------

    /// Returns the ID of the account.
    pub fn account_id(&self) -> AccountId {
        self.account_id
    }

    /// Returns the client for reads. The methods of this type make the changes to the account, so
    /// that every transaction goes through Guardian.
    pub fn client(&self) -> &Client<AUTH> {
        &self.client
    }

    /// Returns the account state in the store.
    async fn account(&self) -> Result<Account, GuardedClientError> {
        self.client
            .get_account(self.account_id)
            .await?
            .ok_or(GuardedClientError::AccountNotTracked(self.account_id))
    }
}

// GUARDIAN KEY
// ================================================================================================

/// Returns the commitment of the key that the Guardian at `guardian_endpoint` signs with. A guarded
/// account stores it, so the account is built with it.
pub async fn guardian_key(
    guardian_endpoint: String,
) -> Result<PublicKeyCommitment, GuardedClientError> {
    grpc::get_pubkey(guardian_endpoint).await
}

// HELPERS
// ================================================================================================

/// Checks that the auth component of the account is `AuthGuardedMultisig`, and that `cosigner` is
/// one of its approvers.
///
/// # Errors
///
/// - Returns [`GuardedClientError::AccountNotGuarded`] if the auth component of the account is not
///   `AuthGuardedMultisig`.
/// - Returns [`GuardedClientError::CosignerNotApprover`] if `cosigner` is not an approver of the
///   account.
fn check_account(
    account: &Account,
    cosigner: PublicKeyCommitment,
) -> Result<(), GuardedClientError> {
    if !is_guarded(account) {
        return Err(GuardedClientError::AccountNotGuarded(account.id()));
    }
    if !cosigner_commitments(account).contains(&cosigner) {
        return Err(GuardedClientError::CosignerNotApprover);
    }
    Ok(())
}

/// Checks that `summary` sets an approval expiration block. The value 0 means that the approval
/// does not expire.
///
/// # Errors
///
/// - Returns [`GuardedClientError::ApprovalExpirationMissing`] if `summary` sets no approval
///   expiration.
fn check_approval_expiration(summary: &TransactionSummary) -> Result<(), GuardedClientError> {
    let user_params = summary.user_params();
    if user_params.as_elements()[APPROVAL_EXPIRATION_USER_PARAM].as_canonical_u64() == 0 {
        return Err(GuardedClientError::ApprovalExpirationMissing);
    }
    Ok(())
}

/// Checks that the multisig auth args of `request` set a max fee. The check reads the auth args and
/// not the summary, because the summary binds a fee estimate when the max fee is 0.
///
/// # Errors
///
/// - Returns [`GuardedClientError::MaxFeeMissing`] if the auth args set no max fee.
fn check_max_fee(request: &TransactionRequest) -> Result<(), GuardedClientError> {
    if max_fee(request).unwrap_or(0) == 0 {
        return Err(GuardedClientError::MaxFeeMissing);
    }
    Ok(())
}

/// Checks that `request` declares the block that `summary` binds.
///
/// # Errors
///
/// - Returns [`GuardedClientError::BoundBlockNotDeclared`] if `request` does not declare the
///   block.
fn check_bound_block(
    request: &TransactionRequest,
    summary: &TransactionSummary,
) -> Result<(), GuardedClientError> {
    if !request.block_numbers().contains(&summary.block_number()) {
        return Err(GuardedClientError::BoundBlockNotDeclared(summary.block_number()));
    }
    Ok(())
}

/// Checks that `request` declares at most [`MAX_DECLARED_BLOCKS`] blocks.
///
/// # Errors
///
/// - Returns [`GuardedClientError::TooManyDeclaredBlocks`] if `request` declares more blocks.
fn check_declared_blocks(request: &TransactionRequest) -> Result<(), GuardedClientError> {
    let declared_blocks = request.block_numbers().len();
    if declared_blocks > MAX_DECLARED_BLOCKS {
        return Err(GuardedClientError::TooManyDeclaredBlocks(declared_blocks));
    }
    Ok(())
}

/// Returns `true` if the auth component of the account is `AuthGuardedMultisig`.
fn is_guarded(account: &Account) -> bool {
    let code_interface = PartialAccount::from(account).code_interface();
    let procedures: Vec<_> = code_interface.procedures().iter().copied().collect();

    AccountComponentInterface::from_procedures(&procedures)
        .contains(&AccountComponentInterface::AuthGuardedMultisig)
}

/// Returns the key commitments of the approvers of the account, in the order of the storage map.
/// The map keys are the indexes `[0, 0, 0, 0]`, `[1, 0, 0, 0]`, and so on.
fn cosigner_commitments(account: &Account) -> Vec<PublicKeyCommitment> {
    let slot = AuthGuardedMultisig::approver_public_keys_slot();
    (0u32..)
        .map(|index| {
            account
                .storage()
                .get_map_item(slot, StorageMapKey::new(Word::from([index, 0, 0, 0])))
        })
        .map_while(|item| item.ok().filter(|commitment| *commitment != Word::empty()))
        .map(PublicKeyCommitment::from)
        .collect()
}

/// Returns the max fee that the multisig auth args of `request` set. The auth args preimage is
/// `[[bound_block_num, approval_expiration_block_num, max_fee, 0], SALT, CONVERSION_INFO]`.
fn max_fee(request: &TransactionRequest) -> Option<u64> {
    let RequestAuthArgs::Explicit(commitment) = request.auth_args() else {
        return None;
    };
    let preimage = request.advice_map().get(commitment)?;
    preimage.get(MAX_FEE_AUTH_ARG).map(Felt::as_canonical_u64)
}

/// Returns `true` if the transaction changes the Guardian key of the account.
///
/// The first transaction of a new account creates the Guardian key slot, and that is not a change.
fn changes_guardian(summary: &TransactionSummary) -> bool {
    match summary
        .account_delta()
        .storage()
        .get(AuthGuardedMultisig::guardian_public_key_slot())
    {
        None | Some(StorageSlotPatch::Map(StorageMapPatch::Create { .. })) => false,
        Some(
            StorageSlotPatch::Map(StorageMapPatch::Update { .. } | StorageMapPatch::Remove)
            | StorageSlotPatch::Value(_),
        ) => true,
    }
}

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_client::account::standards::auth::{
        Approver,
        ApproverSet,
        AuthGuardedMultisigConfig,
        GuardianConfig,
    };
    use miden_client::account::standards::wallets::BasicWallet;
    use miden_client::account::{
        AccountBuilder,
        AccountBuilderSchemaCommitmentExt,
        AccountCodePatch,
        AccountStoragePatch,
        AccountType,
    };
    use miden_client::auth::AuthSchemeId;
    use miden_protocol::account::{AccountDelta, AccountVaultDelta, StorageMapPatchEntries};
    use miden_protocol::block::BlockNumber;
    use miden_protocol::transaction::{
        InputNotes,
        RawOutputNotes,
        TransactionLogs,
        TransactionSummaryUserParams,
    };
    use miden_protocol::{Felt, ZERO};

    use super::*;

    fn commitment(index: u32) -> PublicKeyCommitment {
        PublicKeyCommitment::from(Word::from([index, 0, 0, 0]))
    }

    fn guarded_account(approvers: &[PublicKeyCommitment]) -> Account {
        let approver = |commitment| Approver::new(commitment, AuthSchemeId::Falcon512Eidos);
        let approvers =
            ApproverSet::new(approvers.iter().copied().map(approver).collect(), 1).unwrap();
        let guardian = GuardianConfig::new(approver(commitment(99)));
        let auth =
            AuthGuardedMultisig::new(AuthGuardedMultisigConfig::new(approvers, guardian).unwrap())
                .unwrap();

        AccountBuilder::new([0; 32])
            .account_type(AccountType::Private)
            .with_component(auth)
            .with_component(BasicWallet)
            .build_with_schema_commitment()
            .unwrap()
    }

    fn summary(
        account_id: AccountId,
        guardian_slot: Option<StorageMapPatch>,
    ) -> TransactionSummary {
        let entries = guardian_slot.map(|patch| {
            (
                AuthGuardedMultisig::guardian_public_key_slot().clone(),
                StorageSlotPatch::Map(patch),
            )
        });
        let storage = AccountStoragePatch::from_entries(entries).unwrap();
        let delta = AccountDelta::new(
            account_id,
            storage,
            AccountVaultDelta::default(),
            AccountCodePatch::default(),
            Felt::from(1u32),
        )
        .unwrap();

        TransactionSummary::new(
            delta,
            InputNotes::new(Vec::new()).unwrap(),
            RawOutputNotes::new(Vec::new()).unwrap(),
            BlockNumber::from(0),
            Word::empty(),
            0,
            TransactionSummaryUserParams::new([ZERO; 6]),
            TransactionLogs::default(),
        )
    }

    fn guardian_key_entries() -> StorageMapPatchEntries {
        let mut entries = StorageMapPatchEntries::new();
        entries.insert(StorageMapKey::new(Word::empty()), Word::from(commitment(100)));
        entries
    }

    #[test]
    fn cosigner_commitments_returns_the_approvers_in_order() {
        let approvers = [commitment(1), commitment(2)];

        assert_eq!(cosigner_commitments(&guarded_account(&approvers)), approvers);
    }

    #[test]
    fn changes_guardian_detects_a_guardian_key_update() {
        let account_id = guarded_account(&[commitment(1)]).id();
        let update = StorageMapPatch::Update { entries: guardian_key_entries() };
        let create = StorageMapPatch::Create { entries: guardian_key_entries() };

        assert!(!changes_guardian(&summary(account_id, None)));
        assert!(changes_guardian(&summary(account_id, Some(update))));
        assert!(!changes_guardian(&summary(account_id, Some(create))));
    }
}
