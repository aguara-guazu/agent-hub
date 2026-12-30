//! What a visible native screen says (`chat-tui.ts`). The expressions keep their ECMAScript
//! syntax and flags.

use std::sync::LazyLock;

use regress::Regex;

use crate::Error;

/// A pattern of this module; `None` would leave the screen unrecognized.
type Pattern = LazyLock<Option<Regex>>;

macro_rules! pattern {
    ($name:ident, $source:expr, $flags:expr) => {
        static $name: Pattern = LazyLock::new(|| Regex::with_flags($source, $flags).ok());
    };
}

pattern!(
    INTERRUPT_HINT,
    r"(?:esc|ctrl.?c)\s+(?:to\s+)?(?:interrupt|cancel)|kiro is working",
    "i"
);
pattern!(
    SPINNER_HINT,
    r"^[^\s\p{L}\p{N}⏺❯] [\p{L}\p{M}'’-]+(?: [\p{L}\p{M}'’-]+){0,3}…(?:\s*$| \()",
    "mu"
);
pattern!(
    DIALOG_HINT,
    r"permission (?:requested|required)|allow once|trust this|approve (?:this|once)|do you trust|do you want to proceed|(?:enter|↵)\s+to\s+confirm",
    "i"
);
pattern!(
    STATUS_HINT,
    r"(?<![\p{L}\p{N}_])(?:thinking|working[.…]|confirm(?![\p{L}\p{N}_]))",
    "iu"
);
pattern!(WORD, r"[\p{L}\p{N}]", "u");
pattern!(PROMPT, r"^(\s*❯\s)\S", "");
pattern!(BLANK_PROMPT, r"^\s*❯\s*$", "");
pattern!(
    KIRO,
    r"^\s*›\s+ask a question or describe a task\s*↵?\s*$",
    "i"
);
pattern!(
    CODEX,
    r"^\s*›\s*(?:Ask Codex to do anything|Find and fix a bug in @filename|Explain this codebase|Write tests for @filename|Summarize recent commits|Implement \{feature\}|Improve documentation in @filename)?\s*$",
    "i"
);
pattern!(
    GEMINI,
    r"^[\s│┃]*>\s*(?:Type your message or @path\/to\/file|Type your message|Ask Gemini)?\s*[│┃]?\s*$",
    "i"
);
pattern!(
    OPENCODE,
    r#"^[\s┃│]*(?:Ask anything(?:…|\.\.\.)?(?:\s+".*")?|>)\s*[┃│]?\s*$"#,
    ""
);
pattern!(
    ANTIGRAVITY,
    r"^\s*[›>]\s*(?:Ask anything|Type your message)?\s*$",
    "i"
);
pattern!(
    TERMINAL_REPLY,
    r"\x1bP[^\x1b]*\x1b\\|\x1b\][^\x07\x1b]*(?:\x07|\x1b\\)|\x1b\[(?:\d+(?:;\d+)*R|[?>][\d;]*c|\d*n|\?[\d;]*n|\?[\d;:]*u|\?[\d;]*\$y|[IO])",
    ""
);

fn matches(pattern: &Pattern, text: &str) -> bool {
    pattern
        .as_ref()
        .is_some_and(|pattern| pattern.find(text).is_some())
}

/// The program and arguments of the native interface of a client; the arguments stay opaque.
pub fn tui_invocation(kind: &str, args: &[String]) -> Result<(&'static str, Vec<String>), Error> {
    let command = match kind {
        "claude_code" => "claude",
        "codex_cli" => "codex",
        "kiro" => "kiro-cli",
        "gemini_cli" => "gemini",
        "opencode" => "opencode",
        "antigravity" => "agy",
        _ => {
            return Err(Error(
                "Este cliente no tiene una terminal interactiva.".into(),
            ));
        }
    };
    let mut all: Vec<String> = Vec::new();
    if kind == "kiro" {
        all.extend(["chat".into(), "--tui".into()]);
    }
    all.extend_from_slice(args);
    Ok((command, all))
}

/// A row without the text a client draws itself: with the cursor still at its first column, what
/// follows the prompt is a placeholder or a suggestion.
pub fn without_virtual_text(row: &str, cursor_x: usize, typed: bool) -> String {
    let prompt = PROMPT
        .as_ref()
        .and_then(|pattern| pattern.find(row))
        .and_then(|found| found.group(1))
        .and_then(|group| row.get(group));
    match prompt {
        Some(prompt) if !typed && cursor_x <= prompt.encode_utf16().count() => {
            prompt.trim_end().to_owned()
        }
        _ => row.to_owned(),
    }
}

pub(crate) fn is_blank_prompt(row: &str) -> bool {
    matches(&BLANK_PROMPT, row)
}

/// Whether a chunk of input is only answers or focus events the host terminal sends unprompted.
pub fn is_terminal_reply(text: &str) -> bool {
    let Some(pattern) = TERMINAL_REPLY.as_ref() else {
        return false;
    };
    let mut covered = 0;
    for found in pattern.find_iter(text) {
        if found.start() != covered {
            return false;
        }
        covered = found.end();
    }
    !text.is_empty() && covered == text.len()
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum View {
    Empty,
    Dialog,
    Other,
}

impl View {
    pub fn name(self) -> &'static str {
        match self {
            Self::Empty => "empty",
            Self::Dialog => "dialog",
            Self::Other => "other",
        }
    }
}

/// Positive evidence that the client is working.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Busy {
    Spinner,
    Interrupt,
}

impl Busy {
    pub fn name(self) -> &'static str {
        match self {
            Self::Spinner => "spinner",
            Self::Interrupt => "interrupt",
        }
    }
}

/// `lines.slice(from, to).join('\n')`.
fn joined(lines: &[String], from: usize, to: usize) -> String {
    let to = to.min(lines.len());
    lines.get(from.min(to)..to).unwrap_or_default().join("\n")
}

pub fn busy_hint(lines: &[String], cursor_y: usize) -> Option<Busy> {
    let near = joined(lines, cursor_y.saturating_sub(5), cursor_y + 7);
    if matches(&INTERRUPT_HINT, &near) {
        return Some(Busy::Interrupt);
    }
    let above = joined(lines, cursor_y.saturating_sub(12), cursor_y);
    matches(&SPINNER_HINT, &above).then_some(Busy::Spinner)
}

/// Classifies the visible screen. History is drawn above the composer, so the rows above it only
/// count for interrupt and approval phrases.
pub fn tui_screen(kind: &str, lines: &[String], cursor_y: usize) -> View {
    let footer = joined(lines, cursor_y, cursor_y + 7);
    let dialogs = joined(lines, cursor_y.saturating_sub(5), cursor_y + 7);
    let composer_of = match kind {
        "kiro" => Some(&KIRO),
        "codex_cli" => Some(&CODEX),
        "claude_code" => Some(&BLANK_PROMPT),
        "gemini_cli" => Some(&GEMINI),
        "opencode" => Some(&OPENCODE),
        "antigravity" => Some(&ANTIGRAVITY),
        _ => None,
    };
    // A neighbouring row only counts when the cursor row holds no text: otherwise it continues a
    // draft of several lines.
    let blank = !matches(&WORD, lines.get(cursor_y).map_or("", String::as_str));
    let composer = composer_of.is_some_and(|pattern| {
        lines.iter().enumerate().any(|(index, line)| {
            (index == cursor_y || (blank && index.abs_diff(cursor_y) == 1))
                && matches(pattern, line)
        })
    });
    if matches(&DIALOG_HINT, &dialogs) {
        View::Dialog
    } else if composer && busy_hint(lines, cursor_y).is_none() && !matches(&STATUS_HINT, &footer) {
        View::Empty
    } else {
        View::Other
    }
}

/// Longest a submitted turn may go without the native interface showing a busy screen.
pub const TURN_ACK_MS: i64 = 10_000;
/// How long the composer must stay empty before a turn that showed a busy screen is over.
pub const TURN_SETTLE_MS: i64 = 2_000;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Turn {
    pub pending: bool,
    pub busy: Option<Busy>,
    pub since: i64,
    pub empty_since: Option<i64>,
}

impl Turn {
    pub fn start(now: i64) -> Self {
        Self {
            pending: true,
            since: now,
            ..Self::default()
        }
    }

    /// A turn closes when the composer stayed empty after evidence of work; without it, after
    /// [`TURN_ACK_MS`].
    pub fn advance(self, empty: bool, busy: Option<Busy>, quiet: bool, now: i64) -> Self {
        if !self.pending {
            return self;
        }
        let seen = self.busy.or(busy);
        if !empty {
            return Self {
                busy: seen,
                empty_since: None,
                ..self
            };
        }
        let empty_since = self.empty_since.unwrap_or(now);
        let settled = match seen {
            Some(_) => now - empty_since >= TURN_SETTLE_MS,
            None => now - self.since >= TURN_ACK_MS,
        };
        if quiet && settled {
            return Self {
                since: self.since,
                ..Self::default()
            };
        }
        Self {
            busy: seen,
            empty_since: Some(empty_since),
            ..self
        }
    }
}

/// The event that reports the visible state to the Hub. A dialog keeps its `Interrupt` while it
/// stays on screen: quietness only gates the first report.
pub fn state_event(
    ready: bool,
    view: View,
    quiet: bool,
    pending: bool,
    reported: &str,
) -> Option<&'static str> {
    if ready {
        Some("Stop")
    } else if view == View::Dialog && (quiet || reported == "Interrupt") {
        Some("Interrupt")
    } else {
        (pending && reported != "UserPromptSubmit").then_some("HubPromptSubmit")
    }
}
