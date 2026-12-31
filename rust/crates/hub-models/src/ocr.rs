//! The text of an image.

use std::io::ErrorKind;
use std::path::{Path, PathBuf};

use flate2::read::GzDecoder;
use hub_infer::wire::{Ask, Layout, Part, Reading, Told};
use tesseract_rs::{TessPageIteratorLevel, TessPageSegMode, TesseractAPI, TesseractError};

use crate::library::told;
use crate::picture::{Pictures, Pixels};
use crate::{Answer, Failure, Model};

const LANGUAGES: [&str; 2] = ["eng", "spa"];
/// Only the network, which is what the languages that are downloaded have.
const NETWORK: i32 = 1;
const LONGEST_SIDE: f64 = 2400.0;
const PER_INCH: f64 = 39.37;

pub struct Ocr {
    pictures: Pictures,
    reader: TesseractAPI,
}

/// The languages as the library opens them, only while it does.
struct Languages(PathBuf);

#[cfg(unix)]
fn create(folder: &Path) -> std::io::Result<()> {
    let mut builder = std::fs::DirBuilder::new();
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700).create(folder)
}

#[cfg(windows)]
use std::fs::create_dir as create;

impl Languages {
    fn open(models: &Path) -> Result<Self, Failure> {
        let mut number = 0;
        let languages = loop {
            let name = format!("agenthub-ocr-{}-{number}", std::process::id());
            let path = std::env::temp_dir().join(name);
            match create(&path) {
                Ok(()) => break Self(path),
                Err(error) if error.kind() == ErrorKind::AlreadyExists => number += 1,
                Err(error) => return Err(told(error)),
            }
        };
        for language in LANGUAGES {
            let name = format!("{language}.traineddata");
            let packed = std::fs::File::open(models.join(format!("{name}.gz"))).map_err(told)?;
            let mut plain = std::fs::File::create(languages.0.join(name)).map_err(told)?;
            std::io::copy(&mut GzDecoder::new(packed), &mut plain).map_err(told)?;
        }
        Ok(languages)
    }
}

impl Drop for Languages {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Over white, as a page is.
fn opaque(pixels: Pixels) -> Pixels {
    if pixels.bands != 4 {
        return pixels;
    }
    let (points, _) = pixels.data.as_chunks::<4>();
    let over = |[red, green, blue, alpha]: &[u8; 4]| {
        let part = f64::from(f32::from(*alpha) / 255.0);
        [*red, *green, *blue].map(|value| ((1.0 - part) * 255.0 + part * f64::from(value)) as u8)
    };
    Pixels {
        bands: 3,
        data: points.iter().flat_map(over).collect(),
        ..pixels
    }
}

impl Ocr {
    pub fn load(libraries: &Path, models: &Path) -> Result<Self, Failure> {
        let languages = Languages::open(models)?;
        let folder = languages.0.to_str();
        let folder = folder.ok_or("La carpeta temporal no es válida")?;
        let reader = TesseractAPI::new();
        let named = LANGUAGES.join("+");
        reader.init_2(folder, &named, NETWORK).map_err(told)?;
        Ok(Self {
            pictures: Pictures::load(libraries)?,
            reader,
        })
    }

    fn read(&self, image: &[u8], layout: Layout) -> Result<Reading, Failure> {
        let pixels = opaque(self.pictures.within(image, LONGEST_SIDE)?);
        let side = |side: usize| i32::try_from(side).map_err(told);
        let (width, height, bands) = (
            side(pixels.width)?,
            side(pixels.height)?,
            side(pixels.bands)?,
        );
        let (mode, level) = match layout {
            Layout::Document => (
                TessPageSegMode::PSM_SINGLE_BLOCK,
                TessPageIteratorLevel::RIL_PARA,
            ),
            Layout::Line => (
                TessPageSegMode::PSM_SINGLE_LINE,
                TessPageIteratorLevel::RIL_TEXTLINE,
            ),
            Layout::Sparse => (
                TessPageSegMode::PSM_SPARSE_TEXT,
                TessPageIteratorLevel::RIL_TEXTLINE,
            ),
        };
        // As the resolution comes back from the file of an image.
        let resolution = f64::from((pixels.density * 1000.0).round_ties_even() as f32);
        let resolution = (resolution / PER_INCH + 0.5) as i32;
        let reader = &self.reader;
        let read = || {
            reader.set_page_seg_mode(mode)?;
            reader.set_image(&pixels.data, width, height, bands, width * bands)?;
            reader.set_source_resolution(resolution)?;
            reader.recognize()?;
            Ok::<_, TesseractError>(Reading {
                width: pixels.width,
                height: pixels.height,
                text: reader.get_utf8_text()?,
                confidence: reader.mean_text_conf()?.into(),
                parts: self.parts(level)?,
            })
        };
        read().map_err(told)
    }

    fn parts(&self, level: TessPageIteratorLevel) -> Result<Vec<Part>, TesseractError> {
        let part = match self.reader.get_iterator() {
            Ok(part) => part,
            Err(TesseractError::NullPointerError) => return Ok(Vec::new()),
            Err(error) => return Err(error),
        };
        let mut parts = Vec::new();
        loop {
            match part.get_utf8_text(level) {
                Ok(text) => {
                    let (left, top, right, bottom) = part.get_bounding_box(level)?;
                    parts.push(Part {
                        text,
                        confidence: part.confidence(level)?.trunc().into(),
                        area: [left, top, right, bottom],
                    });
                }
                // An image, or a page without anything.
                Err(TesseractError::NullPointerError) => {}
                Err(error) => return Err(error),
            }
            if !part.next(level)? {
                return Ok(parts);
            }
        }
    }
}

impl Model for Ocr {
    fn answer(&mut self, ask: Ask, blobs: Vec<Vec<u8>>) -> Answer {
        match (ask, blobs.as_slice()) {
            (Ask::Read { layout }, [image]) => {
                Ok((Told::Read(self.read(image, layout)?), Vec::new()))
            }
            _ => Err("El motor local recibió imagen inválido".to_owned()),
        }
    }
}
