//! Approval codes, derived from the secret of the verifier and never stored in clear.

use hmac::digest::KeyInit;
use hmac::{Hmac, Mac};
use sha2::{Digest, Sha256};

use crate::decisions::contract::hex;

/// Base32 without `0/O`, `1/I/L` and `U`.
pub const CODE_ALPHABET: &str = "23456789ABCDEFGHJKMNPQRSTVWXYZ";
pub const CODE_LENGTH: usize = 8;

/// HMAC-SHA256 over a key block, padded or hashed as RFC 2104 does with a key of any length.
fn hmac(key: &[u8], text: &str) -> Vec<u8> {
    let mut block = [0_u8; 64];
    let hashed = Sha256::digest(key);
    let key = if key.len() > block.len() {
        hashed.as_slice()
    } else {
        key
    };
    for (slot, &byte) in block.iter_mut().zip(key) {
        *slot = byte;
    }
    let mut mac = <Hmac<Sha256> as KeyInit>::new(&block.into());
    mac.update(text.as_bytes());
    mac.finalize().into_bytes().to_vec()
}

/// Deterministic by owner, request, revision and salt: a resend rebuilds the same code. The salt
/// changes only when the code collides with another live request. Bytes above the last multiple of
/// the alphabet are rejected to avoid modulo bias.
pub fn derive_code(key: &[u8], owner: &str, request: &str, revision: i64, salt: i64) -> String {
    let alphabet = CODE_ALPHABET.as_bytes();
    let limit = 256 - 256 % alphabet.len();
    let mut code = String::new();
    let mut counter = 0_u64;
    while code.len() < CODE_LENGTH {
        let block = hmac(
            key,
            &format!("decision-code-derive\0{owner}\0{request}\0{revision}\0{salt}\0{counter}"),
        );
        for byte in block.into_iter().map(usize::from) {
            if byte < limit && code.len() < CODE_LENGTH {
                code.push(char::from(alphabet[byte % alphabet.len()]));
            }
        }
        counter += 1;
    }
    code
}

/// `XXXX-XXXX`.
pub fn format_code(code: &str) -> String {
    let head: String = code.chars().take(4).collect();
    let tail: String = code.chars().skip(4).collect();
    format!("{head}-{tail}")
}

/// What the person typed, without case, dashes or spaces; `None` when it is not a code.
pub fn normalize_code(raw: &str) -> Option<String> {
    let code: String = hub_js::upper(raw)
        .chars()
        .filter(|&char| char != '-' && !hub_contracts::memory::is_space(char))
        .collect();
    let valid = code.len() == CODE_LENGTH && code.chars().all(|char| CODE_ALPHABET.contains(char));
    valid.then_some(code)
}

/// HMAC of a code bound to its owner. The only trace of the code that is persisted.
pub fn code_hmac(key: &[u8], owner: &str, code: &str) -> String {
    hex(&hmac(key, &format!("decision-code\0{owner}\0{code}")))
}

/// Comparison of two hexadecimal digests in constant time.
pub fn same_hmac(left: &str, right: &str) -> bool {
    left.len() == right.len()
        && !left.is_empty()
        && left
            .bytes()
            .zip(right.bytes())
            .fold(0, |different, (a, b)| different | (a ^ b))
            == 0
}
