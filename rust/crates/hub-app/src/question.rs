//! `calendar-end-notice.ts`: a small window in a corner that stays until the person answers.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hub_desktop::i18n::{Language, Texts};
use hub_desktop::modules::transcriptions::{Decide, Decision, Question};
use serde_json::json;
use tauri::webview::NewWindowResponse;
use tauri::{
    AppHandle, LogicalPosition, LogicalSize, Manager as _, WebviewUrl, WebviewWindow,
    WebviewWindowBuilder, WindowEvent,
};

use crate::shell::lock;
use crate::window::{apart, destroy, settled};

const SIZE: (f64, f64) = (410.0, 174.0);
const MARGIN: f64 = 14.0;
/// `answer://stop`: the page has no script and reaches nothing of the app.
const ANSWER: &str = "answer";

static ASKED: AtomicU64 = AtomicU64::new(0);

pub struct Texted {
    pub title: String,
    pub body: String,
}

struct Shared {
    closed: AtomicBool,
    decide: Mutex<Option<Arc<Decide>>>,
}

pub struct Asked {
    app: AppHandle,
    label: String,
    shared: Arc<Shared>,
}

/// Returns before the window opens.
pub fn ask(app: &AppHandle, texts: &Arc<Texts>, texted: Texted, decide: Decide) -> Asked {
    let label = format!("question-{}", ASKED.fetch_add(1, Ordering::SeqCst));
    let shared = Arc::new(Shared {
        closed: AtomicBool::new(false),
        decide: Mutex::new(Some(Arc::new(decide))),
    });
    let asked = Asked {
        app: app.clone(),
        label: label.clone(),
        shared: shared.clone(),
    };
    let (app, texts) = (app.clone(), texts.clone());
    tauri::async_runtime::spawn(async move {
        settled(&app).await;
        let opened = open(&app, &label, &texts, &texted, &shared);
        match opened {
            Ok(window) if shared.closed.load(Ordering::SeqCst) => destroy(&window),
            Ok(window) => also_as_notification(&window, &texted),
            Err(_) => shared.closed.store(true, Ordering::SeqCst),
        }
    });
    asked
}

/// The corner of the screen where the person is, in its own points.
fn corner(app: &AppHandle) -> Option<(LogicalPosition<f64>, LogicalSize<f64>)> {
    let cursor = app.cursor_position().ok();
    let screen = cursor.and_then(|at| app.monitor_from_point(at.x, at.y).ok().flatten());
    let screen = screen.or_else(|| app.primary_monitor().ok().flatten())?;
    let area = screen.work_area();
    let at: LogicalPosition<f64> = area.position.to_logical(screen.scale_factor());
    let room: LogicalSize<f64> = area.size.to_logical(screen.scale_factor());
    let size = LogicalSize::new(SIZE.0.min(room.width), SIZE.1.min(room.height));
    let place = LogicalPosition::new(
        at.x + (room.width - size.width - MARGIN).max(0.0),
        at.y + (room.height - size.height - MARGIN).max(0.0),
    );
    Some((place, size))
}

fn open(
    app: &AppHandle,
    label: &str,
    texts: &Texts,
    texted: &Texted,
    shared: &Arc<Shared>,
) -> tauri::Result<WebviewWindow> {
    let shown = json!({
        "title": texted.title,
        "body": texted.body,
        "continue": texts.text("recording.endContinue", &[]),
        "stop": texts.text("recording.endStop", &[]),
    });
    let language = match texts.language() {
        Language::Es => "'es'",
        Language::En => "'en'",
    };
    let fill = format!(
        "addEventListener('DOMContentLoaded', () => {{
           document.documentElement.lang = {language}
           for (const [id, text] of Object.entries({shown})) {{
             document.getElementById(id).textContent = text
           }}
         }})"
    );
    let answered = shared.clone();
    let (place, size) = corner(app).unwrap_or((
        LogicalPosition::new(MARGIN, MARGIN),
        LogicalSize::new(SIZE.0, SIZE.1),
    ));
    let page = WebviewUrl::App("question.html".into());
    let window = apart(WebviewWindowBuilder::new(app, label, page))
        .title(&texted.title)
        .inner_size(size.width, size.height)
        .position(place.x, place.y)
        .decorations(false)
        .always_on_top(true)
        .visible_on_all_workspaces(true)
        .skip_taskbar(true)
        .resizable(false)
        .minimizable(false)
        .maximizable(false)
        .closable(false)
        // What the person is writing goes on where it was.
        .focused(false)
        .accept_first_mouse(true)
        .initialization_script(fill)
        .on_navigation(move |url| {
            let decision = match (url.scheme(), url.host_str()) {
                (ANSWER, Some("stop")) => Some(Decision::Stop),
                (ANSWER, Some("continue")) => Some(Decision::Continue),
                _ => None,
            };
            if let Some(decision) = decision
                && let Some(decide) = lock(&answered.decide).take()
            {
                // Who decides may be locked, and this is the thread of the windows.
                tauri::async_runtime::spawn(async move { decide(decision) });
            }
            url.scheme() != ANSWER
        })
        .on_new_window(|_, _| NewWindowResponse::Deny)
        .build()?;
    let ended = shared.clone();
    window.on_window_event(move |event| match event {
        // A shortcut or the system does not answer for the person.
        WindowEvent::CloseRequested { api, .. } => api.prevent_close(),
        WindowEvent::Destroyed => ended.closed.store(true, Ordering::SeqCst),
        _ => {}
    });
    Ok(window)
}

/// A compositor of Wayland decides which window is above the others.
fn also_as_notification(window: &WebviewWindow, texted: &Texted) {
    if !cfg!(target_os = "linux") || std::env::var_os("WAYLAND_DISPLAY").is_none() {
        return;
    }
    let window = window.clone();
    let click: crate::notices::Click = Box::new(move || {
        let _ = window.show().and_then(|()| window.set_focus());
    });
    let _ = crate::notices::show(&texted.title, &texted.body, Some(click));
}

impl Question for Asked {
    fn is_closed(&self) -> bool {
        self.shared.closed.load(Ordering::SeqCst)
    }
}

impl Drop for Asked {
    fn drop(&mut self) {
        self.shared.closed.store(true, Ordering::SeqCst);
        if let Some(window) = self.app.get_webview_window(&self.label) {
            destroy(&window);
        }
    }
}
