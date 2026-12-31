//! `update-trust.ts`: the set of Ed25519 keys, the manifest signed over its exact bytes and the
//! authenticity of what is downloaded.
//!
//! Without keys and without a signature required, the manifest only gives size and SHA-256. With
//! either, the signature is mandatory. A rotation only arrives in a manifest signed by a key that is
//! already trusted.

use std::fs;
use std::io;
use std::path::Path;

use base64::Engine as _;
use base64::alphabet::STANDARD;
use base64::engine::{DecodePaddingMode, GeneralPurpose, GeneralPurposeConfig};
use ed25519_dalek::{Signature, Verifier as _, VerifyingKey};
use hub_js::{JsValue, KeyOrder};

use super::contract::{
    TrustAuth, TrustKey, TrustSet, integer_at, is_hex64, is_key_id, is_semver, object, string_at,
    text, unknown_key,
};

/// The DER of a `SubjectPublicKeyInfo` of Ed25519, before the 32 bytes of the key.
const SPKI_PREFIX: [u8; 12] = [
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];

/// `Buffer.from(text, "base64")`: what is not of an alphabet is skipped and `=` ends the data.
fn decoded(value: &str) -> Vec<u8> {
    let mut clean: String = value
        .chars()
        .take_while(|character| *character != '=')
        .filter_map(|character| match character {
            '-' => Some('+'),
            '_' => Some('/'),
            other if other.is_ascii_alphanumeric() || "+/".contains(other) => Some(other),
            _ => None,
        })
        .collect();
    if clean.len() % 4 == 1 {
        clean.pop();
    }
    let lenient = GeneralPurposeConfig::new()
        .with_decode_padding_mode(DecodePaddingMode::Indifferent)
        .with_decode_allow_trailing_bits(true);
    GeneralPurpose::new(&STANDARD, lenient)
        .decode(clean)
        .unwrap_or_default()
}

/// Bytes past the structure are ignored, as `createPublicKey` does.
fn key_bytes(spki: &str) -> Option<[u8; 32]> {
    let der = decoded(spki);
    der.strip_prefix(&SPKI_PREFIX)?.get(..32)?.try_into().ok()
}

fn array(value: Option<&JsValue>) -> Option<&[JsValue]> {
    match value {
        Some(JsValue::Array(items)) => Some(items),
        _ => None,
    }
}

/// Refuses repeated ids, keys that are not Ed25519 SPKI and unknown properties. With
/// `require_active` a key that is not revoked is needed: a next set without any would close the
/// channel. With `schema`, the shape of the file of the package.
pub fn parse_trust_set(value: &JsValue, require_active: bool, schema: bool) -> Option<TrustSet> {
    let keys = array(value.get("keys"))?;
    let revoked = array(value.get("revoked"))?;
    let allowed: &[&str] = if schema {
        &["schema", "keys", "revoked"]
    } else {
        &["keys", "revoked"]
    };
    if unknown_key(value, allowed).is_some() {
        return None;
    }
    if schema && value.get("schema") != Some(&JsValue::Number(1.0)) {
        return None;
    }
    let mut found = TrustSet::default();
    for entry in keys {
        let id = string_at(entry, "id")
            .filter(|id| is_key_id(id) && !found.keys.iter().any(|key| key.id == *id))?;
        let ed25519_spki_b64 = string_at(entry, "ed25519_spki_b64")?;
        key_bytes(&ed25519_spki_b64)?;
        if unknown_key(entry, &["id", "ed25519_spki_b64"]).is_some() {
            return None;
        }
        found.keys.push(TrustKey {
            id,
            ed25519_spki_b64,
        });
    }
    let mut ids = Vec::new();
    for id in revoked {
        let id = id.as_str_units()?.to_string_lossy();
        if !is_key_id(&id) {
            return None;
        }
        if !ids.contains(&id) {
            ids.push(id);
        }
    }
    if require_active && !found.keys.iter().any(|key| !ids.contains(&key.id)) {
        return None;
    }
    found.revoked = ids;
    Some(found)
}

/// The trust of the package. A file that is there and is not valid is not the same as no keys: that
/// would weaken the verification.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Bundled {
    Absent,
    Found(TrustSet),
    Invalid,
}

pub fn load_bundled(path: &Path) -> Bundled {
    let source = match fs::read(path) {
        Ok(source) => source,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Bundled::Absent,
        Err(_) => return Bundled::Invalid,
    };
    hub_js::parse(&String::from_utf8_lossy(&source))
        .ok()
        .and_then(|value| parse_trust_set(&value, false, true))
        .map_or(Bundled::Invalid, Bundled::Found)
}

/// The set adopted after a rotation replaces the one of the package; revocations add up. A revoked
/// key stays in the list: its presence keeps the signature required.
pub fn effective_trust(bundled: Option<&TrustSet>, adopted: Option<&TrustSet>) -> TrustSet {
    let base = adopted.or(bundled).cloned().unwrap_or_default();
    let mut revoked: Vec<String> = Vec::new();
    let all = [bundled, adopted, Some(&base)];
    for id in all.into_iter().flatten().flat_map(|set| &set.revoked) {
        if !revoked.contains(id) {
            revoked.push(id.clone());
        }
    }
    TrustSet {
        keys: base.keys,
        revoked,
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub size: u64,
    pub sha256: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Manifest {
    pub version: String,
    pub assets: Vec<Asset>,
    pub next_trust: Option<TrustSet>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Verified {
    pub manifest: Manifest,
    pub trust: TrustAuth,
    /// The key that signed, only with `publisher_authenticated`.
    pub key_id: Option<String>,
}

/// Why a manifest is not accepted.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Rejected {
    Manifest,
    Signature,
}

/// The canonical form of the manifest: keys sorted, no spaces, assets by name.
fn canonical(manifest: &Manifest) -> String {
    let mut assets: Vec<&Asset> = manifest.assets.iter().collect();
    assets.sort_by(|a, b| a.name.encode_utf16().cmp(b.name.encode_utf16()));
    let assets = assets.into_iter().map(|asset| {
        #[allow(clippy::cast_precision_loss)]
        let size = asset.size as f64;
        object([
            ("name", text(&asset.name)),
            ("size", JsValue::Number(size)),
            ("sha256", text(&asset.sha256)),
        ])
    });
    let mut entries = vec![
        ("schema".into(), JsValue::Number(1.0)),
        ("version".into(), text(&manifest.version)),
        ("assets".into(), JsValue::Array(assets.collect())),
    ];
    if let Some(trust) = &manifest.next_trust {
        entries.push(("next_trust".into(), trust.to_js()));
    }
    hub_js::canonical(&JsValue::Object(entries), KeyOrder::CodeUnits)
}

fn parse_manifest(raw: &[u8]) -> Option<Manifest> {
    let value = hub_js::parse(&String::from_utf8_lossy(raw)).ok()?;
    if value.get("schema") != Some(&JsValue::Number(1.0)) {
        return None;
    }
    let version = string_at(&value, "version").filter(|version| is_semver(version))?;
    let entries = array(value.get("assets"))?;
    if unknown_key(&value, &["schema", "version", "assets", "next_trust"]).is_some() {
        return None;
    }
    let mut assets: Vec<Asset> = Vec::new();
    for entry in entries {
        let name = string_at(entry, "name")
            .filter(|name| !name.is_empty() && !assets.iter().any(|asset| asset.name == *name))?;
        let sha256 = string_at(entry, "sha256").filter(|digest| is_hex64(digest))?;
        let size = integer_at(entry, "size").filter(|size| *size > 0.0)?;
        if unknown_key(entry, &["name", "size", "sha256"]).is_some() {
            return None;
        }
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let size = size as u64;
        assets.push(Asset { name, size, sha256 });
    }
    let next_trust = match value.get("next_trust") {
        None => None,
        Some(found) => Some(parse_trust_set(found, true, false)?),
    };
    let manifest = Manifest {
        version,
        assets,
        next_trust,
    };
    // The signature covers the exact bytes: no equivalent variant of them is accepted.
    (canonical(&manifest).as_bytes() == raw).then_some(manifest)
}

fn signature(raw: &[u8]) -> Option<(String, Vec<u8>)> {
    let value = hub_js::parse(&String::from_utf8_lossy(raw)).ok()?;
    let JsValue::Object(entries) = &value else {
        return None;
    };
    if entries.len() != 2 {
        return None;
    }
    Some((
        string_at(&value, "key_id")?,
        decoded(&string_at(&value, "sig_b64")?),
    ))
}

/// With keys or `require_signature`, the signature has to come from a current key that is not
/// revoked. Without them the manifest is `integrity_only` and its `next_trust` is dropped: a
/// rotation without signature cannot plant keys.
pub fn verify_manifest(
    raw: &[u8],
    signed: Option<&[u8]>,
    trust: &TrustSet,
    require_signature: bool,
) -> Result<Verified, Rejected> {
    let mut manifest = parse_manifest(raw).ok_or(Rejected::Manifest)?;
    if !require_signature && trust.keys.is_empty() {
        manifest.next_trust = None;
        return Ok(Verified {
            manifest,
            trust: TrustAuth::IntegrityOnly,
            key_id: None,
        });
    }
    let (key_id, bytes) = signed.and_then(signature).ok_or(Rejected::Signature)?;
    let key = trust
        .keys
        .iter()
        .find(|key| key.id == key_id && !trust.revoked.contains(&key.id))
        .and_then(|key| key_bytes(&key.ed25519_spki_b64))
        .and_then(|bytes| VerifyingKey::from_bytes(&bytes).ok())
        .ok_or(Rejected::Signature)?;
    let bytes = Signature::from_slice(&bytes).map_err(|_| Rejected::Signature)?;
    key.verify(raw, &bytes).map_err(|_| Rejected::Signature)?;
    Ok(Verified {
        manifest,
        trust: TrustAuth::PublisherAuthenticated,
        key_id: Some(key_id),
    })
}
