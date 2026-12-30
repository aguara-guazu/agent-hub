//! What the brief and the close share. Dates are those of the zone of the computer.

pub mod brief;
pub mod close;
pub mod project;

use hub_js::{JsValue, parse_date, utf16_len};
use serde_json::{Value, json};

use super::contract::{AttentionLine, RunPackage, Section};
use super::time::{local_day, local_instant, local_iso};
use crate::data::{hash, string};
use crate::module::Reply;

const SYNTHESIS_INPUT: usize = 60_000;

fn section(id: &str, title: &str, data: &Value, as_of: &str, model_visible: bool) -> Section {
    Section {
        id: id.into(),
        title: title.into(),
        data: JsValue::from(data),
        sources: vec![JsValue::from(&json!({ "as_of": as_of }))],
        model_visible,
    }
}

/// The data of a section, `null` when the package lacks it.
fn data_of(package: &RunPackage, id: &str) -> Value {
    let found = package.sections.iter().find(|section| section.id == id);
    found.map_or(Value::Null, |section| section.data.to_serde())
}

const ACTION_KINDS: [&str; 4] = [
    "jira_worklog",
    "jira_transition",
    "jira_comment",
    "git_push",
];
const WEEKDAYS: [&str; 7] = [
    "lunes",
    "martes",
    "miércoles",
    "jueves",
    "viernes",
    "sábado",
    "domingo",
];

/// The identity and the assignments of Jira, read on every run and never cached across runs.
pub trait JiraGuard: Send + Sync {
    /// The account of the person; `None` when it cannot be told.
    fn owner_account_id(&self) -> Reply<'_, Option<String>, crate::Error>;

    /// The assignee of an issue and whether Jira answered for it just now.
    fn assignee_of<'a>(
        &'a self,
        issue_key: &'a str,
    ) -> Reply<'a, (Option<String>, bool), crate::Error>;
}

/// An item another area proposes, with its exact effect.
#[derive(Clone, Debug)]
pub struct ProposedItem {
    pub project_id: String,
    pub kind: String,
    pub summary: String,
    pub effect: JsValue,
    pub effect_digest: String,
    pub estimate_id: Option<String>,
}

/// A line without a project, an exact effect or a known kind is dropped.
pub fn proposed_items(lines: Vec<AttentionLine>) -> Vec<ProposedItem> {
    let proposed = |line: AttentionLine| {
        let effect = line
            .effect
            .filter(|effect| matches!(effect, JsValue::Object(_) | JsValue::Array(_)))?;
        let inside = string(effect.get("kind"));
        let kind = line.kind.map(str::to_owned).or_else(|| inside.clone())?;
        let contradicted = line
            .kind
            .is_some_and(|told| inside.as_deref().is_some_and(|inside| inside != told));
        let project_id = line.project_id.filter(|id| !id.is_empty())?;
        if contradicted || !ACTION_KINDS.contains(&kind.as_str()) {
            return None;
        }
        Some(ProposedItem {
            project_id,
            kind,
            summary: line.summary,
            effect_digest: hash(&effect),
            estimate_id: string(effect.get("estimate_id")),
            effect,
        })
    };
    lines.into_iter().filter_map(proposed).collect()
}

/// The identity of an action whatever its estimated value.
pub fn operation_key(effect: &JsValue, kind: &str) -> Option<String> {
    let text = |name: &str| match effect.get(name) {
        Some(JsValue::String(text)) => Some(text.to_string_lossy()),
        _ => None,
    };
    if kind == "git_push" {
        let (repo, reference, sha) = (text("repo_id")?, text("ref")?, text("local_sha")?);
        return Some(format!("git_push:{repo}:{reference}:{sha}"));
    }
    let site = text("site").unwrap_or_else(|| "null".to_owned());
    let issue = text("issue_key")?;
    match kind {
        "jira_worklog" => Some(format!("jira_worklog:{site}:{issue}:{}", text("started")?)),
        "jira_transition" => Some(format!("jira_transition:{site}:{issue}:done")),
        "jira_comment" => Some(format!(
            "jira_comment:{site}:{issue}:{}",
            text("evidence_ref")?
        )),
        _ => None,
    }
}

/// The first `max` UTF-16 units.
pub fn head(text: &str, max: usize) -> &str {
    if utf16_len(text) <= max {
        return text;
    }
    let mut units = 0;
    let end = text.char_indices().find(|(_, letter)| {
        units += letter.len_utf16();
        units > max
    });
    &text[..end.map_or(text.len(), |(at, _)| at)]
}

/// One line of at most `max` UTF-16 units.
pub fn clip(value: &str, max: usize) -> String {
    let blank =
        |letter: char| (letter.is_whitespace() && letter != '\u{85}') || letter == '\u{feff}';
    let words: Vec<&str> = value.split(blank).filter(|word| !word.is_empty()).collect();
    head(&words.join(" "), max).to_owned()
}

pub fn plural(count: i64, one: &str, many: &str) -> String {
    format!("{count} {}", if count == 1 { one } else { many })
}

/// The wall clock of an instant, as its parts.
#[derive(Clone, Debug, Default)]
pub struct Local {
    /// `yyyy-mm-dd`.
    pub date: String,
    /// `hh:mm`.
    pub time: String,
}

impl Local {
    /// `dd/mm`.
    pub fn short_date(&self) -> String {
        let part = |from: usize| self.date.get(from..from + 2).unwrap_or_default();
        format!("{}/{}", part(8), part(5))
    }
}

pub fn local(instant: &str, zone: &str) -> Local {
    let iso = parse_date(instant).and_then(|at| local_iso(at, zone));
    let part = |from: usize, to: usize| {
        let iso = iso.as_deref().unwrap_or_default();
        iso.get(from..to).unwrap_or_default().to_owned()
    };
    Local {
        date: part(0, 10),
        time: part(11, 16),
    }
}

/// «martes 28/10».
pub fn day_label(instant: &str, zone: &str) -> String {
    let day = parse_date(instant).and_then(|at| local_day(at, zone));
    // 1970-01-01 was a Thursday.
    let weekday = day.map_or(0, |day| (day + 3).rem_euclid(7) as usize);
    let date = local(instant, zone).date;
    let number = |from: usize| {
        let part = date.get(from..from + 2).unwrap_or_default();
        part.trim_start_matches('0').to_owned()
    };
    format!("{} {}/{}", WEEKDAYS[weekday], number(8), number(5))
}

/// The instants where the local day of `instant` starts and where the next one does.
pub fn local_day_bounds(instant: &str, zone: &str) -> Option<(i64, i64)> {
    let day = local_day(parse_date(instant)?, zone)?;
    Some((
        local_instant(day, 0, 0, zone)?,
        local_instant(day + 1, 0, 0, zone)?,
    ))
}
