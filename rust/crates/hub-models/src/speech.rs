//! What is said in a sound of up to 30 seconds, with Whisper.

use std::collections::HashMap;
use std::io::Write as _;
use std::ops::Range;
use std::path::Path;

use flate2::Compression;
use flate2::write::ZlibEncoder;
use hub_infer::wire::{Ask, Phrase, Told, read_floats};
use ort::session::{Session, SessionInputValue};
use ort::value::{DynValue, Tensor};
use serde_json::Value;
use tokenizers::Tokenizer;

use crate::library::{onnx, session, told};
use crate::sound::{Ear, RATE, Scale};
use crate::{Answer, Failure, Model};

const SAMPLES: usize = 30 * RATE;
const FRAME: usize = 400;
const HOP: usize = 160;
const BANDS: usize = 80;
const FRAMES: usize = SAMPLES / HOP;
/// Of each head of the attention.
const HEAD: usize = 64;
const MOST_TOKENS: usize = 440;
/// Seconds between one mark of time and the next.
const MARK: f64 = 0.02;
const NEVER: f32 = f32::NEG_INFINITY;

const TONES: Scale = Scale {
    to: |hertz| match hertz >= 1000.0 {
        true => 15.0 + (hertz / 1000.0).ln() * (27.0 / 6.4f64.ln()),
        false => 3.0 * hertz / 200.0,
    },
    from: |tone| match tone >= 15.0 {
        true => 1000.0 * ((tone - 15.0) / (27.0 / 6.4f64.ln())).exp(),
        false => 200.0 * tone / 3.0,
    },
    even: true,
};

pub struct Speech {
    encoder: Session,
    decoder: Session,
    tokenizer: Tokenizer,
    ear: Ear,
    vocabulary: Vocabulary,
}

/// The tokens that are not text.
struct Vocabulary {
    start: i64,
    end: usize,
    transcribe: i64,
    languages: HashMap<String, i64>,
    /// Those that are never said.
    mute: Vec<usize>,
    /// The first of the marks of time, that are the last tokens. Before it is the one that says
    /// that there are none.
    marks: usize,
    /// The heads of the attention.
    heads: usize,
}

impl Vocabulary {
    fn read(model: &Path) -> Option<Self> {
        let json = |name: &str| {
            let text = std::fs::read(model.join(name)).ok()?;
            serde_json::from_slice::<Value>(&text).ok()
        };
        let (config, generation) = (json("config.json")?, json("generation_config.json")?);
        let index = |value: &Value| usize::try_from(value.as_u64()?).ok();
        let languages = generation["lang_to_id"].as_object()?.iter();
        Some(Self {
            start: generation["decoder_start_token_id"].as_i64()?,
            end: index(&generation["eos_token_id"])?,
            transcribe: generation["task_to_id"]["transcribe"].as_i64()?,
            languages: languages
                .map(|(name, id)| Some((name.clone(), id.as_i64()?)))
                .collect::<Option<_>>()?,
            mute: generation["suppress_tokens"]
                .as_array()?
                .iter()
                .map(index)
                .collect::<Option<_>>()?,
            marks: index(&generation["no_timestamps_token_id"])? + 1,
            heads: index(&config["decoder_attention_heads"])?,
        })
    }
}

/// How much of each band there is each hundredth of a second.
fn hear(ear: &Ear, samples: &[f32]) -> Vec<f32> {
    const AROUND: usize = FRAME / 2;
    let mut sound: Vec<f64> = samples.iter().map(|sample| f64::from(*sample)).collect();
    sound.resize(SAMPLES, 0.0);
    // The sound is seen in a mirror before its start and after its end.
    let before = sound.iter().skip(1).take(AROUND).rev();
    let after = sound.iter().rev().skip(1).take(AROUND);
    let wave: Vec<f64> = before.chain(&sound).chain(after).copied().collect();
    let mut heard = vec![0.0_f32; BANDS * FRAMES];
    for frame in 0..FRAMES {
        let bands = ear.hear(wave.get(frame * HOP..).unwrap_or_default(), |square| square);
        for (place, sum) in heard.iter_mut().skip(frame).step_by(FRAMES).zip(bands) {
            *place = f64::from(f64::from(sum).max(1e-10) as f32).log10() as f32;
        }
    }
    let most = f64::from(heard.iter().copied().fold(NEVER, f32::max));
    for value in &mut heard {
        *value = ((f64::from(*value).max(most - 8.0) + 4.0) / 4.0) as f32;
    }
    heard
}

fn never(scores: &mut [f32], tokens: Range<usize>) {
    if let Some(scores) = scores.get_mut(tokens) {
        scores.fill(NEVER);
    }
}

fn highest(scores: &[f32]) -> f32 {
    scores.iter().copied().fold(NEVER, f32::max)
}

impl Vocabulary {
    /// The marks go in pairs around each phrase, and when a mark is likelier than any word it is
    /// a mark.
    fn mark(&self, scores: &mut [f32], said: &[usize]) {
        let (marks, every) = (self.marks, scores.len());
        never(scores, marks - 1..marks);
        let is_mark = |token: &usize| *token >= marks;
        match said {
            [] => return never(scores, 0..marks),
            [.., word, last] if is_mark(last) && !is_mark(word) => never(scores, 0..self.end),
            [.., last] if is_mark(last) => never(scores, marks..every),
            _ => {}
        }
        let most = f64::from(highest(scores));
        let sum: f64 = scores
            .iter()
            .map(|score| (f64::from(*score) - most).exp())
            .sum();
        let sum = sum.ln();
        let logarithm = |score: &f32| (f64::from(*score) - most - sum) as f32;
        let Some((words, times)) = scores.split_at_checked(marks) else {
            return;
        };
        let time = |score: &f32| f64::from(f64::from(logarithm(score)).exp() as f32);
        let time = times.iter().map(time).sum::<f64>().ln();
        let word = f64::from(highest(&words.iter().map(logarithm).collect::<Vec<_>>()));
        if time > word {
            never(scores, 0..marks);
        }
    }
}

/// The tokens that would repeat `size` that already came in a row.
fn repeated(tokens: &[i64], size: usize) -> Vec<usize> {
    let Some(last) = tokens
        .len()
        .checked_sub(size - 1)
        .map(|from| tokens.split_at(from).1)
    else {
        return Vec::new();
    };
    let rows = tokens.windows(size);
    let same = rows.filter_map(|row| row.split_last().filter(|(_, before)| *before == last));
    same.filter_map(|(next, _)| usize::try_from(*next).ok())
        .collect()
}

/// As the versions before leave the text of some tokens.
fn tidied(text: &str) -> String {
    const SPACES: [(&str, &str); 10] = [
        (" .", "."),
        (" ?", "?"),
        (" !", "!"),
        (" ,", ","),
        (" ' ", "'"),
        (" n't", "n't"),
        (" 'm", "'m"),
        (" 's", "'s"),
        (" 've", "'ve"),
        (" 're", "'re"),
    ];
    let start = text.to_owned();
    SPACES.iter().fold(start, |text, (apart, together)| {
        text.replace(apart, together)
    })
}

/// A text that shrinks this much says the same over and over.
fn is_stuck(text: &str) -> bool {
    if hub_js::utf16_len(text) <= 160 {
        return false;
    }
    let mut packed = ZlibEncoder::new(Vec::new(), Compression::default());
    let packed = packed
        .write_all(text.as_bytes())
        .and_then(|()| packed.finish());
    packed.is_ok_and(|packed| text.len() as f64 / packed.len() as f64 > 2.4)
}

impl Speech {
    pub fn load(libraries: &Path, model: &Path) -> Result<Self, Failure> {
        let environment = onnx(libraries)?;
        let open = |name: &str| session(&environment, &model.join("onnx").join(name));
        let mut speech = Self {
            encoder: open("encoder_model_quantized.onnx")?,
            decoder: open("decoder_model_merged_quantized.onnx")?,
            tokenizer: Tokenizer::from_file(model.join("tokenizer.json")).map_err(told)?,
            ear: Ear::new(FRAME, FRAME, BANDS, &TONES),
            vocabulary: Vocabulary::read(model)
                .ok_or("La configuración del modelo de transcripción no es válida")?,
        };
        let heard = speech.encode(&[0.0; RATE])?;
        speech.say(&heard, "es", 8, None)?;
        Ok(speech)
    }

    fn encode(&mut self, samples: &[f32]) -> Result<DynValue, Failure> {
        let heard = hear(&self.ear, samples);
        let heard = Tensor::from_array(([1, BANDS, FRAMES], heard)).map_err(told)?;
        let inputs = ort::inputs!["input_features" => heard];
        let mut outputs = self.encoder.run(inputs).map_err(told)?;
        let heard = outputs.remove("last_hidden_state");
        heard.ok_or_else(|| "El modelo de transcripción no respondió".to_owned())
    }

    /// The tokens of what is said, without the one that ends it. `apart` is how many in a row
    /// cannot come twice.
    fn say(
        &mut self,
        heard: &DynValue,
        language: &str,
        most: usize,
        apart: Option<usize>,
    ) -> Result<Vec<usize>, Failure> {
        const PAST: &str = "past_key_values";
        let words = &self.vocabulary;
        let spoken = words.languages.get(&format!("<|{language}|>"));
        let spoken = spoken.ok_or("El motor local recibió idioma inválido")?;
        let mut tokens = vec![words.start, *spoken, words.transcribe];
        let first = tokens.len();
        let names = self.decoder.inputs().iter().map(|input| input.name());
        let names: Vec<String> = names
            .filter(|name| name.starts_with(PAST))
            .map(str::to_owned)
            .collect();
        let nothing = || Tensor::from_array(([1, words.heads, 0, HEAD], Vec::<f32>::new()));
        let mut past = Vec::with_capacity(names.len());
        for name in names {
            past.push((name, nothing().map_err(told)?.into_dyn()));
        }
        let mut said: Vec<usize> = Vec::new();
        while said.len() < most {
            let goes_on = !said.is_empty();
            let new = if goes_on { tokens.len() - 1 } else { 0 };
            let new = tokens.split_at(new).1.to_vec();
            let decoder = &mut self.decoder;
            let step = || {
                let ids = Tensor::from_array(([1, new.len()], new))?;
                let cached = Tensor::from_array(([1], vec![goes_on]))?;
                let mut inputs: Vec<(&str, SessionInputValue<'_>)> = vec![
                    ("input_ids", ids.into()),
                    ("encoder_hidden_states", heard.into()),
                    ("use_cache_branch", cached.into()),
                ];
                inputs.extend(
                    past.iter()
                        .map(|(name, value)| (name.as_str(), value.into())),
                );
                let mut outputs = decoder.run(inputs)?;
                let mut present = Vec::with_capacity(past.len());
                for (index, (name, _)) in past.iter().enumerate() {
                    // What it keeps of the sound is only worked out the first time.
                    if !(goes_on && name.contains(".encoder.")) {
                        let now = outputs.remove(name.replace(PAST, "present"));
                        present.extend(now.map(|now| (index, now)));
                    }
                }
                let scores = outputs.remove("logits");
                let scores = scores
                    .as_ref()
                    .map(|scores| scores.try_extract_tensor::<f32>());
                let last = scores.transpose()?.and_then(|(shape, scores)| {
                    let every = usize::try_from(*shape.last()?).ok()?;
                    Some(
                        scores
                            .split_at_checked(scores.len().checked_sub(every)?)?
                            .1
                            .to_vec(),
                    )
                });
                Ok::<_, ort::Error>((present, last.unwrap_or_default()))
            };
            let (present, mut scores) = step().map_err(told)?;
            for (index, now) in present {
                if let Some((_, value)) = past.get_mut(index) {
                    *value = now;
                }
            }
            let again = apart
                .map(|apart| repeated(&tokens, apart))
                .unwrap_or_default();
            for token in again.iter().chain(&words.mute) {
                never(&mut scores, *token..token + 1);
            }
            words.mark(&mut scores, &said);
            let likeliest =
                |best: (usize, f32), (token, score): (usize, &f32)| match *score > best.1 {
                    true => (token, *score),
                    false => best,
                };
            let (next, _) = scores.iter().enumerate().fold((0, NEVER), likeliest);
            if next == words.end {
                break;
            }
            said.push(next);
            tokens.push(next as i64);
        }
        debug_assert!(tokens.len() == first + said.len());
        Ok(said)
    }

    fn text(&self, tokens: &[u32]) -> Result<String, Failure> {
        Ok(tidied(&self.tokenizer.decode(tokens, false).map_err(told)?))
    }

    /// The phrases between the marks of time.
    fn phrases(&self, said: &[usize]) -> Result<Vec<Phrase>, Failure> {
        let words = &self.vocabulary;
        let (mut phrases, mut start, mut current) = (Vec::new(), None, Vec::new());
        for token in said {
            let Some(mark) = token.checked_sub(words.marks) else {
                if *token < words.end {
                    current.push(u32::try_from(*token).unwrap_or_default());
                }
                continue;
            };
            let time = (mark as f64 * MARK * 100.0 + 0.5).floor() / 100.0;
            match start {
                None => start = Some(time),
                // The same mark twice starts the phrase only once.
                Some(start) if start == time => {}
                Some(_) => {
                    phrases.push(Phrase {
                        start: start.take(),
                        end: Some(time),
                        text: self.text(&std::mem::take(&mut current))?,
                    });
                }
            }
        }
        if !current.is_empty() {
            phrases.push(Phrase {
                start,
                end: None,
                text: self.text(&current)?,
            });
        }
        Ok(phrases)
    }

    fn transcribe(&mut self, samples: &[f32], language: &str) -> Result<Vec<Phrase>, Failure> {
        let heard = self.encode(samples)?;
        let said = self.say(&heard, language, MOST_TOKENS, None)?;
        let phrases = self.phrases(&said)?;
        let whole: String = phrases.iter().map(|phrase| phrase.text.as_str()).collect();
        if !is_stuck(&whole) {
            return Ok(phrases);
        }
        let said = self.say(&heard, language, MOST_TOKENS, Some(6))?;
        self.phrases(&said)
    }
}

impl Model for Speech {
    fn answer(&mut self, ask: Ask, blobs: Vec<Vec<u8>>) -> Answer {
        let samples = blobs.first().map(|samples| read_floats(samples));
        match (ask, samples) {
            (Ask::Speech { language }, Some(Ok(samples))) if samples.len() <= SAMPLES => {
                let phrases = self.transcribe(&samples, &language)?;
                Ok((Told::Speech(phrases), Vec::new()))
            }
            _ => Err("El motor local recibió audio inválido".to_owned()),
        }
    }
}
