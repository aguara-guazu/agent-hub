//! The vector of a sound.

use std::path::Path;

use hub_infer::wire::{Ask, Told, floats, read_floats};
use ort::session::Session;
use ort::value::Tensor;

use crate::library::{onnx, session, told};
use crate::sound::{Ear, RATE, Scale};
use crate::text::{Gemma, Soft};
use crate::{Answer, Failure, Model};

const MOST_SAMPLES: usize = 30 * RATE;
/// The sound is filled with silence up to a multiple of this.
const WHOLE: usize = 128;
/// Of what is looked at each time, how much it advances and the silence before the first one.
const FRAME: usize = 320;
const HOP: usize = 160;
const BEFORE: usize = FRAME / 2;
const TRANSFORM: usize = 512;
const BANDS: usize = 128;
const FLOOR: f64 = 0.001;
/// The encoder halves the frames twice.
const TOKEN: usize = 4;

pub struct Audio {
    gemma: Gemma,
    encoder: Session,
    ear: Ear,
}

const TONES: Scale = Scale {
    to: |hertz| 2595.0 * (1.0 + hertz / 700.0).log10(),
    from: |tone| 700.0 * (10f64.powf(tone / 2595.0) - 1.0),
    even: false,
};

/// The logarithm of each band in each frame, and which frames are all sound.
fn hear(ear: &Ear, samples: &[f32]) -> (Vec<f32>, Vec<bool>) {
    let samples = samples.get(..MOST_SAMPLES).unwrap_or(samples);
    let whole = samples.len().next_multiple_of(WHOLE);
    let mut wave = vec![0.0; BEFORE];
    wave.extend(samples.iter().map(|sample| f64::from(*sample)));
    wave.resize(BEFORE + whole, 0.0);
    let frames = (whole + BEFORE).checked_sub(FRAME + 1);
    let frames = frames.map_or(0, |rest| rest / HOP + 1);
    let sounds = |frame: usize| frame * HOP + FRAME < BEFORE + samples.len();
    let mut heard = Vec::with_capacity(frames * BANDS);
    for frame in 0..frames {
        match wave.get(frame * HOP..).filter(|_| sounds(frame)) {
            None => heard.resize(heard.len() + BANDS, 0.0),
            Some(wave) => {
                let bands = ear.hear(wave, |square| f64::from(square).sqrt() as f32);
                let logarithm = |sum: f32| f64::from((f64::from(sum) + FLOOR) as f32).ln() as f32;
                heard.extend(bands.map(logarithm));
            }
        }
    }
    (heard, (0..frames).map(sounds).collect())
}

impl Audio {
    pub fn load(libraries: &Path, model: &Path) -> Result<Self, Failure> {
        let environment = onnx(libraries)?;
        let encoder = model.join("onnx/audio_encoder_quantized.onnx");
        let mut audio = Self {
            gemma: Gemma::load(&environment, model)?,
            encoder: session(&environment, &encoder)?,
            ear: Ear::new(FRAME, TRANSFORM, BANDS, &TONES),
        };
        audio.vector(&[0.0; RATE])?;
        Ok(audio)
    }

    fn vector(&mut self, samples: &[f32]) -> Result<Vec<f32>, Failure> {
        let (heard, sounds) = hear(&self.ear, samples);
        let tokens = sounds.iter().step_by(TOKEN).filter(|sounds| **sounds);
        let places = format!("<|audio>{}<audio|>", "<|audio|>".repeat(tokens.count()));
        let frames = sounds.len();
        let run = || {
            let outputs = self.encoder.run(ort::inputs![
                "input_features" => Tensor::from_array(([1, frames, BANDS], heard))?,
                "input_features_mask" => Tensor::from_array(([1, frames], sounds))?,
            ])?;
            let (_, rows) = outputs[0].try_extract_tensor::<f32>()?;
            Ok::<_, ort::Error>(rows.to_vec())
        };
        let audio = run().map_err(told)?;
        self.gemma.media(
            places,
            Soft {
                audio,
                ..Soft::default()
            },
        )
    }
}

impl Model for Audio {
    fn answer(&mut self, ask: Ask, blobs: Vec<Vec<u8>>) -> Answer {
        let samples = blobs.first().map(|samples| read_floats(samples));
        match (ask, samples) {
            (Ask::Audio, Some(Ok(samples))) => {
                Ok((Told::Vectors, vec![floats(self.vector(&samples)?)]))
            }
            _ => Err("El motor local recibió audio inválido".to_owned()),
        }
    }
}
