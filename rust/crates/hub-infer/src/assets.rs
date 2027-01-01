//! What is downloaded as it was published: the languages of the text recognition, the decoder and
//! the models of the voices. Each file is checked again before it is used.

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError, Weak};
use std::time::Duration;

use hub_contracts::ContractError;
use hub_js::JsValue;
use hub_memory::cancel::{Cancel, CancelHandle};
use hub_memory::data::js;
use hub_memory::transcriptions::runtime::Tool;
use sha2::{Digest as _, Sha256};
use tokio::io::AsyncWriteExt as _;
use tokio::sync::watch;
use tokio::time::timeout;

use crate::download::{HUGGING_FACE, STALL, STALLED, UNREACHED, digest, place};
use crate::model::Shared;
use crate::profile::models;

const REQUEST: Duration = Duration::from_secs(20 * 60);
/// Of a file whose size nobody published.
const MOST: u64 = 30_000_000;
const CANCELLED: &str = "Descarga cancelada. Podés reintentar.";
/// A download that still goes on writes far more often than this.
const ABANDONED: Duration = Duration::from_secs(60 * 60);
static INSTANCES: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Kind {
    Ocr,
    Decoder,
    Diarization,
}

#[derive(Clone, Copy, Debug)]
pub struct Asset {
    pub name: &'static str,
    pub origin: &'static str,
    pub path: &'static str,
    pub bytes: Option<u64>,
    pub sha256: &'static str,
}

const GITHUB: &str = "https://github.com";

macro_rules! tessdata {
    ($name:literal, $sha256:literal) => {
        Asset {
            name: $name,
            origin: "https://raw.githubusercontent.com",
            path: concat!(
                "/naptha/tessdata/806cd9adc8c6e8abc11c782db1818c990576bebc/4.0.0_fast/",
                $name
            ),
            bytes: None,
            sha256: $sha256,
        }
    };
}

const OCR: &[Asset] = &[
    tessdata!(
        "eng.traineddata.gz",
        "18c1ac52b75e35d44735fb6c2a60acfaf23033524653200738e98f0243edb75b"
    ),
    tessdata!(
        "spa.traineddata.gz",
        "8db1167a8c9bb015ac8e97278384c3b07dfa9bc8271569beea071d9e296b4487"
    ),
];

pub const SEGMENTATION: &str = "segmentation.onnx";
pub const EMBEDDING: &str = "embedding.onnx";
pub const SPEECH_DETECTION: &str = "silero_vad.onnx";

/// The turns of a track (pyannote 3.0, MIT), the voiceprints (NeMo TitaNet small, 192 dimensions)
/// and where somebody speaks.
const DIARIZATION: &[Asset] = &[
    Asset {
        name: SEGMENTATION,
        origin: HUGGING_FACE,
        path: "/csukuangfj/sherpa-onnx-pyannote-segmentation-3-0/resolve/9403a6902bb58e3d5ae8c7e77c3422de279db2e0/model.onnx",
        bytes: Some(5_992_913),
        sha256: "220ad67ca923bef2fa91f2390c786097bf305bceb5e261d4af67b38e938e1079",
    },
    Asset {
        name: EMBEDDING,
        origin: GITHUB,
        path: "/k2-fsa/sherpa-onnx/releases/download/speaker-recongition-models/nemo_en_titanet_small.onnx",
        bytes: Some(40_257_283),
        sha256: "ad4a1802485d8b34c722d2a9d04249662f2ece5d28a7a039063ca22f515a789e",
    },
    Asset {
        name: SPEECH_DETECTION,
        origin: GITHUB,
        path: "/k2-fsa/sherpa-onnx/releases/download/asr-models/silero_vad.onnx",
        bytes: Some(643_854),
        sha256: "9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6",
    },
];

const FFMPEG: &str = if cfg!(windows) {
    "ffmpeg.exe"
} else {
    "ffmpeg"
};
const FFPROBE: &str = if cfg!(windows) {
    "ffprobe.exe"
} else {
    "ffprobe"
};

/// A file of ffmpeg-static b6.1.1.
macro_rules! decoder {
    ($name:expr, $published:literal, $bytes:literal, $sha256:literal) => {
        Asset {
            name: $name,
            origin: GITHUB,
            path: concat!(
                "/eugeneware/ffmpeg-static/releases/download/b6.1.1/",
                $published
            ),
            bytes: Some($bytes),
            sha256: $sha256,
        }
    };
}

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
const DECODER: &[Asset] = &[
    decoder!(
        "darwin-arm64.LICENSE",
        "darwin-arm64.LICENSE",
        4_376,
        "cb48bf09a11f5fb576cddb0431c8f5ed0a60157a9ec942adffc13907cbe083f2"
    ),
    decoder!(
        "darwin-arm64.README",
        "darwin-arm64.README",
        1_810,
        "05ba4b92c96605434b1aaae3eedf5a2c280c9607bf78ffca9a5b536d9af2dc6a"
    ),
    decoder!(
        FFMPEG,
        "ffmpeg-darwin-arm64",
        45_568_216,
        "a90e3db6a3fd35f6074b013f948b1aa45b31c6375489d39e572bea3f18336584"
    ),
    decoder!(
        FFPROBE,
        "ffprobe-darwin-arm64",
        45_528_808,
        "bb2db6f5d8cef919da12fbf592119a987202a8c060a886f3cab091f9cab90b64"
    ),
];
#[cfg(all(target_os = "macos", target_arch = "x86_64"))]
const DECODER: &[Asset] = &[
    decoder!(
        "darwin-x64.LICENSE",
        "darwin-x64.LICENSE",
        4_346,
        "2e1d16c72fd74e12063776371da757322f8b77589386532f4fd8634bde7de1af"
    ),
    decoder!(
        "darwin-x64.README",
        "darwin-x64.README",
        6_227,
        "e88a0325f8e5b75210355e37341824f074d3cd82def2125be54c914b62848a36"
    ),
    decoder!(
        FFMPEG,
        "ffmpeg-darwin-x64",
        78_862_176,
        "ebdddc936f61e14049a2d4b549a412b8a40deeff6540e58a9f2a2da9e6b18894"
    ),
    decoder!(
        FFPROBE,
        "ffprobe-darwin-x64",
        78_780_408,
        "fa3add0ce901f7241abe0dfc0155d958fc834aca3f8ce61f87cc712ae669c1e0"
    ),
];
#[cfg(all(target_os = "linux", target_arch = "aarch64"))]
const DECODER: &[Asset] = &[
    decoder!(
        FFMPEG,
        "ffmpeg-linux-arm64",
        51_134_160,
        "6bb182d0d75d23028db82e9e4f723ca69b853d055698486e6984ddb2c06fb8ce"
    ),
    decoder!(
        FFPROBE,
        "ffprobe-linux-arm64",
        50_994_160,
        "d17ae9b4c297d48e2521ba14e417bb0537c6ff77c584cdbcd6bb0d8d0307a2e8"
    ),
    decoder!(
        "linux-arm64.LICENSE",
        "linux-arm64.LICENSE",
        35_147,
        "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903"
    ),
    decoder!(
        "linux-arm64.README",
        "linux-arm64.README",
        2_217,
        "d6777d2fd276b23f0ac6666fa619e88ffe4826521881c7ff83836e30cb4acec2"
    ),
];
#[cfg(all(target_os = "linux", target_arch = "x86_64"))]
const DECODER: &[Asset] = &[
    decoder!(
        FFMPEG,
        "ffmpeg-linux-x64",
        79_826_272,
        "e7e7fb30477f717e6f55f9180a70386c62677ef8a4d4d1a5d948f4098aa3eb99"
    ),
    decoder!(
        FFPROBE,
        "ffprobe-linux-x64",
        79_665_792,
        "4f231a1960d83e403d08f7971e271707bec278a9ae18e21b8b5b03186668450d"
    ),
    decoder!(
        "linux-x64.LICENSE",
        "linux-x64.LICENSE",
        35_147,
        "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903"
    ),
    decoder!(
        "linux-x64.README",
        "linux-x64.README",
        2_235,
        "72f4b1b06d419d22ace6e7cc75f06826f90737345aa0b1736158929f4aacc537"
    ),
];
#[cfg(windows)]
const DECODER: &[Asset] = &[
    decoder!(
        FFMPEG,
        "ffmpeg-win32-x64",
        82_797_568,
        "04e1307997530f9cf2fe35cba2ca7e8875ca91da02f89d6c7243df819c94ad00"
    ),
    decoder!(
        FFPROBE,
        "ffprobe-win32-x64",
        82_668_032,
        "3a7e2dc003dc2cd1472827e4c7c4f056ae1ae0ae7c5bbc580c99b49827351ba4"
    ),
    decoder!(
        "win32-x64.LICENSE",
        "win32-x64.LICENSE",
        35_147,
        "8ceb4b9ee5adedde47b31e975c1d90c73ad27b6b165a1dcd80c7c545eb65b903"
    ),
    decoder!(
        "win32-x64.README",
        "win32-x64.README",
        39_494,
        "a636a7183c58006351acbaf35303c0ed85c6e1320fd4e80de453ba6157de6311"
    ),
];

#[derive(Default)]
struct State {
    installing: Option<CancelHandle>,
    progress: Option<(&'static str, u64, u64)>,
    error: Option<String>,
    closed: bool,
}

pub struct Assets {
    kind: Kind,
    folder: PathBuf,
    /// Of its temporary files: the core and the app share folders and download at the same time.
    own_name: String,
    shared: Arc<Shared>,
    state: Mutex<State>,
    /// Told when an installation ends.
    ended: watch::Sender<()>,
    own: Weak<Self>,
}

fn refused(status: u16, message: impl Into<String>) -> ContractError {
    ContractError::new(status, message.into())
}

impl Assets {
    pub fn new(kind: Kind, memory: &Path, shared: Arc<Shared>) -> Arc<Self> {
        let folder = models(memory).join(match kind {
            Kind::Ocr => "tesseract-eng-spa-fast-v1",
            Kind::Decoder => "ffmpeg-b6.1.1",
            Kind::Diarization => "diarization-pyannote3-titanet-small-v1",
        });
        Arc::new_cyclic(|own| Self {
            kind,
            folder,
            own_name: format!(
                "{}-{}",
                std::process::id(),
                INSTANCES.fetch_add(1, Ordering::Relaxed)
            ),
            shared,
            state: Mutex::default(),
            ended: watch::Sender::new(()),
            own: own.clone(),
        })
    }

    fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub fn files(&self) -> &'static [Asset] {
        if let Some(mirror) = &self.shared.source.mirror {
            return mirror.assets;
        }
        match self.kind {
            Kind::Ocr => OCR,
            Kind::Decoder => DECODER,
            Kind::Diarization => DIARIZATION,
        }
    }

    pub fn folder(&self) -> &Path {
        &self.folder
    }

    /// What says that every file arrived.
    fn mark(&self) -> String {
        let hashes = self.files().iter().map(|file| js(file.sha256));
        hub_js::stringify(&JsValue::Array(hashes.collect()))
    }

    fn marker(&self) -> PathBuf {
        self.folder.join("ready.json")
    }

    pub fn installed(&self) -> bool {
        let is_here = |file: &Asset| {
            let metadata = std::fs::metadata(self.folder.join(file.name));
            metadata.is_ok_and(|metadata| metadata.len() > 0)
        };
        std::fs::read_to_string(self.marker()).is_ok_and(|marker| marker == self.mark())
            && self.files().iter().all(is_here)
    }

    pub fn status(&self) -> JsValue {
        let state = self.state();
        let installed = self.installed();
        let named = match (&state.installing, installed, &state.error) {
            (Some(_), ..) => "downloading",
            (None, true, _) => "ready",
            (None, false, Some(_)) => "error",
            (None, false, None) => "missing",
        };
        let mut fields = vec![("state".into(), js(named))];
        if let Some((file, loaded, total)) = state.progress {
            fields.push(("file".into(), js(file)));
            fields.push(("loaded".into(), js(loaded as f64)));
            fields.push(("total".into(), js(total as f64)));
            if total > 0 {
                fields.push(("percent".into(), js(100.0 * loaded as f64 / total as f64)));
            }
        }
        if let Some(error) = &state.error {
            fields.push(("error".into(), js(error.as_str())));
        }
        JsValue::Object(fields.into_iter().collect())
    }

    pub fn install(&self) -> Result<JsValue, ContractError> {
        {
            let mut state = self.state();
            let installed = self.installed();
            let own = self.own.upgrade().filter(|_| !state.closed);
            let own = own.ok_or_else(|| refused(503, "El Hub está cerrado"))?;
            if state.installing.is_some() || installed {
                drop(state);
                return Ok(self.status());
            }
            let (stop, cancel) = Cancel::pair();
            state.installing = Some(stop);
            state.error = None;
            state.progress = None;
            tokio::spawn(async move {
                let downloaded = cancel.or(own.download()).await;
                let downloaded = match downloaded {
                    Some(downloaded) => downloaded,
                    None => {
                        for file in own.files() {
                            let _ = tokio::fs::remove_file(own.fresh(file)).await;
                        }
                        Err(CANCELLED.to_owned())
                    }
                };
                {
                    let mut state = own.state();
                    state.installing = None;
                    state.error = downloaded.err();
                }
                own.ended.send_replace(());
            });
        }
        Ok(self.status())
    }

    /// Where a file is until it is known to be the published one.
    fn fresh(&self, file: &Asset) -> PathBuf {
        let name = format!("{}.{}.download", file.name, self.own_name);
        self.folder.join(name)
    }

    /// Removes what processes that were killed left of their downloads.
    async fn sweep(&self) {
        let Ok(mut entries) = tokio::fs::read_dir(&self.folder).await else {
            return;
        };
        while let Ok(Some(entry)) = entries.next_entry().await {
            let path = entry.path();
            if path.extension().is_none_or(|it| it != "download") {
                continue;
            }
            let written = entry.metadata().await.and_then(|it| it.modified());
            let age = written.ok().and_then(|at| at.elapsed().ok());
            if age.is_some_and(|age| age > ABANDONED) {
                let _ = tokio::fs::remove_file(path).await;
            }
        }
    }

    async fn download(&self) -> Result<(), String> {
        let written = |error: std::io::Error| error.to_string();
        let mut folder = tokio::fs::DirBuilder::new();
        folder.recursive(true);
        #[cfg(unix)]
        folder.mode(0o700);
        folder.create(&self.folder).await.map_err(written)?;
        self.sweep().await;
        for file in self.files() {
            let path = self.folder.join(file.name);
            if !digest(&path).await.is_ok_and(|hash| hash == file.sha256) {
                let fresh = self.fresh(file);
                let arrived = match self.bring(file, &fresh).await {
                    Ok(()) => place(fresh.clone(), path.clone()).await,
                    Err(error) => Err(error),
                };
                if let Err(error) = arrived {
                    let _ = tokio::fs::remove_file(&fresh).await;
                    return Err(error);
                }
            }
            // Also for a file that was already here: a download cut after its place left it without.
            #[cfg(unix)]
            if [FFMPEG, FFPROBE].contains(&file.name) {
                let mode = std::os::unix::fs::PermissionsExt::from_mode(0o700);
                tokio::fs::set_permissions(&path, mode)
                    .await
                    .map_err(written)?;
            }
        }
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let write = async {
            let mut marker = options.open(self.marker()).await?;
            marker.write_all(self.mark().as_bytes()).await?;
            marker.flush().await
        };
        write.await.map_err(written)
    }

    async fn bring(&self, file: &Asset, fresh: &Path) -> Result<(), String> {
        let written = |error: std::io::Error| error.to_string();
        let mut options = tokio::fs::OpenOptions::new();
        options.create(true).write(true).truncate(true);
        #[cfg(unix)]
        options.mode(0o600);
        let mut output = options.open(fresh).await.map_err(written)?;
        let source = &self.shared.source;
        let url = format!("{}{}", source.origin(file.origin), file.path);
        let asked = source.client.get(url).timeout(REQUEST).send();
        let answer = timeout(STALL, asked).await.map_err(|_| STALLED)?;
        let mut answer = answer.map_err(|_| UNREACHED)?;
        if !answer.status().is_success() {
            let status = answer.status().as_u16();
            return Err(format!(
                "No se pudo descargar {} (HTTP {status})",
                file.name
            ));
        }
        let total = answer.content_length().filter(|length| *length > 0);
        let total = total.or(file.bytes).unwrap_or_default();
        let (mut hash, mut loaded) = (Sha256::new(), 0);
        loop {
            let piece = timeout(STALL, answer.chunk()).await.map_err(|_| STALLED)?;
            let Some(piece) = piece.map_err(|_| UNREACHED)? else {
                break;
            };
            loaded += piece.len() as u64;
            if loaded > file.bytes.unwrap_or(MOST) {
                return Err("La descarga superó el tamaño esperado".to_owned());
            }
            hash.update(&piece);
            output.write_all(&piece).await.map_err(written)?;
            self.state().progress = Some((file.name, loaded, total));
        }
        output.flush().await.map_err(written)?;
        if hex::encode(hash.finalize()) != file.sha256
            || file.bytes.is_some_and(|bytes| bytes != loaded)
        {
            let message = "La descarga no coincide con la huella publicada; reintentá";
            return Err(message.to_owned());
        }
        Ok(())
    }

    /// Waits until a download in course stops.
    pub async fn cancel(&self) -> JsValue {
        let mut ended = self.ended.subscribe();
        loop {
            match &self.state().installing {
                None => break,
                Some(stop) => stop.cancel(),
            }
            if ended.changed().await.is_err() {
                break;
            }
        }
        self.status()
    }

    pub async fn executable(&self, tool: Tool) -> Result<PathBuf, ContractError> {
        if !self.installed() {
            let message = "Descargá el decodificador de audio y video desde Ajustes";
            return Err(refused(409, message));
        }
        self.verified(match tool {
            Tool::Ffmpeg => FFMPEG,
            Tool::Ffprobe => FFPROBE,
        })
        .await
    }

    /// The path of an installed file, once its hash was checked again.
    pub async fn verified(&self, name: &str) -> Result<PathBuf, ContractError> {
        let missing = || refused(409, "Descargá el módulo desde Ajustes");
        let file = self.files().iter().find(|file| file.name == name);
        let file = file.filter(|_| self.installed()).ok_or_else(missing)?;
        let path = self.folder.join(file.name);
        if digest(&path).await.is_ok_and(|hash| hash == file.sha256) {
            return Ok(path);
        }
        let _ = tokio::fs::remove_file(self.marker()).await;
        let message = "El módulo local cambió. Reintentá la descarga desde Ajustes.";
        self.state().error = Some(message.to_owned());
        Err(refused(409, message))
    }

    pub async fn close(&self) {
        self.state().closed = true;
        self.cancel().await;
    }
}
