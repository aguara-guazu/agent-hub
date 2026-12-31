//! A model that says how many times it was started and does what `orders` in its folder tells.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{BufReader, stdin, stdout};
use std::path::PathBuf;
use std::time::Duration;

use hub_infer::wire::{Ask, Told, floats, read, write};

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
