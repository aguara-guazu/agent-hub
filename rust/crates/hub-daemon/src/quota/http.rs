//! The quota of the clients that publish it over HTTP (`usage-quota-http.ts`). Credentials stay
//! in this process, go only to the given origins, and no raw error leaves it.

use std::path::{Path, PathBuf};

use hub_js::JsValue;
use hub_mcp::network::remote_client;
use reqwest::header::{AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, RequestBuilder};

use super::adapters::{google_quotas, opencode_quotas, unknown_quota};
use super::now_millis;
use crate::js::{object, set, text};

const FILE_LIMIT: usize = 262_144;

/// The provider endpoints.
#[derive(Clone, Debug)]
pub struct Origins {
    pub opencode: String,
    pub google_token: String,
    pub google_code: String,
}

impl Default for Origins {
    fn default() -> Self {
        Self {
            opencode: "https://opencode.ai".into(),
            google_token: "https://oauth2.googleapis.com".into(),
            google_code: "https://cloudcode-pa.googleapis.com".into(),
        }
    }
}

pub struct HttpQuota<'a> {
    pub home: &'a Path,
    pub env: &'a (dyn Fn(&str) -> Option<String> + Sync),
    pub origins: &'a Origins,
}

fn parsed(content: &str) -> Option<JsValue> {
    (content.encode_utf16().count() < FILE_LIMIT)
        .then(|| hub_js::parse(content).ok())
        .flatten()
}

fn local_json(path: &Path) -> JsValue {
    std::fs::read(path)
        .ok()
        .and_then(|bytes| parsed(&String::from_utf8_lossy(&bytes)))
        .unwrap_or_else(|| object([]))
}

fn string(value: &JsValue, key: &str) -> Option<String> {
    value
        .get(key)
        .and_then(JsValue::as_str_units)
        .map(|found| found.to_string_lossy())
        .filter(|found| !found.is_empty())
}

/// The value of `const NAME = '...'` in the source, which is never evaluated.
fn literal(source: &str, name: &str) -> Option<String> {
    let word = |c: char| c.is_ascii_alphanumeric() || c == '_';
    source.match_indices("const").find_map(|(at, _)| {
        if source[..at].chars().next_back().is_some_and(word) {
            return None;
        }
        let rest = &source[at + "const".len()..];
        let spaced = rest.trim_start();
        if spaced.len() == rest.len() {
            return None;
        }
        let rest = spaced.strip_prefix(name)?.trim_start();
        let rest = rest.strip_prefix('=')?.trim_start();
        let rest = rest.strip_prefix(['\'', '"'])?;
        let end = rest.find(['\'', '"', '\\', '\r', '\n'])?;
        let value = &rest[..end];
        let after = rest[end..].strip_prefix(['\'', '"'])?;
        let length = value.encode_utf16().count();
        ((1..=256).contains(&length) && after.trim_start().starts_with(';'))
            .then(|| value.to_owned())
    })
}

/// The entry point of a package as `require` resolves it from the folder of `manifest`.
fn resolve_package(from: &Path, name: &str) -> Option<PathBuf> {
    let from = std::fs::canonicalize(from).ok()?;
    let package = from
        .parent()?
        .ancestors()
        .map(|directory| directory.join("node_modules").join(name))
        .find(|package| package.join("package.json").is_file())?;
    let manifest = local_json(&package.join("package.json"));
    let mut export = manifest
        .get("exports")
        .map(|exports| exports.get(".").unwrap_or(exports));
    while let Some(found @ JsValue::Object(_)) = export {
        export = ["require", "node", "default"]
            .iter()
            .find_map(|condition| found.get(condition));
    }
    let entry = export
        .and_then(JsValue::as_str_units)
        .map(|found| found.to_string_lossy())
        .or_else(|| string(&manifest, "main"))
        .unwrap_or_else(|| "index.js".into());
    let entry = package.join(entry.trim_start_matches("./"));
    entry.is_file().then_some(entry)
}

/// The public OAuth client of the installed Gemini CLI; its login flow is never run.
fn gemini_oauth_client(
    home: &Path,
    env: &dyn Fn(&str) -> Option<String>,
) -> Option<(String, String)> {
    let search = env("PATH").or_else(|| env("Path")).unwrap_or_default();
    let mut directories: Vec<PathBuf> = std::env::split_paths(&search)
        .filter(|directory| !directory.as_os_str().is_empty())
        .collect();
    directories.push(home.join(".local/bin"));
    let mut manifests = Vec::new();
    for directory in &directories {
        manifests.push(directory.join("node_modules/@google/gemini-cli/package.json"));
        if let Some(parent) = directory.parent() {
            manifests.push(parent.join("lib/node_modules/@google/gemini-cli/package.json"));
        }
        if let Ok(binary) = std::fs::canonicalize(directory.join("gemini")) {
            manifests.extend(
                binary
                    .ancestors()
                    .skip(1)
                    .take(8)
                    .map(|folder| folder.join("package.json")),
            );
        }
    }
    manifests.into_iter().find_map(|manifest| {
        if string(&local_json(&manifest), "name")? != "@google/gemini-cli" {
            return None;
        }
        let entry = resolve_package(&manifest, "@google/gemini-cli-core")?;
        let source = std::fs::read(entry.parent()?.join("code_assist/oauth2.js")).ok()?;
        let source = String::from_utf8_lossy(&source);
        if source.encode_utf16().count() > FILE_LIMIT {
            return None;
        }
        Some((
            literal(&source, "OAUTH_CLIENT_ID")?,
            literal(&source, "OAUTH_CLIENT_SECRET")?,
        ))
    })
}

/// The JSON answer, or the reason reported in its place.
async fn json(request: RequestBuilder) -> Result<JsValue, &'static str> {
    const UNAVAILABLE: &str = "quota_provider_unavailable";
    let mut response = request.send().await.map_err(|_| UNAVAILABLE)?;
    if !response.status().is_success() {
        return Err(match response.status().as_u16() {
            401 | 403 => "quota_login_required",
            _ => UNAVAILABLE,
        });
    }
    let mut body = Vec::new();
    while let Some(chunk) = response.chunk().await.map_err(|_| UNAVAILABLE)? {
        body.extend_from_slice(&chunk);
        if body.len() > FILE_LIMIT {
            return Err("quota_response_too_large");
        }
    }
    hub_js::parse(&String::from_utf8_lossy(&body)).map_err(|_| "quota_schema_unsupported")
}

fn form(pairs: &[(&str, &str)]) -> String {
    url::form_urlencoded::Serializer::new(String::new())
        .extend_pairs(pairs)
        .finish()
}

impl HttpQuota<'_> {
    async fn opencode(&self, client: &Client) -> Result<Vec<JsValue>, &'static str> {
        let data = (self.env)("XDG_DATA_HOME")
            .filter(|value| !value.is_empty())
            .map_or_else(|| self.home.join(".local/share"), PathBuf::from);
        let auth = local_json(&data.join("opencode/auth.json"));
        let key = auth
            .get("opencode-go")
            .filter(|entry| string(entry, "type").as_deref() == Some("api"))
            .and_then(|entry| string(entry, "key"));
        let Some(key) = key else {
            let connected = matches!(&auth, JsValue::Object(entries) if !entries.is_empty());
            return Err(if connected {
                "quota_provider_not_connected"
            } else {
                "quota_login_required"
            });
        };
        let url = format!("{}/zen/go/v1/usage", self.origins.opencode);
        let request = client
            .get(url)
            .header(AUTHORIZATION, format!("Bearer {key}"));
        let answer = json(request).await?;
        Ok(vec![opencode_quotas(&answer, now_millis())])
    }

    async fn gemini(&self, client: &Client) -> Result<Vec<JsValue>, &'static str> {
        const LOGIN: &str = "quota_login_required";
        let credentials = local_json(&self.home.join(".gemini/oauth_creds.json"));
        let mut access = credentials
            .get("access_token")
            .and_then(JsValue::as_str_units)
            .map(|found| found.to_string_lossy())
            .ok_or(LOGIN)?;
        let fresh = matches!(
            credentials.get("expiry_date"),
            Some(JsValue::Number(expiry)) if *expiry >= (now_millis() + 60_000) as f64
        );
        if !fresh {
            let refresh = string(&credentials, "refresh_token").ok_or(LOGIN)?;
            let (id, secret) = gemini_oauth_client(self.home, self.env).ok_or(LOGIN)?;
            // Refreshed in memory: the CLI owns its credential file and token lifecycle.
            let request = client
                .post(format!("{}/token", self.origins.google_token))
                .header(
                    CONTENT_TYPE,
                    "application/x-www-form-urlencoded;charset=UTF-8",
                )
                .body(form(&[
                    ("client_id", &id),
                    ("client_secret", &secret),
                    ("refresh_token", &refresh),
                    ("grant_type", "refresh_token"),
                ]));
            let answer = json(request).await?;
            access = answer
                .get("access_token")
                .and_then(JsValue::as_str_units)
                .map(|found| found.to_string_lossy())
                .ok_or(LOGIN)?;
        }
        let call = |method: &str, body: JsValue| {
            client
                .post(format!("{}/v1internal:{method}", self.origins.google_code))
                .header(AUTHORIZATION, format!("Bearer {access}"))
                .header(CONTENT_TYPE, "application/json")
                .body(hub_js::stringify(&body))
        };
        let mut body = object([("metadata", object([("ideType", text("GEMINI_CLI"))]))]);
        if let Some(project) = (self.env)("GOOGLE_CLOUD_PROJECT").filter(|found| !found.is_empty())
        {
            set(&mut body, "cloudaicompanionProject", text(&project));
        }
        let loaded = json(call("loadCodeAssist", body)).await?;
        let project = string(&loaded, "cloudaicompanionProject").ok_or("quota_project_required")?;
        let body = object([("project", text(&project))]);
        let answer = json(call("retrieveUserQuota", body)).await?;
        Ok(google_quotas(&answer, "gemini_cli", now_millis()))
    }

    /// The observations of `gemini_cli` or `opencode`; a failure is an unknown quota with its
    /// reason.
    pub async fn read(&self, cli: &str) -> Vec<JsValue> {
        let adapter = if cli == "gemini_cli" {
            "gemini-quota"
        } else {
            "opencode-go"
        };
        let answer = match remote_client().ok() {
            Some(client) if cli == "opencode" => self.opencode(&client).await,
            Some(client) => self.gemini(&client).await,
            None => Err("quota_provider_unavailable"),
        };
        answer.unwrap_or_else(|reason| vec![unknown_quota(cli, adapter, reason, now_millis())])
    }
}
