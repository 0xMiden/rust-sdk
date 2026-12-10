//! HTTP client for the REST API of Guardian.
//!
//! A cosigner of the account signs every request. The signed message commits to the account, a
//! timestamp, and the canonical JSON of the request.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use miden_client::transaction::{TransactionRequest, TransactionSummary};
use miden_protocol::account::auth::{AuthScheme, PublicKey, PublicKeyCommitment, Signature};
use miden_protocol::account::{Account, AccountId};
use miden_protocol::crypto::dsa::ecdsa_k256_keccak::Signature as EcdsaSignature;
use miden_protocol::crypto::dsa::falcon512_poseidon2::Signature as FalconSignature;
use miden_protocol::crypto::hash::rpo::Rpo256;
use miden_protocol::utils::serde::{Deserializable, Serializable};
use miden_protocol::{Felt, Word};
use miden_tx::auth::{SigningInputs, TransactionAuthenticator};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Method, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};

use crate::errors::GuardedClientError;
use crate::{
    AbandonRequest,
    ExecutionFailure,
    GuardianExecution,
    GuardianExecutionState,
    GuardianStatus,
    HistoryPage,
    PendingProposal,
    sleep,
};

/// Prefix of the signed payload of an execution request, so that its signature never authenticates
/// another request with the same body.
const EXECUTE_TAG: &[u8] = b"guardian.ExecuteDeltaProposal\0";

/// Refusal code of a request whose timestamp is not above the last one Guardian accepted from the
/// same signer.
const REPLAY_CODE: &str = "authentication_replay";
/// Refusal code of a delta request when Guardian holds no transaction at the nonce.
const DELTA_NOT_FOUND_CODE: &str = "delta_not_found";

const MAX_RETRIES: usize = 4;
/// Delay before a retry when Guardian sends no `Retry-After` value.
const RETRY_INTERVAL: Duration = Duration::from_millis(100);

const REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

const FALCON_SCHEME: &str = "falcon";
const ECDSA_SCHEME: &str = "ecdsa";

/// Label of every proposal. Guardian uses it only for display.
const PROPOSAL_TYPE: &str = "custom_transaction";

/// Version of the envelope that carries the serialized request of a proposal.
const ENVELOPE_FORMAT_VERSION: u32 = 1;
/// Protocol version of the serialized request. Guardian refuses a request of another version.
const PROTOCOL_LINE: &str = "0.19";

// HTTP GUARDIAN CLIENT
// ================================================================================================

/// Client for the REST API of Guardian, bound to one account and one cosigner key.
pub(crate) struct HttpGuardianClient<AUTH> {
    http: reqwest::Client,
    endpoint: String,
    account_id: AccountId,
    cosigner: PublicKeyCommitment,
    authenticator: Arc<AUTH>,
    /// The timestamp of the last signed request, in milliseconds. Guardian rejects a timestamp that
    /// is not greater than the last one it accepted from the same signer.
    last_timestamp_ms: AtomicU64,
}

impl<AUTH: TransactionAuthenticator> HttpGuardianClient<AUTH> {
    /// Creates a client for the Guardian REST API at `endpoint`.
    ///
    /// # Errors
    ///
    /// - Returns [`GuardedClientError::Connection`] if the HTTP client cannot be built.
    pub(crate) fn new(
        endpoint: &str,
        account_id: AccountId,
        cosigner: PublicKeyCommitment,
        authenticator: Arc<AUTH>,
    ) -> Result<Self, GuardedClientError> {
        Ok(Self {
            http: http_client()?,
            endpoint: endpoint.trim_end_matches('/').to_owned(),
            account_id,
            cosigner,
            authenticator,
            last_timestamp_ms: AtomicU64::new(0),
        })
    }

    /// Returns the commitment of the cosigner key that signs the requests.
    pub(crate) fn cosigner(&self) -> Word {
        Word::from(self.cosigner)
    }

    /// Registers the account in Guardian with `account` as its initial state, and `cosigners` as
    /// the approvers in the order of the account storage.
    pub(crate) async fn configure(
        &self,
        account: &Account,
        cosigners: &[(PublicKeyCommitment, AuthScheme)],
        guardian_scheme: AuthScheme,
    ) -> Result<(), GuardedClientError> {
        let body = json!({
            "account_id": self.account_id.to_hex(),
            "auth": auth_config(cosigners, guardian_scheme)?,
            "initial_state": {
                "data": STANDARD.encode(account.to_bytes()),
                "account_id": self.account_id.to_hex(),
            },
        });
        let response: ConfigureResponse = self.call(Method::POST, "/configure", &body, &[]).await?;
        if response.success {
            return Ok(());
        }
        Err(GuardedClientError::Refused {
            code: response.code.unwrap_or_default(),
            message: response.message,
            retryable: false,
            retry_after_secs: None,
        })
    }

    /// Returns the account state that Guardian holds.
    pub(crate) async fn get_state(&self) -> Result<Account, GuardedClientError> {
        let query = json!({ "account_id": self.account_id.to_hex() });
        let state: StateResponse = self.call(Method::GET, "/state", &query, &[]).await?;

        let account: Account = decode_object(state.state_json)?;
        if account.id() != self.account_id {
            return Err(invalid(&format!(
                "Guardian returned the state of account {} instead of {}",
                account.id(),
                self.account_id,
            )));
        }
        Ok(account)
    }

    /// Submits a proposal for the transaction with `summary`, which `request` reproduces, and signs
    /// it as its proposer. `nonce` is the account nonce after the transaction, and
    /// `base_commitment` the commitment of the account state that the summary is built on.
    pub(crate) async fn push_delta_proposal(
        &self,
        nonce: u64,
        base_commitment: Word,
        summary: &TransactionSummary,
        signature: &Signature,
        request: &TransactionRequest,
    ) -> Result<(), GuardedClientError> {
        let public_key = self.cosigner_public_key().await?;
        let request_bytes = request.to_bytes();
        let delta_payload = json!({
            "tx_summary": { "data": STANDARD.encode(summary.to_bytes()) },
            "signatures": [{
                "signer_id": Word::from(self.cosigner).to_hex(),
                "signature": proposal_signature(signature, &public_key)?,
            }],
            "transaction_request": {
                "format_version": ENVELOPE_FORMAT_VERSION,
                "protocol_line": PROTOCOL_LINE,
                "checksum": to_hex(&Sha256::digest(&request_bytes)),
                "bytes": STANDARD.encode(&request_bytes),
            },
            "metadata": { "proposal_type": PROPOSAL_TYPE },
            "base_commitment": base_commitment.to_hex(),
        });
        let body = json!({
            "account_id": self.account_id.to_hex(),
            "nonce": nonce,
            "delta_payload": delta_payload,
        });
        let response: DeltaProposalResponse =
            self.call(Method::POST, "/delta/proposal", &body, &[]).await?;

        // Guardian identifies a proposal by the commitment of its summary.
        if parse_word(&response.commitment)? != summary.to_commitment() {
            return Err(invalid("the proposal ID is not the commitment of the summary"));
        }
        Ok(())
    }

    /// Signs `summary` with the cosigner key.
    pub(crate) async fn sign_summary(
        &self,
        summary: &TransactionSummary,
    ) -> Result<Signature, GuardedClientError> {
        self.authenticator
            .get_signature(
                self.cosigner,
                &SigningInputs::TransactionSummary(Box::new(summary.clone())),
            )
            .await
            .map_err(GuardedClientError::Signing)
    }

    /// Submits the transaction with `summary`, which the client executes itself, and returns the
    /// signature of Guardian over the summary. A proposal of the transaction must hold the
    /// signatures of enough cosigners. `nonce` is the account nonce after the transaction, and
    /// `prev_commitment` the commitment of the state that the transaction executes against.
    pub(crate) async fn push_delta(
        &self,
        nonce: u64,
        prev_commitment: Word,
        summary: &TransactionSummary,
    ) -> Result<Signature, GuardedClientError> {
        let body = json!({
            "account_id": self.account_id.to_hex(),
            "nonce": nonce,
            "prev_commitment": prev_commitment.to_hex(),
            "delta_payload": { "data": STANDARD.encode(summary.to_bytes()) },
        });
        let delta: AckedDelta = self.call(Method::POST, "/delta", &body, &[]).await?;

        let bytes = hex::decode(delta.ack_sig.trim_start_matches("0x"))
            .map_err(|err| invalid(&format!("invalid Guardian signature: {err}")))?;
        let signature = match delta.ack_scheme.as_str() {
            FALCON_SCHEME => FalconSignature::read_from_bytes(&bytes).map(Signature::from),
            ECDSA_SCHEME => EcdsaSignature::read_from_bytes(&bytes).map(Signature::EcdsaK256Keccak),
            other => {
                return Err(invalid(&format!("unsupported Guardian signature scheme {other}")));
            },
        };
        signature.map_err(|err| invalid(&format!("invalid Guardian signature: {err}")))
    }

    /// Returns the summary of the proposal with ID `proposal_id`.
    pub(crate) async fn get_delta_proposal(
        &self,
        proposal_id: Word,
    ) -> Result<TransactionSummary, GuardedClientError> {
        let query = json!({
            "account_id": self.account_id.to_hex(),
            "commitment": proposal_id.to_hex(),
        });
        let proposal: DeltaObject =
            self.call(Method::GET, "/delta/proposal/single", &query, &[]).await?;

        let payload: ProposalPayload = serde_json::from_value(proposal.delta_payload)
            .map_err(|err| invalid(&err.to_string()))?;
        let summary: TransactionSummary = decode_encoded(payload.tx_summary)?;
        if summary.to_commitment() != proposal_id {
            return Err(invalid("the summary of the proposal does not match its ID"));
        }
        Ok(summary)
    }

    /// Returns one page of the canonical transactions of the account, newest first. `limit` caps
    /// the page size, and `cursor` is the `next_cursor` of the previous page.
    pub(crate) async fn get_delta_history(
        &self,
        limit: Option<u32>,
        cursor: Option<&str>,
    ) -> Result<HistoryPage, GuardedClientError> {
        let mut query = json!({ "account_id": self.account_id.to_hex() });
        // Guardian reads both as strings, and leaves an absent one out of the signed query.
        if let Some(limit) = limit {
            query["limit"] = Value::String(limit.to_string());
        }
        if let Some(cursor) = cursor {
            query["cursor"] = Value::String(cursor.to_owned());
        }
        self.call(Method::GET, "/delta/history", &query, &[]).await
    }

    /// Returns the proposals of the account that Guardian has not executed or submitted yet.
    pub(crate) async fn get_delta_proposals(
        &self,
    ) -> Result<Vec<PendingProposal>, GuardedClientError> {
        let query = json!({ "account_id": self.account_id.to_hex() });
        let response: ProposalsResponse =
            self.call(Method::GET, "/delta/proposal", &query, &[]).await?;

        response
            .proposals
            .into_iter()
            .map(|proposal| {
                let payload: ProposalPayload = serde_json::from_value(proposal.delta_payload)
                    .map_err(|err| invalid(&err.to_string()))?;
                let summary: TransactionSummary = decode_encoded(payload.tx_summary)?;
                let signers = match proposal.status {
                    Some(ProposalStatus::Pending { cosigner_sigs }) => cosigner_sigs
                        .into_iter()
                        .map(|signature| parse_word(&signature.signer_id))
                        .collect::<Result<_, _>>()?,
                    _ => Vec::new(),
                };
                Ok(PendingProposal {
                    proposal_id: summary.to_commitment(),
                    nonce: proposal.nonce,
                    summary,
                    signers,
                })
            })
            .collect()
    }

    /// Asks Guardian to execute the proposal with ID `proposal_id`.
    pub(crate) async fn execute_delta_proposal(
        &self,
        proposal_id: Word,
    ) -> Result<GuardianExecution, GuardedClientError> {
        let body = json!({
            "account_id": self.account_id.to_hex(),
            "proposal_id": proposal_id.to_hex(),
        });
        let envelope: ExecutionEnvelope =
            self.call(Method::POST, "/delta/proposal/execution", &body, EXECUTE_TAG).await?;

        parse_execution(proposal_id, envelope)
    }

    /// Returns the latest execution of the proposal with ID `proposal_id`.
    pub(crate) async fn get_delta_proposal_execution(
        &self,
        proposal_id: Word,
    ) -> Result<GuardianExecution, GuardedClientError> {
        let query = json!({
            "account_id": self.account_id.to_hex(),
            "proposal_id": proposal_id.to_hex(),
        });
        let envelope: ExecutionEnvelope =
            self.call(Method::GET, "/delta/proposal/execution", &query, &[]).await?;

        parse_execution(proposal_id, envelope)
    }

    /// Returns the Guardian execution of the account in progress, or `None` if there is none.
    pub(crate) async fn get_current_execution(
        &self,
    ) -> Result<Option<GuardianExecution>, GuardedClientError> {
        let query = json!({ "account_id": self.account_id.to_hex() });
        let response: CurrentExecutionResponse =
            self.call(Method::GET, "/delta/execution/current", &query, &[]).await?;
        response
            .execution
            .map(|envelope| {
                let proposal_id = parse_word(&envelope.proposal_id)?;
                parse_execution(proposal_id, envelope)
            })
            .transpose()
    }

    /// Returns the transaction that Guardian holds at `nonce`, or `None` if it holds none.
    pub(crate) async fn get_delta_record(
        &self,
        nonce: u64,
    ) -> Result<Option<DeltaRecord>, GuardedClientError> {
        let query = json!({ "account_id": self.account_id.to_hex(), "nonce": nonce });
        match self.call(Method::GET, "/delta", &query, &[]).await {
            Ok(record) => Ok(Some(record)),
            Err(GuardedClientError::Refused { code, .. }) if code == DELTA_NOT_FOUND_CODE => {
                Ok(None)
            },
            Err(err) => Err(err),
        }
    }

    /// Asks Guardian to abandon the transaction it holds at `nonce`, which never landed. With
    /// `proposal_id`, Guardian abandons the transaction only if it is that proposal.
    pub(crate) async fn abandon_candidate(
        &self,
        nonce: u64,
        proposal_id: Option<Word>,
    ) -> Result<AbandonRequest, GuardedClientError> {
        let mut body = json!({ "account_id": self.account_id.to_hex(), "nonce": nonce });
        if let Some(proposal_id) = proposal_id {
            body["proposal_id"] = Value::String(proposal_id.to_hex());
        }
        let response: AbandonResponse =
            self.call(Method::POST, "/delta/candidate/abandon", &body, &[]).await?;
        Ok(AbandonRequest {
            state: response.state,
            commitment: parse_word(&response.commitment)?,
        })
    }

    /// Signs `payload` and sends it to `path`: as the query of a `GET`, or as the JSON body of a
    /// `POST`.
    ///
    /// A retryable refusal is sent again, up to [`MAX_RETRIES`] times. Every attempt is signed
    /// again, because a replay refusal needs a new timestamp: another client that uses the same key
    /// can move the timestamp floor.
    async fn call<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        payload: &Value,
        tag: &[u8],
    ) -> Result<R, GuardedClientError> {
        let mut signed_payload = tag.to_vec();
        signed_payload.extend(canonical_json(payload)?);
        let url = format!("{}{path}", self.endpoint);

        let mut retries = 0;
        loop {
            let mut request = self.http.request(method.clone(), &url);
            request = if method == Method::GET {
                request.query(&query_pairs(payload)?)
            } else {
                request.json(payload)
            };
            let request = request
                .timeout(REQUEST_TIMEOUT)
                .headers(self.auth_headers(&signed_payload).await?);

            let error = match request.send().await {
                Ok(response) if response.status().is_success() => {
                    return response.json().await.map_err(|err| invalid(&err.to_string()));
                },
                Ok(response) => refused(response).await,
                Err(err) => GuardedClientError::Connection(err),
            };

            let Some(delay) = retry_delay(&error).filter(|_| retries < MAX_RETRIES) else {
                return Err(error);
            };
            retries += 1;
            sleep(delay).await;
        }
    }

    /// Returns the headers that carry the signature of the cosigner over `signed_payload`.
    async fn auth_headers(&self, signed_payload: &[u8]) -> Result<HeaderMap, GuardedClientError> {
        let timestamp_ms = self.next_timestamp();
        let signed_word = request_word(self.account_id, timestamp_ms, payload_word(signed_payload));

        let signature = self
            .authenticator
            .get_signature(self.cosigner, &SigningInputs::Blind(signed_word))
            .await
            .map_err(GuardedClientError::Signing)?;
        let public_key = self.cosigner_public_key().await?;

        let mut headers = HeaderMap::new();
        headers.insert("x-pubkey", header_value(public_key_hex(&public_key)?)?);
        headers.insert("x-signature", header_value(signature_hex(&signature))?);
        headers.insert("x-timestamp", header_value(timestamp_ms.to_string())?);
        Ok(headers)
    }

    /// Returns the cosigner public key that the authenticator holds.
    async fn cosigner_public_key(&self) -> Result<PublicKey, GuardedClientError> {
        self.authenticator
            .get_public_key(self.cosigner)
            .await
            .map(|key| key.as_ref().clone())
            .ok_or(GuardedClientError::CosignerKeyNotHeld)
    }

    /// Returns a timestamp greater than the last one this client signed.
    fn next_timestamp(&self) -> u64 {
        let now_ms = crate::now_ms();
        let previous = self
            .last_timestamp_ms
            .try_update(Ordering::SeqCst, Ordering::SeqCst, |last| Some(now_ms.max(last + 1)))
            .expect("the update function always returns a value");
        now_ms.max(previous + 1)
    }
}

/// Returns the commitment of the Falcon key that the Guardian at `endpoint` signs with. The request
/// carries no signature.
pub(crate) async fn get_pubkey(
    endpoint: String,
    scheme: AuthScheme,
) -> Result<PublicKeyCommitment, GuardedClientError> {
    let url = format!("{}/pubkey", endpoint.trim_end_matches('/'));
    let request = http_client()?
        .get(url)
        .query(&[("scheme", scheme_name(scheme)?)])
        .timeout(REQUEST_TIMEOUT);
    let response = request.send().await.map_err(GuardedClientError::Connection)?;
    if !response.status().is_success() {
        return Err(refused(response).await);
    }
    let pubkey: PubkeyResponse = response.json().await.map_err(|err| invalid(&err.to_string()))?;
    Ok(PublicKeyCommitment::from(parse_word(&pubkey.commitment)?))
}

/// Returns the accounts whose approvers include the key with commitment `key`, as the Guardian at
/// `endpoint` holds them. `authenticator` signs the request with the key.
pub(crate) async fn lookup_accounts<AUTH: TransactionAuthenticator>(
    endpoint: &str,
    authenticator: &AUTH,
    key: PublicKeyCommitment,
) -> Result<Vec<AccountId>, GuardedClientError> {
    let timestamp_ms = crate::now_ms();
    let signature = authenticator
        .get_signature(key, &SigningInputs::Blind(lookup_word(timestamp_ms, key.into())))
        .await
        .map_err(GuardedClientError::Signing)?;
    let public_key = authenticator
        .get_public_key(key)
        .await
        .map(|public_key| public_key.as_ref().clone())
        .ok_or(GuardedClientError::CosignerKeyNotHeld)?;

    let mut headers = HeaderMap::new();
    headers.insert("x-pubkey", header_value(public_key_hex(&public_key)?)?);
    headers.insert("x-signature", header_value(signature_hex(&signature))?);
    headers.insert("x-timestamp", header_value(timestamp_ms.to_string())?);
    let response = http_client()?
        .get(format!("{}/state/lookup", endpoint.trim_end_matches('/')))
        .query(&[("key_commitment", Word::from(key).to_hex())])
        .headers(headers)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(GuardedClientError::Connection)?;
    if !response.status().is_success() {
        return Err(refused(response).await);
    }

    let lookup: LookupResponse = response.json().await.map_err(|err| invalid(&err.to_string()))?;
    lookup
        .accounts
        .into_iter()
        .map(|account| {
            AccountId::from_hex(&account.account_id).map_err(|err| invalid(&err.to_string()))
        })
        .collect()
}

/// Returns the status of the Guardian at `endpoint`. The request carries no signature.
pub(crate) async fn get_status(endpoint: String) -> Result<GuardianStatus, GuardedClientError> {
    let url = format!("{}/status", endpoint.trim_end_matches('/'));
    let response = http_client()?
        .get(url)
        .timeout(REQUEST_TIMEOUT)
        .send()
        .await
        .map_err(GuardedClientError::Connection)?;
    if !response.status().is_success() {
        return Err(refused(response).await);
    }
    response.json().await.map_err(|err| invalid(&err.to_string()))
}

fn http_client() -> Result<reqwest::Client, GuardedClientError> {
    reqwest::Client::builder().build().map_err(GuardedClientError::Connection)
}

// REQUEST SIGNING
// ================================================================================================

/// Returns the bytes that Guardian hashes for a JSON request: the compact JSON of `value` with the
/// keys of every object sorted.
fn canonical_json(value: &Value) -> Result<Vec<u8>, GuardedClientError> {
    serde_json::to_vec(&sorted_keys(value)).map_err(|err| invalid(&err.to_string()))
}

fn sorted_keys(value: &Value) -> Value {
    match value {
        Value::Object(map) => {
            let mut entries: Vec<_> = map.iter().collect();
            entries.sort_by_key(|(key, _)| *key);
            Value::Object(
                entries
                    .into_iter()
                    .map(|(key, item)| (key.clone(), sorted_keys(item)))
                    .collect::<Map<_, _>>(),
            )
        },
        Value::Array(items) => Value::Array(items.iter().map(sorted_keys).collect()),
        _ => value.clone(),
    }
}

/// Returns the fields of the JSON object `payload` as query parameters. Every field must be a
/// string or a number. Guardian signs a number as JSON, so it stays a number in `payload`.
fn query_pairs(payload: &Value) -> Result<Vec<(&str, String)>, GuardedClientError> {
    let object = payload.as_object().ok_or_else(|| invalid("the query is not an object"))?;
    object
        .iter()
        .map(|(key, value)| {
            let value = match value {
                Value::String(value) => value.clone(),
                Value::Number(value) => value.to_string(),
                _ => return Err(invalid("a query field is not a string or a number")),
            };
            Ok((key.as_str(), value))
        })
        .collect()
}

/// Hashes the request bytes as 8-byte little-endian chunks, the last one zero-padded. Empty bytes
/// give the empty word.
fn payload_word(bytes: &[u8]) -> Word {
    if bytes.is_empty() {
        return Word::empty();
    }

    let elements: Vec<Felt> = bytes
        .chunks(8)
        .map(|chunk| {
            let mut chunk_bytes = [0u8; 8];
            chunk_bytes[..chunk.len()].copy_from_slice(chunk);
            reduced_felt(u64::from_le_bytes(chunk_bytes))
        })
        .collect();
    Rpo256::hash_elements(&elements)
}

/// Domain of the signed message of an account lookup, which binds no account.
const LOOKUP_DOMAIN: &[u8] = b"guardian.lookup.v1";

/// Returns the word that signs an account lookup: `hash(DOMAIN_TAG, timestamp, KEY)`, where the
/// domain tag is the hash of [`LOOKUP_DOMAIN`] as 8-byte little-endian chunks.
fn lookup_word(timestamp_ms: u64, key: Word) -> Word {
    let mut elements = Vec::with_capacity(9);
    elements.extend_from_slice(payload_word(LOOKUP_DOMAIN).as_elements());
    elements.push(reduced_felt(timestamp_ms));
    elements.extend_from_slice(key.as_elements());
    Rpo256::hash_elements(&elements)
}

/// Returns the word the cosigner signs: `hash(account_prefix, account_suffix, timestamp, PAYLOAD)`.
fn request_word(account_id: AccountId, timestamp_ms: u64, payload: Word) -> Word {
    let mut elements = Vec::with_capacity(7);
    elements.push(account_id.prefix().as_felt());
    elements.push(account_id.suffix());
    elements.push(reduced_felt(timestamp_ms));
    elements.extend_from_slice(payload.as_elements());
    Rpo256::hash_elements(&elements)
}

fn reduced_felt(value: u64) -> Felt {
    Felt::new(value % Felt::ORDER).expect("a value reduced modulo the field order is canonical")
}

/// Encodes the inner key of `public_key`, the format that Guardian reads from `x-pubkey`.
fn public_key_hex(public_key: &PublicKey) -> Result<String, GuardedClientError> {
    match public_key {
        PublicKey::Falcon512Poseidon2(key) => Ok(to_hex(&key.to_bytes())),
        PublicKey::EcdsaK256Keccak(key) => Ok(to_hex(&key.to_bytes())),
        _ => Err(GuardedClientError::UnsupportedKeyScheme),
    }
}

/// Encodes the inner signature of `signature`, the format that Guardian reads from `x-signature`.
fn signature_hex(signature: &Signature) -> String {
    match signature {
        Signature::Falcon512Poseidon2(signature) => to_hex(&signature.to_bytes()),
        Signature::EcdsaK256Keccak(signature) => to_hex(&signature.to_bytes()),
    }
}

/// Encodes `signature` as the approval of a proposal by the key `public_key`. Guardian reads the
/// signature as hex without a prefix, and needs the public key of an ECDSA signature.
fn proposal_signature(
    signature: &Signature,
    public_key: &PublicKey,
) -> Result<Value, GuardedClientError> {
    match signature {
        Signature::Falcon512Poseidon2(signature) => Ok(json!({
            "scheme": FALCON_SCHEME,
            "signature": hex::encode(signature.to_bytes()),
        })),
        Signature::EcdsaK256Keccak(signature) => Ok(json!({
            "scheme": ECDSA_SCHEME,
            "signature": hex::encode(signature.to_bytes()),
            "public_key": public_key_hex(public_key)?,
        })),
    }
}

/// Returns the name of `scheme` in the Guardian API.
fn scheme_name(scheme: AuthScheme) -> Result<&'static str, GuardedClientError> {
    match scheme {
        AuthScheme::Falcon512Poseidon2 => Ok(FALCON_SCHEME),
        AuthScheme::EcdsaK256Keccak => Ok(ECDSA_SCHEME),
        _ => Err(GuardedClientError::UnsupportedKeyScheme),
    }
}

/// Returns the auth configuration of an account with `cosigners` and a Guardian key of
/// `guardian_scheme`. An account whose keys all share one scheme uses the configuration of that
/// scheme, and any other account names the scheme of each key.
fn auth_config(
    cosigners: &[(PublicKeyCommitment, AuthScheme)],
    guardian_scheme: AuthScheme,
) -> Result<Value, GuardedClientError> {
    let commitments: Vec<String> = cosigners
        .iter()
        .map(|(commitment, _)| Word::from(*commitment).to_hex())
        .collect();
    if cosigners.iter().all(|(_, scheme)| *scheme == guardian_scheme) {
        let variant = match guardian_scheme {
            AuthScheme::Falcon512Poseidon2 => "MidenFalconRpo",
            AuthScheme::EcdsaK256Keccak => "MidenEcdsa",
            _ => return Err(GuardedClientError::UnsupportedKeyScheme),
        };
        return Ok(json!({ variant: { "cosigner_commitments": commitments } }));
    }

    let cosigners = cosigners
        .iter()
        .map(|(commitment, scheme)| {
            Ok(json!({
                "commitment": Word::from(*commitment).to_hex(),
                "scheme": scheme_name(*scheme)?,
            }))
        })
        .collect::<Result<Vec<_>, GuardedClientError>>()?;
    Ok(json!({
        "Miden": { "cosigners": cosigners, "guardian_scheme": scheme_name(guardian_scheme)? },
    }))
}

// RESPONSES
// ================================================================================================

/// The JSON body of a refusal.
#[derive(Deserialize)]
struct RefusalBody {
    code: String,
    message: String,
    #[serde(default)]
    meta: RefusalMeta,
}

#[derive(Default, Deserialize)]
struct RefusalMeta {
    #[serde(default)]
    retryable: bool,
}

#[derive(Deserialize)]
struct ConfigureResponse {
    success: bool,
    message: String,
    #[serde(default)]
    code: Option<String>,
}

#[derive(Deserialize)]
struct PubkeyResponse {
    commitment: String,
}

#[derive(Deserialize)]
struct StateResponse {
    state_json: Value,
}

#[derive(Deserialize)]
struct LookupResponse {
    accounts: Vec<LookupAccount>,
}

#[derive(Deserialize)]
struct LookupAccount {
    account_id: String,
}

#[derive(Deserialize)]
struct CurrentExecutionResponse {
    execution: Option<ExecutionEnvelope>,
}

#[derive(Deserialize)]
struct AbandonResponse {
    state: String,
    commitment: String,
}

/// A transaction that Guardian holds, with the fields that tell how an abandon request ended.
#[derive(Deserialize)]
pub(crate) struct DeltaRecord {
    #[serde(default)]
    pub(crate) new_commitment: Option<String>,
    pub(crate) status: DeltaRecordStatus,
}

#[derive(Deserialize)]
pub(crate) struct DeltaRecordStatus {
    pub(crate) status: String,
    #[serde(default)]
    pub(crate) reason: Option<String>,
}

#[derive(Deserialize)]
struct ProposalsResponse {
    proposals: Vec<ProposalObject>,
}

#[derive(Deserialize)]
struct ProposalObject {
    nonce: u64,
    delta_payload: Value,
    #[serde(default)]
    status: Option<ProposalStatus>,
}

/// The status of a proposal. Only a pending proposal carries signatures.
#[derive(Deserialize)]
#[serde(tag = "status", rename_all = "snake_case")]
enum ProposalStatus {
    Pending {
        cosigner_sigs: Vec<CosignerSignature>,
    },
    #[serde(other)]
    Other,
}

#[derive(Deserialize)]
struct CosignerSignature {
    signer_id: String,
}

/// A delta that Guardian accepted, with its signature over the summary.
#[derive(Deserialize)]
struct AckedDelta {
    ack_sig: String,
    ack_scheme: String,
}

#[derive(Deserialize)]
struct DeltaProposalResponse {
    commitment: String,
}

#[derive(Deserialize)]
struct DeltaObject {
    delta_payload: Value,
}

/// A serialized object as Guardian stores it: `data` is its base64 encoding.
#[derive(Deserialize)]
struct EncodedObject {
    data: String,
}

/// The payload of a proposal.
#[derive(Deserialize)]
struct ProposalPayload {
    tx_summary: EncodedObject,
}

#[derive(Deserialize)]
struct ExecutionEnvelope {
    #[serde(default)]
    proposal_id: String,
    state: String,
    #[serde(default)]
    error: Option<ExecutionErrorBody>,
}

#[derive(Deserialize)]
struct ExecutionErrorBody {
    code: String,
    message: String,
    #[serde(default)]
    meta: Option<Value>,
}

/// Reads the refusal in `response`, which has an error status.
async fn refused(response: reqwest::Response) -> GuardedClientError {
    let status = response.status();
    let retry_after_secs = retry_after_secs(response.headers());
    match response.json::<RefusalBody>().await {
        Ok(body) => GuardedClientError::Refused {
            code: body.code,
            message: body.message,
            retryable: body.meta.retryable,
            retry_after_secs,
        },
        // A proxy in front of Guardian can answer without the JSON body.
        Err(_) => GuardedClientError::Refused {
            code: status.as_u16().to_string(),
            message: status.canonical_reason().unwrap_or_default().to_owned(),
            retryable: matches!(
                status,
                StatusCode::SERVICE_UNAVAILABLE
                    | StatusCode::TOO_MANY_REQUESTS
                    | StatusCode::BAD_GATEWAY
            ),
            retry_after_secs,
        },
    }
}

/// Returns the delay before the request is sent again, or `None` if a retry cannot succeed.
///
/// A replay refusal needs only a new timestamp. Other retryable refusals wait for the delay that
/// Guardian asks for. A request that could not connect never reached Guardian.
fn retry_delay(error: &GuardedClientError) -> Option<Duration> {
    match error {
        GuardedClientError::Refused { code, .. } if code == REPLAY_CODE => Some(RETRY_INTERVAL),
        GuardedClientError::Refused { retryable: true, retry_after_secs, .. } => {
            Some(retry_after_secs.map_or(RETRY_INTERVAL, Duration::from_secs))
        },
        GuardedClientError::Connection(err) if is_connect_error(err) => Some(RETRY_INTERVAL),
        _ => None,
    }
}

#[cfg(not(target_arch = "wasm32"))]
fn is_connect_error(err: &reqwest::Error) -> bool {
    err.is_connect()
}

#[cfg(target_arch = "wasm32")]
fn is_connect_error(_err: &reqwest::Error) -> bool {
    false
}

/// Returns the delay that the `Retry-After` header requests, in whole seconds.
fn retry_after_secs(headers: &HeaderMap) -> Option<u64> {
    headers
        .get(RETRY_AFTER)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse().ok())
}

fn parse_execution(
    proposal_id: Word,
    envelope: ExecutionEnvelope,
) -> Result<GuardianExecution, GuardedClientError> {
    let state = match envelope.state.as_str() {
        "pending" => GuardianExecutionState::Pending,
        "proving" => GuardianExecutionState::Proving,
        "submitted" => GuardianExecutionState::Submitted,
        "committed" => GuardianExecutionState::Committed,
        "failed" => {
            let error = envelope.error.ok_or_else(|| invalid("failed execution without error"))?;
            GuardianExecutionState::Failed(ExecutionFailure {
                code: error.code,
                message: error.message,
                meta_json: error.meta.map(|meta| meta.to_string()),
            })
        },
        other => return Err(invalid(&format!("unknown execution state {other}"))),
    };

    Ok(GuardianExecution { proposal_id, state })
}

/// Decodes a `{ "data": <base64> }` JSON whose data is the serialized `T`.
fn decode_object<T: Deserializable>(json: Value) -> Result<T, GuardedClientError> {
    let encoded: EncodedObject =
        serde_json::from_value(json).map_err(|err| invalid(&err.to_string()))?;
    decode_encoded(encoded)
}

fn decode_encoded<T: Deserializable>(encoded: EncodedObject) -> Result<T, GuardedClientError> {
    let bytes = STANDARD.decode(encoded.data).map_err(|err| invalid(&err.to_string()))?;
    T::read_from_bytes(&bytes).map_err(|err| invalid(&err.to_string()))
}

fn parse_word(hex: &str) -> Result<Word, GuardedClientError> {
    Word::try_from(hex).map_err(|err| invalid(&err.to_string()))
}

// HELPERS
// ================================================================================================

/// Encodes `bytes` as `0x` followed by lowercase hex.
fn to_hex(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn header_value(value: String) -> Result<reqwest::header::HeaderValue, GuardedClientError> {
    reqwest::header::HeaderValue::try_from(value).map_err(|err| invalid(&err.to_string()))
}

fn invalid(reason: &str) -> GuardedClientError {
    GuardedClientError::InvalidResponse(reason.to_owned())
}

#[cfg(test)]
mod tests {
    use miden_protocol::account::auth::{AuthScheme, PublicKeyCommitment};
    use serde_json::json;

    use super::{
        EXECUTE_TAG,
        Felt,
        LOOKUP_DOMAIN,
        Rpo256,
        Word,
        auth_config,
        canonical_json,
        lookup_word,
        payload_word,
        reduced_felt,
    };

    #[test]
    fn canonical_json_sorts_nested_keys_and_is_compact() {
        let value = json!({ "b": 1, "a": { "d": [ { "f": "x", "e": true } ], "c": null } });

        let bytes = canonical_json(&value).unwrap();

        assert_eq!(
            String::from_utf8(bytes).unwrap(),
            r#"{"a":{"c":null,"d":[{"e":true,"f":"x"}]},"b":1}"#
        );
    }

    /// The vector of Guardian's `a_tagged_json_payload_matches_the_typescript_client` test.
    #[test]
    #[allow(clippy::unreadable_literal)]
    fn tagged_payload_matches_guardian() {
        let body = json!({ "proposal_id": "0xproposal", "account_id": "0xabc" });
        let mut signed = EXECUTE_TAG.to_vec();
        signed.extend(canonical_json(&body).unwrap());

        let digest = payload_word(&signed);

        assert_eq!(
            digest.as_elements().iter().map(Felt::as_canonical_u64).collect::<Vec<_>>(),
            [
                8769230917640929323,
                9267576103040187092,
                9755682680803901249,
                2629457888911836854
            ]
        );
    }

    #[test]
    fn auth_config_names_one_scheme_or_the_scheme_of_each_key() {
        let falcon = AuthScheme::Falcon512Poseidon2;
        let ecdsa = AuthScheme::EcdsaK256Keccak;
        let key = PublicKeyCommitment::from(Word::from([1u32, 0, 0, 0]));
        let key_hex = Word::from(key).to_hex();

        assert_eq!(
            auth_config(&[(key, falcon)], falcon).unwrap(),
            json!({ "MidenFalconRpo": { "cosigner_commitments": [key_hex] } })
        );
        assert_eq!(
            auth_config(&[(key, ecdsa)], ecdsa).unwrap(),
            json!({ "MidenEcdsa": { "cosigner_commitments": [key_hex] } })
        );
        assert_eq!(
            auth_config(&[(key, ecdsa)], falcon).unwrap(),
            json!({ "Miden": {
                "cosigners": [{ "commitment": key_hex, "scheme": "ecdsa" }],
                "guardian_scheme": "falcon",
            } })
        );
    }

    #[test]
    fn lookup_word_hashes_the_domain_tag_the_timestamp_and_the_key() {
        let key = Word::from([5u32, 6, 7, 8]);
        let tag = payload_word(LOOKUP_DOMAIN);
        let mut elements = tag.as_elements().to_vec();
        elements.push(reduced_felt(1_700_000_000_000));
        elements.extend_from_slice(key.as_elements());

        assert_eq!(lookup_word(1_700_000_000_000, key), Rpo256::hash_elements(&elements));
        assert_ne!(tag, Word::empty());
    }
}
