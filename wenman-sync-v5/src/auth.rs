//! v5.1 authentication primitives.
//!
//! The wire contract is documented in `v5.1协议与迁移设计-20261225.md`.
//! Important: `canonical_json` only accepts JSON objects without floating
//! point numbers. TaskBatch payloads may contain arbitrary floats, which is
//! why they are authenticated by a detached `w5a|` attestation over the raw
//! message bytes instead of JCS.

use crate::error::{Result, SyncError};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::path::Path;

pub const AUTH_VERSION: &str = "5.1";
pub const AUTH_DOMAIN_PREFIX: &[u8] = b"wenman-v5.1\0";

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Auth {
    pub v: String,
    pub alg: String,
    pub key: String,
    pub sig: String,
}

impl Auth {
    pub fn validate_shape(&self) -> Result<()> {
        if self.v != AUTH_VERSION {
            return Err(SyncError::protocol(format!(
                "unsupported auth version {}",
                self.v
            )));
        }
        if self.alg != "ed25519" {
            return Err(SyncError::protocol(format!(
                "unsupported auth algorithm {}",
                self.alg
            )));
        }
        let key = URL_SAFE_NO_PAD
            .decode(&self.key)
            .map_err(|_| SyncError::protocol("auth key is not valid base64url"))?;
        if key.len() != 32 {
            return Err(SyncError::protocol("auth ed25519 key must be 32 bytes"));
        }
        let sig = URL_SAFE_NO_PAD
            .decode(&self.sig)
            .map_err(|_| SyncError::protocol("auth signature is not valid base64url"))?;
        if sig.len() != 64 {
            return Err(SyncError::protocol(
                "auth ed25519 signature must be 64 bytes",
            ));
        }
        Ok(())
    }
}

#[derive(Clone)]
pub struct DeviceKey {
    signing: SigningKey,
}

impl DeviceKey {
    pub fn generate() -> Result<Self> {
        let mut seed = [0u8; 32];
        getrandom::getrandom(&mut seed)
            .map_err(|error| SyncError::protocol(format!("generate device key: {error}")))?;
        Ok(Self {
            signing: SigningKey::from_bytes(&seed),
        })
    }

    pub fn from_seed(seed: [u8; 32]) -> Self {
        Self {
            signing: SigningKey::from_bytes(&seed),
        }
    }

    pub fn seed_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.signing.to_bytes())
    }

    pub fn from_seed_b64(seed: &str) -> Result<Self> {
        let bytes = URL_SAFE_NO_PAD
            .decode(seed.trim())
            .map_err(|_| SyncError::protocol("device seed is not valid base64url"))?;
        let seed: [u8; 32] = bytes
            .try_into()
            .map_err(|_| SyncError::protocol("device seed must be 32 bytes"))?;
        Ok(Self::from_seed(seed))
    }

    pub fn public_key_b64(&self) -> String {
        URL_SAFE_NO_PAD.encode(self.signing.verifying_key().to_bytes())
    }

    pub fn public_key_bytes(&self) -> [u8; 32] {
        self.signing.verifying_key().to_bytes()
    }

    pub fn sign_bytes(&self, kind: &str, canonical: &[u8]) -> Result<Auth> {
        let key = self.public_key_b64();
        let input = signed_input(kind, &key, canonical);
        let signature: Signature = self.signing.sign(&input);
        Ok(Auth {
            v: AUTH_VERSION.to_string(),
            alg: "ed25519".to_string(),
            key,
            sig: URL_SAFE_NO_PAD.encode(signature.to_bytes()),
        })
    }

    pub fn sign_value(&self, kind: &str, value: &Value) -> Result<Value> {
        let mut value = value.clone();
        if let Some(object) = value.as_object_mut() {
            object.remove("auth");
        }
        let canonical = canonical_json(&value)?;
        let auth = self.sign_bytes(kind, &canonical)?;
        let object = value
            .as_object_mut()
            .ok_or_else(|| SyncError::protocol("signed value must be an object"))?;
        object.insert(
            "auth".to_string(),
            serde_json::to_value(auth).map_err(SyncError::from)?,
        );
        Ok(value)
    }
}

/// Load (or atomically create) the device seed at `path`. The caller is
/// responsible for putting this path in a protected app-private directory.
pub fn load_or_create_key(path: &Path) -> Result<DeviceKey> {
    if path.is_file() {
        let text = std::fs::read_to_string(path)?;
        return DeviceKey::from_seed_b64(&text);
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let key = DeviceKey::generate()?;
    let temporary = path.with_extension("tmp");
    std::fs::write(&temporary, key.seed_b64())?;
    std::fs::rename(&temporary, path)?;
    Ok(key)
}

pub fn auth_from_object(object: &Value) -> Result<Auth> {
    let auth: Auth = serde_json::from_value(
        object
            .get("auth")
            .cloned()
            .ok_or_else(|| SyncError::protocol("signed object has no auth"))?,
    )?;
    auth.validate_shape()?;
    Ok(auth)
}

pub fn object_without_auth(object: &Value) -> Result<Value> {
    let mut object = object.clone();
    object
        .as_object_mut()
        .ok_or_else(|| SyncError::protocol("signed value must be an object"))?
        .remove("auth");
    Ok(object)
}

/// Verify an object carrying an inline `auth` field. Returns the verified
/// auth (caller still needs to check that `auth.key` belongs to a trusted
/// device / admin).
pub fn verify_object(kind: &str, object: &Value) -> Result<Auth> {
    let auth = auth_from_object(object)?;
    let unsigned = object_without_auth(object)?;
    verify_auth(kind, &unsigned, &auth)?;
    Ok(auth)
}

pub fn verify_auth(kind: &str, unsigned: &Value, auth: &Auth) -> Result<()> {
    auth.validate_shape()?;
    let canonical = canonical_json(unsigned)?;
    verify_bytes(kind, &canonical, auth)
}

pub fn verify_bytes(kind: &str, canonical: &[u8], auth: &Auth) -> Result<()> {
    auth.validate_shape()?;
    let key_bytes = URL_SAFE_NO_PAD
        .decode(&auth.key)
        .map_err(|_| SyncError::protocol("auth key is not valid base64url"))?;
    let key_array: [u8; 32] = key_bytes
        .try_into()
        .map_err(|_| SyncError::protocol("auth key must be 32 bytes"))?;
    let verifying = VerifyingKey::from_bytes(&key_array)
        .map_err(|error| SyncError::protocol(format!("invalid auth key: {error}")))?;
    let sig_bytes = URL_SAFE_NO_PAD
        .decode(&auth.sig)
        .map_err(|_| SyncError::protocol("auth signature is not valid base64url"))?;
    let sig_array: [u8; 64] = sig_bytes
        .try_into()
        .map_err(|_| SyncError::protocol("auth signature must be 64 bytes"))?;
    let signature = Signature::from_bytes(&sig_array);
    let input = signed_input(kind, &auth.key, canonical);
    verifying
        .verify(&input, &signature)
        .map_err(|error| SyncError::protocol(format!("auth signature verification failed: {error}")))
}

pub fn signed_input(kind: &str, key_b64: &str, canonical: &[u8]) -> Vec<u8> {
    let mut input = Vec::with_capacity(
        AUTH_DOMAIN_PREFIX.len() + kind.len() + key_b64.len() + canonical.len() + 3,
    );
    input.extend_from_slice(AUTH_DOMAIN_PREFIX);
    input.extend_from_slice(kind.as_bytes());
    input.push(0);
    input.extend_from_slice(key_b64.as_bytes());
    input.push(0);
    input.extend_from_slice(canonical);
    input
}

pub fn sha256_hex(data: &[u8]) -> String {
    let digest = Sha256::digest(data);
    let mut output = String::with_capacity(digest.len() * 2);
    for byte in digest {
        output.push_str(&format!("{byte:02x}"));
    }
    output
}

/// RFC 8785-compatible canonicalization for the restricted v5.1 signed
/// records: no floating point numbers, object keys sorted lexicographically,
/// no insignificant whitespace. Arrays keep their order.
pub fn canonical_json(value: &Value) -> Result<Vec<u8>> {
    let mut output = Vec::new();
    write_canonical(value, &mut output)?;
    Ok(output)
}

fn write_canonical(value: &Value, out: &mut Vec<u8>) -> Result<()> {
    match value {
        Value::Null => out.extend_from_slice(b"null"),
        Value::Bool(true) => out.extend_from_slice(b"true"),
        Value::Bool(false) => out.extend_from_slice(b"false"),
        Value::String(text) => {
            let encoded = serde_json::to_string(text)?;
            out.extend_from_slice(encoded.as_bytes());
        }
        Value::Number(number) => {
            if let Some(integer) = number.as_i64() {
                out.extend_from_slice(integer.to_string().as_bytes());
            } else if let Some(integer) = number.as_u64() {
                out.extend_from_slice(integer.to_string().as_bytes());
            } else {
                return Err(SyncError::protocol(
                    "v5.1 signed records must not contain floating point numbers",
                ));
            }
        }
        Value::Array(items) => {
            out.push(b'[');
            for (index, item) in items.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                write_canonical(item, out)?;
            }
            out.push(b']');
        }
        Value::Object(object) => {
            let mut sorted = BTreeMap::new();
            for (key, item) in object {
                sorted.insert(key.clone(), item.clone());
            }
            out.push(b'{');
            for (index, (key, item)) in sorted.iter().enumerate() {
                if index > 0 {
                    out.push(b',');
                }
                let encoded_key = serde_json::to_string(key)?;
                out.extend_from_slice(encoded_key.as_bytes());
                out.push(b':');
                write_canonical(item, out)?;
            }
            out.push(b'}');
        }
    }
    Ok(())
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct RootPolicy {
    pub proto: u32,
    pub kind: String,
    pub v: String,
    pub task_channel: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub media_channel: Option<String>,
    #[serde(default)]
    pub required_minor: u32,
    #[serde(default)]
    pub schemas: BTreeMap<String, u32>,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl RootPolicy {
    pub fn verify(&self) -> Result<Auth> {
        let value = serde_json::to_value(self)?;
        let auth = verify_object("root_policy", &value)?;
        if self.kind != "root_policy" || self.v != AUTH_VERSION {
            return Err(SyncError::protocol("invalid RootPolicy envelope"));
        }
        if self.task_channel.trim().is_empty() {
            return Err(SyncError::protocol("RootPolicy task_channel is empty"));
        }
        Ok(auth)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceApproval {
    pub proto: u32,
    pub kind: String,
    pub v: String,
    pub task_channel: String,
    pub device_id: String,
    pub device_key: String,
    pub inbox_channel: String,
    pub approved_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl DeviceApproval {
    pub fn verify(&self) -> Result<Auth> {
        let value = serde_json::to_value(self)?;
        let auth = verify_object("device_approval", &value)?;
        if self.kind != "device_approval" || self.v != AUTH_VERSION {
            return Err(SyncError::protocol("invalid DeviceApproval envelope"));
        }
        Ok(auth)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct DeviceRevoke {
    pub proto: u32,
    pub kind: String,
    pub v: String,
    pub task_channel: String,
    pub device_id: String,
    pub revoked_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl DeviceRevoke {
    pub fn verify(&self) -> Result<Auth> {
        let value = serde_json::to_value(self)?;
        let auth = verify_object("device_revoke", &value)?;
        if self.kind != "device_revoke" || self.v != AUTH_VERSION {
            return Err(SyncError::protocol("invalid DeviceRevoke envelope"));
        }
        Ok(auth)
    }
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct TaskAttestation {
    pub proto: u32,
    pub v: String,
    pub kind: String,
    pub target_channel: String,
    pub target_message_id: i64,
    pub target_sha256: String,
    pub batch_id: String,
    pub from: String,
    pub domain: String,
    pub op_count: usize,
    pub created_ms: i64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub auth: Option<Auth>,
}

impl TaskAttestation {
    pub fn verify(&self) -> Result<Auth> {
        let value = serde_json::to_value(self)?;
        let auth = verify_object("task_attestation", &value)?;
        if self.kind != "task_attestation" || self.v != AUTH_VERSION {
            return Err(SyncError::protocol("invalid TaskAttestation envelope"));
        }
        if self.from.trim().is_empty() || self.batch_id.trim().is_empty() {
            return Err(SyncError::protocol(
                "TaskAttestation from/batch_id is empty",
            ));
        }
        Ok(auth)
    }
}

/// Build the unsigned attestation body. The caller signs it with
/// `DeviceKey::sign_value("task_attestation", &value)`.
pub fn task_attestation_value(
    target_channel: &str,
    target_message_id: i64,
    target_sha256: &str,
    batch_id: &str,
    from: &str,
    domain: &str,
    op_count: usize,
    created_ms: i64,
) -> Value {
    serde_json::json!({
        "proto": 5,
        "v": AUTH_VERSION,
        "kind": "task_attestation",
        "target_channel": target_channel,
        "target_message_id": target_message_id,
        "target_sha256": target_sha256,
        "batch_id": batch_id,
        "from": from,
        "domain": domain,
        "op_count": op_count,
        "created_ms": created_ms,
    })
}

/// Convenience for tests and host integration: strip the `auth` field from a
/// map-like object while preserving the rest.
pub fn remove_auth_field(object: &mut Map<String, Value>) {
    object.remove("auth");
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn signed_record_round_trips_and_tamper_is_rejected() {
        let key = DeviceKey::generate().unwrap();
        let record = json!({
            "proto": 5,
            "device_id": "dev-1",
            "name": "desktop",
            "last_seen_ms": 123,
            "applied": {"video": {"basis_msg_id": 7}},
        });
        let signed = key.sign_value("device_record", &record).unwrap();
        let auth = verify_object("device_record", &signed).unwrap();
        assert_eq!(auth.key, key.public_key_b64());

        let mut tampered = signed.clone();
        tampered["last_seen_ms"] = json!(124);
        assert!(verify_object("device_record", &tampered).is_err());
    }

    #[test]
    fn canonical_json_sorts_keys_and_rejects_floats() {
        let value = json!({"b": 1, "a": "x", "nested": {"z": true, "y": null}});
        assert_eq!(
            String::from_utf8(canonical_json(&value).unwrap()).unwrap(),
            "{\"a\":\"x\",\"b\":1,\"nested\":{\"y\":null,\"z\":true}}"
        );
        assert!(canonical_json(&json!({"f": 1.25})).is_err());
    }

    #[test]
    fn root_policy_and_attestation_verify() {
        let admin = DeviceKey::generate().unwrap();
        let mut policy = RootPolicy {
            proto: 5,
            kind: "root_policy".into(),
            v: AUTH_VERSION.into(),
            task_channel: "-1001".into(),
            media_channel: Some("-1002".into()),
            required_minor: 1,
            schemas: BTreeMap::from([("video".to_string(), 1)]),
            created_ms: 10,
            auth: None,
        };
        let value = admin
            .sign_value("root_policy", &serde_json::to_value(&policy).unwrap())
            .unwrap();
        policy = serde_json::from_value(value).unwrap();
        assert_eq!(policy.verify().unwrap().key, admin.public_key_b64());

        let mut attestation =
            serde_json::to_value(task_attestation_value(
                "-1001", 42, &sha256_hex(b"{\"proto\":5}"), "batch-1", "dev-1",
                "video", 2, 20,
            ))
            .unwrap();
        attestation = admin
            .sign_value("task_attestation", &attestation)
            .unwrap();
        let parsed: TaskAttestation = serde_json::from_value(attestation).unwrap();
        assert_eq!(parsed.verify().unwrap().key, admin.public_key_b64());
    }

    #[test]
    fn key_file_round_trip() {
        let path = std::env::temp_dir().join(format!(
            "wenman-v51-key-{}-{}.txt",
            std::process::id(),
            crate::model::now_ms()
        ));
        let key = load_or_create_key(&path).unwrap();
        let loaded = load_or_create_key(&path).unwrap();
        assert_eq!(key.public_key_b64(), loaded.public_key_b64());
        let _ = std::fs::remove_file(path);
    }
}
