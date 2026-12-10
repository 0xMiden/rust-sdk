//! A wrapper client for one guarded multisig account that orchestrates the interaction between
//! `miden-client` and Guardian.
//!
//! [`GuardedClient`] owns a [`Client`] and keeps its store up to date for the account. The account
//! transactions follow one of two paths:
//!
//! - Self-executed: the client proves and submits a request that carries every signature.
//! - Guardian-executed: Guardian executes, proves and submits a proposal that the cosigners signed.
//!   The client never proves it. After Guardian commits the transaction, [`GuardedClient::sync_state`]
//!   updates the account and the output notes.

use std::ops::{Deref, DerefMut};
use std::time::Duration;

use miden_client::sync::SyncSummary;
use miden_client::transaction::{TransactionId, TransactionRequest, TransactionSummary};
use miden_client::{Client, ClientError};
use miden_protocol::account::auth::{AuthScheme, PublicKeyCommitment, Signature};
use miden_protocol::account::{
    Account,
    AccountId,
    PartialAccount,
    StorageMapKey,
    StorageMapPatch,
    StorageSlotName,
    StorageSlotPatch,
};
use miden_protocol::crypto::dsa::ecdsa_k256_keccak::PublicKey as EcdsaPublicKey;
use miden_protocol::{Felt, Hasher, Word};
use miden_standards::account::auth::AuthGuardedMultisig;
use miden_standards::account::interface::{
    AccountComponentInterface,
    AccountComponentInterfaceExt,
};
use miden_tx::auth::TransactionAuthenticator;
use serde::Deserialize;

mod builder;
mod errors;
mod http;
mod multisig;

pub use builder::GuardedClientBuilder;
pub use errors::{GuardedClientError, refusal_codes};
use http::HttpGuardianClient;
pub use miden_client;
pub use multisig::{default_threshold, procedure_root, procedure_threshold};

/// The maximum number of blocks that a request for Guardian can declare.
const MAX_DECLARED_BLOCKS: usize = 16;

/// The index of the approval expiration block in the user params of a multisig summary.
const APPROVAL_EXPIRATION_USER_PARAM: usize = 0;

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

/// A proposal of the account that Guardian has not executed or submitted yet.
#[derive(Clone, Debug)]
pub struct PendingProposal {
    /// The commitment of the transaction summary.
    pub proposal_id: Word,
    /// The account nonce after the transaction.
    pub nonce: u64,
    pub summary: TransactionSummary,
    /// The commitments of the cosigner keys that signed the proposal.
    pub signers: Vec<Word>,
}

/// One page of the canonical transactions of the account, newest first.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HistoryPage {
    #[serde(rename = "items")]
    pub entries: Vec<HistoryEntry>,
    /// The cursor of the next page, or `None` on the last page.
    pub next_cursor: Option<String>,
}

/// A canonical transaction of the account.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HistoryEntry {
    /// The account nonce after the transaction.
    pub nonce: u64,
    /// When the transaction became canonical, in RFC 3339.
    pub timestamp: String,
    /// The account commitment after the transaction, if Guardian recorded it.
    pub new_commitment: Option<String>,
    pub input_notes: Vec<HistoryNote>,
    pub output_notes: Vec<HistoryNote>,
}

/// A note that a transaction consumed or created, as Guardian decodes it.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HistoryNote {
    pub note_id: String,
    /// `public` or `private`.
    pub note_type: String,
    pub assets: Vec<HistoryAsset>,
    #[serde(default)]
    pub sender: Option<String>,
    #[serde(default)]
    pub recipient: Option<String>,
}

/// An asset of a [`HistoryNote`].
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct HistoryAsset {
    pub asset_id: String,
    /// `fungible` or `non_fungible`.
    pub kind: String,
    /// The amount of a fungible asset, in base units.
    #[serde(default)]
    pub amount: Option<String>,
}

/// How a request to abandon a transaction ended. See [`GuardedClient::abandon_status`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum AbandonStatus {
    /// Guardian is still checking that the transaction did not land.
    Waiting,
    /// The transaction landed after all.
    Landed,
    /// Guardian abandoned the transaction, and the account is free for the next one.
    Abandoned,
    /// Guardian released the account, but the transaction can still land.
    Retained,
    /// Guardian holds no transaction or a state that the request does not explain.
    Unexpected,
}

/// Guardian's answer to a request to abandon a transaction.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbandonRequest {
    /// The state of the request, as Guardian names it.
    pub state: String,
    /// The account commitment after the transaction to abandon. Pass it to
    /// [`GuardedClient::abandon_status`].
    pub commitment: Word,
}

/// The status of a Guardian server.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GuardianStatus {
    pub status: String,
    pub version: String,
    pub environment: String,
    pub execution: GuardianExecutionStatus,
}

/// Whether a Guardian server executes proposals.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
pub struct GuardianExecutionStatus {
    pub enabled: bool,
}

/// A Guardian execution of a signed proposal.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GuardianExecution {
    /// The commitment of the signed transaction summary.
    pub proposal_id: Word,
    pub state: GuardianExecutionState,
}

// GUARDED CLIENT
// ================================================================================================

/// A proposal that Guardian holds, signed by the cosigner.
struct Proposal {
    summary: TransactionSummary,
    signature: Signature,
    /// The account nonce after the transaction.
    nonce: u64,
    /// The commitment of the account state that the transaction executes against.
    base_commitment: Word,
}

/// A client for one guarded multisig account.
///
/// It signs the Guardian requests with the cosigner key that the client authenticator holds.
pub struct GuardedClient<AUTH> {
    client: Client<AUTH>,
    account_id: AccountId,
    guardian: HttpGuardianClient<AUTH>,
}

impl<AUTH> GuardedClient<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    /// Registers `account` in the Guardian at `guardian_endpoint`, stores it in `client`, and
    /// returns a guarded client for it. The authenticator of `client` must hold the `cosigner` key.
    /// The account does not go on chain until its first transaction.
    ///
    /// The client does not sync. Call [`Self::sync_state`] before the first proposal.
    ///
    /// # Errors
    ///
    /// - Returns the errors of [`Self::open`].
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the registration.
    pub async fn register(
        mut client: Client<AUTH>,
        guardian_endpoint: &str,
        cosigner: PublicKeyCommitment,
        account: Account,
    ) -> Result<Self, GuardedClientError> {
        let guardian = guardian_client(&client, guardian_endpoint, account.id(), cosigner).await?;
        check_account(&account, cosigner)?;
        // Guardian registers the account before the store keeps it. If the registration fails, the
        // store stays empty. If the store fails, `open` imports the account from Guardian.
        guardian
            .configure(&account, &cosigners(&account)?, guardian_scheme(&account)?)
            .await?;
        client.add_account(&account, false).await?;

        Ok(Self {
            client,
            account_id: account.id(),
            guardian,
        })
    }

    /// Returns a guarded client for the account with `account_id` on `client`, guarded by the
    /// Guardian at `guardian_endpoint`. The authenticator of `client` must hold the `cosigner` key.
    /// If the store does not hold the account, the client imports the state that Guardian holds.
    ///
    /// The client does not sync. Call [`Self::sync_state`] before the first proposal. Sync locks an
    /// imported account whose state is not the on-chain state, and an account that stays locked
    /// means that Guardian holds another state.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::MissingSetting`] if `client` has no authenticator.
    /// - Returns [`GuardedClientError::CosignerKeyNotHeld`] if the authenticator does not hold the
    ///   cosigner key.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the state request.
    /// - Returns [`GuardedClientError::AccountNotGuarded`] if the auth component of the account is
    ///   not `AuthGuardedMultisig`.
    /// - Returns [`GuardedClientError::CosignerNotApprover`] if the cosigner key is not an approver
    ///   of the account.
    pub async fn open(
        mut client: Client<AUTH>,
        guardian_endpoint: &str,
        cosigner: PublicKeyCommitment,
        account_id: AccountId,
    ) -> Result<Self, GuardedClientError> {
        let guardian = guardian_client(&client, guardian_endpoint, account_id, cosigner).await?;
        let stored = client.get_account(account_id).await?;
        let imported = stored.is_none();
        let account = match stored {
            Some(account) => account,
            None => guardian.get_state().await?,
        };
        check_account(&account, cosigner)?;
        if imported {
            client.add_account(&account, false).await?;
        }

        Ok(Self { client, account_id, guardian })
    }

    /// Returns the accounts whose approvers include the key with commitment `key`, as the Guardian
    /// at `guardian_endpoint` holds them. The authenticator of `client` signs the request with the
    /// key. Open an account with [`Self::open`].
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::MissingSetting`] if `client` has no authenticator.
    /// - Returns [`GuardedClientError::CosignerKeyNotHeld`] if the authenticator does not hold the
    ///   key.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
    pub async fn find_accounts(
        client: &Client<AUTH>,
        guardian_endpoint: &str,
        key: PublicKeyCommitment,
    ) -> Result<Vec<AccountId>, GuardedClientError> {
        let authenticator = client
            .authenticator()
            .ok_or(GuardedClientError::MissingSetting("authenticator"))?;
        http::lookup_accounts(guardian_endpoint, authenticator.as_ref(), key).await
    }

    // TRANSACTIONS
    // --------------------------------------------------------------------------------------------

    /// Submits a Guardian proposal for `request`, signed with the cosigner key. Returns the summary
    /// of the transaction. Its commitment is the ID of the proposal.
    ///
    /// Guardian executes the proposal again from `request`, so the request must be reproducible
    /// (see [`TransactionRequest::is_reproducible`]) and must declare the block that the summary
    /// binds. The client sends `request` without changes.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::RequestNotReproducible`] if `request` is not reproducible.
    /// - Returns [`GuardedClientError::Client`] if the execution of `request` fails.
    /// - Returns [`GuardedClientError::NoSignaturesRequired`] if the transaction needs no
    ///   signatures.
    /// - Returns [`GuardedClientError::ApprovalExpirationMissing`] if the multisig auth args set no
    ///   approval expiration.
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
        Ok(self.propose(&request).await?.summary)
    }

    /// Submits a Guardian proposal for `request`, signed with the cosigner key.
    async fn propose(&self, request: &TransactionRequest) -> Result<Proposal, GuardedClientError> {
        if !request.is_reproducible() {
            return Err(GuardedClientError::RequestNotReproducible);
        }
        let summary = self
            .client
            .execute_for_summary(self.account_id, request.clone())
            .await?
            .ok_or(GuardedClientError::NoSignaturesRequired)?;
        check_approval_expiration(&summary)?;
        check_bound_block(request, &summary)?;
        check_declared_blocks(request)?;

        // A proposal names the nonce that the account has after the transaction, and the state that
        // the summary is built on.
        let account = self.account().await?;
        let proposal = Proposal {
            signature: self.guardian.sign_summary(&summary).await?,
            summary,
            nonce: account.nonce().as_canonical_u64() + 1,
            base_commitment: account.to_commitment(),
        };
        self.guardian.push_delta_proposal(&proposal, request).await?;

        Ok(proposal)
    }

    /// Returns the summary of the proposal with ID `proposal_id`.
    pub async fn proposal_summary(
        &self,
        proposal_id: Word,
    ) -> Result<TransactionSummary, GuardedClientError> {
        self.guardian.get_delta_proposal(proposal_id).await
    }

    /// Executes, proves and submits `request` against the account with `account_id`, like
    /// [`Client::submit_new_transaction`].
    ///
    /// A transaction of the guarded account is signed by the cosigner and by Guardian: the client
    /// proposes it in Guardian with the signature of the cosigner, and Guardian signs it when the
    /// client submits its summary. A transaction that only changes the Guardian key needs no
    /// Guardian signature. The account must need no more approvals than the signature of the
    /// cosigner. A transaction of another account goes through the client unchanged.
    ///
    /// Guardian holds a transaction that it signed as pending, and refuses the next transaction of
    /// the account until the transaction lands or Guardian gives up on it. If the transaction
    /// cannot land, because the client fails to execute or prove it or the node rejects it, the
    /// client asks Guardian to abandon it, so that the account takes the next transaction sooner.
    /// The request is best effort: its outcome does not change the returned error.
    ///
    /// # Errors
    ///
    /// - Returns the errors of [`Self::propose_transaction`] for the guarded account.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses to sign the transaction.
    /// - Returns [`GuardedClientError::GuardianKeyMismatch`] if Guardian signs with another key than
    ///   the Guardian key that the account stores.
    /// - Returns [`GuardedClientError::Client`] if the client cannot execute, prove or submit the
    ///   transaction.
    pub async fn submit_new_transaction(
        &mut self,
        account_id: AccountId,
        mut request: TransactionRequest,
    ) -> Result<TransactionId, GuardedClientError> {
        if account_id != self.account_id {
            return Ok(self.client.submit_new_transaction(account_id, request).await?);
        }

        let proposal = self.propose(&request).await?;
        let message = proposal.summary.to_commitment();
        request.advice_map_mut().extend([signature_advice(
            self.guardian.cosigner(),
            message,
            &proposal.signature,
        )]);
        if changes_guardian(&proposal.summary) {
            return Ok(self.client.submit_new_transaction(self.account_id, request).await?);
        }

        let ack = self
            .guardian
            .push_delta(proposal.nonce, proposal.base_commitment, &proposal.summary)
            .await?;
        let result = self.submit_acknowledged(request, message, &ack).await;
        if result.as_ref().is_err_and(cannot_land) {
            let _ = self.guardian.abandon_candidate(proposal.nonce, message).await;
        }
        result
    }

    /// Adds the Guardian signature `ack` over `message` to `request`, and submits it.
    async fn submit_acknowledged(
        &mut self,
        mut request: TransactionRequest,
        message: Word,
        ack: &Signature,
    ) -> Result<TransactionId, GuardedClientError> {
        let guardian = guardian_commitment(&self.account().await?)?;
        if signer_commitment(message, ack) != Some(guardian) {
            return Err(GuardedClientError::GuardianKeyMismatch);
        }
        request.advice_map_mut().extend([signature_advice(guardian, message, ack)]);
        Ok(self.client.submit_new_transaction(self.account_id, request).await?)
    }

    /// Asks Guardian to execute, prove and submit the proposal with `summary`, after the cosigners
    /// signed it.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::SummaryAccountMismatch`] if `summary` is for another
    ///   account.
    /// - Returns [`GuardedClientError::GuardianSwitchExecutesLocally`] if the transaction changes
    ///   the Guardian of the account. Use [`Self::submit_new_transaction`] for it.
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

        self.guardian.execute_delta_proposal(summary.to_commitment()).await
    }

    /// Returns one page of the canonical transactions of the account, newest first. `limit` caps
    /// the page size, and `cursor` is the [`HistoryPage::next_cursor`] of the previous page.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request, for example an
    ///   invalid limit or cursor.
    pub async fn transaction_history(
        &self,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> Result<HistoryPage, GuardedClientError> {
        self.guardian.get_delta_history(limit, cursor).await
    }

    /// Returns the proposals of the account that Guardian has not executed or submitted yet, with
    /// the cosigners that signed each.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
    pub async fn pending_proposals(&self) -> Result<Vec<PendingProposal>, GuardedClientError> {
        self.guardian.get_delta_proposals().await
    }

    /// Asks Guardian to abandon the transaction of the proposal with ID `proposal_id`, which it
    /// holds at `nonce` and which will not land, so that the account takes the next transaction.
    /// Poll [`Self::abandon_status`] for the result.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Refused`] with [`refusal_codes::CANDIDATE_LANDED`] if the
    ///   transaction already landed, or with another code if Guardian refuses the request.
    pub async fn abandon_transaction(
        &self,
        nonce: u64,
        proposal_id: Word,
    ) -> Result<AbandonRequest, GuardedClientError> {
        self.guardian.abandon_candidate(nonce, proposal_id).await
    }

    /// Returns how the request to abandon the transaction at `nonce`, whose account commitment is
    /// `commitment`, ended.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
    pub async fn abandon_status(
        &self,
        nonce: u64,
        commitment: Word,
    ) -> Result<AbandonStatus, GuardedClientError> {
        let record = self.guardian.get_delta_record(nonce).await?;
        Ok(abandon_status_of(record.as_ref(), commitment))
    }

    /// Returns the Guardian execution of the account in progress, or `None` if there is none.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
    pub async fn current_execution(&self) -> Result<Option<GuardianExecution>, GuardedClientError> {
        self.guardian.get_current_execution().await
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
        let deadline =
            now_ms().saturating_add(u64::try_from(timeout.as_millis()).unwrap_or(u64::MAX));
        let mut delay = INITIAL_POLL_DELAY;

        loop {
            let execution = self.guardian.get_delta_proposal_execution(proposal_id).await?;
            if execution.state == GuardianExecutionState::Committed {
                return Ok(execution);
            }
            if let GuardianExecutionState::Failed(failure) = execution.state {
                return Err(GuardedClientError::ExecutionFailed(failure));
            }

            let remaining = Duration::from_millis(deadline.saturating_sub(now_ms()));
            if remaining.is_zero() {
                return Err(GuardedClientError::WaitTimedOut);
            }
            sleep(delay.min(remaining)).await;
            delay = (delay * 2).min(MAX_POLL_DELAY);
        }
    }

    // SYNC
    // --------------------------------------------------------------------------------------------

    /// Syncs the client with the network like [`Client::sync_state`], and then updates a locked
    /// guarded account with the state that Guardian holds.
    ///
    /// Sync locks a private account when another party commits a transaction of the account, for
    /// example Guardian. The client accepts the Guardian state only if its commitment is the
    /// on-chain commitment.
    ///
    /// Guardian holds the new state a few seconds after the node commits a transaction that another
    /// client submitted. A sync in between leaves the account locked, as [`Client::sync_state`]
    /// does, and lists it in [`SyncSummary::locked_accounts`]. A later sync takes the state.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Client`] if the sync with the node fails.
    /// - Returns the Guardian error if fetching the Guardian state fails, after the sync with the
    ///   node. The store keeps the sync with the node, so a later sync retries the Guardian step.
    pub async fn sync_state(&mut self) -> Result<SyncSummary, GuardedClientError> {
        let sync = self.client.sync_state().await?;
        self.update_locked_account(sync).await
    }

    /// Syncs the chain state like [`Client::sync_chain`], without the note transport, and then
    /// updates a locked guarded account like [`Self::sync_state`].
    ///
    /// # Errors
    ///
    /// - Returns the errors of [`Self::sync_state`].
    pub async fn sync_chain(&mut self) -> Result<SyncSummary, GuardedClientError> {
        let sync = self.client.sync_chain().await?;
        self.update_locked_account(sync).await
    }

    /// Takes the Guardian state if `sync` left the guarded account locked. While Guardian does not
    /// hold the on-chain state, the account stays locked and in [`SyncSummary::locked_accounts`].
    async fn update_locked_account(
        &mut self,
        mut sync: SyncSummary,
    ) -> Result<SyncSummary, GuardedClientError> {
        let (_, status) = self
            .client
            .get_account_header(self.account_id)
            .await?
            .ok_or(GuardedClientError::AccountNotTracked(self.account_id))?;
        if !status.is_locked() {
            return Ok(sync);
        }

        let unlocked = match self.take_guardian_state().await {
            Ok(()) => true,
            // Guardian does not hold the on-chain state yet.
            Err(GuardedClientError::Client(ClientError::AccountCommitmentMismatch(_))) => false,
            Err(err) => return Err(err),
        };
        sync.locked_accounts.retain(|account_id| *account_id != self.account_id);
        if !unlocked {
            sync.locked_accounts.push(self.account_id);
        }
        Ok(sync)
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

    /// Returns the commitment of the cosigner key that signs for the client.
    pub fn cosigner(&self) -> PublicKeyCommitment {
        PublicKeyCommitment::from(self.guardian.cosigner())
    }

    /// Returns the ID of the account.
    pub fn account_id(&self) -> AccountId {
        self.account_id
    }

    /// Returns the underlying client, for the operations that the guarded client does not wrap.
    ///
    /// [`Self::sync_state`], [`Self::sync_chain`] and [`Self::submit_new_transaction`] take the
    /// place of the client methods of the same name. Calling those on the returned client skips
    /// Guardian: a locked guarded account does not get its new state, and a transaction of the
    /// guarded account lacks the Guardian signature.
    pub fn client_mut(&mut self) -> &mut Client<AUTH> {
        &mut self.client
    }

    /// Returns the underlying client and drops the Guardian settings.
    pub fn into_client(self) -> Client<AUTH> {
        self.client
    }

    /// Returns the underlying client.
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

impl<AUTH> Deref for GuardedClient<AUTH> {
    type Target = Client<AUTH>;

    fn deref(&self) -> &Self::Target {
        &self.client
    }
}

impl<AUTH> DerefMut for GuardedClient<AUTH> {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.client
    }
}

/// Returns the Guardian client of the account with `account_id`, which signs with the `cosigner`
/// key that the authenticator of `client` holds.
async fn guardian_client<AUTH: TransactionAuthenticator>(
    client: &Client<AUTH>,
    guardian_endpoint: &str,
    account_id: AccountId,
    cosigner: PublicKeyCommitment,
) -> Result<HttpGuardianClient<AUTH>, GuardedClientError> {
    let authenticator = client
        .authenticator()
        .cloned()
        .ok_or(GuardedClientError::MissingSetting("authenticator"))?;
    if authenticator.get_public_key(cosigner).await.is_none() {
        return Err(GuardedClientError::CosignerKeyNotHeld);
    }
    HttpGuardianClient::new(guardian_endpoint, account_id, cosigner, authenticator)
}

/// Returns the advice map entry under which the multisig auth procedure finds the signature of the
/// key with commitment `key` over `message`.
fn signature_advice(key: Word, message: Word, signature: &Signature) -> (Word, Vec<Felt>) {
    let mut elements = Vec::with_capacity(8);
    elements.extend_from_slice(key.as_elements());
    elements.extend_from_slice(message.as_elements());
    (Hasher::hash_elements(&elements), signature.to_encoded_signature(message))
}

/// Returns the commitment of the key that signed `message` with `signature`, or `None` if the
/// signature is invalid. A Falcon signature carries its public key, and an ECDSA signature lets the
/// key be recovered.
fn signer_commitment(message: Word, signature: &Signature) -> Option<Word> {
    match signature {
        Signature::Falcon512Poseidon2(signature) => {
            let public_key = signature.public_key();
            public_key.verify(message, signature).then(|| public_key.to_commitment())
        },
        Signature::EcdsaK256Keccak(signature) => EcdsaPublicKey::recover_from(message, signature)
            .ok()
            .map(|key| key.to_commitment()),
    }
}

/// Returns `true` if the transaction that failed with `err` cannot land: the client failed to
/// execute or prove it, or the node rejected it. A submission with an unknown outcome, or a failure
/// after the node accepted the transaction, may still land.
fn cannot_land(err: &GuardedClientError) -> bool {
    matches!(
        err,
        GuardedClientError::GuardianKeyMismatch
            | GuardedClientError::Client(
                ClientError::TransactionExecutorError(_)
                    | ClientError::TransactionProvingError(_)
                    | ClientError::TransactionRequestError(_)
                    | ClientError::RpcError(_)
            )
    )
}

/// Returns the commitment of the Guardian key that `account` stores.
fn guardian_commitment(account: &Account) -> Result<Word, GuardedClientError> {
    account
        .storage()
        .get_map_item(
            AuthGuardedMultisig::guardian_public_key_slot(),
            StorageMapKey::new(Word::empty()),
        )
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))
}

// GUARDIAN KEY
// ================================================================================================

/// Returns the commitment of the key that the Guardian at `guardian_endpoint` signs with. A guarded
/// account stores it, so the account is built with it.
pub async fn guardian_key(
    guardian_endpoint: String,
    scheme: AuthScheme,
) -> Result<PublicKeyCommitment, GuardedClientError> {
    http::get_pubkey(guardian_endpoint, scheme).await
}

/// Returns the status of the Guardian at `guardian_endpoint`.
pub async fn guardian_status(
    guardian_endpoint: String,
) -> Result<GuardianStatus, GuardedClientError> {
    http::get_status(guardian_endpoint).await
}

// HELPERS
// ================================================================================================

/// Returns how a request to abandon the transaction with account commitment `commitment` ended,
/// given the transaction that Guardian holds at its nonce.
fn abandon_status_of(record: Option<&http::DeltaRecord>, commitment: Word) -> AbandonStatus {
    let Some(record) = record else {
        return AbandonStatus::Unexpected;
    };
    let same_transaction = record
        .new_commitment
        .as_deref()
        .is_some_and(|new_commitment| new_commitment.eq_ignore_ascii_case(&commitment.to_hex()));
    match (same_transaction, record.status.status.as_str()) {
        (_, "candidate") => AbandonStatus::Waiting,
        // Another transaction took the nonce.
        (false, "canonical") => AbandonStatus::Abandoned,
        (true, "canonical") => AbandonStatus::Landed,
        (true, "retained") => AbandonStatus::Retained,
        (true, "discarded") if record.status.reason.as_deref() == Some("client_abandoned") => {
            AbandonStatus::Abandoned
        },
        _ => AbandonStatus::Unexpected,
    }
}

/// Returns the wall-clock time in milliseconds. `std::time::Instant` is not available in the
/// browser.
fn now_ms() -> u64 {
    u64::try_from(chrono::Utc::now().timestamp_millis()).unwrap_or(0)
}

#[cfg(not(target_arch = "wasm32"))]
async fn sleep(duration: Duration) {
    tokio::time::sleep(duration).await;
}

#[cfg(target_arch = "wasm32")]
async fn sleep(duration: Duration) {
    gloo_timers::future::sleep(duration).await;
}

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

/// Returns the approvers of `account` in the order of the account storage, each with the signature
/// scheme of its key.
fn cosigners(
    account: &Account,
) -> Result<Vec<(PublicKeyCommitment, AuthScheme)>, GuardedClientError> {
    let slot = AuthGuardedMultisig::approver_scheme_ids_slot();
    (0u32..)
        .zip(cosigner_commitments(account))
        .map(|(index, commitment)| {
            let key = StorageMapKey::new(Word::from([index, 0, 0, 0]));
            Ok((commitment, stored_scheme(account, slot, key)?))
        })
        .collect()
}

/// Returns the signature scheme of the Guardian key that `account` stores.
fn guardian_scheme(account: &Account) -> Result<AuthScheme, GuardedClientError> {
    stored_scheme(
        account,
        AuthGuardedMultisig::guardian_scheme_id_slot(),
        StorageMapKey::new(Word::empty()),
    )
}

/// Reads the scheme id that `account` stores at `key` of the map in `slot`.
fn stored_scheme(
    account: &Account,
    slot: &StorageSlotName,
    key: StorageMapKey,
) -> Result<AuthScheme, GuardedClientError> {
    let value = account
        .storage()
        .get_map_item(slot, key)
        .map_err(|_| GuardedClientError::AccountNotGuarded(account.id()))?;
    u8::try_from(value[0].as_canonical_u64())
        .ok()
        .and_then(|id| AuthScheme::try_from(id).ok())
        .ok_or(GuardedClientError::UnsupportedKeyScheme)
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
    use miden_client::auth::{AuthSchemeId, AuthSecretKey};
    use miden_protocol::account::{AccountDelta, AccountVaultDelta, StorageMapPatchEntries};
    use miden_protocol::block::BlockNumber;
    use miden_protocol::transaction::{InputNotes, RawOutputNotes, TransactionSummaryUserParams};
    use miden_protocol::{Felt, ZERO};

    use super::*;

    fn record(new_commitment: Word, status: &str, reason: Option<&str>) -> http::DeltaRecord {
        http::DeltaRecord {
            new_commitment: Some(new_commitment.to_hex()),
            status: http::DeltaRecordStatus {
                status: status.to_owned(),
                reason: reason.map(str::to_owned),
            },
        }
    }

    #[test]
    fn abandon_status_follows_the_transaction_at_the_nonce() {
        let abandoned = Word::from([1u32, 0, 0, 0]);
        let other = Word::from([2u32, 0, 0, 0]);
        let status = |record: http::DeltaRecord| abandon_status_of(Some(&record), abandoned);

        assert_eq!(status(record(abandoned, "candidate", None)), AbandonStatus::Waiting);
        assert_eq!(status(record(abandoned, "canonical", None)), AbandonStatus::Landed);
        assert_eq!(status(record(abandoned, "retained", None)), AbandonStatus::Retained);
        assert_eq!(
            status(record(abandoned, "discarded", Some("client_abandoned"))),
            AbandonStatus::Abandoned
        );
        assert_eq!(
            status(record(abandoned, "discarded", Some("expired"))),
            AbandonStatus::Unexpected
        );
        assert_eq!(status(record(other, "canonical", None)), AbandonStatus::Abandoned);
        assert_eq!(status(record(other, "candidate", None)), AbandonStatus::Waiting);
        assert_eq!(status(record(other, "retained", None)), AbandonStatus::Unexpected);
        assert_eq!(abandon_status_of(None, abandoned), AbandonStatus::Unexpected);
    }

    fn commitment(index: u32) -> PublicKeyCommitment {
        PublicKeyCommitment::from(Word::from([index, 0, 0, 0]))
    }

    fn guarded_account(approvers: &[PublicKeyCommitment]) -> Account {
        let approver = |commitment| Approver::new(commitment, AuthSchemeId::Falcon512Poseidon2);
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
    fn signer_commitment_recovers_the_key_of_a_valid_signature() {
        let message = Word::from([1u32, 2, 3, 4]);
        for key in
            [AuthSecretKey::new_falcon512_poseidon2(), AuthSecretKey::new_ecdsa_k256_keccak()]
        {
            let signature = key.sign(message);
            let commitment = Word::from(key.public_key().to_commitment());

            assert_eq!(signer_commitment(message, &signature), Some(commitment));
            assert_ne!(signer_commitment(Word::empty(), &signature), Some(commitment));
        }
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
