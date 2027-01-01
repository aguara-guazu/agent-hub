//! The downloads and the processes, with a server and a program that take the place of the real
//! ones.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_infer::Local;
use hub_infer::assets::{Asset, EMBEDDING, SEGMENTATION, SPEECH_DETECTION};
use hub_infer::download::{Mirror, Source};
use hub_infer::model::Shared;
use hub_infer::profile::File;
use hub_infer::worker::Program;
use hub_js::{JsValue, stringify};
use hub_memory::JobFailure;
use hub_memory::ai::{AiConfig, Infer as _};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines, LocalModel};
use hub_memory::transcriptions::runtime::{Embedded, MediaEngines, PageUse, Region, Tool};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;
use tokio::sync::Notify;

const TEXT: LocalModel = LocalModel::Embeddings;

/// `sha256` of 9 MiB of `a`, of `{}` and of `listo`.
static MODEL: [File; 2] = [
    File {
        name: "config.json",
        bytes: 2,
        sha256: "44136fa355b3678a1146ad16f7e8649e94fb4fc21fe77e8310c060f61caaff8a",
    },
    File {
        name: "onnx/model.onnx_data",
        bytes: 9 * 1024 * 1024,
        sha256: "23ff721b5953999b01acf7b12c7e80f3ee453299b2f0b34b13b116977daef908",
    },
];
const fn asset(name: &'static str) -> Asset {
    Asset {
        name,
        origin: "",
        path: "/ffmpeg",
        bytes: None,
        sha256: "fee981365e329cbf45bdaecc332777df1aae93ce69e21e223f1bd8b6868f4a95",
    }
}

static ASSETS: [Asset; 1] = [asset(if cfg!(windows) {
    "ffmpeg.exe"
} else {
    "ffmpeg"
})];
static VOICES: [Asset; 3] = [
    asset(SEGMENTATION),
    asset(EMBEDDING),
    asset(SPEECH_DETECTION),
];

/// How the server behaves.
#[derive(Default)]
struct Behaviour {
    /// The ranges that were asked, with their file.
    asked: Mutex<Vec<String>>,
    /// Requests from this one on do not finish.
    stuck_from: AtomicUsize,
    /// What it says instead of the file.
    instead: Mutex<Option<&'static str>>,
    changed: Mutex<Option<u8>>,
    /// It sends this many bytes and the rest once it is told to.
    held: Mutex<Option<(usize, Arc<Notify>)>>,
}

fn content(path: &str) -> Vec<u8> {
    match path {
        "/ffmpeg" => b"listo".to_vec(),
        path if path.ends_with("config.json") => b"{}".to_vec(),
        _ => vec![b'a'; 9 * 1024 * 1024],
    }
}

async fn serve() -> (String, Arc<Behaviour>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let behaviour = Arc::new(Behaviour::default());
    behaviour.stuck_from.store(usize::MAX, Ordering::SeqCst);
    let told = behaviour.clone();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let behaviour = told.clone();
            tokio::spawn(async move {
                let mut stream = BufReader::new(stream);
                let (mut path, mut range) = (String::new(), None);
                loop {
                    let mut line = String::new();
                    if stream.read_line(&mut line).await.unwrap_or_default() == 0 {
                        return;
                    }
                    if let Some(rest) = line.strip_prefix("GET ") {
                        rest.split(' ').next().unwrap().clone_into(&mut path);
                    } else if let Some(rest) = line.strip_prefix("range: bytes=") {
                        let (from, to) = rest.trim().split_once('-').unwrap();
                        range = Some((from.parse().unwrap(), to.parse::<usize>().unwrap()));
                    } else if line == "\r\n" {
                        break;
                    }
                }
                let count = {
                    let mut asked = behaviour.asked.lock().unwrap();
                    let name = path.rsplit('/').next().unwrap();
                    asked.push(range.map_or(name.to_owned(), |(a, b)| format!("{name} {a}-{b}")));
                    asked.len()
                };
                let instead = *behaviour.instead.lock().unwrap();
                if let Some(instead) = instead {
                    let _ = stream.write_all(instead.as_bytes()).await;
                    return;
                }
                let mut whole = content(&path);
                if let Some(first) = *behaviour.changed.lock().unwrap() {
                    whole[0] = first;
                }
                let head = match range {
                    None => format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n", whole.len()),
                    Some((a, b)) => format!(
                        "HTTP/1.1 206 Partial Content\r\ncontent-length: {}\r\ncontent-range: bytes {a}-{b}/{}\r\n",
                        b + 1 - a,
                        whole.len()
                    ),
                };
                let head = format!("{head}connection: close\r\n\r\n");
                let part = range.map_or(&whole[..], |(a, b)| &whole[a..=b]);
                stream.write_all(head.as_bytes()).await.unwrap();
                let held = behaviour.held.lock().unwrap().clone();
                if let Some((first, rest)) = held {
                    stream.write_all(&part[..first]).await.unwrap();
                    stream.flush().await.unwrap();
                    rest.notified().await;
                    let _ = stream.write_all(&part[first..]).await;
                    return;
                }
                if count >= behaviour.stuck_from.load(Ordering::SeqCst) {
                    let _ = stream.write_all(&part[..part.len() / 2]).await;
                    let _ = stream.flush().await;
                    std::future::pending::<()>().await;
                }
                let _ = stream.write_all(part).await;
            });
        }
    });
    (origin, behaviour)
}

struct Here {
    local: Local,
    folder: PathBuf,
    server: Arc<Behaviour>,
}

impl Here {
    async fn new(idle: Duration) -> Self {
        Self::with(idle, &ASSETS).await
    }

    async fn with(idle: Duration, assets: &'static [Asset]) -> Self {
        let folder = std::env::temp_dir().join(format!("hub-infer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
        Self::over(folder, idle, assets).await
    }

    /// Another one over the same folder, as the app beside the core, with a server of its own.
    async fn over(folder: PathBuf, idle: Duration, assets: &'static [Asset]) -> Self {
        let (origin, server) = serve().await;
        let shared = Shared {
            program: Program {
                executable: env!("CARGO_BIN_EXE_infer-stand-in").into(),
                libraries: folder.clone(),
            },
            source: Source {
                client: reqwest::Client::builder().no_proxy().build().unwrap(),
                mirror: Some(Mirror {
                    origin,
                    model: &MODEL,
                    assets,
                }),
            },
            idle,
        };
        Self {
            local: Local::new(&folder, shared),
            folder,
            server,
        }
    }

    async fn installed() -> Self {
        let here = Self::new(Duration::from_secs(30)).await;
        here.local.install(TEXT).unwrap();
        let status = here.settled(TEXT).await;
        assert_eq!(status["state"], "ready", "{status:?}");
        std::fs::remove_file(here.folder.join("starts")).unwrap();
        here
    }

    fn status(&self, model: LocalModel) -> serde_json::Value {
        serde_json::from_str(&stringify(&self.local.model(model))).unwrap()
    }

    async fn settled(&self, model: LocalModel) -> serde_json::Value {
        self.until(model, |status| status["state"] != "downloading")
            .await
    }

    async fn until(
        &self,
        model: LocalModel,
        ready: impl Fn(&serde_json::Value) -> bool,
    ) -> serde_json::Value {
        for _ in 0..1500 {
            let status = self.status(model);
            if ready(&status) {
                return status;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("{}", self.status(model));
    }

    fn models(&self) -> PathBuf {
        self.folder.join("memory/models")
    }

    fn cache(&self) -> PathBuf {
        self.models().join("embeddinggemma-2-native-q8-v1")
    }

    fn weights(&self) -> PathBuf {
        let repository = "onnx-community/embeddinggemma-2-ONNX";
        let revision = "daa72c51243991dfcaf9f9137d2c573d8f7790c0";
        let folder = self.cache().join(repository).join(revision);
        folder.join("onnx/model.onnx_data")
    }

    fn order(&self, what: &str) {
        std::fs::write(self.folder.join("orders"), what).unwrap();
    }

    fn starts(&self) -> usize {
        let starts = std::fs::read_to_string(self.folder.join("starts"));
        starts.unwrap_or_default().lines().count()
    }

    fn asked(&self) -> Vec<String> {
        std::mem::take(&mut *self.server.asked.lock().unwrap())
    }

    async fn first(&self, text: &str, cancel: &Cancel) -> Result<f64, JobFailure> {
        let config = AiConfig::default();
        let texts = vec![text.to_owned(), "otro".to_owned()];
        let found = self.local.embed(&config, texts, true, cancel).await?;
        assert_eq!(found.vectors.len(), 2);
        assert_eq!(found.vectors[1][767], found.vectors[0][0] + 1.0);
        Ok(found.vectors[0][0])
    }
}

impl Drop for Here {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.folder);
    }
}

fn message(failure: &JobFailure) -> (u16, &str) {
    match (&failure.error, &failure.diagnostic) {
        (Some(error), _) => (error.status, error.message.as_str()),
        (None, Some(diagnostic)) => (0, diagnostic),
        (None, None) => (0, "interrupted"),
    }
}

fn keys(status: &JsValue) -> Vec<String> {
    let JsValue::Object(fields) = status else {
        panic!("{status:?}");
    };
    fields
        .iter()
        .map(|(key, _)| key.to_string_lossy())
        .collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_arrives_in_pieces_and_is_tried() {
    let here = Here::new(Duration::from_secs(30)).await;
    assert_eq!(
        here.status(TEXT),
        serde_json::json!({ "model": "embeddinggemma-2-native-q8-v1", "state": "missing",
            "loaded": false, "active_requests": 0, "idle_ms": 30000 })
    );
    let failure = here.first("hola", &Cancel::never()).await.unwrap_err();
    let missing = "Descargá el módulo local desde Memoria → Fuentes y ajustes";
    assert_eq!(message(&failure), (409, missing));

    let started = here.local.install(TEXT).unwrap();
    assert_eq!(
        started.get("state").unwrap(),
        &JsValue::String("downloading".into())
    );
    // Asking again does not start another.
    here.local.install(TEXT).unwrap();
    let status = here.settled(TEXT).await;
    assert_eq!(status["state"], "ready");
    assert_eq!(status["file"], "Comprobando el módulo local…");
    assert_eq!(status["loaded"], false);
    assert_eq!(
        here.asked(),
        [
            "config.json 0-1",
            "model.onnx_data 0-8388607",
            "model.onnx_data 8388608-9437183"
        ]
    );
    assert_eq!(here.starts(), 1);
    let marker = std::fs::read_to_string(here.cache().join("ready.json")).unwrap();
    assert_eq!(
        marker,
        r#"{"revision":"daa72c51243991dfcaf9f9137d2c573d8f7790c0"}"#
    );
    // What is here is not downloaded again.
    std::fs::remove_file(here.cache().join("ready.json")).unwrap();
    assert_eq!(here.status(TEXT)["state"], "missing");
    here.local.install(TEXT).unwrap();
    assert_eq!(here.settled(TEXT).await["state"], "ready");
    assert!(here.asked().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_cancelled_download_goes_on_from_where_it_was() {
    let here = Here::new(Duration::from_secs(30)).await;
    here.server.stuck_from.store(3, Ordering::SeqCst);
    here.local.install(TEXT).unwrap();
    let half = |status: &serde_json::Value| status["loaded"] == 8_388_608 + 524_288;
    let status = here.until(TEXT, half).await;
    assert_eq!(status["file"], "onnx/model.onnx_data");
    assert_eq!(status["total"], 9_437_184);
    let order = ["model", "state", "loaded", "active_requests", "idle_ms"];
    let own = ["file", "total", "percent"];
    assert_eq!(keys(&here.local.model(TEXT)), [&order[..], &own].concat());

    let told = here.local.cancel(TEXT).await.unwrap();
    let error = told.get("error").unwrap();
    assert_eq!(
        error,
        &JsValue::String("Descarga cancelada. Podés reintentar.".into())
    );
    assert_eq!(here.status(TEXT)["state"], "error");
    assert_eq!(here.starts(), 0);
    here.asked();
    here.server.stuck_from.store(usize::MAX, Ordering::SeqCst);
    here.local.install(TEXT).unwrap();
    let status = here.settled(TEXT).await;
    assert_eq!(
        (&status["state"], status.get("error")),
        (&"ready".into(), None)
    );
    assert_eq!(here.asked(), ["model.onnx_data 8912896-9437183"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_download_that_is_not_the_published_one_is_refused() {
    let here = Here::new(Duration::from_secs(30)).await;
    let refused = async |message: &str| {
        here.local.install(TEXT).unwrap();
        let status = here.settled(TEXT).await;
        assert_eq!(
            (status["state"].as_str(), status["error"].as_str()),
            (Some("error"), Some(message))
        );
    };
    *here.server.instead.lock().unwrap() =
        Some("HTTP/1.1 200 OK\r\ncontent-length: 2\r\nconnection: close\r\n\r\n{}");
    refused("El servidor no pudo reanudar la descarga del modelo. Reintentá desde Ajustes.").await;
    *here.server.instead.lock().unwrap() = Some(
        "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-1/2\r\ncontent-length: 3\r\nconnection: close\r\n\r\n{} ",
    );
    refused("El servidor devolvió una descarga de tamaño inesperado").await;
    *here.server.instead.lock().unwrap() = Some(
        "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-1/2\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
    );
    refused("La descarga no avanzó. Reintentá desde Ajustes.").await;
    *here.server.instead.lock().unwrap() = Some("");
    refused("No se pudo descargar. Revisá la conexión y reintentá.").await;
    *here.server.instead.lock().unwrap() = None;
    *here.server.changed.lock().unwrap() = Some(b'x');
    refused("La descarga del modelo no coincide con su huella. Reintentá desde Ajustes.").await;
    *here.server.changed.lock().unwrap() = None;
    here.order("refuse el modelo no abre");
    refused("el modelo no abre").await;
    here.order("leave");
    refused("El motor de embeddings se cerró (3)").await;
    assert!(!here.cache().join("ready.json").exists());
    here.order("");
    here.local.install(TEXT).unwrap();
    assert_eq!(here.settled(TEXT).await["state"], "ready");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_serves_one_request_after_the_other() {
    let here = Here::installed().await;
    let never = Cancel::never();
    assert_eq!(here.first("hola", &never).await.unwrap(), 0.5);
    let status = here.status(TEXT);
    assert_eq!((&status["active_requests"], here.starts()), (&0.into(), 1));

    let (slow, quick, watched) = tokio::join!(
        here.first("slow", &never),
        here.first("hola", &never),
        here.until(TEXT, |status| status["active_requests"] == 2),
    );
    assert_eq!((slow.unwrap(), quick.unwrap()), (0.5, 0.5));
    assert_eq!(watched["state"], "ready");
    assert_eq!(here.starts(), 1);

    // It gave an answer that cannot be used, and goes on.
    let failure = here.first("refuse", &never).await.unwrap_err();
    assert_eq!(message(&failure), (0, "no pude"));
    let failure = here.first("short", &never).await.unwrap_err();
    assert_eq!(
        message(&failure),
        (0, "EmbeddingGemma 2 devolvió vectores inválidos")
    );
    // It left, and another takes its place.
    let failure = here.first("leave", &never).await.unwrap_err();
    assert_eq!(
        message(&failure),
        (0, "El motor de embeddings se cerró (7)")
    );
    assert_eq!(here.first("hola", &never).await.unwrap(), 2000.5);
    assert_eq!(here.starts(), 3);
}

#[tokio::test(flavor = "multi_thread")]
async fn whoever_leaves_does_not_hold_the_others() {
    let here = Here::installed().await;
    let (stop, cancel) = Cancel::pair();
    let (waits, waiting) = Cancel::pair();
    let never = Cancel::never();
    let leave = async {
        let waiting =
            |status: &serde_json::Value| status["active_requests"] == 3 && status["loaded"] == true;
        here.until(TEXT, waiting).await;
        waits.cancel();
        here.until(TEXT, |status| status["active_requests"] == 2)
            .await;
        stop.cancel();
    };
    // Each one comes after the one before.
    let after = async |count: u32, cancel: &Cancel| {
        here.until(TEXT, |status| status["active_requests"] == count)
            .await;
        here.first("hola", cancel).await
    };
    let (hung, second, third, ()) = tokio::join!(
        here.first("hang", &cancel),
        after(1, &waiting),
        after(2, &never),
        leave,
    );
    assert_eq!(message(&hung.unwrap_err()), (0, "interrupted"));
    assert_eq!(message(&second.unwrap_err()), (0, "interrupted"));
    // The process of the first one ended with it.
    assert_eq!(third.unwrap(), 1000.5);

    let (_stopped, stopped) = {
        let (stop, stopped) = Cancel::pair();
        stop.cancel();
        (stop, stopped)
    };
    let failure = here.first("hola", &stopped).await.unwrap_err();
    assert_eq!(message(&failure), (0, "interrupted"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_that_does_not_load_is_downloaded_again() {
    let here = Here::installed().await;
    here.order("refuse no abre");
    let never = Cancel::never();
    let failure = here.first("hola", &never).await.unwrap_err();
    assert_eq!(message(&failure), (0, "no abre"));
    let status = here.status(TEXT);
    assert_eq!(
        (status["state"].as_str(), status["error"].as_str()),
        (Some("error"), Some("no abre"))
    );
    here.order("");
    here.asked();
    here.local.install(TEXT).unwrap();
    assert_eq!(here.settled(TEXT).await["state"], "ready");
    assert!(here.asked().is_empty());

    let file = std::fs::File::options().write(true).open(here.weights());
    file.unwrap().set_len(5).unwrap();
    let failure = here.first("hola", &never).await.unwrap_err();
    let incomplete = "El modelo local está incompleto. Reintentá su descarga desde Ajustes.";
    assert_eq!(message(&failure), (0, incomplete));
    // The five bytes are the start of the download.
    here.local.install(TEXT).unwrap();
    assert_eq!(here.settled(TEXT).await["state"], "ready");
    assert_eq!(here.asked()[0], "model.onnx_data 5-8388612");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_process_leaves_after_a_while_without_requests() {
    let here = Here::new(Duration::from_millis(300)).await;
    here.local.install(TEXT).unwrap();
    here.settled(TEXT).await;
    let never = Cancel::never();
    // The next request comes before the wait ends, and the wait starts again.
    for _ in 0..4 {
        assert_eq!(here.first("hola", &never).await.unwrap(), 1000.5);
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(here.first("hola", &never).await.unwrap(), 2000.5);

    here.local.close().await;
    let failure = here.first("hola", &never).await.unwrap_err();
    assert_eq!(
        message(&failure),
        (503, "El motor de embeddings está cerrado")
    );
    let refused = here.local.install(TEXT).unwrap_err();
    assert_eq!(
        (refused.status, refused.message.as_str()),
        (503, "El motor de embeddings está cerrado")
    );
    let refused = here.local.install(LocalModel::Decoder).unwrap_err();
    assert_eq!(
        (refused.status, refused.message.as_str()),
        (503, "El Hub está cerrado")
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn a_model_unloaded_leaves_once_its_request_ends() {
    let here = Here::installed().await;
    let never = Cancel::never();
    Engines::unload(&here.local, TEXT).await.unwrap();
    assert_eq!(
        (here.starts(), &here.status(TEXT)["loaded"]),
        (0, &false.into())
    );
    assert_eq!(here.first("hola", &never).await.unwrap(), 0.5);
    assert_eq!(here.status(TEXT)["loaded"], true);

    let unload = async {
        here.until(TEXT, |status| status["active_requests"] == 1)
            .await;
        Engines::unload(&here.local, TEXT).await.unwrap();
        here.status(TEXT)
    };
    let (slow, left) = tokio::join!(here.first("slow", &never), unload);
    // The same process answered what it had, and only then it left.
    assert_eq!(slow.unwrap(), 0.5);
    assert_eq!(
        (&left["loaded"], &left["state"]),
        (&false.into(), &"ready".into())
    );

    assert_eq!(here.first("hola", &never).await.unwrap(), 1000.5);
    assert_eq!(here.starts(), 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn texts_over_the_limits_do_not_reach_the_model() {
    let here = Here::installed().await;
    let config = AiConfig::default();
    let never = Cancel::never();
    // Two units each.
    let most = "😀".repeat(10_000);
    for (texts, sound) in [
        (vec![], false),
        (vec!["a".to_owned(); 64], true),
        (vec!["a".to_owned(); 65], false),
        (vec![most.clone()], true),
        (vec![format!("{most}a")], false),
    ] {
        let count = texts.len();
        match here.local.embed(&config, texts, false, &never).await {
            Ok(found) => assert_eq!((found.vectors.len(), sound), (count, true)),
            Err(failure) => {
                assert_eq!(
                    message(&failure),
                    (0, "El motor local recibió textos inválido")
                );
                assert!(!sound);
            }
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn only_sound_files_reach_the_models() {
    const MIB: usize = 1024 * 1024;
    let here = Here::new(Duration::from_secs(30)).await;
    let never = Cancel::never();
    let missing = here.local.embed_media(Embedded::Image(b"x"), &never).await;
    let message_of = |failure: JobFailure| {
        let (status, text) = message(&failure);
        (status, text.to_owned())
    };
    let asks = "Descargá el módulo local desde Memoria → Fuentes y ajustes";
    assert_eq!(message_of(missing.unwrap_err()), (409, asks.to_owned()));
    for model in [LocalModel::Vision, LocalModel::Audio] {
        here.local.install(model).unwrap();
        assert_eq!(here.settled(model).await["state"], "ready");
    }

    let most = vec![1; 64 * MIB];
    let more = vec![1; 64 * MIB + 1];
    let frames = |count: usize, bytes: usize| vec![vec![1; bytes]; count];
    let (few, many, too_many) = (frames(2, 3), frames(360, 1), frames(361, 1));
    let (heavy, too_heavy) = (frames(8, 64 * MIB), frames(9, 60 * MIB));
    let (empty, none) = (vec![vec![1], vec![]], frames(0, 0));
    let video = |frames, seconds| Embedded::Video { frames, seconds };
    let (sound, long) = (vec![0.5; 480_000], vec![0.5; 480_001]);
    let cases = [
        (Embedded::Image(b""), Err("imagen")),
        (Embedded::Image(&most), Ok((1, 64 * MIB))),
        (Embedded::Image(&more), Err("imagen")),
        (video(&few, 5.0), Ok((2, 6))),
        (video(&many, 1800.0), Ok((360, 360))),
        (video(&too_many, 5.0), Err("video")),
        (video(&none, 5.0), Err("video")),
        (video(&empty, 5.0), Err("video")),
        (video(&few, 0.0), Err("video")),
        (video(&few, 1800.1), Err("video")),
        (video(&few, f64::NAN), Err("video")),
        (video(&heavy, 5.0), Ok((8, 512 * MIB))),
        (video(&too_heavy, 5.0), Err("video")),
        (Embedded::Audio(&[]), Err("audio")),
        (Embedded::Audio(&sound), Ok((1, 4 * 480_000))),
        (Embedded::Audio(&long), Err("audio")),
        (Embedded::Audio(&[0.0, f32::INFINITY]), Err("audio")),
    ];
    for (index, (input, expected)) in cases.into_iter().enumerate() {
        let told = here.local.embed_media(input, &never).await;
        let told = told.map(|vector| {
            assert_eq!(vector.len(), 768);
            (vector[0] as usize, vector[1] as usize)
        });
        let refused = |what| (0, format!("El motor local recibió {what} inválido"));
        assert_eq!(
            told.map_err(message_of),
            expected.map_err(refused),
            "{index}"
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_is_said_comes_with_its_times() {
    let here = Here::new(Duration::from_secs(30)).await;
    for model in [LocalModel::Speech, LocalModel::SpeechSmall] {
        here.local.install(model).unwrap();
        assert_eq!(here.settled(model).await["state"], "ready");
    }
    std::fs::remove_file(here.folder.join("starts")).unwrap();
    let never = Cancel::never();
    let say = async |model, samples: &[f32], language: &str| {
        let told = here
            .local
            .transcribe(model, samples, language, &never)
            .await;
        let told = told.map_err(|failure| message(&failure).1.to_owned())?;
        let told = told.into_iter().map(|one| (one.start, one.end, one.text));
        Ok::<_, String>(told.collect::<Vec<_>>())
    };
    let expected = |language: &str, process: usize| {
        Ok(vec![
            (0.5, Some(1.0), format!(" {language}")),
            (1.0, None, format!(" {process}:8")),
        ])
    };
    let (base, small) = (LocalModel::Speech, LocalModel::SpeechSmall);
    assert_eq!(say(base, &[0.0; 2], "es").await, expected("es", 0));
    assert_eq!(say(small, &[0.0; 2], "en").await, expected("en", 1));
    assert_eq!(say(base, &[0.0; 2], "pt").await, expected("pt", 0));
    let wrong = |what: &str| Err(format!("El motor local recibió {what} inválido"));
    let twenty = "a".repeat(20);
    assert_eq!(say(base, &[], "es").await, wrong("audio"));
    assert_eq!(say(base, &[f32::NAN], "es").await, wrong("audio"));
    assert_eq!(say(base, &[0.0; 2], "").await, wrong("idioma"));
    assert_eq!(say(base, &[0.0; 2], &twenty).await, expected(&twenty, 0));
    let more = format!("{twenty}a");
    assert_eq!(say(base, &[0.0; 2], &more).await, wrong("idioma"));
    // A phrase without a start is of no use.
    assert_eq!(say(base, &[0.0; 2], "nunca").await, wrong("transcripción"));

    // Its memory comes back also when the work was cancelled.
    let (stop, cancelled) = Cancel::pair();
    stop.cancel();
    assert_eq!(here.status(base)["loaded"], true);
    MediaEngines::unload(&here.local, base, &cancelled)
        .await
        .unwrap();
    assert_eq!(here.status(base)["loaded"], false);
    assert_eq!(here.status(small)["loaded"], true);
    assert_eq!(say(base, &[0.0; 2], "es").await, expected("es", 2));
}

fn told<T>(told: Result<T, JobFailure>) -> Result<T, (u16, String)> {
    told.map_err(|failure| {
        let (status, text) = message(&failure);
        (status, text.to_owned())
    })
}

#[tokio::test(flavor = "multi_thread")]
async fn each_recording_has_a_process_of_its_own() {
    let here = Here::with(Duration::from_secs(30), &VOICES).await;
    let (local, never) = (&here.local, Cancel::never());
    let track = |name: &str, length: usize| {
        let path = here.folder.join(name);
        std::fs::write(&path, vec![0; length]).unwrap();
        path
    };
    let pcm = track("pcm", 12);
    let wrong = |status, text: &str| (status, text.to_owned());
    let missing = wrong(409, "Descargá el módulo desde Ajustes");
    assert_eq!(
        told(local.detect_speech(&pcm, &never).await),
        Err(missing.clone())
    );
    assert_eq!(
        told(local.voiceprint(&pcm, &[(0.0, 1.0)], &never).await),
        Err(missing)
    );
    // Nobody is asked how the voice of nothing is.
    assert_eq!(told(local.voiceprint(&pcm, &[], &never).await), Ok(None));
    let model = LocalModel::Diarization;
    local.install(model).unwrap();
    assert_eq!(here.settled(model).await["state"], "ready");
    assert_eq!(here.starts(), 0);

    let region = |start, end| Region { start, end };
    let speech = vec![region(0.5, 12.0)];
    assert_eq!(told(local.detect_speech(&pcm, &never).await), Ok(speech));
    let apart = async |speech: Option<&[Region]>| {
        let told = local.diarize(&pcm, speech, &never).await.unwrap();
        let turns = told.turns.iter();
        let turns: Vec<_> = turns.map(|it| (it.start, it.end, it.voice)).collect();
        assert_eq!(turns, [(0.0, 1.0, 2), (1.0, 1.5, 0)]);
        let voices = told.voices.into_iter();
        let voices = voices.map(|it| (it.voice, it.seconds, it.embedding));
        voices.collect::<Vec<_>>()
    };
    let second = (2, 4.0, vec![5.0, 6.0]);
    let given = [region(1.0, 2.0), region(4.0, 8.0)];
    assert_eq!(
        apart(None).await,
        [(1, 2.5, vec![0.0, 0.0]), second.clone()]
    );
    assert_eq!(apart(Some(&[])).await[0], (1, 2.5, vec![0.0, 0.0]));
    assert_eq!(
        apart(Some(&given)).await,
        [(1, 2.5, vec![4.0, 15.0]), second]
    );
    let voice = async |spans| told(local.voiceprint(&pcm, spans, &never).await);
    assert_eq!(voice(&[(1.0, 2.0)]).await, Ok(Some(vec![1.0, 2.0])));
    assert_eq!(voice(&[(-1.0, 2.0)]).await, Ok(None));
    assert_eq!(here.starts(), 6);

    let refused = told(local.detect_speech(&track("nada", 0), &never).await);
    assert_eq!(refused, Err(wrong(422, "Detección de habla: pista vacía")));
    let left = told(local.detect_speech(&track("roto", 7), &never).await);
    let closed = "Detección de habla: el proceso se cerró (9)";
    assert_eq!(left, Err(wrong(422, closed)));
    let (stop, cancelled) = Cancel::pair();
    here.order("hang");
    let stop = async {
        tokio::time::sleep(Duration::from_millis(200)).await;
        stop.cancel();
    };
    let (left, ()) = tokio::join!(local.voiceprint(&pcm, &[(0.0, 1.0)], &cancelled), stop);
    let left = told(left);
    assert_eq!(left, Err(wrong(499, "Separación de voces: cancelado")));

    // A model that changed is not used.
    let folder = here.models().join("diarization-pyannote3-titanet-small-v1");
    std::fs::write(folder.join(EMBEDDING), "otro").unwrap();
    here.order("");
    assert!(local.detect_speech(&pcm, &never).await.is_ok());
    let changed = "El módulo local cambió. Reintentá la descarga desde Ajustes.";
    let left = told(local.voiceprint(&pcm, &[(0.0, 1.0)], &never).await);
    assert_eq!(left, Err(wrong(409, changed)));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reader_of_images_stays_a_while() {
    let here = Here::new(Duration::from_millis(300)).await;
    let (local, never) = (&here.local, Cancel::never());
    let read = async |image: &[u8]| {
        let found = told(local.recognize(image, &never).await)?;
        assert_eq!(
            (found.width, found.height, found.confidence),
            (40, 30, 90.0)
        );
        let [part] = &found.paragraphs.unwrap()[..] else {
            panic!("one paragraph");
        };
        let area = (part.x0, part.y0, part.x1, part.y1);
        assert_eq!((area, part.confidence), ((1.0, 2.0, 3.0, 4.0), 91.0));
        assert_eq!(part.text, "Document");
        Ok(found.text)
    };
    let wrong = |status, text: &str| Err((status, text.to_owned()));
    assert_eq!(read(b"abc").await, wrong(409, "Falta descargar OCR local"));
    local.install(LocalModel::Ocr).unwrap();
    assert_eq!(here.settled(LocalModel::Ocr).await["state"], "ready");
    assert_eq!(read(b"abc").await.unwrap(), "0:3");
    assert_eq!(read(b"refuse").await, wrong(0, "no es una imagen"));
    assert_eq!(read(b"abcd").await.unwrap(), "0:4");
    let closed = wrong(0, "El OCR se cerró antes de terminar");
    assert_eq!(read(b"leave").await, closed);
    assert_eq!(read(b"abcd").await.unwrap(), "1:4");
    tokio::time::sleep(Duration::from_millis(900)).await;
    assert_eq!(read(b"abcd").await.unwrap(), "2:4");
    let (stop, cancelled) = Cancel::pair();
    stop.cancel();
    let left = told(local.recognize(b"abc", &cancelled).await.map(|it| it.text));
    assert_eq!(left, wrong(499, "OCR cancelado"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_tool_is_checked_each_time() {
    let here = Here::new(Duration::from_secs(30)).await;
    let decoder = LocalModel::Decoder;
    assert_eq!(
        here.status(decoder),
        serde_json::json!({ "state": "missing" })
    );
    let executable = || here.local.tool(Tool::Ffmpeg);
    let missing = executable().await.unwrap_err();
    let message = "Descargá el decodificador de audio y video desde Ajustes";
    assert_eq!((missing.status, missing.message.as_str()), (409, message));

    here.server.stuck_from.store(1, Ordering::SeqCst);
    here.local.install(decoder).unwrap();
    here.until(decoder, |status| status["loaded"] == 2).await;
    let told = here.local.cancel(decoder).await.unwrap();
    let cancelled = r#"{"state":"error","file":"FF","loaded":2,"total":5,"percent":40,"error":"Descarga cancelada. Podés reintentar."}"#;
    assert_eq!(stringify(&told), cancelled.replace("FF", ASSETS[0].name));

    here.server.stuck_from.store(usize::MAX, Ordering::SeqCst);
    for (instead, error) in [
        (
            "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            "No se pudo descargar FF (HTTP 404)",
        ),
        (
            "HTTP/1.1 200 OK\r\ncontent-length: 5\r\nconnection: close\r\n\r\nlisti",
            "La descarga no coincide con la huella publicada; reintentá",
        ),
        ("", "No se pudo descargar. Revisá la conexión y reintentá."),
    ] {
        *here.server.instead.lock().unwrap() = Some(instead);
        here.local.install(decoder).unwrap();
        let status = here.settled(decoder).await;
        assert_eq!(status["error"], error.replace("FF", ASSETS[0].name));
    }
    *here.server.instead.lock().unwrap() = None;
    here.local.install(decoder).unwrap();
    assert_eq!(here.settled(decoder).await["state"], "ready");
    let folder = here.models().join("ffmpeg-b6.1.1");
    let mark = std::fs::read_to_string(folder.join("ready.json")).unwrap();
    assert_eq!(mark, format!("[\"{}\"]", ASSETS[0].sha256));
    let path = executable().await.unwrap();
    assert_eq!(path, folder.join(ASSETS[0].name));
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt as _;
        let mode = std::fs::metadata(&path).unwrap().permissions().mode();
        assert_eq!(mode & 0o777, 0o700);
    }
    assert!(std::fs::read_dir(&folder).unwrap().count() == 2);

    std::fs::write(&path, "otra cosa").unwrap();
    let changed = executable().await.unwrap_err();
    let message = "El módulo local cambió. Reintentá la descarga desde Ajustes.";
    assert_eq!((changed.status, changed.message.as_str()), (409, message));
    assert_eq!(here.status(decoder)["state"], "error");
    here.local.install(decoder).unwrap();
    assert_eq!(here.settled(decoder).await["state"], "ready");
    executable().await.unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn the_reader_of_pdf_keeps_the_last_document() {
    let here = Here::new(Duration::from_millis(300)).await;
    let never = Cancel::never();
    let page = |data: &'static [u8], page| here.local.pdf_page(data.to_vec(), page, &never);
    let read = page(b"abc", 2).await.unwrap();
    assert_eq!(
        (read.page, read.pages, read.image.as_slice()),
        (2, 3, &b"imagen"[..])
    );
    page(b"abc", 3).await.unwrap();
    assert_eq!(here.starts(), 1);
    for wrong in [0, 4] {
        let refused = page(b"abc", wrong).await.unwrap_err();
        assert_eq!(
            (refused.status, refused.message.as_str()),
            (422, "La página no existe en este PDF")
        );
    }
    assert_eq!(here.starts(), 1);
    page(b"abcd", 4).await.unwrap();
    assert_eq!(here.starts(), 2);
    let refused = page(b"", 1).await.unwrap_err();
    assert_eq!((refused.status, refused.message.as_str()), (422, "vacío"));
    assert_eq!(here.starts(), 3);

    // Whoever comes while a page is read does not wait for it.
    let slow = PageUse {
        vision: false,
        ocr: true,
    };
    let now = std::time::Instant::now;
    let long = async {
        let read = here.local.pages(b"abc", 1, slow, &never).await.unwrap();
        (read, now())
    };
    let quick = async {
        tokio::time::sleep(Duration::from_millis(100)).await;
        page(b"abc", 1).await.unwrap();
        now()
    };
    let ((read, long), quick) = tokio::join!(long, quick);
    assert!(quick < long);
    assert_eq!((read.text.as_str(), read.needs_ocr), ("3:0", true));
    assert_eq!((read.image, here.starts()), (None, 5));
    // The one that stays is the first one, until nobody asks for a while.
    page(b"abc", 2).await.unwrap();
    assert_eq!(here.starts(), 5);
    tokio::time::sleep(Duration::from_millis(900)).await;
    page(b"abc", 2).await.unwrap();
    assert_eq!(here.starts(), 6);

    let (stop, cancel) = Cancel::pair();
    stop.cancel();
    let refused = here
        .local
        .pdf_page(b"abc".to_vec(), 1, &cancel)
        .await
        .unwrap_err();
    assert_eq!(
        (refused.status, refused.message.as_str()),
        (499, "Procesamiento PDF cancelado")
    );

    here.order("leave");
    let refused = page(b"otro", 1).await.unwrap_err();
    assert_eq!(
        (refused.status, refused.message.as_str()),
        (422, "El lector PDF se cerró antes de terminar")
    );
}

#[cfg(unix)]
#[tokio::test(flavor = "multi_thread")]
async fn a_tool_left_without_its_permission_gets_it() {
    use std::os::unix::fs::PermissionsExt as _;

    let decoder = LocalModel::Decoder;
    let here = Here::new(Duration::from_secs(30)).await;
    // As a download cut between the place of the file and its permission leaves it.
    let folder = here.models().join("ffmpeg-b6.1.1");
    std::fs::create_dir_all(&folder).unwrap();
    let path = folder.join(ASSETS[0].name);
    std::fs::write(&path, "listo").unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();

    here.local.install(decoder).unwrap();
    assert_eq!(here.settled(decoder).await["state"], "ready");
    assert!(here.asked().is_empty());
    let mode = std::fs::metadata(&path).unwrap().permissions().mode();
    assert_eq!(mode & 0o777, 0o700);
}

#[tokio::test(flavor = "multi_thread")]
async fn two_that_download_the_same_do_not_mix_their_files() {
    let decoder = LocalModel::Decoder;
    let core = Here::new(Duration::from_secs(30)).await;
    let rest = Arc::new(Notify::new());
    *core.server.held.lock().unwrap() = Some((2, rest.clone()));
    // What a process that was killed left.
    let folder = core.models().join("ffmpeg-b6.1.1");
    std::fs::create_dir_all(&folder).unwrap();
    let left = folder.join(format!("{}.1-0.download", ASSETS[0].name));
    let ago = std::time::SystemTime::now() - Duration::from_secs(2 * 60 * 60);
    let file = std::fs::File::create(&left).unwrap();
    file.set_modified(ago).unwrap();
    drop(file);
    core.local.install(decoder).unwrap();
    core.until(decoder, |status| status["loaded"] == 2).await;

    let app = std::mem::ManuallyDrop::new(
        Here::over(core.folder.clone(), Duration::from_secs(30), &ASSETS).await,
    );
    *app.server.held.lock().unwrap() = Some((0, Arc::new(Notify::new())));
    app.local.install(decoder).unwrap();
    // Its request leaves once its file is open.
    for _ in 0..1500 {
        if !app.server.asked.lock().unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    rest.notify_one();
    assert_eq!(core.settled(decoder).await["state"], "ready");
    assert_eq!(
        std::fs::read(folder.join(ASSETS[0].name)).unwrap(),
        b"listo"
    );
    assert!(!left.exists());
    // The one that still downloads keeps its own file.
    let downloads = std::fs::read_dir(&folder).unwrap().filter(|entry| {
        let path = entry.as_ref().unwrap().path();
        path.extension().is_some_and(|it| it == "download")
    });
    assert_eq!(downloads.count(), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_shorter_file_that_is_not_the_start_is_downloaded_whole() {
    let here = Here::new(Duration::from_secs(30)).await;
    std::fs::create_dir_all(here.weights().parent().unwrap()).unwrap();
    std::fs::write(here.weights(), "xxxxx").unwrap();
    here.local.install(TEXT).unwrap();
    let refused = "La descarga del modelo no coincide con su huella. Reintentá desde Ajustes.";
    assert_eq!(here.settled(TEXT).await["error"], refused);
    here.asked();
    here.local.install(TEXT).unwrap();
    let status = here.settled(TEXT).await;
    assert_eq!(status["state"], "ready", "{status:?}");
    assert_eq!(here.asked()[0], "model.onnx_data 0-8388607");
}
