//! What is kept of a stop, and what the agents are told of it.

use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use super::drain::Lease;
use crate::agents::teams::stopping::{Member, Snapshot};
use crate::data::{js, new_id};
use crate::error::Result;
use crate::sql::{exists, flag, one, text, texts};

pub const OVER: [&str; 3] = ["resumed", "postponed", "cancelled"];
/// States in which a member would lose something.
pub const WORKING: [&str; 3] = ["starting", "busy", "waiting_input"];
pub const AUTHORITY: &str = "coordinator_authority_changed";
const EXEMPT: &str = "leader_closed_or_removed";

/// A row of `hub_stops`.
#[derive(Clone)]
pub struct Stop(Row);

impl Stop {
    pub fn text(&self, name: &str) -> Option<&str> {
        self.0.text(name)
    }

    pub fn id(&self) -> &str {
        self.text("id").unwrap_or_default()
    }

    pub fn state(&self) -> &str {
        self.text("state").unwrap_or_default()
    }

    pub fn reason(&self) -> &str {
        self.text("reason").unwrap_or_default()
    }

    /// Otherwise the person leaves.
    pub fn is_update(&self) -> bool {
        self.reason() == "update"
    }

    pub fn is(&self, states: &[&str]) -> bool {
        states.contains(&self.state())
    }

    pub fn is_over(&self) -> bool {
        self.is(&OVER)
    }

    pub fn number(&self, name: &str) -> f64 {
        self.0.number(name).unwrap_or_default()
    }

    pub fn at(&self, name: &str) -> Option<i64> {
        parse_date(self.text(name)?)
    }

    pub fn has_failed(&self, code: &str) -> bool {
        self.text("last_error_code") == Some(code)
    }

    pub fn owner(&self) -> Option<&str> {
        self.text("gate_owner")
    }

    pub fn is_draining(&self) -> bool {
        self.owner() == Some("drain")
    }

    #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
    pub fn lease(&self) -> Option<Lease> {
        Some(Lease {
            id: self.text("drain_lease")?.to_owned(),
            generation: self.0.number("drain_generation")? as u64,
            boot: self.text("drain_boot_id")?.to_owned(),
        })
    }

    pub fn generation(&self) -> Option<f64> {
        self.0.number("drain_generation")
    }
}

pub fn find(sql: &Transaction<'_>, id: &str) -> Result<Option<Stop>> {
    let query = "SELECT * FROM hub_stops WHERE id=$1";
    Ok(one(sql, query, &[id.into()])?.map(Stop))
}

pub fn of_source(sql: &Transaction<'_>, source: &str) -> Result<Option<Stop>> {
    let query = "SELECT * FROM hub_stops WHERE source_id=$1";
    Ok(one(sql, query, &[source.into()])?.map(Stop))
}

/// The one that is not over. There is one at most.
pub fn active(sql: &Transaction<'_>) -> Result<Option<Stop>> {
    let query = "SELECT * FROM hub_stops WHERE state NOT IN ('resumed','postponed','cancelled') \
                 ORDER BY requested_at DESC LIMIT 1";
    Ok(one(sql, query, &[])?.map(Stop))
}

/// An update that was put off, until its time to try again.
pub fn put_off(sql: &Transaction<'_>, now: &str) -> Result<Option<Stop>> {
    let query = "SELECT * FROM hub_stops WHERE state='postponed' AND retry_not_before>=$1 ORDER \
                 BY retry_not_before DESC LIMIT 1";
    Ok(one(sql, query, &[now.into()])?.map(Stop))
}

pub fn event(sql: &Transaction<'_>, stop: &str, kind: &str, payload: Value) -> Result<()> {
    event_of(sql, stop, kind, None, payload)
}

pub fn event_of(
    sql: &Transaction<'_>,
    stop: &str,
    kind: &str,
    actor: Option<&str>,
    payload: Value,
) -> Result<()> {
    let query = "INSERT INTO hub_stop_events(id,stop_id,type,actor_session_id,payload) \
                 VALUES($1,$2,$3,$4,$5)";
    let payload = Param::Json(js(payload));
    let params = [
        new_id().into(),
        stop.into(),
        kind.into(),
        actor.map(str::to_owned).into(),
        payload,
    ];
    sql.query(query, &params)?;
    Ok(())
}

/// Leaves the error where the desktop and the person see it.
pub fn fail(sql: &Transaction<'_>, stop: &str, code: &str, detail: &str) -> Result<()> {
    let query = "UPDATE hub_stops SET last_error_code=$2,last_error_detail=$3,updated_at=now() \
                 WHERE id=$1";
    sql.query(query, &[stop.into(), code.into(), detail.into()])?;
    Ok(())
}

/// By whom and under whom a plan is led: another value asks for another confirmation.
pub fn authority(row: &Row) -> String {
    let part = |name: &str| row.text(name).map_or(JsValue::Null, js);
    let parts = ["plan_id", "created_by", "leader_id", "leader_changed_at"];
    hub_js::stringify(&JsValue::Array(parts.into_iter().map(part).collect()))
}

/// The members of a plan with the process that each one had.
pub fn fingerprint(snapshot: &Snapshot, plan: &str) -> JsValue {
    let of_plan = snapshot.members.iter().filter(|it| it.plan_id == plan);
    let mut members: Vec<_> = of_plan
        .map(|member| (&member.member_id, &member.generation))
        .collect();
    members.sort();
    js(json!(members))
}

pub fn live_plans(snapshot: &Snapshot) -> Vec<String> {
    let mut plans: Vec<String> = Vec::new();
    for member in snapshot.members.iter().filter(|member| member.live) {
        if !plans.contains(&member.plan_id) {
            plans.push(member.plan_id.clone());
        }
    }
    plans
}

pub fn works(member: &Member) -> bool {
    WORKING.contains(&member.state.as_str())
}

fn any_works(snapshot: &Snapshot, plan: &str) -> bool {
    let mut members = snapshot.members.iter();
    members.any(|member| member.plan_id == plan && works(member))
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Cause {
    Requested,
    Grace,
    Resumed,
}

impl Cause {
    fn name(self) -> &'static str {
        match self {
            Self::Requested => "stop_requested",
            Self::Grace => "stop_grace",
            Self::Resumed => "hub_resumed",
        }
    }

    fn event(self) -> &'static str {
        match self {
            Self::Requested => "target_notified",
            Self::Grace => "grace_notified",
            Self::Resumed => "resumed_notified",
        }
    }

    fn says(self, stop: &Stop, required: bool) -> String {
        let id = stop.id();
        let update = stop.is_update();
        match self {
            Self::Resumed => format!(
                "Agent Hub volvió a iniciar después de la parada {id} ({}). Podés relanzar tus \
                 miembros; las menciones pendientes se conservan.",
                stop.reason()
            ),
            Self::Grace => format!(
                "El cierre {id} entró en los 15 minutos finales de gracia. Ordená la parada de \
                 los miembros pendientes; al vencer se hará un cierre forzado ordenado."
            ),
            Self::Requested if required => {
                let what = match update {
                    true => "reiniciarse para una actualización",
                    false => "cerrarse",
                };
                format!(
                    "Agent Hub necesita {what}. Pedí a cada agente que llegue a un punto seguro, \
                     reporte y pare; podés usar memory_team_control action=interrupt o \
                     action=stop para reducir trabajo. Después confirmá con \
                     memory_hub_stop_confirm(session_key, stop_id={id}). MCP seguirá disponible \
                     hasta que todos estén parados."
                )
            }
            Self::Requested => {
                let what = match update {
                    true => "un reinicio por actualización",
                    false => "un cierre",
                };
                format!(
                    "Agent Hub prepara {what}. Esta sesión TUI recibe el aviso pero no bloquea \
                     ni necesita confirmar."
                )
            }
        }
    }
}

/// The ones who have to know of a stop, with the channel of each.
const TARGETS: &str = "SELECT target.*,s.channel_id FROM hub_stop_targets target JOIN \
                       chat_sessions s ON s.id=target.session_id WHERE ";

pub fn targets(sql: &Transaction<'_>, of: &str, id: &str) -> Result<Vec<Row>> {
    Ok(sql.query(&format!("{TARGETS}{of}"), &[id.into()])?)
}

/// Leaves a private notice for one of the targets. `state` is the one it tells.
pub fn notice(
    sql: &Transaction<'_>,
    stop: &Stop,
    target: &Row,
    cause: Cause,
    state: &str,
    again: Option<String>,
) -> Result<()> {
    let id = stop.id();
    let (channel, own) = (text(target, "channel_id"), text(target, "id"));
    let key = again.unwrap_or_else(|| own.clone());
    let session = text(target, "session_id");
    let name = cause.name();
    let sender = format!("hub-stop:{id}:{name}:{channel}:{key}");
    sql.query(
        "INSERT OR IGNORE INTO \
         chat_sessions(id,agent_id,key_hash,label,cli_kind,channel_id,state,event_at,closed_at) \
         VALUES($1,'agenthub-system',$1,'Agent Hub','hub',$2,'offline',now(),now())",
        &[sender.as_str().into(), channel.as_str().into()],
    )?;
    let plan = target.text("plan_id").map(str::to_owned);
    let query = "SELECT root_thread_id FROM chat_team_plans WHERE id=$1";
    let thread = match &plan {
        Some(plan) => one(sql, query, &[plan.as_str().into()])?,
        None => None,
    };
    let thread = thread.and_then(|plan| plan.text("root_thread_id").map(str::to_owned));
    let required = flag(target, "required");
    let payload = json!({
        "stop_id": id,
        "reason": stop.reason(),
        "state": state,
        "deadline_at": stop.text("deadline_at"),
        "force_at": stop.text("force_at"),
        "required": required,
    });
    let left = exists(
        sql,
        "INSERT OR IGNORE INTO \
         chat_status_notices(id,session_id,turn_id,cause,channel_id,team_id,recipient_id,\
         work_thread_id,text,payload) VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10) RETURNING id",
        &[
            new_id().into(),
            sender.into(),
            format!("{name}:{id}:{session}:{key}").into(),
            name.into(),
            channel.into(),
            plan.clone().into(),
            session.as_str().into(),
            thread.into(),
            cause.says(stop, required).into(),
            Param::Json(js(payload)),
        ],
    )?;
    if !left {
        return Ok(());
    }
    if cause == Cause::Requested {
        let query = "UPDATE hub_stop_targets SET notified_at=now() WHERE id=$1";
        sql.query(query, &[own.as_str().into()])?;
    }
    let told = json!({
        "target_id": own,
        "session_id": session,
        "plan_id": plan,
        "required": required,
    });
    event(sql, id, cause.event(), told)
}

/// The plans of `ids` that are in course, with who leads them.
fn plans(sql: &Transaction<'_>, ids: &[String]) -> Result<Vec<Row>> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    let places: Vec<String> = (1..=ids.len()).map(|place| format!("${place}")).collect();
    let query = format!(
        "SELECT p.id AS plan_id,p.created_by,c.id AS channel_id,c.leader_id,c.leader_changed_at,\
         c.closed_at AS channel_closed,leader.closed_at AS leader_closed,leader.removed_at AS \
         leader_removed FROM chat_team_plans p JOIN chat_channels c ON c.id=p.master_channel_id \
         JOIN chat_sessions leader ON leader.id=p.created_by WHERE p.id IN ({}) AND p.state IN \
         ('launching','launched','partial','uncertain','active')",
        places.join(",")
    );
    let ids: Vec<Param> = ids.iter().map(|id| id.as_str().into()).collect();
    Ok(sql.query(&query, &ids)?)
}

pub fn left(row: &Row, closed: &str, removed: &str) -> bool {
    row.text(closed).is_some() || row.text(removed).is_some()
}

/// A coordinator that has to answer for a plan, or that is excused.
struct Coordinator {
    target: String,
    required: bool,
}

/// `None` when whoever leads the plan is not who made it.
fn coordinator(
    sql: &Transaction<'_>,
    stop: &str,
    snapshot: &Snapshot,
    plan: &Row,
    detail: &str,
) -> Result<Option<Coordinator>> {
    let id = text(plan, "plan_id");
    let changed = plan.text("leader_id") != plan.text("created_by");
    if plan.text("channel_closed").is_some() || changed {
        fail(sql, stop, AUTHORITY, detail)?;
        let payload = json!({ "error_code": AUTHORITY, "plan_id": id });
        event(sql, stop, "blocked", payload)?;
        return Ok(None);
    }
    let gone = left(plan, "leader_closed", "leader_removed");
    let required = !gone || any_works(snapshot, &id);
    let target = new_id();
    sql.query(
        "INSERT OR IGNORE INTO \
         hub_stop_targets(id,stop_id,plan_id,session_id,target_kind,required,authority_generation,\
         exemption_reason) VALUES($1,$2,$3,$4,'coordinator',$5,$6,$7)",
        &[
            target.as_str().into(),
            stop.into(),
            id.into(),
            text(plan, "created_by").into(),
            i32::from(required).into(),
            authority(plan).into(),
            (!required).then(|| EXEMPT.to_owned()).into(),
        ],
    )?;
    Ok(Some(Coordinator { target, required }))
}

fn excuse(sql: &Transaction<'_>, stop: &str, plan: &Row) -> Result<()> {
    let payload = json!({
        "plan_id": plan.text("plan_id"),
        "session_id": plan.text("created_by"),
        "reason": EXEMPT,
    });
    event(sql, stop, "coordinator_exempt", payload)
}

pub fn pending(sql: &Transaction<'_>, stop: &str) -> Result<f64> {
    let query = "SELECT count(*) AS n FROM hub_stop_targets WHERE stop_id=$1 AND required=1 AND \
                 confirmed_at IS NULL AND invalidated_at IS NULL";
    let counted = one(sql, query, &[stop.into()])?;
    Ok(crate::sql::count(counted.as_ref(), "n"))
}

/// Tells the coordinators of the teams that are alive, and the sessions of the person.
pub fn announce(sql: &Transaction<'_>, stop: &Stop, snapshot: &Snapshot) -> Result<()> {
    let id = stop.id();
    sql.query(
        "UPDATE hub_stops SET state='notifying',updated_at=now() WHERE id=$1 AND state IN \
         ('requested','notifying')",
        &[id.into()],
    )?;
    let plans = plans(sql, &live_plans(snapshot))?;
    let detail = "Un plan activo no conserva a su coordinador original.";
    for plan in &plans {
        let coordinator = coordinator(sql, id, snapshot, plan, detail)?;
        if coordinator.is_some_and(|coordinator| !coordinator.required) {
            excuse(sql, id, plan)?;
        }
    }
    let query = "SELECT session_id FROM hub_stop_targets WHERE stop_id=$1 AND \
                 target_kind='coordinator'";
    let coordinators = texts(&sql.query(query, &[id.into()])?, "session_id");
    let terminals = sql.query(
        "SELECT s.id,s.channel_id FROM chat_sessions s WHERE s.cli_kind IN \
         ('claude_code','codex_cli') AND s.closed_at IS NULL AND s.removed_at IS NULL AND \
         s.capability<>'hub_fleet' AND NOT EXISTS(SELECT 1 FROM chat_team_members m WHERE \
         m.session_id=s.id)",
        &[],
    )?;
    for terminal in &terminals {
        let session = text(terminal, "id");
        if coordinators.contains(&session) {
            continue;
        }
        let place = js(json!([session, terminal.text("channel_id")]));
        sql.query(
            "INSERT OR IGNORE INTO \
             hub_stop_targets(id,stop_id,plan_id,session_id,target_kind,required,\
             authority_generation) VALUES($1,$2,NULL,$3,'informative_tui',0,$4)",
            &[
                new_id().into(),
                id.into(),
                session.into(),
                hub_js::stringify(&place).into(),
            ],
        )?;
    }
    let next = match pending(sql, id)? > 0.0 {
        true => "waiting_confirmations",
        false => "waiting_members",
    };
    for target in &targets(sql, "target.stop_id=$1 AND target.notified_at IS NULL", id)? {
        notice(sql, stop, target, Cause::Requested, next, None)?;
    }
    sql.query(
        "UPDATE hub_stops SET state=$2,updated_at=now() WHERE id=$1 AND state IN \
         ('requested','notifying')",
        &[id.into(), next.into()],
    )?;
    let present = plans
        .iter()
        .filter(|plan| !left(plan, "leader_closed", "leader_removed"));
    let payload = json!({
        "required": present.count(),
        "informative": terminals.len(),
        "next": next,
    });
    event(sql, id, "notified", payload)
}

/// The launches that were admitted before the door closed, and the members that a coordinator had
/// not seen when it confirmed. Tells how many have to confirm because of them.
pub fn find_late(sql: &Transaction<'_>, stop: &Stop, snapshot: &Snapshot) -> Result<usize> {
    let id = stop.id();
    let live = live_plans(snapshot);
    if live.is_empty() {
        return Ok(0);
    }
    let query = "SELECT plan_id FROM hub_stop_targets WHERE stop_id=$1 AND plan_id IS NOT NULL";
    let known = texts(&sql.query(query, &[id.into()])?, "plan_id");
    let missing: Vec<String> = live
        .into_iter()
        .filter(|plan| !known.contains(plan))
        .collect();
    let mut required = 0;
    let of = "target.stop_id=$1 AND target.required=1 AND target.confirmed_at IS NOT NULL AND \
              target.invalidated_at IS NULL";
    for target in &targets(sql, of, id)? {
        let plan = text(target, "plan_id");
        let confirmed = target.json("confirmed_members")?.unwrap_or(&JsValue::Null);
        if *confirmed == fingerprint(snapshot, &plan) {
            continue;
        }
        sql.query(
            "UPDATE hub_stop_targets SET \
             confirmed_at=NULL,confirmed_members=NULL,notified_at=now() WHERE id=$1",
            &[text(target, "id").into()],
        )?;
        let next = "waiting_confirmations";
        notice(sql, stop, target, Cause::Requested, next, Some(new_id()))?;
        let payload = json!({ "plan_id": plan, "reason": "member_set_changed" });
        event(sql, id, "confirmation_invalidated", payload)?;
        required += 1;
    }
    let detail = "Un plan descubierto durante el cierre no conserva a su coordinador original.";
    for plan in &plans(sql, &missing)? {
        let Some(found) = coordinator(sql, id, snapshot, plan, detail)? else {
            continue;
        };
        let next = match found.required {
            true => "waiting_confirmations",
            false => "waiting_members",
        };
        for target in &targets(sql, "target.id=$1", &found.target)? {
            notice(sql, stop, target, Cause::Requested, next, None)?;
        }
        match found.required {
            true => required += 1,
            false => excuse(sql, id, plan)?,
        }
    }
    if required > 0 {
        let query = "UPDATE hub_stops SET state='waiting_confirmations',updated_at=now() WHERE \
                     id=$1";
        sql.query(query, &[id.into()])?;
        let payload = json!({ "plans": missing, "required": required });
        event(sql, id, "late_targets_discovered", payload)?;
    }
    Ok(required)
}

/// What changed of a coordinator since it was told.
pub struct Change {
    pub event: &'static str,
    pub plan: String,
    pub session: Option<String>,
    pub why: &'static str,
}

/// Puts the coordinators at the day: who left is excused, and a plan that ended no longer counts.
pub fn reconcile(sql: &Transaction<'_>, stop: &str, snapshot: &Snapshot) -> Result<Vec<Change>> {
    let found = sql.query(
        "SELECT target.*,p.state AS plan_state,p.created_by,c.leader_id,c.leader_changed_at,\
         c.closed_at AS channel_closed,s.closed_at AS leader_closed,s.removed_at AS \
         leader_removed FROM hub_stop_targets target JOIN chat_team_plans p ON \
         p.id=target.plan_id JOIN chat_channels c ON c.id=p.master_channel_id JOIN chat_sessions \
         s ON s.id=target.session_id WHERE target.stop_id=$1 AND \
         target.target_kind='coordinator' AND target.invalidated_at IS NULL",
        &[stop.into()],
    )?;
    let mut changes = Vec::new();
    for target in &found {
        let [id, plan, session] = ["id", "plan_id", "session_id"].map(|name| text(target, name));
        let gone = left(target, "leader_closed", "leader_removed");
        let ended = ["paused", "cancelled", "completed"];
        let ended = ended.contains(&target.text("plan_state").unwrap_or_default());
        let own = |name: &str| target.text(name) == Some(session.as_str());
        let same = own("created_by")
            && own("leader_id")
            && target.text("authority_generation") == Some(&authority(target));
        let change = if gone && !any_works(snapshot, &plan) {
            sql.query(
                "UPDATE hub_stop_targets SET \
                 required=0,invalidated_at=now(),exemption_reason=$2 WHERE id=$1",
                &[id.into(), EXEMPT.into()],
            )?;
            excuse_target(sql, stop, &plan, &session)?;
            Change {
                event: "coordinator_exempt",
                plan,
                session: Some(session),
                why: EXEMPT,
            }
        } else if target.text("channel_closed").is_some() || ended {
            let why = "plan_inactive";
            let query = "UPDATE hub_stop_targets SET invalidated_at=now(),exemption_reason=$2 \
                         WHERE id=$1";
            sql.query(query, &[id.as_str().into(), why.into()])?;
            let payload = json!({ "target_id": id, "plan_id": plan, "reason": why });
            event(sql, stop, "target_invalidated", payload)?;
            Change {
                event: "target_invalidated",
                plan,
                session: Some(session),
                why,
            }
        } else if !same {
            let detail = "Cambió el coordinador de un plan durante la parada.";
            fail(sql, stop, AUTHORITY, detail)?;
            let payload = json!({ "error_code": AUTHORITY, "plan_id": plan });
            event(sql, stop, "blocked", payload)?;
            Change {
                event: "blocked",
                plan,
                session: None,
                why: AUTHORITY,
            }
        } else {
            continue;
        };
        changes.push(change);
    }
    Ok(changes)
}

fn excuse_target(sql: &Transaction<'_>, stop: &str, plan: &str, session: &str) -> Result<()> {
    let payload = json!({ "plan_id": plan, "session_id": session, "reason": EXEMPT });
    event(sql, stop, "coordinator_exempt", payload)
}

/// The coordinators in the middle of a turn: a stop would cut it.
pub fn in_turn(sql: &Transaction<'_>, stop: &str) -> Result<Vec<String>> {
    let query = "SELECT DISTINCT target.session_id FROM hub_stop_targets target WHERE \
                 target.stop_id=$1 AND target.target_kind='coordinator' AND target.invalidated_at \
                 IS NULL AND EXISTS(SELECT 1 FROM chat_turn_state turn WHERE \
                 turn.session_id=target.session_id AND turn.terminal_at IS NULL UNION ALL SELECT \
                 1 FROM chat_turns turn2 WHERE turn2.session_id=target.session_id AND \
                 turn2.terminal_at IS NULL)";
    Ok(texts(&sql.query(query, &[stop.into()])?, "session_id"))
}
