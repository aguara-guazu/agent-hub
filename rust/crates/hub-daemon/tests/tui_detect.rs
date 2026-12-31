//! The screen detection of the native interfaces against 1.0.3: the same rows and the same bytes
//! must give the same decision. Needs `node` and `packages/daemon/dist`.

#![allow(clippy::unwrap_used)]

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};

use hub_daemon::chat::tui::detect::{
    Busy, Turn, View, busy_hint, is_terminal_reply, state_event, tui_invocation, tui_screen,
    without_virtual_text,
};
use hub_daemon::chat::tui::screen::Screen;
use serde_json::{Value, json};

const KINDS: [&str; 7] = [
    "claude_code",
    "codex_cli",
    "kiro",
    "gemini_cli",
    "opencode",
    "antigravity",
    "other",
];

/// Rows that exercise every pattern, and near misses of each.
const ROWS: &[&str] = &[
    "",
    "❯",
    "❯\u{a0}",
    "  ❯  ",
    "❯ borrador",
    "  ❯ mensaje en cola",
    "›",
    "› ",
    "› Ask Codex to do anything",
    "› ask codex to do anything  ",
    "› Implement {feature}",
    "› Implement feature",
    "›  ask a question or describe a task ↵",
    "› ask a question or describe a task",
    "› un borrador",
    "> ",
    "│ > Type your message or @path/to/file   │",
    "┃ > Ask Gemini ┃",
    "> revisar",
    "┃  Ask anything… \"What is the tech stack?\"",
    "  Ask anything...",
    "Ask anything con este borrador",
    "┃ >",
    "Type your message",
    "> Ask anything",
    "  segunda línea",
    "Permission required: allow once?",
    "permission REQUESTED",
    " Do you want to proceed?",
    "Do you trust this folder",
    "Approve once",
    "Press enter to confirm",
    "↵ to confirm",
    "esc to interrupt",
    "  ⏵⏵ bypass · esc to interrupt",
    "Ctrl+C to cancel",
    "ctrlc interrupt",
    "Kiro is working",
    "Esc to cancel · Tab to amend",
    "Thinking… working.",
    "Confirmá antes de seguir",
    "confirm",
    "confirmé",
    "reconfirm",
    "working…",
    "working",
    "overthinking",
    "áthinking",
    "✻ Pondering…",
    "✢ Transmuting… ",
    "✳ Nucleating… (2s · thinking with medium effort)",
    "✶ Cooking up something… (1s)",
    "✶ Cooking up something really big now… (1s)",
    "  ✢ Transmuting… ",
    "⏺ Resumen: ✽ Incubating… luego sigue",
    "✻ Brewed for 5s · done 2:24 PM",
    "✻ Cogitated for 1m 0s",
    "· Análisis-d'ámbito…",
    "a Pondering…",
    "❯ Pondering…",
    "⏺ Pondering…",
    "✻ Pondering… y sigue",
    "────────────",
    "‎ſ esc to interrupt",
    "Implement {feature}",
    "日本語のテキスト",
    "🙂 Pondering…",
];

/// A repeatable sequence of picks.
struct Picks(u64);

impl Picks {
    fn next(&mut self, below: usize) -> usize {
        self.0 = self
            .0
            .wrapping_mul(6_364_136_223_846_793_005)
            .wrapping_add(1);
        usize::try_from(self.0 >> 33).unwrap() % below
    }
}

fn screens() -> Vec<Value> {
    let mut picks = Picks(7);
    let mut all = Vec::new();
    for kind in KINDS {
        // Each row alone under the cursor, and then random neighbourhoods.
        for row in ROWS {
            all.push(json!({ "kind": kind, "lines": [row], "y": 0 }));
            all.push(json!({ "kind": kind, "lines": ["", row, ""], "y": 0 }));
        }
        for _ in 0..600 {
            let height = 1 + picks.next(24);
            let lines: Vec<&str> = (0..height)
                .map(|_| {
                    let filled = picks.next(3) == 0;
                    if filled {
                        ROWS[picks.next(ROWS.len())]
                    } else {
                        ""
                    }
                })
                .collect();
            all.push(json!({ "kind": kind, "lines": lines, "y": picks.next(height + 1) }));
        }
    }
    all
}

/// Byte streams as the interfaces write them: placeholders, pastes, alternate screen, scroll
/// regions, wide characters, resizes and sequences cut between two reads.
fn streams() -> Vec<Value> {
    let dim = |text: &str| format!("\x1b[2m{text}\x1b[22m");
    let top = "\r\n\r\n\r\n\r\n";
    let rule = "─".repeat(30);
    let mut bodies: Vec<Vec<String>> = vec![
        vec![format!(
            "{top}❯\u{a0}{}\x1b[3G",
            dim("Try \"fix the build\"")
        )],
        vec![format!("{top}❯\u{a0}{}", dim("Try \"how does it work?\""))],
        vec![format!("{top}❯\u{a0}Try borrador escrito")],
        vec![format!("{top}❯\u{a0}hola {}", dim("sugerencia"))],
        vec![format!("{top}❯\u{a0}Try \"no dim\"\x1b[3G")],
        vec![format!("{top}❯\u{a0}Trabajá\x1b[1Csolo")],
        vec![format!("{top}❯ \x1b[200~pegado\x1b[201~")],
        vec![format!(
            "shell$ claude\r\n\x1b[?1049h\x1b[H{rule}\r\n❯ \r\n{rule}\x1b[2;3H"
        )],
        vec![String::from("\x1b[?1049hbefore\x1b[?1049l\r\n❯ ")],
        vec![String::from(
            "one\r\ntwo\r\n\x1b[2;4r\x1b[4;1H\n\n❯ \x1b[r\x1b[4;3H",
        )],
        vec![String::from("› Ask Codex to do anything\x1b[1G\x1b[2C")],
        vec![format!(
            "\x1b[2J\x1b[H\x1b[5;1H› {}\x1b[5;3H",
            dim("Summarize recent commits")
        )],
        vec![String::from("❯ 日本語のテキスト")],
        vec![String::from("✻ Pondering…\r\n\r\n❯ ")],
        vec![String::from(
            "✻ Pondering…\r\x1b[2K✻ Brewed for 5s\r\n\r\n❯ ",
        )],
        vec![format!("\x1b[?2026h{top}❯ \x1b[?2026l")],
        vec![format!("\x1b[?2026h{top}❯ sin cierre")],
        vec![String::from(
            " Do you want to proceed?\r\n ❯ 1. Yes\r\n   2. No",
        )],
        vec![format!("{top}❯ borrador\x1b[2K\r❯ ")],
        vec![format!("{top}❯ borrador\x1b[3G\x1b[K")],
        vec![format!("{top}❯ abc\x08\x08\x08\x1b[P\x1b[P\x1b[P")],
        vec![format!("{}\r\n❯ ", "x".repeat(95))],
        vec![format!(
            "┃  Ask anything… \"{}\"\r\n┃\r\n┃  Build\x1b[1;4H",
            "stack"
        )],
        vec![
            "\x1b[2".into(),
            "m❯\u{a0}".into(),
            "Try\x1b[22".into(),
            "m\x1b[3G".into(),
        ],
        vec!["\x1b]0;title".into(), "\x07❯ ".into()],
        vec![
            format!("{top}❯ "),
            "\x1b[1;1H\x1b[2K".into(),
            "✳ Nucleating… (2s)\x1b[5;3H".into(),
        ],
    ];
    // Line editing and scrolling, whose interpretation differs between emulators.
    for operation in [
        "\x1b[1L",
        "\x1b[1M",
        "\x1b[1J",
        "\x1b[0J",
        "\x1b[1K",
        "\x1b[S",
        "\x1b[T",
        "\x1b[2A",
        "\x1bM",
        "\x1b7\x1b[H\x1b8",
        "\x1b[s\x1b[H\x1b[u",
        "\x1b[3X",
        "\x1b[2@",
    ] {
        bodies.push(vec![
            String::from("uno\r\ndos\r\n✻ Pondering…\r\n❯ texto\x1b[3G"),
            operation.into(),
        ]);
        bodies.push(vec![
            String::from("uno\r\ndos\r\n\r\n❯ \r\ntres\x1b[4;3H"),
            operation.into(),
        ]);
    }
    let mut all = Vec::new();
    for kind in KINDS.iter().take(6) {
        for chunks in &bodies {
            for (cols, rows) in [(80, 24), (30, 8)] {
                for typed in [false, true] {
                    let chunks: Vec<Value> =
                        chunks.iter().map(|text| json!({ "text": text })).collect();
                    all.push(json!({ "kind": kind, "cols": cols, "rows": rows,
                        "typed": typed, "chunks": chunks }));
                }
            }
        }
        for size in [[20, 8], [100, 8], [80, 3], [80, 30]] {
            let chunks = json!([{ "text": format!("{rule}\r\n❯ \r\n{rule}\x1b[2;3H") },
                { "resize": size }, { "text": "" }]);
            all.push(json!({ "kind": kind, "cols": 80, "rows": 8, "typed": false,
                "chunks": chunks }));
        }
    }
    all
}

fn turns() -> Vec<Vec<Value>> {
    let mut picks = Picks(11);
    (0..300)
        .map(|_| {
            let mut now = 1000;
            (0..20)
                .map(|index| {
                    now += [10, 500, 1999, 2000, 9000, 10_000][picks.next(6)];
                    if index == 0 || picks.next(9) == 0 {
                        return json!({ "start": now });
                    }
                    let busy = [None, Some("spinner"), Some("interrupt")][picks.next(3)];
                    json!({ "empty": picks.next(3) > 0, "busy": busy,
                        "quiet": picks.next(3) > 0, "now": now })
                })
                .collect()
        })
        .collect()
}

fn events() -> Vec<Value> {
    let mut all = Vec::new();
    for bits in 0..8 {
        for view in ["empty", "dialog", "other"] {
            for reported in [
                "",
                "Stop",
                "Interrupt",
                "UserPromptSubmit",
                "HubPromptSubmit",
            ] {
                all.push(json!([
                    bits & 1 > 0,
                    view,
                    bits & 2 > 0,
                    bits & 4 > 0,
                    reported
                ]));
            }
        }
    }
    all
}

const REPLIES: &[&str] = &[
    "\x1bP>|xterm.js(6.0.0)\x1b\\",
    "\x1b[?0u",
    "\x1b[?2026;2$y",
    "\x1b[?1;2c",
    "\x1b[>0;276;0c",
    "\x1b[24;80R",
    "\x1b[0n",
    "\x1b[I",
    "\x1b[O",
    "\x1b]11;rgb:0000/0000/0000\x07",
    "\x1b]7501;?:states=idle\x1b\\\x1b[?1;2c",
    "",
    "h",
    "hola",
    "\r",
    "\x1b[A",
    "\x1b[97;5u",
    "\x1b[?0uhola",
    "a\x1b[I",
    "\x1b[I\x1b[O",
    "\x1b[200~texto\x1b[201~",
    "\x1b",
];

fn virtual_rows() -> Vec<Value> {
    let mut all = Vec::new();
    for row in [
        "❯\u{a0}Try \"x\"",
        "  ❯ hola",
        "❯\u{a0}",
        "❯",
        "texto",
        "❯ 🙂",
        "x ❯ y",
    ] {
        for x in [0, 1, 2, 3, 4, 5, 27] {
            for typed in [false, true] {
                all.push(json!([row, x, typed]));
            }
        }
    }
    all
}

fn busy(value: &Value) -> Option<Busy> {
    match value.as_str()? {
        "spinner" => Some(Busy::Spinner),
        _ => Some(Busy::Interrupt),
    }
}

fn view(name: &str) -> View {
    match name {
        "empty" => View::Empty,
        "dialog" => View::Dialog,
        _ => View::Other,
    }
}

fn strings(value: &Value) -> Vec<String> {
    value
        .as_array()
        .unwrap()
        .iter()
        .map(|item| item.as_str().unwrap().to_owned())
        .collect()
}

fn index(value: &Value) -> usize {
    usize::try_from(value.as_u64().unwrap()).unwrap()
}

fn paint(case: &Value) -> Value {
    let size = |value: &Value| u16::try_from(value.as_u64().unwrap()).unwrap();
    let mut screen = Screen::new(size(&case["cols"]), size(&case["rows"]));
    for chunk in case["chunks"].as_array().unwrap() {
        match chunk.get("resize") {
            Some(to) => screen.resize(size(&to[0]), size(&to[1])),
            None => screen.write(chunk["text"].as_str().unwrap().as_bytes()),
        }
    }
    let kind = case["kind"].as_str().unwrap();
    let lines = screen.lines(kind, case["typed"].as_bool().unwrap());
    let (x, y) = screen.cursor();
    json!({ "view": tui_screen(kind, &lines, y).name(), "busy": busy_hint(&lines, y).map(Busy::name),
        "cursor": [x, y], "lines": lines.iter().map(|line| line.trim_end()).collect::<Vec<_>>() })
}

#[test]
fn the_screens_decide_as_in_1_0_3() {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let invocations: Vec<Value> = KINDS
        .iter()
        .map(|kind| json!([kind, ["--resume", "a b"]]))
        .collect();
    let cases = json!({ "screens": screens(), "streams": streams(), "turns": turns(),
        "events": events(), "replies": REPLIES, "virtual": virtual_rows(),
        "invocations": invocations });
    let mut reference = Command::new("node")
        .arg(manifest.join("tests/fixtures/tui-reference.mjs"))
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let written = reference
        .stdin
        .take()
        .unwrap()
        .write_all(cases.to_string().as_bytes());
    let output = reference.wait_with_output().unwrap();
    let expected: Value = serde_json::from_slice(&output.stdout)
        .unwrap_or_else(|_| unreachable!("{}", String::from_utf8_lossy(&output.stderr)));
    written.unwrap();

    for (number, case) in cases["screens"].as_array().unwrap().iter().enumerate() {
        let (kind, lines, y) = (
            case["kind"].as_str().unwrap(),
            strings(&case["lines"]),
            index(&case["y"]),
        );
        let found = json!([
            tui_screen(kind, &lines, y).name(),
            busy_hint(&lines, y).map(Busy::name)
        ]);
        assert_eq!(found, expected["screens"][number], "{case}");
    }

    let mut decisions = Vec::new();
    for (number, case) in cases["streams"].as_array().unwrap().iter().enumerate() {
        let found = paint(case);
        let wanted = &expected["painted"][number];
        if found["view"] != wanted["view"] || found["busy"] != wanted["busy"] {
            decisions.push(format!("{case}\n  rust {found}\n  1.0.3 {wanted}"));
        }
    }
    assert!(decisions.is_empty(), "{}", decisions.join("\n"));

    for (number, steps) in cases["turns"].as_array().unwrap().iter().enumerate() {
        let mut turn = Turn::default();
        for (step, at) in steps.as_array().unwrap().iter().zip(0..) {
            turn = match step.get("start") {
                Some(now) => Turn::start(now.as_i64().unwrap()),
                None => turn.advance(
                    step["empty"].as_bool().unwrap(),
                    busy(&step["busy"]),
                    step["quiet"].as_bool().unwrap(),
                    step["now"].as_i64().unwrap(),
                ),
            };
            let found = json!({ "pending": turn.pending, "busyBy": turn.busy.map(Busy::name),
                "since": turn.since, "emptySince": turn.empty_since });
            assert_eq!(
                found, expected["turns"][number][at],
                "turn {number} step {at}"
            );
        }
    }
    for (number, case) in cases["events"].as_array().unwrap().iter().enumerate() {
        let flag = |at: usize| case[at].as_bool().unwrap();
        let found = state_event(
            flag(0),
            view(case[1].as_str().unwrap()),
            flag(2),
            flag(3),
            case[4].as_str().unwrap(),
        );
        assert_eq!(
            json!(found.unwrap_or("")),
            expected["events"][number],
            "{case}"
        );
    }
    for (number, text) in REPLIES.iter().enumerate() {
        assert_eq!(
            json!(is_terminal_reply(text)),
            expected["replies"][number],
            "{text:?}"
        );
    }
    for (number, case) in cases["virtual"].as_array().unwrap().iter().enumerate() {
        let found = without_virtual_text(
            case[0].as_str().unwrap(),
            index(&case[1]),
            case[2].as_bool().unwrap(),
        );
        assert_eq!(json!(found), expected["virtual"][number], "{case}");
    }
    for (number, kind) in KINDS.iter().enumerate() {
        let args = ["--resume".to_owned(), "a b".to_owned()];
        let found = match tui_invocation(kind, &args) {
            Ok((command, args)) => json!({ "command": command, "args": args }),
            Err(error) => json!(error.0),
        };
        assert_eq!(found, expected["invocations"][number], "{kind}");
    }
}
