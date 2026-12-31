//! The names of who talks, with this crate and with 1.0.3. Needs `node`, `desktop/dist` and the
//! compiled packages. Every name and picture is invented.
#![allow(clippy::unwrap_used, clippy::panic)]

mod common;

use std::io::Write as _;
use std::path::Path;
use std::process::{Command, Stdio};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use common::repository;
use hub_desktop::modules::transcriptions::speakers::label::speaker_label;
use hub_desktop::modules::transcriptions::speakers::reader::{Reader, Unreadable, png};
use hub_desktop::modules::transcriptions::speakers::screens::{Window, from_bgrx, offered};
use hub_desktop::modules::transcriptions::speakers::view::{Frame, Region, Sample, View};
use hub_infer::assets::Asset;
use hub_infer::download::{Mirror, Source};
use hub_infer::model::Shared;
use hub_infer::worker::Program;
use hub_memory::cancel::Cancel;
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
use tokio::net::TcpListener;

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

static LANGUAGES: [Asset; 2] = [
    language("eng.traineddata.gz"),
    language("spa.traineddata.gz"),
];

/// A file whose content is `listo`.
const fn language(name: &'static str) -> Asset {
    Asset {
        name,
        origin: "",
        path: "/language",
        bytes: None,
        sha256: "fee981365e329cbf45bdaecc332777df1aae93ce69e21e223f1bd8b6868f4a95",
    }
}

fn find(folder: &Path, name: &str) -> Option<std::path::PathBuf> {
    std::fs::read_dir(folder).ok()?.flatten().find_map(|entry| {
        let path = entry.path();
        match path.is_dir() {
            true => find(&path, name),
            false => (entry.file_name() == name).then_some(path),
        }
    })
}

/// Serves `listo` on a port of this computer.
async fn serve() -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let served = Arc::new(AtomicUsize::new(0));
    let count = served.clone();
    tokio::spawn(async move {
        loop {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut asked = Vec::new();
            while !asked.ends_with(b"\r\n\r\n") {
                asked.push(stream.read_u8().await.unwrap());
            }
            count.fetch_add(1, Ordering::SeqCst);
            let answer = "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nlisto";
            stream.write_all(answer.as_bytes()).await.unwrap();
        }
    });
    (origin, served)
}

#[tokio::test]
async fn a_picture_is_read_once_its_languages_are_here() {
    let folder = std::env::temp_dir().join(format!("hub-speakers-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&folder).unwrap();
    let (origin, served) = serve().await;
    let shared = Arc::new(Shared {
        program: Program {
            executable: env!("CARGO_BIN_EXE_ocr-stand-in").into(),
            libraries: folder.clone(),
        },
        source: Source {
            client: reqwest::Client::builder().no_proxy().build().unwrap(),
            mirror: Some(Mirror {
                origin,
                model: &[],
                assets: &LANGUAGES,
            }),
        },
        idle: Duration::from_secs(30),
    });
    let reader = Reader::new(&folder, shared.clone());
    let picture = png(&Sample {
        picture: Frame {
            points: vec![255; 4 * 7 * 3],
            width: 7,
            height: 3,
        },
        tile: true,
    })
    .unwrap();
    let says = |lines: &str| std::fs::write(folder.join("lines"), lines).unwrap();
    let never = Cancel::never();

    says("75\tAna López\n74\tBruno Díaz\n90\t12:30\n");
    let name = reader.read(&picture, true, &never).await;
    assert_eq!(name, Ok(Some("Ana López".to_owned())));
    assert_eq!(served.load(Ordering::SeqCst), 2);
    // Without saying that somebody talks, a picture of the whole window names nobody.
    assert_eq!(reader.read(&picture, false, &never).await, Ok(None));
    says("99\tSpeaking: Carla\n");
    let name = reader.read(&picture, false, &never).await;
    assert_eq!(name, Ok(Some("Carla".to_owned())));
    says("74\tSpeaking: Carla\n");
    assert_eq!(reader.read(&picture, false, &never).await, Ok(None));
    says("refuse");
    assert_eq!(reader.read(&picture, true, &never).await, Err(Unreadable));
    let heavy = vec![0; 3_000_001];
    assert_eq!(reader.read(&heavy, true, &never).await, Ok(None));
    let asked = std::fs::read_to_string(folder.join("asked")).unwrap();
    assert_eq!(
        asked,
        "Line 7x3\nSparse 7x3\nSparse 7x3\nSparse 7x3\nLine 7x3\n"
    );
    assert_eq!(served.load(Ordering::SeqCst), 2);

    reader.close().await;

    // A language that changed on disk is not opened.
    let changed = find(&folder, "eng.traineddata.gz").unwrap();
    std::fs::write(changed, "otro").unwrap();
    says("99\tAna\n");
    let another = Reader::new(&folder, shared);
    assert_eq!(another.read(&picture, true, &never).await, Err(Unreadable));
    another.close().await;
    std::fs::remove_dir_all(folder).unwrap();
}

const TITLES: [&str; 14] = [
    "Zoom Meeting",
    "Meet - abc-defg-hij",
    "meet – abc-defg-hij - Chrome",
    "MEET-ABC-DEFG-HIJ",
    "Daily - Google Meet",
    "google  meet",
    "https://meet.google.com/abc",
    "Meet the team",
    "My meet - abc-defg-hij",
    "Meet - abcd-defg-hij",
    "Meet - ab-defg-hij",
    "Teams | Reunión",
    "meetXgoogleXcom",
    "Meet -abc-defg-hij",
];

/// The windows that 1.0.3 does not offer, with the pattern as its source writes it.
#[test]
fn the_windows_offered_are_those_of_1_0_3() {
    let source =
        Path::new(&repository()).join("desktop/src/modules/transcriptions/recorder-window.ts");
    let source = std::fs::read_to_string(source).unwrap();
    let start = source.find(r"/meet\.google\.com|google meet").unwrap();
    let pattern = &source[start..start + source[start..].find(".test(title(source))").unwrap()];
    let script = format!(
        "console.log(JSON.stringify(JSON.parse(process.argv[1]).filter(title => !{pattern}.test(title))))"
    );
    let node = Command::new("node")
        .args(["-e", &script, &json!(TITLES).to_string()])
        .output()
        .unwrap();
    let theirs: Vec<String> = serde_json::from_slice(&node.stdout).unwrap();
    let windows = TITLES.iter().enumerate().map(|(id, title)| Window {
        id: id as u64,
        title: (*title).to_owned(),
    });
    let ours = offered(windows.collect());
    let ours: Vec<String> = ours.into_iter().map(|window| window.title).collect();
    assert_eq!(ours, theirs);
}

#[test]
fn the_points_of_a_window_are_those_of_its_rows() {
    // Two rows of three points, with two bytes after each row that are not read.
    let rows = [
        [1, 2, 3, 0, 4, 5, 6, 0, 7, 8, 9, 0, 99, 99],
        [10, 11, 12, 0, 13, 14, 15, 0, 16, 17, 18, 0, 99, 99],
    ];
    let data = rows.concat();
    let frame = from_bgrx(&data, 3, 2, 14).unwrap();
    assert_eq!((frame.width, frame.height), (3, 2));
    let first: [u8; 12] = [3, 2, 1, 255, 6, 5, 4, 255, 9, 8, 7, 255];
    assert_eq!(frame.points[..12], first);
    assert_eq!(frame.points[12..16], [12, 11, 10, 255]);
    // The last row may end with its last point.
    assert_eq!(from_bgrx(&data[..26], 3, 2, 14), Some(frame));
    assert_eq!(from_bgrx(&data[..25], 3, 2, 14), None);
    assert_eq!(from_bgrx(&data, 3, 2, 11), None);
    assert_eq!(from_bgrx(&data, 0, 2, 14), None);
    assert_eq!(from_bgrx(&data, 3, 0, 14), None);
    // As `x11-speaker-window.py`: one point of each square while the longest side does not fit.
    let wide: Vec<u8> = (0..1921 * 3 * 4)
        .map(|at| u8::try_from(at / 4 % 251).unwrap())
        .collect();
    let frame = from_bgrx(&wide, 1921, 3, 1921 * 4).unwrap();
    assert_eq!((frame.width, frame.height), (961, 2));
    assert_eq!(frame.points[4..8], [2, 2, 2, 255]);
    let below = u8::try_from(2 * 1921 % 251).unwrap();
    assert_eq!(
        frame.points[961 * 4..961 * 4 + 4],
        [below, below, below, 255]
    );
}

/// A marked part is drawn twice as big, with the colors between those of its points.
#[test]
fn a_marked_part_is_drawn_between_its_points_and_kept_in_its_file() {
    let (width, height) = (64, 32);
    let mut points = Vec::new();
    for y in 0..height {
        for x in 0..width {
            points.extend([4 * x, 8 * y, 0, 255].map(|value| u8::try_from(value).unwrap()));
        }
    }
    let frame = Frame {
        points,
        width,
        height,
    };
    let mut view = View::default();
    view.mark(Region {
        x: 0.0,
        y: 0.0,
        width: 1.0,
        height: 1.0,
    });
    let sample = view.inspect(&frame, 1_000).unwrap();
    assert_eq!(
        (sample.picture.width, sample.picture.height),
        (2 * width, 2 * height)
    );
    let mut expected = Vec::new();
    for y in 0..2 * height {
        for x in 0..2 * width {
            let red = (2 * x).saturating_sub(1).min(4 * (width - 1));
            let green = (4 * y).saturating_sub(2).min(8 * (height - 1));
            expected.extend([red, green, 0, 255].map(|value| u8::try_from(value).unwrap()));
        }
    }
    assert!(sample.picture.points == expected);

    let file = png(&sample).unwrap();
    let decoder = ::png::Decoder::new(std::io::Cursor::new(file));
    let mut reader = decoder.read_info().unwrap();
    let mut read = vec![0; reader.output_buffer_size().unwrap()];
    reader.next_frame(&mut read).unwrap();
    assert!(read == expected);
}
