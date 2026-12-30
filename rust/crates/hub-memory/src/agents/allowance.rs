//! How much each account has left of its quota, as its own programs tell it. What nobody told, or
//! was told too long ago, never passes for available.

use std::collections::HashSet;
use std::sync::LazyLock;

use hub_contracts::core::digest_json;
use hub_contracts::error::{check, parse};
use hub_contracts::memory::instant;
use hub_contracts::schema::{Schema, array, boolean, number, object, one_of, string};
use hub_js::{JsValue, iso_string, parse_date};
use hub_store::{Param, Row, Transaction};
use serde_json::{Value, json};

use super::access::iso;
use crate::data::{self, Data, js, object as value};
use crate::error::Result;
use crate::sql::{flag, one, text, texts};

const IDENTIFIER: &str = r"^[a-zA-Z0-9][a-zA-Z0-9_.:/-]{0,199}$";
const STATES: &[&str] = &["available", "low", "exhausted", "cooldown", "unknown"];
const UNITS: &[&str] = &["percent", "credits", "tokens", "requests", "unknown"];
const DAY_MS: i64 = 86_400_000;
/// The clock of a program may be ahead of the one of the hub.
const AHEAD_MS: i64 = 120_000;
const MAX_WINDOWS: usize = 128;

/// From the one that limits the most to the one that does not.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub enum State {
    Exhausted,
    Cooldown,
    Unknown,
    Low,
    Available,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Exhausted => "exhausted",
            Self::Cooldown => "cooldown",
            Self::Unknown => "unknown",
            Self::Low => "low",
            Self::Available => "available",
        }
    }

    fn named(name: &str) -> Self {
        match name {
            "exhausted" => Self::Exhausted,
            "cooldown" => Self::Cooldown,
            "low" => Self::Low,
            "available" => Self::Available,
            _ => Self::Unknown,
        }
    }

    fn of(value: &JsValue) -> Option<Self> {
        said(value, "status").map(|name| Self::named(&name))
    }

    /// The one of several limits that hold at once.
    fn worst(states: impl IntoIterator<Item = Self>) -> Self {
        states.into_iter().min().unwrap_or(Self::Unknown)
    }

    /// Nothing can be asked for until it changes.
    pub fn stops(self) -> bool {
        matches!(self, Self::Exhausted | Self::Cooldown)
    }
}

pub(super) fn identifier() -> Schema {
    string().regex(IDENTIFIER)
}

fn amount() -> Schema {
    number().min(0)
}

fn listed(value: &Value) -> bool {
    let models = value["model_ids"].as_array();
    models.is_some_and(|models| !models.is_empty())
}

fn moment(value: &Value) -> Option<i64> {
    value.as_str().and_then(parse_date)
}

/// What a program tells of a quota.
pub(super) fn observation() -> Schema {
    let source = object(vec![
        ("kind", one_of(&["native"])),
        ("adapter", identifier()),
        ("reference", string().max(300).optional()),
    ]);
    let window = object(vec![
        ("id", identifier()),
        ("unit", one_of(UNITS)),
        ("used", amount().optional()),
        ("limit", amount().optional()),
        ("remaining", amount().optional()),
        ("resets_at", instant().optional()),
        ("duration_minutes", number().positive().optional()),
        ("status", one_of(STATES).optional()),
    ]);
    let scopes = &["all", "listed", "unknown"];
    object(vec![
        ("cli", identifier()),
        ("provider", identifier()),
        ("account_ref", identifier().optional()),
        ("pool_id", identifier()),
        ("model_scope", one_of(scopes).optional()),
        ("model_ids", array(identifier()).max(100).optional()),
        ("observed_at", instant()),
        ("expires_at", instant()),
        ("source", source.strict()),
        ("windows", array(window.strict()).max(32)),
        ("complete", boolean().optional()),
        ("status", one_of(STATES).optional()),
        ("reason", string().max(300).optional()),
    ])
    .strict()
    .refine_with(
        |seen| Ok(seen["model_scope"] != "listed" || listed(seen)),
        "El alcance por modelo requiere identificadores nativos",
    )
    .refine_with(
        |seen| {
            let open = seen["model_scope"] == "all" || seen["model_scope"] == "unknown";
            Ok(!open || !listed(seen))
        },
        "Los modelos listados requieren alcance listed",
    )
    .refine_with(
        |seen| {
            let (from, to) = (moment(&seen["observed_at"]), moment(&seen["expires_at"]));
            let lasts = from.zip(to).map(|(from, to)| to - from);
            Ok(lasts.is_some_and(|lasts| lasts > 0 && lasts <= DAY_MS))
        },
        "La vigencia debe ser positiva y no superar 24 horas",
    )
    .refine_with(
        |seen| {
            let windows = seen["windows"].as_array().map_or(&[][..], Vec::as_slice);
            let mut ids = HashSet::new();
            Ok(windows
                .iter()
                .all(|window| ids.insert(window["id"].as_str())))
        },
        "Las ventanas no pueden repetirse",
    )
    .refine_with(
        |seen| {
            let windows = seen["windows"].as_array().map_or(&[][..], Vec::as_slice);
            let over = |window: &Value| {
                let (limit, left) = (window["limit"].as_f64(), window["remaining"].as_f64());
                limit.zip(left).is_some_and(|(limit, left)| left > limit)
            };
            Ok(!windows.iter().any(over))
        },
        "El saldo no puede superar el límite",
    )
}

static OBSERVED: LazyLock<Schema> = LazyLock::new(observation);
static BINDING: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("binding_id", identifier()),
        ("binding_version", number().int().positive()),
        ("cli", identifier()),
        ("provider", identifier()),
        ("account_ref", identifier().optional()),
    ])
    .strict()
});
static BOUND: LazyLock<Schema> = LazyLock::new(|| {
    object(vec![
        ("binding_id", identifier()),
        ("cli", identifier()),
        ("provider", identifier()),
        ("account_ref", identifier().optional()),
        ("sample_started_at", instant()),
    ])
    .strict()
});

/// `new Date(value).toISOString()` of these fields.
fn in_utc(value: &mut Value, keys: &[&str]) {
    for key in keys {
        let Some(date) = value.get_mut(*key) else {
            continue;
        };
        if let Some(utc) = moment(date).and_then(iso_string) {
            *date = Value::String(utc);
        }
    }
}

fn observed(raw: &Value) -> Result<Value> {
    let mut seen: Value = parse(&OBSERVED, Some(raw))?;
    in_utc(&mut seen, &["observed_at", "expires_at"]);
    let windows = seen["windows"].as_array_mut();
    for window in windows.into_iter().flatten() {
        in_utc(window, &["resets_at"]);
    }
    Ok(seen)
}

fn said(value: &JsValue, key: &str) -> Option<String> {
    match value.get(key) {
        Some(JsValue::String(text)) => Some(text.to_string_lossy()),
        _ => None,
    }
}

fn counted(value: &JsValue, key: &str) -> Option<f64> {
    match value.get(key) {
        Some(JsValue::Number(number)) => Some(*number),
        _ => None,
    }
}

fn items<'a>(value: &'a JsValue, key: &str) -> &'a [JsValue] {
    match value.get(key) {
        Some(JsValue::Array(items)) => items,
        _ => &[],
    }
}

fn over(value: &JsValue, key: &str, now: &str) -> bool {
    said(value, key).is_some_and(|at| at.as_str() <= now)
}

fn window_state(window: &JsValue, now: &str) -> State {
    if over(window, "resets_at", now) {
        return State::Unknown;
    }
    let percent = said(window, "unit").as_deref() == Some("percent");
    let limit = counted(window, "limit").or(percent.then_some(100.0));
    let used = counted(window, "used");
    let left = counted(window, "remaining")
        .or_else(|| limit.zip(used).map(|(limit, used)| (limit - used).max(0.0)));
    let spent = limit.zip(used).is_some_and(|(limit, used)| used >= limit);
    let measured = match left.zip(limit) {
        _ if left == Some(0.0) || spent => State::Exhausted,
        Some((left, limit)) if limit > 0.0 && left / limit <= 0.1 => State::Low,
        Some((_, limit)) if limit > 0.0 => State::Available,
        _ => State::Unknown,
    };
    // The program may warn before the tenth that is left here.
    match State::of(window) {
        Some(warned) if measured == State::Unknown => warned,
        Some(warned) => warned.min(measured),
        None => measured,
    }
}

fn seen_state(seen: &JsValue, now: &str) -> State {
    let windows = items(seen, "windows").iter();
    let partial = seen.get("complete") == Some(&JsValue::Bool(false));
    let states = windows
        .map(|window| window_state(window, now))
        .chain(State::of(seen))
        .chain(partial.then_some(State::Unknown));
    State::worst(states)
}

fn signed(first: (&str, JsValue), seen: &JsValue) -> JsValue {
    let of = |key: &str| seen.get(key).cloned().unwrap_or(JsValue::Null);
    value([
        first,
        ("observed_at", of("observed_at")),
        ("expires_at", of("expires_at")),
        ("source", of("source")),
    ])
}

fn entries(evidence: &Data) -> &[(hub_js::JsString, JsValue)] {
    match evidence.value() {
        JsValue::Object(entries) => entries,
        _ => &[],
    }
}

fn held_state(held: &JsValue, now: &str) -> State {
    match held.get("window") {
        Some(window) if !over(held, "expires_at", now) => window_state(window, now),
        _ => State::Unknown,
    }
}

/// The last thing known of each window, which this observation completes.
fn evidence(seen: &JsValue, previous: Option<&JsValue>) -> Result<Data> {
    let at = said(seen, "observed_at").unwrap_or_default();
    let mut all = Data::new(previous);
    for window in items(seen, "windows") {
        let id = said(window, "id").unwrap_or_default();
        // Not knowing does not prove that a limit that was seen is over.
        let holds =
            |old: &JsValue| !over(old, "expires_at", &at) && held_state(old, &at) != State::Unknown;
        let unknown = window_state(window, &at) == State::Unknown;
        if unknown && all.get(&id).is_some_and(holds) {
            continue;
        }
        all.put(id.as_str().into(), signed(("window", window.clone()), seen));
    }
    let message = "El pool supera el máximo de ventanas conocidas";
    check(entries(&all).len() <= MAX_WINDOWS, message, 422)?;
    Ok(all)
}

/// The last general warning, which lasts what it says and not what a window does.
fn warning(seen: &JsValue, previous: Option<JsValue>) -> Option<JsValue> {
    let told = State::of(seen).filter(|state| *state != State::Unknown);
    if let Some(state) = told {
        return Some(signed(("status", js(state.as_str())), seen));
    }
    let at = said(seen, "observed_at").unwrap_or_default();
    let whole = seen.get("complete") == Some(&JsValue::Bool(true));
    let known = !items(seen, "windows").is_empty() && seen_state(seen, &at) != State::Unknown;
    previous.filter(|_| !(whole && known))
}

fn effective(seen: &JsValue, known: &Data, warned: Option<&JsValue>, now: &str) -> State {
    let current = match over(seen, "expires_at", now) {
        true => State::Unknown,
        false => seen_state(seen, now),
    };
    let warned = warned.map(|warned| match over(warned, "expires_at", now) {
        true => State::Unknown,
        false => State::of(warned).unwrap_or(State::Unknown),
    });
    let held = entries(known).iter().map(|(_, held)| held_state(held, now));
    State::worst(std::iter::once(current).chain(held).chain(warned))
}

/// The quota of an account, or of an installation whose account is not known.
struct Pool {
    id: String,
    provider: String,
    account: Option<String>,
    name: String,
    of_account: bool,
    active: bool,
    seen: JsValue,
    evidence: Data,
    warning: Option<JsValue>,
    last_known: Option<JsValue>,
    observed_status: String,
    event_state: State,
    observed_at: String,
    digest: String,
}

impl Pool {
    fn of(row: &Row) -> Result<Self> {
        let json = |name: &str| Ok::<_, crate::Error>(row.json(name)?.cloned());
        let some = |value: Option<JsValue>| value.filter(|value| *value != JsValue::Null);
        Ok(Self {
            id: text(row, "id"),
            provider: text(row, "provider"),
            account: row.text("account_ref").map(str::to_owned),
            name: text(row, "pool_id"),
            of_account: row.text("scope") == Some("account"),
            active: flag(row, "active"),
            seen: json("observation")?.unwrap_or(JsValue::Null),
            evidence: Data::new(json("window_evidence")?.as_ref()),
            warning: some(json("status_evidence")?),
            last_known: some(json("last_known")?),
            observed_status: text(row, "observed_status"),
            event_state: State::named(&text(row, "event_state")),
            observed_at: text(row, "observed_at"),
            digest: text(row, "digest"),
        })
    }
}

/// A pool as it is now.
#[derive(Clone, Debug)]
pub struct Snapshot {
    pub id: String,
    pub provider: String,
    pub pool: String,
    pub account: Option<String>,
    pub bindings: Vec<String>,
    pub clis: Vec<String>,
    /// `false` when nobody knows which models it is for.
    pub models_known: bool,
    pub models: Vec<String>,
    pub status: State,
    listed: bool,
    stale: bool,
    value: JsValue,
}

/// A change of a pool that somebody may have to know.
#[derive(Clone, Debug)]
pub struct Transition {
    pub id: String,
    pub pool: String,
    pub before: State,
    pub after: State,
    pub observed_at: String,
    pub bindings: Vec<String>,
    pub clis: Vec<String>,
}

impl Transition {
    /// The only meaning of a quota that comes back: one that stopped who used it and can be used
    /// again.
    pub fn restores(&self) -> bool {
        self.before.stops() && matches!(self.after, State::Available | State::Low)
    }

    fn told(&self) -> JsValue {
        value([
            ("id", js(self.id.as_str())),
            ("pool_key", js(self.pool.as_str())),
            ("before", js(self.before.as_str())),
            ("after", js(self.after.as_str())),
            ("observed_at", js(self.observed_at.as_str())),
            ("binding_ids", js(self.bindings.clone())),
            ("clis", js(self.clis.clone())),
        ])
    }
}

/// What became of an observation.
#[derive(Clone, Debug, Default)]
pub struct Ingested {
    /// Why it was not taken.
    reason: Option<&'static str>,
    pub snapshot: Option<Snapshot>,
    pub transitions: Vec<Transition>,
}

impl Ingested {
    fn refused(reason: &'static str) -> Self {
        Self {
            reason: Some(reason),
            ..Self::default()
        }
    }

    pub fn told(&self) -> JsValue {
        let mut told = Data::default();
        told.set("accepted", self.reason.is_none());
        if let Some(reason) = self.reason {
            told.set("reason", reason);
        }
        if let Some(snapshot) = &self.snapshot {
            told.put("snapshot".into(), snapshot.value.clone());
        }
        let transitions = self.transitions.iter().map(Transition::told).collect();
        told.put("transitions".into(), JsValue::Array(transitions));
        told.into_value()
    }
}

/// What a program can count on.
#[derive(Clone, Debug)]
pub struct Availability {
    pub status: State,
    pub reason: Option<&'static str>,
    pub pools: Vec<Snapshot>,
}

impl Availability {
    pub(super) fn unknown(reason: &'static str, pools: Vec<Snapshot>) -> Self {
        Self {
            status: State::Unknown,
            reason: Some(reason),
            pools,
        }
    }

    pub fn add_to(&self, told: &mut Data) {
        told.set("status", self.status.as_str());
        if let Some(reason) = self.reason {
            told.set("reason", reason);
        }
        let pools = self.pools.iter().map(|pool| pool.value.clone()).collect();
        told.put("pools".into(), JsValue::Array(pools));
    }
}

pub struct Allowance<'a, 't> {
    pub sql: &'a Transaction<'t>,
    pub now: i64,
}

impl Allowance<'_, '_> {
    fn not_ahead(&self, at: &Value) -> Result<()> {
        let fits = moment(at).is_some_and(|at| at <= self.now + AHEAD_MS);
        Ok(check(fits, "La observación está en el futuro", 422)?)
    }

    /// Which account an installation uses, asked before each sample: one that started earlier does
    /// not bring back the account that was there before.
    pub fn bind(&self, raw: &Value) -> Result<JsValue> {
        let mut input: Value = parse(&BOUND, Some(raw))?;
        in_utc(&mut input, &["sample_started_at"]);
        self.not_ahead(&input["sample_started_at"])?;
        let of = |key: &str| input[key].as_str();
        let started = of("sample_started_at").unwrap_or_default();
        let query = "SELECT * FROM usage_quota_bindings WHERE binding_id=$1";
        let previous = one(self.sql, query, &[of("binding_id").into()])?;
        let previous = previous.as_ref();
        let changed = previous.is_some_and(|row| {
            let differs = |key: &str| row.text(key) != of(key);
            differs("cli") || differs("provider") || differs("account_ref")
        });
        let newer = previous.is_none_or(|row| {
            let bound = row.text("bound_at").unwrap_or_default();
            started > bound || (started == bound && !changed)
        });
        let message = "La vinculación de cuenta fue reemplazada por una observación más reciente";
        check(newer, message, 409)?;
        let anew = previous.is_some_and(|row| changed || !flag(row, "active"));
        let version = previous.map_or(1.0, |row| {
            let version = row.number("binding_version").unwrap_or_default();
            version + f64::from(u8::from(anew))
        });
        if anew {
            let query = "DELETE FROM usage_quota_memberships WHERE binding_id=$1";
            self.sql.query(query, &[of("binding_id").into()])?;
        }
        self.sql.query(
            "INSERT INTO usage_quota_bindings(binding_id,binding_version,cli,provider,account_ref,\
             active,bound_at) VALUES($1,$2,$3,$4,$5,1,$6) ON CONFLICT(binding_id) DO UPDATE SET \
             binding_version=excluded.binding_version,cli=excluded.cli,provider=excluded.provider,\
             account_ref=excluded.account_ref,active=1,bound_at=excluded.bound_at",
            &[
                of("binding_id").into(),
                version.into(),
                of("cli").into(),
                of("provider").into(),
                of("account_ref").into(),
                started.into(),
            ],
        )?;
        let mut told = Data::default();
        told.set("binding_id", of("binding_id"));
        told.put("binding_version".into(), JsValue::Number(version));
        told.set("cli", of("cli"));
        told.set("provider", of("provider"));
        if let Some(account) = of("account_ref") {
            told.set("account_ref", account);
        }
        Ok(told.into_value())
    }

    pub fn ingest(&self, raw: &Value, binding: &Value) -> Result<Ingested> {
        let seen = observed(raw)?;
        let binding: Value = parse(&BINDING, Some(binding))?;
        let same = |key: &str| seen[key] == binding[key];
        let message = "La cuota no coincide con la identidad nativa autenticada";
        check(
            same("cli") && same("provider") && same("account_ref"),
            message,
            403,
        )?;
        self.not_ahead(&seen["observed_at"])?;
        let of = |key: &str| binding[key].as_str();
        let (id, account) = (of("binding_id"), of("account_ref"));
        let scope = match account {
            Some(_) => "account",
            None => "binding",
        };
        let key = digest_json(&json!([
            binding["provider"],
            scope,
            account.or(id),
            seen["pool_id"]
        ]));
        let digest = digest_json(&seen);
        let at = seen["observed_at"].as_str().unwrap_or_default();

        let query = "SELECT * FROM usage_quota_bindings WHERE binding_id=$1";
        let current = one(self.sql, query, &[id.into()])?;
        let current = current.filter(|row| {
            flag(row, "active")
                && row.number("binding_version") == binding["binding_version"].as_f64()
                && ["cli", "provider", "account_ref"]
                    .iter()
                    .all(|key| row.text(key) == of(key))
        });
        let Some(current) = current else {
            return Ok(Ingested::refused("stale_binding"));
        };
        if at < current.text("bound_at").unwrap_or_default() {
            return Ok(Ingested::refused("out_of_order"));
        }
        let previous = self.pool(&key)?;
        let joins = || {
            let query = "INSERT INTO usage_quota_memberships(binding_id,pool_key) VALUES($1,$2) \
                         ON CONFLICT DO NOTHING";
            let params = [id.into(), key.as_str().into()];
            self.sql.query(query, &params).map(|_| ())
        };
        if let Some(previous) = &previous {
            // Another installation with the same account shares its quota and adds none.
            joins()?;
            let repeated = at == previous.observed_at;
            if at < previous.observed_at.as_str() || (!previous.active && repeated) {
                return Ok(Ingested::refused("out_of_order"));
            }
            if repeated && digest != previous.digest {
                return Ok(Ingested::refused("conflicting_observation"));
            }
            if digest == previous.digest {
                return Ok(Ingested {
                    snapshot: Some(self.snapshot(previous)?),
                    ..Ingested::refused("duplicate")
                });
            }
        }
        let before = previous
            .as_ref()
            .map_or(State::Unknown, |previous| previous.event_state);
        let status = self.keep(&key, &seen, digest, &binding, previous)?;
        joins()?;
        let pool = self
            .pool(&key)?
            .ok_or_else(hub_contracts::ContractError::internal)?;
        let snapshot = self.snapshot(&pool)?;
        let mut transitions = Vec::new();
        // What was already over when it arrived tells nothing new.
        let fresh = !over(&pool.seen, "expires_at", &iso(self.now))
            && (!snapshot.stale || status.stops())
            && snapshot.status == status;
        if status != State::Unknown && before != status && fresh {
            let (from, to) = (before.as_str(), status.as_str());
            let id = digest_json(&json!([key, at, from, to]));
            self.sql.query(
                "INSERT INTO usage_quota_transitions(id,pool_key,before_state,after_state,\
                 observed_at) VALUES($1,$2,$3,$4,$5)",
                &[
                    id.as_str().into(),
                    key.as_str().into(),
                    from.into(),
                    to.into(),
                    at.into(),
                ],
            )?;
            let query = "UPDATE usage_quota_pools SET event_state=$2 WHERE id=$1";
            self.sql.query(query, &[key.as_str().into(), to.into()])?;
            transitions.push(Transition {
                id,
                pool: key,
                before,
                after: status,
                observed_at: at.to_owned(),
                bindings: snapshot.bindings.clone(),
                clis: snapshot.clis.clone(),
            });
        }
        Ok(Ingested {
            reason: None,
            snapshot: Some(snapshot),
            transitions,
        })
    }

    fn keep(
        &self,
        key: &str,
        seen: &Value,
        digest: String,
        binding: &Value,
        previous: Option<Pool>,
    ) -> Result<State> {
        let at = seen["observed_at"].as_str().unwrap_or_default();
        let seen = JsValue::from(seen);
        let (old, warned, last) = match previous {
            Some(pool) => (Some(pool.evidence), pool.warning, pool.last_known),
            None => (None, None, None),
        };
        let known = evidence(&seen, old.as_ref().map(Data::value))?;
        let warned = warning(&seen, warned);
        let status = effective(&seen, &known, warned.as_ref(), at);
        let last = match seen_state(&seen, at) {
            State::Unknown => last,
            _ => Some(seen.clone()),
        };
        let account = binding["account_ref"].as_str();
        let scope = match account {
            Some(_) => "account",
            None => "binding",
        };
        let json = |value: Option<JsValue>| value.map_or(Param::Null, Param::Json);
        self.sql.query(
            "INSERT INTO usage_quota_pools(id,provider,account_ref,pool_id,scope,observation,\
             last_known,observed_status,observed_at,digest,window_evidence,status_evidence) \
             VALUES($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12) ON CONFLICT(id) DO UPDATE SET \
             active=1,observation=excluded.observation,status_evidence=excluded.status_evidence,\
             window_evidence=excluded.window_evidence,last_known=excluded.last_known,\
             observed_status=excluded.observed_status,observed_at=excluded.observed_at,\
             digest=excluded.digest",
            &[
                key.into(),
                binding["provider"].as_str().into(),
                account.into(),
                said(&seen, "pool_id").into(),
                scope.into(),
                Param::Json(seen.clone()),
                json(last),
                status.as_str().into(),
                at.into(),
                digest.into(),
                Param::Json(known.into_value()),
                json(warned),
            ],
        )?;
        Ok(status)
    }

    fn pool(&self, key: &str) -> Result<Option<Pool>> {
        let query = "SELECT * FROM usage_quota_pools WHERE id=$1";
        let found = one(self.sql, query, &[key.into()])?;
        found.as_ref().map(Pool::of).transpose()
    }

    fn snapshot(&self, pool: &Pool) -> Result<Snapshot> {
        let now = iso(self.now);
        let scope = match pool.of_account {
            true => "account",
            false => "binding",
        };
        let users = self.sql.query(
            "SELECT b.binding_id,b.cli FROM usage_quota_bindings b WHERE b.active=1 AND \
             (($2='account' AND b.provider=$3 AND b.account_ref=$4) OR ($2='binding' AND \
             EXISTS(SELECT 1 FROM usage_quota_memberships m WHERE m.binding_id=b.binding_id AND \
             m.pool_key=$1))) ORDER BY b.binding_id",
            &[
                pool.id.as_str().into(),
                scope.into(),
                pool.provider.as_str().into(),
                pool.account.as_deref().into(),
            ],
        )?;
        let bindings = texts(&users, "binding_id");
        let mut clis = texts(&users, "cli");
        let mut known = HashSet::new();
        clis.retain(|cli| known.insert(cli.clone()));

        let seen = &pool.seen;
        let held = || entries(&pool.evidence).iter().map(|(_, held)| held);
        let warned = pool.warning.as_ref();
        let expired = over(seen, "expires_at", &now)
            || held().any(|held| over(held, "expires_at", &now))
            || warned.is_some_and(|warned| over(warned, "expires_at", &now));
        let reset = held().any(|held| {
            let window = held.get("window");
            window.is_some_and(|window| over(window, "resets_at", &now))
        });
        let status = effective(seen, &pool.evidence, warned, &now);
        let models: Vec<String> = items(seen, "model_ids")
            .iter()
            .filter_map(|model| data::string(Some(model)))
            .collect();
        let models_of = said(seen, "model_scope").unwrap_or_else(|| match models.is_empty() {
            true => "all".to_owned(),
            false => "listed".to_owned(),
        });
        let reason = match (expired, reset) {
            (true, _) => Some("expired_observation".to_owned()),
            (false, true) => Some("reset_requires_observation".to_owned()),
            _ => said(seen, "reason").filter(|reason| !reason.is_empty()),
        };
        let observed = said(seen, "observed_at");
        let older = |held: &JsValue| said(held, "observed_at") != observed;

        let mut told = Data::default();
        told.set("id", pool.id.as_str());
        told.set("provider", pool.provider.as_str());
        if let Some(account) = &pool.account {
            told.set("account_ref", account.as_str());
        }
        told.set("pool_id", pool.name.as_str());
        told.set("scope", scope);
        let confidence = match pool.of_account {
            true => "verified",
            false => "unknown_account",
        };
        told.set("identity_confidence", confidence);
        told.set("binding_ids", bindings.clone());
        told.set("clis", clis.clone());
        told.set("model_scope", models_of.as_str());
        told.set("model_ids", models.clone());
        told.set("status", status.as_str());
        told.set("observed_status", pool.observed_status.as_str());
        told.set("stale", expired || reset);
        if let Some(reason) = reason {
            told.set("reason", reason);
        }
        told.put("observation".into(), seen.clone());
        let last = pool.last_known.clone().unwrap_or(JsValue::Null);
        told.put("last_known".into(), last);
        let retained = held().filter(|held| older(held)).cloned().collect();
        told.put("retained_windows".into(), JsValue::Array(retained));
        if let Some(warned) = warned.filter(|warned| older(warned)) {
            told.put("retained_status".into(), warned.clone());
        }
        Ok(Snapshot {
            id: pool.id.clone(),
            provider: pool.provider.clone(),
            pool: pool.name.clone(),
            account: pool.account.clone(),
            bindings,
            clis,
            models_known: models_of != "unknown",
            models,
            status,
            listed: models_of == "listed",
            stale: expired || reset,
            value: told.into_value(),
        })
    }

    /// What `cli` can count on, for `model` if it says which one.
    pub fn of_program(&self, cli: &str, model: Option<&str>) -> Result<Availability> {
        let query = "SELECT binding_id,provider,account_ref FROM usage_quota_bindings WHERE \
                     active=1 AND cli=$1";
        let users = self.sql.query(query, &[cli.into()])?;
        // An installation without samples does not take the quota of another account for its own.
        let accounts: HashSet<_> = users
            .iter()
            .map(|user| {
                let account = user.text("account_ref");
                let of = account.or(user.text("binding_id"));
                (account.is_some(), user.text("provider"), of)
            })
            .collect();
        if users.is_empty() {
            return Ok(Availability::unknown("no_observation", Vec::new()));
        }
        let own: HashSet<_> = texts(&users, "binding_id").into_iter().collect();
        let query = "SELECT * FROM usage_quota_pools WHERE active=1 ORDER BY provider,pool_id,id";
        let mut pools = Vec::new();
        for row in &self.sql.query(query, &[])? {
            let pool = self.snapshot(&Pool::of(row)?)?;
            let used = pool.bindings.iter().any(|binding| own.contains(binding));
            let other = |model: &str| pool.listed && !pool.models.iter().any(|one| one == model);
            if used && !model.is_some_and(other) {
                pools.push(pool);
            }
        }
        if accounts.len() > 1 {
            return Ok(Availability::unknown("ambiguous_account", pools));
        }
        if pools.is_empty() {
            return Ok(Availability::unknown("no_observation", pools));
        }
        // That a quota of nobody knows which models is over does not say that this model's is.
        let states = pools.iter().map(|pool| match pool.models_known {
            true => pool.status,
            false => State::Unknown,
        });
        let status = State::worst(states);
        let blind = pools.iter().any(|pool| !pool.models_known);
        Ok(Availability {
            status,
            reason: (status == State::Unknown && blind).then_some("unknown_model_scope"),
            pools,
        })
    }

    /// The pool that had stopped `cli` around `at`, by what was told then and not by how it is
    /// now. An observation may arrive after the failure that it explains.
    pub fn stopped_at(
        &self,
        cli: &str,
        model: &str,
        at: i64,
        within: i64,
    ) -> Result<Option<String>> {
        let current = self.of_program(cli, Some(model))?;
        if current.reason == Some("ambiguous_account") {
            return Ok(None);
        }
        for pool in current.pools.iter().filter(|pool| pool.models_known) {
            let query = "SELECT after_state FROM usage_quota_transitions WHERE pool_key=$1 AND \
                         observed_at<=$2 ORDER BY observed_at DESC LIMIT 1";
            let params = [pool.id.as_str().into(), iso(at + within).into()];
            let last = one(self.sql, query, &params)?;
            let state = last.map(|row| State::named(&text(&row, "after_state")));
            if state.is_some_and(State::stops) {
                return Ok(Some(pool.id.clone()));
            }
        }
        Ok(None)
    }
}
