//! The resident assistants from a terminal: the same API as the window, over an address and a session
//! that come in the environment. Each answer is a line of JSON.

use std::collections::HashSet;
use std::ffi::OsString;
use std::fmt::Display;
use std::io::Write as _;
use std::process::ExitCode;
use std::time::Duration;

use hub_js::{JsString, JsValue, parse, stringify};
use hub_mcp::network::{loopback_client, remote_client};
use hub_memory::data::new_id;
use reqwest::{Client, Method, RequestBuilder};
use serde_json::json;
use url::{Host, Url};

/// The first argument with which this program is a client of the assistants.
pub const COMMAND: &str = "assistants";

const USAGE: &str = "agenthub-core assistants projects | settings [archivo] | overview [texto] | inbox [project] | watch [--ack] | config PROJECT [file] | scan [PROJECT] | chat PROJECT \"texto\" [caso] | approve CASO REVISION | delegate PROYECTO ROL \"objetivo\"";
const HUB: &str = "http://127.0.0.1:8765";
const UNREACHABLE: &str = "fetch failed";
const LATE: &str = "The operation was aborted due to timeout";
const SESSION: Duration = Duration::from_secs(15);
const ANSWER: Duration = Duration::from_mins(5);
const BETWEEN_NOTICES: Duration = Duration::from_secs(15);

/// An empty variable is one that is not there.
fn variable(name: &str) -> Option<String> {
    std::env::var(name).ok().filter(|value| !value.is_empty())
}

fn unreachable(error: &reqwest::Error) -> String {
    (if error.is_timeout() {
        LATE
    } else {
        UNREACHABLE
    })
    .to_owned()
}

fn told(error: impl Display) -> String {
    error.to_string()
}

fn emit(value: &JsValue) -> Result<(), String> {
    writeln!(std::io::stdout(), "{}", stringify(value)).map_err(told)
}

fn id(text: Option<&str>) -> Result<&str, String> {
    let lengths = [8, 4, 4, 4, 12];
    let whole = |text: &&str| {
        let parts: Vec<&str> = text.split('-').collect();
        parts.len() == lengths.len()
            && parts.iter().zip(lengths).all(|(part, length)| {
                part.len() == length && part.bytes().all(|byte| byte.is_ascii_hexdigit())
            })
    };
    text.filter(whole).ok_or_else(|| USAGE.to_owned())
}

/// The object with the fields that have a value.
fn object<const N: usize>(fields: [(&str, Option<JsValue>); N]) -> JsValue {
    let given = fields.into_iter();
    JsValue::Object(
        given
            .filter_map(|(name, value)| Some((name.into(), value?)))
            .collect(),
    )
}

fn text(value: Option<&str>) -> Option<JsValue> {
    value.map(|value| JsValue::String(value.into()))
}

fn read(path: &str) -> Result<JsValue, String> {
    let written = std::fs::read_to_string(path).map_err(|error| format!("{path}: {error}"))?;
    parse(&written).map_err(told)
}

struct Hub {
    base: Url,
    client: Client,
    token: Option<String>,
    bootstrap: Option<String>,
}

impl Hub {
    fn new() -> Result<Self, String> {
        let base = variable("AGENTHUB_URL").unwrap_or_else(|| HUB.to_owned());
        let base = Url::parse(&base).map_err(|_| "Invalid URL")?;
        let local = base.scheme() == "http"
            && match base.host() {
                Some(Host::Domain(name)) => name == "localhost",
                Some(Host::Ipv4(address)) => address == std::net::Ipv4Addr::LOCALHOST,
                Some(Host::Ipv6(address)) => address == std::net::Ipv6Addr::LOCALHOST,
                None => false,
            };
        if !local && base.scheme() != "https" {
            return Err("Usá HTTPS o la interfaz local".to_owned());
        }
        let client = if local {
            loopback_client()
        } else {
            remote_client()
        };
        Ok(Self {
            base,
            client: client.map_err(told)?,
            token: variable("AGENTHUB_ACCESS_TOKEN"),
            bootstrap: variable("AGENTHUB_DESKTOP_BOOTSTRAP_TOKEN"),
        })
    }

    async fn send(request: RequestBuilder) -> Result<(u16, String), String> {
        let answer = request.send().await.map_err(|error| unreachable(&error))?;
        // Nobody is told a session through a redirect.
        if answer.status().is_redirection() {
            return Err(UNREACHABLE.to_owned());
        }
        let status = answer.status().as_u16();
        let body = answer.text().await.map_err(|error| unreachable(&error))?;
        Ok((status, body))
    }

    async fn session(&mut self) -> Result<(), String> {
        let bootstrap = self.bootstrap.as_ref();
        let bootstrap =
            bootstrap.ok_or("Configurá AGENTHUB_ACCESS_TOKEN o el bootstrap del dueño")?;
        let url = self.base.join("/api/auth/desktop-session").map_err(told)?;
        let request = self.client.post(url).bearer_auth(bootstrap);
        let (status, body) = Self::send(request.timeout(SESSION)).await?;
        if !(200..300).contains(&status) {
            return Err(format!("Sesión rechazada ({status})"));
        }
        let answer = parse(&body).map_err(told)?;
        let token = answer.get("access_token").and_then(JsValue::as_str_units);
        self.token = token.map(JsString::to_string_lossy);
        Ok(())
    }

    async fn call(
        &mut self,
        path: &str,
        method: Method,
        body: Option<&JsValue>,
    ) -> Result<JsValue, String> {
        if self.token.is_none() {
            self.session().await?;
        }
        let url = self.base.join("/api/assistants/").map_err(told)?;
        let url = url.join(path).map_err(told)?;
        let mut renewed = false;
        let (status, answer) = loop {
            let request = self.client.request(method.clone(), url.clone());
            let mut request = request
                .bearer_auth(self.token.as_deref().unwrap_or_default())
                .header("content-type", "application/json");
            if let Some(body) = body {
                request = request.body(stringify(body));
            }
            let (status, answer) = Self::send(request.timeout(ANSWER)).await?;
            if status != 401 || renewed || self.bootstrap.is_none() {
                break (status, answer);
            }
            renewed = true;
            self.session().await?;
        };
        let answer = parse(&answer).map_err(told)?;
        if (200..300).contains(&status) {
            return Ok(answer);
        }
        let mut said = ["detail", "message"].into_iter().filter_map(|name| {
            let said = answer.get(name)?.as_str_units()?.to_string_lossy();
            Some(said).filter(|said| !said.is_empty())
        });
        Err(said.next().unwrap_or_else(|| format!("HTTP {status}")))
    }

    async fn get(&mut self, path: &str) -> Result<JsValue, String> {
        self.call(path, Method::GET, None).await
    }

    async fn post(&mut self, path: &str, body: &JsValue) -> Result<JsValue, String> {
        self.call(path, Method::POST, Some(body)).await
    }

    async fn put(&mut self, path: &str, body: &JsValue) -> Result<JsValue, String> {
        self.call(path, Method::PUT, Some(body)).await
    }

    async fn seen(&mut self, notice: &JsValue) -> Result<(), String> {
        let name = notice.get("id").and_then(JsValue::as_str_units);
        let name = name.map(JsString::to_string_lossy);
        let path = format!("notices/{}/seen", id(name.as_deref())?);
        let fields = ["revision", "delivery_id"].map(|field| (field, notice.get(field).cloned()));
        self.post(&path, &object(fields)).await.map(drop)
    }

    /// Tells the notices that are new since the last time. With `consumer` each one is taken for this
    /// client and counts as shown.
    async fn notices(
        &mut self,
        consumer: Option<&str>,
        shown: &mut HashSet<String>,
        pending: &mut Option<JsValue>,
    ) -> Result<(), String> {
        if let Some(notice) = pending.as_ref() {
            self.seen(notice).await?;
            *pending = None;
        }
        let answer = match consumer {
            Some(_) => {
                let body = object([("consumer", text(consumer))]);
                self.post("notices/claim", &body).await?
            }
            None => self.get("notices").await?,
        };
        let Some(JsValue::Array(items)) = answer.get("items") else {
            return Err("El Hub no respondió".to_owned());
        };
        let key = |notice: &JsValue| {
            let field = |name| notice.get(name).filter(|value| **value != JsValue::Null);
            field("delivery_id").map_or_else(
                || {
                    ["id", "revision"]
                        .map(|name| field(name).map(stringify))
                        .map(Option::unwrap_or_default)
                        .join("/")
                },
                stringify,
            )
        };
        for notice in items {
            if shown.insert(key(notice)) {
                let route = notice.get("route").and_then(JsValue::as_str_units);
                let route = route.map(JsString::to_string_lossy).unwrap_or_default();
                let url = self.base.join(&format!("/#{route}")).map_err(told)?;
                let mut told = notice.clone();
                if let JsValue::Object(fields) = &mut told {
                    let url = JsValue::String(url.as_str().into());
                    match fields.iter_mut().find(|(name, _)| *name == "url".into()) {
                        Some((_, kept)) => *kept = url,
                        None => fields.push(("url".into(), url)),
                    }
                }
                emit(&told)?;
            }
            if consumer.is_some() {
                *pending = Some(notice.clone());
                self.seen(notice).await?;
                *pending = None;
            }
        }
        let current: HashSet<String> = items.iter().map(key).collect();
        shown.retain(|key| current.contains(key));
        Ok(())
    }
}

async fn attend(arguments: &[String]) -> Result<(), String> {
    let argument = |at: usize| arguments.get(at).map(String::as_str);
    let given = |at: usize| argument(at).filter(|text| !text.is_empty());
    let Some(action) = given(0).filter(|action| *action != "--help") else {
        return writeln!(std::io::stdout(), "{USAGE}").map_err(told);
    };
    let mut hub = Hub::new()?;
    let request = || text(Some(&new_id()));
    let answer = match action {
        "projects" => hub.get("projects").await?,
        "settings" => match given(1) {
            Some(file) => hub.put("settings", &read(file)?).await?,
            None => hub.get("settings").await?,
        },
        "overview" => match given(1) {
            Some(_) => {
                let body = object([("text", text(given(1)))]);
                hub.post("chat", &body).await?
            }
            None => hub.get("chat").await?,
        },
        "inbox" => match given(1) {
            Some(_) => hub.get(&format!("inbox?project={}", id(given(1))?)).await?,
            None => hub.get("inbox").await?,
        },
        "scan" => {
            let path = match given(1) {
                Some(_) => format!("projects/{}/scan", id(given(1))?),
                None => "scan".to_owned(),
            };
            hub.post(&path, &object([])).await?
        }
        "config" => {
            let path = format!("projects/{}", id(given(1))?);
            match given(2) {
                Some(file) => {
                    let saved = read(file)?;
                    let fields = ["version", "config"].map(|name| (name, saved.get(name).cloned()));
                    hub.put(&path, &object(fields)).await?
                }
                None => hub.get(&path).await?,
            }
        }
        "chat" => {
            let path = format!("projects/{}/chat", id(given(1))?);
            let case = given(3).map(|case| id(Some(case))).transpose()?;
            let body = object([
                ("text", text(argument(2))),
                ("case_id", text(case).or(Some(JsValue::Null))),
                ("request_id", request()),
            ]);
            hub.post(&path, &body).await?
        }
        "approve" => {
            let path = format!("slack/{}/approve", id(given(1))?);
            // `Number` of a text: an empty one is zero, and what is not a number is sent as null.
            let revision = argument(2).and_then(|text| match text.trim() {
                "" => Some(0.0),
                text => text.parse::<f64>().ok(),
            });
            let body = JsValue::from(&json!({ "revision": revision }));
            hub.post(&path, &body).await?
        }
        "delegate" => {
            let path = format!("work/{}", id(given(1))?);
            let body = object([
                ("role", text(argument(2))),
                ("objective", text(argument(3))),
                ("request_id", request()),
            ]);
            hub.post(&path, &body).await?
        }
        "watch" => {
            let taken = arguments.iter().any(|argument| argument == "--ack");
            let consumer = taken.then(new_id);
            let (mut shown, mut pending) = (HashSet::new(), None);
            loop {
                let told = hub.notices(consumer.as_deref(), &mut shown, &mut pending);
                if let Err(message) = told.await {
                    // Without a terminal to write to there is nobody to tell anything else.
                    writeln!(std::io::stderr(), "{message}").map_err(self::told)?;
                }
                tokio::time::sleep(BETWEEN_NOTICES).await;
            }
        }
        _ => return Err(USAGE.to_owned()),
    };
    emit(&answer)
}

/// `arguments` are the ones that follow [`COMMAND`].
pub fn run(arguments: impl Iterator<Item = OsString>) -> ExitCode {
    let arguments: Vec<String> = arguments
        .map(|argument| argument.to_string_lossy().into_owned())
        .collect();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build();
    let outcome = runtime
        .map_err(told)
        .and_then(|runtime| runtime.block_on(attend(&arguments)));
    match outcome {
        Ok(()) => ExitCode::SUCCESS,
        Err(message) => {
            let _ = writeln!(std::io::stderr(), "{message}");
            ExitCode::FAILURE
        }
    }
}
