//! A model that says how many times it was started and does what `orders` in its folder tells.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{BufReader, stdin, stdout};
use std::path::PathBuf;
use std::time::Duration;

use hub_infer::wire::{
    Ask, Part, Phrase, Reading, Told, doubles, floats, read, read_doubles, write,
};

fn main() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let [role, libraries, model] = arguments.as_slice() else {
        panic!("three arguments");
    };
    assert!(std::env::var_os("AGENTHUB_JWT_SECRET").is_none());
    let libraries = PathBuf::from(libraries);
    // One line for each process.
    let starts = libraries.join("starts");
    let before = std::fs::read_to_string(&starts).unwrap_or_default();
    std::fs::write(&starts, format!("{before}{}\n", role.display())).unwrap();
    let orders = std::fs::read_to_string(libraries.join("orders")).unwrap_or_default();
    let started = before.lines().count();
    let mut output = stdout();
    if let Some(why) = orders.strip_prefix("refuse ") {
        write(&mut output, &Told::Refused(why.to_owned()), &[]).unwrap();
        return;
    }
    match orders.as_str() {
        "leave" => std::process::exit(3),
        "hang" => std::thread::sleep(Duration::from_secs(600)),
        _ => {}
    }
    write(&mut output, &Told::Ready, &[]).unwrap();
    let mut input = BufReader::new(stdin());
    while let Some((asked, blobs)) = read::<Ask>(&mut input).unwrap() {
        let told = match asked {
            Ask::Texts { texts, query } => {
                let first = texts[0].as_str();
                match first {
                    "leave" => std::process::exit(7),
                    "hang" => std::thread::sleep(Duration::from_secs(600)),
                    "slow" => std::thread::sleep(Duration::from_millis(400)),
                    _ => {}
                }
                if first == "refuse" {
                    (Told::Refused("no pude".to_owned()), vec![])
                } else {
                    let side = if first == "short" { 767 } else { 768 };
                    let value =
                        |index| (started * 1000 + index) as f32 + f32::from(u8::from(query)) / 2.0;
                    let vectors = (0..texts.len()).flat_map(|index| vec![value(index); side]);
                    (Told::Vectors, vec![floats(vectors)])
                }
            }
            // How many files there are and what they weigh.
            Ask::Image | Ask::Video | Ask::Audio => {
                let mut vector = vec![0.0; 768];
                vector[0] = blobs.len() as f32;
                vector[1] = blobs.iter().map(Vec::len).sum::<usize>() as f32;
                (Told::Vectors, vec![floats(vector)])
            }
            Ask::Speech { language } => {
                let phrase = |start, end, text: String| Phrase { start, end, text };
                let start = (language != "nunca").then_some(0.5);
                let phrases = vec![
                    phrase(start, Some(1.0), format!(" {language}")),
                    phrase(Some(1.0), None, format!(" {started}:{}", blobs[0].len())),
                ];
                (Told::Speech(phrases), vec![])
            }
            // It ends with as many seconds as bytes the file has.
            Ask::Speaking { pcm } => match std::fs::metadata(pcm).unwrap().len() {
                0 => (Told::Refused("pista vacía".to_owned()), vec![]),
                7 => std::process::exit(9),
                length => (Told::Spans, vec![doubles([0.5, length as f64])]),
            },
            Ask::Voices { .. } => {
                let given = blobs.iter().map(|blob| read_doubles(blob).unwrap());
                let given: Vec<f64> = given.flatten().collect();
                let voices = doubles([2.5, given.len() as f64, given.iter().sum(), 4.0, 5.0, 6.0]);
                let turns = doubles([0.0, 1.0, 2.0, 1.0, 1.5, 0.0]);
                (Told::Voices { count: 2 }, vec![turns, voices])
            }
            Ask::Voice { .. } => {
                let spans = read_doubles(&blobs[0]).unwrap();
                let count = usize::from(spans[0] >= 0.0);
                let voice = std::iter::once(1.0).chain(spans).take(count * 3);
                (Told::Voices { count }, vec![vec![], doubles(voice)])
            }
            Ask::Read { layout } => match blobs[0].as_slice() {
                b"refuse" => (Told::Refused("no es una imagen".to_owned()), vec![]),
                b"leave" => std::process::exit(7),
                image => {
                    let part = Part {
                        text: format!("{layout:?}"),
                        confidence: 91.0,
                        area: [1, 2, 3, 4],
                    };
                    let reading = Reading {
                        width: 40,
                        height: 30,
                        text: format!("{started}:{}", image.len()),
                        confidence: 90.0,
                        parts: vec![part],
                    };
                    (Told::Read(reading), vec![])
                }
            },
            Ask::Document if blobs[0].is_empty() => (Told::Refused("vacío".to_owned()), vec![]),
            Ask::Document => {
                let pages = u32::try_from(blobs[0].len()).unwrap();
                (Told::Document { pages }, vec![])
            }
            Ask::Page { index, vision, ocr } => {
                if ocr {
                    std::thread::sleep(Duration::from_millis(400));
                }
                let text = format!("{started}:{index}");
                let image = vision.then(|| b"imagen".to_vec());
                let told = Told::Page {
                    text,
                    needs_ocr: ocr,
                };
                (told, image.into_iter().collect())
            }
        };
        let blobs: Vec<&[u8]> = told.1.iter().map(Vec::as_slice).collect();
        write(&mut output, &told.0, &blobs).unwrap();
    }
    drop(model.clone());
}
