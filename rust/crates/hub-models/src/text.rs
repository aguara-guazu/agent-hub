//! The model of the vectors, and the one of a text.

use std::path::Path;

use hub_infer::wire::{Ask, Told, floats};
use ort::environment::Environment;
use ort::session::Session;
use ort::value::Tensor;
use tokenizers::Tokenizer;

use crate::library::{session, told};
use crate::{Answer, Failure, Model};

/// What is over it is invisible padding or encoded data: a fragment has about 1,300 of prose.
const MOST_TOKENS: usize = 2048;
/// Of anything: the memory that 4,096 take is about 2.6 GB.
const MOST: usize = 4096;
const DIMENSIONS: usize = 768;
/// Of the tokens that stand for an image, a video or a sound.
const SOFT: usize = 512;
/// They would be looked for as an image, a video or a sound that is not there.
const PLACES: [(&str, &str); 3] = [
    ("<|image|>", "<| image |>"),
    ("<|video|>", "<| video |>"),
    ("<|audio|>", "<| audio |>"),
];

pub struct Gemma {
    tokenizer: Tokenizer,
    session: Session,
}

/// What an encoder made of an image, a video or a sound.
#[derive(Default)]
pub struct Soft {
    pub image: Vec<f32>,
    pub video: Vec<f32>,
    pub audio: Vec<f32>,
}

/// What the model reads of a text.
fn prompt(text: &str, query: bool) -> String {
    let start = match query {
        true => "task: search result | query: ",
        false => "title: none | text: ",
    };
    let said = format!("{start}{text}");
    PLACES
        .iter()
        .fold(said, |said, (place, apart)| said.replace(place, apart))
}

impl Gemma {
    pub fn load(environment: &Environment, model: &Path) -> Result<Self, Failure> {
        let tokenizer = Tokenizer::from_file(model.join("tokenizer.json")).map_err(told)?;
        let session = session(environment, &model.join("onnx/model_quantized.onnx"))?;
        let mut gemma = Self { tokenizer, session };
        gemma.vector("Comprobación local del modelo de búsqueda.", false)?;
        Ok(gemma)
    }

    fn ids(&self, text: String) -> Result<Vec<i64>, Failure> {
        let encoded = self.tokenizer.encode(text, true).map_err(told)?;
        Ok(encoded.get_ids().iter().map(|id| i64::from(*id)).collect())
    }

    fn vector(&mut self, text: &str, query: bool) -> Result<Vec<f32>, Failure> {
        let mut ids = self.ids(prompt(text, query))?;
        // The one that ends the text is lost with the rest, as in the vectors already stored.
        ids.truncate(MOST_TOKENS);
        self.run(ids, Soft::default())
    }

    /// `places` has one for each row of `soft`.
    pub fn media(&mut self, places: String, soft: Soft) -> Result<Vec<f32>, Failure> {
        let ids = self.ids(places)?;
        match ids.len() <= MOST {
            true => self.run(ids, soft),
            false => Err(format!(
                "El contenido supera el límite de {MOST} tokens de EmbeddingGemma 2"
            )),
        }
    }

    fn run(&mut self, ids: Vec<i64>, soft: Soft) -> Result<Vec<f32>, Failure> {
        let run = || {
            let shape = [1, ids.len()];
            let mask = vec![1_i64; ids.len()];
            let rows = |values: Vec<f32>| Tensor::from_array(([values.len() / SOFT, SOFT], values));
            let outputs = self.session.run(ort::inputs![
                "input_ids" => Tensor::from_array((shape, ids))?,
                "attention_mask" => Tensor::from_array((shape, mask))?,
                "image_features" => rows(soft.image)?,
                "video_features" => rows(soft.video)?,
                "audio_features" => rows(soft.audio)?,
            ])?;
            let output = outputs.get("sentence_embedding");
            let output = output.map(|output| output.try_extract_tensor::<f32>());
            Ok::<_, ort::Error>(output.transpose()?.map(|(_, values)| values.to_vec()))
        };
        checked(run().map_err(told)?.unwrap_or_default())
    }
}

/// A vector of the model has length one.
fn checked(vector: Vec<f32>) -> Result<Vec<f32>, Failure> {
    let length: f64 = vector.iter().map(|value| f64::from(*value).powi(2)).sum();
    match vector.len() == DIMENSIONS && (length - 1.0).abs() <= 0.01 {
        true => Ok(vector),
        false => Err("EmbeddingGemma 2 devolvió un vector inválido".to_owned()),
    }
}

impl Model for Gemma {
    fn answer(&mut self, ask: Ask, _: Vec<Vec<u8>>) -> Answer {
        let Ask::Texts { texts, query } = ask else {
            return Err("El motor local recibió una consulta inválida".to_owned());
        };
        let vectors = texts.iter().map(|text| self.vector(text, query));
        let vectors: Vec<Vec<f32>> = vectors.collect::<Result<_, _>>()?;
        Ok((Told::Vectors, vec![floats(vectors.into_iter().flatten())]))
    }
}
