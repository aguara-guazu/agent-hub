//! Transcripts and names made of random pieces, against 1.0.3. Needs `node` and the compiled
//! packages.
#![allow(clippy::unwrap_used)]

mod common;

use std::path::Path;
use std::process::Command;
use std::time::{Duration, Instant};

use common::Dice;
use hub_js::{JsValue, stringify};
use hub_memory::connectors::jira_settings::site_url;
use hub_memory::projects::people::{
    Known, is_placeholder, name_tokens, names_compatible, normalize_name,
};
use hub_memory::transcriptions::transcript::{Part, parse_transcript, split_text};
use serde_json::{Value, json};

const LINES: &[&str] = &[
    "\n",
    "\n\n",
    "\r\n",
    "\r",
    "\u{2028}",
    " ",
    "\t",
    "\u{a0}",
    "\u{feff}",
    "WEBVTT",
    "WEBVTT - título",
    "NOTE algo",
    "STYLE",
    "1",
    "2",
    "00:00:01.000 --> 00:00:02,500",
    "00:03.250 --> 00:04.000",
    "1:02:03,004 --> 1:02:04.005 align:start",
    "00:00:01 --> 00:00:02",
    "99:99.999 --> 0:0",
    "-->",
    "<v Ana Pérez>",
    "<v.alto Luis>",
    "</v>",
    "<b>",
    "</b>",
    "<i",
    "<",
    ">",
    "<v",
    "<v ",
    "1:",
    ":1",
    " --",
    "\u{2029}",
    "\u{2003}",
    "<00:00:01.000>",
    "&amp;",
    "&lt;b&gt;",
    "&nbsp;",
    "Ana:",
    "Ana Pérez: ",
    " Luis : ",
    "[10:05]",
    "[10:05:06] ",
    "10:06",
    "(00:01:02)",
    "- ",
    "• ",
    "Speaker 1:",
    "hola",
    "a todos",
    "sí: claro",
    "http://x: y",
    "solo:pegado",
    "😀",
    "e\u{301}",
    "áéí",
    "Participante con un nombre muy muy muy muy muy muy muy muy muy largo que no termina: x",
    "una frase bastante larga que obliga a cortar en algún punto del texto",
    ".",
    ",",
    ":",
    "ﬁn",
    "İ",
];
const NAMES: &[&str] = &[
    "Ana",
    "ana",
    "ANA",
    "Pérez",
    "Perez",
    "P.",
    "p",
    "Gómez-Ruiz",
    "de",
    "la",
    "Dr.",
    "María",
    "Maria",
    "José",
    "İpek",
    "ß",
    "Ñandú",
    "ﬁ",
    "Sin",
    "identificar",
    "Desconocido",
    "Participante",
    "1",
    "2",
    "speaker",
    "Speaker 1",
    "(Empresa)",
    "@",
    "_",
    "'",
    "’",
    "O'Neil",
    "",
    "李",
    "👩‍💻",
    "unknown",
];
const SITES: &[&str] = &[
    "https://",
    "http://",
    "HTTPS://",
    "uno",
    ".atlassian.net",
    ".ATLASSIAN.net",
    "/",
    "/browse/X-1",
    "?a=1",
    "#b",
    ":443",
    ":8443",
    "a@",
    "a:b@",
    " ",
    ".",
    "ñ",
    "evil.com",
    "malo-atlassian.net",
    "\\",
    "%2e",
    "",
];

fn parts(parts: &[Part]) -> JsValue {
    JsValue::Array(parts.iter().map(Part::value).collect())
}

#[test]
fn transcripts_and_names_are_read_like_1_0_3() {
    let mut dice = Dice(0x5EED_CAFE);
    let mut transcripts = Vec::new();
    let mut names = Vec::new();
    for _ in 0..6000 {
        let between = ["", "", " ", "\n"][dice.roll(4)];
        transcripts.push(dice.text(LINES, 24, between));
        let emails = [
            None,
            Some("ana@example.com"),
            Some("ANA@example.com"),
            Some("a@b.co"),
            Some(""),
        ];
        names.push((
            dice.text(NAMES, 4, " "),
            dice.text(NAMES, 4, " "),
            emails[dice.roll(emails.len())],
            emails[dice.roll(emails.len())],
        ));
    }
    let sites: Vec<String> = (0..12000).map(|_| dice.text(SITES, 6, "")).collect();
    let cases = json!({ "transcripts": transcripts, "names": names, "sites": sites });
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    let file = std::env::temp_dir().join(format!("hub-memory-text-{}.json", std::process::id()));
    std::fs::write(&file, cases.to_string()).unwrap();
    let output = Command::new("node")
        .arg(manifest.join("tests/fixtures/text-reference.mjs"))
        .arg(&file)
        .env("REPOSITORY", env!("AGENTHUB_REFERENCE"))
        .output()
        .unwrap();
    std::fs::remove_file(&file).unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let expected = hub_js::parse(&String::from_utf8(output.stdout).unwrap()).unwrap();
    let theirs = |kind: &str| match expected.get(kind) {
        Some(JsValue::Array(answers)) => answers.clone(),
        _ => Vec::new(),
    };

    let mut different = Vec::new();
    let mut compare = |case: &dyn std::fmt::Debug, ours: JsValue, theirs: &JsValue| {
        let (ours, theirs) = (stringify(&ours), stringify(theirs));
        if ours != theirs {
            different.push(format!("{case:?}\n  here  {ours}\n  1.0.3 {theirs}"));
        }
    };
    for (text, theirs) in transcripts.iter().zip(&theirs("transcripts")) {
        let ours = vec![parts(&parse_transcript(text)), parts(&split_text(text, 40))];
        compare(text, JsValue::Array(ours), theirs);
    }
    let (mut compatible, mut related) = (0, 0);
    for (case, theirs) in names.iter().zip(&theirs("names")) {
        let (a, b, email, other) = case;
        let same = names_compatible(a, b);
        let near = Known::new(a, *email).is_related(&Known::new(b, *other));
        compatible += usize::from(same);
        related += usize::from(near);
        let ours: Value = json!([
            normalize_name(a),
            name_tokens(a),
            is_placeholder(a),
            same,
            near
        ]);
        compare(case, JsValue::from(&ours), theirs);
    }
    let mut accepted = 0;
    for (site, theirs) in sites.iter().zip(&theirs("sites")) {
        let ours = site_url(&JsValue::String(site.as_str().into())).ok();
        accepted += usize::from(ours.is_some());
        compare(
            site,
            ours.map_or(JsValue::Null, |url| JsValue::String(url.as_str().into())),
            theirs,
        );
    }
    let shown = different.iter().take(12).cloned().collect::<Vec<_>>();
    assert!(
        different.is_empty(),
        "{}\n{}",
        different.len(),
        shown.join("\n")
    );
    assert!(
        compatible > 100 && related > 100 && accepted > 50,
        "{compatible} {related} {accepted}"
    );
}

/// Far more than reading any of these once takes, and far less than reading it from every place.
const ONCE: Duration = Duration::from_secs(10);

#[test]
fn captions_made_to_be_read_again_and_again_are_read_once() {
    let many = |unit: &str| unit.repeat(100_000 / unit.len());
    let caption = "00:00.000 --> 00:01.000\n";
    let from = Instant::now();
    for text in [
        format!("{caption}{}", many("<")),
        format!("{caption}{}", many("<v ")),
        format!("x -->\n{}", many("1")),
        format!("x -->\n{}", many("1:")),
    ] {
        parse_transcript(&text);
        assert!(from.elapsed() < ONCE, "{:?}", &text[..40]);
    }
}

#[test]
fn blank_lines_without_end_are_read_once() {
    let from = Instant::now();
    split_text(&" \n".repeat(200_000), 4_000);
    assert!(from.elapsed() < ONCE);
}
