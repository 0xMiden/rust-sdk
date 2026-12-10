//! The messages that sign Guardian requests, and their encodings.

use miden_protocol::account::AccountId;
use miden_protocol::account::auth::{PublicKey, Signature};
use miden_protocol::crypto::hash::rpo::Rpo256;
use miden_protocol::utils::serde::Serializable;
use miden_protocol::{Felt, Word};
use serde_json::{Map, Value};

use super::{invalid, to_hex};
use crate::errors::GuardedClientError;

/// Prefix of the signed payload of an execution request, so that its signature never authenticates
/// another request with the same body.
pub(super) const EXECUTE_TAG: &[u8] = b"guardian.ExecuteDeltaProposal\0";

/// Domain of the signed message of an account lookup, which binds no account.
const LOOKUP_DOMAIN: &[u8] = b"guardian.lookup.v1";

/// Returns the bytes that Guardian hashes for a JSON request: the compact JSON of `value` with the
/// keys of every object sorted.
pub(super) fn canonical_json(value: &Value) -> Result<Vec<u8>, GuardedClientError> {
    serde_json::to_vec(&sorted_keys(value)).map_err(invalid)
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
pub(super) fn query_pairs(payload: &Value) -> Result<Vec<(&str, String)>, GuardedClientError> {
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
pub(super) fn payload_word(bytes: &[u8]) -> Word {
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

/// Returns the word that signs an account lookup: `hash(DOMAIN_TAG, timestamp, KEY)`, where the
/// domain tag is the hash of [`LOOKUP_DOMAIN`] as 8-byte little-endian chunks.
pub(super) fn lookup_word(timestamp_ms: u64, key: Word) -> Word {
    let mut elements = Vec::with_capacity(9);
    elements.extend_from_slice(payload_word(LOOKUP_DOMAIN).as_elements());
    elements.push(reduced_felt(timestamp_ms));
    elements.extend_from_slice(key.as_elements());
    Rpo256::hash_elements(&elements)
}

/// Returns the word the cosigner signs: `hash(account_prefix, account_suffix, timestamp, PAYLOAD)`.
pub(super) fn request_word(account_id: AccountId, timestamp_ms: u64, payload: Word) -> Word {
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
pub(super) fn public_key_hex(public_key: &PublicKey) -> Result<String, GuardedClientError> {
    match public_key {
        PublicKey::Falcon512Poseidon2(key) => Ok(to_hex(&key.to_bytes())),
        PublicKey::EcdsaK256Keccak(key) => Ok(to_hex(&key.to_bytes())),
        _ => Err(GuardedClientError::UnsupportedKeyScheme),
    }
}

/// Encodes the inner signature of `signature`, the format that Guardian reads from `x-signature`.
pub(super) fn signature_hex(signature: &Signature) -> String {
    match signature {
        Signature::Falcon512Poseidon2(signature) => to_hex(&signature.to_bytes()),
        Signature::EcdsaK256Keccak(signature) => to_hex(&signature.to_bytes()),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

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
