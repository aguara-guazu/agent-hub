//! The authorization flow of `client/auth.js` and the provider over the file store.
//!
//! Against 1.0.1, a refresh holds the lock of the server, reuses what another process refreshed
//! and keeps a newer refresh token when the old one is refused.

use std::sync::{Mutex, PoisonError};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hub_contracts::Secret;
use hub_js::JsValue;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE, HeaderMap, HeaderName, HeaderValue};
use reqwest::{Client, Method, Url};
use sha2::{Digest, Sha256};

use super::json::{remove, set, string, text};
use super::store::{OAuthStore, now};
use super::{CLIENT_NAME, OAuthError, schema};
use crate::http::{AuthProvider, BoxFuture, InvalidHeader};
use crate::network::{self, FetchError, Follow, Outbound};
use crate::protocol::LATEST_PROTOCOL_VERSION;

const MAX_RESPONSE_BYTES: usize = 4 * 1024 * 1024;
/// Whole exchange of one request, redirects and body included.
use super::store::LOCK_WAIT;

/// Total time of one request. A section that holds the lock of a server makes at most one request,
/// so this is also the bound of the section and it stays below what another process waits for it.
const REQUEST_DEADLINE: Duration = Duration::from_secs(60);
const _: () = assert!(REQUEST_DEADLINE.as_secs() < LOCK_WAIT.as_secs());
const VERIFIER_CHARACTERS: &[u8] =
    b"abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789-._~";
const VERIFIER_LENGTH: usize = 43;
/// Field of the saved tokens with the origin that issued them. 1.0.1 ignores it and drops it
/// when it replaces the tokens.
const ISSUER_FIELD: &str = "issuer_origin";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Outcome {
    Authorized,
    /// The person has to open `Provider::authorization_url`.
    Redirect,
}

pub struct ProviderOptions {
    pub store: OAuthStore,
    pub server_id: String,
    pub server_url: String,
    /// Where the browser returns: the loopback address of the core.
    pub redirect_url: String,
    /// May register a client and produce the authorization URL.
    pub interactive: bool,
    /// From `network::remote_client`.
    pub client: Client,
    /// Configured headers of the server, sent only to its own origin.
    pub headers: Vec<(String, Secret)>,
}

pub struct Provider {
    store: OAuthStore,
    server_id: String,
    server_url: String,
    redirect_url: String,
    interactive: bool,
    client: Client,
    headers: HeaderMap,
    deadline: Duration,
    authorization_url: Mutex<Option<Url>>,
    /// The access token of the latest request, to tell a stale refusal from a current one.
    handed: Mutex<Option<String>>,
}

/// The saved credentials a request was made with.
#[derive(Default, PartialEq)]
struct Used {
    client: Option<(String, Option<String>)>,
    refresh_token: Option<String>,
}

struct Answer {
    status: u16,
    body: Vec<u8>,
    /// The other host that answered without the configured headers.
    withheld: Option<String>,
}

impl Answer {
    fn ok(&self) -> bool {
        (200..300).contains(&self.status)
    }

    fn client_error(&self) -> bool {
        (400..500).contains(&self.status)
    }

    fn json(&self) -> Result<JsValue, OAuthError> {
        hub_js::parse(&String::from_utf8_lossy(&self.body))
            .map_err(|_| OAuthError::Failed("la respuesta OAuth no es JSON".into()))
    }
}

/// The request got no usable answer.
enum Unanswered {
    Unreachable,
    Redirected(String),
}

impl From<Unanswered> for OAuthError {
    fn from(failure: Unanswered) -> Self {
        match failure {
            Unanswered::Unreachable => Self::Failed("fetch failed".into()),
            Unanswered::Redirected(target) => Self::Redirected(target),
        }
    }
}

struct Server {
    url: String,
    metadata: Option<JsValue>,
    resource_metadata: Option<JsValue>,
}

impl Server {
    fn token_url(&self) -> Result<Url, OAuthError> {
        match &self.metadata {
            Some(metadata) => url_of(&string(metadata, "token_endpoint").unwrap_or_default()),
            None => join(&url_of(&self.url)?, "/token"),
        }
    }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

fn url_of(value: &str) -> Result<Url, OAuthError> {
    Url::parse(value).map_err(|_| OAuthError::Failed("URL OAuth no válida".into()))
}

fn join(base: &Url, path: &str) -> Result<Url, OAuthError> {
    base.join(path)
        .map_err(|_| OAuthError::Failed("URL OAuth no válida".into()))
}

fn random<const N: usize>() -> Result<[u8; N], OAuthError> {
    let mut bytes = [0; N];
    getrandom::fill(&mut bytes)
        .map_err(|_| OAuthError::Failed("no hay una fuente de azar".into()))?;
    Ok(bytes)
}

fn verifier() -> Result<String, OAuthError> {
    let limit = 256 - 256 % VERIFIER_CHARACTERS.len();
    let mut out = String::with_capacity(VERIFIER_LENGTH);
    while out.len() < VERIFIER_LENGTH {
        for byte in random::<VERIFIER_LENGTH>()? {
            let byte = usize::from(byte);
            if byte < limit && out.len() < VERIFIER_LENGTH {
                out.push(char::from(
                    VERIFIER_CHARACTERS[byte % VERIFIER_CHARACTERS.len()],
                ));
            }
        }
    }
    Ok(out)
}

/// Same origin and path under the one the metadata declares.
fn resource_allowed(requested: &Url, configured: &Url) -> bool {
    let slashed = |url: &Url| {
        let path = url.path();
        if path.ends_with('/') {
            path.to_owned()
        } else {
            format!("{path}/")
        }
    };
    requested.origin() == configured.origin()
        && requested.path().len() >= configured.path().len()
        && slashed(requested).starts_with(&slashed(configured))
}

fn strings(value: Option<&JsValue>) -> Vec<String> {
    match value {
        Some(JsValue::Array(items)) => items
            .iter()
            .filter_map(JsValue::as_str_units)
            .map(hub_js::JsString::to_string_lossy)
            .collect(),
        _ => Vec::new(),
    }
}

/// `btoa`: one byte per character, up to U+00FF.
fn basic(client_id: &str, client_secret: &str) -> Result<String, OAuthError> {
    let bytes = format!("{client_id}:{client_secret}")
        .chars()
        .map(u8::try_from)
        .collect::<Result<Vec<_>, _>>()
        .map_err(|_| OAuthError::Failed("credenciales OAuth con caracteres no válidos".into()))?;
    Ok(format!("Basic {}", STANDARD.encode(bytes)))
}

fn client_auth_method(information: &JsValue, supported: &[String]) -> &'static str {
    const METHODS: [&str; 3] = ["client_secret_basic", "client_secret_post", "none"];
    let has_secret = information.get("client_secret").is_some();
    let supports = |method: &str| supported.iter().any(|x| x == method);
    if let Some(declared) = string(information, "token_endpoint_auth_method")
        && let Some(method) = METHODS.into_iter().find(|method| *method == declared)
        && (supported.is_empty() || supports(method))
    {
        return method;
    }
    if supported.is_empty() {
        return if has_secret { METHODS[0] } else { METHODS[2] };
    }
    if has_secret && let Some(method) = METHODS[..2].iter().find(|method| supports(method)) {
        return method;
    }
    if supports("none") || !has_secret {
        METHODS[2]
    } else {
        METHODS[1]
    }
}

/// Longest `error_description` shown.
const MAX_DESCRIPTION: usize = 300;
/// Shortest secret replaced in place; a shorter one would blot out ordinary text.
const MIN_MASKED: usize = 8;

/// Percent-decodes, leaving malformed escapes as they are.
fn percent_decoded(text: &str) -> String {
    let bytes = text.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut at = 0;
    while at < bytes.len() {
        let escaped = (bytes[at] == b'%')
            .then(|| bytes.get(at + 1..at + 3))
            .flatten()
            .filter(|hex| hex.iter().all(u8::is_ascii_hexdigit))
            .and_then(|hex| u8::from_str_radix(std::str::from_utf8(hex).ok()?, 16).ok());
        match escaped {
            Some(byte) => {
                out.push(byte);
                at += 3;
            }
            None => {
                out.push(bytes[at]);
                at += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// Whether some form of a secret is in `text`: as is, percent or form encoded, or in base64.
fn reveals(text: &str, secrets: &[String]) -> bool {
    let decoded = percent_decoded(text);
    let form = percent_decoded(&text.replace('+', " "));
    secrets.iter().filter(|x| !x.is_empty()).any(|secret| {
        [text, &decoded, &form]
            .iter()
            .any(|shown| shown.contains(secret.as_str()))
            || [
                STANDARD.encode(secret),
                URL_SAFE_NO_PAD.encode(secret),
                STANDARD.encode(secret).trim_end_matches('=').to_owned(),
            ]
            .iter()
            .any(|encoded| encoded.len() >= MIN_MASKED && text.contains(encoded.as_str()))
    })
}

/// The description with the secrets masked, or nothing when one could remain.
fn shown_description(description: &str, secrets: &[String]) -> Option<String> {
    let mut text = description.to_owned();
    for secret in secrets.iter().filter(|x| x.len() >= MIN_MASKED) {
        text = text.replace(secret.as_str(), "***");
    }
    if reveals(&text, secrets) {
        return None;
    }
    Some(text.chars().take(MAX_DESCRIPTION).collect()).filter(|x: &String| !x.is_empty())
}

/// An error response. Of the body only `error` and a masked `error_description` are shown.
fn refusal(answer: &Answer, secrets: &[String]) -> OAuthError {
    let body = String::from_utf8_lossy(&answer.body);
    let parsed = hub_js::parse(&body).ok().filter(|value| {
        value
            .get("error")
            .is_some_and(|x| x.as_str_units().is_some())
            && ["error_description", "error_uri"]
                .iter()
                .all(|key| value.get(key).is_none_or(|x| x.as_str_units().is_some()))
    });
    let code = parsed
        .as_ref()
        .and_then(|value| string(value, "error"))
        .filter(|code| {
            (1..=64).contains(&code.len())
                && code
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b'-'))
                && !reveals(code, secrets)
        });
    let message = match &code {
        Some(code) => {
            let description = parsed
                .as_ref()
                .and_then(|value| string(value, "error_description"))
                .and_then(|description| shown_description(&description, secrets));
            match description {
                Some(description) => {
                    format!("el servidor de autorización respondió {code}: {description}")
                }
                None => format!("el servidor de autorización respondió {code}"),
            }
        }
        None => format!("HTTP {}: respuesta de error OAuth no válida", answer.status),
    };
    OAuthError::Refused {
        code: code.unwrap_or_else(|| "server_error".to_owned()),
        message,
        note: withheld_note(answer),
    }
}

fn withheld_note(answer: &Answer) -> Option<String> {
    answer.withheld.as_ref().map(|host| {
        format!("el servidor de autorización está en otro host, {host}, y tus encabezados configurados no se envían ahí")
    })
}

impl Provider {
    pub fn new(options: ProviderOptions) -> Result<Self, InvalidHeader> {
        let mut headers = HeaderMap::new();
        for (name, value) in &options.headers {
            let invalid = || InvalidHeader(name.clone());
            let header = HeaderName::from_bytes(name.as_bytes()).map_err(|_| invalid())?;
            let mut value = HeaderValue::from_str(value.expose()).map_err(|_| invalid())?;
            value.set_sensitive(true);
            headers.insert(header, value);
        }
        Ok(Self {
            store: options.store,
            server_id: options.server_id,
            server_url: options.server_url,
            redirect_url: options.redirect_url,
            interactive: options.interactive,
            client: options.client,
            headers,
            deadline: REQUEST_DEADLINE,
            authorization_url: Mutex::default(),
            handed: Mutex::default(),
        })
    }

    /// Shortens the total time of each request.
    #[must_use]
    pub fn with_request_deadline(mut self, deadline: Duration) -> Self {
        self.deadline = deadline.min(REQUEST_DEADLINE);
        self
    }

    /// Only interactive flows that ended in `Outcome::Redirect` have one.
    pub fn authorization_url(&self) -> Option<String> {
        lock(&self.authorization_url).as_ref().map(Url::to_string)
    }

    /// The `state` of the pending flow, to match the return of the browser.
    pub fn pending_state(&self) -> Result<Option<String>, OAuthError> {
        Ok(string(&self.record()?, "state"))
    }

    /// Exchanges the code of the browser, refreshes, or starts a new authorization. A refusal of
    /// the client or of the grant drops the matching credentials and tries once more.
    pub async fn authorize(
        &self,
        authorization_code: Option<&str>,
        resource_metadata_url: Option<&str>,
        scope: Option<&str>,
    ) -> Result<Outcome, OAuthError> {
        let rejected = lock(&self.handed).clone();
        let mut used = Used::default();
        let error = match self
            .attempt(
                authorization_code,
                resource_metadata_url,
                scope,
                rejected.as_deref(),
                &mut used,
            )
            .await
        {
            Ok(outcome) => return Ok(outcome),
            Err(error) => error,
        };
        let OAuthError::Refused { code, .. } = &error else {
            return Err(error);
        };
        let everything = match code.as_str() {
            "invalid_client" | "unauthorized_client" => true,
            "invalid_grant" => false,
            _ => return Err(error),
        };
        {
            let _lock = self.store.lock(&self.server_id).await?;
            // A refusal of credentials that another process has replaced says nothing about the
            // saved ones.
            if self.saved_credentials()? == used {
                if everything {
                    self.store.remove(&self.server_id)?;
                } else {
                    self.update(|record| {
                        remove(record, "tokens");
                        remove(record, "tokens_saved_at");
                    })
                    .await?;
                }
            }
        }
        self.attempt(
            authorization_code,
            resource_metadata_url,
            scope,
            rejected.as_deref(),
            &mut used,
        )
        .await
    }

    fn saved_credentials(&self) -> Result<Used, OAuthError> {
        let client = self.field("client_information")?.map(|information| {
            (
                string(&information, "client_id").unwrap_or_default(),
                string(&information, "client_secret"),
            )
        });
        Ok(Used {
            client,
            refresh_token: self.token("refresh_token")?,
        })
    }

    fn record(&self) -> Result<JsValue, OAuthError> {
        Ok(self.store.record(&self.server_id, &self.server_url)?)
    }

    fn field(&self, key: &str) -> Result<Option<JsValue>, OAuthError> {
        Ok(self.record()?.get(key).cloned())
    }

    fn token(&self, key: &str) -> Result<Option<String>, OAuthError> {
        Ok(self
            .field("tokens")?
            .and_then(|tokens| string(&tokens, key))
            .filter(|value| !value.is_empty()))
    }

    async fn update(&self, change: impl FnOnce(&mut JsValue)) -> Result<(), OAuthError> {
        Ok(self
            .store
            .update(&self.server_id, &self.server_url, change)
            .await?)
    }

    async fn locked_update(&self, change: impl FnOnce(&mut JsValue)) -> Result<(), OAuthError> {
        let _lock = self.store.lock(&self.server_id).await?;
        self.update(change).await
    }

    /// The caller holds the lock.
    async fn save_tokens(&self, tokens: JsValue) -> Result<(), OAuthError> {
        self.update(|record| {
            set(record, "tokens", tokens);
            set(record, "tokens_saved_at", text(&now()));
            remove(record, "code_verifier");
            remove(record, "state");
        })
        .await
    }

    /// What no error may repeat: the configured header values, the saved tokens and `sent`.
    fn secrets(&self, sent: impl IntoIterator<Item = String>) -> Vec<String> {
        let mut secrets: Vec<String> = sent.into_iter().collect();
        for value in self.headers.values() {
            if let Ok(value) = value.to_str() {
                secrets.push(value.to_owned());
            }
        }
        for key in ["access_token", "refresh_token", "id_token"] {
            if let Ok(Some(token)) = self.token(key) {
                secrets.push(token);
            }
        }
        // The credential of an `Authorization` value on its own.
        let credentials: Vec<String> = secrets
            .iter()
            .filter_map(|value| {
                let (scheme, credential) = value.split_once(' ')?;
                ["basic", "bearer"]
                    .contains(&scheme.to_ascii_lowercase().as_str())
                    .then(|| credential.to_owned())
            })
            .collect();
        secrets.extend(credentials);
        secrets
    }

    /// One request. Protocol headers replace configured ones of the same name.
    async fn request(
        &self,
        method: Method,
        url: Url,
        own: HeaderMap,
        body: Option<String>,
        follow: Follow,
    ) -> Result<Answer, Unanswered> {
        tokio::time::timeout(self.deadline, self.exchange(method, url, own, body, follow))
            .await
            .unwrap_or(Err(Unanswered::Unreachable))
    }

    async fn exchange(
        &self,
        method: Method,
        url: Url,
        own: HeaderMap,
        body: Option<String>,
        follow: Follow,
    ) -> Result<Answer, Unanswered> {
        let mut configured = self.headers.clone();
        for name in own.keys() {
            configured.remove(name);
        }
        let outbound = Outbound {
            method,
            url,
            own,
            configured,
            home: Url::parse(&self.server_url).ok(),
            body,
        };
        let reply = network::fetch(&self.client, outbound, follow)
            .await
            .map_err(|error| match error {
                // Path and query come from the server and may repeat what was sent.
                FetchError::LeftOrigin(target) => {
                    Unanswered::Redirected(Url::parse(&target).map_or_else(
                        |_| "otro origen".to_owned(),
                        |url| url.origin().ascii_serialization(),
                    ))
                }
                _ => Unanswered::Unreachable,
            })?;
        let withheld = reply.left_for.filter(|_| reply.withheld);
        let mut response = reply.response;
        let status = response.status().as_u16();
        let mut body = Vec::new();
        while let Some(chunk) = response
            .chunk()
            .await
            .map_err(|_| Unanswered::Unreachable)?
        {
            if body.len() + chunk.len() > MAX_RESPONSE_BYTES {
                return Err(Unanswered::Unreachable);
            }
            body.extend_from_slice(&chunk);
        }
        Ok(Answer {
            status,
            body,
            withheld,
        })
    }

    /// A discovery request, repeated without protocol headers when it gets no answer.
    async fn get(&self, url: &Url, accept: bool) -> Option<Answer> {
        let mut headers = HeaderMap::new();
        headers.insert(
            "mcp-protocol-version",
            HeaderValue::from_static(LATEST_PROTOCOL_VERSION),
        );
        if accept {
            headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        }
        for headers in [headers, HeaderMap::new()] {
            if let Ok(answer) = self
                .request(Method::GET, url.clone(), headers, None, Follow::Any)
                .await
            {
                return Some(answer);
            }
        }
        None
    }

    /// RFC 9728: the path-aware document, then the root one.
    async fn resource_metadata(&self, declared: Option<&str>) -> Result<JsValue, OAuthError> {
        let server = url_of(&self.server_url)?;
        let declared = declared.and_then(|declared| Url::parse(declared).ok());
        let path = server.path().strip_suffix('/').unwrap_or(server.path());
        let answer = match &declared {
            Some(url) => self.get(url, false).await,
            None => {
                let mut url = join(
                    &server,
                    &format!("/.well-known/oauth-protected-resource{path}"),
                )?;
                url.set_query(server.query());
                let answer = self.get(&url, false).await;
                let missed = answer
                    .as_ref()
                    .is_none_or(|x| x.client_error() && server.path() != "/");
                if missed {
                    let root = join(&server, "/.well-known/oauth-protected-resource")?;
                    self.get(&root, false).await
                } else {
                    answer
                }
            }
        };
        let answer = answer.filter(Answer::ok).ok_or_else(|| {
            OAuthError::Failed("el server no publica los metadatos del recurso".into())
        })?;
        let metadata = answer.json()?;
        schema::resource_metadata(&metadata)?;
        Ok(metadata)
    }

    /// RFC 8414 and OpenID Connect Discovery, in the order of the SDK.
    async fn server_metadata(&self, server: &str) -> Result<Option<JsValue>, OAuthError> {
        let url = url_of(server)?;
        let path = url.path().strip_suffix('/').unwrap_or(url.path());
        let mut candidates = vec![
            (
                format!("/.well-known/oauth-authorization-server{path}"),
                false,
            ),
            (format!("/.well-known/openid-configuration{path}"), true),
        ];
        if url.path() != "/" {
            candidates.push((format!("{path}/.well-known/openid-configuration"), true));
        }
        for (candidate, openid) in candidates {
            let Some(answer) = self.get(&join(&url, &candidate)?, true).await else {
                continue;
            };
            if answer.client_error() {
                continue;
            }
            if !answer.ok() {
                return Err(OAuthError::Failed(format!(
                    "HTTP {} al leer los metadatos del servidor de autorización",
                    answer.status
                )));
            }
            let metadata = answer.json()?;
            if openid {
                schema::openid_metadata(&metadata)?;
            } else {
                schema::server_metadata(&metadata)?;
            }
            return Ok(Some(metadata));
        }
        Ok(None)
    }

    async fn discover(&self, resource_metadata_url: Option<&str>) -> Result<Server, OAuthError> {
        // A server without resource metadata is its own authorization server.
        let resource_metadata = self.resource_metadata(resource_metadata_url).await.ok();
        let declared = resource_metadata
            .as_ref()
            .and_then(|metadata| {
                strings(metadata.get("authorization_servers"))
                    .into_iter()
                    .next()
            })
            .filter(|server| !server.is_empty());
        let url = match declared {
            Some(url) => url,
            None => join(&url_of(&self.server_url)?, "/")?.to_string(),
        };
        Ok(Server {
            metadata: self.server_metadata(&url).await?,
            url,
            resource_metadata,
        })
    }

    /// The `resource` of RFC 8707, only when the server publishes resource metadata.
    fn resource(&self, metadata: Option<&JsValue>) -> Result<Option<Url>, OAuthError> {
        let Some(declared) = metadata.and_then(|metadata| string(metadata, "resource")) else {
            return Ok(None);
        };
        let mut requested = url_of(&self.server_url)?;
        requested.set_fragment(None);
        let declared_url = url_of(&declared)?;
        if !resource_allowed(&requested, &declared_url) {
            return Err(OAuthError::Failed(format!(
                "Protected resource {declared} does not match expected {requested} (or origin)"
            )));
        }
        Ok(Some(declared_url))
    }

    fn client_metadata(&self) -> JsValue {
        let list = |items: &[&str]| JsValue::Array(items.iter().map(|x| text(x)).collect());
        let mut metadata = JsValue::Object(Vec::new());
        set(&mut metadata, "client_name", text(CLIENT_NAME));
        set(&mut metadata, "redirect_uris", list(&[&self.redirect_url]));
        set(
            &mut metadata,
            "grant_types",
            list(&["authorization_code", "refresh_token"]),
        );
        set(&mut metadata, "response_types", list(&["code"]));
        set(&mut metadata, "token_endpoint_auth_method", text("none"));
        metadata
    }

    /// Dynamic client registration, RFC 7591.
    async fn register(&self, server: &Server, scope: Option<&str>) -> Result<JsValue, OAuthError> {
        let url = match &server.metadata {
            Some(metadata) => {
                url_of(&string(metadata, "registration_endpoint").ok_or_else(|| {
                    OAuthError::Failed(
                        "Incompatible auth server: does not support dynamic client registration"
                            .into(),
                    )
                })?)?
            }
            None => join(&url_of(&server.url)?, "/register")?,
        };
        let mut body = self.client_metadata();
        if let Some(scope) = scope {
            set(&mut body, "scope", text(scope));
        }
        let mut headers = HeaderMap::new();
        headers.insert(CONTENT_TYPE, HeaderValue::from_static("application/json"));
        let answer = self
            .request(
                Method::POST,
                url,
                headers,
                Some(hub_js::stringify(&body)),
                Follow::SameServer,
            )
            .await?;
        if !answer.ok() {
            return Err(refusal(&answer, &self.secrets([])));
        }
        schema::registration(&answer.json()?)
    }

    async fn token_request(
        &self,
        server: &Server,
        mut params: Vec<(String, String)>,
        information: &JsValue,
        resource: Option<&Url>,
    ) -> Result<JsValue, OAuthError> {
        let url = server.token_url()?;
        let issuer = url.origin().ascii_serialization();
        let mut headers = HeaderMap::new();
        headers.insert(
            CONTENT_TYPE,
            HeaderValue::from_static("application/x-www-form-urlencoded"),
        );
        headers.insert(ACCEPT, HeaderValue::from_static("application/json"));
        if let Some(resource) = resource {
            params.push(("resource".into(), resource.to_string()));
        }
        let supported = strings(
            server
                .metadata
                .as_ref()
                .and_then(|x| x.get("token_endpoint_auth_methods_supported")),
        );
        let client_id = string(information, "client_id").unwrap_or_default();
        let client_secret = string(information, "client_secret").unwrap_or_default();
        let mut authorization = None;
        match client_auth_method(information, &supported) {
            "client_secret_basic" => {
                if client_secret.is_empty() {
                    return Err(OAuthError::Failed(
                        "client_secret_basic authentication requires a client_secret".into(),
                    ));
                }
                let header = basic(&client_id, &client_secret)?;
                let mut value = HeaderValue::from_str(&header)
                    .map_err(|_| OAuthError::Failed("credenciales OAuth no válidas".into()))?;
                value.set_sensitive(true);
                headers.insert(AUTHORIZATION, value);
                authorization = Some(header);
            }
            method => {
                params.push(("client_id".into(), client_id));
                if method == "client_secret_post" && !client_secret.is_empty() {
                    params.push(("client_secret".into(), client_secret.clone()));
                }
            }
        }
        let body = reqwest::Url::parse_with_params("http://form.invalid", &params)
            .ok()
            .and_then(|url| url.query().map(str::to_owned))
            .unwrap_or_default();
        let answer = self
            .request(Method::POST, url, headers, Some(body), Follow::SameServer)
            .await?;
        if !answer.ok() {
            let sent = params
                .into_iter()
                .filter(|(name, _)| {
                    matches!(
                        name.as_str(),
                        "refresh_token" | "code" | "code_verifier" | "client_secret"
                    )
                })
                .map(|(_, value)| value)
                .chain([client_secret])
                .chain(authorization);
            return Err(refusal(&answer, &self.secrets(sent)));
        }
        let mut tokens = schema::tokens(&answer.json()?)?;
        set(&mut tokens, ISSUER_FIELD, text(&issuer));
        Ok(tokens)
    }

    /// Why the saved tokens must not travel: another server issued them. Tokens saved by 1.0.1
    /// do not say who did.
    fn issued_elsewhere(&self, server: &Server) -> Result<Option<String>, OAuthError> {
        let Some(issuer) = self.token(ISSUER_FIELD)? else {
            return Ok(None);
        };
        let announced = server.token_url()?;
        let same =
            Url::parse(&issuer).is_ok_and(|issuer| network::same_server(&issuer, &announced));
        Ok((!same).then(|| {
            format!(
                "los tokens guardados los emitió {issuer} y el server ahora anuncia {}",
                announced.origin().ascii_serialization()
            )
        }))
    }

    /// Before a new authorization at another server: what the previous one issued is dropped. A
    /// client the person typed is theirs to replace.
    async fn leave_issuer(&self, note: &str) -> Result<(), OAuthError> {
        let _lock = self.store.lock(&self.server_id).await?;
        let registered = self.field("client_information")?;
        if registered
            .as_ref()
            .is_some_and(|information| information.get("redirect_uris").is_none())
        {
            return Err(OAuthError::Failed(format!(
                "{note}. Volvé a cargar el cliente OAuth de ese servidor en Agent Hub."
            )));
        }
        self.update(|record| {
            for key in ["client_information", "tokens", "tokens_saved_at"] {
                remove(record, key);
            }
        })
        .await
    }

    /// Refreshes under the lock. `rejected` is the access token the server refused.
    async fn refresh(
        &self,
        server: &Server,
        information: &JsValue,
        resource: Option<&Url>,
        rejected: Option<&str>,
        sent: &mut Used,
    ) -> Result<(), OAuthError> {
        let _lock = self.store.lock(&self.server_id).await?;
        *sent = self.saved_credentials()?;
        let current = self.token("access_token")?;
        if rejected.is_some() && current.is_some() && current.as_deref() != rejected {
            return Ok(());
        }
        if let Some(note) = self.issued_elsewhere(server)? {
            return Err(OAuthError::AuthorizationRequired { note: Some(note) });
        }
        let Some(used) = self.token("refresh_token")? else {
            return Err(OAuthError::Failed("no hay un token de refresco".into()));
        };
        let params = vec![
            ("grant_type".into(), "refresh_token".into()),
            ("refresh_token".into(), used.clone()),
        ];
        match self
            .token_request(server, params, information, resource)
            .await
        {
            Ok(fresh) => {
                let mut tokens = JsValue::Object(Vec::new());
                set(&mut tokens, "refresh_token", text(&used));
                if let JsValue::Object(entries) = fresh {
                    for (key, value) in entries {
                        set(&mut tokens, &key.to_string_lossy(), value);
                    }
                }
                self.save_tokens(tokens).await
            }
            // A process without the lock, such as 1.0.1, rotated the token meanwhile.
            Err(_) if self.token("refresh_token")?.is_some_and(|x| x != used) => Ok(()),
            Err(error) => Err(error),
        }
    }

    async fn attempt(
        &self,
        authorization_code: Option<&str>,
        resource_metadata_url: Option<&str>,
        scope: Option<&str>,
        rejected: Option<&str>,
        used: &mut Used,
    ) -> Result<Outcome, OAuthError> {
        *used = self.saved_credentials()?;
        let server = self.discover(resource_metadata_url).await?;
        let resource = self.resource(server.resource_metadata.as_ref())?;
        let scope = scope
            .filter(|scope| !scope.is_empty())
            .map(str::to_owned)
            .or_else(|| {
                let supported = server.resource_metadata.as_ref()?.get("scopes_supported");
                Some(strings(supported).join(" ")).filter(|x| !x.is_empty())
            });
        if self.interactive
            && authorization_code.is_none()
            && let Some(note) = self.issued_elsewhere(&server)?
        {
            self.leave_issuer(&note).await?;
        }
        let information = match self.field("client_information")? {
            Some(information) => information,
            None => {
                if authorization_code.is_some() {
                    return Err(OAuthError::Failed(
                        "Existing OAuth client information is required when exchanging an authorization code"
                            .into(),
                    ));
                }
                if !self.interactive {
                    return Err(OAuthError::Failed(
                        "OAuth client information must be saveable for dynamic registration".into(),
                    ));
                }
                let information = self.register(&server, scope.as_deref()).await?;
                let saved = information.clone();
                self.locked_update(|record| set(record, "client_information", saved))
                    .await?;
                information
            }
        };

        if let Some(code) = authorization_code {
            let _lock = self.store.lock(&self.server_id).await?;
            *used = self.saved_credentials()?;
            let verifier = self
                .field("code_verifier")?
                .and_then(|x| x.as_str_units().map(hub_js::JsString::to_string_lossy))
                .filter(|x| !x.is_empty())
                .ok_or_else(|| {
                    OAuthError::Failed("no hay una autorización pendiente para este server".into())
                })?;
            let params = vec![
                ("grant_type".into(), "authorization_code".into()),
                ("code".into(), code.to_owned()),
                ("code_verifier".into(), verifier),
                ("redirect_uri".into(), self.redirect_url.clone()),
            ];
            let tokens = self
                .token_request(&server, params, &information, resource.as_ref())
                .await?;
            self.save_tokens(tokens).await?;
            return Ok(Outcome::Authorized);
        }

        let mut note = None;
        if self.token("refresh_token")?.is_some() {
            match self
                .refresh(&server, &information, resource.as_ref(), rejected, used)
                .await
            {
                Ok(()) => return Ok(Outcome::Authorized),
                Err(OAuthError::AuthorizationRequired { note: moved }) => note = moved,
                // Server errors and failures without an answer keep the credentials.
                Err(error @ OAuthError::Refused { .. }) => match error {
                    OAuthError::Refused {
                        ref code,
                        note: ref refused,
                        ..
                    } if is_server_error(code) => note.clone_from(refused),
                    error => return Err(error),
                },
                Err(error @ (OAuthError::Store(_) | OAuthError::Redirected(_))) => {
                    return Err(error);
                }
                Err(_) => {}
            }
        }

        if !self.interactive {
            return Err(OAuthError::AuthorizationRequired { note });
        }
        let state = URL_SAFE_NO_PAD.encode(random::<24>()?);
        self.locked_update(|record| set(record, "state", text(&state)))
            .await?;
        let code_verifier = verifier()?;
        let url = authorization_url(
            &server,
            &string(&information, "client_id").unwrap_or_default(),
            &code_verifier,
            &self.redirect_url,
            &state,
            scope.as_deref(),
            resource.as_ref(),
        )?;
        self.locked_update(|record| set(record, "code_verifier", text(&code_verifier)))
            .await?;
        *lock(&self.authorization_url) = Some(url);
        Ok(Outcome::Redirect)
    }
}

/// Codes the SDK maps to `ServerError`: its own and any it does not know.
fn is_server_error(code: &str) -> bool {
    !matches!(
        code,
        "invalid_request"
            | "invalid_client"
            | "invalid_grant"
            | "unauthorized_client"
            | "unsupported_grant_type"
            | "invalid_scope"
            | "access_denied"
            | "temporarily_unavailable"
            | "unsupported_response_type"
            | "unsupported_token_type"
            | "invalid_token"
            | "method_not_allowed"
            | "too_many_requests"
            | "invalid_client_metadata"
            | "insufficient_scope"
            | "invalid_target"
    )
}

fn authorization_url(
    server: &Server,
    client_id: &str,
    code_verifier: &str,
    redirect_url: &str,
    state: &str,
    scope: Option<&str>,
    resource: Option<&Url>,
) -> Result<Url, OAuthError> {
    let mut url = match &server.metadata {
        Some(metadata) => {
            let supports =
                |key: &str, value: &str| strings(metadata.get(key)).iter().any(|x| x == value);
            if !supports("response_types_supported", "code") {
                return Err(OAuthError::Failed(
                    "Incompatible auth server: does not support response type code".into(),
                ));
            }
            if metadata.get("code_challenge_methods_supported").is_some()
                && !supports("code_challenge_methods_supported", "S256")
            {
                return Err(OAuthError::Failed(
                    "Incompatible auth server: does not support code challenge method S256".into(),
                ));
            }
            url_of(&string(metadata, "authorization_endpoint").unwrap_or_default())?
        }
        None => join(&url_of(&server.url)?, "/authorize")?,
    };
    let mut pairs: Vec<(String, String)> = url.query_pairs().into_owned().collect();
    // `URLSearchParams.set`: the first pair of the name takes the value and the rest go.
    let mut put = |name: &str, value: &str| {
        let first = pairs.iter().position(|(key, _)| key == name);
        pairs.retain(|(key, _)| key != name);
        let at = first.unwrap_or(pairs.len()).min(pairs.len());
        pairs.insert(at, (name.to_owned(), value.to_owned()));
    };
    put("response_type", "code");
    put("client_id", client_id);
    put(
        "code_challenge",
        &URL_SAFE_NO_PAD.encode(Sha256::digest(code_verifier.as_bytes())),
    );
    put("code_challenge_method", "S256");
    put("redirect_uri", redirect_url);
    put("state", state);
    if let Some(scope) = scope {
        put("scope", scope);
    }
    if scope.is_some_and(|scope| scope.contains("offline_access")) {
        pairs.push(("prompt".into(), "consent".into()));
    }
    if let Some(resource) = resource {
        pairs.retain(|(key, _)| key != "resource");
        pairs.push(("resource".into(), resource.to_string()));
    }
    url.query_pairs_mut().clear().extend_pairs(pairs);
    Ok(url)
}

/// `resource_metadata` and `scope` of a `Bearer` challenge.
fn challenge_params(challenge: &str) -> (Option<String>, Option<String>) {
    let mut words = challenge.split(' ');
    let bearer = words
        .next()
        .is_some_and(|x| x.eq_ignore_ascii_case("bearer"));
    if !bearer || words.next().is_none_or(str::is_empty) {
        return (None, None);
    }
    let field = |name: &str| {
        let (_, rest) = challenge.split_once(&format!("{name}="))?;
        let value = match rest.strip_prefix('"') {
            Some(quoted) => quoted.split_once('"').map(|(value, _)| value),
            None => None,
        };
        value
            .or_else(|| rest.split(|c: char| c.is_whitespace() || c == ',').next())
            .filter(|value| !value.is_empty())
            .map(str::to_owned)
    };
    (field("resource_metadata"), field("scope"))
}

impl AuthProvider for Provider {
    fn access_token(&self) -> BoxFuture<'_, Option<Secret>> {
        Box::pin(async move {
            let token = self.token("access_token").ok().flatten();
            lock(&self.handed).clone_from(&token);
            token.map(Secret::new)
        })
    }

    fn authorize(&self, challenge: Option<String>) -> BoxFuture<'_, Result<(), String>> {
        Box::pin(async move {
            let (metadata, scope) = challenge
                .as_deref()
                .map(challenge_params)
                .unwrap_or_default();
            match Provider::authorize(self, None, metadata.as_deref(), scope.as_deref()).await {
                Ok(Outcome::Authorized) => Ok(()),
                Ok(Outcome::Redirect) => {
                    Err(OAuthError::AuthorizationRequired { note: None }.to_string())
                }
                Err(error) => Err(error.to_string()),
            }
        })
    }
}

#[cfg(test)]
mod tests;
