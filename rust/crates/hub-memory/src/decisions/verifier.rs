//! Deterministic check of replies: a closed grammar, and nothing is inferred.

use std::sync::LazyLock;

use hub_contracts::memory::{is_space, trimmed};
use regress::{Match, Regex};

use crate::decisions::codes::normalize_code;
use crate::decisions::contract::{FollowUpText, ParsedReply, Selection};

pub const MAX_FOLLOW_UP_CHARS: usize = 500;
const MAX_SELECTED: u32 = 50;

const CODE_TOKEN: &str = r"([A-Za-z0-9]{4}[-\s]?[A-Za-z0-9]{4})";
const SELECTION: &str =
    r"((?:\d{1,3}(?:\s*-\s*\d{1,3})?)(?:\s*[,\s]\s*\d{1,3}(?:\s*-\s*\d{1,3})?)*)";

fn compiled(source: &str) -> Option<Regex> {
    Regex::with_flags(source, "i").ok()
}

macro_rules! patterns {
    ($($name:ident = $source:expr;)*) => {
        $(static $name: LazyLock<Option<Regex>> = LazyLock::new(|| compiled(&$source));)*
    };
}

patterns! {
    DECLINE = r"^(no|hoy no|no gracias|rechazar todo)$";
    APPROVE = format!(r"^(?:aprobar|aprueba)\s+{CODE_TOKEN}\s+(?:{SELECTION}|(todo|todos|ok))$");
    APPROVE_ALL = format!(r"^{CODE_TOKEN}\s+(?:ok|si|sí)$");
    REJECT = format!(r"^(?:rechazar|rechaza)\s+{CODE_TOKEN}\s+(?:{SELECTION}|(todo|todos))$");
    FOLLOW_UP = r"^seguimiento\s+(\d{1,3})\s*:\s*(\S.{0,499})$";
    REVISE = format!(r"^{CODE_TOKEN}\s+(\d{{1,3}})\s*=\s*(\d{{1,3}}(?:[.,]\d{{1,2}})?)$");
    COMMAND = r"^(aprobar|aprueba|rechazar|rechaza)\b";
    SPACES = r"\s+";
    SEPARATOR = r"\s*,\s*|\s+";
    RANGE = r"^(\d{1,3})\s*-\s*(\d{1,3})$";
    SIGNATURE = r"^(--\s?$|enviado desde|sent from|obtener outlook|get outlook)";
    QUOTED = r"^>";
    ON_WROTE = r"^(on|el)\s.{3,300}\s(wrote|escribi[óo]):?$";
    WROTE = r"^(wrote|escribi[óo]):?$";
    ORIGINAL = r"^-{2,}\s*(original message|mensaje original|forwarded message|mensaje reenviado)";
    RULE = r"^_{5,}$";
    FROM = r"^(from|de):\s.+";
    FORWARDED = r"^begin forwarded message";
}

/// The `i` flag of `regress` folds two letters into ASCII ones, which JavaScript does not: they are
/// matched as symbols of the same length, so that the groups keep their place in `text`.
fn unfolded(text: &str) -> String {
    text.replace('\u{17f}', "\u{a4}")
        .replace('\u{212a}', "\u{2022}")
}

fn found<'a>(pattern: &LazyLock<Option<Regex>>, text: &'a str) -> Option<(&'a str, Match)> {
    Some((text, pattern.as_ref()?.find(&unfolded(text))?))
}

/// Whether a line quotes another message. Its bounded repetitions count UTF-16 units, as in
/// JavaScript, so a character beyond the basic plane is matched as two.
fn quotes(pattern: &LazyLock<Option<Regex>>, line: &str) -> bool {
    let wide: String = line
        .chars()
        .flat_map(|char| {
            let shown = if char.len_utf16() == 2 {
                '\u{e000}'
            } else {
                char
            };
            std::iter::repeat_n(shown, char.len_utf16())
        })
        .collect();
    matches(pattern, &wide)
}

/// The ordinal and the text of a `Seguimiento N:` line. The text is bounded in UTF-16 units.
fn follow_up(line: &str) -> Option<(&str, &str)> {
    let follow = found(&FOLLOW_UP, line)?;
    let (ordinal, text) = (group(&follow, 1)?, group(&follow, 2)?);
    (text.encode_utf16().count() <= MAX_FOLLOW_UP_CHARS).then_some((ordinal, text))
}

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    found(pattern, text).is_some()
}

fn group<'a>((text, found): &(&'a str, Match), index: usize) -> Option<&'a str> {
    found.group(index).map(|range| &text[range])
}

fn replace(pattern: &LazyLock<Option<Regex>>, text: &str, with: &str) -> String {
    let Some(pattern) = pattern.as_ref() else {
        return text.to_owned();
    };
    let (mut out, mut end) = (String::new(), 0);
    for found in pattern.find_iter(text) {
        out.push_str(&text[end..found.start()]);
        out.push_str(with);
        end = found.end();
    }
    out.push_str(&text[end..]);
    out
}

fn lines(text: &str) -> impl Iterator<Item = &str> {
    text.split('\n')
        .map(|line| line.strip_suffix('\r').unwrap_or(line))
}

fn ordinals(raw: &str) -> Option<Vec<i64>> {
    let split = replace(&SEPARATOR, raw, "\n");
    let mut chosen = std::collections::BTreeSet::new();
    for part in split.split('\n').filter(|part| !part.is_empty()) {
        let (from, to) = match found(&RANGE, part) {
            Some(range) => (group(&range, 1)?, group(&range, 2)?),
            None => (part, part),
        };
        let (from, to): (u32, u32) = (from.parse().ok()?, to.parse().ok()?);
        if from < 1 || to < from || to - from >= MAX_SELECTED {
            return None;
        }
        chosen.extend(from..=to);
        if chosen.len() > MAX_SELECTED as usize {
            return None;
        }
    }
    (!chosen.is_empty()).then(|| chosen.into_iter().map(i64::from).collect())
}

/// The new text of a reply: one command line and, only when approving, lines
/// `Seguimiento N: <text>`. It never takes a yes without a code as an approval.
pub fn parse_reply(text: &str) -> ParsedReply {
    let ambiguous = || ParsedReply::Unrecognized("ambiguous_text");
    let mut lines = lines(text).map(trimmed).filter(|line| !line.is_empty());
    let Some(first) = lines.next() else {
        return ParsedReply::Unrecognized("empty");
    };
    let mut parsed = parse_command(first);
    let rest: Vec<&str> = lines.collect();
    if rest.is_empty() {
        return parsed;
    }
    let ParsedReply::Approve { follow_ups, .. } = &mut parsed else {
        return ambiguous();
    };
    for line in rest {
        let Some((ordinal, text)) = follow_up(line) else {
            return ambiguous();
        };
        let ordinal = ordinal.parse::<i64>().unwrap_or(0);
        if ordinal < 1 || follow_ups.iter().any(|one| one.ordinal == ordinal) {
            return ambiguous();
        }
        follow_ups.push(FollowUpText {
            ordinal,
            text: trimmed(text).to_owned(),
        });
    }
    parsed
}

fn parse_command(raw: &str) -> ParsedReply {
    // Not a pattern: `[.!\s]+$` takes quadratic time over a long run that something follows.
    let bare = raw.trim_end_matches(|one| matches!(one, '.' | '!') || is_space(one));
    let line = replace(&SPACES, bare, " ");
    let line = line.as_str();
    let unknown = ParsedReply::Unrecognized("no_command");
    let selected = |items: Option<&str>, all: bool| {
        if all {
            Some(Selection::All)
        } else {
            ordinals(items.unwrap_or_default()).map(Selection::Items)
        }
    };
    if matches(&DECLINE, line) {
        return ParsedReply::Reject {
            code: None,
            items: Selection::All,
        };
    }
    if let Some(approve) = found(&APPROVE, line) {
        let Some(code) = group(&approve, 1).and_then(normalize_code) else {
            return unknown;
        };
        return match selected(group(&approve, 2), group(&approve, 3).is_some()) {
            Some(items) => ParsedReply::Approve {
                code,
                items,
                follow_ups: Vec::new(),
            },
            None => ParsedReply::Unrecognized("bad_selection"),
        };
    }
    if let Some(all) = found(&APPROVE_ALL, line) {
        return match group(&all, 1).and_then(normalize_code) {
            Some(code) => ParsedReply::Approve {
                code,
                items: Selection::All,
                follow_ups: Vec::new(),
            },
            None => unknown,
        };
    }
    if let Some(reject) = found(&REJECT, line) {
        let Some(code) = group(&reject, 1).and_then(normalize_code) else {
            return unknown;
        };
        return match selected(group(&reject, 2), group(&reject, 3).is_some()) {
            Some(items) => ParsedReply::Reject {
                code: Some(code),
                items,
            },
            None => ParsedReply::Unrecognized("bad_selection"),
        };
    }
    if let Some(revise) = found(&REVISE, line) {
        return match group(&revise, 1).and_then(normalize_code) {
            Some(code) => ParsedReply::Revise {
                code,
                ordinal: group(&revise, 2)
                    .and_then(|number| number.parse().ok())
                    .unwrap_or(0),
                value: group(&revise, 3).unwrap_or_default().replacen(',', ".", 1),
            },
            None => unknown,
        };
    }
    if matches(&COMMAND, line) {
        return ParsedReply::Unrecognized("missing_code");
    }
    unknown
}

/// The new text of a plain reply: what precedes the first quote, without signature. `None` when it
/// cannot be told apart with certainty.
pub fn extract_new_text(raw: &str) -> Option<String> {
    let quote = [
        &QUOTED, &ON_WROTE, &WROTE, &ORIGINAL, &RULE, &FROM, &FORWARDED,
    ];
    let head = lines(raw)
        .map(trimmed)
        .take_while(|line| !quote.iter().any(|pattern| quotes(pattern, line)))
        .take_while(|line| !matches(&SIGNATURE, line));
    let body: Vec<&str> = head.filter(|line| !line.is_empty()).collect();
    let follows = body.iter().skip(1).all(|line| follow_up(line).is_some());
    (!body.is_empty() && follows).then(|| body.join("\n"))
}

#[derive(Clone, Debug, Default)]
pub struct GmailEvidence {
    pub id: String,
    pub thread_id: String,
    pub label_ids: Vec<String>,
    /// Addresses of the `From` header. More than one invalidates the reply.
    pub from: Vec<String>,
    pub in_reply_to: Vec<String>,
    pub references: Vec<String>,
    pub auto_submitted: Option<String>,
    pub has_attachments: bool,
    pub body_text: String,
}

#[derive(Clone, Debug, Default)]
pub struct GmailBindingView {
    pub account: String,
    pub verified_aliases: Vec<String>,
    pub thread_id: Option<String>,
    pub correlations: Vec<String>,
    pub hub_native_ids: Vec<String>,
}

/// The reply, or the reason it was refused.
pub type Verification = Result<ParsedReply, &'static str>;

/// `SENT` on that message, `From` of the fixed account (an alias only when verified), same thread,
/// `In-Reply-To` or `References` of a `Message-ID` of the outbox, and unambiguous new text.
pub fn verify_gmail_reply(evidence: &GmailEvidence, binding: &GmailBindingView) -> Verification {
    let thread = binding.thread_id.as_deref().filter(|id| !id.is_empty());
    let thread = thread.ok_or("binding_incomplete")?;
    if binding.hub_native_ids.contains(&evidence.id) {
        return Err("hub_message");
    }
    let labelled = |label: &str| evidence.label_ids.iter().any(|one| one == label);
    if !labelled("SENT") || labelled("DRAFT") {
        return Err("not_sent");
    }
    let lower = |address: &str| hub_js::lower(address).into_owned();
    let allowed = std::iter::once(&binding.account).chain(&binding.verified_aliases);
    let [from] = evidence.from.as_slice() else {
        return Err("from");
    };
    if !allowed
        .map(|address| lower(address))
        .any(|one| one == lower(from))
    {
        return Err("from");
    }
    if evidence.thread_id != thread {
        return Err("thread");
    }
    let bare = |id: &str| {
        let id = trimmed(id);
        let id = id.strip_prefix('<').unwrap_or(id);
        id.strip_suffix('>').unwrap_or(id).to_owned()
    };
    let links: Vec<String> = evidence
        .in_reply_to
        .iter()
        .chain(&evidence.references)
        .map(|id| bare(id))
        .collect();
    if !binding
        .correlations
        .iter()
        .any(|id| links.contains(&bare(id)))
    {
        return Err("not_reply");
    }
    let automatic = evidence.auto_submitted.as_deref().unwrap_or_default();
    let automatic = hub_js::lower(trimmed(automatic));
    if !automatic.is_empty() && automatic != "no" {
        return Err("automatic");
    }
    if evidence.has_attachments {
        return Err("attachments");
    }
    let text = extract_new_text(&evidence.body_text).ok_or("ambiguous_text")?;
    Ok(parse_reply(&text))
}

#[derive(Clone, Debug, Default)]
pub struct SlackEvidence {
    pub channel: String,
    pub ts: String,
    pub thread_ts: Option<String>,
    pub user: Option<String>,
    pub team: Option<String>,
    pub bot_id: Option<String>,
    pub app_id: Option<String>,
    pub subtype: Option<String>,
    pub hidden: bool,
    pub edited: bool,
    pub text: String,
}

#[derive(Clone, Debug, Default)]
pub struct SlackBindingView {
    pub channel: Option<String>,
    pub team: Option<String>,
    pub user_id: Option<String>,
    pub delivery_ts: Option<String>,
    pub hub_ts: Vec<String>,
}

/// Fixed direct message, same user and team, a reply in the thread of the delivery, without bot,
/// app, edit, hidden or system subtype.
pub fn verify_slack_reply(evidence: &SlackEvidence, binding: &SlackBindingView) -> Verification {
    fn set(value: &Option<String>) -> Option<&str> {
        value.as_deref().filter(|value| !value.is_empty())
    }
    let (Some(channel), Some(user), Some(team), Some(delivery)) = (
        set(&binding.channel),
        set(&binding.user_id),
        set(&binding.team),
        set(&binding.delivery_ts),
    ) else {
        return Err("binding_incomplete");
    };
    if binding.hub_ts.contains(&evidence.ts) {
        return Err("hub_message");
    }
    if set(&evidence.bot_id).is_some() || set(&evidence.app_id).is_some() {
        return Err("bot");
    }
    if set(&evidence.subtype).is_some() || evidence.hidden {
        return Err("bot");
    }
    if evidence.edited {
        return Err("edited");
    }
    if evidence.channel != channel {
        return Err("channel");
    }
    if evidence.user.as_deref() != Some(user) {
        return Err("user");
    }
    if evidence.team.as_deref() != Some(team) {
        return Err("team");
    }
    if evidence.thread_ts.as_deref() != Some(delivery) || evidence.ts == delivery {
        return Err("not_in_thread");
    }
    Ok(parse_reply(&evidence.text))
}
