//! A team as its leader and its members see it. Never an invitation, a key or what a program
//! wrote.

use std::sync::LazyLock;

use hub_contracts::error::check;
use hub_contracts::schema::{Schema, array, boolean, object, string};
use hub_js::{JsValue, parse_date, utf16_len};
use hub_store::Row;
use serde_json::{Value, json};

use super::super::access::iso;
use super::super::room::{Room, id_of, refused};
use super::Teams;
use super::launch::LOGIN_REQUIRED;
use super::rules::Coordinator;
use crate::data::{Data, js, new_id, object as value};
use crate::error::Result;
use crate::sql::{json as whole, one, param, text};

/// Without news for this long, nobody knows whether a process works.
const STALE_MS: i64 = 90_000;
const MAX_SAFE: f64 = 9_007_199_254_740_991.0;

const CODES: [&str; 46] = [
    "fleet_admission_closed",
    "fleet_already_running",
    "fleet_answer_unconfirmed",
    "fleet_config_rejected",
    "fleet_dispatch_failed",
    "fleet_effort_unavailable",
    "fleet_event_delivery_failed",
    "fleet_fork_unsupported",
    "fleet_interrupt_failed",
    "fleet_invalid_answers",
    "fleet_invalid_input",
    "fleet_invalid_protocol",
    "fleet_invalid_start",
    "fleet_invalid_turn_status",
    "fleet_kiro_auth_required",
    "fleet_kiro_auth_required_load",
    "fleet_kiro_model_catalog_timeout",
    "fleet_manager_closed",
    "fleet_mid_turn_unsupported",
    "fleet_missing_turn_id",
    "fleet_model_unavailable",
    "fleet_not_busy",
    "fleet_not_idle",
    "fleet_previous_process_unconfirmed",
    "fleet_process_exited",
    "fleet_process_identity_unverified",
    "fleet_process_stopped",
    "fleet_process_unavailable",
    "fleet_protocol_packet_too_large",
    "fleet_protocol_timeout",
    "fleet_question_unavailable",
    "fleet_resume_only_unsupported",
    "fleet_resume_unsupported",
    "fleet_rpc_error",
    "fleet_send_failed",
    "fleet_session_mismatch",
    "fleet_shutdown_timeout",
    "fleet_spawn_failed",
    "fleet_start_failed",
    "fleet_stdin_failed",
    "fleet_steer_rejected",
    "fleet_steer_unconfirmed",
    "fleet_turn_failed",
    "fleet_unexpected_server_request",
    "fleet_unknown_id",
    "fleet_unknown_stop_reason",
];
const PHASES: [&str; 8] = [
    "initialize",
    "session/load",
    "session/new",
    "session/prompt",
    "session/set_config_option",
    "thread/start",
    "thread/resume",
    "thread/fork",
];
const STOPS: [&str; 6] = [
    "end_turn",
    "cancelled",
    "max_tokens",
    "max_turn_requests",
    "refusal",
    "unknown",
];
const PACKETS: [&str; 5] = [
    "request",
    "response",
    "notification",
    "invalid",
    "oversized",
];
const LOGIN: [&str; 1] = ["login_required"];
const ORDER: [&str; 2] = ["before_failure", "after_failure"];

static QUESTIONS: LazyLock<Schema> = LazyLock::new(|| {
    let option = object(vec![
        ("label", string().max(500)),
        ("description", string().max(2000)),
    ]);
    let question = object(vec![
        ("id", string().min(1).max(200)),
        ("header", string().max(300)),
        ("question", string().min(1).max(8000)),
        ("isOther", boolean().optional()),
        ("isSecret", boolean().optional()),
        (
            "options",
            array(option.strict()).max(30).nullable().optional(),
        ),
    ]);
    let asked = object(vec![
        ("id", string().min(1).max(200)),
        ("questions", array(question.strict()).min(1).max(20)),
    ]);
    array(asked.strict()).max(32)
});

/// What a program asks, when it is well formed.
pub(super) fn questions(kept: &Data) -> Option<Value> {
    let asked = kept.get("questions")?.to_serde();
    QUESTIONS.parse(Some(&asked)).ok()
}

/// Only what the hub itself wrote of a failure.
fn add_diagnostics(kept: &Data, told: &mut Data) {
    let known = |told: &mut Data, key: &str, allowed: &[&str]| {
        let found = kept.string(key);
        if let Some(found) = found.filter(|found| allowed.contains(&&**found)) {
            told.set(key, found);
        }
    };
    known(told, "first_error", &CODES);
    known(told, "error_code", &CODES);
    known(told, "phase", &PHASES);
    known(told, "error_cause", &LOGIN);
    known(told, "acp_method", &PHASES);
    known(told, "stop_reason", &STOPS);
    known(told, "packet_type", &PACKETS);
    for key in ["packet_bytes", "acp_error_code", "exit_code"] {
        match kept.get(key) {
            Some(number @ JsValue::Number(it)) if it.fract() == 0.0 && it.abs() <= MAX_SAFE => {
                told.put(key.into(), number.clone());
            }
            _ => {}
        }
    }
    let is_signal = |signal: &String| {
        let name = signal.strip_prefix("SIG").unwrap_or_default().as_bytes();
        (1..=12).contains(&name.len())
            && name
                .iter()
                .all(|it| it.is_ascii_uppercase() || it.is_ascii_digit())
    };
    if let Some(signal) = kept.string("exit_signal").filter(is_signal) {
        told.set("exit_signal", signal);
    }
    if kept.truthy("persistence_failed") {
        told.set("persistence_failed", true);
    }
    let requested = kept.truthy("hub_signal") || kept.truthy("hub_requested");
    told.set("hub_requested", requested);
    known(told, "hub_signal_order", &ORDER);
}

/// What is told of the process of a member. `heard` is when it last wrote something.
fn process(kept: &Data, now: i64, heard: Option<&str>) -> Data {
    let short = |key: &str| {
        let found = kept.string(key);
        found.filter(|it| utf16_len(it) <= 512 && !it.contains(|it: char| it.is_ascii_control()))
    };
    let mut told = Data::default();
    told.set("provider", "hub");
    add_diagnostics(kept, &mut told);
    if let Some(questions) = questions(kept) {
        told.set("questions", questions);
    }
    let generation = kept.string("generation").unwrap_or_else(new_id);
    told.set("generation", generation);
    let state = short("state").unwrap_or_else(|| "unknown".to_owned());
    let working = ["busy", "running", "working", "starting"].contains(&&*state);
    told.set("state", state);
    told.set("native_id", short("native_id"));
    told.set("turn_id", short("turn_id"));
    let updated = kept.string("updated_at");
    let updated = updated.filter(|at| parse_date(at).is_some());
    let updated = updated.unwrap_or_else(|| iso(now));
    let last = parse_date(&updated).max(heard.and_then(parse_date));
    told.set("updated_at", updated);
    if working && now - last.unwrap_or_default() > STALE_MS {
        told.set("state", "unknown");
        told.set("activity_stale", true);
    }
    told
}

/// How the plan was approved. It lifts no restriction of a program.
pub(super) fn authorization(plan: &Row) -> Result<Data> {
    let document = Data::new(plan.json("plan")?);
    let or_null = |name: &str| js(plan.text(name));
    let instruction = plan.text("human_instruction");
    let legacy = instruction.filter(|it| !it.is_empty());
    let source = plan.text("approval_source");
    let source = source.or(legacy.map(|_| "legacy_record"));
    let mut told = Data::new(Some(&value([
        ("plan_id", or_null("id")),
        ("digest", or_null("digest")),
        ("source", js(source)),
        ("instruction", js(instruction)),
        ("coordinator_id", or_null("created_by")),
        ("approved_by_user_id", or_null("approved_by_user_id")),
    ])));
    if let Some(permissions) = document.get("permissions") {
        told.put("permissions".into(), permissions.clone());
    }
    told.set("scope", plan.text("objective"));
    if document.truthy("resident_project_id")
        && let Some(project) = document.get("resident_project_id")
    {
        told.put("project_id".into(), project.clone());
    }
    if let Some(project) = plan.text("delegation_project_id") {
        let delegation = value([
            ("project_id", js(project)),
            ("version", js(plan.number("delegation_version"))),
            ("decision_request_id", or_null("decision_request_id")),
        ]);
        told.put("delegation".into(), delegation);
    }
    Ok(told)
}

const MEMBERS: &str = "SELECT id,ordinal,worktree_name,cli,model,effort,role,task,capabilities,state,workspace_id,\
     workspace_path,workspace_repo_id,workspace_head,runtime,launch_handle,launch_kind,\
     operation_id,prompt_outcome,error,invitation_expires_at,invitation_used_at,session_id,\
     channel_id,work_thread_id,created_at,updated_at FROM chat_team_members WHERE team_id=$1 \
     ORDER BY ordinal,id";

/// Its nickname, what it said that it does and the last thing that it wrote in the team.
fn add_person(room: &Room<'_, '_>, root: &str, told: &mut Data) -> Result<()> {
    let session = param(told.get("session_id"));
    let query = "SELECT nickname FROM chat_sessions WHERE id=$1";
    let nickname = one(room.sql, query, std::slice::from_ref(&session))?;
    let nickname = nickname.and_then(|row| row.text("nickname").map(str::to_owned));
    told.set("nickname", nickname);
    let row = |query: &str| -> Result<JsValue> {
        let found = one(room.sql, query, &[session.clone(), root.into()])?;
        found.as_ref().map_or(Ok(JsValue::Null), whole)
    };
    let work = "SELECT status,waiting_for,summary,updated_at,report_message_id FROM \
                chat_work_state WHERE session_id=$1 AND thread_id IN (SELECT id FROM chat_threads \
                WHERE id=$2 OR team_root_thread_id=$2) ORDER BY updated_at DESC LIMIT 1";
    told.put("work".into(), row(work)?);
    let report = "SELECT m.id,m.thread_id,substr(m.text,1,600) AS text,m.created_at FROM \
                  chat_messages m JOIN chat_threads t ON t.id=m.thread_id WHERE m.author_id=$1 \
                  AND (t.id=$2 OR t.team_root_thread_id=$2) ORDER BY m.seq DESC LIMIT 1";
    told.put("last_report".into(), row(report)?);
    Ok(())
}

pub(super) fn view(room: &Room<'_, '_>, plan: &str, who: &Coordinator) -> Result<Data> {
    let query = "SELECT * FROM chat_team_plans WHERE id=$1";
    let missing = "Plan de equipo inexistente";
    let plan = one(room.sql, query, &[plan.into()])?.ok_or_else(|| refused(404, missing))?;
    let id = id_of(&plan);
    let query = "SELECT id FROM chat_team_members WHERE team_id=$1 AND session_id=$2 AND \
                 state='joined'";
    let joined = |id: &str| room.has(query, &[id.into(), who.id.as_str().into()]);
    let own = plan.text("created_by") == Some(&who.id) || joined(&id)?;
    check(own, "La sesión no pertenece a este equipo", 403)?;
    let root = text(&plan, "root_thread_id");
    let mut members = Vec::new();
    let mut counts = [0; 3];
    for row in room.sql.query(MEMBERS, &[id.as_str().into()])? {
        let has = |name: &str| !text(&row, name).is_empty();
        let marks = [
            has("workspace_id"),
            has("launch_handle") && has("prompt_outcome"),
            has("session_id"),
        ];
        for (count, mark) in counts.iter_mut().zip(marks) {
            *count += i32::from(mark);
        }
        let mut told = Data::new(Some(&whole(&row)?));
        if !has("session_id") {
            told.set("channel_id", Value::Null);
        }
        if let Some(kept) = row.json("runtime")?.filter(|kept| **kept != JsValue::Null) {
            let process = process(&Data::new(Some(kept)), room.now, None);
            if process.string("error_cause").is_some()
                && process.string("state").as_deref() == Some("failed")
            {
                told.set("error", LOGIN_REQUIRED);
            }
            told.put("runtime".into(), process.into_value());
        }
        add_person(room, &root, &mut told)?;
        members.push(told.into_value());
    }
    let mut document = Data::new(plan.json("plan")?);
    if !who.is_resident() && !(room.quotas)(&who.agent) {
        document.set("usage", json!([]));
        let message = "Quota lookup is disabled for this client.";
        document.set("usage_guidance", message);
        document.set("usage_redacted", true);
    }
    let or_null = |name: &str| js(plan.text(name));
    let parent = plan.json("parent")?.cloned().unwrap_or(JsValue::Null);
    let launch = value([
        ("started_at", or_null("launch_started_at")),
        ("accepted_at", or_null("launched_at")),
        (
            "instruction_declared",
            js(!text(&plan, "human_instruction").is_empty()),
        ),
    ]);
    let close = value([
        ("at", or_null("closed_at")),
        ("reason", or_null("close_reason")),
    ]);
    let [workspaces, processes, sessions] = counts;
    let progress = json!({
        "prepared": true, "workspaces_created": workspaces, "processes_accepted": processes,
        "joined": sessions, "total": members.len(),
    });
    Ok(Data::new(Some(&value([
        ("id", or_null("id")),
        ("digest", or_null("digest")),
        ("objective", or_null("objective")),
        ("state", or_null("state")),
        ("master_channel_id", or_null("master_channel_id")),
        ("root_thread_id", or_null("root_thread_id")),
        ("created_by", or_null("created_by")),
        ("parent", parent),
        ("base_revision", or_null("base_revision")),
        ("plan", document.into_value()),
        ("launch", launch),
        ("authorization", authorization(&plan)?.into_value()),
        ("close", close),
        ("members", JsValue::Array(members)),
        ("progress", js(progress)),
    ]))))
}

impl Teams {
    pub(super) async fn shown(&self, plan: &str, who: &Coordinator) -> Result<JsValue> {
        let (plan, who) = (plan.to_owned(), who.clone());
        let read = self.read(move |_, room| view(room, &plan, &who).map(Data::into_value));
        read.await
    }

    /// With what each process says now. It only looks: what is kept is written by the process.
    pub(super) async fn status(&self, plan: &str, who: &Coordinator) -> Result<JsValue> {
        let (id, own) = (plan.to_owned(), who.clone());
        let mut told = self.read(move |_, room| view(room, &id, &own)).await?;
        let Some(JsValue::Array(members)) = told.remove("members") else {
            return Ok(told.into_value());
        };
        let progress = told.remove("progress");
        let mut observed = Vec::with_capacity(members.len());
        for member in members {
            let member = Data::new(Some(&member));
            let handle = member.string("launch_handle");
            let has_process = member.truthy("runtime");
            let seen = match handle.filter(|handle| has_process && !handle.is_empty()) {
                Some(handle) => Some(self.0.runtime.status(&handle).await.ok().flatten()),
                None => None,
            };
            observed.push((member, seen));
        }
        let read = self.read(move |_, room| {
            let mut members = Vec::with_capacity(observed.len());
            for (mut member, seen) in observed {
                if let Some(seen) = seen {
                    let mut kept = Data::new(member.get("runtime"));
                    match seen {
                        Some(seen) => kept.assign(seen.0.value()),
                        None => kept.set("state", "unknown"),
                    }
                    let query = "SELECT output_at FROM chat_sessions WHERE id=$1";
                    let session = param(member.get("session_id"));
                    let heard = one(room.sql, query, &[session])?;
                    let heard = heard.as_ref().and_then(|row| row.text("output_at"));
                    let process = process(&kept, room.now, heard);
                    let generation = process.string("generation");
                    member.put("runtime".into(), process.into_value());
                    add_onboarding(room, &mut member, generation.as_deref())?;
                }
                members.push(member.into_value());
            }
            Ok(JsValue::Array(members))
        });
        told.put("members".into(), read.await?);
        if let Some(progress) = progress {
            told.put("progress".into(), progress);
        }
        Ok(told.into_value())
    }
}

/// Whether the hub had to ask it again to join.
fn add_onboarding(room: &Room<'_, '_>, member: &mut Data, generation: Option<&str>) -> Result<()> {
    if member.string("state").as_deref() != Some("accepted") || member.truthy("session_id") {
        return Ok(());
    }
    let query = "SELECT type FROM chat_team_events WHERE member_id=$1 AND type IN \
                 ('onboarding_retry','onboarding_not_joined') AND \
                 json_extract(payload,'$.generation')=$2 ORDER BY seq DESC LIMIT 1";
    let last = one(
        room.sql,
        query,
        &[param(member.get("id")), generation.into()],
    )?;
    if let Some(last) = last {
        let state = match last.text("type") {
            Some("onboarding_not_joined") => "not_joined",
            _ => "retried",
        };
        member.set("onboarding", state);
    }
    Ok(())
}
