//! An OCR that answers the lines of `lines` in its folder and writes to `asked` what it was asked.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::io::{BufReader, stdin, stdout};
use std::path::PathBuf;

use hub_infer::wire::{Ask, Part, Reading, Told, read, write};

fn main() {
    let arguments: Vec<_> = std::env::args_os().skip(1).collect();
    let [role, libraries, _] = arguments.as_slice() else {
        panic!("three arguments");
    };
    assert_eq!(role, "ocr");
    let libraries = PathBuf::from(libraries);
    let mut output = stdout();
    write(&mut output, &Told::Ready, &[]).unwrap();
    let mut input = BufReader::new(stdin());
    while let Some((asked, blobs)) = read::<Ask>(&mut input).unwrap() {
        let Ask::Read { layout } = asked else {
            panic!("only images");
        };
        // The width and the height of a PNG are in its first chunk.
        let side = |at: usize| u32::from_be_bytes(blobs[0][at..at + 4].try_into().unwrap());
        let seen = format!("{layout:?} {}x{}\n", side(16), side(20));
        let before = std::fs::read_to_string(libraries.join("asked")).unwrap_or_default();
        std::fs::write(libraries.join("asked"), before + &seen).unwrap();
        let lines = std::fs::read_to_string(libraries.join("lines")).unwrap_or_default();
        if lines == "refuse" {
            write(
                &mut output,
                &Told::Refused("no es una imagen".to_owned()),
                &[],
            )
            .unwrap();
            continue;
        }
        let parts = lines.lines().map(|line| {
            let (confidence, text) = line.split_once('\t').unwrap();
            Part {
                text: format!("{text}\n"),
                confidence: confidence.parse().unwrap(),
                area: [0; 4],
            }
        });
        let reading = Reading {
            width: 1,
            height: 1,
            text: String::new(),
            confidence: 0.0,
            parts: parts.collect(),
        };
        write(&mut output, &Told::Read(reading), &[]).unwrap();
    }
}
