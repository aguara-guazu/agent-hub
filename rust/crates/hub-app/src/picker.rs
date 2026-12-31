//! The menu of windows and the selection over a picture of `recorder-window.ts` and
//! `speaker-view.ts`, each one in a small window of its own.

use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, PoisonError};

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use hub_desktop::BoxFuture;
use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::transcriptions::speakers::reader::png;
use hub_desktop::modules::transcriptions::speakers::screens::Window;
use hub_desktop::modules::transcriptions::speakers::session::{Choice, Chooser};
use hub_desktop::modules::transcriptions::speakers::view::{Frame, Region, Sample};
use serde_json::{Value, json};
use tauri::webview::NewWindowResponse;
use tauri::{
    AppHandle, Manager as _, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, WindowEvent,
};
use tokio::sync::oneshot;

use crate::window::{apart, destroy, settled};

const LABEL: &str = "picker-";
const SCRIPT: &str = include_str!("../pages/picker.js");
/// `answer://without`: the page reaches nothing of the app.
const ANSWER: &str = "answer";
const LIST: (f64, f64) = (460.0, 440.0);
const PICTURE: (f64, f64) = (860.0, 580.0);

static OPENED: AtomicU64 = AtomicU64::new(0);
/// Held from closing the windows until the new one exists.
static OPENING: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

pub struct Person {
    pub app: AppHandle,
    pub texts: Arc<Texts>,
}

impl Chooser for Person {
    fn choose(&self, windows: Vec<Window>) -> BoxFuture<'_, Choice> {
        Box::pin(choose(&self.app, &self.texts, windows))
    }

    fn mark(&self, picture: Frame) -> BoxFuture<'_, Option<Region>> {
        Box::pin(mark(&self.app, &self.texts, picture))
    }

    fn open(&self, url: &str) -> Result<(), String> {
        crate::system::open(url)
    }
}

/// The window goes with who waits for its answer.
struct Closing(WebviewWindow);

impl Drop for Closing {
    fn drop(&mut self) {
        destroy(&self.0);
    }
}

/// [`Choice::Nothing`] when the window is closed.
pub async fn choose(app: &AppHandle, texts: &Texts, windows: Vec<Window>) -> Choice {
    let say = |key: &str| texts.text(key, &[]);
    let titles: Vec<&str> = windows.iter().map(|window| window.title.as_str()).collect();
    let shown = json!({
        "title": say("tray.recordWindow"),
        "windows": titles,
        "automatic": say("recording.autoSpeaker"),
        "marked": say("recording.markSpeaker"),
        "without": say("recording.noVisual"),
    });
    let ids: Vec<u64> = windows.iter().map(|window| window.id).collect();
    let read = move |url: &Url| {
        let marks = match url.host_str()? {
            "without" => return Some(Choice::Without),
            "cancel" => return Some(Choice::Nothing),
            "automatic" => false,
            "marked" => true,
            _ => return None,
        };
        let at: usize = url.path().trim_start_matches('/').parse().ok()?;
        let id = *ids.get(at)?;
        Some(Choice::Window { id, marks })
    };
    let answered = ask(app, texts, LIST, shown, read).await;
    answered.unwrap_or(Choice::Nothing)
}

/// `None` when the person presses Esc or closes the window.
pub async fn mark(app: &AppHandle, texts: &Texts, picture: Frame) -> Option<Region> {
    let (width, height) = (picture.width, picture.height);
    let sample = Sample {
        picture,
        tile: false,
    };
    let file = png(&sample).ok()?;
    let shown = json!({
        "title": texts.text("recording.markHint", &[]),
        "picture": format!("data:image/png;base64,{}", STANDARD.encode(file)),
    });
    let read = move |url: &Url| match url.host_str()? {
        "cancel" => Some(None),
        "region" => {
            let path = url.path().trim_start_matches('/');
            let at: Vec<f64> = path.split(',').filter_map(|at| at.parse().ok()).collect();
            let [left, top, right, bottom] = at[..] else {
                return None;
            };
            // One that is not a name leaves the window open for another one.
            Region::dragged((left, top), (right, bottom), width, height).map(Some)
        }
        _ => None,
    };
    ask(app, texts, PICTURE, shown, read).await.flatten()
}

/// What the first address that `read` understands answers. Only one of these windows is open.
async fn ask<T: Send + 'static>(
    app: &AppHandle,
    texts: &Texts,
    size: (f64, f64),
    mut shown: Value,
    read: impl Fn(&Url) -> Option<T> + Send + 'static,
) -> Option<T> {
    let opening = OPENING.lock().await;
    for (label, window) in app.webview_windows() {
        if label.starts_with(LABEL) {
            destroy(&window);
        }
    }
    settled(app).await;
    shown["language"] = match texts.language() {
        Language::Es => "es".into(),
        Language::En => "en".into(),
    };
    let label = format!("{LABEL}{}", OPENED.fetch_add(1, Ordering::SeqCst));
    let (tell, answered) = oneshot::channel();
    let tell = Arc::new(Mutex::new(Some(tell)));
    let told = tell.clone();
    let title = shown["title"].as_str().unwrap_or_default().to_owned();
    let page = WebviewUrl::App("picker.html".into());
    let window = apart(WebviewWindowBuilder::new(app, label, page))
        .title(title)
        .inner_size(size.0, size.1)
        .center()
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .accept_first_mouse(true)
        // The drag over the picture is not one of files.
        .disable_drag_drop_handler()
        .initialization_script(format!("const shown = {shown}\n{SCRIPT}"))
        .on_navigation(move |url| {
            if url.scheme() != ANSWER {
                return true;
            }
            if let Some(answer) = read(url) {
                let tell = told.lock().unwrap_or_else(PoisonError::into_inner).take();
                if let Some(tell) = tell {
                    let _ = tell.send(answer);
                }
            }
            false
        })
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()
        .ok()?;
    window.on_window_event(move |event| {
        if matches!(event, WindowEvent::Destroyed) {
            tell.lock().unwrap_or_else(PoisonError::into_inner).take();
        }
    });
    let _closing = Closing(window);
    drop(opening);
    answered.await.ok()
}
