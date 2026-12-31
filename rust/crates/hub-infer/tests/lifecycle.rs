//! The downloads and the processes, with a server and a program that take the place of the real
//! ones.

#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hub_infer::Local;
use hub_infer::assets::Asset;
use hub_infer::download::{Mirror, Source};
use hub_infer::model::Shared;
use hub_infer::profile::File;
use hub_infer::worker::Program;
use hub_js::{JsValue, stringify};
use hub_memory::JobFailure;
use hub_memory::ai::{AiConfig, Infer as _};
use hub_memory::cancel::Cancel;
use hub_memory::engines::{Engines as _, LocalModel};
use hub_memory::transcriptions::runtime::{PageUse, Tool};
use tokio::io::{AsyncBufReadExt as _, AsyncWriteExt as _, BufReader};
use tokio::net::TcpListener;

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
static ASSETS: [Asset; 1] = [Asset {
    name: if cfg!(windows) {
        "ffmpeg.exe"
    } else {
        "ffmpeg"
    },
    origin: "",
    path: "/ffmpeg",
    bytes: None,
    sha256: "fee981365e329cbf45bdaecc332777df1aae93ce69e21e223f1bd8b6868f4a95",
}];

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
        let folder = std::env::temp_dir().join(format!("hub-infer-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&folder).unwrap();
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
                    assets: &ASSETS,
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
