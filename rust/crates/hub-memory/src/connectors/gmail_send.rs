//! Mail to the own connected account. The address is read from the Gmail profile of the same token
//! on every send and there is no destination parameter, so nothing reaches a third party.
//! <https://developers.google.com/workspace/gmail/api/reference/rest/v1/users.messages/send>

use std::sync::{Arc, LazyLock};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use hub_contracts::ContractError;
use hub_js::JsValue;
use regress::Regex;

use crate::connectors::google_auth::{GMAIL_SEND_SCOPE, GoogleAuth};
use crate::connectors::http::{Web, WebBody, WebRequest};
use crate::data::{object, string};
use crate::error::Result;

const API: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const TIMEOUT: Duration = Duration::from_secs(30);

static ADDRESS: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r#"^[^\s<>()",;:\\]+@[^\s<>()",;:\\]+$"#).ok());

#[derive(Clone, Debug, Default)]
pub struct SelfMessage {
    /// Own RFC 5322 `Message-ID` with angle brackets, reserved in the outbox before sending.
    pub message_id: String,
    pub subject: String,
    pub text: String,
    /// With it the message goes as `multipart/alternative` and keeps the text part for replies.
    pub html: Option<String>,
    pub in_reply_to: Option<String>,
    pub references: Vec<String>,
    /// Gmail thread the message joins; only the outbox knows it.
    pub thread_id: Option<String>,
}

/// `Failed`: Google refused the request and accepted no message, or there was no request.
/// `Uncertain`: the request may have reached Google without proof of what happened.
#[derive(Clone, Debug)]
pub enum SendOutcome {
    Sent {
        native_id: String,
        thread_id: Option<String>,
    },
    /// `scope_missing`, `auth`, `account_mismatch`, `invalid_message` or `rejected`.
    Failed(&'static str),
    /// `network`, `server_error` or `bad_response`.
    Uncertain(&'static str),
}

/// `None` when the value cannot be a header.
fn header(name: &str, value: &str) -> Option<String> {
    let units = hub_js::utf16_len(value);
    let valid = (1..=998).contains(&units) && !value.contains(['\r', '\n', '\0']);
    valid.then(|| format!("{name}: {value}"))
}

/// Encoded words of RFC 2047, apart from the character set of the connection.
fn encoded_subject(subject: &str) -> String {
    if subject.chars().all(|char| (' '..='~').contains(&char)) {
        subject.to_owned()
    } else {
        format!("=?UTF-8?B?{}?=", STANDARD.encode(subject))
    }
}

fn single_line(text: &str) -> String {
    let mut out = String::new();
    let mut broken = false;
    for char in text.chars() {
        let line_break = matches!(char, '\r' | '\n');
        if !line_break {
            out.push(char);
        } else if !broken {
            out.push(' ');
        }
        broken = line_break;
    }
    out
}

fn encoded(value: &str) -> String {
    let lines = value.replace("\r\n", "\n").replace('\n', "\r\n");
    let data = STANDARD.encode(lines);
    let mut out = String::with_capacity(data.len() + data.len() / 38);
    for chunk in data.as_bytes().chunks(76) {
        out.extend(chunk.iter().map(|&byte| char::from(byte)));
        if chunk.len() == 76 {
            out.push_str("\r\n");
        }
    }
    out
}

/// The RFC 5322 message, whose sender and recipient are the account received; `None` when the
/// account or a header is not valid. `boundary` separates the alternative parts: it holds `-` and
/// `_`, outside the base64 alphabet.
pub fn compose_self_message(
    account: &str,
    message: &SelfMessage,
    boundary: &str,
) -> Option<String> {
    ADDRESS.as_ref()?.find(account)?;
    let mut lines = vec![
        header("From", account)?,
        header("To", account)?,
        header("Subject", &encoded_subject(&single_line(&message.subject)))?,
        header("Message-ID", &message.message_id)?,
    ];
    if let Some(reply) = message.in_reply_to.as_deref().filter(|id| !id.is_empty()) {
        lines.push(header("In-Reply-To", reply)?);
    }
    if !message.references.is_empty() {
        lines.push(header("References", &message.references.join(" "))?);
    }
    lines.extend(
        [
            "MIME-Version: 1.0",
            "Auto-Submitted: auto-generated",
            "X-Agent-Hub-Control: 1",
        ]
        .map(str::to_owned),
    );
    let Some(html) = &message.html else {
        lines.push("Content-Type: text/plain; charset=UTF-8".to_owned());
        lines.push("Content-Transfer-Encoding: base64".to_owned());
        return Some(format!(
            "{}\r\n\r\n{}",
            lines.join("\r\n"),
            encoded(&message.text)
        ));
    };
    let part = |kind: &str, value: &str| {
        format!(
            "--{boundary}\r\nContent-Type: {kind}; charset=UTF-8\r\nContent-Transfer-Encoding: \
             base64\r\n\r\n{}\r\n",
            encoded(value)
        )
    };
    lines.push(format!(
        "Content-Type: multipart/alternative; boundary=\"{boundary}\""
    ));
    Some(format!(
        "{}\r\n\r\n{}{}--{boundary}--\r\n",
        lines.join("\r\n"),
        part("text/plain", &message.text),
        part("text/html", html)
    ))
}

/// State of the channel without sending: granted scope and account proven by the profile.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SenderStatus {
    Ok { account: String },
    ScopeMissing,
    IdentityUnverified,
}

pub struct GmailSelfSender {
    google: Arc<GoogleAuth>,
    web: Arc<dyn Web>,
}

impl GmailSelfSender {
    pub fn new(google: Arc<GoogleAuth>, web: Arc<dyn Web>) -> Self {
        Self { google, web }
    }

    async fn authorization(
        &self,
        connector: &str,
    ) -> Result<std::result::Result<String, &'static str>> {
        if !self.google.granted(connector, GMAIL_SEND_SCOPE)? {
            return Ok(Err("scope_missing"));
        }
        Ok(match self.google.token(connector, None).await {
            Ok(token) => Ok(format!("Bearer {}", token.expose())),
            Err(_) => Err("auth"),
        })
    }

    pub async fn status(&self, connector: &str) -> Result<SenderStatus> {
        if !self.google.granted(connector, GMAIL_SEND_SCOPE)? {
            return Ok(SenderStatus::ScopeMissing);
        }
        Ok(match self.account(connector).await? {
            Some(account) => SenderStatus::Ok { account },
            None => SenderStatus::IdentityUnverified,
        })
    }

    /// The address of the connected account according to Gmail, when it can be checked.
    pub async fn account(&self, connector: &str) -> Result<Option<String>> {
        let Ok(authorization) = self.authorization(connector).await? else {
            return Ok(None);
        };
        let answer = self
            .web
            .send(WebRequest {
                method: "GET",
                url: format!("{API}/profile"),
                headers: vec![("authorization", authorization)],
                body: None,
                timeout: TIMEOUT,
            })
            .await;
        let profile = answer
            .ok()
            .filter(|answer| answer.ok())
            .and_then(|answer| answer.json().ok());
        let address = profile.and_then(|profile| string(profile.get("emailAddress")));
        Ok(address.filter(|address| {
            ADDRESS
                .as_ref()
                .is_some_and(|form| form.find(address).is_some())
        }))
    }

    pub async fn send(
        &self,
        connector: &str,
        message: &SelfMessage,
        expected_account: Option<&str>,
    ) -> Result<SendOutcome> {
        let authorization = match self.authorization(connector).await? {
            Ok(authorization) => authorization,
            Err(reason) => return Ok(SendOutcome::Failed(reason)),
        };
        let Some(account) = self.account(connector).await? else {
            return Ok(SendOutcome::Failed("auth"));
        };
        let lower = |address: &str| hub_js::lower(address).into_owned();
        if expected_account.is_some_and(|expected| lower(&account) != lower(expected)) {
            return Ok(SendOutcome::Failed("account_mismatch"));
        }
        let mut random = [0_u8; 12];
        getrandom::fill(&mut random).map_err(|_| ContractError::internal())?;
        let random: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let boundary = format!("hub-alt_{random}");
        let Some(raw) = compose_self_message(&account, message, &boundary) else {
            return Ok(SendOutcome::Failed("invalid_message"));
        };
        let raw = JsValue::String(URL_SAFE_NO_PAD.encode(raw).as_str().into());
        let body = match message.thread_id.as_deref().filter(|id| !id.is_empty()) {
            Some(thread) => object([("raw", raw), ("threadId", JsValue::String(thread.into()))]),
            None => object([("raw", raw)]),
        };
        let answer = self
            .web
            .send(WebRequest {
                method: "POST",
                url: format!("{API}/messages/send"),
                headers: vec![("authorization", authorization)],
                body: Some(WebBody::Json(body)),
                timeout: TIMEOUT,
            })
            .await;
        let Ok(answer) = answer else {
            return Ok(SendOutcome::Uncertain("network"));
        };
        if answer.status >= 500 || answer.status == 408 {
            return Ok(SendOutcome::Uncertain("server_error"));
        }
        if !answer.ok() {
            let auth = matches!(answer.status, 401 | 403);
            return Ok(SendOutcome::Failed(if auth { "auth" } else { "rejected" }));
        }
        let Ok(sent) = answer.json() else {
            return Ok(SendOutcome::Uncertain("bad_response"));
        };
        match string(sent.get("id")).filter(|id| !id.is_empty()) {
            Some(native_id) => Ok(SendOutcome::Sent {
                native_id,
                thread_id: string(sent.get("threadId")),
            }),
            None => Ok(SendOutcome::Uncertain("bad_response")),
        }
    }
}
