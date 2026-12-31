//! The job that turns a registered recording into a meeting. The `system` track carries everyone
//! but who records and is split by voice; the `mic` track is theirs when there is a call. Voices are
//! stored without a speaker: a name only arrives through an explicit confirmation.

use std::fs::{self, File};
use std::io::{self, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::LazyLock;
use std::time::Duration;

use hub_contracts::{ContractError, check};
use hub_js::{JsValue, parse_date, stringify};
use hub_store::{Param, Transaction};
use regress::Regex;
use serde_json::{Value, json};
use sha2::{Digest as _, Sha256};

use crate::ai::Infer;
use crate::data::{js, object};
use crate::engines::{Engines, LocalModel};
use crate::error::Result;
use crate::module::{Job, JobFailure, JobRun};
use crate::sql::{self, one, write};
use crate::store::Store;
use crate::transcriptions::media::installed;
use crate::transcriptions::naming;
use crate::transcriptions::process;
use crate::transcriptions::recording_audio::{self as audio, Phrase, RATE, Spoken, WINDOW};
use crate::transcriptions::recordings::{self, RecordingSettings};
use crate::transcriptions::runtime::{MediaEngines, Region, Tool, Turn, Voiceprint};
use crate::transcriptions::settings::MediaSettings;
use crate::transcriptions::voices;

const TRACKS: [&str; 2] = ["mic", "system"];
const INSTALL_PATIENCE: Duration = Duration::from_secs(60 * 60);
const INSTALL_POLL: Duration = Duration::from_secs(2);
const DECODE_PATIENCE: Duration = Duration::from_secs(20 * 60);
/// The cut-off the diarization uses to take two voiceprints for one person.
const SAME_VOICE: f64 = 0.85;
const LARGEST_CHECKPOINT: u64 = 16 * 1024 * 1024;

static NON_SPEECH: LazyLock<Option<Regex>> =
    LazyLock::new(|| Regex::new(r"^[\[(*♪].*[\])*♪]$").ok());
static GAP: LazyLock<Option<Regex>> = LazyLock::new(|| {
    Regex::new(r"\[SWR @ [^\]]+\] (?:adding|discarding) \d+ audio samples\b").ok()
});

/// What the job works with.
pub struct Recorder<'a> {
    pub store: &'a Store,
    pub engines: &'a dyn Engines,
    pub runtime: &'a dyn MediaEngines,
    /// Proposes names once the meeting is stored.
    pub infer: Option<&'a dyn Infer>,
    pub run: &'a dyn JobRun,
}

struct Track {
    name: &'static str,
    file: String,
    started_at: String,
    incomplete: bool,
}

struct Row {
    id: String,
    title: String,
    directory: PathBuf,
    started_at: String,
    ended_at: String,
    tracks: Vec<Track>,
    event: JsValue,
}

fn field(value: &JsValue, key: &str) -> Value {
    value.get(key).map_or(Value::Null, JsValue::to_serde)
}

fn said(value: &JsValue, key: &str) -> String {
    field(value, key).as_str().unwrap_or_default().to_owned()
}

fn refused(message: &str) -> JobFailure {
    ContractError::new(422, message).into()
}

fn local(error: io::Error) -> JobFailure {
    crate::error::Error::from(error).into()
}

/// A model that cannot take what it was given is not the end of the job.
fn recoverable(failure: &JobFailure) -> bool {
    failure
        .error
        .as_deref()
        .is_some_and(|error| error.status == 422)
}

fn named(track: &str, system: &'static str, mic: &'static str) -> &'static str {
    match track {
        "system" => system,
        _ => mic,
    }
}

/// `Math.round`, whose halves go up.
fn round(value: f64) -> f64 {
    (value + 0.5).floor()
}

fn iso(millis: f64) -> String {
    hub_js::iso_string(millis.trunc() as i64).unwrap_or_default()
}

fn regions(regions: &[Region]) -> JsValue {
    let each = |one: &Region| object([("start", js(one.start)), ("end", js(one.end))]);
    JsValue::Array(regions.iter().map(each).collect())
}

fn turns_value(turns: &[Turn]) -> JsValue {
    let each = |one: &Turn| {
        object([
            ("start", js(one.start)),
            ("end", js(one.end)),
            ("voice", js(one.voice)),
        ])
    };
    JsValue::Array(turns.iter().map(each).collect())
}

/// Identifies the decoded track, the model, the language and the filter of a transcription, so
/// that a checkpoint is only resumed by the same work.
fn transcript_key(pcm: &Path, settings: &JsValue) -> io::Result<String> {
    let mut hash = Sha256::new();
    hash.update(stringify(settings).as_bytes());
    hash.update([0]);
    let mut file = File::open(pcm)?;
    let mut block = vec![0; 64 * 1024];
    loop {
        let read = file.read(&mut block)?;
        if read == 0 {
            break;
        }
        hash.update(&block[..read]);
    }
    Ok(hash
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect())
}

struct Checkpoint {
    key: String,
    position: usize,
    phrases: Vec<Phrase>,
}

impl Checkpoint {
    /// A missing, broken or obsolete file starts the track again.
    fn read(path: &Path, key: String, total: usize) -> Self {
        let stored = Self::stored(path, &key, total);
        let (position, phrases) = stored.unwrap_or_default();
        Self {
            key,
            position,
            phrases,
        }
    }

    fn stored(path: &Path, key: &str, total: usize) -> Option<(usize, Vec<Phrase>)> {
        if path.metadata().ok()?.len() > LARGEST_CHECKPOINT {
            return None;
        }
        let found: Value = serde_json::from_slice(&fs::read(path).ok()?).ok()?;
        let position = usize::try_from(found["position"].as_u64()?).ok()?;
        if found["schema"] != 1 || found["key"] != key || position > total {
            return None;
        }
        let limit = position as f64 / RATE as f64;
        let phrases = found["phrases"].as_array()?.iter().map(|one| {
            let (start, end) = (one["start"].as_f64()?, one["end"].as_f64()?);
            let text = one["text"].as_str()?.into();
            (start >= 0.0 && end >= start && end <= limit).then_some(Phrase { start, end, text })
        });
        Some((position, phrases.collect::<Option<Vec<_>>>()?))
    }

    /// Replaces the file as a whole: the last good checkpoint is never left half written.
    fn save(&self, path: &Path) -> io::Result<()> {
        let phrases = self.phrases.iter().map(|phrase| {
            object([
                ("start", js(phrase.start)),
                ("end", js(phrase.end)),
                ("text", JsValue::String(phrase.text.clone())),
            ])
        });
        let value = object([
            ("schema", js(1)),
            ("key", js(self.key.as_str())),
            ("position", js(self.position)),
            ("phrases", JsValue::Array(phrases.collect())),
        ]);
        let mut name = path.as_os_str().to_owned();
        name.push(format!(".{}.tmp", uuid::Uuid::new_v4()));
        let temporary = PathBuf::from(name);
        let written = (|| {
            let mut options = fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
            let mut file = options.open(&temporary)?;
            file.write_all(stringify(&value).as_bytes())?;
            file.sync_all()?;
            fs::rename(&temporary, path)
        })();
        let _ = fs::remove_file(&temporary);
        written
    }
}

/// Removes the decoded tracks when the job ends.
#[derive(Default)]
struct Temporary(Vec<PathBuf>);

impl Drop for Temporary {
    fn drop(&mut self) {
        for path in &self.0 {
            let _ = fs::remove_file(path);
        }
    }
}

/// How one track is transcribed.
struct Listening<'a> {
    model: LocalModel,
    processor: &'a str,
    language: &'a str,
}

/// Where each track starts in the recording, in seconds.
fn offset(row: &Row, base: f64, track: &str) -> f64 {
    let started = row.tracks.iter().find(|one| one.name == track);
    let at = started.and_then(|one| parse_date(&one.started_at));
    at.map_or(f64::NAN, |at| (at as f64 - base) / 1000.0)
}

fn placed(mut phrase: Phrase, offset: f64) -> Phrase {
    phrase.start += offset;
    phrase.end += offset;
    phrase
}

impl Recorder<'_> {
    async fn report<const N: usize>(
        &self,
        entries: [(&str, JsValue); N],
    ) -> Result<(), JobFailure> {
        self.run.progress(object(entries)).await
    }

    async fn row(&self, id: String) -> Result<std::result::Result<Row, &'static str>> {
        let read = move |sql: &Transaction<'_>| {
            let query = "SELECT * FROM recordings WHERE id=$1";
            let Some(found) = one(sql, query, &[id.clone().into()])? else {
                return Ok(Err("recording_missing"));
            };
            if !sql::text(&found, "audio_deleted_at").is_empty() {
                return Ok(Err("audio_deleted"));
            }
            let row = sql::json(&found)?;
            let tracks = TRACKS.iter().filter_map(|name| {
                let stored = row.get("tracks")?.get(name)?;
                Some(Track {
                    name,
                    file: said(stored, "file"),
                    started_at: said(stored, "started_at"),
                    incomplete: field(stored, "incomplete") == json!(true),
                })
            });
            Ok(Ok(Row {
                title: said(&row, "title"),
                directory: said(&row, "directory").into(),
                started_at: sql::text(&found, "started_at"),
                ended_at: sql::text(&found, "ended_at"),
                tracks: tracks.collect(),
                event: row.get("event").cloned().unwrap_or(JsValue::Null),
                id,
            }))
        };
        self.store.read(read).await
    }

    /// Whether the model is ready, installing it and waiting when it is not.
    async fn ensure(&self, model: LocalModel) -> Result<bool, JobFailure> {
        if installed(self.engines, model) {
            return Ok(true);
        }
        let deadline = tokio::time::Instant::now() + INSTALL_PATIENCE;
        self.engines.install(model)?;
        while tokio::time::Instant::now() < deadline {
            self.run.check()?;
            let state = said(&self.engines.model(model), "state");
            if state == "ready" || installed(self.engines, model) {
                return Ok(true);
            }
            if state == "error" || state == "missing" {
                return Ok(false);
            }
            let waited = tokio::time::sleep(INSTALL_POLL);
            self.run
                .cancel()
                .or(waited)
                .await
                .ok_or_else(JobFailure::default)?;
        }
        Ok(false)
    }

    /// Writes `input` as mono PCM in `output` and tells whether the recorder left gaps.
    async fn decode(&self, ffmpeg: &Path, input: &Path, output: &Path) -> Result<bool, JobFailure> {
        // Raw PCM has no timestamps: the gaps of the packet clock are filled with silence.
        let timing = "asetpts=PTS-STARTPTS,aresample=16000:async=1:min_hard_comp=0.06:first_pts=0";
        let failed = || refused("No se pudo decodificar el audio de la grabación");
        let path = |path: &Path| path.to_str().map(str::to_owned).ok_or_else(failed);
        let (input, output) = (path(input)?, path(output)?);
        let arguments = [
            "-nostdin",
            "-nostats",
            "-hide_banner",
            "-v",
            "verbose",
            "-threads",
            "2",
            "-protocol_whitelist",
            "file,pipe",
            "-format_whitelist",
            "matroska,webm",
            "-i",
            &input,
            "-map",
            "0:a:0",
            "-vn",
            "-ac",
            "1",
            "-af",
            timing,
            "-f",
            "f32le",
            "-y",
            &output,
        ];
        let gaps = process::watch(
            ffmpeg,
            &arguments,
            self.run.cancel(),
            DECODE_PATIENCE,
            |line| GAP.as_ref().is_some_and(|gap| gap.find(line).is_some()),
        );
        match gaps.await {
            Ok(gaps) => Ok(gaps),
            Err(failure) if failure.error.is_some() => Err(failed()),
            Err(cancelled) => Err(cancelled),
        }
    }

    async fn transcribe(
        &self,
        how: &Listening<'_>,
        pcm: &Path,
        (filter, regions_found): (JsValue, Option<&[Region]>),
        speech_in: impl Fn(f64, f64, &[f32]) -> bool,
        (offset, duration): (f64, f64),
    ) -> Result<Vec<Phrase>, JobFailure> {
        let total = (pcm.metadata().map_err(local)?.len() / 4) as usize;
        let mut name = pcm.as_os_str().to_owned();
        name.push(".transcript.json");
        let path = PathBuf::from(name);
        let mut settings = vec![
            ("revision", js(2)),
            ("processor", js(how.processor)),
            ("language", js(how.language)),
            ("speechFilter", filter),
        ];
        if let Some(found) = regions_found {
            settings.push(("regions", regions(found)));
        }
        let settings = JsValue::Object(
            settings
                .into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        );
        let key = transcript_key(pcm, &settings).map_err(local)?;
        let mut checkpoint = Checkpoint::read(&path, key, total);
        let mut file = File::open(pcm).map_err(local)?;
        let windows =
            regions_found.map(|found| audio::speech_windows(found, total as f64 / RATE as f64));
        let sample = |seconds: f64| round(seconds * RATE as f64) as usize;
        let mut position = checkpoint.position;
        while position < total {
            self.run.check()?;
            let window = windows
                .as_ref()
                .map(|windows| windows.iter().find(|window| sample(window.end) > position));
            let window = match window {
                Some(None) => {
                    checkpoint.position = total;
                    checkpoint.save(&path).map_err(local)?;
                    break;
                }
                found => found.flatten(),
            };
            let count = match window {
                Some(window) => {
                    position = position.max(sample(window.start));
                    sample(window.end).saturating_sub(position)
                }
                None => WINDOW.min(total - position),
            };
            let mut samples = audio::samples(&mut file, position, count).map_err(local)?;
            if samples.is_empty() {
                break;
            }
            if windows.is_none() && position + samples.len() < total {
                samples.truncate(audio::quiet_cut(&samples));
            }
            let length = samples.len() as f64 / RATE as f64;
            let start = position as f64 / RATE as f64;
            let end = (position + samples.len()) as f64 / RATE as f64;
            self.report([
                ("stage", js("transcription")),
                ("media_seconds", js(round(offset + start))),
                ("media_duration_seconds", js(round(duration))),
            ])
            .await?;
            if windows.is_some() || speech_in(start, end, &samples) {
                let cancel = self.run.cancel();
                let spoken = self
                    .runtime
                    .transcribe(how.model, &samples, how.language, cancel)
                    .await?;
                for chunk in spoken {
                    let text = hub_contracts::memory::trimmed(&chunk.text);
                    let noise = NON_SPEECH
                        .as_ref()
                        .is_some_and(|one| one.find(text).is_some());
                    if text.is_empty() || noise || !chunk.start.is_finite() || chunk.start >= length
                    {
                        continue;
                    }
                    let from = end.min(start + chunk.start.max(0.0));
                    let to = end.min(start + chunk.end.unwrap_or(length));
                    if to > from {
                        checkpoint.phrases.push(Phrase {
                            start: from,
                            end: to,
                            text: text.into(),
                        });
                    }
                }
            }
            position += samples.len();
            // Stored before the next progress write, which a busy database may fail.
            checkpoint.position = position;
            checkpoint.save(&path).map_err(local)?;
        }
        Ok(checkpoint.phrases)
    }

    pub async fn process(&self, job: &Job) -> Result<JsValue, JobFailure> {
        let id = job.payload.get("recording_id").map(JsValue::to_serde);
        let id = id.as_ref().and_then(Value::as_str).unwrap_or_default();
        let row = match self.row(id.to_owned()).await? {
            Ok(row) => row,
            Err(why) => return Ok(object([("skipped", js(why))])),
        };
        let key = row.id.clone();
        let work = move |sql: &Transaction<'_>| {
            let query = "UPDATE recordings SET state='processing',error=NULL,updated_at=now() \
                         WHERE id=$1";
            sql.query(query, &[key.into()])?;
            Ok(())
        };
        write(&self.store.context.db, work).await?;
        let mut model = None;
        let done = self.meeting(&row, &mut model).await;
        if let Some(model) = model {
            let _ = self.runtime.unload(model, self.run.cancel()).await;
        }
        if let Err(failure) = &done
            && !self.run.cancel().is_cancelled()
        {
            let message = failure.error.as_ref().map(|error| error.message.clone());
            let message = message.unwrap_or_else(|| "No se pudo procesar la grabación".to_owned());
            let key = row.id.clone();
            let work = move |sql: &Transaction<'_>| {
                let query = "UPDATE recordings SET state='failed',error=$2,updated_at=now() \
                             WHERE id=$1";
                sql.query(query, &[key.into(), message.into()])?;
                Ok(())
            };
            let _ = write(&self.store.context.db, work).await;
        }
        done
    }

    async fn warn(&self, warnings: &mut Vec<String>, message: String) -> Result<(), JobFailure> {
        warnings.push(message);
        self.tell_warnings(warnings).await
    }

    async fn tell_warnings(&self, warnings: &[String]) -> Result<(), JobFailure> {
        let listed = warnings.iter().map(|one| js(one.as_str())).collect();
        self.report([("media_warnings", JsValue::Array(listed))])
            .await
    }

    async fn separate(
        &self,
        track: &str,
        pcm: &Path,
        speech: Option<&[Region]>,
        warnings: &mut Vec<String>,
    ) -> Result<(Vec<Turn>, Vec<Voiceprint>), JobFailure> {
        self.report([("stage", js("diarization"))]).await?;
        match self.runtime.diarize(pcm, speech, self.run.cancel()).await {
            Ok(found) => Ok((found.turns, found.voices)),
            Err(failure) if recoverable(&failure) => {
                let of = named(track, "la llamada", "la pista de micrófono");
                let message = format!(
                    "No se pudieron separar las voces de {of}. Sus intervenciones quedan sin \
                     identificar."
                );
                self.warn(warnings, message).await?;
                Ok((Vec::new(), Vec::new()))
            }
            Err(failure) => Err(failure),
        }
    }

    async fn meeting(
        &self,
        row: &Row,
        loaded: &mut Option<LocalModel>,
    ) -> Result<JsValue, JobFailure> {
        self.report([
            ("stage", js("recording_models")),
            ("source_title", js(row.title.as_str())),
        ])
        .await?;
        let message = "Descargá el decodificador de audio y video desde Ajustes";
        check(installed(self.engines, LocalModel::Decoder), message, 409)?;
        let separable = self.ensure(LocalModel::Diarization).await?;
        let model = match self.ensure(LocalModel::SpeechSmall).await? {
            true => LocalModel::SpeechSmall,
            false => LocalModel::Speech,
        };
        *loaded = Some(model);
        let message = "Descargá el modelo de transcripción desde Ajustes";
        check(installed(self.engines, model), message, 409)?;
        let processor = match model {
            LocalModel::SpeechSmall => "whisper-small-q8-v1",
            _ => "whisper-base-q8-v1",
        };
        let language = self.store.read(MediaSettings::load).await?.language;
        let how = Listening {
            model,
            processor,
            language: &language,
        };

        let cancel = self.run.cancel();
        let ffmpeg = self.runtime.executable(Tool::Ffmpeg, cancel).await?;
        let mut temporary = Temporary::default();
        let (mut mic, mut system) = (None, None);
        let (mut incomplete, mut interrupted) = (Vec::new(), Vec::new());
        for track in &row.tracks {
            self.report([("stage", js("media_decode"))]).await?;
            let output = row.directory.join(format!("{}.f32", track.name));
            temporary.0.push(output.clone());
            if track.incomplete {
                incomplete.push(track.name);
            }
            let input = row.directory.join(&track.file);
            let decoded = match self.decode(&ffmpeg, &input, &output).await {
                Ok(gaps) if output.metadata().map_err(local)?.len() >= 4 => Ok(gaps),
                Ok(_) => Err(refused("La pista no contiene muestras de audio")),
                Err(failure) => Err(failure),
            };
            match decoded {
                Ok(gaps) => {
                    if gaps {
                        interrupted.push(track.name);
                    }
                    match track.name {
                        "mic" => mic = Some(output),
                        _ => system = Some(output),
                    }
                }
                // A damaged track does not hide the other one.
                Err(failure) if failure.error.is_some() => {
                    if !incomplete.contains(&track.name) {
                        incomplete.push(track.name);
                    }
                }
                Err(cancelled) => return Err(cancelled),
            }
        }
        let message = "No se pudo recuperar audio de ninguna pista de la grabación";
        check(mic.is_some() || system.is_some(), message, 422)?;
        let mut warnings = Vec::new();
        if !incomplete.is_empty() {
            let tracks: Vec<&str> = incomplete
                .iter()
                .map(|track| named(track, "audio del sistema", "micrófono"))
                .collect();
            warnings.push(format!(
                "La grabación está incompleta. Puede faltar audio de: {}.",
                tracks.join(", ")
            ));
        }
        for track in interrupted {
            let of = named(track, "el audio de la llamada", "el micrófono");
            warnings.push(format!(
                "Se detectó una interrupción en {of}. Se conservó el horario de las \
                 intervenciones."
            ));
        }
        self.tell_warnings(&warnings).await?;
        let pcm = [("mic", mic.as_deref()), ("system", system.as_deref())];
        let mut speech: [Option<Vec<Region>>; 2] = [None, None];
        for (at, (track, path)) in pcm.iter().enumerate() {
            let (true, Some(path)) = (separable, path) else {
                continue;
            };
            match self.runtime.detect_speech(path, cancel).await {
                Ok(found) => speech[at] = Some(found),
                Err(failure) if recoverable(&failure) => {
                    let of = named(track, "la llamada", "el micrófono");
                    let message = format!(
                        "Falló el detector de habla en {of}. Se usa el nivel de audio para \
                         transcribir."
                    );
                    self.warn(&mut warnings, message).await?;
                }
                Err(failure) => return Err(failure),
            }
        }
        let [mic_speech, system_speech] = speech;
        let playback = match (&mic, &system) {
            (Some(mic), Some(system)) => {
                let (mic, system, stop) = (mic.clone(), system.clone(), cancel.clone());
                // Minutes of arithmetic for a long meeting: off the threads that serve requests.
                let heard = move || audio::playback_in_microphone(&mic, &system, &stop);
                let found = tokio::task::spawn_blocking(heard).await;
                found
                    .map_err(|_| ContractError::internal())?
                    .map_err(local)?
            }
            _ => false,
        };
        self.run.check()?;
        if playback {
            let message = "El micrófono también captó los parlantes. Las intervenciones que \
                           coinciden con la llamada requieren confirmar quién habló.";
            self.warn(&mut warnings, message.to_owned()).await?;
        }
        let (mut turns, mut voices) = (Vec::new(), Vec::new());
        if let (Some(system), true) = (&system, separable) {
            let found = self.separate("system", system, system_speech.as_deref(), &mut warnings);
            (turns, voices) = found.await?;
        }

        let base = parse_date(&row.started_at).map_or(f64::NAN, |at| at as f64);
        let ended = parse_date(&row.ended_at).map_or(f64::NAN, |at| at as f64);
        let duration = (ended - base) / 1000.0;
        let (mic_at, system_at) = (offset(row, base, "mic"), offset(row, base, "system"));
        let mut remote = Vec::new();
        if let Some(system) = &system {
            let in_turns = |start: f64, end: f64, samples: &[f32]| match turns.is_empty() {
                true => audio::has_speech_energy(samples),
                false => turns
                    .iter()
                    .any(|turn: &Turn| end.min(turn.end) - start.max(turn.start) > 0.2),
            };
            let filter = (turns_value(&turns), system_speech.as_deref());
            let heard = self
                .transcribe(&how, system, filter, in_turns, (system_at, duration))
                .await?;
            for phrase in heard {
                let (phrase, voice) = audio::attribute(&phrase, &turns);
                remote.push(Spoken {
                    phrase: placed(phrase, system_at),
                    track: "system",
                    voice,
                    owner: None,
                });
            }
        }
        // Without remote speech the microphone is the only source: it may hold several people.
        let call = !remote.is_empty();
        let mut heard = Vec::new();
        if let Some(mic) = &mic {
            let filter = (js("silero-v1"), mic_speech.as_deref());
            let energy = |_, _, samples: &[f32]| audio::has_speech_energy(samples);
            heard = self
                .transcribe(&how, mic, filter, energy, (mic_at, duration))
                .await?;
        }
        self.runtime.unload(model, cancel).await?;
        if call {
            let said: Vec<Phrase> = remote.iter().map(|one| one.phrase.clone()).collect();
            heard.retain(|phrase| !audio::is_echo(&placed(phrase.clone(), mic_at), &said));
        }
        if let (false, Some(mic), true, false) = (call, &mic, separable, heard.is_empty()) {
            let found = self.separate("mic", mic, mic_speech.as_deref(), &mut warnings);
            (turns, voices) = found.await?;
        }
        let is_owner = |phrase: &Phrase| {
            if !call {
                return false;
            }
            if !playback {
                return true;
            }
            let Some(theirs) = &system_speech else {
                return false;
            };
            let phrase = placed(phrase.clone(), mic_at);
            !theirs.iter().any(|region| {
                region.end + system_at + 0.5 > phrase.start
                    && region.start + system_at - 0.5 < phrase.end
            })
        };
        let owned: Vec<(f64, f64)> = heard
            .iter()
            .filter(|phrase| is_owner(phrase))
            .map(|phrase| (phrase.start, phrase.end))
            .collect();
        let mut own = None;
        if let (Some(mic), true, false) = (&mic, separable, owned.is_empty()) {
            match self.runtime.voiceprint(mic, &owned, cancel).await {
                Ok(found) => own = found,
                Err(failure) if recoverable(&failure) => {
                    let message = "No se pudo obtener la huella de voz del micrófono.";
                    self.warn(&mut warnings, message.to_owned()).await?;
                }
                Err(failure) => return Err(failure),
            }
        }
        let mine = heard.into_iter().map(|phrase| {
            if call {
                let owner = is_owner(&phrase);
                return Spoken {
                    phrase: placed(phrase, mic_at),
                    track: "mic",
                    voice: owner.then_some(0),
                    owner: Some(owner),
                };
            }
            let (phrase, voice) = audio::attribute(&phrase, &turns);
            Spoken {
                phrase: placed(phrase, mic_at),
                track: "mic",
                voice,
                owner: None,
            }
        });
        let spoken = audio::merge(remote.into_iter().chain(mine).collect());
        let listed = |warnings: &[String]| {
            JsValue::Array(warnings.iter().map(|one| js(one.as_str())).collect())
        };
        if spoken.is_empty() {
            let mut told = warnings.join(" ");
            if !told.is_empty() {
                told.push(' ');
            }
            told.push_str("No se detectó habla en la grabación");
            let key = row.id.clone();
            let work = move |sql: &Transaction<'_>| {
                let query = "UPDATE recordings SET state='ready',error=$2,updated_at=now() WHERE \
                             id=$1";
                sql.query(query, &[key.into(), told.into()])?;
                Ok(())
            };
            write(&self.store.context.db, work).await?;
            return Ok(object([
                ("stage", js("complete")),
                ("skipped", js("no_speech")),
                ("media_warnings", listed(&warnings)),
            ]));
        }

        self.report([("stage", js("recording_ingest"))]).await?;
        let tracks: Vec<&str> = pcm
            .iter()
            .filter(|(_, path)| path.is_some())
            .map(|(track, _)| *track)
            .collect();
        let warning = (!warnings.is_empty()).then(|| warnings.join(" "));
        let meeting = Meeting {
            row,
            spoken,
            call,
            base,
            processor,
            tracks,
            warning,
            voices: &voices,
            own: own.map(|embedding| {
                let seconds = owned.iter().map(|(start, end)| end - start).sum::<f64>();
                (seconds, embedding)
            }),
        };
        let (entity, version, fragments) = meeting.store(self.store).await?;
        recordings::link_events(self.store).await?;
        let mut told = vec![
            ("stage", js("complete")),
            ("entity_id", js(entity.as_str())),
            ("version_id", js(version.as_str())),
            ("fragments", js(fragments)),
            ("voices", js(voices.len())),
            ("processor", js(processor)),
            ("media_warnings", listed(&warnings)),
        ];
        if let Some(infer) = self.infer {
            // A failed proposal does not fail a recording that is already stored.
            let hints = match (&system, call) {
                (Some(_), true) => naming::window_hints(&row.directory, base, system_at, &turns),
                _ => Vec::new(),
            };
            let proposed = match self.report([("stage", js("voice_naming"))]).await {
                Ok(()) => naming::propose(self.store, infer, self.run, &row.id, &hints).await,
                Err(failure) => Err(failure),
            };
            match proposed {
                Ok(proposed) => told.extend(proposed),
                Err(failure) => {
                    if cancel.is_cancelled() {
                        return Err(failure);
                    }
                    told.push(("voice_proposals", js(0)));
                    told.push(("voice_naming", js("failed")));
                }
            }
        }
        Ok(JsValue::Object(
            told.into_iter()
                .map(|(key, value)| (key.into(), value))
                .collect(),
        ))
    }
}

/// What the meeting of a recording is made of.
struct Meeting<'a> {
    row: &'a Row,
    spoken: Vec<Spoken>,
    call: bool,
    /// Milliseconds at which the recording started.
    base: f64,
    processor: &'a str,
    tracks: Vec<&'a str>,
    warning: Option<String>,
    voices: &'a [Voiceprint],
    /// Seconds and voiceprint of who records.
    own: Option<(f64, Vec<f64>)>,
}

/// Who records, known by the invitation or by the latest event that marks them.
struct Owner {
    external_id: String,
    name: String,
    email: String,
}

fn owner(sql: &Transaction<'_>, event: &JsValue) -> Result<Option<Owner>> {
    let invited = field(event, "attendees");
    let invited = invited.as_array().and_then(|attendees| {
        let own = attendees.iter().find(|one| {
            one["self"] == true && one["email"].as_str().is_some_and(|e| !e.is_empty())
        });
        own.map(|one| {
            let name = one["name"].as_str().unwrap_or_default().to_owned();
            (one["email"].as_str().unwrap_or_default().to_owned(), name)
        })
    });
    let known = match invited {
        Some(known) => Some(known),
        None => {
            let query = "SELECT a.value->>'email' AS email,a.value->>'displayName' AS name FROM \
                         entities e, json_each(e.data->'attendees') a WHERE e.kind='event' AND \
                         (a.value->>'self') IN (1,'true') AND a.value->>'email' IS NOT NULL ORDER \
                         BY e.updated_at DESC LIMIT 1";
            let found = one(sql, query, &[])?;
            found.map(|row| (sql::text(&row, "email"), sql::text(&row, "name")))
        }
    };
    let Some((email, name)) = known.filter(|(email, _)| !email.is_empty()) else {
        return Ok(None);
    };
    let email = email.to_lowercase();
    let query = "SELECT title FROM entities WHERE kind='person' AND lower(data->>'email')=$1 AND \
                 (data->>'merged_into') IS NULL LIMIT 1";
    let person = one(sql, query, &[email.clone().into()])?;
    let title = person.map_or_else(String::new, |row| sql::text(&row, "title"));
    let name = [title, name].into_iter().find(|name| !name.is_empty());
    Ok(Some(Owner {
        external_id: format!("recording-owner:{email}"),
        name: name.unwrap_or_else(|| email.clone()),
        email,
    }))
}

fn cosine(a: &[f64], b: &[f64]) -> f64 {
    a.iter().zip(b).map(|(a, b)| a * b).sum()
}

impl Meeting<'_> {
    fn fragment(&self, spoken: &Spoken, owner: Option<&Owner>) -> Value {
        let phrase = &spoken.phrase;
        let mine = spoken.owner == Some(true);
        let mut metadata = json!({
            "generated": "transcription",
            "processor": self.processor,
            "end_offset_ms": round(phrase.end * 1000.0) as i64,
            "track": spoken.track,
            "review_state": "pending",
        });
        if mine {
            let resolution = match owner {
                Some(_) => "recording_owner",
                None => "unresolved",
            };
            metadata["speaker_resolution"] = json!(resolution);
            if owner.is_none() {
                metadata["voice_label"] = json!("Micrófono");
            }
        } else {
            metadata["voice"] = json!(spoken.voice);
            let label = spoken.voice.map(|voice| format!("Voz {voice}"));
            metadata["voice_label"] = json!(label.as_deref().unwrap_or("Voz sin identificar"));
            metadata["speaker_resolution"] = json!("unresolved");
        }
        let millis = round(phrase.start * 1000.0) as i64;
        let mut fragment = json!({
            "text": phrase.text.to_string_lossy(),
            "external_id": format!("{}:{millis}", spoken.track),
            "start_time": iso(self.base + phrase.start * 1000.0),
            "end_time": iso(self.base + phrase.end * 1000.0),
            "offset_ms": millis,
            "metadata": metadata,
        });
        if let (true, Some(owner)) = (mine, owner) {
            fragment["speaker"] = json!(owner.external_id);
        }
        fragment
    }

    fn phrases(&self) -> JsValue {
        let each = |spoken: &Spoken| {
            let phrase = &spoken.phrase;
            let mut members = vec![
                ("start", js(phrase.start)),
                ("end", js(phrase.end)),
                ("text", JsValue::String(phrase.text.clone())),
            ];
            let voice = ("voice", spoken.voice.map_or(JsValue::Null, js));
            let track = ("track", js(spoken.track));
            match spoken.owner {
                Some(owner) => members.extend([track, voice, ("owner", js(owner))]),
                None => members.extend([voice, track]),
            }
            JsValue::Object(
                members
                    .into_iter()
                    .map(|(key, value)| (key.into(), value))
                    .collect(),
            )
        };
        JsValue::Array(self.spoken.iter().map(each).collect())
    }

    /// The voices as the recording keeps them. A recording that is processed again keeps the
    /// decisions taken: each voice takes them from the stored one with the same voiceprint.
    fn voices(&self, decided: &[Value], owner: Option<&Owner>) -> Vec<Value> {
        let own = self.own.iter().map(|(seconds, embedding)| {
            json!({
                "voice": 0,
                "label": owner.map_or("Micrófono", |owner| owner.name.as_str()),
                "seconds": seconds,
                "embedding": embedding,
                "status": "self",
            })
        });
        let heard = self
            .voices
            .iter()
            .filter(|voice| self.spoken.iter().any(|one| one.voice == Some(voice.voice)));
        let theirs = heard.map(|voice| {
            let mut previous: Option<(&Value, f64)> = None;
            for item in decided {
                let embedding: Vec<f64> = item["embedding"]
                    .as_array()
                    .into_iter()
                    .flatten()
                    .filter_map(Value::as_f64)
                    .collect();
                let similarity = cosine(&embedding, &voice.embedding);
                if similarity >= SAME_VOICE && previous.is_none_or(|(_, best)| similarity > best) {
                    previous = Some((item, similarity));
                }
            }
            let previous = previous.map(|(item, _)| item);
            let status = previous.map_or("unresolved", |item| {
                item["status"].as_str().unwrap_or("unresolved")
            });
            let label = previous
                .filter(|_| status == "confirmed")
                .and_then(|item| item["label"].as_str())
                .map_or_else(|| format!("Voz {}", voice.voice), str::to_owned);
            let mut stored = json!({
                "voice": voice.voice,
                "label": label,
                "seconds": voice.seconds,
                "embedding": voice.embedding,
                "status": status,
            });
            if let Some(previous) = previous {
                if let Some(person) = previous["person_id"].as_str() {
                    stored["person_id"] = json!(person);
                }
                if previous["remember"] == true && previous["status"] == "confirmed" {
                    stored["remember"] = json!(true);
                }
            }
            stored
        });
        own.chain(theirs).collect()
    }

    /// Stores the meeting and returns its entity, its version and how many fragments it has.
    async fn store(&self, store: &Store) -> Result<(String, String, usize), JobFailure> {
        let row = self.row;
        let event = row.event.clone();
        let owner = store.read(move |sql| owner(sql, &event)).await?;
        let owner = owner.as_ref();
        let fragments: Vec<Value> = self
            .spoken
            .iter()
            .map(|spoken| self.fragment(spoken, owner))
            .collect();
        let id = row.id.clone();
        let decided = store.read(move |sql| {
            let query = "SELECT speakers FROM recordings WHERE id=$1";
            let found = one(sql, query, &[id.into()])?;
            let speakers = found
                .as_ref()
                .map_or(Ok(None), |row| row.json("speakers"))?;
            Ok(speakers.map(JsValue::to_serde))
        });
        let decided = decided.await?.unwrap_or(Value::Null);
        let decided: Vec<Value> = decided
            .as_array()
            .into_iter()
            .flatten()
            .filter(|voice| voice["status"] != "self")
            .cloned()
            .collect();
        let stored = self.voices(&decided, owner);
        let participants = owner.filter(|_| self.call).map(|owner| {
            json!({
                "external_id": owner.external_id,
                "name": owner.name,
                "email": owner.email,
                "identity_verified": true,
            })
        });
        let listed: Vec<Value> = stored
            .iter()
            .filter(|voice| voice["status"] != "self")
            .map(|voice| {
                let seconds = voice["seconds"].as_f64().unwrap_or_default();
                json!({
                    "voice": voice["voice"],
                    "label": voice["label"],
                    "seconds": round(seconds) as i64,
                })
            })
            .collect();
        let event = row.event.to_serde();
        let mut metadata = json!({
            "recording_id": row.id,
            "source_kind": "recording",
            "capture": if self.call { "call" } else { "room" },
            "ended_at": row.ended_at,
            "platform": event["platform"],
            "tracks": self.tracks,
        });
        if let Some(warning) = &self.warning {
            metadata["recording_warning"] = json!(warning);
        }
        metadata["attendees"] = event
            .get("attendees")
            .filter(|list| !list.is_null())
            .cloned()
            .unwrap_or_else(|| json!([]));
        metadata["voices"] = json!(listed);
        metadata["calendar_event"] = match event.is_object() {
            true => json!({
                "connector_id": event["connector_id"],
                "calendar": event["calendar"],
                "event_id": event["event_id"],
            }),
            false => Value::Null,
        };
        let phrases: Value = serde_json::from_str(&stringify(&self.phrases()))
            .map_err(|_| ContractError::internal())?;
        let input = json!({
            "provider": "manual",
            "account": "local",
            "external_id": format!("recording:{}", row.id),
            "kind": "meeting",
            "title": row.title,
            "occurred_at": row.started_at,
            "participants": participants.into_iter().collect::<Vec<_>>(),
            "fragments": fragments,
            "metadata": metadata,
            "original": {
                "recording_id": row.id,
                "processor": self.processor,
                "phrases": phrases,
            },
        });
        let imported = store.ingest(Some(&input), "recording", false).await?;
        let days = store.read(RecordingSettings::load).await?.retention_days;
        let expires = store.context.clock.now_ms() + i64::from(days) * 86_400_000;
        let expires = hub_js::iso_string(expires).unwrap_or_default();
        let speakers = serde_json::to_string(&stored).map_err(|_| ContractError::internal())?;
        let (entity, version) = (imported.entity_id.clone(), imported.version_id.clone());
        let (id, warning) = (row.id.clone(), self.warning.clone());
        let work = move |sql: &Transaction<'_>| {
            for voice in &stored {
                let confirmed = voice["status"] == "confirmed";
                let number = voice["voice"].as_u64().and_then(|n| u32::try_from(n).ok());
                if let (true, Some(person), Some(number)) =
                    (confirmed, voice["person_id"].as_str(), number)
                {
                    voices::assign(sql, &entity, &version, number, person)?;
                }
            }
            let query = "UPDATE recordings SET state='ready',error=$5,entity_id=$2,speakers=$3,\
                         audio_expires_at=ts($4),updated_at=now() WHERE id=$1";
            let params = [
                id.into(),
                entity.clone().into(),
                speakers.into(),
                expires.into(),
                warning.map_or(Param::Null, Param::from),
            ];
            sql.query(query, &params)?;
            Ok(())
        };
        write(&store.context.db, work).await?;
        Ok((imported.entity_id, imported.version_id, self.spoken.len()))
    }
}
