//! What the local models read from one file: pages, images, sound and frames.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::LazyLock;

use hub_contracts::{ContractError, check};
use hub_js::{JsString, JsValue};
use regress::Regex;
use serde_json::Value;

use crate::data::{Data, js, object};
use crate::engines::LocalModel;
use crate::log::private_folder;
use crate::module::{JobFailure, JobRun};
use crate::projects::sources::FRAGMENT_UNITS;
use crate::transcriptions::process;
use crate::transcriptions::runtime::{Embedded, MediaEngines, PageUse, Tool};
use crate::transcriptions::settings::MediaSettings;
use crate::transcriptions::transcript::split_text;

const MAX_SECONDS: f64 = 1800.0;
const FRAME_SECONDS: f64 = 5.0;
const MAX_VIDEO_BYTES: usize = 512 * 1024 * 1024;
const MAX_PIXELS: f64 = 40_000_000.0;
const MAX_PDF_UNITS: usize = 2_000_000;
const RATE: usize = 16_000;
const CLIP: usize = 30 * RATE;
const FORMATS: &str = "wav,mp3,flac,ogg,mov,matroska,webm,aac,aiff";
const OCR_PROCESSOR: &str = "tesseract-7-eng-spa-fast";

static TIMESTAMP: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"\bpts_time:([\d.e+-]+)").ok());

/// A fragment that a model made.
pub struct MediaPart {
    pub text: JsString,
    pub offset_ms: Option<f64>,
    pub metadata: Data,
    pub vector: Option<Vec<f64>>,
}

#[derive(Default)]
pub struct Analysis {
    pub parts: Vec<MediaPart>,
    pub warnings: Vec<String>,
}

pub struct MediaFile<'a> {
    pub data: &'a [u8],
    pub mime: &'a str,
}

pub struct Reader<'a> {
    pub engines: &'a dyn MediaEngines,
    pub settings: &'a MediaSettings,
    pub run: &'a dyn JobRun,
}

fn refused(message: &str) -> JobFailure {
    ContractError::new(422, message).into()
}

fn metadata<const N: usize>(entries: [(&str, JsValue); N]) -> Data {
    let value = object(entries);
    Data::new(Some(&value))
}

fn part(text: impl Into<JsString>, offset_ms: Option<f64>, metadata: Data) -> MediaPart {
    MediaPart {
        text: text.into(),
        offset_ms,
        metadata,
        vector: None,
    }
}

/// The folder of a decoding, removed with what it holds when it is done.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Result<Self, JobFailure> {
        let path = std::env::temp_dir().join(format!("agenthub-media-{}", uuid::Uuid::new_v4()));
        private_folder(&path).map_err(local)?;
        Ok(Self(path))
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

fn local(error: std::io::Error) -> JobFailure {
    crate::error::Error::from(error).into()
}

fn path_text(path: &Path) -> Result<&str, JobFailure> {
    path.to_str()
        .ok_or_else(|| ContractError::internal().into())
}

/// `Number(value)` of a field ffprobe writes as a number or as a text.
fn number(value: Option<&Value>) -> f64 {
    match value {
        Some(Value::Number(number)) => number.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(text)) => text.trim().parse().unwrap_or(f64::NAN),
        _ => f64::NAN,
    }
}

impl Reader<'_> {
    async fn report<const N: usize>(
        &self,
        entries: [(&str, JsValue); N],
    ) -> Result<(), JobFailure> {
        self.run.progress(object(entries)).await
    }

    async fn ocr(
        &self,
        image: &[u8],
        offset: Option<f64>,
        parts: &mut Vec<MediaPart>,
    ) -> Result<(), JobFailure> {
        let cancel = self.run.cancel();
        let found = self.engines.recognize(image, cancel).await?;
        let (width, height) = (f64::from(found.width), f64::from(found.height));
        for paragraph in found.paragraphs.iter().flatten() {
            let text = hub_contracts::memory::trimmed(&paragraph.text);
            if text.is_empty() {
                continue;
            }
            let (x0, y0, x1, y1) = (paragraph.x0, paragraph.y0, paragraph.x1, paragraph.y1);
            let mut data = metadata([
                ("generated", js("ocr")),
                ("processor", js(OCR_PROCESSOR)),
                ("confidence", js(paragraph.confidence / 100.0)),
                (
                    "bbox",
                    object([
                        ("x0", js(x0)),
                        ("y0", js(y0)),
                        ("x1", js(x1)),
                        ("y1", js(y1)),
                    ]),
                ),
                ("image_width", js(found.width)),
                ("image_height", js(found.height)),
                (
                    "region",
                    object([
                        ("x", js(x0 / width)),
                        ("y", js(y0 / height)),
                        ("width", js((x1 - x0) / width)),
                        ("height", js((y1 - y0) / height)),
                    ]),
                ),
            ]);
            if let Some(offset) = offset {
                data.set("end_offset_ms", offset);
            }
            parts.push(part(text, offset, data));
        }
        let blocks = found
            .paragraphs
            .as_ref()
            .is_some_and(|found| !found.is_empty());
        let text = hub_contracts::memory::trimmed(&found.text);
        if !blocks && !text.is_empty() {
            let data = metadata([
                ("generated", js("ocr")),
                ("processor", js(OCR_PROCESSOR)),
                ("confidence", js(found.confidence / 100.0)),
            ]);
            parts.push(part(text, offset, data));
        }
        Ok(())
    }

    async fn visual(
        &self,
        input: Embedded<'_>,
        text: &str,
        offset: Option<f64>,
        data: Data,
    ) -> Result<MediaPart, JobFailure> {
        let vector = self.engines.embed_media(input, self.run.cancel()).await?;
        Ok(MediaPart {
            vector: Some(vector),
            ..part(text, offset, data)
        })
    }

    async fn pdf(&self, data: &[u8], found: &mut Analysis) -> Result<(), JobFailure> {
        let wanted = PageUse {
            vision: self.settings.vision,
            ocr: self.settings.ocr,
        };
        let (mut page, mut pages) = (1, 1);
        let mut characters = 0;
        while page <= pages {
            let cancel = self.run.cancel();
            let read = self.engines.pdf_text(data, page, wanted, cancel).await?;
            pages = read.pages;
            characters += read.text.encode_utf16().count();
            let message =
                "El PDF supera dos millones de caracteres; dividilo en documentos más pequeños";
            check(characters <= MAX_PDF_UNITS, message, 422)?;
            self.report([
                ("stage", js("pdf")),
                ("media_page", js(page)),
                ("media_pages", js(pages)),
            ])
            .await?;
            for chunk in split_text(&read.text, FRAGMENT_UNITS) {
                let data = metadata([
                    ("generated", js("pdf_text")),
                    ("processor", js("pdfium-2.1.13")),
                    ("page", js(page)),
                    ("page_count", js(pages)),
                    ("source_text", js(true)),
                ]);
                found.parts.push(part(chunk.text, None, data));
            }
            if let Some(image) = read.image.as_deref() {
                if self.settings.ocr && read.needs_ocr {
                    let from = found.parts.len();
                    self.ocr(image, None, &mut found.parts).await?;
                    for added in found.parts.iter_mut().skip(from) {
                        added.metadata.set("page", page);
                        added.metadata.set("page_count", pages);
                    }
                }
                if self.settings.vision {
                    let data = metadata([
                        ("generated", js("media")),
                        ("modality", js("pdf_page")),
                        ("media_embedding", js(true)),
                        ("page", js(page)),
                        ("page_count", js(pages)),
                    ]);
                    let text = format!("Contenido visual de la página {page}");
                    let input = Embedded::Image(image);
                    let seen = self.visual(input, &text, None, data).await?;
                    found.parts.push(seen);
                }
            }
            if read.text.is_empty() && !self.settings.vision && !self.settings.ocr {
                found.warnings.push(format!(
                    "Página {page} sin texto extraíble. Activá OCR o el encoder visual para \
                     incluir su contenido."
                ));
            }
            page += 1;
        }
        Ok(())
    }

    async fn image(&self, data: &[u8], found: &mut Analysis) -> Result<(), JobFailure> {
        if self.settings.ocr {
            self.report([("stage", js("ocr"))]).await?;
            self.ocr(data, None, &mut found.parts).await?;
        }
        if self.settings.vision {
            self.report([("stage", js("media_embeddings"))]).await?;
            let metadata = metadata([
                ("generated", js("media")),
                ("modality", js("image")),
                ("media_embedding", js(true)),
            ]);
            let text = "Contenido visual del archivo";
            let input = Embedded::Image(data);
            found
                .parts
                .push(self.visual(input, text, None, metadata).await?);
        }
        Ok(())
    }

    async fn sound(
        &self,
        samples: &[f32],
        duration: f64,
        found: &mut Analysis,
    ) -> Result<(), JobFailure> {
        let stage = match self.settings.transcription {
            true => "transcription",
            false => "media_embeddings",
        };
        for (index, clip) in samples.chunks(CLIP).enumerate() {
            self.run.check()?;
            let start = index * CLIP;
            let offset = start as f64 / 16.0;
            let end = (start + clip.len()) as f64 / 16.0;
            self.report([
                ("stage", js(stage)),
                ("media_seconds", js(start as f64 / RATE as f64)),
                ("media_duration_seconds", js(duration)),
            ])
            .await?;
            // Digital silence would turn into made up words.
            let power = clip
                .iter()
                .map(|value| f64::from(*value).powi(2))
                .sum::<f64>();
            let audible = (power / clip.len() as f64).sqrt() > 0.0001;
            if self.settings.transcription && audible {
                let (language, cancel) = (self.settings.language.as_str(), self.run.cancel());
                let spoken = self
                    .engines
                    .transcribe(LocalModel::Speech, clip, language, cancel);
                for chunk in spoken.await? {
                    let text = hub_contracts::memory::trimmed(&chunk.text);
                    if text.is_empty() {
                        continue;
                    }
                    let from = (offset + (chunk.start * 1000.0).max(0.0)).round();
                    let until = chunk.end.unwrap_or(clip.len() as f64 / RATE as f64);
                    let until = end.min(offset + until * 1000.0).round();
                    let data = metadata([
                        ("generated", js("transcription")),
                        ("processor", js("whisper-base-q8-v1")),
                        ("end_offset_ms", js(until)),
                        ("review_state", js("pending")),
                    ]);
                    found.parts.push(part(text, Some(from), data));
                }
            }
            if self.settings.audio {
                let data = metadata([
                    ("generated", js("media")),
                    ("modality", js("audio")),
                    ("media_embedding", js(true)),
                    ("end_offset_ms", js(end)),
                ]);
                let text = "Contenido sonoro del archivo";
                let input = Embedded::Audio(clip);
                let heard = self.visual(input, text, Some(offset), data).await?;
                found.parts.push(heard);
            }
        }
        Ok(())
    }

    async fn frames(
        &self,
        ffmpeg: &Path,
        input: &str,
        folder: &Path,
        duration: f64,
        found: &mut Analysis,
    ) -> Result<(), JobFailure> {
        let seconds = MAX_SECONDS.to_string();
        let filter = format!(
            "select='isnan(prev_selected_t)+gte(t-prev_selected_t,{FRAME_SECONDS})',\
             scale=960:960:force_original_aspect_ratio=decrease,showinfo"
        );
        let pattern = folder.join("frame-%06d.png");
        let arguments = [
            "-nostdin",
            "-v",
            "info",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            FORMATS,
            "-i",
            input,
            "-map",
            "0:v:0",
            "-an",
            "-t",
            &seconds,
            "-vf",
            &filter,
            "-vsync",
            "vfr",
            "-frames:v",
            "360",
            path_text(&pattern)?,
        ];
        let written = process::run(ffmpeg, &arguments, self.run.cancel()).await?;
        let times: Vec<f64> = TIMESTAMP
            .iter()
            .flat_map(|form| form.find_iter(&written.stderr))
            .map(|found_time| {
                let range = found_time.group(1).unwrap_or_default();
                written.stderr[range].parse().unwrap_or(f64::NAN)
            })
            .collect();
        let mut names = Vec::new();
        for entry in fs::read_dir(folder).map_err(local)? {
            let name = entry.map_err(local)?.file_name();
            let name = name.to_string_lossy().into_owned();
            let numbered = name
                .strip_prefix("frame-")
                .and_then(|name| name.strip_suffix(".png"));
            if numbered.is_some_and(|digits| {
                !digits.is_empty() && digits.bytes().all(|byte| byte.is_ascii_digit())
            }) {
                names.push(name);
            }
        }
        names.sort();
        let message = "No se pudieron conservar los timestamps del video";
        check(
            names.len() == times.len() && times.iter().all(|time| time.is_finite()),
            message,
            422,
        )?;
        let (mut decoded, total) = (0, names.len());
        let millis = |seconds: f64| (seconds * 1000.0).round();
        for (batch, (names, times)) in names.chunks(6).zip(times.chunks(6)).enumerate() {
            let mut images = Vec::new();
            for (index, (name, time)) in names.iter().zip(times).enumerate() {
                self.run.check()?;
                let image = fs::read(folder.join(name)).map_err(local)?;
                decoded += image.len();
                let message = "El video decodificado supera el límite local";
                check(decoded <= MAX_VIDEO_BYTES, message, 422)?;
                if self.settings.ocr {
                    self.report([
                        ("stage", js("ocr")),
                        ("media_frame", js(batch * 6 + index + 1)),
                        ("media_frames", js(total)),
                    ])
                    .await?;
                    self.ocr(&image, Some(millis(*time)), &mut found.parts)
                        .await?;
                }
                images.push(image);
            }
            let (Some(first), Some(last)) = (times.first(), times.last()) else {
                continue;
            };
            if self.settings.vision {
                let until = duration.min(last + FRAME_SECONDS);
                let data = metadata([
                    ("generated", js("media")),
                    ("modality", js("video")),
                    ("media_embedding", js(true)),
                    ("frame_interval_seconds", js(FRAME_SECONDS)),
                    ("end_offset_ms", js(millis(until))),
                ]);
                self.report([
                    ("stage", js("media_embeddings")),
                    ("media_frame", js(batch * 6 + images.len())),
                    ("media_frames", js(total)),
                ])
                .await?;
                let input = Embedded::Video {
                    frames: &images,
                    seconds: images.len() as f64 * FRAME_SECONDS,
                };
                let text = "Secuencia visual del video";
                let seen = self.visual(input, text, Some(millis(*first)), data);
                found.parts.push(seen.await?);
            }
        }
        Ok(())
    }

    async fn recording(&self, data: &[u8], found: &mut Analysis) -> Result<(), JobFailure> {
        let cancel = self.run.cancel();
        let ffmpeg = self.engines.executable(Tool::Ffmpeg, cancel).await?;
        let ffprobe = self.engines.executable(Tool::Ffprobe, cancel).await?;
        let scratch = Scratch::new()?;
        let (source, raw) = (scratch.0.join("input"), scratch.0.join("audio.f32"));
        let mut options = fs::OpenOptions::new();
        options.write(true).create_new(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        options
            .open(&source)
            .and_then(|mut file| file.write_all(data))
            .map_err(local)?;
        let (input, output) = (path_text(&source)?, path_text(&raw)?);

        let arguments = [
            "-v",
            "error",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            FORMATS,
            "-show_format",
            "-show_streams",
            "-of",
            "json",
            input,
        ];
        let probe = process::run(&ffprobe, &arguments, cancel).await?;
        let probe: Value = serde_json::from_str(&probe.stdout)
            .map_err(|_| JobFailure::from(ContractError::internal()))?;
        let duration = number(probe["format"].get("duration"));
        let message = "El procesamiento local admite archivos de hasta 30 minutos con duración \
                       conocida";
        if !(duration.is_finite() && duration > 0.0 && duration <= MAX_SECONDS) {
            return Err(refused(message));
        }
        let streams = probe["streams"].as_array().map(Vec::as_slice);
        let stream = |kind: &str| {
            let streams = streams.unwrap_or_default().iter();
            streams
                .into_iter()
                .find(|stream| stream["codec_type"] == kind)
        };
        let (audio, video) = (stream("audio"), stream("video"));

        if audio.is_some() && (self.settings.transcription || self.settings.audio) {
            self.report([
                ("stage", js("media_decode")),
                ("media_duration_seconds", js(duration)),
            ])
            .await?;
            let most = (MAX_SECONDS + 1.0).to_string();
            let arguments = [
                "-nostdin",
                "-v",
                "error",
                "-threads",
                "2",
                "-protocol_whitelist",
                "file,pipe",
                "-format_whitelist",
                FORMATS,
                "-i",
                input,
                "-map",
                "0:a:0",
                "-vn",
                "-t",
                &most,
                "-ac",
                "1",
                "-ar",
                "16000",
                "-f",
                "f32le",
                output,
            ];
            process::run(&ffmpeg, &arguments, cancel).await?;
            let bytes = fs::read(&raw).map_err(local)?;
            let samples: Vec<f32> = bytes
                .as_chunks::<4>()
                .0
                .iter()
                .map(|four| f32::from_le_bytes(*four))
                .collect();
            let message = "El audio decodificado supera 30 minutos";
            check(samples.len() <= MAX_SECONDS as usize * RATE, message, 422)?;
            self.sound(&samples, duration, found).await?;
        }
        self.engines.unload(LocalModel::Speech, cancel).await?;
        self.engines.unload(LocalModel::Audio, cancel).await?;
        if let Some(video) = video
            && (self.settings.vision || self.settings.ocr)
        {
            let pixels = number(video.get("width")) * number(video.get("height"));
            let message = "La resolución del video supera el límite local";
            if pixels.is_nan() || pixels > MAX_PIXELS {
                return Err(refused(message));
            }
            self.report([
                ("stage", js("media_decode")),
                ("media_duration_seconds", js(duration)),
            ])
            .await?;
            self.frames(&ffmpeg, input, &scratch.0, duration, found)
                .await?;
        }
        if audio.is_none() && (self.settings.audio || self.settings.transcription) {
            let warning = "El archivo no contiene una pista de audio.";
            found.warnings.push(warning.to_owned());
        }
        Ok(())
    }

    async fn read_parts(&self, file: &MediaFile<'_>) -> Result<Analysis, JobFailure> {
        let mut found = Analysis::default();
        if file.mime == "application/pdf" {
            self.pdf(file.data, &mut found).await?;
        } else if file.mime.starts_with("image/") {
            self.image(file.data, &mut found).await?;
        } else if file.mime.starts_with("audio/") || file.mime.starts_with("video/") {
            self.recording(file.data, &mut found).await?;
        } else {
            let message = "Este formato todavía no admite procesamiento multimedia automático";
            return Err(refused(message));
        }
        self.run.check()?;
        Ok(found)
    }

    /// The fragments of the file. The models are unloaded however it ends.
    pub async fn read(&self, file: MediaFile<'_>) -> Result<Analysis, JobFailure> {
        let found = self.read_parts(&file).await;
        for model in [LocalModel::Vision, LocalModel::Audio, LocalModel::Speech] {
            let _ = self.engines.unload(model, self.run.cancel()).await;
        }
        found
    }
}
