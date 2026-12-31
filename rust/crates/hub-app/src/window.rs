//! `window.ts` and `upgrade-window.ts`: the window of the interface and the one of a migration.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};

use hub_contracts::core::UpgradeStatus;
use hub_desktop::BoxFuture;
use hub_desktop::session::Upgrading;
use hub_desktop::upgrade_text;
use serde_json::Value;
use tauri::ipc::CapabilityBuilder;
use tauri::utils::config::BackgroundThrottlingPolicy;
use tauri::webview::{DownloadEvent, NewWindowResponse, PageLoadEvent};
use tauri::window::{ProgressBarState, ProgressBarStatus};
use tauri::{AppHandle, Manager as _, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry};

use crate::facts::{self, APP_NAME};
use crate::shell::Shell;

pub const MAIN: &str = "main";
const UPGRADE: &str = "upgrade";

/// Only what the system opens without running it: a delivery brings links of Slack, mails and Jira.
pub fn external(target: &str) -> Option<Url> {
    let url = Url::parse(target).ok()?;
    let known = matches!(url.scheme(), "http" | "https" | "mailto");
    (known && url.username().is_empty() && url.password().is_none()).then_some(url)
}

fn open_external(url: &Url) {
    if let Some(url) = external(url.as_str()) {
        let _ = crate::system::open(url.as_str());
    }
}

/// The interface and what it makes itself, like the file of a download.
pub fn is_own(console: &Url, target: &Url) -> bool {
    target.scheme() == "about" || target.origin() == console.origin()
}

fn script() -> String {
    let platform = hub_desktop::clients::Platform::current().name();
    let bridge = include_str!("bridge.js").replace("__PLATFORM__", platform);
    if cfg!(target_os = "linux") {
        format!("{bridge}\n{}", include_str!("keys.js"))
    } else {
        bridge
    }
}

type Builder<'a> = WebviewWindowBuilder<'a, Wry, AppHandle>;

/// An instance with data of its own does not reach what the pages of the person keep. All its
/// windows take it in the same way: on Linux what serves the local pages is of one of these places.
pub fn apart(builder: Builder<'_>) -> Builder<'_> {
    match facts::own_data() {
        Some(_) if cfg!(target_os = "macos") => builder.incognito(true),
        Some(folder) => builder.data_directory(folder.join("webview")),
        None => builder,
    }
}

/// The window of the interface, hidden until its first page is ready.
pub fn open(shell: &Arc<Shell>, address: Url, hidden: bool) -> tauri::Result<WebviewWindow> {
    let origin = address.origin().ascii_serialization();
    // The only pages that reach the bridge.
    shell.app.add_capability(
        CapabilityBuilder::new("console")
            .local(false)
            .remote(format!("{origin}/*"))
            .window(MAIN)
            .permission("allow-bridge"),
    )?;
    let console = address.clone();
    let loading = Arc::downgrade(shell);
    let waits = AtomicBool::new(!hidden);
    let page = WebviewUrl::External(address);
    let builder = apart(WebviewWindowBuilder::new(&shell.app, MAIN, page))
        .title(APP_NAME)
        .inner_size(1280.0, 840.0)
        .min_inner_size(960.0, 600.0)
        .visible(false)
        // Otherwise the page gets no files dropped on it.
        .disable_drag_drop_handler()
        .zoom_hotkeys_enabled(cfg!(windows))
        .background_throttling(BackgroundThrottlingPolicy::Throttle)
        .initialization_script(script())
        .on_document_title_changed(|window, title| {
            let _ = window.set_title(&title);
        })
        .on_navigation(move |url| {
            let own = is_own(&console, url);
            if !own {
                open_external(url);
            }
            own
        })
        .on_new_window(|url, _| {
            open_external(&url);
            NewWindowResponse::Deny
        })
        .on_page_load(move |window, page| {
            let Some(shell) = loading.upgrade() else {
                return;
            };
            match page.event() {
                PageLoadEvent::Started => shell.page_leaves(),
                PageLoadEvent::Finished => {
                    crate::probe::run(&window);
                    if waits.swap(false, Ordering::SeqCst) {
                        shell.show_window();
                    }
                }
            }
        });
    // WebView2 has a list of downloads of its own.
    #[cfg(not(windows))]
    let builder = builder.on_download(|_, event| {
        if let DownloadEvent::Requested { destination, .. } = event {
            let name = destination
                .file_name()
                .unwrap_or_default()
                .to_string_lossy();
            let asked = rfd::FileDialog::new().set_file_name(name).save_file();
            let Some(place) = asked else {
                return false;
            };
            *destination = place;
        }
        true
    });
    #[cfg(windows)]
    let _ = |event: DownloadEvent<'_>| drop(event);
    builder.build()
}

/// What a page is told, by the name that `bridge.js` gives it.
pub fn push(window: &WebviewWindow, event: &str, value: &Value) {
    let _ = window.eval(format!(
        "window.__agentHubPush?.({}, {value})",
        Value::from(event)
    ));
}

/// The progress of a migration of the data. It closes when it is dropped.
pub struct Upgrade(AppHandle);

impl Upgrade {
    pub fn new(app: AppHandle) -> Self {
        Self(app)
    }

    fn draw(&self, status: &UpgradeStatus) -> tauri::Result<()> {
        let window = match self.0.get_webview_window(UPGRADE) {
            Some(window) => window,
            None => {
                let page = WebviewUrl::App("upgrade.html".into());
                apart(WebviewWindowBuilder::new(&self.0, UPGRADE, page))
                    .title(upgrade_text::WINDOW_TITLE)
                    .inner_size(510.0, 295.0)
                    .resizable(false)
                    .build()?
            }
        };
        #[allow(clippy::cast_possible_truncation, clippy::cast_sign_loss)]
        let progress = status.progress.clamp(0.0, 100.0) as u64;
        window.set_progress_bar(ProgressBarState {
            status: Some(ProgressBarStatus::Normal),
            progress: Some(progress),
        })?;
        let texts = serde_json::json!({
            "heading": upgrade_text::HEADING,
            "phase": status.phase,
            "percent": upgrade_text::percent(status),
            "duration": upgrade_text::time_line(status),
            "keep-open": upgrade_text::KEEP_OPEN,
        });
        // The page may still be loading, and then the next progress finds it.
        window.eval(format!(
            "for (const [id, text] of Object.entries({texts})) {{
               const place = document.getElementById(id)
               if (place) place.textContent = text
             }}
             const bar = document.querySelector('progress')
             if (bar) bar.value = {progress}"
        ))
    }
}

impl Upgrading for Upgrade {
    fn show(&mut self, status: UpgradeStatus) -> BoxFuture<'_, Result<(), String>> {
        let drawn = self.draw(&status).map_err(|error| error.to_string());
        Box::pin(async move { drawn })
    }
}

impl Drop for Upgrade {
    fn drop(&mut self) {
        if let Some(window) = self.0.get_webview_window(UPGRADE) {
            let _ = window.destroy();
        }
    }
}
