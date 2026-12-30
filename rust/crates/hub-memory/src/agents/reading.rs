//! What a session may read of the channels: its project, those where it takes part, and what its
//! leader lent it, for a while, of another project.

use std::sync::LazyLock;

use hub_contracts::ContractError;
use hub_contracts::error::check;
use hub_contracts::memory::id;
use hub_contracts::schema::{Schema, one_of, string};
use hub_js::{JsValue, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::Value;

use super::access::{
    Decision, Kind, Page, channel_project, inter_hub_channels, iso, membership, team_channels,
};
use super::keyed;
use crate::data::{head, js, new_id, object};
use crate::error::Result;
use crate::presence::{ACTIVE_PLANS, session_project};
use crate::sql::{count, exists, flag, one, text, texts};

/// The longest that a permission lasts, even while the agent goes on.
const LONGEST_MS: i64 = 8 * 60 * 60 * 1000;
/// It ends when the hub did not renew the session for this long.
pub const GRACE_MS: i64 = 5 * 60 * 1000;
/// Nobody decides on an old request days later.
const PENDING_MS: i64 = 24 * 60 * 60 * 1000;
const DECISION: u32 = 1000;
/// Telling an interest only informs the leader: it must not flood its notices.
const INTEREST_WINDOW_MS: i64 = 10 * 60_000;
const INTERESTS_PER_CHANNEL: f64 = 3.0;
const INTERESTS_PER_SESSION: f64 = 20.0;

pub static INTEREST: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("channel_id", id()),
        ("reason", string().trim().min(1).max(500)),
    ])
});
pub static REQUEST: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("project_id", id()),
        ("reason", string().trim().min(1).max(1000)),
    ])
});
pub static DECIDE: LazyLock<Schema> = LazyLock::new(|| {
    let text = || string().trim().min(1).max(DECISION).optional();
    fn quoted(input: &Value) -> Result<bool, &'static str> {
        Ok(input["decision"] != "grant" || input["person_instruction"].is_string())
    }
    keyed(vec![
        ("request_id", id()),
        ("decision", one_of(&["grant", "reject"])),
        ("person_instruction", text()),
        ("reason", text()),
    ])
    .refine_at(
        "person_instruction",
        quoted,
        "grant requires person_instruction",
    )
});
pub static REVOKE: LazyLock<Schema> = LazyLock::new(|| {
    keyed(vec![
        ("grant_id", id()),
        ("reason", string().trim().min(1).max(DECISION)),
    ])
});

/// Any work finished after the permission ends it: to begin another does not keep it.
const WORK_DONE: &str = "EXISTS(SELECT 1 FROM chat_work_state w WHERE w.session_id=g.session_id \
                         AND w.status='completed' AND w.updated_at>g.granted_at)";

/// A permission counts only while all of this holds, even before the sweep ends it.
fn valid(cutoff: &str, now: &str) -> String {
    format!(
        "g.revoked_at IS NULL AND g.expires_at>{now} AND s.closed_at IS NULL AND s.removed_at IS \
         NULL AND s.lease_until IS NOT NULL AND s.lease_until>{cutoff} AND NOT {WORK_DONE}"
    )
}

fn cutoff(now: i64) -> String {
    iso(now.saturating_sub(GRACE_MS))
}

/// What a session may read. The person, who has no session, reads everything.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Readable {
    pub projects: Vec<String>,
    pub channels: Vec<String>,
}

fn add(items: &mut Vec<String>, more: impl IntoIterator<Item = String>) {
    for item in more {
        if !items.contains(&item) {
            items.push(item);
        }
    }
}

impl Readable {
    pub fn of(sql: &Transaction<'_>, session: &str, now: i64) -> Result<Self> {
        let mut found = Self::default();
        add(&mut found.projects, session_project(sql, session)?);
        let query = format!(
            "SELECT DISTINCT g.project_id FROM chat_read_grants g JOIN chat_sessions s ON \
             s.id=g.session_id WHERE g.session_id=$1 AND {}",
            valid("$2", "now()")
        );
        let lent = sql.query(&query, &[session.into(), cutoff(now).into()])?;
        add(&mut found.projects, texts(&lent, "project_id"));
        let query = "SELECT channel_id FROM chat_sessions WHERE id=$1";
        let own = sql.query(query, &[session.into()])?;
        add(&mut found.channels, texts(&own, "channel_id"));
        let query = "SELECT id FROM chat_channels WHERE leader_id=$1";
        let led = sql.query(query, &[session.into()])?;
        add(&mut found.channels, texts(&led, "id"));
        add(&mut found.channels, team_channels(sql, session)?);
        add(&mut found.channels, inter_hub_channels(sql, session)?);
        Ok(found)
    }

    pub fn has(&self, sql: &Transaction<'_>, channel: &str) -> Result<bool> {
        if self.channels.iter().any(|own| own == channel) {
            return Ok(true);
        }
        let project = channel_project(sql, channel)?;
        Ok(project.is_some_and(|project| self.projects.contains(&project)))
    }
}

pub const DENIED: &str = "No tenés acceso de lectura a este canal: es de otro proyecto. Pedí \
                          acceso con memory_chat_read_request; tu líder se lo consulta a la \
                          persona en su CLI y registra la decisión.";

struct Leader {
    id: String,
    team: Option<String>,
}

fn session(sql: &Transaction<'_>, id: &str) -> Result<Option<Row>> {
    one(sql, "SELECT * FROM chat_sessions WHERE id=$1", &[id.into()])
}

/// Who decides for a session: the coordinator of its team, or else the leader of its channel.
fn leader_of(sql: &Transaction<'_>, who: &Row) -> Result<Option<Leader>> {
    let query = format!(
        "SELECT p.id,p.created_by FROM chat_team_members m JOIN chat_team_plans p ON p.id=m.team_id \
         JOIN chat_channels master ON master.id=p.master_channel_id WHERE m.session_id=$1 AND \
         m.channel_id=$2 AND m.state='joined' AND p.state IN ({ACTIVE_PLANS}) AND \
         master.leader_id=p.created_by ORDER BY p.created_at DESC LIMIT 1"
    );
    let channel = who.text("channel_id");
    let team = one(sql, &query, &[who.text("id").into(), channel.into()])?;
    let leader = match team.as_ref().and_then(|team| team.text("created_by")) {
        Some(coordinator) => Some(coordinator.to_owned()),
        None => {
            let query = "SELECT leader_id FROM chat_channels WHERE id=$1";
            let row = one(sql, query, &[channel.into()])?;
            row.and_then(|row| row.text("leader_id").map(str::to_owned))
        }
    };
    let Some(leader) = leader else {
        return Ok(None);
    };
    let known = session(sql, &leader)?;
    let known = known.filter(|leader| leader.text("removed_at").is_none());
    Ok(known.map(|_| Leader {
        id: leader,
        team: team.map(|team| text(&team, "id")),
    }))
}

struct Notice<'a> {
    from: &'a Row,
    to: &'a str,
    cause: &'a str,
    turn: String,
    team: Option<&'a str>,
    text: String,
}

/// Leaves a private notice of the hub. There is one pending notice for each pair of sessions: a
/// newer one takes the place of one that only informs, never of a request.
fn notify(sql: &Transaction<'_>, notice: Notice<'_>) -> Result<bool> {
    let from = text(notice.from, "id");
    let insert = || {
        exists(
            sql,
            "INSERT OR IGNORE INTO chat_status_notices(id,session_id,turn_id,cause,channel_id,\
             team_id,recipient_id,text) VALUES($1,$2,$3,$4,$5,$6,$7,$8) RETURNING id",
            &[
                new_id().into(),
                from.as_str().into(),
                notice.turn.as_str().into(),
                notice.cause.into(),
                notice.from.text("channel_id").into(),
                notice.team.into(),
                notice.to.into(),
                head(&notice.text, 4000).to_string_lossy().into(),
            ],
        )
    };
    if insert()? {
        return Ok(true);
    }
    let replaced = exists(
        sql,
        "UPDATE chat_status_notices SET cancelled_at=now(),error='Reemplazado por un aviso de \
         lectura más reciente' WHERE session_id=$1 AND recipient_id=$2 AND handled_at IS NULL AND \
         cancelled_at IS NULL AND cause IN ('read_interest','read_decision') RETURNING id",
        &[from.as_str().into(), notice.to.into()],
    )?;
    Ok(replaced && insert()?)
}

/// Whether a notice about reading is still for who has it: a request, only while it waits for
/// that leader.
pub fn notice_stands(sql: &Transaction<'_>, notice: &Row) -> Result<bool> {
    let to = notice.text("recipient_id");
    let query = "SELECT 1 FROM chat_sessions WHERE id=$1 AND closed_at IS NULL AND removed_at IS \
                 NULL";
    if !exists(sql, query, &[to.into()])? {
        return Ok(false);
    }
    if notice.text("cause") != Some("read_request") {
        return Ok(true);
    }
    let turn = text(notice, "turn_id");
    let request = turn.strip_prefix("read_request:").unwrap_or_default();
    let query = "SELECT state FROM chat_read_requests WHERE id=$1";
    let request = one(sql, query, &[request.into()])?;
    if request.is_none_or(|request| request.text("state") != Some("pending_leader")) {
        return Ok(false);
    }
    let Some(from) = session(sql, &text(notice, "session_id"))? else {
        return Ok(false);
    };
    Ok(leader_of(sql, &from)?.is_some_and(|leader| Some(leader.id.as_str()) == to))
}

fn field<'a>(input: &'a Value, key: &str) -> &'a str {
    input[key].as_str().unwrap_or_default()
}

fn optional(value: Option<&str>) -> JsValue {
    value.map_or(JsValue::Null, js)
}

/// Tells the leader that a session follows another channel of its project.
pub fn interest(sql: &Transaction<'_>, who: &Row, input: &Value, now: i64) -> Result<JsValue> {
    let (id, reason) = (text(who, "id"), field(input, "reason"));
    let query = "SELECT id,name,deleted_at,kind,activated_at FROM chat_channels WHERE id=$1";
    let channel = one(sql, query, &[field(input, "channel_id").into()])?;
    let channel = channel.filter(|channel| {
        let private =
            channel.text("kind") == Some("virtual") && channel.text("activated_at").is_none();
        channel.text("deleted_at").is_none() && !private
    });
    let channel = channel.ok_or_else(|| ContractError::new(404, "Canal inexistente."))?;
    let (channel, name) = (text(&channel, "id"), text(&channel, "name"));
    let project = channel_project(sql, &channel)?;
    let own = session_project(sql, &id)?;
    let message = "Ese canal no es de tu proyecto. Para leer otro proyecto usá \
                   memory_chat_read_request.";
    check(own.is_some() && project == own, message, 403)?;
    let sent = one(
        sql,
        "SELECT count(*) AS total,COALESCE(SUM(CASE WHEN channel_id=$2 THEN 1 ELSE 0 END),0) AS \
         channel FROM chat_authority_events WHERE kind='read_interest' AND actor_session_id=$1 AND \
         created_at>$3",
        &[
            id.as_str().into(),
            channel.as_str().into(),
            iso(now.saturating_sub(INTEREST_WINDOW_MS)).into(),
        ],
    )?;
    let sent = |name| count(sent.as_ref(), name);
    let message = "Ya avisaste a tu líder de este interés hace poco; esperá su respuesta antes de \
                   repetirlo.";
    let few = sent("channel") < INTERESTS_PER_CHANNEL && sent("total") < INTERESTS_PER_SESSION;
    check(few, message, 429)?;
    let membership = membership(sql, &id, &channel)?;
    let leader = leader_of(sql, who)?;
    let audit = Decision {
        channel: Some(&channel),
        project: project.as_deref(),
        session: Some(&id),
        target: leader.as_ref().map(|leader| leader.id.as_str()),
        evidence: object([
            ("membership", optional(membership.map(|kind| kind.as_str()))),
            ("requester_channel_id", optional(who.text("channel_id"))),
        ]),
        ..Decision::new(Kind::ReadInterest, reason)
    };
    let audit = audit.record(sql)?;
    let to = leader
        .as_ref()
        .filter(|leader| leader.id != id && membership.is_none());
    let notified = match to {
        Some(leader) => {
            let label = text(who, "label");
            let text = format!(
                "{label} wants to follow channel «{name}» ({channel}) of your project. Reason: \
                 {reason}\nIt can already read it but cannot write there. Decide whether to \
                 involve it; no action is required. Mark this notice handled with memory_chat_ack."
            );
            let notice = Notice {
                from: who,
                to: &leader.id,
                cause: "read_interest",
                turn: format!("read_interest:{audit}"),
                team: leader.team.as_deref(),
                text,
            };
            notify(sql, notice)?
        }
        None => false,
    };
    Ok(object([
        ("channel_id", js(channel)),
        ("readable", js(true)),
        ("writable", js(membership.is_some())),
        (
            "leader_id",
            optional(leader.as_ref().map(|leader| leader.id.as_str())),
        ),
        ("notified", js(notified)),
        ("audit_id", js(audit)),
    ]))
}

/// Asks to read the channels of another project.
pub fn request(sql: &Transaction<'_>, who: &Row, input: &Value, now: i64) -> Result<JsValue> {
    let (id, reason) = (text(who, "id"), field(input, "reason"));
    let query = "SELECT id,title FROM entities WHERE id=$1 AND kind='project'";
    let target = one(sql, query, &[field(input, "project_id").into()])?;
    let target = target.ok_or_else(|| ContractError::new(404, "Proyecto inexistente."))?;
    let (target, title) = (text(&target, "id"), text(&target, "title"));
    let own = session_project(sql, &id)?;
    let message = "Ya podés leer los canales de tu propio proyecto; para avisar a tu líder usá \
                   memory_chat_read_interest.";
    check(own.as_deref() != Some(&target), message, 409)?;
    let pair = || -> [Param; 2] { [id.as_str().into(), target.as_str().into()] };
    let query = format!(
        "SELECT g.id,g.expires_at FROM chat_read_grants g JOIN chat_sessions s ON \
         s.id=g.session_id WHERE g.session_id=$1 AND g.project_id=$2 AND {}",
        valid("$3", "now()")
    );
    let [asker, wanted] = pair();
    if let Some(lent) = one(sql, &query, &[asker, wanted, cutoff(now).into()])? {
        return Ok(object([
            ("state", js("granted")),
            ("grant_id", js(text(&lent, "id"))),
            ("expires_at", js(text(&lent, "expires_at"))),
            ("project_id", js(target)),
        ]));
    }
    let query = "SELECT * FROM chat_read_requests WHERE requester_session_id=$1 AND \
                 target_project_id=$2 AND state IN ('pending_leader','pending_person')";
    if let Some(open) = one(sql, query, &pair())? {
        return Ok(object([
            ("request_id", js(text(&open, "id"))),
            ("state", js(text(&open, "state"))),
            ("project_id", js(target)),
            ("notified", js(false)),
        ]));
    }
    let nobody = "Tu canal no tiene un líder reconocido que pueda decidir el pedido.";
    let leader = leader_of(sql, who)?.ok_or_else(|| ContractError::new(409, nobody))?;
    let request = new_id();
    sql.query(
        "INSERT INTO chat_read_requests(id,requester_session_id,requester_channel_id,\
         requester_project_id,target_project_id,leader_session_id,team_id,reason,state) \
         VALUES($1,$2,$3,$4,$5,$6,$7,$8,'pending_leader')",
        &[
            request.as_str().into(),
            id.as_str().into(),
            who.text("channel_id").into(),
            own.clone().into(),
            target.as_str().into(),
            leader.id.as_str().into(),
            leader.team.clone().into(),
            reason.into(),
        ],
    )?;
    Decision {
        channel: who.text("channel_id"),
        project: Some(&target),
        session: Some(&id),
        target: Some(&leader.id),
        evidence: object([
            ("request_id", js(request.as_str())),
            ("requester_project_id", optional(own.as_deref())),
        ]),
        ..Decision::new(Kind::ReadRequest, reason)
    }
    .record(sql)?;
    let itself = leader.id == id;
    let notified = !itself && {
        let label = text(who, "label");
        let text = format!(
            "{label} asks to read the channels of project «{title}». Reason: {reason}\nIf the task \
             needs it, ask the person in your CLI and record the answer with \
             memory_chat_read_decide request_id={request} (decision grant or reject, \
             person_instruction quoting the person). Otherwise reject it with the reason."
        );
        let notice = Notice {
            from: who,
            to: &leader.id,
            cause: "read_request",
            turn: format!("read_request:{request}"),
            team: leader.team.as_deref(),
            text,
        };
        notify(sql, notice)?
    };
    let mut answer = vec![
        ("request_id".into(), js(request)),
        ("state".into(), js("pending_leader")),
        ("project_id".into(), js(target)),
        ("leader_id".into(), js(leader.id)),
        ("notified".into(), js(notified)),
    ];
    if !notified && !itself {
        let next = "El Hub no pudo dejarle un aviso nuevo a tu líder (ya tiene otro pendiente \
                    tuyo). Mencionalo en tu hilo de trabajo con este request_id.";
        answer.push(("next_action".into(), js(next)));
    }
    Ok(JsValue::Object(answer))
}

/// The session that asked, when `who` is the leader that the hub finds for it now.
fn led_by(sql: &Transaction<'_>, who: &str, asker: &str, message: &str) -> Result<Row> {
    let asker = session(sql, asker)?;
    let missing = "La sesión que pidió acceso no existe.";
    let asker = asker.ok_or_else(|| ContractError::new(404, missing))?;
    let leader = leader_of(sql, &asker)?;
    check(leader.is_some_and(|leader| leader.id == who), message, 403)?;
    Ok(asker)
}

fn is_there(session: &Row) -> bool {
    session.text("closed_at").is_none() && session.text("removed_at").is_none()
}

/// What the leader tells to the session that asked.
fn tell(sql: &Transaction<'_>, to: &Row, turn: String, text: String) -> Result<bool> {
    let id = crate::sql::text(to, "id");
    let notice = Notice {
        from: to,
        to: &id,
        cause: "read_decision",
        turn,
        team: None,
        text,
    };
    notify(sql, notice)
}

/// Keeps what the leader decided. The person decides in the CLI of the leader, whose word is what
/// the audit has.
pub fn decide(sql: &Transaction<'_>, who: &Row, input: &Value, now: i64) -> Result<JsValue> {
    let id = text(who, "id");
    let request = one(
        sql,
        "SELECT r.*,dst.title AS target_title FROM chat_read_requests r JOIN entities dst ON \
         dst.id=r.target_project_id WHERE r.id=$1",
        &[field(input, "request_id").into()],
    )?;
    let request = request.ok_or_else(|| ContractError::new(404, "Pedido inexistente."))?;
    let resolved = "El pedido ya fue resuelto.";
    let pending = request.text("state") == Some("pending_leader");
    check(pending, resolved, 409)?;
    let message = "Sólo el líder actual del canal o equipo de quien pidió puede decidir este \
                   pedido.";
    let asker = led_by(sql, &id, &text(&request, "requester_session_id"), message)?;
    let asked = text(&asker, "id");
    // A member of a team leads its own channel, but no person sits at its CLI.
    if asked == id {
        let query = "SELECT 1 FROM chat_team_members WHERE session_id=$1 LIMIT 1";
        let member = who.text("capability") == Some("hub_fleet")
            || exists(sql, query, &[id.as_str().into()])?;
        let message = "Un miembro de equipo no decide su propio pedido de lectura: lo decide su \
                       coordinador.";
        check(!member, message, 403)?;
    }
    let (request_id, title) = (text(&request, "id"), text(&request, "target_title"));
    let project = text(&request, "target_project_id");
    let instruction = input["person_instruction"].as_str();
    sql.query(
        "UPDATE chat_status_notices SET handled_at=COALESCE(handled_at,now()) WHERE turn_id=$1 AND \
         recipient_id=$2",
        &[
            format!("read_request:{request_id}").into(),
            id.as_str().into(),
        ],
    )?;
    let decision = |kind, reason| Decision {
        channel: request.text("requester_channel_id"),
        project: Some(&project),
        session: Some(&id),
        target: Some(&asked),
        ..Decision::new(kind, reason)
    };
    let source = || js("coordinator_declaration");
    if input["decision"] == "reject" {
        let reason = input["reason"].as_str();
        let done = exists(
            sql,
            "UPDATE chat_read_requests SET state='rejected',decided_at=now(),decided_by_session=$2,\
             person_instruction=$3,decision_note=$4 WHERE id=$1 AND state='pending_leader' \
             RETURNING id",
            &[
                request_id.as_str().into(),
                id.as_str().into(),
                instruction.into(),
                reason.into(),
            ],
        )?;
        check(done, resolved, 409)?;
        let why = reason.or(instruction).unwrap_or("Rechazado por el líder");
        Decision {
            evidence: object([
                ("request_id", js(request_id.as_str())),
                ("approval_source", source()),
                ("person_instruction", optional(instruction)),
            ]),
            ..decision(Kind::ReadRejected, why)
        }
        .record(sql)?;
        if is_there(&asker) {
            let why = reason.filter(|reason| !reason.is_empty());
            let why = why
                .map(|reason| format!(" Reason: {reason}"))
                .unwrap_or_default();
            let text = format!(
                "Your leader declined your request to read the channels of project «{title}».{why}"
            );
            tell(sql, &asker, format!("read_decision:{request_id}"), text)?;
        }
        return Ok(object([
            ("request_id", js(request_id)),
            ("state", js("rejected")),
        ]));
    }
    let gone = "La sesión que pidió acceso ya no está activa; el pedido no puede otorgarse.";
    check(is_there(&asker), gone, 409)?;
    let done = exists(
        sql,
        "UPDATE chat_read_requests SET state='granted',decided_at=now(),decided_by_session=$2,\
         person_instruction=$3 WHERE id=$1 AND state='pending_leader' RETURNING id",
        &[
            request_id.as_str().into(),
            id.as_str().into(),
            instruction.into(),
        ],
    )?;
    check(done, resolved, 409)?;
    let (lent, expires) = (new_id(), iso(now.saturating_add(LONGEST_MS)));
    sql.query(
        "INSERT INTO chat_read_grants(id,request_id,session_id,project_id,granted_by_session,\
         granted_at,expires_at) VALUES($1,$2,$3,$4,$5,$6,$7)",
        &[
            lent.as_str().into(),
            request_id.as_str().into(),
            asked.as_str().into(),
            project.as_str().into(),
            id.as_str().into(),
            iso(now).into(),
            expires.as_str().into(),
        ],
    )?;
    Decision {
        evidence: object([
            ("request_id", js(request_id.as_str())),
            ("grant_id", js(lent.as_str())),
            ("expires_at", js(expires.as_str())),
            ("max_ttl_ms", js(LONGEST_MS)),
            ("approval_source", source()),
        ]),
        ..decision(Kind::ReadGranted, instruction.unwrap_or_default())
    }
    .record(sql)?;
    let text = format!(
        "Your leader granted you, with the person's approval, read-only access to the channels of \
         project «{title}» until {expires}. It ends when your work completes or your session \
         closes or goes offline. You still cannot write there."
    );
    tell(sql, &asker, format!("read_decision:{request_id}"), text)?;
    Ok(object([
        ("request_id", js(request_id)),
        ("state", js("granted")),
        (
            "grant",
            object([
                ("id", js(lent)),
                ("project_id", js(project)),
                ("session_id", js(asked)),
                ("expires_at", js(expires)),
            ]),
        ),
    ]))
}

pub fn revoke(sql: &Transaction<'_>, who: &Row, input: &Value) -> Result<JsValue> {
    let (id, reason) = (text(who, "id"), field(input, "reason"));
    let lent = one(
        sql,
        "SELECT g.*,p.title AS project_title FROM chat_read_grants g JOIN entities p ON \
         p.id=g.project_id WHERE g.id=$1",
        &[field(input, "grant_id").into()],
    )?;
    let lent = lent.ok_or_else(|| ContractError::new(404, "El permiso no existe."))?;
    let over = "El permiso ya terminó.";
    check(lent.text("revoked_at").is_none(), over, 409)?;
    let message = "Sólo el líder actual del canal o equipo de quien tiene el permiso puede \
                   revocarlo.";
    let asker = led_by(sql, &id, &text(&lent, "session_id"), message)?;
    let grant = text(&lent, "id");
    check(end(sql, &grant, reason, Some(&id), Vec::new())?, over, 409)?;
    if is_there(&asker) {
        let title = text(&lent, "project_title");
        let text = format!(
            "Your leader ended your read-only access to the channels of project «{title}». Reason: \
             {reason}"
        );
        tell(sql, &asker, format!("read_revoked:{grant}"), text)?;
    }
    Ok(object([("grant_id", js(grant)), ("revoked", js(true))]))
}

pub fn requests(
    sql: &Transaction<'_>,
    state: Option<&str>,
    project: Option<&str>,
    page: Page,
) -> Result<JsValue> {
    let filter = "($1 IS NULL OR r.state=$1) AND ($2 IS NULL OR r.target_project_id=$2 OR \
                  r.requester_project_id=$2)";
    let mut params = vec![state.into(), project.into()];
    let query = format!("SELECT count(*) AS n FROM chat_read_requests r WHERE {filter}");
    let total = one(sql, &query, &params)?;
    params.extend([page.limit.into(), page.offset.into()]);
    let query = format!(
        "SELECT r.id,r.state,r.reason,r.created_at,r.elevated_at,r.elevation_note,r.decided_at,\
         r.decision_note,r.decided_by_session,d.label AS decided_by_label,r.person_instruction,\
         r.requester_session_id,s.nickname AS requester_nickname,s.label AS \
         requester_label,s.cli_kind AS requester_cli,r.requester_project_id,src.title AS \
         requester_project_title,r.target_project_id,dst.title AS \
         target_project_title,r.leader_session_id,l.label AS leader_label,r.elevated_by,e.label AS \
         elevated_by_label,g.id AS grant_id,g.expires_at AS grant_expires_at,g.revoked_at AS \
         grant_revoked_at FROM chat_read_requests r JOIN chat_sessions s ON \
         s.id=r.requester_session_id JOIN entities dst ON dst.id=r.target_project_id LEFT JOIN \
         entities src ON src.id=r.requester_project_id LEFT JOIN chat_sessions l ON \
         l.id=r.leader_session_id LEFT JOIN chat_sessions e ON e.id=r.elevated_by LEFT JOIN \
         chat_sessions d ON d.id=r.decided_by_session LEFT JOIN chat_read_grants g ON \
         g.request_id=r.id WHERE {filter} ORDER BY r.created_at DESC,r.id LIMIT $3 OFFSET $4"
    );
    page.answer(&sql.query(&query, &params)?, total.as_ref())
}

pub fn permissions(
    sql: &Transaction<'_>,
    active: bool,
    project: Option<&str>,
    page: Page,
) -> Result<JsValue> {
    let filter = "($1=0 OR g.revoked_at IS NULL) AND ($2 IS NULL OR g.project_id=$2)";
    let mut params = vec![i32::from(active).into(), project.into()];
    let query = format!("SELECT count(*) AS n FROM chat_read_grants g WHERE {filter}");
    let total = one(sql, &query, &params)?;
    params.extend([page.limit.into(), page.offset.into()]);
    let query = format!(
        "SELECT g.*,s.label AS session_label,p.title AS project_title,r.reason,\
         r.confirmation_phrase,r.person_instruction,l.label AS granted_by_label FROM \
         chat_read_grants g JOIN chat_sessions s ON s.id=g.session_id JOIN entities p ON \
         p.id=g.project_id JOIN chat_read_requests r ON r.id=g.request_id LEFT JOIN chat_sessions l \
         ON l.id=g.granted_by_session WHERE {filter} ORDER BY g.granted_at DESC,g.id LIMIT $3 \
         OFFSET $4"
    );
    page.answer(&sql.query(&query, &params)?, total.as_ref())
}

/// Ends a permission. `false` when it had ended.
pub fn end(
    sql: &Transaction<'_>,
    grant: &str,
    reason: &str,
    by: Option<&str>,
    more: Vec<(&str, JsValue)>,
) -> Result<bool> {
    let query = "UPDATE chat_read_grants SET revoked_at=now(),revoke_reason=$2 WHERE id=$1 AND \
                 revoked_at IS NULL RETURNING *";
    let Some(lent) = one(sql, query, &[grant.into(), reason.into()])? else {
        return Ok(false);
    };
    let query = "SELECT requester_channel_id FROM chat_read_requests WHERE id=$1";
    let request = one(sql, query, &[lent.text("request_id").into()])?;
    let mut evidence = vec![
        ("grant_id".into(), js(grant)),
        ("request_id".into(), optional(lent.text("request_id"))),
    ];
    evidence.extend(more.into_iter().map(|(key, value)| (key.into(), value)));
    Decision {
        channel: request
            .as_ref()
            .and_then(|row| row.text("requester_channel_id")),
        project: lent.text("project_id"),
        session: by,
        target: lent.text("session_id"),
        evidence: JsValue::Object(evidence),
        ..Decision::new(Kind::ReadRevoked, reason)
    }
    .record(sql)?;
    Ok(true)
}

/// Ends the permissions that no longer hold and cancels the old requests, each with its line in
/// the audit. Returns how many of each.
pub fn sweep(sql: &Transaction<'_>, now: i64) -> Result<(usize, usize)> {
    let at = iso(now);
    let query = format!(
        "SELECT g.id,g.expires_at,g.granted_at,s.closed_at,s.removed_at,s.lease_until,\
         s.last_seen_at,{WORK_DONE} AS work_done FROM chat_read_grants g JOIN chat_sessions s ON \
         s.id=g.session_id WHERE g.revoked_at IS NULL AND NOT ({})",
        valid("$1", "$2")
    );
    let stale = sql.query(&query, &[cutoff(now).into(), at.as_str().into()])?;
    for lent in &stale {
        let of = |name: &'static str| (name, optional(lent.text(name)));
        let (reason, evidence) = if lent.text("removed_at").is_some() {
            ("session_removed", vec![of("closed_at"), of("removed_at")])
        } else if lent.text("closed_at").is_some() {
            ("session_closed", vec![of("closed_at"), of("removed_at")])
        } else if text(lent, "expires_at") <= at {
            let longest = ("max_ttl_ms", js(LONGEST_MS));
            ("max_ttl", vec![of("expires_at"), of("granted_at"), longest])
        } else if flag(lent, "work_done") {
            ("work_completed", vec![of("granted_at")])
        } else {
            let lease = lent.text("lease_until").and_then(parse_date);
            let silent = lease.map_or(JsValue::Null, |lease| js(now.saturating_sub(lease)));
            let evidence = vec![
                of("lease_until"),
                of("last_seen_at"),
                ("offline_ms", silent),
                ("threshold_ms", js(GRACE_MS)),
            ];
            ("liveness_lost", evidence)
        };
        end(sql, &text(lent, "id"), reason, None, evidence)?;
    }
    let old = sql.query(
        "SELECT r.id,r.requester_channel_id,r.target_project_id,r.requester_session_id,s.closed_at,\
         s.removed_at,r.created_at FROM chat_read_requests r JOIN chat_sessions s ON \
         s.id=r.requester_session_id WHERE r.state IN ('pending_leader','pending_person') AND \
         (s.closed_at IS NOT NULL OR s.removed_at IS NOT NULL OR r.created_at<=$1)",
        &[iso(now.saturating_sub(PENDING_MS)).into()],
    )?;
    for request in &old {
        let id = text(request, "id");
        let query = "UPDATE chat_read_requests SET state='cancelled',decided_at=now() WHERE id=$1 \
                     AND state IN ('pending_leader','pending_person') RETURNING id";
        if !exists(sql, query, &[id.as_str().into()])? {
            continue;
        }
        let reason = match is_there(request) {
            true => "pending_ttl",
            false => "session_ended",
        };
        Decision {
            channel: request.text("requester_channel_id"),
            project: request.text("target_project_id"),
            target: request.text("requester_session_id"),
            evidence: object([
                ("request_id", js(id)),
                ("created_at", optional(request.text("created_at"))),
                ("pending_ttl_ms", js(PENDING_MS)),
            ]),
            ..Decision::new(Kind::ReadCancelled, reason)
        }
        .record(sql)?;
    }
    Ok((stale.len(), old.len()))
}
