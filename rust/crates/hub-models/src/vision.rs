//! The vector of an image and the one of a video.

use std::path::Path;

use hub_infer::wire::{Ask, Told, floats};
use ort::session::Session;
use ort::value::Tensor;

use crate::library::{onnx, session, told};
use crate::pdf::png;
use crate::picture::{Pictures, Pixels};
use crate::text::{Gemma, Soft};
use crate::{Answer, Failure, Model};

/// Of a patch, in pixels, and how many of them a token takes in each direction.
const PATCH: usize = 16;
const POOL: usize = 3;
const COLOURS: usize = 3;
/// The tokens of an image and the ones of a frame.
const IMAGE: usize = 280;
const FRAME: usize = 140;
const MOST_FRAMES: usize = 32;

pub struct Vision {
    gemma: Gemma,
    encoder: Session,
    pictures: Pictures,
}

/// Images of the same size, ready for the encoder.
#[derive(Default)]
struct Patches {
    values: Vec<f32>,
    places: Vec<i64>,
    /// The tokens of each one.
    tokens: usize,
}

/// The width and the height of an image of about `most` patches, without room for less than one
/// token.
fn size(width: usize, height: usize, most: usize) -> (usize, usize) {
    const TOKEN: usize = PATCH * POOL;
    let factor = ((most * PATCH * PATCH) as f64 / (height * width) as f64).sqrt();
    let fits = |side: usize| (factor * side as f64 / TOKEN as f64).floor() as usize * TOKEN;
    let longest = most / (POOL * POOL) * TOKEN;
    match (fits(width), fits(height)) {
        (_, 0) => ((width / height * TOKEN).min(longest), TOKEN),
        (0, _) => (TOKEN, (height / width * TOKEN).min(longest)),
        fit => fit,
    }
}

impl Patches {
    fn add(&mut self, image: &Pixels, most: usize) {
        let (across, down) = (image.width / PATCH, image.height / PATCH);
        let (row, side) = (image.width * COLOURS, PATCH * COLOURS);
        let (values, places) = (self.values.len(), self.places.len());
        for patch in 0..across * down {
            let (x, y) = (patch % across, patch / across);
            for line in 0..PATCH {
                let start = (y * PATCH + line) * row + x * side;
                let line = image.data.iter().skip(start).take(side);
                let scaled = |value: &u8| (f64::from(*value) * (1.0 / 255.0)) as f32;
                self.values.extend(line.map(scaled));
            }
            self.places.extend([x as i64, y as i64]);
        }
        self.values.resize(values + most * PATCH * side, 0.0);
        self.places.resize(places + most * 2, -1);
        self.tokens = across * down / (POOL * POOL);
    }
}

/// The ones that are looked at.
fn chosen(frames: Vec<Vec<u8>>) -> Vec<Vec<u8>> {
    let (count, last) = (frames.len(), frames.len().saturating_sub(1));
    if count <= MOST_FRAMES {
        return frames;
    }
    let step = last as f64 / (MOST_FRAMES - 1) as f64;
    let mut wanted = (0..MOST_FRAMES).map(|index| match index {
        index if index == MOST_FRAMES - 1 => last,
        index => (index as f64 * step).floor() as usize,
    });
    let mut next = wanted.next();
    let mut frames = frames;
    let mut index = 0;
    frames.retain(|_| {
        let keep = next == Some(index);
        if keep {
            next = wanted.next();
        }
        index += 1;
        keep
    });
    frames
}

impl Vision {
    pub fn load(libraries: &Path, model: &Path) -> Result<Self, Failure> {
        let environment = onnx(libraries)?;
        let mut vision = Self {
            gemma: Gemma::load(&environment, model)?,
            encoder: session(
                &environment,
                &model.join("onnx/vision_encoder_quantized.onnx"),
            )?,
            pictures: Pictures::load(libraries)?,
        };
        let blank = png(&[255; 96 * 96 * COLOURS], 96, 96).map_err(told)?;
        vision.image(&blank)?;
        Ok(vision)
    }

    fn prepare(&self, image: &[u8], tokens: usize, into: &mut Patches) -> Result<(), Failure> {
        let most = tokens * POOL * POOL;
        let image = self.pictures.read(image)?;
        let (width, height) = size(image.width, image.height, most);
        let image = match (width, height) == (image.width, image.height) {
            true => image,
            false => self.pictures.resized(&image, width, height)?,
        };
        into.add(&image, most);
        Ok(())
    }

    /// The rows of the tokens of each one, one after the other.
    fn encode(&mut self, patches: Patches, count: usize) -> Result<Vec<f32>, Failure> {
        let Patches { values, places, .. } = patches;
        let most = places.len() / count / 2;
        let run = || {
            let outputs = self.encoder.run(ort::inputs![
                "pixel_values" =>
                    Tensor::from_array(([count, most, PATCH * PATCH * COLOURS], values))?,
                "pixel_position_ids" => Tensor::from_array(([count, most, 2], places))?,
            ])?;
            let (_, rows) = outputs[0].try_extract_tensor::<f32>()?;
            Ok::<_, ort::Error>(rows.to_vec())
        };
        run().map_err(told)
    }

    fn image(&mut self, image: &[u8]) -> Result<Vec<f32>, Failure> {
        let mut patches = Patches::default();
        self.prepare(image, IMAGE, &mut patches)?;
        let places = format!("<|image>{}<image|>", "<|image|>".repeat(patches.tokens));
        let image = self.encode(patches, 1)?;
        self.gemma.media(
            places,
            Soft {
                image,
                ..Soft::default()
            },
        )
    }

    fn video(&mut self, frames: Vec<Vec<u8>>) -> Result<Vec<f32>, Failure> {
        let frames = chosen(frames);
        let mut patches = Patches::default();
        for frame in &frames {
            self.prepare(frame, FRAME, &mut patches)?;
        }
        let one = format!("<|image>{}<image|>", "<|video|>".repeat(patches.tokens));
        let video = self.encode(patches, frames.len())?;
        self.gemma.media(
            one.repeat(frames.len()),
            Soft {
                video,
                ..Soft::default()
            },
        )
    }
}

impl Model for Vision {
    fn answer(&mut self, ask: Ask, mut blobs: Vec<Vec<u8>>) -> Answer {
        let vector = match (ask, blobs.pop()) {
            (Ask::Image, Some(image)) => self.image(&image)?,
            (Ask::Video, Some(last)) => {
                blobs.push(last);
                self.video(blobs)?
            }
            _ => return Err("El motor local recibió contenido multimedia inválido".to_owned()),
        };
        Ok((Told::Vectors, vec![floats(vector)]))
    }
}
