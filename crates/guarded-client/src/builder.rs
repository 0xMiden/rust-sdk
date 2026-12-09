use std::sync::Arc;

use miden_client::Client;
use miden_client::builder::ClientBuilder;
use miden_client::note_transport::NoteTransportClient;
use miden_client::rpc::{Endpoint, NodeRpcClient};
use miden_client::store::Store;
use miden_client::transaction::TransactionProver;
use miden_protocol::account::auth::PublicKeyCommitment;
use miden_protocol::account::{Account, AccountId};
use miden_tx::auth::TransactionAuthenticator;

use crate::http::HttpGuardianClient;
use crate::{GuardedClient, GuardedClientError, check_account, cosigner_commitments};

/// Builds a [`GuardedClient`].
///
/// The builder wraps a [`ClientBuilder`] and passes the client settings to it. It also needs the
/// Guardian endpoint and the cosigner key, which the authenticator must hold. The client signs the
/// Guardian requests with that key.
pub struct GuardedClientBuilder<AUTH> {
    client: ClientBuilder<AUTH>,
    guardian_endpoint: Option<String>,
    cosigner: Option<PublicKeyCommitment>,
}

impl<AUTH> Default for GuardedClientBuilder<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    fn default() -> Self {
        Self::from_client_builder(ClientBuilder::new())
    }
}

impl<AUTH> GuardedClientBuilder<AUTH>
where
    AUTH: TransactionAuthenticator + Sync + 'static,
{
    /// Creates a builder with the default client settings. See [`ClientBuilder::new`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a builder with the client settings for Miden mainnet. See
    /// [`ClientBuilder::for_mainnet`].
    pub fn for_mainnet() -> Self {
        Self::from_client_builder(ClientBuilder::for_mainnet())
    }

    /// Creates a builder with the client settings for Miden testnet. See
    /// [`ClientBuilder::for_testnet`].
    pub fn for_testnet() -> Self {
        Self::from_client_builder(ClientBuilder::for_testnet())
    }

    /// Creates a builder with the client settings for Miden devnet. See
    /// [`ClientBuilder::for_devnet`].
    pub fn for_devnet() -> Self {
        Self::from_client_builder(ClientBuilder::for_devnet())
    }

    /// Creates a builder with the client settings for a local node. See
    /// [`ClientBuilder::for_localhost`].
    pub fn for_localhost() -> Self {
        Self::from_client_builder(ClientBuilder::for_localhost())
    }

    fn from_client_builder(client: ClientBuilder<AUTH>) -> Self {
        Self {
            client,
            guardian_endpoint: None,
            cosigner: None,
        }
    }

    // CLIENT SETTINGS
    // --------------------------------------------------------------------------------------------

    /// Sets the RPC client of the node. See [`ClientBuilder::rpc`].
    #[must_use]
    pub fn rpc(mut self, rpc: Arc<dyn NodeRpcClient>) -> Self {
        self.client = self.client.rpc(rpc);
        self
    }

    /// Sets a gRPC client of the node at `endpoint`. See [`ClientBuilder::grpc_client`].
    #[must_use]
    pub fn grpc_client(mut self, endpoint: &Endpoint, timeout_ms: Option<u64>) -> Self {
        self.client = self.client.grpc_client(endpoint, timeout_ms);
        self
    }

    /// Sets the store. See [`ClientBuilder::store`].
    #[must_use]
    pub fn store(mut self, store: Arc<dyn Store>) -> Self {
        self.client = self.client.store(store);
        self
    }

    /// Sets the authenticator that signs the transactions and the Guardian requests. See
    /// [`ClientBuilder::authenticator`].
    #[must_use]
    pub fn authenticator(mut self, authenticator: Arc<AUTH>) -> Self {
        self.client = self.client.authenticator(authenticator);
        self
    }

    /// Sets the prover of the transactions that the client proves. See [`ClientBuilder::prover`].
    #[must_use]
    pub fn prover(mut self, prover: Arc<dyn TransactionProver + Send + Sync>) -> Self {
        self.client = self.client.prover(prover);
        self
    }

    /// Sets the note transport client. See [`ClientBuilder::note_transport`].
    #[must_use]
    pub fn note_transport(mut self, note_transport: Arc<dyn NoteTransportClient>) -> Self {
        self.client = self.client.note_transport(note_transport);
        self
    }

    // GUARDIAN SETTINGS
    // --------------------------------------------------------------------------------------------

    /// Sets the endpoint of the Guardian that guards the account.
    #[must_use]
    pub fn guardian(mut self, endpoint: impl Into<String>) -> Self {
        self.guardian_endpoint = Some(endpoint.into());
        self
    }

    /// Sets the commitment of the cosigner key. The authenticator must hold the key.
    #[must_use]
    pub fn cosigner(mut self, cosigner: PublicKeyCommitment) -> Self {
        self.cosigner = Some(cosigner);
        self
    }

    // BUILD
    // --------------------------------------------------------------------------------------------

    /// Registers `account` in Guardian, stores it, and returns a client for it. The account does
    /// not go on chain until its first transaction.
    ///
    /// The client does not sync. Call [`GuardedClient::sync`] before the first proposal.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::AccountNotGuarded`] if the auth component of the account is
    ///   not `AuthGuardedMultisig`.
    /// - Returns [`GuardedClientError::CosignerNotApprover`] if the cosigner key is not an approver
    ///   of the account.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the registration.
    /// - Returns the errors of the client setup. See [`Self::open`].
    pub async fn register(
        self,
        account: Account,
    ) -> Result<GuardedClient<AUTH>, GuardedClientError> {
        let (mut client, guardian) = self.build(account.id()).await?;
        check_account(&account, guardian.cosigner())?;
        // Guardian registers the account before the store keeps it. If the registration fails, the
        // store stays empty. If the store fails, `open` imports the account from Guardian.
        guardian.configure(&account, &cosigner_commitments(&account)).await?;
        client.add_account(&account, false).await?;

        GuardedClient::new(client, account.id(), guardian).await
    }

    /// Returns a client for the account with `account_id`. If the store does not hold the account,
    /// the client imports the account state that Guardian holds.
    ///
    /// The client does not sync. Call [`GuardedClient::sync`] before the first proposal.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::MissingSetting`] if the Guardian endpoint, the cosigner or
    ///   the authenticator is not set.
    /// - Returns [`GuardedClientError::CosignerKeyNotHeld`] if the authenticator does not hold the
    ///   cosigner key.
    /// - Returns [`GuardedClientError::Client`] if the client cannot be built.
    /// - Returns [`GuardedClientError::Refused`] if Guardian refuses the state request.
    /// - Returns [`GuardedClientError::AccountNotGuarded`] if the auth component of the account is
    ///   not `AuthGuardedMultisig`.
    /// - Returns [`GuardedClientError::CosignerNotApprover`] if the cosigner key is not an approver
    ///   of the account.
    pub async fn open(
        self,
        account_id: AccountId,
    ) -> Result<GuardedClient<AUTH>, GuardedClientError> {
        let (mut client, guardian) = self.build(account_id).await?;
        if client.get_account(account_id).await?.is_none() {
            let account = guardian.get_state().await?;
            check_account(&account, guardian.cosigner())?;
            client.add_account(&account, false).await?;
        }

        GuardedClient::new(client, account_id, guardian).await
    }

    /// Builds the client, and the Guardian client that signs with the cosigner key.
    async fn build(
        self,
        account_id: AccountId,
    ) -> Result<(Client<AUTH>, HttpGuardianClient<AUTH>), GuardedClientError> {
        let guardian_endpoint =
            self.guardian_endpoint.ok_or(GuardedClientError::MissingSetting("guardian"))?;
        let cosigner = self.cosigner.ok_or(GuardedClientError::MissingSetting("cosigner"))?;

        let client = self.client.build().await?;
        let authenticator = client
            .authenticator()
            .cloned()
            .ok_or(GuardedClientError::MissingSetting("authenticator"))?;
        if authenticator.get_public_key(cosigner).await.is_none() {
            return Err(GuardedClientError::CosignerKeyNotHeld);
        }

        let guardian =
            HttpGuardianClient::new(&guardian_endpoint, account_id, cosigner, authenticator)?;
        Ok((client, guardian))
    }
}
