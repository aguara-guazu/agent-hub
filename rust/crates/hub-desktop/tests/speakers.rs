//! The names of who talks, with this crate and with 1.0.3. Needs `node`, `desktop/dist` and the
//! compiled packages. Every name and picture is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};

use common::repository;
use hub_desktop::modules::transcriptions::speakers::label::speaker_label;
use hub_desktop::modules::transcriptions::speakers::view::{Frame, Region, View};
use serde_json::{Value, json};

const LINES: [&str; 41] = [
    "Ana López",
    "  Bruno Díaz  ",
    "Speaking: Ana López",
    "active speaker： Carla",
    "HABLANDO : dani",
    "Orador activo: Éva O’Neil",
    "Ana is speaking",
    "Ana López está hablando!",
    "Ana ESTÁ HABLANDO.",
    "Ana is speaking?",
    "you",
    "You are muted",
    "Tú",
    "tú ",
    "Vos",
    "me",
    "Mel",
    "Unknown",
    "Anónimo",
    "chat",
    "Chatarra",
    "Participants (3)",
    "Speaker view",
    "A",
    "Ab",
    "R2D2",
    "J. R. R. Tolkien",
    "one two three four five six",
    "one two three four five six seven",
    "Ana  -  López",
    "ana@x.test",
    "",
    "李 雷",
    "Speaking:",
    "speaking: you",
    "Zoë",
    "-Ana",
    "a\u{301}lvaro",
    "Speaking: Ana is speaking",
    "Ana\u{a0}López\r",
    "Compartir pantalla",
];

fn labels() -> Vec<(String, bool)> {
    let mut cases = Vec::new();
    for tile in [false, true] {
        for one in LINES {
            cases.push((one.to_owned(), tile));
            for other in [
                "Speaking: Ana López",
                "Bruno Díaz",
                "12:30",
                "Ana López\nAna López",
            ] {
                cases.push((format!("{one}\n{other}"), tile));
                cases.push((format!("{other}\r\n{one}"), tile));
            }
        }
        for long in [79, 80, 81] {
            cases.push(("a".repeat(long), tile));
        }
    }
    cases
}

fn pictures() -> Value {
    json!([
        { "width": 640, "height": 360, "tile": null, "shade": 20 },
        { "width": 640, "height": 360, "tile": [40, 30, 300, 200], "shade": 20 },
        { "width": 640, "height": 360, "tile": [40, 30, 300, 200], "shade": 90 },
        { "width": 900, "height": 500, "tile": [500, 200, 390, 290], "shade": 10 },
        { "width": 900, "height": 500, "tile": null, "shade": 200 },
        { "width": 1800, "height": 1000, "tile": [200, 100, 900, 600], "shade": 30 },
    ])
}

fn frame(of: &Value) -> Frame {
    let number = |key: &str| usize::try_from(of[key].as_u64().unwrap()).unwrap();
    let (width, height, shade) = (number("width"), number("height"), number("shade"));
    let mut points = vec![0; 4 * width * height];
    let mut put = |x: usize, y: usize, color: [usize; 4]| {
        let at = 4 * (y * width + x);
        for (band, value) in color.into_iter().enumerate() {
            points[at + band] = u8::try_from(value).unwrap();
        }
    };
    for y in 0..height {
        for x in 0..width {
            put(x, y, [shade, shade, shade, 255]);
        }
    }
    if let Some(tile) = of["tile"].as_array() {
        let side = |at: usize| usize::try_from(tile[at].as_u64().unwrap()).unwrap();
        let (left, top, wide, tall) = (side(0), side(1), side(2), side(3));
        for y in top..top + tall {
            for x in left..left + wide {
                let edge =
                    x < left + 3 || x >= left + wide - 3 || y < top + 3 || y >= top + tall - 3;
                match edge {
                    true => put(x, y, [40, 180, 250, 255]),
                    false => put(
                        x,
                        y,
                        [(x * 7 + y * 3 + shade) % 60, (x + y) % 60, shade % 60, 255],
                    ),
                }
            }
        }
    }
    Frame {
        points,
        width,
        height,
    }
}

fn steps() -> Vec<Value> {
    let sample = |level: f64, now: i64, shown: usize| json!(["sample", level, now, shown]);
    let mut steps = vec![
        sample(0.0, 1_000, 0),
        sample(0.001, 2_000, 0),
        sample(0.5, 3_000, 0),
        sample(0.5, 3_899, 1),
        sample(0.5, 3_900, 1),
        sample(0.5, 4_800, 1),
        sample(0.5, 5_700, 2),
        sample(0.0, 5_800, 2),
        sample(0.5, 5_849, 2),
        sample(0.0, 5_900, 2),
        sample(0.5, 5_950, 2),
        sample(0.5, 6_850, 2),
        sample(0.5, 15_949, 2),
        sample(0.5, 16_849, 2),
        sample(0.5, 17_749, 3),
        sample(0.5, 18_649, 4),
        sample(0.5, 19_549, 5),
        json!(["stop"]),
        sample(0.5, 20_449, 5),
        json!(["mark", 0.1, 0.2, 0.3, 0.1]),
        sample(0.5, 21_349, 1),
        sample(0.5, 22_249, 1),
        sample(0.5, 23_149, 5),
        json!(["mark", 0.0, 0.0, 1.0, 0.35]),
        sample(0.5, 24_049, 5),
        json!(["stop"]),
        sample(0.5, 24_099, 5),
    ];
    steps.extend((0..40).map(|n| {
        sample(
            f64::from(n % 3) * 0.01,
            30_000 + i64::from(n) * 317,
            1 + (n as usize / 7) % 3,
        )
    }));
    // The same picture just before and just after it is read again.
    steps.extend([
        json!(["stop"]),
        sample(0.5, 50_000, 0),
        sample(0.5, 59_500, 0),
        sample(0.5, 60_400, 0),
        json!(["stop"]),
        sample(0.5, 60_600, 0),
        json!(["mark", 0.1, 0.1, 0.2, 0.2]),
        sample(0.5, 61_500, 0),
    ]);
    steps
}

fn reference(input: &Value) -> Value {
    let mut node = Command::new("node");
    node.arg(Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/speakers-reference.mjs"))
        .env("REPOSITORY", repository())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::inherit());
    let mut node = node.spawn().unwrap();
    node.stdin
        .take()
        .unwrap()
        .write_all(input.to_string().as_bytes())
        .unwrap();
    let done = node.wait_with_output().unwrap();
    assert!(done.status.success(), "the reference failed");
    serde_json::from_slice(&done.stdout).unwrap()
}

/// What the reading of a step is, with the sides of what was drawn last.
fn told(steps: &[Value], pictures: &Value) -> Vec<Value> {
    let frames: Vec<Frame> = pictures.as_array().unwrap().iter().map(frame).collect();
    let mut view = View::default();
    let mut told = Vec::new();
    for step in steps {
        let part = |at: usize| step[at].as_f64().unwrap();
        match step[0].as_str().unwrap() {
            "sample" => {
                let now = step[2].as_i64().unwrap();
                let taken = view.heard(part(1), now, true);
                let shown = usize::try_from(step[3].as_u64().unwrap()).unwrap();
                let sample = taken.then(|| view.inspect(&frames[shown], now)).flatten();
                let sides = sample
                    .as_ref()
                    .map(|sample| json!([sample.picture.width, sample.picture.height]));
                let sent = sample.map(|sample| json!([now, sample.tile]));
                told.push(json!({ "taken": taken, "sides": sides, "sent": sent.into_iter().collect::<Vec<_>>() }));
            }
            "mark" => view.mark(Region {
                x: part(1),
                y: part(2),
                width: part(3),
                height: part(4),
            }),
            _ => view.stop(),
        }
    }
    told
}

#[test]
fn a_label_and_its_samples_are_those_of_1_0_3() {
    let labels = labels();
    let (steps, pictures) = (steps(), pictures());
    let theirs = reference(&json!({ "labels": labels, "steps": steps, "pictures": pictures }));
    for (at, (text, tile)) in labels.iter().enumerate() {
        let ours = json!(speaker_label(text, *tile));
        assert_eq!(ours, theirs["labels"][at], "{text:?} {tile}");
    }
    let ours = told(&steps, &pictures);
    let theirs = theirs["told"].as_array().unwrap();
    assert_eq!(ours.len(), theirs.len());
    for (at, (ours, theirs)) in ours.iter().zip(theirs).enumerate() {
        assert_eq!(ours["taken"], theirs["taken"], "sample {at}");
        assert_eq!(ours["sent"], theirs["sent"], "sample {at}");
        if ours["sent"] != json!([]) {
            let drawn = &theirs["drawn"];
            assert_eq!(ours["sides"], json!([drawn[4], drawn[5]]), "sample {at}");
        }
    }
}
