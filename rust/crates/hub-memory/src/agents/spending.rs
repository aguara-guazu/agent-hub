//! Who used what, since when, and where it came from.

use std::collections::{BTreeMap, HashMap};

use hub_js::zone::{Tz, civil, midnight};
use hub_js::{JsValue, locale_compare, parse_date};
use hub_store::{Param, Row, Transaction};

use super::NOT_AGENTS;
use super::access::iso;
use crate::data::{Data, js, list, object};
use crate::error::Result;
use crate::sql::{count, one, text};

pub(super) const RANGES: &[&str] = &["1h", "12h", "24h", "48h", "7d", "30d", "90d", "1y", "3y"];
const HOUR_MS: i64 = 3_600_000;
const CURVE_POINTS: usize = 300;

/// How long back it is looked at.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Range {
    Hours(i64),
    Days(i64),
    Years(i64),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Step {
    Hour,
    Day,
    Week,
    Month,
}

impl Range {
    /// One of [`RANGES`]; without it, a day.
    pub fn named(name: Option<&str>) -> Self {
        match name {
            Some("1h") => Self::Hours(1),
            Some("12h") => Self::Hours(12),
            Some("48h") => Self::Hours(48),
            Some("7d") => Self::Days(7),
            Some("30d") => Self::Days(30),
            Some("90d") => Self::Days(90),
            Some("1y") => Self::Years(1),
            Some("3y") => Self::Years(3),
            _ => Self::Hours(24),
        }
    }

    /// The hour where it begins, which is part of it.
    fn start(self, now: i64) -> i64 {
        let start = match self {
            Self::Hours(hours) => now - hours * HOUR_MS,
            Self::Days(days) => now - days * 24 * HOUR_MS,
            Self::Years(years) => years_before(now, years),
        };
        start - start.rem_euclid(HOUR_MS)
    }

    fn step(self) -> Step {
        match self {
            Self::Hours(_) => Step::Hour,
            Self::Days(_) => Step::Day,
            Self::Years(1) => Step::Week,
            Self::Years(_) => Step::Month,
        }
    }
}

/// The same day and time of an earlier year; February 29 becomes March 1.
pub(super) fn years_before(now: i64, years: i64) -> i64 {
    let day = 24 * HOUR_MS;
    civil(Tz::UTC, now).map_or(now, |date| {
        midnight(date.year - years, date.month, i64::from(date.day)) + now.rem_euclid(day)
    })
}

/// Where the bar that holds this hour begins, for who is `offset` minutes ahead of UTC. Weeks
/// begin on Monday.
fn bar(hour: i64, step: Step, offset: i64) -> i64 {
    if step == Step::Hour {
        return hour;
    }
    let offset = offset * 60_000;
    civil(Tz::UTC, hour + offset).map_or(hour, |date| {
        let day = i64::from(date.day);
        let day = match step {
            Step::Week => day - i64::from((date.weekday + 6) % 7),
            Step::Month => 1,
            _ => day,
        };
        midnight(date.year, date.month, day) - offset
    })
}

/// Whose consumption is looked at.
#[derive(Clone, Debug)]
pub struct Scope {
    pub range: Range,
    pub now: i64,
    /// Only the ones of these sessions.
    pub sessions: Option<Vec<String>>,
    pub project: Option<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Group {
    Agent,
    Cli,
    Origin,
}

/// The project of the session `s`: the one of who coordinates its team or, without a team, the one
/// of its channel.
const PROJECT: &str = "COALESCE((SELECT mc.project_id FROM chat_team_members tm JOIN \
                       chat_team_plans tp ON tp.id=tm.team_id JOIN chat_channels mc ON \
                       mc.id=tp.master_channel_id WHERE tm.channel_id=s.channel_id LIMIT 1),\
                       (SELECT c.project_id FROM chat_channels c WHERE c.id=s.channel_id))";

/// The parameters of a query, from `$1` on: since when, and of whom.
struct Filter {
    params: Vec<Param>,
    conditions: String,
}

impl Scope {
    fn is_nobody(&self) -> bool {
        self.sessions.as_ref().is_some_and(Vec::is_empty)
    }

    fn filter(&self, cli: Option<&str>) -> Filter {
        let mut filter = Filter {
            params: vec![iso(self.range.start(self.now)).into()],
            conditions: String::new(),
        };
        let mut add = |before: &str, param: Param, after: &str| {
            filter.params.push(param);
            let number = filter.params.len();
            filter.conditions += &format!(" AND {before}${number}{after}");
        };
        if let Some(sessions) = &self.sessions {
            add(
                "s.id IN (SELECT value FROM json_each(",
                list(sessions),
                "))",
            );
        }
        if let Some(project) = &self.project {
            add(&format!("{PROJECT}="), project.as_str().into(), "");
        }
        if let Some(cli) = cli {
            add("h.cli_kind=", cli.into(), "");
        }
        filter
    }
}

fn maybe(row: &Row, name: &str) -> JsValue {
    row.number(name).map_or(JsValue::Null, JsValue::Number)
}

fn named(row: &Row, name: &str) -> JsValue {
    row.text(name).map_or(JsValue::Null, js)
}

fn unit_of(row: &Row) -> &'static str {
    match row.text("unit") {
        Some("credits") => "credits",
        _ => "tokens",
    }
}

/// What some priced event cost; without any, nobody knows.
fn cost_of(row: &Row) -> Option<f64> {
    let priced = unit_of(row) == "tokens" && count(Some(row), "priced") > 0.0;
    priced.then(|| count(Some(row), "cost"))
}

fn money(cost: Option<f64>) -> JsValue {
    cost.map_or(JsValue::Null, JsValue::Number)
}

/// What an agent, a program or an origin used.
#[derive(Clone, Debug)]
pub struct Line {
    pub key: String,
    label: String,
    /// Without it, there is no consumption to tell.
    unit: Option<&'static str>,
    total: f64,
    cost: Option<f64>,
    unpriced: bool,
    row: Row,
    /// Its two main origins.
    origins: Vec<JsValue>,
}

const AMOUNTS: [&str; 4] = ["input", "output", "cache_write", "cache_read"];

fn rounded(value: f64, digits: i32) -> f64 {
    let factor = 10_f64.powi(digits);
    let scaled = value * factor;
    let below = scaled.floor();
    let whole = if scaled - below >= 0.5 {
        below + 1.0
    } else {
        below
    };
    whole / factor
}

impl Line {
    fn amount(&self, name: &str) -> f64 {
        count(Some(&self.row), name)
    }

    /// As the interface shows it.
    pub fn told(&self) -> JsValue {
        let row = &self.row;
        let turns = match row.text("cli_kind") {
            Some("kiro") if self.unit.is_some() => JsValue::Number(self.amount("events")),
            _ => JsValue::Null,
        };
        let mut told = Data::default();
        told.set("key", self.key.as_str());
        told.set("label", self.label.as_str());
        told.put("cli_kind".into(), named(row, "cli_kind"));
        told.set("unit", self.unit);
        told.put("total".into(), JsValue::Number(self.total));
        for name in AMOUNTS {
            told.put(name.into(), JsValue::Number(self.amount(name)));
        }
        told.put("credits".into(), JsValue::Number(self.amount("credits")));
        told.put("cost_usd".into(), money(self.cost));
        told.set("unpriced", self.unpriced);
        told.put("context_peak_pct".into(), maybe(row, "peak_pct"));
        told.put("context_peak_tokens".into(), maybe(row, "peak_tokens"));
        let compactions = JsValue::Number(self.amount("compactions"));
        told.put("compactions".into(), compactions);
        told.put("turns".into(), turns);
        told.put("project_title".into(), named(row, "project_title"));
        told.put("channel_name".into(), named(row, "channel_name"));
        told.put("top_origins".into(), JsValue::Array(self.origins.clone()));
        told.into_value()
    }

    /// As an agent reads it.
    pub fn brief(&self) -> JsValue {
        let mut told = Data::default();
        told.set("agent_id", self.key.as_str());
        told.set("label", self.label.as_str());
        told.put("cli".into(), named(&self.row, "cli_kind"));
        told.set("unit", self.unit);
        told.put("total".into(), JsValue::Number(rounded(self.total, 2)));
        if self.unit == Some("credits") {
            let credits = rounded(self.amount("credits"), 2);
            told.put("credits".into(), JsValue::Number(credits));
        } else {
            told.put("input".into(), JsValue::Number(self.amount("input")));
            told.put("output".into(), JsValue::Number(self.amount("output")));
            let cache = self.amount("cache_write") + self.amount("cache_read");
            told.put("cache".into(), JsValue::Number(cache));
        }
        let cost = self.cost.map(|cost| {
            let digits = if cost < 1.0 { 4 } else { 2 };
            rounded(cost, digits)
        });
        told.put("cost_usd".into(), money(cost));
        told.set("unpriced", self.unpriced);
        told.put("context_peak_pct".into(), maybe(&self.row, "peak_pct"));
        let compactions = JsValue::Number(self.amount("compactions"));
        told.put("compactions".into(), compactions);
        told.put("top_origins".into(), JsValue::Array(self.origins.clone()));
        told.into_value()
    }
}

/// From who used the most to who used the least and, with [`Group::Agent`], also who was there and
/// told nothing.
pub fn summary(sql: &Transaction<'_>, scope: &Scope, group: Group) -> Result<Vec<Line>> {
    if scope.is_nobody() {
        return Ok(Vec::new());
    }
    let (key, names) = match group {
        Group::Origin => return by_origin(sql, scope),
        Group::Cli => ("h.cli_kind", ""),
        Group::Agent => (
            "h.hub_session_id",
            "MAX(s.nickname) AS nickname,MAX(s.label) AS label,MAX(sc.name) AS channel_name,",
        ),
    };
    let title = match group {
        Group::Agent => {
            format!("MAX((SELECT e.title FROM entities e WHERE e.id={PROJECT})) AS project_title,")
        }
        _ => String::new(),
    };
    let Filter { params, conditions } = scope.filter(None);
    let query = format!(
        "SELECT {key} AS key,h.unit AS unit,MAX(h.cli_kind) AS cli_kind,{names}{title}SUM(h.input) \
         AS input,SUM(h.output) AS output,SUM(h.cache_write) AS cache_write,SUM(h.cache_read) AS \
         cache_read,SUM(h.credits) AS credits,SUM(h.cost_usd) AS \
         cost,SUM(h.events-h.unpriced_events) AS priced,SUM(h.unpriced_events) AS \
         unpriced,MAX(h.context_peak_pct) AS peak_pct,MAX(h.context_peak_tokens) AS \
         peak_tokens,SUM(h.compactions) AS compactions,SUM(h.events) AS events FROM \
         usage_consumption_hourly h JOIN chat_sessions s ON s.id=h.hub_session_id LEFT JOIN \
         chat_channels sc ON sc.id=s.channel_id WHERE h.hour>=$1{conditions} GROUP BY {key},h.unit"
    );
    let mut lines: Vec<Line> = Vec::new();
    for row in sql.query(&query, &params)? {
        let unit = unit_of(&row);
        let amount = |name: &str| count(Some(&row), name);
        let total = match unit {
            "credits" => amount("credits"),
            _ => AMOUNTS.iter().map(|name| amount(name)).sum(),
        };
        let key = text(&row, "key");
        let label = row.text("nickname").or(row.text("label"));
        lines.push(Line {
            label: label.unwrap_or(&key).to_owned(),
            key,
            unit: Some(unit),
            total,
            cost: cost_of(&row),
            unpriced: amount("unpriced") > 0.0,
            origins: Vec::new(),
            row,
        });
    }
    if group == Group::Agent {
        let origins = main_origins(sql, &params, &conditions)?;
        for line in &mut lines {
            line.origins = origins.get(&line.key).cloned().unwrap_or_default();
        }
        lines.extend(silent(sql, &params, &conditions)?);
    }
    lines.sort_by(|a, b| {
        let more = b.total.total_cmp(&a.total);
        more.then_with(|| locale_compare(&a.label, &b.label))
    });
    Ok(lines)
}

fn main_origins(
    sql: &Transaction<'_>,
    params: &[Param],
    conditions: &str,
) -> Result<HashMap<String, Vec<JsValue>>> {
    let query = format!(
        "SELECT o.hub_session_id AS key,o.origin AS origin,SUM(o.amount) AS amount FROM \
         usage_consumption_hourly_origin o JOIN chat_sessions s ON s.id=o.hub_session_id WHERE \
         o.hour>=$1{conditions} GROUP BY o.hub_session_id,o.origin ORDER BY amount DESC"
    );
    let mut origins: HashMap<String, Vec<JsValue>> = HashMap::new();
    for row in &sql.query(&query, params)? {
        let own = origins.entry(text(row, "key")).or_default();
        if own.len() < 2 {
            own.push(object([
                ("origin", named(row, "origin")),
                ("amount", JsValue::Number(count(Some(row), "amount"))),
            ]));
        }
    }
    Ok(origins)
}

fn silent(sql: &Transaction<'_>, params: &[Param], conditions: &str) -> Result<Vec<Line>> {
    let query = format!(
        "SELECT s.id AS key,COALESCE(s.nickname,s.label) AS label,s.cli_kind AS cli_kind,sc.name \
         AS channel_name,(SELECT e.title FROM entities e WHERE e.id={PROJECT}) AS project_title \
         FROM chat_sessions s LEFT JOIN chat_channels sc ON sc.id=s.channel_id WHERE s.cli_kind \
         NOT IN ({NOT_AGENTS}) AND (s.activity_at>=$1 OR s.last_seen_at>=$1) AND NOT EXISTS \
         (SELECT 1 FROM usage_consumption_hourly h WHERE h.hub_session_id=s.id AND \
         h.hour>=$1){conditions}"
    );
    let rows = sql.query(&query, params)?.into_iter();
    let lines = rows.map(|row| Line {
        key: text(&row, "key"),
        label: text(&row, "label"),
        unit: None,
        total: 0.0,
        cost: None,
        unpriced: false,
        origins: Vec::new(),
        row,
    });
    Ok(lines.collect())
}

fn by_origin(sql: &Transaction<'_>, scope: &Scope) -> Result<Vec<Line>> {
    let Filter { params, conditions } = scope.filter(None);
    let query = format!(
        "SELECT o.origin AS key,o.unit AS unit,SUM(o.amount) AS amount,CASE WHEN o.unit='credits' \
         THEN SUM(o.amount) ELSE 0 END AS credits,SUM(o.cost_usd) AS \
         cost,SUM(o.events-o.unpriced_events) AS priced,SUM(o.unpriced_events) AS unpriced FROM \
         usage_consumption_hourly_origin o JOIN chat_sessions s ON s.id=o.hub_session_id WHERE \
         o.hour>=$1{conditions} GROUP BY o.origin,o.unit ORDER BY amount DESC"
    );
    let rows = sql.query(&query, &params)?.into_iter();
    let lines = rows.map(|row| Line {
        key: text(&row, "key"),
        label: text(&row, "key"),
        unit: Some(unit_of(&row)),
        total: count(Some(&row), "amount"),
        cost: cost_of(&row),
        unpriced: count(Some(&row), "unpriced") > 0.0,
        origins: Vec::new(),
        row,
    });
    Ok(lines.collect())
}

/// A bar of the chart.
#[derive(Clone, Copy, Debug)]
pub struct Bar {
    at: i64,
    pub unit: &'static str,
    total: f64,
    cost: Option<f64>,
}

impl Bar {
    pub fn told(&self) -> JsValue {
        object([
            ("bucket", js(iso(self.at))),
            ("unit", js(self.unit)),
            ("total", JsValue::Number(self.total)),
            ("cost_usd", money(self.cost)),
        ])
    }

    pub fn amount(&self) -> (i64, Option<f64>) {
        (self.at, Some(self.total))
    }

    pub fn price(&self) -> (i64, Option<f64>) {
        (self.at, self.cost)
    }
}

/// The bars that have something, from the oldest.
pub fn series(
    sql: &Transaction<'_>,
    scope: &Scope,
    cli: Option<&str>,
    offset: i64,
) -> Result<Vec<Bar>> {
    if scope.is_nobody() {
        return Ok(Vec::new());
    }
    let Filter { params, conditions } = scope.filter(cli);
    let query = format!(
        "SELECT h.hour AS hour,h.unit AS unit,SUM(CASE WHEN h.unit='credits' THEN h.credits ELSE \
         h.input+h.output+h.cache_write+h.cache_read END) AS total,SUM(CASE WHEN h.unit='tokens' \
         THEN h.events-h.unpriced_events ELSE 0 END) AS priced,SUM(h.cost_usd) AS cost FROM \
         usage_consumption_hourly h JOIN chat_sessions s ON s.id=h.hub_session_id WHERE \
         h.hour>=$1{conditions} GROUP BY h.hour,h.unit"
    );
    let mut bars: BTreeMap<(i64, &'static str), Bar> = BTreeMap::new();
    for row in &sql.query(&query, &params)? {
        let hour = row.text("hour").and_then(parse_date).unwrap_or_default();
        let (at, unit) = (bar(hour, scope.range.step(), offset), unit_of(row));
        let held = bars.entry((at, unit)).or_insert(Bar {
            at,
            unit,
            total: 0.0,
            cost: None,
        });
        held.total += count(Some(row), "total");
        held.cost = match (held.cost, cost_of(row)) {
            (None, None) => None,
            (held, more) => Some(held.unwrap_or_default() + more.unwrap_or_default()),
        };
    }
    Ok(bars.into_values().collect())
}

/// Every bar of the range, with zero where nothing was used.
pub fn filled(scope: &Scope, bars: &[(i64, Option<f64>)], offset: i64) -> JsValue {
    let (step, start) = (scope.range.step(), scope.range.start(scope.now));
    let hours = (start..=scope.now).step_by(HOUR_MS as usize);
    let mut all: BTreeMap<i64, Option<f64>> = hours
        .map(|hour| (bar(hour, step, offset), Some(0.0)))
        .collect();
    all.extend(bars.iter().copied());
    let told = |(at, total): (i64, Option<f64>)| {
        object([("bucket", js(iso(at))), ("total", money(total))])
    };
    JsValue::Array(all.into_iter().map(told).collect())
}

/// How full the context was at some moment.
#[derive(Clone, Debug)]
struct Point {
    at: String,
    percent: Option<f64>,
    tokens: Option<f64>,
    compaction: bool,
}

/// What the interface shows of one session.
#[derive(Clone, Debug)]
pub struct Detail {
    pub line: Option<Line>,
    pub origins: JsValue,
    pub last_percent: JsValue,
    context: Vec<Point>,
}

impl Detail {
    pub fn told(&self) -> Data {
        let line = self.line.as_ref().map_or(JsValue::Null, Line::told);
        let point = |point: &Point| {
            object([
                ("at", js(point.at.as_str())),
                ("pct", money(point.percent)),
                ("tokens", money(point.tokens)),
                ("compaction", js(point.compaction)),
            ])
        };
        let context = self.context.iter().map(point).collect();
        let mut told = Data::default();
        told.put("row".into(), line);
        told.put("breakdown".into(), self.origins.clone());
        told.put("context_last_pct".into(), self.last_percent.clone());
        told.put("context".into(), JsValue::Array(context));
        told
    }

    pub fn peak(&self) -> JsValue {
        let line = self.line.as_ref();
        line.map_or(JsValue::Null, |line| maybe(&line.row, "peak_pct"))
    }

    pub fn compactions(&self) -> JsValue {
        let line = self.line.as_ref();
        JsValue::Number(line.map_or(0.0, |line| line.amount("compactions")))
    }
}

pub fn detail(sql: &Transaction<'_>, session: &str, range: Range, now: i64) -> Result<Detail> {
    let scope = Scope {
        range,
        now,
        sessions: Some(vec![session.to_owned()]),
        project: None,
    };
    let line = summary(sql, &scope, Group::Agent)?.into_iter().next();
    let start = range.start(now);
    let params: [Param; 2] = [session.into(), iso(start).into()];
    let origins = sql.query(
        "SELECT o.origin AS origin,o.unit AS unit,SUM(o.amount) AS amount,SUM(o.cost_usd) AS \
         cost,SUM(o.events-o.unpriced_events) AS priced FROM usage_consumption_hourly_origin o \
         WHERE o.hub_session_id=$1 AND o.hour>=$2 GROUP BY o.origin,o.unit ORDER BY amount DESC",
        &params,
    )?;
    let origin = |row: &Row| {
        object([
            ("origin", named(row, "origin")),
            ("unit", js(unit_of(row))),
            ("amount", JsValue::Number(count(Some(row), "amount"))),
            ("cost_usd", money(cost_of(row))),
        ])
    };
    // The detail of each request is kept for less time than the peaks of each hour.
    let query = match range {
        Range::Hours(_) => {
            "SELECT occurred_at AS at,context_pct AS pct,context_tokens AS tokens,compaction=1 AS \
             compacted FROM usage_consumption_events WHERE hub_session_id=$1 AND occurred_at>=$2 \
             ORDER BY occurred_at"
        }
        _ => {
            "SELECT hour AS at,MAX(context_peak_pct) AS pct,MAX(context_peak_tokens) AS tokens,\
             SUM(compactions)>0 AS compacted FROM usage_consumption_hourly WHERE \
             hub_session_id=$1 AND hour>=$2 GROUP BY hour ORDER BY hour"
        }
    };
    let points: Vec<Point> = sql
        .query(query, &params)?
        .iter()
        .map(|row| Point {
            at: text(row, "at"),
            percent: row.number("pct"),
            tokens: row.number("tokens"),
            compaction: count(Some(row), "compacted") == 1.0,
        })
        .collect();
    let last = points.iter().rev().find_map(|point| point.percent);
    Ok(Detail {
        line,
        origins: JsValue::Array(origins.iter().map(origin).collect()),
        last_percent: money(last),
        context: thinned(points, start, now),
    })
}

/// The peak of each of [`CURVE_POINTS`] equal parts, which also keeps that the context was
/// compacted.
fn thinned(points: Vec<Point>, start: i64, now: i64) -> Vec<Point> {
    if points.len() <= CURVE_POINTS {
        return points;
    }
    let width = (now - start) as f64 / CURVE_POINTS as f64;
    let mut parts: BTreeMap<usize, Point> = BTreeMap::new();
    for point in points {
        let at = parse_date(&point.at).unwrap_or_default();
        // The conversion takes what is out of range to its nearest end.
        let part = (((at - start) as f64 / width).floor() as usize).min(CURVE_POINTS - 1);
        let Some(held) = parts.get_mut(&part) else {
            parts.insert(part, point);
            continue;
        };
        let compaction = held.compaction || point.compaction;
        if point.percent.unwrap_or(-1.0) > held.percent.unwrap_or(-1.0) {
            *held = point;
        }
        held.compaction = compaction;
    }
    parts.into_values().collect()
}

/// Which model a session used last, how many times, and from where it is known.
pub fn facts(
    sql: &Transaction<'_>,
    session: &str,
    range: Range,
    now: i64,
    told: &mut Data,
) -> Result<()> {
    let params: [Param; 2] = [session.into(), iso(range.start(now)).into()];
    let totals = one(
        sql,
        "SELECT MAX(cli_kind) AS cli,SUM(events) AS turns,SUM(model_calls) AS calls FROM \
         usage_consumption_hourly WHERE hub_session_id=$1 AND hour>=$2",
        &params,
    )?;
    let latest = one(
        sql,
        "SELECT model FROM usage_consumption_hourly WHERE hub_session_id=$1 AND hour>=$2 AND \
         model<>'' ORDER BY hour DESC LIMIT 1",
        &params,
    )?;
    let query = "SELECT source FROM usage_consumption_events WHERE hub_session_id=$1 ORDER BY \
                 occurred_at DESC LIMIT 1";
    let event = one(sql, query, &[session.into()])?;
    let query = "SELECT cli_kind AS cli FROM chat_sessions WHERE id=$1";
    let own = one(sql, query, &[session.into()])?;
    let cli = |row: &Option<Row>| Some(row.as_ref()?.text("cli")?.to_owned());
    let of = |row: &Option<Row>, name: &str| {
        let row = row.as_ref();
        row.map_or(JsValue::Null, |row| named(row, name))
    };
    told.set("cli_kind", cli(&totals).or_else(|| cli(&own)));
    told.put("model".into(), of(&latest, "model"));
    let turns = JsValue::Number(count(totals.as_ref(), "turns"));
    told.put("turns".into(), turns);
    let calls = JsValue::Number(count(totals.as_ref(), "calls"));
    told.put("model_calls".into(), calls);
    told.put("source".into(), of(&event, "source"));
    Ok(())
}

/// The sessions that who leads a channel or a team may look at, itself among them. `None` when it
/// leads nothing.
pub fn team_of(sql: &Transaction<'_>, leader: &str) -> Result<Option<Vec<String>>> {
    let leads = one(
        sql,
        "SELECT (SELECT count(*) FROM chat_channels WHERE leader_id=$1)+(SELECT count(*) FROM \
         chat_team_plans WHERE created_by=$1) AS n",
        &[leader.into()],
    )?;
    if count(leads.as_ref(), "n") == 0.0 {
        return Ok(None);
    }
    let rows = sql.query(
        "SELECT id FROM chat_sessions WHERE channel_id IN (SELECT id FROM chat_channels WHERE \
         leader_id=$1) UNION SELECT session_id AS id FROM chat_team_members WHERE session_id IS \
         NOT NULL AND team_id IN (SELECT id FROM chat_team_plans WHERE created_by=$1) UNION SELECT \
         id FROM chat_sessions WHERE channel_id IN (SELECT master_channel_id FROM chat_team_plans \
         WHERE created_by=$1) UNION SELECT $1 AS id",
        &[leader.into()],
    )?;
    Ok(Some(rows.iter().map(|row| text(row, "id")).collect()))
}
