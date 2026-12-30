//! OAuth of the Google sources: authorization with PKCE and renewal of the access token.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_js::JsValue;
use hub_store::Secret;
use hub_store::vault::Vault;
use sha2::{Digest, Sha256};
use tokio::sync::OnceCell;
use url::form_urlencoded;

use crate::connectors::http::{Bearer, Web, WebBody, WebRequest};
use crate::context::Clock;
use crate::data::{Data, string, to_text, truthy};
use crate::error::{Error, Result};
use crate::module::{JobFailure, Reply};

pub const SCOPES: [&str; 7] = [
    "https://www.googleapis.com/auth/calendar.readonly",
    "https://www.googleapis.com/auth/meetings.space.readonly",
    "https://www.googleapis.com/auth/drive.readonly",
    "https://www.googleapis.com/auth/documents.readonly",
    "https://www.googleapis.com/auth/contacts.readonly",
    "https://www.googleapis.com/auth/contacts.other.readonly",
    "https://www.googleapis.com/auth/directory.readonly",
];
pub const GMAIL_SCOPE: &str = "https://www.googleapis.com/auth/gmail.readonly";
/// Lets the hub send to the connected account itself. Requested only with `gmail_send_enabled`.
pub const GMAIL_SEND_SCOPE: &str = "https://www.googleapis.com/auth/gmail.send";

const AUTHORIZATION: &str = "https://accounts.google.com/o/oauth2/v2/auth";
const TOKEN: &str = "https://oauth2.googleapis.com/token";
const CONSENT_MS: i64 = 600_000;
/// A token is renewed this long before it expires.
const MARGIN_MS: f64 = 60_000.0;
const PATIENCE: Duration = Duration::from_secs(30);

/// The scopes a source with this configuration asks for.
pub fn scopes(config: Option<&JsValue>) -> Vec<&'static str> {
    let flag = |key: &str| config.and_then(|config| config.get(key));
    let mut scopes = SCOPES.to_vec();
    if flag("gmail_enabled") != Some(&JsValue::Bool(false)) {
        scopes.push(GMAIL_SCOPE);
    }
    if flag("gmail_send_enabled") == Some(&JsValue::Bool(true)) {
        scopes.push(GMAIL_SEND_SCOPE);
    }
    scopes
}

#[derive(Clone)]
struct Pending {
    connector: String,
    verifier: Secret<String>,
    expires: i64,
    gmail_send: bool,
}

/// What the return of the browser authorized.
pub struct Authorized {
    pub connector: String,
    /// Asking for the send scope is not having it.
    pub gmail_send_requested: bool,
}

type Renewal = Arc<OnceCell<Result<Secret<String>, ContractError>>>;

pub struct GoogleAuth {
    vault: Arc<Vault>,
    web: Arc<dyn Web>,
    clock: Arc<dyn Clock>,
    redirect_url: String,
    pending: Mutex<HashMap<String, Pending>>,
    renewals: Mutex<HashMap<String, Renewal>>,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn random(bytes: usize) -> Result<String> {
    let mut buffer = vec![0; bytes];
    getrandom::fill(&mut buffer).map_err(|_| ContractError::internal())?;
    Ok(URL_SAFE_NO_PAD.encode(buffer))
}

/// `key` of a stored credential when it is a non empty value.
fn given(credential: Option<&JsValue>, key: &str) -> Option<String> {
    let value = credential.and_then(|credential| credential.get(key));
    value.filter(|value| truthy(Some(value))).map(to_text)
}

/// `Number(value)`.
fn number(value: Option<&JsValue>) -> Option<f64> {
    match value? {
        JsValue::Number(number) => Some(*number),
        JsValue::Bool(flag) => Some(f64::from(u8::from(*flag))),
        JsValue::Null => Some(0.0),
        value => to_text(value).trim().parse().ok(),
    }
}

impl GoogleAuth {
    pub fn new(
        vault: Arc<Vault>,
        web: Arc<dyn Web>,
        clock: Arc<dyn Clock>,
        redirect_url: String,
    ) -> Self {
        Self {
            vault,
            web,
            clock,
            redirect_url,
            pending: Mutex::default(),
            renewals: Mutex::default(),
        }
    }

    pub fn redirect_url(&self) -> &str {
        &self.redirect_url
    }

    /// A stored credential. Its content must not reach an answer or a log.
    pub fn credential(&self, key: &str) -> Result<Option<Secret<JsValue>>> {
        Ok(self.vault.read(key)?)
    }

    /// The URL of the browser authorization of `connector`, valid for ten minutes.
    pub fn start(&self, connector: &str, scopes: &[&str], gmail_send: bool) -> Result<String> {
        let client = self.credential("google-client")?;
        let client = client.as_ref().map(Secret::expose);
        let client_id = given(client, "client_id");
        let message = "Configurá el client ID de una aplicación OAuth de escritorio de Google";
        check(client_id.is_some(), message, 409)?;
        let (state, verifier) = (random(32)?, random(48)?);
        let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(verifier.as_bytes()));
        let now = self.clock.now_ms();
        let mut pending = lock(&self.pending);
        pending.retain(|_, waiting| waiting.expires >= now);
        let waiting = Pending {
            connector: connector.to_owned(),
            verifier: Secret::new(verifier),
            expires: now + CONSENT_MS,
            gmail_send,
        };
        pending.insert(state.clone(), waiting);
        let query = form_urlencoded::Serializer::new(String::new())
            .append_pair("client_id", &client_id.unwrap_or_default())
            .append_pair("redirect_uri", &self.redirect_url)
            .append_pair("response_type", "code")
            .append_pair("scope", &scopes.join(" "))
            .append_pair("state", &state)
            .append_pair("access_type", "offline")
            .append_pair("prompt", "consent")
            .append_pair("code_challenge_method", "S256")
            .append_pair("code_challenge", &challenge)
            .finish();
        Ok(format!("{AUTHORIZATION}?{query}"))
    }

    /// Exchanges the code of the return for the tokens of the source. A `state` works once.
    pub async fn complete(&self, state: &str, code: &str) -> Result<Authorized> {
        let waiting = lock(&self.pending).remove(state);
        let now = self.clock.now_ms();
        let waiting = waiting.filter(|waiting| waiting.expires > now);
        let message = "La autorización venció o no corresponde a este hub";
        check(waiting.is_some(), message, 400)?;
        let waiting = waiting.ok_or_else(ContractError::internal)?;
        let client = self.credential("google-client")?;
        let client = client.ok_or_else(ContractError::internal)?;
        let mut fields = client_fields(client.expose());
        fields.extend([
            ("code", Secret::new(code.to_owned())),
            ("code_verifier", waiting.verifier),
            ("redirect_uri", Secret::new(self.redirect_url.clone())),
            ("grant_type", Secret::new("authorization_code".to_owned())),
        ]);
        let tokens = self.exchange(fields).await?;
        self.store_tokens(&waiting.connector, Data::default(), tokens.expose())?;
        Ok(Authorized {
            connector: waiting.connector,
            gmail_send_requested: waiting.gmail_send,
        })
    }

    /// Whether Google reported `scope` with the last exchange or renewal.
    pub fn granted(&self, connector: &str, scope: &str) -> Result<bool> {
        let tokens = self.credential(connector)?;
        let granted = tokens.and_then(|tokens| {
            let granted = tokens.expose().get("scope");
            let text = granted.filter(|value| matches!(value, JsValue::String(_)));
            string(text)
        });
        Ok(granted.is_some_and(|granted| granted.split(' ').any(|one| one == scope)))
    }

    /// The access token of a source, renewed when it is about to expire or was `rejected`.
    /// Concurrent requests of one source share a single renewal and its outcome.
    pub async fn token(&self, connector: &str, rejected: Option<&str>) -> Result<Secret<String>> {
        let tokens = self.credential(connector)?;
        let tokens = tokens.as_ref().map(Secret::expose);
        let access = given(tokens, "access_token");
        let message = "Conectá la cuenta de Google para sincronizar";
        check(access.is_some(), message, 409)?;
        let access = access.unwrap_or_default();
        let expires = number(tokens.and_then(|tokens| tokens.get("expires_at")));
        let fresh = |expires: f64| expires > self.clock.now_ms() as f64 + MARGIN_MS;
        // Another request may already have replaced the token that was just rejected.
        if rejected != Some(access.as_str()) && expires.is_some_and(fresh) {
            return Ok(Secret::new(access));
        }
        let renewal = lock(&self.renewals)
            .entry(connector.to_owned())
            .or_default()
            .clone();
        let renew = || async { self.renew(connector).await.map_err(ContractError::from) };
        let outcome = renewal.get_or_init(renew).await.clone();
        let mut renewals = lock(&self.renewals);
        if renewals
            .get(connector)
            .is_some_and(|one| Arc::ptr_eq(one, &renewal))
        {
            renewals.remove(connector);
        }
        Ok(outcome?)
    }

    async fn renew(&self, connector: &str) -> Result<Secret<String>> {
        let client = self.credential("google-client")?;
        let client = client.as_ref().map(Secret::expose);
        let tokens = self.credential(connector)?;
        let tokens = tokens.as_ref().map(Secret::expose);
        let refresh = given(tokens, "refresh_token");
        let message = "Volvé a conectar Google para renovar el acceso";
        let ready = given(client, "client_id").is_some() && refresh.is_some();
        check(ready, message, 409)?;
        let mut fields = client_fields(client.unwrap_or(&JsValue::Null));
        fields.extend([
            ("refresh_token", Secret::new(refresh.unwrap_or_default())),
            ("grant_type", Secret::new("refresh_token".to_owned())),
        ]);
        let fresh = self.exchange(fields).await?;
        self.store_tokens(connector, Data::new(tokens), fresh.expose())?;
        let access = given(Some(fresh.expose()), "access_token");
        Ok(Secret::new(access.unwrap_or_default()))
    }

    /// `{...stored, ...fresh, expires_at}`.
    fn store_tokens(&self, connector: &str, mut stored: Data, fresh: &JsValue) -> Result<()> {
        stored.assign(fresh);
        let seconds = fresh
            .get("expires_in")
            .filter(|value| **value != JsValue::Null);
        let seconds = seconds.map_or(Some(3600.0), |value| number(Some(value)));
        let expires = seconds.map_or(JsValue::Null, |seconds| {
            JsValue::Number(self.clock.now_ms() as f64 + seconds * 1000.0)
        });
        stored.put("expires_at".into(), expires);
        Ok(self
            .vault
            .save(connector, &Secret::new(stored.into_value()))?)
    }

    async fn exchange(
        &self,
        fields: Vec<(&'static str, Secret<String>)>,
    ) -> Result<Secret<JsValue>> {
        let fields = fields
            .iter()
            .map(|(name, value)| (*name, value.expose().clone()))
            .collect();
        let request = WebRequest {
            method: "POST",
            url: TOKEN.to_owned(),
            headers: Vec::new(),
            body: Some(WebBody::Form(fields)),
            timeout: PATIENCE,
        };
        let answer = self.web.send(request).await;
        let answer = answer.map_err(Error::from)?;
        let message =
            "Google no pudo autorizar o renovar la cuenta; revisá el cliente OAuth y reconectá";
        check(answer.ok(), message, 409)?;
        let result = answer.json().map_err(Error::from)?;
        let access = matches!(result.get("access_token"), Some(JsValue::String(_)));
        check(access, "Google no devolvió un token de acceso", 502)?;
        Ok(Secret::new(result))
    }
}

/// `client_id` and, when the client has one, `client_secret`.
fn client_fields(client: &JsValue) -> Vec<(&'static str, Secret<String>)> {
    ["client_id", "client_secret"]
        .into_iter()
        .filter_map(|key| Some((key, Secret::new(given(Some(client), key)?))))
        .collect()
}

/// The bearer of one Google source.
pub struct GoogleBearer<'a> {
    pub google: &'a GoogleAuth,
    pub connector: &'a str,
}

impl Bearer for GoogleBearer<'_> {
    fn token<'a>(&'a self, rejected: Option<&'a str>) -> Reply<'a, Secret<String>, JobFailure> {
        Box::pin(async move { Ok(self.google.token(self.connector, rejected).await?) })
    }
}
