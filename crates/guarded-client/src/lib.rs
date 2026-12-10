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
use miden_protocol::account::auth::{PublicKeyCommitment, Signature};
use miden_protocol::account::{Account, AccountId};
use miden_protocol::crypto::dsa::ecdsa_k256_keccak::PublicKey as EcdsaPublicKey;
use miden_protocol::{Felt, Hasher, Word};
use miden_tx::auth::TransactionAuthenticator;

mod builder;
mod errors;
mod http;
mod multisig;
mod types;

pub use builder::GuardedClientBuilder;
pub use errors::{GuardedClientError, refusal_codes};
use http::HttpGuardianClient;
pub use http::{find_accounts, guardian_key, guardian_status};
pub use miden_client;
use multisig::{changes_guardian, check_account, cosigners, guardian_commitment, guardian_scheme};
pub use multisig::{default_threshold, procedure_root, procedure_threshold};
pub use types::{
    AbandonRequest,
    AbandonState,
    AbandonStatus,
    ExecutionFailure,
    GuardianExecution,
    GuardianExecutionState,
    GuardianStatus,
    HistoryAsset,
    HistoryEntry,
    HistoryNote,
    HistoryPage,
    PendingProposal,
};

/// The maximum number of blocks that a request for Guardian can declare.
const MAX_DECLARED_BLOCKS: usize = 16;

/// The index of the approval expiration block in the user params of a multisig summary.
const APPROVAL_EXPIRATION_USER_PARAM: usize = 0;

const INITIAL_POLL_DELAY: Duration = Duration::from_secs(1);
const MAX_POLL_DELAY: Duration = Duration::from_secs(10);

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
        &self,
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
        self.guardian.get_abandon_status(nonce, commitment).await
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

// HELPERS
// ================================================================================================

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

// TESTS
// ================================================================================================

#[cfg(test)]
mod tests {
    use miden_client::auth::AuthSecretKey;

    use super::*;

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
}
