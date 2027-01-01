//! Poll of the replies by mail to the decision requests. A body is read to be verified and is
//! never stored, logged or ingested.

use std::collections::BTreeMap;
use std::time::Duration;

use hub_js::JsValue;

use crate::connectors::gmail::decode;
use crate::connectors::google_auth::{GMAIL_SCOPE, GoogleAuth};
use crate::connectors::http::{Web, WebRequest, encode_component};
use crate::data::{string, to_text, truthy};
use crate::decisions::contract::Result;
use crate::decisions::exclusions::referenced_message_ids;
use crate::decisions::service::{DecisionService, Gated};
use crate::decisions::store::ReplyInput;
use crate::decisions::verifier::{GmailBindingView, GmailEvidence, verify_gmail_reply};

const API: &str = "https://gmail.googleapis.com/gmail/v1/users/me";
const TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Clone, Debug, Default)]
pub struct ReplyPoll {
    pub inspected: u32,
    pub consumed: u32,
    /// Refused messages by reason, without their content.
    pub rejected: BTreeMap<&'static str, u32>,
}

fn items(value: Option<&JsValue>) -> &[JsValue] {
    match value {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

/// Every match of `[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}`, in lowercase. Read by hand: as
/// a pattern it takes quadratic time over a run without an `@`, and the sender chooses the header.
fn addresses(value: &str) -> Vec<String> {
    let local = |byte: &u8| byte.is_ascii_alphanumeric() || b"._%+-".contains(byte);
    let domain = |byte: &u8| byte.is_ascii_alphanumeric() || b".-".contains(byte);
    let bytes = value.as_bytes();
    let (mut found, mut end) = (Vec::new(), 0);
    for (at, _) in value.match_indices('@') {
        let Some(before) = bytes.get(end..at) else {
            continue;
        };
        let start = at - before.iter().rev().take_while(|byte| local(byte)).count();
        let after = &bytes[at + 1..];
        let run = &after[..after.iter().take_while(|byte| domain(byte)).count()];
        // The last dot with two letters after it and something before it.
        let dot = (1..run.len().saturating_sub(2)).rev().find(|&dot| {
            run[dot] == b'.' && run[dot + 1..dot + 3].iter().all(u8::is_ascii_alphabetic)
        });
        let Some(dot) = dot.filter(|_| start < at) else {
            continue;
        };
        let top = run[dot + 1..]
            .iter()
            .take_while(|byte| byte.is_ascii_alphabetic());
        end = at + 1 + dot + 1 + top.count();
        found.push(value[start..end].to_ascii_lowercase());
    }
    found
}

fn text_of(part: Option<&JsValue>, found: &mut Vec<String>) {
    let Some(part) = part else {
        return;
    };
    let mime = string(part.get("mimeType")).unwrap_or_default();
    let data = string(part.get("body").and_then(|body| body.get("data")));
    if hub_js::lower(&mime) == "text/plain"
        && !truthy(part.get("filename"))
        && let Some(data) = data
    {
        found.push(String::from_utf8_lossy(&decode(&data)).into_owned());
    }
    for child in items(part.get("parts")) {
        text_of(Some(child), found);
    }
}

fn has_attachments(part: Option<&JsValue>) -> bool {
    let Some(part) = part else {
        return false;
    };
    truthy(part.get("filename"))
        || truthy(part.get("body").and_then(|body| body.get("attachmentId")))
        || items(part.get("parts"))
            .iter()
            .any(|child| has_attachments(Some(child)))
}

/// The evidence of a message in `format=full`. What is missing stays empty and is refused.
pub fn gmail_evidence(message: &JsValue) -> GmailEvidence {
    let payload = message.get("payload");
    let headers = items(payload.and_then(|payload| payload.get("headers")));
    let header = |name: &str| {
        let found = headers.iter().find(|header| {
            let key = header.get("name").map(to_text).unwrap_or_default();
            hub_js::lower(&key) == name
        });
        found.and_then(|header| string(header.get("value")))
    };
    let linked = |name| referenced_message_ids([header(name)]);
    let text = |key| message.get(key).map(to_text).unwrap_or_default();
    let mut body = Vec::new();
    text_of(payload, &mut body);
    GmailEvidence {
        id: text("id"),
        thread_id: text("threadId"),
        label_ids: items(message.get("labelIds")).iter().map(to_text).collect(),
        from: addresses(&header("from").unwrap_or_default()),
        in_reply_to: linked("in-reply-to"),
        references: linked("references"),
        auto_submitted: header("auto-submitted"),
        has_attachments: has_attachments(payload),
        body_text: body.join("\n"),
    }
}

/// Reads the thread of every request with an active mail binding and hands the verified replies to
/// the service.
pub async fn poll_gmail_replies(
    service: &DecisionService,
    google: &GoogleAuth,
    web: &dyn Web,
    connector_id: &str,
) -> Result<ReplyPoll> {
    let store = &service.store;
    let mut result = ReplyPoll::default();
    if !google.granted(connector_id, GMAIL_SCOPE)? {
        return Ok(result);
    }
    let bindings = store.open_bindings("gmail")?;
    if bindings.is_empty() {
        return Ok(result);
    }
    let token = google.token(connector_id, None).await?;
    for open in bindings {
        let mut reject = |reason| *result.rejected.entry(reason).or_default() += 1;
        let view = store
            .bindings_of(&open.request_id)?
            .into_iter()
            .find(|binding| binding.id == open.binding_id);
        let conversation = view.as_ref().and_then(|view| view.conversation.clone());
        let (Some(view), Some(conversation)) = (view, conversation.filter(|id| !id.is_empty()))
        else {
            reject("binding_incomplete");
            continue;
        };
        let binding = GmailBindingView {
            account: open.account.clone(),
            verified_aliases: Vec::new(),
            thread_id: Some(conversation.clone()),
            correlations: view.correlations,
            hub_native_ids: view.native_ids,
        };
        let answer = web
            .send(WebRequest {
                method: "GET",
                url: format!(
                    "{API}/threads/{}?format=full",
                    encode_component(&conversation)
                ),
                headers: vec![("authorization", format!("Bearer {}", token.expose()))],
                body: None,
                timeout: TIMEOUT,
            })
            .await;
        let thread = answer
            .ok()
            .filter(|answer| answer.ok())
            .and_then(|answer| answer.json().ok());
        let Some(thread) = thread else {
            reject("fetch_failed");
            continue;
        };
        for message in items(thread.get("messages")) {
            result.inspected += 1;
            let mut reject = |reason| *result.rejected.entry(reason).or_default() += 1;
            let evidence = gmail_evidence(message);
            let parsed = match verify_gmail_reply(&evidence, &binding) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    reject(reason);
                    continue;
                }
            };
            let outcome = service
                .process_reply(&ReplyInput {
                    integration: "gmail".to_owned(),
                    account: open.account.clone(),
                    native_message_id: evidence.id,
                    binding_id: open.binding_id.clone(),
                    parsed,
                })
                .await?;
            match outcome {
                Gated::Denied => reject("authority_unavailable"),
                Gated::Value(value) => {
                    let taken = ["approved", "rejected", "revision_requested"];
                    if taken.contains(&value.outcome.as_str()) {
                        result.consumed += 1;
                    }
                }
            }
        }
    }
    Ok(result)
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn the_addresses_are_those_of_their_pattern() {
        let form = regress::Regex::new(r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}").unwrap();
        let mut texts = vec![String::new()];
        for _ in 0..7 {
            texts = texts
                .iter()
                .flat_map(|text| ['a', 'B', '.', '@', '_', ' '].map(|next| format!("{text}{next}")))
                .collect();
            for text in &texts {
                let found = form.find_iter(text);
                let expected: Vec<String> = found
                    .map(|found| text[found.range()].to_ascii_lowercase())
                    .collect();
                assert_eq!(addresses(text), expected, "{text:?}");
            }
        }
    }

    #[test]
    fn a_header_without_an_address_is_read_once() {
        let from = Instant::now();
        addresses(&"a".repeat(200_000));
        addresses(&format!("a@{}", "a.".repeat(100_000)));
        assert!(from.elapsed() < Duration::from_secs(10));
    }
}
