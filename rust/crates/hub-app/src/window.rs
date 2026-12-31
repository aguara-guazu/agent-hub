//! `window.ts` and `upgrade-window.ts`: the window of the interface and the one of a migration.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hub_contracts::core::UpgradeStatus;
use hub_desktop::BoxFuture;
#[cfg(not(windows))]
use hub_desktop::lifecycle::Dialog;
use hub_desktop::session::Upgrading;
use hub_desktop::upgrade_text;
use serde_json::Value;
use tauri::ipc::CapabilityBuilder;
use tauri::utils::config::BackgroundThrottlingPolicy;
use tauri::webview::{NewWindowResponse, PageLoadEvent};
use tauri::window::{ProgressBarState, ProgressBarStatus};
use tauri::{AppHandle, Manager as _, Url, WebviewUrl, WebviewWindow, WebviewWindowBuilder, Wry};

#[cfg(not(windows))]
use crate::dialogs;
#[cfg(not(windows))]
use crate::downloads::{self, Part};
use crate::facts::{self, APP_NAME};
use crate::shell::{Shell, lock};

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

/// Whether the window goes to `target`. What is not of the interface goes to `outside`.
fn navigates(console: &Url, target: &Url, outside: impl FnOnce(&Url)) -> bool {
    let own = is_own(console, target);
    if !own {
        outside(target);
    }
    own
}

fn script(seed: &str) -> String {
    let platform = hub_desktop::clients::Platform::current().name();
    let bridge = include_str!("bridge.js").replace("__PLATFORM__", platform);
    let bridge = format!("{seed}{bridge}");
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

/// The windows that were destroyed and are still listed.
static LEAVING: Mutex<Vec<String>> = Mutex::new(Vec::new());
const LEFT_WITHIN: Duration = Duration::from_secs(2);

/// Destroys a window that is not the one of the interface. Who opens another one waits for
/// [`settled`].
pub fn destroy(window: &WebviewWindow) {
    lock(&LEAVING).push(window.label().to_owned());
    let _ = window.destroy();
}

/// Until the destroyed windows are not listed. On macOS a new window may take the native identifier
/// of a destroyed one, and while the event of its end is on the way the runtime applies it to the
/// new one: that one goes without telling, and the old one stays listed.
pub async fn settled(app: &AppHandle) {
    let began = Instant::now();
    loop {
        lock(&LEAVING).retain(|label| app.get_webview_window(label).is_some());
        if lock(&LEAVING).is_empty() || began.elapsed() >= LEFT_WITHIN {
            return;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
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
    let seed = shell
        .desktop()
        .map(|desktop| desktop.seed_script())
        .unwrap_or_default();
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
        .initialization_script(script(&seed))
        .on_document_title_changed(|window, title| {
            let _ = window.set_title(&title);
        })
        .on_navigation(move |url| navigates(&console, url, open_external))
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
    let builder = keeps_downloads(shell, builder);
    builder.build()
}

/// Where the person wants what the page makes. The web view neither writes over a file nor says why
/// it could not.
#[cfg(not(windows))]
fn keeps_downloads<'a>(shell: &Arc<Shell>, builder: Builder<'a>) -> Builder<'a> {
    use tauri::webview::DownloadEvent;

    let shell = Arc::downgrade(shell);
    let parts = std::sync::Mutex::new(Vec::<(Url, Part)>::new());
    builder.on_download(move |_, event| {
        let Some(shell) = shell.upgrade() else {
            return false;
        };
        let told = match event {
            DownloadEvent::Requested { url, destination } => {
                let name = destination.file_name().unwrap_or_default();
                let Some(place) = downloads::choose_now(&name.to_string_lossy()) else {
                    return false;
                };
                match Part::new(place.clone()) {
                    Ok(part) => {
                        *destination = part.file().to_owned();
                        lock(&parts).push((url, part));
                        return true;
                    }
                    Err(error) => (place, error.to_string()),
                }
            }
            DownloadEvent::Finished { url, success, .. } => {
                let mut parts = lock(&parts);
                // One that the person did not want ends too.
                let Some(at) = parts.iter().position(|(of, _)| *of == url) else {
                    return true;
                };
                let (_, part) = parts.remove(at);
                let kept = match success {
                    true => part.keep().map_err(|error| error.to_string()),
                    false => Err(String::new()),
                };
                match kept {
                    Ok(()) => return true,
                    Err(why) => (part.place().to_owned(), why),
                }
            }
            _ => return true,
        };
        let (place, why) = told;
        tauri::async_runtime::spawn(async move {
            let message = shell.texts.text("download.failedTitle", &[]);
            let dialog = Dialog {
                title: message.clone(),
                message,
                detail: format!("{}\n{why}", place.display()).trim().to_owned(),
                buttons: Vec::new(),
                default: 0,
                cancel: 0,
            };
            dialogs::ask(&shell.app, dialog).await;
        });
        false
    })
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
            destroy(&window);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn the_system_is_given_only_links_that_it_does_not_run() {
        for target in [
            "http://example.com/a",
            "https://example.com/a",
            "mailto:someone@example.com",
        ] {
            assert!(external(target).is_some(), "{target}");
        }
        for target in [
            "file:///etc/hosts",
            "javascript:alert(1)",
            "slack://open",
            "https://someone@example.com/",
            "https://:word@example.com/",
            "not an address",
        ] {
            assert!(external(target).is_none(), "{target}");
        }
    }

    #[test]
    fn the_window_stays_in_the_interface() {
        let console = url("http://127.0.0.1:4000/#/home");
        let goes = |target: &str| {
            let mut left = None;
            let own = navigates(&console, &url(target), |url| left = Some(url.to_string()));
            (own, left)
        };
        for target in ["http://127.0.0.1:4000/#/memory", "about:blank"] {
            assert_eq!(goes(target), (true, None), "{target}");
        }
        for target in ["http://127.0.0.1:4001/", "https://example.com/"] {
            assert_eq!(goes(target), (false, Some(target.to_owned())), "{target}");
        }
    }
}
