//! The library of the voices. It is in a folder of its own, with the ONNX runtime that it was
//! built with.

#![allow(unsafe_code)]

use std::ffi::{CString, c_char, c_float, c_void};
use std::path::Path;
use std::ptr::null;

use hub_infer::assets::{EMBEDDING, SEGMENTATION, SPEECH_DETECTION};
use libloading::Library;

use crate::Failure;
use crate::library::told;
use crate::sound::RATE;

#[cfg(target_os = "macos")]
const NAMES: [&str; 2] = ["libonnxruntime.dylib", "libsherpa-onnx-c-api.dylib"];
#[cfg(target_os = "linux")]
const NAMES: [&str; 2] = ["libonnxruntime.so", "libsherpa-onnx-c-api.so"];
#[cfg(windows)]
const NAMES: [&str; 2] = ["onnxruntime.dll", "sherpa-onnx-c-api.dll"];

/// Seconds the detector remembers.
const REMEMBERED: c_float = 60.0;

type Raw = *const c_void;

#[repr(C)]
struct Silero {
    model: *const c_char,
    threshold: c_float,
    min_silence: c_float,
    min_speech: c_float,
    window: i32,
    max_speech: c_float,
}

#[repr(C)]
struct DetectorConfig {
    silero: Silero,
    sample_rate: i32,
    threads: i32,
    provider: *const c_char,
    debug: i32,
    /// Another model, that is not used.
    ten: Silero,
}

#[repr(C)]
struct Heard {
    start: i64,
    samples: *mut f32,
    count: i32,
}

#[repr(C)]
struct ExtractorConfig {
    model: *const c_char,
    threads: i32,
    debug: i32,
    provider: *const c_char,
}

#[repr(C)]
struct Pyannote {
    model: *const c_char,
    window_shift: c_float,
}

#[repr(C)]
struct DiarizerConfig {
    segmentation: Pyannote,
    threads: i32,
    debug: i32,
    provider: *const c_char,
    embedding: ExtractorConfig,
    clusters: i32,
    threshold: c_float,
    confidence: i32,
    min_on: c_float,
    min_off: c_float,
}

#[repr(C)]
#[derive(Clone, Copy)]
struct Said {
    start: c_float,
    end: c_float,
    speaker: i32,
    confidence: c_float,
}

macro_rules! functions {
    ($($name:ident = $symbol:literal: $kind:ty,)+) => {
        struct Functions {
            $($name: $kind,)+
        }

        impl Functions {
            fn find(library: &'static Library) -> Result<Self, libloading::Error> {
                // SAFETY: the types are the ones of the header of sherpa-onnx 2.0.1, and the
                // library is never unloaded.
                unsafe {
                    Ok(Self {
                        $($name: *library.get($symbol)?,)+
                    })
                }
            }
        }
    };
}

functions! {
    detector = "SherpaOnnxCreateVoiceActivityDetector":
        unsafe extern "C" fn(*const DetectorConfig, c_float) -> Raw,
    drop_detector = "SherpaOnnxDestroyVoiceActivityDetector": unsafe extern "C" fn(Raw),
    hear = "SherpaOnnxVoiceActivityDetectorAcceptWaveform":
        unsafe extern "C" fn(Raw, *const f32, i32),
    is_empty = "SherpaOnnxVoiceActivityDetectorEmpty": unsafe extern "C" fn(Raw) -> i32,
    front = "SherpaOnnxVoiceActivityDetectorFront": unsafe extern "C" fn(Raw) -> *const Heard,
    drop_heard = "SherpaOnnxDestroySpeechSegment": unsafe extern "C" fn(*const Heard),
    pop = "SherpaOnnxVoiceActivityDetectorPop": unsafe extern "C" fn(Raw),
    flush = "SherpaOnnxVoiceActivityDetectorFlush": unsafe extern "C" fn(Raw),
    extractor = "SherpaOnnxCreateSpeakerEmbeddingExtractor":
        unsafe extern "C" fn(*const ExtractorConfig) -> Raw,
    drop_extractor = "SherpaOnnxDestroySpeakerEmbeddingExtractor": unsafe extern "C" fn(Raw),
    dimensions = "SherpaOnnxSpeakerEmbeddingExtractorDim": unsafe extern "C" fn(Raw) -> i32,
    stream = "SherpaOnnxSpeakerEmbeddingExtractorCreateStream": unsafe extern "C" fn(Raw) -> Raw,
    drop_stream = "SherpaOnnxDestroyOnlineStream": unsafe extern "C" fn(Raw),
    accept = "SherpaOnnxOnlineStreamAcceptWaveform":
        unsafe extern "C" fn(Raw, i32, *const f32, i32),
    finished = "SherpaOnnxOnlineStreamInputFinished": unsafe extern "C" fn(Raw),
    is_ready = "SherpaOnnxSpeakerEmbeddingExtractorIsReady":
        unsafe extern "C" fn(Raw, Raw) -> i32,
    compute = "SherpaOnnxSpeakerEmbeddingExtractorComputeEmbedding":
        unsafe extern "C" fn(Raw, Raw) -> *const c_float,
    drop_embedding = "SherpaOnnxSpeakerEmbeddingExtractorDestroyEmbedding":
        unsafe extern "C" fn(*const c_float),
    diarizer = "SherpaOnnxCreateOfflineSpeakerDiarization":
        unsafe extern "C" fn(*const DiarizerConfig) -> Raw,
    drop_diarizer = "SherpaOnnxDestroyOfflineSpeakerDiarization": unsafe extern "C" fn(Raw),
    process = "SherpaOnnxOfflineSpeakerDiarizationProcess":
        unsafe extern "C" fn(Raw, *const f32, i32) -> Raw,
    drop_result = "SherpaOnnxOfflineSpeakerDiarizationDestroyResult": unsafe extern "C" fn(Raw),
    count = "SherpaOnnxOfflineSpeakerDiarizationResultGetNumSegments":
        unsafe extern "C" fn(Raw) -> i32,
    sorted = "SherpaOnnxOfflineSpeakerDiarizationResultSortByStartTime":
        unsafe extern "C" fn(Raw) -> *const Said,
    drop_segments = "SherpaOnnxOfflineSpeakerDiarizationDestroySegment":
        unsafe extern "C" fn(*const Said),
}

pub struct Sherpa(Functions);

/// An object of the library, that is only used from here and freed once.
struct Owned<'a> {
    library: &'a Functions,
    raw: Raw,
    free: unsafe extern "C" fn(Raw),
}

impl Drop for Owned<'_> {
    fn drop(&mut self) {
        // SAFETY: `free` is the function that ends this kind of object.
        unsafe { (self.free)(self.raw) }
    }
}

impl<'a> Owned<'a> {
    fn new(
        library: &'a Functions,
        raw: Raw,
        free: unsafe extern "C" fn(Raw),
    ) -> Result<Self, Failure> {
        let missing = || "No se pudo cargar el modelo de voces".to_owned();
        (!raw.is_null())
            .then_some(Self { library, raw, free })
            .ok_or_else(missing)
    }
}

pub struct Detector<'a>(Owned<'a>);
pub struct Extractor<'a>(Owned<'a>);
pub struct Diarizer<'a>(Owned<'a>);

fn path(folder: &Path, name: &str) -> Result<CString, Failure> {
    let path = folder.join(name);
    let path = path
        .to_str()
        .ok_or("La carpeta de los modelos no es válida")?;
    CString::new(path).map_err(told)
}

fn length(samples: &[f32]) -> Result<i32, Failure> {
    i32::try_from(samples.len()).map_err(told)
}

impl Sherpa {
    pub fn load(folder: &Path) -> Result<Self, Failure> {
        let [runtime, voices] = NAMES;
        // SAFETY: they are the libraries that came with the hub. The first one is loaded by its
        // path so that the second does not take another one of the system.
        let runtime = unsafe { Library::new(folder.join(runtime)) }.map_err(told)?;
        Box::leak(Box::new(runtime));
        // SAFETY: as above.
        let library = unsafe { Library::new(folder.join(voices)) }.map_err(told)?;
        let library = Box::leak(Box::new(library));
        Ok(Self(Functions::find(library).map_err(told)?))
    }

    pub fn detector(&self, models: &Path) -> Result<Detector<'_>, Failure> {
        let model = path(models, SPEECH_DETECTION)?;
        let config = DetectorConfig {
            silero: Silero {
                model: model.as_ptr(),
                threshold: 0.5,
                min_silence: 0.3,
                min_speech: 0.25,
                window: 512,
                max_speech: 25.0,
            },
            sample_rate: RATE as i32,
            threads: 1,
            provider: null(),
            debug: 0,
            ten: Silero {
                model: null(),
                threshold: 0.0,
                min_silence: 0.0,
                min_speech: 0.0,
                window: 0,
                max_speech: 0.0,
            },
        };
        // SAFETY: the texts of `config` live until it returns, and it keeps a copy.
        let raw = unsafe { (self.0.detector)(&raw const config, REMEMBERED) };
        Owned::new(&self.0, raw, self.0.drop_detector).map(Detector)
    }

    pub fn extractor(&self, models: &Path) -> Result<Extractor<'_>, Failure> {
        let model = path(models, EMBEDDING)?;
        let config = extractor(&model);
        // SAFETY: as in `detector`.
        let raw = unsafe { (self.0.extractor)(&raw const config) };
        Owned::new(&self.0, raw, self.0.drop_extractor).map(Extractor)
    }

    pub fn diarizer(&self, models: &Path) -> Result<Diarizer<'_>, Failure> {
        let (segmentation, embedding) = (path(models, SEGMENTATION)?, path(models, EMBEDDING)?);
        let config = DiarizerConfig {
            segmentation: Pyannote {
                model: segmentation.as_ptr(),
                window_shift: 0.0,
            },
            threads: 2,
            debug: 0,
            provider: null(),
            embedding: extractor(&embedding),
            clusters: -1,
            threshold: 0.5,
            confidence: 0,
            min_on: 0.3,
            min_off: 0.5,
        };
        // SAFETY: as in `detector`.
        let raw = unsafe { (self.0.diarizer)(&raw const config) };
        Owned::new(&self.0, raw, self.0.drop_diarizer).map(Diarizer)
    }
}

fn extractor(model: &CString) -> ExtractorConfig {
    ExtractorConfig {
        model: model.as_ptr(),
        threads: 2,
        debug: 0,
        provider: null(),
    }
}

impl Detector<'_> {
    pub fn hear(&self, samples: &[f32]) {
        let Ok(count) = length(samples) else { return };
        // SAFETY: it copies the `count` samples.
        unsafe { (self.0.library.hear)(self.0.raw, samples.as_ptr(), count) }
    }

    pub fn flush(&self) {
        // SAFETY: the object is alive.
        unsafe { (self.0.library.flush)(self.0.raw) }
    }

    /// The first sample of what was said and how many there are.
    pub fn next(&self) -> Option<(f64, f64)> {
        let (library, raw) = (self.0.library, self.0.raw);
        // SAFETY: the object is alive, and the segment is read before it is freed.
        unsafe {
            if (library.is_empty)(raw) != 0 {
                return None;
            }
            let front = (library.front)(raw);
            let heard = front
                .as_ref()
                .map(|heard| (heard.start as f64, f64::from(heard.count)));
            if !front.is_null() {
                (library.drop_heard)(front);
            }
            (library.pop)(raw);
            heard
        }
    }
}

impl Extractor<'_> {
    /// How the voice of `samples` is; `None` when they are too few for the model.
    pub fn voice(&self, samples: &[f32]) -> Result<Option<Vec<f32>>, Failure> {
        let (library, raw) = (self.0.library, self.0.raw);
        let count = length(samples)?;
        // SAFETY: the object is alive.
        let stream = unsafe { (library.stream)(raw) };
        let stream = Owned::new(library, stream, library.drop_stream)?;
        // SAFETY: both objects are alive, the samples are copied and the vector, that has as many
        // values as the model says, is copied before it is freed.
        unsafe {
            (library.accept)(stream.raw, RATE as i32, samples.as_ptr(), count);
            (library.finished)(stream.raw);
            if (library.is_ready)(raw, stream.raw) == 0 {
                return Ok(None);
            }
            let dimensions = usize::try_from((library.dimensions)(raw)).map_err(told)?;
            let vector = (library.compute)(raw, stream.raw);
            if vector.is_null() {
                return Err("El modelo de voces no respondió".to_owned());
            }
            let voice = std::slice::from_raw_parts(vector, dimensions).to_vec();
            (library.drop_embedding)(vector);
            Ok(Some(voice))
        }
    }
}

impl Diarizer<'_> {
    /// When each speaker starts and ends, in seconds.
    pub fn segments(&self, samples: &[f32]) -> Result<Vec<(f64, f64, i32)>, Failure> {
        let library = self.0.library;
        let count = length(samples)?;
        // SAFETY: the object is alive and `samples` holds `count`.
        let result = unsafe { (library.process)(self.0.raw, samples.as_ptr(), count) };
        if result.is_null() {
            return Ok(Vec::new());
        }
        let result = Owned::new(library, result, library.drop_result)?;
        // SAFETY: the list has as many segments as it says, and it is copied before it is freed.
        let said = unsafe {
            let count = usize::try_from((library.count)(result.raw)).unwrap_or_default();
            let first = (library.sorted)(result.raw);
            if first.is_null() || count == 0 {
                return Ok(Vec::new());
            }
            let said = std::slice::from_raw_parts(first, count).to_vec();
            (library.drop_segments)(first);
            said
        };
        let one = |said: Said| (f64::from(said.start), f64::from(said.end), said.speaker);
        Ok(said.into_iter().map(one).collect())
    }
}
