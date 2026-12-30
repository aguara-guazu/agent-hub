use aes_gcm::aead::{AeadInOut, KeyInit};
use aes_gcm::{Aes256Gcm, Nonce, Tag};
use base64::{
    Engine as _,
    engine::general_purpose::{STANDARD_NO_PAD, URL_SAFE_NO_PAD},
};
use ed25519_dalek::{Signature, Signer, SigningKey, Verifier, VerifyingKey};
use hkdf::Hkdf;
use hpke::{
    Deserializable, Kem as KemTrait, OpModeR, OpModeS, Serializable, aead::AesGcm256,
    kdf::HkdfSha256, kem::X25519HkdfSha256, setup_receiver, setup_sender,
};
use hub_contracts::Secret;
use hub_contracts::interhub::InterhubPeerIdentity;
use hub_js::{JsValue, KeyOrder, canonical};
use sha2::{Digest, Sha256};
use zeroize::Zeroizing;

use crate::NetError;

const ED25519_SPKI_PREFIX: &[u8] = &[
    0x30, 0x2a, 0x30, 0x05, 0x06, 0x03, 0x2b, 0x65, 0x70, 0x03, 0x21, 0x00,
];
type Kem = X25519HkdfSha256;
type Aead = AesGcm256;
type Kdf = HkdfSha256;

#[derive(Clone, Debug)]
pub struct Identity {
    public: InterhubPeerIdentity,
    seed: Secret,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct BoxValue {
    pub nonce: String,
    pub ciphertext: String,
    pub tag: String,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Envelope {
    pub enc: String,
    pub ciphertext: String,
}

fn info(purpose: &str) -> Vec<u8> {
    format!("agenthub-sharing-v1:{purpose}").into_bytes()
}

fn encode(bytes: impl AsRef<[u8]>) -> String {
    URL_SAFE_NO_PAD.encode(bytes)
}

fn decode(value: &str, code: &'static str) -> Result<Vec<u8>, NetError> {
    URL_SAFE_NO_PAD
        .decode(value)
        .map_err(|_| NetError::invalid(code, "codificación base64url inválida"))
}

/// `Buffer.from(text, 'base64')`: both alphabets, other characters skipped, `=` ends the data.
pub(crate) fn lenient_base64(text: &str) -> Vec<u8> {
    let mut symbols: String = text
        .chars()
        .take_while(|c| *c != '=')
        .filter_map(|c| match c {
            '-' => Some('+'),
            '_' => Some('/'),
            c if c.is_ascii_alphanumeric() || c == '+' || c == '/' => Some(c),
            _ => None,
        })
        .collect();
    if symbols.len() % 4 == 1 {
        symbols.pop();
    }
    // Unused trailing bits are ignored by Node; they are cleared so the strict decoder accepts them.
    if !symbols.len().is_multiple_of(4) {
        const ALPHABET: &str = "ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
        if let Some(last) = symbols.pop() {
            let mask = if symbols.len() % 4 == 1 { 0x30 } else { 0x3c };
            let index = ALPHABET.find(last).unwrap_or_default() & mask;
            symbols.push(ALPHABET.as_bytes()[index] as char);
        }
    }
    STANDARD_NO_PAD.decode(symbols).unwrap_or_default()
}

/// ECMAScript `\s`, which unlike `char::is_whitespace` has U+FEFF and not U+0085.
pub(crate) fn is_js_space(c: char) -> bool {
    matches!(c, '\t'..='\r' | ' ' | '\u{a0}' | '\u{1680}' | '\u{2000}'..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}' | '\u{feff}')
}

fn decode_secret(value: &Secret, code: &'static str) -> Result<Zeroizing<Vec<u8>>, NetError> {
    Ok(Zeroizing::new(decode(value.expose(), code)?))
}

fn seed_bytes(seed: &Secret) -> Result<Zeroizing<[u8; 32]>, NetError> {
    let bytes: [u8; 32] = decode_secret(seed, "identity_invalid")?
        .as_slice()
        .try_into()
        .map_err(|_| NetError::invalid("identity_invalid", "la semilla debe tener 32 bytes"))?;
    Ok(Zeroizing::new(bytes))
}

fn derived(seed: &[u8; 32], purpose: &str) -> Result<Zeroizing<[u8; 32]>, NetError> {
    let hkdf = Hkdf::<Sha256>::new(Some(&info("keys")), seed);
    let mut output = Zeroizing::new([0_u8; 32]);
    hkdf.expand(&info(purpose), output.as_mut())
        .map_err(|_| NetError::invalid("identity_invalid", "no se pudo derivar la clave"))?;
    Ok(output)
}

fn identity_digest(signing: &str, encryption: &str) -> String {
    digest(&JsValue::Object(vec![
        ("signing".into(), JsValue::String(signing.into())),
        ("encryption".into(), JsValue::String(encryption.into())),
    ]))
}

fn valid_lower_hex_64(value: &str) -> bool {
    value.len() == 64
        && value
            .bytes()
            .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte))
}

pub fn digest(value: &JsValue) -> String {
    hex::encode(Sha256::digest(
        canonical(value, KeyOrder::CodeUnits).as_bytes(),
    ))
}

pub fn identity(seed: Option<Secret>, name: impl Into<String>) -> Result<Identity, NetError> {
    let seed = match seed {
        Some(seed) => seed,
        None => {
            let mut bytes = Zeroizing::new([0_u8; 32]);
            getrandom::fill(bytes.as_mut()).map_err(|_| {
                NetError::new(500, "random_unavailable", "no se pudo generar aleatoriedad")
            })?;
            Secret::new(encode(bytes.as_ref()))
        }
    };
    let seed_bytes = seed_bytes(&seed)?;
    let signing_seed = derived(&seed_bytes, "signing")?;
    let signing_key = SigningKey::from_bytes(&signing_seed);
    let mut signing_der = ED25519_SPKI_PREFIX.to_vec();
    signing_der.extend_from_slice(signing_key.verifying_key().as_bytes());
    let signing = encode(signing_der);
    let encryption_seed = derived(&seed_bytes, "encryption")?;
    let (_, encryption_key) = Kem::derive_keypair(encryption_seed.as_ref());
    let encryption = encode(encryption_key.to_bytes());
    let public = InterhubPeerIdentity {
        id: identity_digest(&signing, &encryption),
        signing,
        encryption,
        name: name.into(),
    };
    validate_identity(&public)?;
    Ok(Identity { public, seed })
}

impl Identity {
    pub fn public(&self) -> &InterhubPeerIdentity {
        &self.public
    }
}

pub fn validate_identity(identity: &InterhubPeerIdentity) -> Result<(), NetError> {
    let name_units = identity.name.encode_utf16().count();
    if !valid_lower_hex_64(&identity.id)
        || identity.signing.len() > 200
        || identity.encryption.len() > 200
        || name_units == 0
        || name_units > 120
    {
        return Err(NetError::invalid(
            "identity_invalid",
            "identidad pública inválida",
        ));
    }
    if identity.id != identity_digest(&identity.signing, &identity.encryption) {
        return Err(NetError::invalid("identity_invalid", "Identidad alterada"));
    }
    Ok(())
}

pub fn sign(value: &JsValue, identity: &Identity) -> Result<String, NetError> {
    let seed = seed_bytes(&identity.seed)?;
    let signing_seed = derived(&seed, "signing")?;
    let key = SigningKey::from_bytes(&signing_seed);
    Ok(encode(
        key.sign(canonical(value, KeyOrder::CodeUnits).as_bytes())
            .to_bytes(),
    ))
}

fn verify_result(
    value: &JsValue,
    proof: &str,
    identity: &InterhubPeerIdentity,
) -> Result<(), NetError> {
    validate_identity(identity)?;
    let signing = decode(&identity.signing, "signature_invalid")?;
    if signing.len() != ED25519_SPKI_PREFIX.len() + 32
        || signing.get(..ED25519_SPKI_PREFIX.len()) != Some(ED25519_SPKI_PREFIX)
    {
        return Err(NetError::invalid(
            "signature_invalid",
            "clave Ed25519 inválida",
        ));
    }
    let key_bytes: [u8; 32] = signing[ED25519_SPKI_PREFIX.len()..]
        .try_into()
        .map_err(|_| NetError::invalid("signature_invalid", "clave Ed25519 inválida"))?;
    let key = VerifyingKey::from_bytes(&key_bytes)
        .map_err(|_| NetError::invalid("signature_invalid", "clave Ed25519 inválida"))?;
    let signature = Signature::from_slice(&decode(proof, "signature_invalid")?)
        .map_err(|_| NetError::invalid("signature_invalid", "firma inválida"))?;
    key.verify(canonical(value, KeyOrder::CodeUnits).as_bytes(), &signature)
        .map_err(|_| NetError::invalid("signature_invalid", "firma inválida"))
}

pub fn verify(value: &JsValue, proof: &str, identity: &InterhubPeerIdentity) -> bool {
    verify_result(value, proof, identity).is_ok()
}

pub fn random_key() -> Result<Secret, NetError> {
    let mut bytes = Zeroizing::new([0_u8; 32]);
    getrandom::fill(bytes.as_mut())
        .map_err(|_| NetError::new(500, "random_unavailable", "no se pudo generar aleatoriedad"))?;
    Ok(Secret::new(encode(bytes.as_ref())))
}

pub fn encrypt(value: &JsValue, key: &Secret, purpose: &str) -> Result<BoxValue, NetError> {
    let key = decode_secret(key, "box_invalid")?;
    let cipher = Aes256Gcm::new_from_slice(key.as_slice())
        .map_err(|_| NetError::invalid("box_invalid", "clave AES inválida"))?;
    let mut nonce_bytes = [0_u8; 12];
    getrandom::fill(&mut nonce_bytes)
        .map_err(|_| NetError::new(500, "random_unavailable", "no se pudo generar aleatoriedad"))?;
    let mut ciphertext = canonical(value, KeyOrder::CodeUnits).into_bytes();
    let nonce = Nonce::try_from(nonce_bytes.as_slice())
        .map_err(|_| NetError::invalid("box_invalid", "nonce AES inválido"))?;
    let tag = cipher
        .encrypt_inout_detached(&nonce, &info(purpose), ciphertext.as_mut_slice().into())
        .map_err(|_| NetError::invalid("box_invalid", "no se pudo cifrar"))?;
    Ok(BoxValue {
        nonce: encode(nonce_bytes),
        ciphertext: encode(ciphertext),
        tag: encode(tag),
    })
}

pub fn decrypt(box_value: &BoxValue, key: &Secret, purpose: &str) -> Result<JsValue, NetError> {
    let key = decode_secret(key, "box_invalid")?;
    let cipher = Aes256Gcm::new_from_slice(key.as_slice())
        .map_err(|_| NetError::invalid("box_invalid", "clave AES inválida"))?;
    let nonce: [u8; 12] = decode(&box_value.nonce, "box_invalid")?
        .try_into()
        .map_err(|_| NetError::invalid("box_invalid", "nonce AES inválido"))?;
    let tag: [u8; 16] = decode(&box_value.tag, "box_invalid")?
        .try_into()
        .map_err(|_| NetError::invalid("box_invalid", "tag AES inválido"))?;
    let mut ciphertext = Zeroizing::new(decode(&box_value.ciphertext, "box_invalid")?);
    let nonce = Nonce::try_from(nonce.as_slice())
        .map_err(|_| NetError::invalid("box_invalid", "nonce AES inválido"))?;
    let tag = Tag::try_from(tag.as_slice())
        .map_err(|_| NetError::invalid("box_invalid", "tag AES inválido"))?;
    cipher
        .decrypt_inout_detached(
            &nonce,
            &info(purpose),
            ciphertext.as_mut_slice().into(),
            &tag,
        )
        .map_err(|_| NetError::invalid("box_invalid", "sobre AES inválido"))?;
    let text = Zeroizing::new(
        String::from_utf8(ciphertext.as_slice().to_vec())
            .map_err(|_| NetError::invalid("box_invalid", "JSON cifrado inválido"))?,
    );
    hub_js::parse(text.as_str())
        .map_err(|_| NetError::invalid("box_invalid", "JSON cifrado inválido"))
}

pub fn seal(
    value: &JsValue,
    recipient: &InterhubPeerIdentity,
    purpose: &str,
) -> Result<Envelope, NetError> {
    validate_identity(recipient)?;
    let public = <Kem as KemTrait>::PublicKey::from_bytes(&decode(
        &recipient.encryption,
        "envelope_invalid",
    )?)
    .map_err(|_| NetError::invalid("envelope_invalid", "clave HPKE inválida"))?;
    let (enc, mut sender) = setup_sender::<Aead, Kdf, Kem>(&OpModeS::Base, &public, &info(purpose))
        .map_err(|_| NetError::invalid("envelope_invalid", "no se pudo iniciar HPKE"))?;
    let ciphertext = sender
        .seal(canonical(value, KeyOrder::CodeUnits).as_bytes(), &[])
        .map_err(|_| NetError::invalid("envelope_invalid", "no se pudo sellar HPKE"))?;
    Ok(Envelope {
        enc: encode(enc.to_bytes()),
        ciphertext: encode(ciphertext),
    })
}

pub fn unseal(
    envelope: &Envelope,
    identity: &Identity,
    purpose: &str,
) -> Result<JsValue, NetError> {
    let seed = seed_bytes(&identity.seed)?;
    let encryption_seed = derived(&seed, "encryption")?;
    let (private, _) = Kem::derive_keypair(encryption_seed.as_ref());
    let enc =
        <Kem as KemTrait>::EncappedKey::from_bytes(&decode(&envelope.enc, "envelope_invalid")?)
            .map_err(|_| NetError::invalid("envelope_invalid", "enc HPKE inválido"))?;
    let mut receiver =
        setup_receiver::<Aead, Kdf, Kem>(&OpModeR::Base, &private, &enc, &info(purpose))
            .map_err(|_| NetError::invalid("envelope_invalid", "no se pudo iniciar HPKE"))?;
    let plaintext = Zeroizing::new(
        receiver
            .open(&decode(&envelope.ciphertext, "envelope_invalid")?, &[])
            .map_err(|_| NetError::invalid("envelope_invalid", "sobre HPKE inválido"))?,
    );
    let text = Zeroizing::new(
        String::from_utf8(plaintext.as_slice().to_vec())
            .map_err(|_| NetError::invalid("envelope_invalid", "JSON HPKE inválido"))?,
    );
    hub_js::parse(text.as_str())
        .map_err(|_| NetError::invalid("envelope_invalid", "JSON HPKE inválido"))
}

pub fn recovery(phrase: Option<&str>) -> Result<(Secret, Identity), NetError> {
    let mnemonic = match phrase {
        Some(words) => {
            let normalized = words
                .split(is_js_space)
                .filter(|word| !word.is_empty())
                .map(str::to_lowercase)
                .collect::<Vec<_>>()
                .join(" ");
            bip39::Mnemonic::parse_in(bip39::Language::English, normalized).map_err(|_| {
                NetError::invalid("recovery_invalid", "Frase de recuperación inválida")
            })?
        }
        None => {
            let mut entropy = Zeroizing::new([0_u8; 32]);
            getrandom::fill(entropy.as_mut()).map_err(|_| {
                NetError::new(500, "random_unavailable", "no se pudo generar aleatoriedad")
            })?;
            bip39::Mnemonic::from_entropy_in(bip39::Language::English, entropy.as_ref()).map_err(
                |_| NetError::invalid("recovery_invalid", "Frase de recuperación inválida"),
            )?
        }
    };
    let entropy = Zeroizing::new(mnemonic.to_entropy());
    let seed: [u8; 32] = entropy.as_slice().try_into().map_err(|_| {
        NetError::invalid("recovery_invalid", "La recuperación requiere 24 palabras")
    })?;
    let seed = Zeroizing::new(seed);
    let words = Secret::new(mnemonic.to_string());
    Ok((
        words,
        identity(Some(Secret::new(encode(seed.as_ref()))), "Recuperación")?,
    ))
}
