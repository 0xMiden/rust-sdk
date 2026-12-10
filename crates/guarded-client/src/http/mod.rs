//! HTTP client for the REST API of Guardian.
//!
//! A cosigner of the account signs every request. The signed message commits to the account, a
//! timestamp, and the canonical JSON of the request (see [`signing`]). The responses that need more
//! than decoding are parsed in [`responses`].

use std::fmt::Display;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use miden_client::transaction::{TransactionRequest, TransactionSummary};
use miden_protocol::Word;
use miden_protocol::account::auth::{AuthScheme, PublicKey, PublicKeyCommitment, Signature};
use miden_protocol::account::{Account, AccountId};
use miden_protocol::crypto::dsa::ecdsa_k256_keccak::Signature as EcdsaSignature;
use miden_protocol::crypto::dsa::falcon512_poseidon2::Signature as FalconSignature;
use miden_protocol::utils::serde::{Deserializable, Serializable};
use miden_tx::auth::{SigningInputs, TransactionAuthenticator};
use reqwest::header::{HeaderMap, RETRY_AFTER};
use reqwest::{Method, RequestBuilder, StatusCode};
use serde::Deserialize;
use serde::de::DeserializeOwned;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::errors::{GuardedClientError, refusal_codes};
use crate::types::{
    AbandonRequest,
    AbandonState,
    AbandonStatus,
    GuardianExecution,
    GuardianStatus,
    HistoryPage,
    PendingProposal,
};
use crate::{Proposal, sleep};

mod responses;
mod signing;

use responses::{DeltaRecord, ExecutionEnvelope, HistoryResponse};
use signing::{
    EXECUTE_TAG,
    canonical_json,
    lookup_word,
    payload_word,
    public_key_hex,
    query_pairs,
    request_word,
    signature_hex,
};

/// Refusal code of a request whose timestamp is not above the last one Guardian accepted from the
/// same signer.
const REPLAY_CODE: &str = "authentication_replay";

const MAX_RETRIES: usize = 4;
/// Delay before a retry.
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
            endpoint: endpoint.to_owned(),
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
            return Err(invalid(format_args!(
                "Guardian returned the state of account {} instead of {}",
                account.id(),
                self.account_id,
            )));
        }
        Ok(account)
    }

    /// Submits `proposal`, which `request` reproduces, with the cosigner as its proposer.
    pub(crate) async fn push_delta_proposal(
        &self,
        proposal: &Proposal,
        request: &TransactionRequest,
    ) -> Result<(), GuardedClientError> {
        let Proposal {
            summary,
            signature,
            nonce,
            base_commitment,
        } = proposal;
        let public_key = public_key_of(&*self.authenticator, self.cosigner).await?;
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
            .map_err(|err| invalid(format_args!("invalid Guardian signature: {err}")))?;
        let signature = match delta.ack_scheme.as_str() {
            FALCON_SCHEME => FalconSignature::read_from_bytes(&bytes).map(Signature::from),
            ECDSA_SCHEME => EcdsaSignature::read_from_bytes(&bytes).map(Signature::EcdsaK256Keccak),
            other => {
                return Err(invalid(format_args!("unsupported Guardian signature scheme {other}")));
            },
        };
        signature.map_err(|err| invalid(format_args!("invalid Guardian signature: {err}")))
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

        let summary: TransactionSummary = decode_encoded(proposal.delta_payload.tx_summary)?;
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
        let page: HistoryResponse = self.call(Method::GET, "/delta/history", &query, &[]).await?;
        page.parse()
    }

    /// Returns the proposals of the account that Guardian has not executed or submitted yet.
    /// Guardian lists only pending proposals.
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
                let summary: TransactionSummary =
                    decode_encoded(proposal.delta_payload.tx_summary)?;
                let signers = proposal
                    .status
                    .cosigner_sigs
                    .iter()
                    .map(|signature| {
                        parse_word(&signature.signer_id).map(PublicKeyCommitment::from)
                    })
                    .collect::<Result<_, _>>()?;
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

        envelope.parse()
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

        envelope.parse()
    }

    /// Returns the Guardian execution of the account in progress, or `None` if there is none.
    pub(crate) async fn get_current_execution(
        &self,
    ) -> Result<Option<GuardianExecution>, GuardedClientError> {
        let query = json!({ "account_id": self.account_id.to_hex() });
        let response: CurrentExecutionResponse =
            self.call(Method::GET, "/delta/execution/current", &query, &[]).await?;
        response.execution.map(ExecutionEnvelope::parse).transpose()
    }

    /// Returns how the request to abandon the transaction at `nonce`, with account commitment
    /// `commitment`, ended, from the transaction that Guardian holds at the nonce.
    pub(crate) async fn get_abandon_status(
        &self,
        nonce: u64,
        commitment: Word,
    ) -> Result<AbandonStatus, GuardedClientError> {
        let query = json!({ "account_id": self.account_id.to_hex(), "nonce": nonce });
        match self.call::<DeltaRecord>(Method::GET, "/delta", &query, &[]).await {
            Ok(record) => record.abandon_status(commitment),
            Err(err) if err.refusal_code() == Some(refusal_codes::DELTA_NOT_FOUND) => {
                Ok(AbandonStatus::Unexpected)
            },
            Err(err) => Err(err),
        }
    }

    /// Asks Guardian to abandon the transaction of the proposal with ID `proposal_id`, which it
    /// holds at `nonce` and which never landed.
    pub(crate) async fn abandon_candidate(
        &self,
        nonce: u64,
        proposal_id: Word,
    ) -> Result<AbandonRequest, GuardedClientError> {
        let body = json!({
            "account_id": self.account_id.to_hex(),
            "nonce": nonce,
            "proposal_id": proposal_id.to_hex(),
        });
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
    /// A replay refusal, or a request that could not connect, is sent again up to [`MAX_RETRIES`]
    /// times. Every attempt is signed again, because a replay refusal needs a new timestamp:
    /// another client that uses the same key can move the timestamp floor. Other refusals go to the
    /// caller, even retryable ones, because sending a write again can repeat it.
    async fn call<R: DeserializeOwned>(
        &self,
        method: Method,
        path: &str,
        payload: &Value,
        tag: &[u8],
    ) -> Result<R, GuardedClientError> {
        let mut signed_payload = tag.to_vec();
        signed_payload.extend(canonical_json(payload)?);
        let url = endpoint_url(&self.endpoint, path);

        let mut retries = 0;
        loop {
            let mut request = self.http.request(method.clone(), &url);
            request = if method == Method::GET {
                request.query(&query_pairs(payload)?)
            } else {
                request.json(payload)
            };
            let timestamp_ms = self.next_timestamp();
            let signed_word =
                request_word(self.account_id, timestamp_ms, payload_word(&signed_payload));
            let headers =
                signed_headers(&*self.authenticator, self.cosigner, signed_word, timestamp_ms)
                    .await?;

            let error = match send(request.headers(headers)).await {
                Ok(response) => return Ok(response),
                Err(error) => error,
            };

            if retries == MAX_RETRIES || !is_safe_to_retry(&error) {
                return Err(error);
            }
            retries += 1;
            sleep(RETRY_INTERVAL).await;
        }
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

// GUARDIAN ENDPOINT
// ================================================================================================

/// Returns the commitment of the `scheme` key that the Guardian at `guardian_endpoint` signs with.
/// A guarded account stores it, so the account is built with it.
///
/// # Errors
///
/// - Returns [`GuardedClientError::UnsupportedKeyScheme`] if Guardian has no key of `scheme`.
/// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
pub async fn guardian_key(
    guardian_endpoint: &str,
    scheme: AuthScheme,
) -> Result<PublicKeyCommitment, GuardedClientError> {
    let request = http_client()?
        .get(endpoint_url(guardian_endpoint, "/pubkey"))
        .query(&[("scheme", scheme_name(scheme)?)]);
    let pubkey: PubkeyResponse = send(request).await?;
    Ok(PublicKeyCommitment::from(parse_word(&pubkey.commitment)?))
}

/// Returns the status of the Guardian at `guardian_endpoint`.
///
/// # Errors
///
/// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
pub async fn guardian_status(
    guardian_endpoint: &str,
) -> Result<GuardianStatus, GuardedClientError> {
    let status: StatusResponse =
        send(http_client()?.get(endpoint_url(guardian_endpoint, "/status"))).await?;
    Ok(GuardianStatus {
        status: status.status,
        version: status.version,
        environment: status.environment,
        execution_enabled: status.execution.enabled,
    })
}

/// Returns the accounts whose approvers include the key with commitment `key`, as the Guardian at
/// `guardian_endpoint` holds them. `authenticator` signs the request with the key. Open an account
/// with [`crate::GuardedClient::open`].
///
/// # Errors
///
/// - Returns [`GuardedClientError::CosignerKeyNotHeld`] if `authenticator` does not hold the key.
/// - Returns [`GuardedClientError::Refused`] if Guardian refuses the request.
pub async fn find_accounts<AUTH: TransactionAuthenticator>(
    guardian_endpoint: &str,
    authenticator: &AUTH,
    key: PublicKeyCommitment,
) -> Result<Vec<AccountId>, GuardedClientError> {
    let timestamp_ms = crate::now_ms();
    let signed_word = lookup_word(timestamp_ms, key.into());
    let request = http_client()?
        .get(endpoint_url(guardian_endpoint, "/state/lookup"))
        .query(&[("key_commitment", Word::from(key).to_hex())])
        .headers(signed_headers(authenticator, key, signed_word, timestamp_ms).await?);
    let lookup: LookupResponse = send(request).await?;

    lookup
        .accounts
        .iter()
        .map(|account| parse_account_id(&account.account_id))
        .collect()
}

// TRANSPORT
// ================================================================================================

/// Sends `request` and decodes its JSON answer.
async fn send<R: DeserializeOwned>(request: RequestBuilder) -> Result<R, GuardedClientError> {
    match request.timeout(REQUEST_TIMEOUT).send().await {
        Ok(response) if response.status().is_success() => response.json().await.map_err(invalid),
        Ok(response) => Err(refused(response).await),
        Err(err) => Err(GuardedClientError::Connection(err)),
    }
}

/// Returns the headers that carry the signature of the `key` over `signed_word`, the message of a
/// request signed at `timestamp_ms`.
async fn signed_headers<AUTH: TransactionAuthenticator>(
    authenticator: &AUTH,
    key: PublicKeyCommitment,
    signed_word: Word,
    timestamp_ms: u64,
) -> Result<HeaderMap, GuardedClientError> {
    let signature = authenticator
        .get_signature(key, &SigningInputs::Blind(signed_word))
        .await
        .map_err(GuardedClientError::Signing)?;
    let public_key = public_key_of(authenticator, key).await?;

    let mut headers = HeaderMap::new();
    headers.insert("x-pubkey", header_value(public_key_hex(&public_key)?)?);
    headers.insert("x-signature", header_value(signature_hex(&signature))?);
    headers.insert("x-timestamp", header_value(timestamp_ms.to_string())?);
    Ok(headers)
}

/// Returns the public key with commitment `key` that `authenticator` holds.
async fn public_key_of<AUTH: TransactionAuthenticator>(
    authenticator: &AUTH,
    key: PublicKeyCommitment,
) -> Result<PublicKey, GuardedClientError> {
    authenticator
        .get_public_key(key)
        .await
        .map(|public_key| public_key.as_ref().clone())
        .ok_or(GuardedClientError::CosignerKeyNotHeld)
}

fn endpoint_url(endpoint: &str, path: &str) -> String {
    format!("{}{path}", endpoint.trim_end_matches('/'))
}

fn http_client() -> Result<reqwest::Client, GuardedClientError> {
    reqwest::Client::builder().build().map_err(GuardedClientError::Connection)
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

/// Returns `true` if sending the request again can succeed and cannot repeat it: a replay refusal
/// needs only a new timestamp, and a request that could not connect never reached Guardian.
fn is_safe_to_retry(error: &GuardedClientError) -> bool {
    match error {
        GuardedClientError::Refused { code, .. } => code == REPLAY_CODE,
        GuardedClientError::Connection(err) => is_connect_error(err),
        _ => false,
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

// REQUEST BODIES
// ================================================================================================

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
    code: Option<String>,
}

#[derive(Deserialize)]
struct PubkeyResponse {
    commitment: String,
}

#[derive(Deserialize)]
struct StatusResponse {
    status: String,
    version: String,
    environment: String,
    execution: ExecutionSetting,
}

#[derive(Deserialize)]
struct ExecutionSetting {
    enabled: bool,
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
    state: AbandonState,
    commitment: String,
}

#[derive(Deserialize)]
struct ProposalsResponse {
    proposals: Vec<ProposalObject>,
}

#[derive(Deserialize)]
struct ProposalObject {
    nonce: u64,
    delta_payload: ProposalPayload,
    status: PendingStatus,
}

#[derive(Deserialize)]
struct PendingStatus {
    cosigner_sigs: Vec<CosignerSignature>,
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
    delta_payload: ProposalPayload,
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

/// Decodes a `{ "data": <base64> }` JSON whose data is the serialized `T`.
fn decode_object<T: Deserializable>(json: Value) -> Result<T, GuardedClientError> {
    let encoded: EncodedObject = serde_json::from_value(json).map_err(invalid)?;
    decode_encoded(encoded)
}

fn decode_encoded<T: Deserializable>(encoded: EncodedObject) -> Result<T, GuardedClientError> {
    let bytes = STANDARD.decode(encoded.data).map_err(invalid)?;
    T::read_from_bytes(&bytes).map_err(invalid)
}

fn parse_word(hex: &str) -> Result<Word, GuardedClientError> {
    Word::try_from(hex).map_err(invalid)
}

fn parse_account_id(hex: &str) -> Result<AccountId, GuardedClientError> {
    AccountId::from_hex(hex).map_err(invalid)
}

// HELPERS
// ================================================================================================

/// Encodes `bytes` as `0x` followed by lowercase hex.
fn to_hex(bytes: &[u8]) -> String {
    format!("0x{}", hex::encode(bytes))
}

fn header_value(value: String) -> Result<reqwest::header::HeaderValue, GuardedClientError> {
    reqwest::header::HeaderValue::try_from(value).map_err(invalid)
}

fn invalid(reason: impl Display) -> GuardedClientError {
    GuardedClientError::InvalidResponse(reason.to_string())
}

#[cfg(test)]
mod tests {
    use miden_protocol::account::auth::{AuthScheme, PublicKeyCommitment};
    use serde_json::json;

    use super::{Word, auth_config};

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
}
