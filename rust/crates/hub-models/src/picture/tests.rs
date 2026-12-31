//! The pixels of each kind of image against the ones of 1.0.3. Needs `node` and `node_modules`.

#![allow(clippy::unwrap_used)]

use std::path::{Path, PathBuf};
use std::process::Command;

use serde_json::Value;

use super::{Pictures, Pixels};
use crate::library::VIPS;

fn libraries(repository: &Path) -> PathBuf {
    let system = match std::env::consts::OS {
        "macos" => "darwin",
        "windows" => "win32",
        other => other,
    };
    let machine = match std::env::consts::ARCH {
        "aarch64" => "arm64",
        _ => "x64",
    };
    let kind = if cfg!(windows) {
        "sharp"
    } else {
        "sharp-libvips"
    };
    let modules = repository.join("node_modules/@img");
    modules.join(format!("{kind}-{system}-{machine}/lib"))
}

#[test]
fn the_pixels_are_the_ones_of_1_0_3() {
    let own = Path::new(env!("CARGO_MANIFEST_DIR"));
    let libraries = libraries(Path::new(env!("AGENTHUB_REFERENCE")));
    assert!(libraries.join(VIPS).is_file(), "{libraries:?}");
    let folder = std::env::temp_dir().join(format!("hub-pictures-{}", std::process::id()));
    std::fs::create_dir_all(&folder).unwrap();
    let script = own.join("tests/fixtures/pictures.mjs");
    let made = Command::new("node").arg(script).arg(&folder).status();
    assert!(made.unwrap().success());

    let pictures = Pictures::load(&libraries).unwrap();
    let told = std::fs::read_to_string(folder.join("told.json")).unwrap();
    let told: Vec<Value> = serde_json::from_str(&told).unwrap();
    let mut wrong = Vec::new();
    for told in &told {
        let text = |name: &str| told[name].as_str();
        let number = |name: &str| told[name].as_u64().unwrap() as usize;
        let (name, kind) = (text("name").unwrap(), text("kind").unwrap());
        let data = std::fs::read(folder.join(name)).unwrap();
        let found = match kind {
            "read" => pictures.read(&data),
            _ => pictures.within(&data, 2400.0),
        };
        let as_told = match (&found, text("error")) {
            // What it writes later fails too, and says so.
            (Err(found), Some(error)) => error.starts_with(found.trim_end()),
            (Ok(found), None) => {
                let Pixels {
                    width,
                    height,
                    bands,
                    data,
                    ..
                } = found;
                let size = (number("width"), number("height"), number("bands"));
                (*width, *height, *bands) == size
                    && *data == std::fs::read(folder.join(format!("{name}.{kind}"))).unwrap()
            }
            _ => false,
        };
        if !as_told {
            let found = found.map(|it| (it.width, it.height, it.bands));
            wrong.push(format!("{name} {kind}: {found:?}{told}"));
        }
    }
    std::fs::remove_dir_all(&folder).unwrap();
    assert!(told.len() > 80);
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}
