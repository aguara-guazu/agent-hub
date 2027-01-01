//! The decisions with this crate and with 1.0.3, each on files of its own. Needs `node` and the
//! compiled packages. Every account, token and answer of Google is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::collections::HashMap;
use std::path::Path;
use std::process::Command;
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::{Arc, Mutex};

use base64::Engine as _;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use common::{fixtures, repository};
use hub_js::{JsValue, stringify};
use hub_memory::connectors::email_html::{
    EmailDecision, markdown_to_email_html, render_self_email,
};
use hub_memory::connectors::gmail_send::{
    GmailSelfSender, SelfMessage, SendOutcome, SenderStatus, compose_self_message,
};
use hub_memory::connectors::google_auth::GoogleAuth;
use hub_memory::connectors::http::{Web, WebAnswer, WebBody, WebRequest};
use hub_memory::decisions::codes::{derive_code, normalize_code};
use hub_memory::decisions::contract::{
    DecisionError, DecisionItemInput, DecisionRequestInput, Exclusion, ExclusionSink, PublicState,
    PublicStateSink,
};
use hub_memory::decisions::delivery::{
    GmailDelivery, deliver_decision_by_gmail, render_decision_footer,
};
use hub_memory::decisions::exclusions::MemoryExclusionSink;
use hub_memory::decisions::replies::{gmail_evidence, poll_gmail_replies};
use hub_memory::decisions::service::{ArtifactAuthority, DecisionService, Gated};
use hub_memory::decisions::store::{
    Claim, Completion, DecisionStore, DecisionStoreOptions, IntentRow, NativeReceipt, OwnerInput,
    ReplyInput, ReserveDeliveryInput,
};
use hub_memory::decisions::verifier::{
    GmailBindingView, GmailEvidence, SlackBindingView, SlackEvidence, Verification,
    extract_new_text, parse_reply, verify_gmail_reply, verify_slack_reply,
};
use hub_memory::{Clock, JobFailure, Reply};
use hub_store::vault::Vault;
use hub_store::{Database, DatabaseOptions, Secret};
use regress::Regex;
use serde_json::{Value, json};

const TABLES: [&str; 12] = [
    "meta",
    "decision_requests",
    "channel_bindings",
    "decision_items",
    "outbox",
    "inbound",
    "follow_ups",
    "delivery_releases",
    "follow_up_claims",
    "reply_failures",
    "grants",
    "action_intents",
];

#[derive(Default)]
struct Shared {
    now: AtomicI64,
    sink_fails: AtomicBool,
    mirror_fails: AtomicBool,
    authority: Mutex<Value>,
    published: Mutex<Vec<Value>>,
    says: Mutex<Vec<Value>>,
    asked: Mutex<Vec<Value>>,
}

impl Clock for Shared {
    fn now_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

impl Web for Shared {
    fn send(&self, request: WebRequest) -> Reply<'_, WebAnswer, JobFailure> {
        let login = request
            .headers
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case("authorization"));
        let body = request.body.map(|body| match body {
            WebBody::Json(body) => body.to_serde(),
            WebBody::Form(fields) => json!(fields),
        });
        self.asked.lock().unwrap().push(json!({
            "method": request.method,
            "url": request.url,
            "login": login.map(|(_, value)| value.clone()),
            "body": body,
        }));
        let mut says = self.says.lock().unwrap();
        let next = (!says.is_empty()).then(|| says.remove(0));
        Box::pin(async move {
            let next = next.ok_or_else(JobFailure::default)?;
            Ok(WebAnswer {
                status: u16::try_from(next["status"].as_u64().unwrap()).unwrap(),
                headers: Vec::new(),
                body: stringify(&JsValue::from(&next["body"])).into_bytes(),
            })
        })
    }
}

struct Sink {
    shared: Arc<Shared>,
    memory: MemoryExclusionSink,
}

impl ExclusionSink for Sink {
    fn add(&self, entries: Vec<Exclusion>) -> Reply<'_, (), DecisionError> {
        if self.shared.sink_fails.load(Ordering::SeqCst) {
            return Box::pin(async { Err(DecisionError::rule("sink_failed")) });
        }
        self.memory.add(entries)
    }
}

struct Mirror(Arc<Shared>);

impl PublicStateSink for Mirror {
    fn set(&self, entry: PublicState) -> Reply<'_, (), DecisionError> {
        let fails = self.0.mirror_fails.load(Ordering::SeqCst);
        if !fails {
            let entry = entry.to_js().to_serde();
            self.0.published.lock().unwrap().push(entry);
        }
        Box::pin(async move {
            match fails {
                true => Err(DecisionError::rule("mirror")),
                false => Ok(()),
            }
        })
    }
}

struct Reader(Arc<Shared>);

impl ArtifactAuthority for Reader {
    fn authority<'a>(&'a self, run_id: &'a str, _: Option<&'a str>) -> Reply<'a, String> {
        let value = self.0.authority.lock().unwrap()[run_id]
            .as_str()
            .unwrap_or("unknown")
            .to_owned();
        Box::pin(async move {
            match value.as_str() {
                "throw" => Err(hub_contracts::ContractError::internal()),
                _ => Ok(value),
            }
        })
    }
}

struct World {
    directory: std::path::PathBuf,
    shared: Arc<Shared>,
    db: Database,
    vault: Arc<Vault>,
    google: Arc<GoogleAuth>,
    sender: GmailSelfSender,
}

impl World {
    fn new(directory: &Path) -> Self {
        let shared = Arc::new(Shared::default());
        let db = Database::open(
            &directory.join("memory-v1.sqlite"),
            DatabaseOptions::default(),
        )
        .unwrap();
        let vault = Arc::new(Vault::new(directory));
        let google = Arc::new(GoogleAuth::new(
            vault.clone(),
            shared.clone(),
            shared.clone(),
            "http://127.0.0.1:4100/api/memory/google/callback".to_owned(),
        ));
        let sender = GmailSelfSender::new(google.clone(), shared.clone());
        Self {
            directory: directory.to_path_buf(),
            shared,
            db,
            vault,
            google,
            sender,
        }
    }

    fn store(&self) -> Arc<DecisionStore> {
        let options = DecisionStoreOptions {
            key: Secret::new(vec![7; 32]),
            exclusions: Arc::new(Sink {
                shared: self.shared.clone(),
                memory: MemoryExclusionSink {
                    db: self.db.clone(),
                },
            }),
            clock: self.shared.clone(),
            public_state: Some(Arc::new(Mirror(self.shared.clone()))),
            validate_effect: Some(Box::new(|_, effect| match effect.get("invalid") {
                Some(_) => Err(DecisionError::rule("invalid_effect")),
                None => Ok(()),
            })),
        };
        let file = self.directory.join("decisions.sqlite");
        Arc::new(DecisionStore::open(&file, options).unwrap())
    }
}

/// The references of the fixture, as the reference program explains them.
fn fill(answers: &[Value], value: &Value) -> Value {
    let reference = |text: &str| {
        let mut path = text[1..].split('.');
        let first = &answers[path.next().unwrap().parse::<usize>().unwrap()];
        path.fold(first.clone(), |found, key| match key.parse::<usize>() {
            Ok(index) => found[index].clone(),
            Err(_) => found[key].clone(),
        })
    };
    match value {
        Value::String(text) if text.starts_with('@') => reference(text),
        Value::String(text) => {
            let mut text = text.clone();
            while let Some(start) = text.find("{@") {
                let end = start + text[start..].find('}').unwrap();
                let found = reference(&text[start + 1..end]);
                text.replace_range(start..=end, found.as_str().unwrap());
            }
            text.into()
        }
        Value::Array(items) => items.iter().map(|item| fill(answers, item)).collect(),
        Value::Object(entries) => Value::Object(
            entries
                .iter()
                .map(|(key, item)| (key.clone(), fill(answers, item)))
                .collect(),
        ),
        other => other.clone(),
    }
}

fn text(value: &Value) -> String {
    value.as_str().unwrap().to_owned()
}

fn maybe(value: &Value) -> Option<String> {
    value.as_str().map(str::to_owned)
}

fn texts(value: &Value) -> Vec<String> {
    value
        .as_array()
        .map(|items| items.iter().map(text).collect())
        .unwrap_or_default()
}

fn request_input(value: &Value) -> DecisionRequestInput {
    let items = value["items"]
        .as_array()
        .unwrap()
        .iter()
        .map(|item| DecisionItemInput {
            ordinal: item["ordinal"].as_f64(),
            kind: text(&item["kind"]),
            project_id: text(&item["project_id"]),
            summary: text(&item["summary"]),
            exact_effect: JsValue::from(&item["exact_effect"]),
            operation_key: maybe(&item["operation_key"]),
        });
    DecisionRequestInput {
        run_id: text(&value["run_id"]),
        artifact_id: text(&value["artifact_id"]),
        owner_id: text(&value["owner_id"]),
        project_ids: texts(&value["project_ids"]),
        items: items.collect(),
        expires_at: text(&value["expires_at"]),
    }
}

fn reply_input(value: &Value) -> ReplyInput {
    ReplyInput {
        integration: text(&value["integration"]),
        account: text(&value["account"]),
        native_message_id: text(&value["native_message_id"]),
        binding_id: text(&value["binding_id"]),
        parsed: parse_reply(value["text"].as_str().unwrap()),
    }
}

fn owner_input(id: &Value, value: &Value) -> OwnerInput {
    OwnerInput {
        request_id: text(id),
        approve: value["kind"] == "approve",
        ordinals: value["ordinals"]
            .as_array()
            .unwrap()
            .iter()
            .map(|item| item.as_i64().unwrap())
            .collect(),
        digest: maybe(&value["digest"]),
    }
}

fn native(value: &Value) -> NativeReceipt {
    NativeReceipt {
        native_id: text(&value["native_id"]),
        thread_id: maybe(&value["thread_id"]),
        delivery_ref: maybe(&value["delivery_ref"]),
        conversation: maybe(&value["conversation"]),
    }
}

fn intent(row: &IntentRow) -> Value {
    json!({
        "intent_id": row.intent_id,
        "request_id": row.request_id,
        "item_id": row.item_id,
        "kind": row.kind,
        "effect": row.effect,
        "effect_digest": row.effect_digest,
        "operation_key": row.operation_key,
        "generation": row.generation,
        "state": row.state,
        "remote_ref": row.remote_ref,
        "result_digest": row.result_digest,
        "error_code": row.error_code,
        "created_at": row.created_at,
        "updated_at": row.updated_at,
    })
}

fn claim(claim: Claim) -> Value {
    match claim {
        Claim::Claimed {
            intent: row,
            generation,
        } => {
            json!({ "intent": intent(&row), "generation": generation })
        }
        Claim::Rejected(reason) => json!({ "rejected": reason }),
    }
}

fn gated<T>(outcome: Gated<T>, value: impl FnOnce(T) -> Value) -> Value {
    match outcome {
        Gated::Denied => json!({ "gated": true }),
        Gated::Value(inner) => json!({ "value": value(inner) }),
    }
}

fn verification(result: Verification) -> Value {
    match result {
        Ok(parsed) => json!({ "ok": true, "parsed": parsed.to_js().to_serde() }),
        Err(reason) => json!({ "ok": false, "reason": reason }),
    }
}

fn evidence_json(evidence: &GmailEvidence) -> Value {
    json!({
        "id": evidence.id,
        "threadId": evidence.thread_id,
        "labelIds": evidence.label_ids,
        "from": evidence.from,
        "inReplyTo": evidence.in_reply_to,
        "references": evidence.references,
        "autoSubmitted": evidence.auto_submitted,
        "hasAttachments": evidence.has_attachments,
        "bodyText": evidence.body_text,
    })
}

fn evidence_of(value: &Value) -> GmailEvidence {
    GmailEvidence {
        id: text(&value["id"]),
        thread_id: text(&value["threadId"]),
        label_ids: texts(&value["labelIds"]),
        from: texts(&value["from"]),
        in_reply_to: texts(&value["inReplyTo"]),
        references: texts(&value["references"]),
        auto_submitted: maybe(&value["autoSubmitted"]),
        has_attachments: value["hasAttachments"] == true,
        body_text: text(&value["bodyText"]),
    }
}

fn slack_evidence(value: &Value) -> SlackEvidence {
    SlackEvidence {
        channel: text(&value["channel"]),
        ts: text(&value["ts"]),
        thread_ts: maybe(&value["thread_ts"]),
        user: maybe(&value["user"]),
        team: maybe(&value["team"]),
        bot_id: maybe(&value["bot_id"]),
        app_id: maybe(&value["app_id"]),
        subtype: maybe(&value["subtype"]),
        hidden: value["hidden"] == true,
        edited: !value["edited"].is_null(),
        text: text(&value["text"]),
    }
}

fn message(value: &Value) -> SelfMessage {
    SelfMessage {
        message_id: text(&value["message_id"]),
        subject: text(&value["subject"]),
        text: text(&value["text"]),
        html: maybe(&value["html"]),
        in_reply_to: maybe(&value["in_reply_to"]),
        references: texts(&value["references"]),
        thread_id: maybe(&value["thread_id"]),
    }
}

async fn run(
    world: &World,
    store: &mut Arc<DecisionStore>,
    name: &str,
    args: &[Value],
) -> Result<Value, DecisionError> {
    let shared = &world.shared;
    let id = |at: usize| args[at].as_str().unwrap();
    let number = |at: usize| args[at].as_i64().unwrap();
    let service = DecisionService::new(store.clone(), Arc::new(Reader(shared.clone())));
    Ok(match name {
        "base64" => json!({ "raw": URL_SAFE_NO_PAD.encode(id(0)) }),
        "clock" => {
            let at = hub_js::parse_date(id(0)).unwrap();
            shared.now.store(at, Ordering::SeqCst);
            Value::Null
        }
        "connector" => {
            let tokens = json!({
                "access_token": format!("access-{}", id(0)),
                "refresh_token": "refresh",
                "expires_at": 4_102_444_800_000_i64,
                "scope": args[1],
            });
            let tokens = Secret::new(JsValue::from(&tokens));
            world.vault.save(id(0), &tokens).unwrap();
            Value::Null
        }
        "web" => {
            *shared.says.lock().unwrap() = args[0].as_array().unwrap().clone();
            Value::Null
        }
        "sink" => {
            shared.sink_fails.store(args[0] == true, Ordering::SeqCst);
            Value::Null
        }
        "mirror" => {
            shared.mirror_fails.store(args[0] == true, Ordering::SeqCst);
            Value::Null
        }
        "authority" => {
            *shared.authority.lock().unwrap() = args[0].clone();
            Value::Null
        }
        "reopen" => {
            store.close()?;
            *store = world.store();
            Value::Null
        }
        "prepare" => {
            let done = store.prepare_decision(&request_input(&args[0]))?;
            json!({ "request_id": done.request_id, "revision": done.revision, "created": done.created })
        }
        "public" => store.public_request(id(0))?.to_js().to_serde(),
        "code" => json!(store.code_for(id(0))?),
        "authority_of" => json!(store.authority_of(id(0))?),
        "approved" => store
            .approved_items(id(0))?
            .iter()
            .map(|item| {
                json!({ "item_id": item.item_id, "ordinal": item.ordinal, "kind": item.kind,
                    "project_id": item.project_id, "effect_digest": item.effect_digest,
                    "state": item.state })
            })
            .collect(),
        "follow_ups" => store
            .follow_ups(id(0))?
            .iter()
            .map(|one| {
                json!({ "ref": one.reference, "project_id": one.project_id,
                    "ordinal": one.ordinal, "text": one.text, "source": one.source,
                    "expires_at": one.expires_at, "consumed": one.consumed })
            })
            .collect(),
        "claim_follow_up" => json!(store.claim_follow_up(id(0), id(1), id(2))?),
        "of_run" => store
            .requests_of_run(id(0))?
            .iter()
            .map(|one| one.to_js().to_serde())
            .collect(),
        "revise" => {
            let effect = JsValue::from(&args[2]);
            let (request, revision) =
                store.revise_request(id(0), number(1), &effect, args[3].as_str())?;
            json!({ "request_id": request, "revision": revision })
        }
        "revoke" => {
            store.revoke_request(id(0))?;
            Value::Null
        }
        "revoke_all" => json!(store.revoke_all()?),
        "expire_due" => json!(store.expire_due()?),
        "reserve" => {
            let input = &args[0];
            let reserved = store
                .reserve_delivery(&ReserveDeliveryInput {
                    request_id: text(&input["request_id"]),
                    integration: text(&input["integration"]),
                    account: text(&input["account"]),
                    correlation: text(&input["correlation"]),
                    conversation: maybe(&input["conversation"]),
                    team: maybe(&input["team"]),
                    remote_user: maybe(&input["remote_user"]),
                    provenance: text(&input["provenance"]),
                })
                .await?;
            json!({ "delivery_id": reserved.delivery_id, "binding_id": reserved.binding_id,
                "correlation": reserved.correlation, "state": reserved.state })
        }
        "begin" => json!(store.begin_send(id(0))?),
        "native" => {
            store.record_native(id(0), &native(&args[1])).await?;
            Value::Null
        }
        "uncertain" => {
            store.mark_delivery_uncertain(id(0))?;
            Value::Null
        }
        "failed" => {
            store.mark_delivery_failed(id(0))?;
            Value::Null
        }
        "reconcile" => {
            let found = (!args[1].is_null()).then(|| native(&args[1]));
            store.reconcile_delivery(id(0), found.as_ref()).await?;
            Value::Null
        }
        "bindings" => store
            .bindings_of(id(0))?
            .iter()
            .map(|one| {
                json!({ "id": one.id, "integration": one.integration, "account": one.account,
                    "conversation": one.conversation, "team": one.team,
                    "remote_user": one.remote_user, "delivery_ref": one.delivery_ref,
                    "state": one.state, "delivery_state": one.delivery_state,
                    "correlations": one.correlations, "native_ids": one.native_ids,
                    "released_by_owner": one.released_by_owner })
            })
            .collect(),
        "open_bindings" => store
            .open_bindings(id(0))?
            .iter()
            .map(|one| {
                json!({ "binding_id": one.binding_id, "request_id": one.request_id,
                    "account": one.account })
            })
            .collect(),
        "excluded" => {
            let kind = ["message", "thread", "rfc_message_id", "conversation"]
                .into_iter()
                .find(|kind| args[0]["kind"] == *kind)
                .unwrap();
            json!(store.is_excluded(&Exclusion {
                integration: text(&args[0]["integration"]),
                account: text(&args[0]["account"]),
                kind,
                native_id: text(&args[0]["native_id"]),
            })?)
        }
        "reply" => store
            .consume_reply(&reply_input(&args[0]))?
            .to_js()
            .to_serde(),
        "owner" => store
            .consume_owner(&owner_input(&args[0]["request_id"], &args[0]))?
            .to_js()
            .to_serde(),
        "repropose" => {
            let (request, revision, items) = store.repropose_request(id(0), id(1))?;
            json!({ "request_id": request, "revision": revision, "items": items })
        }
        "awaiting" => store
            .awaiting_reply()?
            .iter()
            .map(|one| {
                json!({ "request_id": one.request_id, "run_id": one.run_id,
                    "project_ids": one.project_ids.to_serde(), "created_at": one.created_at,
                    "expires_at": one.expires_at, "pending": one.pending })
            })
            .collect(),
        "carryover" => store
            .carryover_items(id(0), usize::try_from(number(1)).unwrap())?
            .iter()
            .map(|one| {
                json!({ "request_id": one.request_id, "run_id": one.run_id,
                    "ordinal": one.ordinal, "kind": one.kind, "project_id": one.project_id,
                    "summary": one.summary, "effect": one.effect.to_serde(),
                    "operation_key": one.operation_key, "expires_at": one.expires_at })
            })
            .collect(),
        "close_uncertain" => json!(store.close_uncertain_deliveries(id(0), id(1))?),
        "item_effect" => match store.item_effect(id(0), number(1))? {
            Some((kind, state, effect)) => {
                json!({ "kind": kind, "state": state, "effect": effect.to_serde() })
            }
            None => Value::Null,
        },
        "intent" => store.intent(id(0))?.map_or(Value::Null, |row| intent(&row)),
        "pending_intents" => store.pending_intents()?.iter().map(intent).collect(),
        "claim" => claim(store.claim_intent(id(0), number(1))?),
        "dispatch" => json!(store.mark_dispatching(id(0), number(1))?),
        "release" => {
            store.release_intent(id(0), number(1), id(2), id(3))?;
            Value::Null
        }
        "complete" => {
            let receipt = &args[2];
            json!(store.complete_intent(
                id(0),
                number(1),
                &Completion {
                    state: text(&receipt["state"]),
                    remote_ref: maybe(&receipt["remote_ref"]),
                    result_digest: maybe(&receipt["result_digest"]),
                    error_code: maybe(&receipt["error_code"]),
                }
            )?)
        }
        "recover" => {
            let done = store.recover()?;
            json!({ "uncertain": done.uncertain, "reopened": done.reopened,
                "deliveries": done.deliveries })
        }
        "resync" => {
            store.resync_mirror()?;
            Value::Null
        }
        "flush" => {
            store.flush_mirror().await?;
            Value::Array(shared.published.lock().unwrap().drain(..).collect())
        }
        "live" => json!(service.live(id(0)).await?),
        "service_prepare" => gated(
            service.prepare_decision(&request_input(&args[0])).await?,
            |done| json!({ "request_id": done.request_id, "revision": done.revision, "created": done.created }),
        ),
        "service_reply" => gated(
            service.process_reply(&reply_input(&args[0])).await?,
            |done| done.to_js().to_serde(),
        ),
        "service_owner" => gated(
            service
                .process_owner(&owner_input(&args[0], &args[1]))
                .await?,
            |done| done.to_js().to_serde(),
        ),
        "service_claim" => gated(service.claim_for_dispatch(id(0), number(1)).await?, claim),
        "service_follow_up" => gated(
            service.claim_follow_up(id(0), id(1), id(2)).await?,
            |done| json!(done),
        ),
        "dispatchable" => service.dispatchable().await?.iter().map(intent).collect(),
        "parse" => parse_reply(id(0)).to_js().to_serde(),
        "extract" => json!(extract_new_text(id(0))),
        "normalize" => json!(normalize_code(id(0))),
        "derive" => json!(derive_code(&[7; 32], id(0), id(1), number(2), number(3))),
        "verify_gmail" => verification(verify_gmail_reply(
            &evidence_of(&args[0]),
            &GmailBindingView {
                account: text(&args[1]["account"]),
                verified_aliases: texts(&args[1]["verifiedAliases"]),
                thread_id: maybe(&args[1]["threadId"]),
                correlations: texts(&args[1]["correlations"]),
                hub_native_ids: texts(&args[1]["hubNativeIds"]),
            },
        )),
        "verify_slack" => verification(verify_slack_reply(
            &slack_evidence(&args[0]),
            &SlackBindingView {
                channel: maybe(&args[1]["channel"]),
                team: maybe(&args[1]["team"]),
                user_id: maybe(&args[1]["userId"]),
                delivery_ts: maybe(&args[1]["deliveryTs"]),
                hub_ts: texts(&args[1]["hubTs"]),
            },
        )),
        "evidence" => evidence_json(&gmail_evidence(&JsValue::from(&args[0]))),
        "html" => json!(markdown_to_email_html(id(0))),
        "email" => {
            let input = &args[0];
            let decision = input["decision"].as_object().map(|decision| EmailDecision {
                items: decision["items"]
                    .as_array()
                    .unwrap()
                    .iter()
                    .map(|item| (item["ordinal"].as_i64().unwrap(), text(&item["summary"])))
                    .collect(),
                reply_line: text(&decision["reply_line"]),
                expires: text(&decision["expires"]),
            });
            json!(render_self_email(
                input["title"].as_str().unwrap(),
                input["markdown"].as_str().unwrap(),
                decision.as_ref(),
                input["preheader"].as_str(),
            ))
        }
        "footer" => json!(render_decision_footer(
            &store.public_request(id(0))?,
            &store.code_for(id(0))?
        )),
        "compose" => match compose_self_message(id(0), &message(&args[1]), "hub-alt_fixed") {
            Some(composed) => json!(composed),
            None => json!({ "refused": "other" }),
        },
        "status" => match world.sender.status(id(0)).await? {
            SenderStatus::Ok { account } => json!({ "state": "ok", "account": account }),
            SenderStatus::ScopeMissing => json!({ "state": "scope_missing" }),
            SenderStatus::IdentityUnverified => json!({ "state": "identity_unverified" }),
        },
        "send" => match world
            .sender
            .send(id(0), &message(&args[1]), args[2].as_str())
            .await?
        {
            SendOutcome::Sent {
                native_id,
                thread_id,
            } => json!({ "state": "sent", "native_id": native_id, "thread_id": thread_id }),
            SendOutcome::Failed(reason) => json!({ "state": "failed", "reason": reason }),
            SendOutcome::Uncertain(reason) => json!({ "state": "uncertain", "reason": reason }),
        },
        "deliver" => {
            let input = GmailDelivery {
                request_id: text(&args[0]["request_id"]),
                connector_id: text(&args[0]["connector_id"]),
                subject: text(&args[0]["subject"]),
                text: text(&args[0]["text"]),
            };
            let fixed = maybe(&args[1]);
            let generate = fixed.map(|id| move || id.clone());
            let generate = generate
                .as_ref()
                .map(|generate| generate as &(dyn Fn() -> String + Send + Sync));
            deliver_decision_by_gmail(store, &world.sender, &input, generate)
                .await?
                .to_js()
                .to_serde()
        }
        "poll" => {
            let done = poll_gmail_replies(&service, &world.google, &**shared, id(0)).await?;
            json!({ "inspected": done.inspected, "consumed": done.consumed,
                "rejected": done.rejected })
        }
        "flush_sorted" => {
            store.flush_mirror().await?;
            let mut published: Vec<Value> = shared.published.lock().unwrap().drain(..).collect();
            published.sort_by_key(|entry| format!("{} {}", entry["run_id"], entry["ordinal"]));
            Value::Array(published)
        }
        "asked" => Value::Array(shared.asked.lock().unwrap().drain(..).collect()),
        other => panic!("unknown step {other}"),
    })
}

fn dump(world: &World) -> Value {
    let connection = rusqlite::Connection::open(world.directory.join("decisions.sqlite")).unwrap();
    let rows = |connection: &rusqlite::Connection, query: &str| -> Value {
        let mut statement = connection.prepare(query).unwrap();
        let names: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let rows = statement
            .query_map([], |row| {
                let entries = names.iter().enumerate().map(|(at, name)| {
                    let value = match row.get::<_, rusqlite::types::Value>(at)? {
                        rusqlite::types::Value::Null => Value::Null,
                        rusqlite::types::Value::Integer(number) => json!(number),
                        rusqlite::types::Value::Real(number) => json!(number),
                        rusqlite::types::Value::Text(text) => json!(text),
                        rusqlite::types::Value::Blob(blob) => json!(blob),
                    };
                    Ok((name.clone(), value))
                });
                Ok(Value::Object(entries.collect::<rusqlite::Result<_>>()?))
            })
            .unwrap();
        rows.map(Result::unwrap).collect()
    };
    let mut tables = serde_json::Map::new();
    for table in TABLES {
        let query = format!("SELECT * FROM {table} ORDER BY rowid");
        tables.insert(table.to_owned(), rows(&connection, &query));
    }
    let memory = rusqlite::Connection::open(world.directory.join("memory-v1.sqlite")).unwrap();
    let exclusions = rows(
        &memory,
        "SELECT integration, account, kind, native_id FROM decision_exclusions ORDER BY \
         integration, account, kind, native_id",
    );
    tables.insert("decision_exclusions".to_owned(), exclusions);
    Value::Object(tables)
}

/// Replaces what is random on each side: identifiers by order of appearance, and the codes and
/// their HMAC, which derive from them. The raw mail is compared decoded.
#[derive(Default)]
struct Names(HashMap<String, usize>);

impl Names {
    fn mask(&mut self, value: &mut Value, key: &str) {
        match value {
            Value::Array(items) => items.iter_mut().for_each(|item| self.mask(item, key)),
            Value::Object(entries) => {
                let mut keys: Vec<String> = entries.keys().cloned().collect();
                keys.sort();
                for key in keys {
                    self.mask(entries.get_mut(&key).unwrap(), &key);
                }
            }
            Value::String(text) if key == "raw" => {
                let raw = URL_SAFE_NO_PAD.decode(text.as_str()).unwrap();
                *text = self.text(&decoded(&String::from_utf8(raw).unwrap()));
            }
            Value::String(text) if key == "code_hmac" => "<hmac>".clone_into(text),
            Value::String(text) => *text = self.text(text),
            // The codes are random, and with them the order of the bytes of a follow up.
            _ => {}
        }
    }

    fn text(&mut self, text: &str) -> String {
        let uuid =
            Regex::new("[0-9a-f]{8}-[0-9a-f]{4}-4[0-9a-f]{3}-[0-9a-f]{4}-[0-9a-f]{12}").unwrap();
        let code = Regex::new(r"\b[2-9A-HJKMNP-TV-Z]{4}-[2-9A-HJKMNP-TV-Z]{4}\b").unwrap();
        let reference = Regex::new(r"^[0-9a-f]{32}$").unwrap();
        if reference.find(text).is_some() {
            return "<reference>".to_owned();
        }
        let (mut out, mut end) = (String::new(), 0);
        for found in uuid.find_iter(text) {
            let next = self.0.len();
            let number = *self.0.entry(text[found.range()].to_owned()).or_insert(next);
            out.push_str(&text[end..found.start()]);
            out.push_str(&format!("<id-{number}>"));
            end = found.end();
        }
        out.push_str(&text[end..]);
        let mut masked = String::new();
        let mut end = 0;
        for found in code.find_iter(&out) {
            masked.push_str(&out[end..found.start()]);
            masked.push_str("<code>");
            end = found.end();
        }
        masked.push_str(&out[end..]);
        masked
    }
}

/// The mail with its base64 parts in clear, and its random boundary fixed.
fn decoded(mail: &str) -> String {
    let boundary = Regex::new("hub-alt_[0-9a-f]{24}").unwrap();
    let mut out = String::new();
    for block in mail.split("\r\n\r\n") {
        let (body, rest) = block
            .split_once("\r\n--")
            .map_or((block, None), |(body, rest)| (body, Some(rest)));
        match STANDARD.decode(body.replace("\r\n", "")) {
            Ok(bytes) if !body.is_empty() => out.push_str(&String::from_utf8_lossy(&bytes)),
            _ => out.push_str(body),
        }
        out.push_str("\r\n\r\n");
        if let Some(rest) = rest {
            out.push_str("--");
            out.push_str(rest);
            out.push_str("\r\n\r\n");
        }
    }
    let found: Vec<_> = boundary
        .find_iter(&out)
        .map(|found| out[found.range()].to_owned())
        .collect();
    for one in found {
        out = out.replace(&one, "hub-alt_fixed");
    }
    out
}

#[tokio::test(flavor = "multi_thread")]
async fn decisions_match_the_reference() {
    let root = std::env::temp_dir().join(format!("hub-decisions-{}", uuid::Uuid::new_v4()));
    let (ours, theirs) = (root.join("ours"), root.join("theirs"));
    std::fs::create_dir_all(&ours).unwrap();
    std::fs::create_dir_all(&theirs).unwrap();
    let steps_file = fixtures().join("decisions-steps.json");

    let output = Command::new("node")
        .arg(fixtures().join("decisions-reference.mjs"))
        .arg(&theirs)
        .arg(&steps_file)
        .env("REPOSITORY", repository())
        .env("TZ", "UTC")
        .output()
        .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let mut expected: Value = serde_json::from_slice(&output.stdout).unwrap();

    let steps: Vec<Vec<Value>> =
        serde_json::from_str(&std::fs::read_to_string(&steps_file).unwrap()).unwrap();
    let world = World::new(&ours);
    let mut store = world.store();
    let mut answers = Vec::new();
    for step in &steps {
        let name = step[0].as_str().unwrap();
        let args: Vec<Value> = step[1..].iter().map(|arg| fill(&answers, arg)).collect();
        let answer = match run(&world, &mut store, name, &args).await {
            Ok(answer) => answer,
            Err(error) => json!({ "refused": error.code().unwrap_or("other") }),
        };
        answers.push(answer);
    }
    store.close().unwrap();
    let tables = dump(&world);

    let (mut left, mut right) = (Names::default(), Names::default());
    let reference = expected["answers"].as_array_mut().unwrap();
    assert_eq!(answers.len(), reference.len());
    for (at, (mut answer, theirs)) in answers.into_iter().zip(reference).enumerate() {
        left.mask(&mut answer, "");
        right.mask(theirs, "");
        assert_eq!(
            answer,
            *theirs,
            "step {at}: {}",
            serde_json::to_string(&steps[at]).unwrap()
        );
    }
    let mut tables = tables;
    for name in TABLES.iter().copied().chain(["decision_exclusions"]) {
        // The order of the exclusions follows their random identifiers.
        let (mut ours, mut theirs) = (tables[name].take(), expected["tables"][name].take());
        left.mask(&mut ours, "");
        right.mask(&mut theirs, "");
        assert_eq!(ours, theirs, "table {name}");
    }
    world.db.close();
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn a_reply_of_separators_is_read_once() {
    let from = std::time::Instant::now();
    for unit in [" ", "."] {
        hub_memory::decisions::verifier::parse_reply(&format!("aprobar{}x", unit.repeat(200_000)));
    }
    assert!(from.elapsed() < std::time::Duration::from_secs(10));
}
