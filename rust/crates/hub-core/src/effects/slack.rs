//! The own direct message of Slack: deliveries to it and the replies in their threads, through the
//! tools of the person.

use std::collections::BTreeMap;
use std::sync::{Arc, LazyLock};

use hub_contracts::memory::is_space;
use hub_gateway::runtime::{CallResult, CallTrace, result_text};
use hub_js::{JsValue, parse};
use hub_memory::data::{js, new_id, object, string, to_text, truthy};
use hub_memory::decisions::contract::{
    DecisionError, DeliveryReceipt, Exclusion, ExclusionSink, Result,
};
use hub_memory::decisions::delivery::render_decision_footer;
use hub_memory::decisions::service::{DecisionService, Gated};
use hub_memory::decisions::store::{
    DecisionStore, NativeReceipt, ReplyInput, ReserveDeliveryInput,
};
use hub_memory::decisions::verifier::{SlackBindingView, SlackEvidence, verify_slack_reply};
use regress::Regex;

use super::tools::{EffectServers, EffectTools, ToolFailure};

const SEND: &str = "slack_send_message";
const PROFILE: &str = "slack_read_user_profile";
const READ_THREAD: &str = "slack_read_thread";

static USER_ID: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new("^U[A-Z0-9]{8,}$").ok());
static CHANNEL_ID: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new("^[CDG][A-Z0-9]{8,}$").ok());
static TS: LazyLock<Option<Regex>> = LazyLock::new(|| Regex::new(r"^\d{10}\.\d{6}$").ok());
static PERMALINK: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"/archives/([CDG][A-Z0-9]{8,})/p(\d{16})\b").ok());

fn fits(pattern: &LazyLock<Option<Regex>>, value: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.find(value).is_some())
}

/// The value unless it is absent or null, as `??` reads it.
fn present(value: Option<&JsValue>) -> Option<&JsValue> {
    value.filter(|value| !matches!(value, JsValue::Null))
}

fn structured(result: &CallResult) -> Option<JsValue> {
    if let Some(content) = &result.structured_content
        && truthy(Some(content))
    {
        return Some(content.clone());
    }
    let parsed = parse(&result_text(result)).ok()?;
    matches!(parsed, JsValue::Object(_) | JsValue::Array(_)).then_some(parsed)
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct Identity {
    user_id: String,
    is_bot: bool,
    team: Option<String>,
}

/// Only a structured field counts: an id in free text may be that of another person.
fn identity_of(result: &CallResult) -> Option<Identity> {
    if result.is_error {
        return None;
    }
    let data = structured(result)?;
    let user = present(data.get("user"))
        .or_else(|| present(data.get("profile")))
        .unwrap_or(&data);
    let candidate = present(user.get("user_id"))
        .or_else(|| present(user.get("id")))
        .or_else(|| data.get("user_id"));
    let user_id = string(candidate).filter(|id| fits(&USER_ID, id))?;
    let bot = present(user.get("is_bot"))
        .or_else(|| present(data.get("is_bot")))
        .or_else(|| present(user.get("is_app_user")));
    let team = present(user.get("team_id")).or_else(|| data.get("team_id"));
    Some(Identity {
        user_id,
        is_bot: bot == Some(&JsValue::Bool(true)),
        team: string(team),
    })
}

struct Sent {
    ts: String,
    channel: String,
}

/// `ts` and channel together, from structured fields or from the only permalink of the answer.
fn sent_of(result: &CallResult) -> Option<Sent> {
    if result.is_error {
        return None;
    }
    let data = structured(result);
    let field = |name| data.as_ref().and_then(|data| data.get(name));
    let message = |name| field("message").and_then(|message| message.get(name));
    let first = |values: [Option<&JsValue>; 3], pattern| {
        let mut texts = values.into_iter().filter_map(string);
        texts.find(|value| fits(pattern, value))
    };
    let ts = first([field("ts"), field("message_ts"), message("ts")], &TS);
    let channel = first(
        [field("channel"), field("channel_id"), message("channel")],
        &CHANNEL_ID,
    );
    if let (Some(ts), Some(channel)) = (ts, channel) {
        return Some(Sent { ts, channel });
    }
    let text = result_text(result);
    let mut links = BTreeMap::new();
    for found in PERMALINK.as_ref()?.find_iter(&text) {
        let group = |index| found.group(index).map(|range| &text[range]);
        if let (Some(channel), Some(digits)) = (group(1), group(2)) {
            links.insert((channel, digits), ());
        }
    }
    let mut links = links.into_keys();
    let (Some((channel, digits)), None) = (links.next(), links.next()) else {
        return None;
    };
    let (seconds, fraction) = digits.split_at_checked(10)?;
    Some(Sent {
        ts: format!("{seconds}.{fraction}"),
        channel: channel.to_owned(),
    })
}

fn failed(code: &'static str) -> DeliveryReceipt {
    closed("failed", code, None)
}

fn closed(state: &'static str, code: &'static str, outbox: Option<&str>) -> DeliveryReceipt {
    DeliveryReceipt {
        state,
        error_code: Some(code),
        outbox_ref: outbox.map(str::to_owned),
    }
}

/// Whether the own direct message can receive a delivery.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SlackAvailability {
    Ready {
        user_id: String,
    },
    /// `not_connected`, `identity_unverified`, `identity_is_bot` or `tool_off`.
    Off(&'static str),
}

/// Delivery to the direct message of the person. The destination is always the user the same server
/// says the person is.
pub struct SlackSelf {
    pub store: Arc<DecisionStore>,
    pub servers: Arc<dyn EffectServers>,
    pub exclusions: Arc<dyn ExclusionSink>,
}

impl SlackSelf {
    fn server(&self) -> std::result::Result<Arc<dyn EffectTools>, &'static str> {
        let candidates = self.servers.candidates(&[SEND, PROFILE]);
        match candidates.as_slice() {
            [] => Err("not_connected"),
            [only] => Ok(self.servers.for_server(only, CallTrace::default())),
            _ => Err("ambiguous_server"),
        }
    }

    pub async fn available(&self) -> SlackAvailability {
        let tools = match self.server() {
            Ok(tools) => tools,
            Err("not_connected") => {
                return SlackAvailability::Off(if self.servers.published(&[SEND, PROFILE]) {
                    "tool_off"
                } else {
                    "not_connected"
                });
            }
            Err(_) => return SlackAvailability::Off("identity_unverified"),
        };
        let answer = match tools.call(PROFILE, object([])).await {
            Ok(answer) => answer,
            Err(ToolFailure::Denied) => return SlackAvailability::Off("tool_off"),
            Err(ToolFailure::Failed) => return SlackAvailability::Off("identity_unverified"),
        };
        match identity_of(&answer) {
            None => SlackAvailability::Off("identity_unverified"),
            Some(identity) if identity.is_bot => SlackAvailability::Off("identity_is_bot"),
            Some(identity) => SlackAvailability::Ready {
                user_id: identity.user_id,
            },
        }
    }

    /// The server to write through and who it says the person is.
    async fn recipient(
        &self,
    ) -> std::result::Result<(Arc<dyn EffectTools>, Identity), DeliveryReceipt> {
        let tools = self.server().map_err(|reason| {
            failed(if reason == "ambiguous_server" {
                reason
            } else {
                "tool_off"
            })
        })?;
        let answer = tools.call(PROFILE, object([])).await.ok();
        match answer.as_ref().and_then(identity_of) {
            None => Err(failed("identity_unverified")),
            Some(identity) if identity.is_bot => Err(failed("identity_is_bot")),
            Some(identity) => Ok((tools, identity)),
        }
    }

    fn message(identity: &Identity, text: &str) -> JsValue {
        object([
            ("channel_id", js(identity.user_id.as_str())),
            ("message", js(text)),
        ])
    }

    /// A message without a decision request. The conversation it stays in is left out of
    /// ingestion, and an answer without a readable receipt is uncertain.
    pub async fn deliver_plain(&self, text: &str) -> DeliveryReceipt {
        let (tools, identity) = match self.recipient().await {
            Ok(found) => found,
            Err(receipt) => return receipt,
        };
        let result = match tools.call(SEND, Self::message(&identity, text)).await {
            Ok(result) => result,
            Err(ToolFailure::Denied) => return failed("tool_off"),
            Err(ToolFailure::Failed) => return closed("uncertain", "send_threw", None),
        };
        let Some(sent) = sent_of(&result) else {
            let code = if result.is_error {
                "tool_error"
            } else {
                "receipt_unparsed"
            };
            return closed("uncertain", code, None);
        };
        let excluded = |kind, native_id: String| Exclusion {
            integration: "slack".to_owned(),
            account: identity.user_id.clone(),
            kind,
            native_id,
        };
        let entries = vec![
            excluded("conversation", sent.channel),
            excluded("message", sent.ts),
        ];
        let recorded = self.exclusions.add(entries).await.is_ok();
        DeliveryReceipt {
            state: "sent",
            error_code: (!recorded).then_some("exclusion_not_recorded"),
            outbox_ref: None,
        }
    }

    /// The request with its code, reserved in the outbox before it is sent.
    pub async fn deliver(&self, request_id: &str, text: &str) -> Result<DeliveryReceipt> {
        let store = &self.store;
        let (tools, identity) = match self.recipient().await {
            Ok(found) => found,
            Err(receipt) => return Ok(receipt),
        };
        let reserved = store
            .reserve_delivery(&ReserveDeliveryInput {
                request_id: request_id.to_owned(),
                integration: "slack".to_owned(),
                account: identity.user_id.clone(),
                correlation: format!("slack-{}", new_id()),
                conversation: Some(identity.user_id.clone()),
                team: identity.team.clone().filter(|team| !team.is_empty()),
                remote_user: Some(identity.user_id.clone()),
                provenance: "slack-mcp-user".to_owned(),
            })
            .await;
        let reservation = match reserved {
            Ok(reservation) => reservation,
            Err(error) => return self.not_reserved(request_id, &identity, error),
        };
        let delivery = reservation.delivery_id.as_str();
        let outbox = Some(delivery);
        if reservation.state == "sending" || !store.begin_send(delivery)? {
            return Ok(closed("uncertain", "delivery_in_flight", outbox));
        }
        let footer = render_decision_footer(
            &store.public_request(request_id)?,
            &store.code_for(request_id)?,
        );
        let text = format!("{}\n{footer}", text.trim_end_matches(is_space));
        let result = match tools.call(SEND, Self::message(&identity, &text)).await {
            Ok(result) => result,
            Err(ToolFailure::Denied) => {
                store.mark_delivery_failed(delivery)?;
                return Ok(closed("failed", "tool_off", outbox));
            }
            Err(ToolFailure::Failed) => {
                store.mark_delivery_uncertain(delivery)?;
                return Ok(closed("uncertain", "send_threw", outbox));
            }
        };
        let Some(sent) = sent_of(&result) else {
            store.mark_delivery_uncertain(delivery)?;
            let code = if result.is_error {
                "tool_error"
            } else {
                "receipt_unparsed"
            };
            return Ok(closed("uncertain", code, outbox));
        };
        let native = NativeReceipt {
            native_id: sent.ts.clone(),
            delivery_ref: Some(sent.ts),
            conversation: Some(sent.channel),
            ..NativeReceipt::default()
        };
        if store.record_native(delivery, &native).await.is_err() {
            return Ok(closed("uncertain", "receipt_not_recorded", outbox));
        }
        Ok(DeliveryReceipt {
            state: "sent",
            error_code: None,
            outbox_ref: Some(delivery.to_owned()),
        })
    }

    /// What a refused reservation means: a request already closed or already sent here.
    fn not_reserved(
        &self,
        request_id: &str,
        identity: &Identity,
        error: DecisionError,
    ) -> Result<DeliveryReceipt> {
        match error.code() {
            Some("request_not_open") => Ok(closed("skipped", "request_not_open", None)),
            Some(code @ "delivery_already_dispatched") => {
                let mut bindings = self.store.bindings_of(request_id)?.into_iter();
                let prior = bindings.rfind(|binding| {
                    binding.integration == "slack"
                        && binding.account == identity.user_id
                        && binding.delivery_state != "failed"
                });
                let sent = prior.is_some_and(|prior| prior.delivery_state == "sent");
                let state = if sent { "sent" } else { "uncertain" };
                Ok(closed(state, code, None))
            }
            _ => Err(error),
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct SlackPoll {
    pub inspected: u32,
    pub consumed: u32,
    /// Refused messages by reason, without their content.
    pub rejected: BTreeMap<&'static str, u32>,
}

impl SlackPoll {
    fn reject(&mut self, reason: &'static str) {
        *self.rejected.entry(reason).or_default() += 1;
    }
}

/// Only a structured list of messages is evidence; without it there is no approval.
fn thread_of(result: &CallResult, channel: &str) -> Vec<SlackEvidence> {
    if result.is_error {
        return Vec::new();
    }
    let data = match &result.structured_content {
        Some(content) if truthy(Some(content)) => content.clone(),
        _ => match parse(&result_text(result)) {
            Ok(parsed) => parsed,
            Err(_) => return Vec::new(),
        },
    };
    let messages = match &data {
        JsValue::Array(_) => Some(&data),
        data => data.get("messages"),
    };
    let Some(JsValue::Array(messages)) = messages else {
        return Vec::new();
    };
    let evidence = messages.iter().filter_map(|raw| {
        let own = |name| string(raw.get(name));
        let flagged = |name| {
            let value = raw.get(name).filter(|value| truthy(Some(value)));
            value.map(to_text)
        };
        Some(SlackEvidence {
            channel: own("channel").unwrap_or_else(|| channel.to_owned()),
            ts: own("ts")?,
            text: own("text")?,
            thread_ts: own("thread_ts"),
            user: own("user"),
            team: own("team"),
            bot_id: flagged("bot_id"),
            app_id: flagged("app_id"),
            subtype: own("subtype"),
            hidden: raw.get("hidden") == Some(&JsValue::Bool(true)),
            edited: truthy(raw.get("edited")),
        })
    });
    evidence.collect()
}

/// Reads the thread of each open delivery and gives the verified replies to the decisions.
pub async fn poll_replies(
    store: &DecisionStore,
    service: &DecisionService,
    servers: &dyn EffectServers,
) -> Result<SlackPoll> {
    let mut poll = SlackPoll::default();
    let bindings = store.open_bindings("slack")?;
    if bindings.is_empty() {
        return Ok(poll);
    }
    let candidates = servers.candidates(&[READ_THREAD]);
    let [only] = candidates.as_slice() else {
        poll.reject(if candidates.is_empty() {
            "tool_off"
        } else {
            "ambiguous_server"
        });
        return Ok(poll);
    };
    let tools = servers.for_server(only, CallTrace::default());
    for open in bindings {
        let views = store.bindings_of(&open.request_id)?;
        let view = views.into_iter().find(|view| view.id == open.binding_id);
        let filled = |value: Option<String>| value.filter(|value| !value.is_empty());
        let parts = view.and_then(|view| {
            let channel = filled(view.conversation.clone())?;
            let delivery = filled(view.delivery_ref.clone())?;
            Some((view, channel, delivery))
        });
        let Some((view, channel, delivery)) = parts else {
            poll.reject("binding_incomplete");
            continue;
        };
        let arguments = object([
            ("channel_id", js(channel.as_str())),
            ("message_ts", js(delivery.as_str())),
        ]);
        let thread = match tools.call(READ_THREAD, arguments).await {
            Ok(result) => thread_of(&result, &channel),
            Err(ToolFailure::Denied) => {
                poll.reject("tool_off");
                continue;
            }
            Err(ToolFailure::Failed) => {
                poll.reject("fetch_failed");
                continue;
            }
        };
        let binding = SlackBindingView {
            channel: Some(channel),
            team: view.team,
            user_id: view.remote_user,
            delivery_ts: Some(delivery),
            hub_ts: view.native_ids,
        };
        for evidence in thread {
            poll.inspected += 1;
            let parsed = match verify_slack_reply(&evidence, &binding) {
                Ok(parsed) => parsed,
                Err(reason) => {
                    poll.reject(reason);
                    continue;
                }
            };
            let reply = ReplyInput {
                integration: "slack".to_owned(),
                account: open.account.clone(),
                native_message_id: evidence.ts,
                binding_id: open.binding_id.clone(),
                parsed,
            };
            match service.process_reply(&reply).await? {
                Gated::Denied => poll.reject("authority_unavailable"),
                Gated::Value(consumed) => {
                    let decided = ["approved", "rejected", "revision_requested"];
                    if decided.contains(&consumed.outcome.as_str()) {
                        poll.consumed += 1;
                    }
                }
            }
        }
    }
    Ok(poll)
}
