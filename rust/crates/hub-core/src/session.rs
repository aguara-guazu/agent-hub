//! Credentials: the session of the person is a signed token, the daemon carries an opaque one.
//! Neither is accepted in the place of the other.

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hmac::{Hmac, Mac};
use hub_contracts::ContractError;
use hub_contracts::core::{now_iso, sha256};
use hub_js::JsValue;
use hub_memory::Request;
use hub_memory::data::{Data, js, object};
use hub_memory::error::Result;
use sha2::Sha256;

use crate::store::{Machine, Sql, User};

pub const DAEMON_PREFIX: &str = "ahd_";

/// Mark of an account without a password.
pub const NO_PASSWORD: &str = "!";

/// Signs and reads the sessions.
pub struct Signer {
    secret: Vec<u8>,
    seconds: u64,
}

impl Signer {
    /// `seconds` is how long a session lasts.
    pub fn new(secret: &str, seconds: u64) -> Self {
        Self {
            secret: secret.as_bytes().to_vec(),
            seconds,
        }
    }

    fn mac(&self, signed: &str) -> Option<Hmac<Sha256>> {
        let mut mac = Hmac::<Sha256>::new_from_slice(&self.secret).ok()?;
        mac.update(signed.as_bytes());
        Some(mac)
    }

    pub fn sign(&self, user: &str) -> Result<String> {
        let now = now_seconds();
        let header = object([("alg", js("HS256"))]);
        let payload = object([
            ("sub", js(user)),
            ("iat", js(now)),
            ("exp", js(now.saturating_add(self.seconds))),
        ]);
        let encode = |value: &JsValue| URL_SAFE_NO_PAD.encode(hub_js::stringify(value));
        let signed = format!("{}.{}", encode(&header), encode(&payload));
        let mac = self.mac(&signed).ok_or_else(ContractError::internal)?;
        let signature = URL_SAFE_NO_PAD.encode(mac.finalize().into_bytes());
        Ok(format!("{signed}.{signature}"))
    }

    /// Id of the person, when the signature is ours and the session is still valid.
    fn read(&self, token: &str) -> Option<String> {
        let (signed, signature) = token.rsplit_once('.')?;
        let (header, payload) = signed.split_once('.')?;
        let decode = |part: &str| {
            let bytes = URL_SAFE_NO_PAD.decode(part).ok()?;
            let value = hub_js::parse(std::str::from_utf8(&bytes).ok()?).ok()?;
            Some(Data::new(Some(&value)))
        };
        let header = decode(header)?;
        if header.string("alg")? != "HS256" || header.get("crit").is_some() {
            return None;
        }
        let signature = URL_SAFE_NO_PAD.decode(signature).ok()?;
        self.mac(signed)?.verify_slice(&signature).ok()?;
        let payload = decode(payload)?;
        let now = now_seconds() as f64;
        let instant = |name: &str| match payload.get(name) {
            None => Some(None),
            Some(JsValue::Number(at)) => Some(Some(*at)),
            Some(_) => None,
        };
        if instant("exp")?? <= now || instant("nbf")?.is_some_and(|from| from > now) {
            return None;
        }
        payload.string("sub")
    }
}

fn now_seconds() -> u64 {
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH);
    now.map_or(0, |elapsed| elapsed.as_secs())
}

/// Compares digests: how long it takes tells nothing of the secret.
pub fn same_secret(given: &str, expected: &str) -> bool {
    sha256(given.as_bytes()) == sha256(expected.as_bytes())
}

pub fn token_hash(token: &str) -> String {
    sha256(token.as_bytes())
}

/// A credential for a daemon and the hash to store. It is shown once.
pub fn new_daemon_token() -> Result<(String, String)> {
    let mut bytes = [0; 32];
    getrandom::fill(&mut bytes).map_err(|_| ContractError::internal())?;
    let token = format!("{DAEMON_PREFIX}{}", URL_SAFE_NO_PAD.encode(bytes));
    let hash = token_hash(&token);
    Ok((token, hash))
}

fn refused<T>(message: &str) -> Result<T> {
    Err(ContractError::new(401, message).into())
}

pub fn bearer(request: &Request) -> Result<&str> {
    let header = request.header("authorization").unwrap_or_default();
    match (header.get(..7), header.get(7..)) {
        (Some(scheme), Some(token)) if scheme.eq_ignore_ascii_case("bearer ") => Ok(token.trim()),
        _ => refused("falta el encabezado Authorization: Bearer"),
    }
}

/// Who asks from the console.
pub fn user(sql: &Sql<'_>, signer: &Signer, request: &Request) -> Result<User> {
    let Some(id) = signer.read(bearer(request)?) else {
        return refused("token invalido o vencido");
    };
    active(sql, &id)
}

fn active(sql: &Sql<'_>, id: &str) -> Result<User> {
    match sql.user(id)?.filter(|user| user.is_active) {
        Some(user) => Ok(user),
        None => refused("usuario inexistente o inactivo"),
    }
}

/// The local daemon that asks, on behalf of its person.
pub struct Daemon {
    pub user: User,
    pub machine: Machine,
    /// Set when the credential is of a single client.
    pub agent_id: Option<String>,
}

pub fn daemon(sql: &Sql<'_>, request: &Request) -> Result<Daemon> {
    let token = sql.token_by_hash(&token_hash(bearer(request)?))?;
    let Some(token) = token.filter(|token| token.revoked_at.is_none()) else {
        return refused("token de daemon invalido o revocado");
    };
    let at = now_iso();
    if let Some(expires) = &token.expires_at
        && hub_js::parse_date(expires) < hub_js::parse_date(&at)
    {
        return refused("token de daemon vencido");
    }
    let user = active(sql, &token.user_id)?;
    let machine = match &token.machine_id {
        Some(id) => sql.machine(id)?,
        None => None,
    };
    let Some(machine) = machine else {
        return refused("el token no esta ligado a una maquina");
    };
    sql.touch_token(&token.id, &at)?;
    sql.update_machine(&machine.id, vec![("last_seen_at", at.into())])?;
    Ok(Daemon {
        user,
        machine,
        agent_id: token.agent_instance_id,
    })
}

pub fn user_or_daemon(sql: &Sql<'_>, signer: &Signer, request: &Request) -> Result<User> {
    if bearer(request)?.starts_with(DAEMON_PREFIX) {
        return Ok(daemon(sql, request)?.user);
    }
    user(sql, signer, request)
}
