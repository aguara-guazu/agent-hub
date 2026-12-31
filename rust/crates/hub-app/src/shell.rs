//! The app that runs: its window, its tray and the modules of the desktop.

use std::path::Path;
#[cfg(not(windows))]
use std::sync::atomic::AtomicI32;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock, PoisonError, Weak};
use std::time::Duration;

use hub_desktop::autostart::Autostart;
use hub_desktop::autostart_offer::{AutostartOffer, Offer};
use hub_desktop::clients::{Clients, Platform};
use hub_desktop::command::System;
use hub_desktop::i18n::Texts;
use hub_desktop::language::Preference;
use hub_desktop::lifecycle::{Desktop, Dialog, Modules};
use hub_desktop::modules::agents::ClaudeSession;
use hub_desktop::modules::assistants::AssistantNotices;
use hub_desktop::modules::schedules::awake::Blocker;
use hub_desktop::modules::schedules::{Parts, Schedules};
use hub_desktop::modules::transcriptions::{self, Recordings, Source};
use hub_desktop::modules::{Host, Notice};
use hub_desktop::navigation::Navigation;
use hub_desktop::pending_restarts::{self, PendingRestarts, Question};
use hub_desktop::session::{Answered, Call, Core};
use hub_desktop::supervisor::State;
use hub_desktop::tray::{self, Action, Item, Shortcut};
use hub_desktop::update::feed::{fetch_latest_release, resolve_feed};
use hub_desktop::version_info::VersionReader;
use hub_desktop::{BoxFuture, Log, visibility};
use serde_json::{Value, json};
use tauri::image::Image;
use tauri::menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Manager as _, Url, WebviewWindow};
use tauri_plugin_global_shortcut::GlobalShortcutExt as _;

use crate::downloads::Places;
use crate::facts::{self, APP_NAME, Facts};
use crate::notices::{self, Click, Shown};
use crate::power::Moment;
use crate::{dialogs, window};

pub const SHORTCUT: &str = "Control+Alt+H";
const SHORTCUT_LABEL: &str = if cfg!(target_os = "macos") {
    "⌃⌥H"
} else {
    "Ctrl + Alt + H"
};
const TRAY: &str = "tray";
const SEEN_EVERY: Duration = Duration::from_secs(15);

/// The modules of the desktop, that need the core.
struct Feeds {
    restarts: Arc<PendingRestarts>,
    schedules: Schedules,
    assistants: Arc<AssistantNotices>,
    claude: ClaudeSession,
    recordings: Recordings,
}

pub struct Shell {
    me: Weak<Self>,
    pub app: AppHandle,
    pub facts: Facts,
    pub texts: Arc<Texts>,
    pub preference: Preference,
    pub navigation: Navigation,
    pub versions: VersionReader,
    pub places: Places,
    /// The arguments of the app that starts when this one ends.
    pub relaunch: Mutex<Option<Vec<String>>>,
    autostart: Autostart,
    desktop: OnceLock<Arc<Desktop>>,
    feeds: OnceLock<Feeds>,
    shortcut: AtomicBool,
    seen: AtomicBool,
    over: AtomicBool,
    /// In steps, as the ones of Chromium.
    #[cfg(not(windows))]
    zoom: AtomicI32,
    /// What the tray shows, so that an open menu is only replaced by another one.
    drawn: Mutex<Option<(Vec<Item>, String)>>,
    /// What the tray shows of the recordings. They may be locked while they wait for the thread of
    /// the tray, that does not ask them.
    pub recording: Mutex<Option<tray::Recording>>,
    /// The notifications of the recordings.
    pub told: Mutex<Vec<Shown>>,
}

pub fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Shell {
    pub fn new(app: AppHandle, facts: Facts) -> Arc<Self> {
        let version = app.package_info().version.to_string();
        Arc::new_cyclic(|me: &Weak<Self>| {
            let log = logger(me.clone());
            let locale = system_locale();
            let preference = Preference::read(facts.state_dir.join("language"), locale);
            let texts = Arc::new(Texts::new(preference.language()));
            let navigation = {
                let me = me.clone();
                Navigation::new(move |route| {
                    if let Some(window) = me.upgrade().and_then(|shell| shell.window()) {
                        window::push(&window, "navigate", &route.into());
                    }
                })
            };
            let feed = {
                let base = facts::variable("AGENTHUB_UPDATE_API");
                let repo = facts::variable("AGENTHUB_UPDATE_REPO");
                Arc::new(resolve_feed(base.as_deref(), repo.as_deref(), &log))
            };
            let published = Arc::new(move || {
                let feed = feed.clone();
                let asked: BoxFuture<'static, _> =
                    Box::pin(async move { fetch_latest_release(&feed).await });
                asked
            });
            Self {
                me: me.clone(),
                autostart: facts.autostart(log),
                app,
                facts,
                texts,
                preference,
                navigation,
                versions: VersionReader::new(version, published, facts::clock()),
                places: Places::default(),
                relaunch: Mutex::default(),
                desktop: OnceLock::new(),
                feeds: OnceLock::new(),
                shortcut: AtomicBool::new(false),
                seen: AtomicBool::new(false),
                over: AtomicBool::new(false),
                #[cfg(not(windows))]
                zoom: AtomicI32::new(0),
                drawn: Mutex::default(),
                recording: Mutex::default(),
                told: Mutex::default(),
            }
        })
    }

    pub fn attach(self: &Arc<Self>, desktop: Arc<Desktop>) {
        let _ = self.desktop.set(desktop);
        let clients = Clients {
            platform: Platform::current(),
            local_data: facts::variable("LOCALAPPDATA"),
            runner: Arc::new(System),
            spawner: Arc::new(System),
            exists: |path| Path::new(path).exists(),
        };
        let silent = self.facts.argument("--updated");
        let restarts = PendingRestarts::new(self.clone(), clients, self.texts.clone(), silent);
        // An instance with its own data does not touch how the computer starts.
        let offer = (!self.facts.isolated).then(|| Arc::new(AutostartOffer::new(self.clone())));
        let schedules = Schedules::new(Parts {
            host: self.clone(),
            texts: self.texts.clone(),
            blocker: blocker("Scheduled work"),
            offer,
            now: facts::clock(),
        });
        let recordings = Recordings::new(transcriptions::Parts {
            host: self.clone(),
            texts: self.texts.clone(),
            blocker: blocker("Recording"),
            now: facts::clock(),
            log: self.logger(),
            version: self.app.package_info().version.to_string(),
            folder: self.facts.state_dir.join("recordings"),
            memory: self.facts.memory_dir(),
        });
        let consumer = uuid::Uuid::new_v4().to_string();
        let _ = self.feeds.set(Feeds {
            restarts: Arc::new(restarts),
            schedules,
            assistants: Arc::new(AssistantNotices::new(self.clone(), consumer)),
            claude: ClaudeSession::new(self.clone(), self.texts.clone()),
            recordings,
        });
    }

    pub fn desktop(&self) -> Option<&Arc<Desktop>> {
        self.desktop.get()
    }

    pub fn restarts(&self) -> Option<Arc<PendingRestarts>> {
        self.feeds.get().map(|feeds| feeds.restarts.clone())
    }

    pub fn recordings(&self) -> Option<&Recordings> {
        self.feeds.get().map(|feeds| &feeds.recordings)
    }

    pub fn logger(&self) -> Log {
        logger(self.me.clone())
    }

    pub fn log(&self, line: &str) {
        match self.desktop() {
            Some(desktop) => desktop.core_line(line),
            None => eprintln!("{line}"),
        }
    }

    pub fn me(&self) -> Weak<Self> {
        self.me.clone()
    }

    /// The app is over, and the system may end it.
    #[cfg(target_os = "macos")]
    pub fn is_over(&self) -> bool {
        self.over.load(Ordering::SeqCst)
    }

    pub fn end(&self) {
        self.over.store(true, Ordering::SeqCst);
    }

    pub fn windows_may_close(&self) -> bool {
        self.desktop()
            .is_none_or(|desktop| desktop.windows_may_close())
    }

    pub fn leaves(&self) -> bool {
        self.desktop().is_none_or(|desktop| desktop.quitting())
    }

    // The window.

    pub fn window(&self) -> Option<WebviewWindow> {
        self.app.get_webview_window(window::MAIN)
    }

    fn is_seen(&self) -> bool {
        self.window().is_some_and(|window| {
            window.is_visible().unwrap_or(false) && !window.is_minimized().unwrap_or(false)
        })
    }

    pub fn window_is_seen(&self) -> bool {
        self.is_seen()
    }

    fn tell_the_hooks(&self, seen: bool) {
        visibility::record(
            &self.facts.state_dir,
            self.facts.started,
            seen,
            facts::now(),
        );
    }

    /// After anything that may have shown or hidden the window.
    pub fn look_at_window(&self) {
        let seen = self.is_seen();
        if self.seen.swap(seen, Ordering::SeqCst) == seen {
            return;
        }
        self.tell_the_hooks(seen);
        if let Some(window) = self.window() {
            window::push(&window, "windowVisibilityChanged", &seen.into());
        }
        self.redraw();
    }

    pub fn show_window(&self) {
        let Some(window) = self.window().filter(|_| !self.leaves()) else {
            return;
        };
        if window.is_minimized().unwrap_or(false) {
            let _ = window.unminimize();
        }
        let _ = window.show();
        let _ = window.set_focus();
        self.look_at_window();
    }

    pub fn hide_window(&self) {
        if let Some(window) = self.window() {
            let _ = window.hide();
        }
        // Without windows it would stay as the active app, with the keyboard.
        #[cfg(target_os = "macos")]
        let _ = self.app.hide();
        self.look_at_window();
    }

    /// To be seen is not to have the keyboard: behind another app it comes to the front.
    pub fn toggle_window(&self) {
        let front = self
            .window()
            .is_some_and(|window| window.is_focused().unwrap_or(false));
        if front && self.is_seen() {
            self.hide_window();
        } else {
            self.show_window();
        }
    }

    /// A key of the menu of the window.
    #[cfg(not(windows))]
    pub fn press(self: &Arc<Self>, name: &str) {
        let Some(window) = self.window() else {
            self.choose(name);
            return;
        };
        let _ = match name {
            "reload" => window.reload(),
            "zoom-reset" | "zoom-in" | "zoom-out" => self.zoom(&window, name),
            "close" => window.close(),
            "fullscreen" => {
                let full = window.is_fullscreen();
                full.and_then(|full| window.set_fullscreen(!full))
            }
            _ => {
                self.choose(name);
                Ok(())
            }
        };
    }

    #[cfg(not(windows))]
    fn zoom(&self, window: &WebviewWindow, how: &str) -> tauri::Result<()> {
        let step = match how {
            "zoom-in" => self.zoom.load(Ordering::SeqCst) + 1,
            "zoom-out" => self.zoom.load(Ordering::SeqCst) - 1,
            _ => 0,
        };
        let step = step.clamp(-8, 9);
        self.zoom.store(step, Ordering::SeqCst);
        window.set_zoom(1.2_f64.powi(step))
    }

    /// The address of the interface with a session.
    fn address(&self, token: &str) -> Option<Url> {
        let own = facts::variable("AGENTHUB_CONSOLE_URL").filter(|url| !url.is_empty());
        let base = own.filter(|_| !self.facts.packaged);
        let base = base.or_else(|| Some(self.desktop()?.base_url()))?;
        let mut url = Url::parse(&base).ok()?;
        url.query_pairs_mut().append_pair("sso_token", token);
        Some(url)
    }

    /// The page goes away, and with it who listened to the routes.
    pub fn page_leaves(&self) {
        self.log("[navigation] carga de documento: rutas pendientes hasta que el renderer escuche");
        self.navigation.detach();
    }

    pub fn open_route(&self, route: &str) {
        let accepted = self.navigation.request(route);
        let how = if !accepted {
            "ruta no permitida"
        } else if self.navigation.is_listening() {
            "renderer escuchando"
        } else {
            "pendiente hasta que el renderer escuche"
        };
        self.log(&format!("[navigation] pedido {route}: {how}"));
        if accepted {
            self.show_window();
        }
    }

    /// The core answers and there is a session: everything that the person sees.
    pub fn open(self: &Arc<Self>, hidden: bool) {
        let shell = self.clone();
        tauri::async_runtime::spawn(async move {
            let Some(desktop) = shell.desktop().cloned() else {
                return;
            };
            let opened = async {
                let token = desktop.session().await.map_err(|error| error.to_string())?;
                let address = shell.address(token.expose());
                let address = address.ok_or("the address of the interface is not valid")?;
                window::settled(&shell.app).await;
                window::open(&shell, address, hidden).map_err(|error| error.to_string())
            };
            match opened.await {
                Ok(window) => shell.opened(&window),
                Err(error) => shell.log(&format!("[desktop] sin ventana: {error}")),
            }
        });
        let shell = self.clone();
        let _ = self.app.run_on_main_thread(move || {
            if let Err(error) = shell.make_tray() {
                shell.log(&format!("[desktop] sin bandeja: {error}"));
            }
            shell.take_shortcut();
            shell.redraw();
        });
    }

    fn opened(self: &Arc<Self>, window: &WebviewWindow) {
        self.tell_the_hooks(false);
        let tell = {
            let shell = self.me.clone();
            Arc::new(move |moment| {
                if let Some(shell) = shell.upgrade() {
                    shell.moment(moment);
                }
            })
        };
        let watched = window.clone();
        // Windows sends its messages to the thread of the window.
        let _ = self
            .app
            .run_on_main_thread(move || crate::power::watch(&watched, &(tell as _)));
        let shell = self.me.clone();
        tauri::async_runtime::spawn(async move {
            loop {
                tokio::time::sleep(SEEN_EVERY).await;
                let Some(shell) = shell.upgrade() else {
                    break;
                };
                shell.tell_the_hooks(shell.is_seen());
            }
        });
    }

    fn moment(&self, moment: Moment) {
        match moment {
            Moment::Woke | Moment::Unlocked => {
                let Some(feeds) = self.feeds.get() else {
                    return;
                };
                feeds.schedules.wake();
                feeds.recordings.woke(moment == Moment::Woke);
                if moment == Moment::Woke {
                    let assistants = feeds.assistants.clone();
                    tauri::async_runtime::spawn(async move { assistants.poll().await });
                }
            }
            Moment::SessionEnds => {
                if let Some(desktop) = self.desktop().cloned() {
                    tauri::async_runtime::spawn(async move { desktop.force_quit().await });
                }
            }
        }
    }

    // The tray.

    fn make_tray(self: &Arc<Self>) -> tauri::Result<()> {
        #[cfg(target_os = "linux")]
        crate::system::tray_library()?;
        let icon = if cfg!(windows) {
            self.app.default_window_icon().cloned()
        } else {
            Some(Image::from_bytes(include_bytes!("../icons/tray.png"))?)
        };
        let shell = self.me.clone();
        let mut tray = TrayIconBuilder::with_id(TRAY)
            // On Windows a click opens the window, and the menu is of the other button.
            .show_menu_on_left_click(!cfg!(windows))
            .on_tray_icon_event(move |_, event| {
                let opens = matches!(
                    event,
                    TrayIconEvent::Click {
                        button: MouseButton::Left,
                        button_state: MouseButtonState::Up,
                        ..
                    }
                );
                if cfg!(windows)
                    && opens
                    && let Some(shell) = shell.upgrade()
                {
                    shell.show_window();
                }
            });
        if let Some(icon) = icon {
            tray = tray.icon(icon);
        }
        tray.build(&self.app)?;
        Ok(())
    }

    fn is_autostarted(&self) -> bool {
        self.autostart.is_enabled().unwrap_or(false)
    }

    pub fn autostart(&self) -> bool {
        self.is_autostarted()
    }

    pub fn set_autostart(&self, enabled: bool) -> Result<bool, String> {
        let set = self.autostart.set_enabled(enabled);
        set.map_err(|error| error.to_string())?;
        self.redraw();
        Ok(self.is_autostarted())
    }

    fn menu(&self, items: &[Item]) -> tauri::Result<Menu<tauri::Wry>> {
        let menu = Menu::new(&self.app)?;
        for item in items {
            match item {
                Item::Separator => menu.append(&PredefinedMenuItem::separator(&self.app)?)?,
                Item::Note(text) => {
                    menu.append(&MenuItem::new(&self.app, text, false, None::<&str>)?)?;
                }
                Item::Choice {
                    action,
                    label,
                    enabled,
                } => menu.append(&MenuItem::with_id(
                    &self.app,
                    action.name(),
                    label,
                    *enabled,
                    None::<&str>,
                )?)?,
                Item::Check {
                    action,
                    label,
                    checked,
                } => menu.append(&CheckMenuItem::with_id(
                    &self.app,
                    action.name(),
                    label,
                    true,
                    *checked,
                    None::<&str>,
                )?)?,
            }
        }
        Ok(menu)
    }

    /// Whoever asks does not wait: the menu belongs to the main thread.
    pub fn redraw(&self) {
        let shell = self.me.clone();
        let _ = self.app.run_on_main_thread(move || {
            if let Some(shell) = shell.upgrade() {
                shell.draw();
            }
        });
    }

    fn draw(&self) {
        let (Some(tray), Some(desktop)) = (self.app.tray_by_id(TRAY), self.desktop()) else {
            return;
        };
        let registered = self.shortcut.load(Ordering::SeqCst);
        let quit_status = desktop.quit_status();
        let tooltip = quit_status
            .clone()
            .unwrap_or_else(|| tray::tooltip(registered.then_some(SHORTCUT_LABEL), &self.texts));
        let view = tray::View {
            core: desktop.core_state(),
            window_visible: self.is_seen(),
            autostart: self.is_autostarted(),
            shortcut: Some(Shortcut {
                label: SHORTCUT_LABEL.to_owned(),
                registered,
            }),
            client_restart: self
                .restarts()
                .is_some_and(|restarts| restarts.is_pending()),
            quit_status,
            recording: lock(&self.recording).clone(),
        };
        let items = tray::menu(&view, &self.texts);
        #[cfg(target_os = "macos")]
        let mark = match view.recording {
            Some(tray::Recording { title: Some(_), .. }) => "●",
            _ => "",
        };
        let mut drawn = lock(&self.drawn);
        let now = Some((items, tooltip));
        if *drawn == now {
            return;
        }
        *drawn = now;
        if let Some((items, tooltip)) = &*drawn {
            let shown = self.menu(items).and_then(|menu| tray.set_menu(Some(menu)));
            #[cfg(target_os = "macos")]
            let shown = shown.and_then(|()| tray.set_title(Some(mark)));
            if let Err(error) = shown.and_then(|()| tray.set_tooltip(Some(tooltip))) {
                self.log(&format!("[desktop] bandeja: {error}"));
                // Windows refuses it while the bar of tasks is not there: the next time it is drawn whole.
                *drawn = None;
            }
        }
    }

    pub fn choose(self: &Arc<Self>, name: &str) {
        let Some(action) = Action::named(name) else {
            return;
        };
        let shell = self.clone();
        match action {
            Action::Show => self.show_window(),
            Action::Hide => self.hide_window(),
            Action::ToggleAutostart => {
                if let Err(error) = self.set_autostart(!self.is_autostarted()) {
                    self.log(&format!("[autostart] {error}"));
                }
            }
            Action::RestartCore => {
                tauri::async_runtime::spawn(async move {
                    if let Err(error) = shell.restart_core().await {
                        shell.log(&format!("[core] {error}"));
                    }
                });
            }
            Action::RestartClient => self.offer_restart(),
            Action::CancelQuit => {
                if let Some(desktop) = self.desktop() {
                    desktop.cancel_quit();
                }
            }
            Action::Quit => self.quit(),
            Action::RecordingStart
            | Action::RecordingStop
            | Action::RecordingWindow
            | Action::RecordingTab => {
                if let Some(recordings) = self.recordings().cloned() {
                    tauri::async_runtime::spawn(async move {
                        match action {
                            Action::RecordingStart => recordings.record().await,
                            Action::RecordingWindow => recordings.read_names(Source::Window).await,
                            Action::RecordingTab => recordings.read_names(Source::Tab).await,
                            _ => drop(recordings.stop().await),
                        }
                    });
                }
            }
        }
        // The system already changed the mark of the choice, whatever came of it.
        *lock(&self.drawn) = None;
        self.redraw();
    }

    pub fn quit(&self) {
        if let Some(desktop) = self.desktop().cloned() {
            tauri::async_runtime::spawn(async move { desktop.quit().await });
        }
    }

    fn offer_restart(&self) {
        if let Some(restarts) = self.restarts() {
            tauri::async_runtime::spawn(async move { restarts.confirm().await });
        }
    }

    pub async fn restart_core(&self) -> Result<(), String> {
        let desktop = self.desktop().cloned().ok_or("the app is still opening")?;
        let token = desktop.restart_core().await;
        let token = token.map_err(|error| error.to_string())?;
        let address = token.and_then(|token| self.address(token.expose()));
        if let (Some(address), Some(window)) = (address, self.window()) {
            window
                .navigate(address)
                .map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// The state of the core and of the daemon, as the interface reads it.
    pub fn core_status(&self) -> Value {
        let Some(desktop) = self.desktop() else {
            return Value::Null;
        };
        let mut status = json!({
            "state": desktop.core_state().name(),
            "apiBaseUrl": desktop.base_url(),
            "daemonState": desktop.daemon_state().name(),
        });
        if let Some(pid) = desktop.core_pid() {
            status["pid"] = pid.into();
        }
        status
    }

    pub fn core_changed(&self) {
        if let Some(window) = self.window() {
            window::push(&window, "coreStateChanged", &self.core_status());
        }
        self.redraw();
    }

    // The shortcut and the notifications.

    fn take_shortcut(&self) {
        let taken = self.app.global_shortcut().register(SHORTCUT);
        self.shortcut.store(taken.is_ok(), Ordering::SeqCst);
        if taken.is_ok() {
            return;
        }
        self.log(&format!("[shortcut] no se pudo registrar {SHORTCUT}"));
        if !self.facts.argument("--updated") {
            let title = self.texts.text("shortcut.title", &[]);
            let body = self
                .texts
                .text("shortcut.body", &[("shortcut", SHORTCUT_LABEL)]);
            self.notify(&title, &body, |shell| shell.show_window());
        }
    }

    /// `None` when it could not be shown.
    pub fn notify(
        &self,
        title: &str,
        body: &str,
        clicked: impl Fn(&Self) + Send + Sync + 'static,
    ) -> Option<Shown> {
        let shell = self.me.clone();
        let named = title.to_owned();
        let click: Click = Box::new(move || {
            if let Some(shell) = shell.upgrade() {
                shell.log(&format!("[notification] clic: {named}"));
                clicked(&shell);
            }
        });
        match notices::show(title, body, Some(click)) {
            Ok(shown) => Some(shown),
            Err(error) => {
                self.log(&format!("[notification] falló: {title}: {error}"));
                None
            }
        }
    }

    fn is_running(&self) -> bool {
        self.desktop()
            .is_some_and(|desktop| !desktop.quitting() && desktop.core_state() == State::Running)
    }
}

fn logger(shell: Weak<Shell>) -> Log {
    Arc::new(move |line: &str| {
        if let Some(shell) = shell.upgrade() {
            shell.log(line);
        }
    })
}

fn blocker(reason: &'static str) -> Blocker {
    Arc::new(move || {
        let mut awake = keepawake::Builder::default();
        awake
            .idle(true)
            .reason(reason)
            .app_name(APP_NAME)
            .app_reverse_domain("io.craftech.agenthub");
        // Without it the computer sleeps when it would, and the work waits.
        Box::new(awake.create().ok())
    })
}

/// `app.getLocale()`.
pub fn system_locale() -> String {
    #[cfg(target_os = "macos")]
    {
        let languages = objc2_foundation::NSLocale::preferredLanguages();
        languages
            .firstObject()
            .map(|first| first.to_string())
            .unwrap_or_default()
    }
    #[cfg(not(target_os = "macos"))]
    {
        sys_locale::get_locale().unwrap_or_default()
    }
}

impl Core for Shell {
    fn call(&self, call: Call) -> BoxFuture<'_, Result<Answered, String>> {
        Box::pin(async move {
            let desktop = self.desktop().ok_or("the app is still opening")?;
            desktop.calls().call(call).await
        })
    }
}

impl Host for Shell {
    fn is_available(&self) -> bool {
        self.is_running()
    }

    fn show(&self, notice: Notice) -> bool {
        let Notice { title, body, route } = notice;
        self.notify(&title, &body, move |shell| shell.open_route(&route))
            .is_some()
    }
}

impl pending_restarts::Shell for Shell {
    fn is_available(&self) -> bool {
        self.is_running()
    }

    fn refresh(&self) {
        self.redraw();
    }

    fn offer(&self, title: String, body: String) {
        self.notify(&title, &body, Self::offer_restart);
    }

    fn tell(&self, title: String, body: String) {
        let _ = notices::show(&title, &body, None);
    }

    fn confirm(&self, asked: Question) -> BoxFuture<'_, bool> {
        let dialog = Dialog {
            title: String::new(),
            message: asked.message,
            detail: asked.detail,
            buttons: vec![asked.accept, asked.decline],
            default: 0,
            cancel: 1,
        };
        Box::pin(async move { dialogs::ask(&self.app, dialog).await == 0 })
    }
}

impl Offer for Shell {
    fn is_enabled(&self) -> bool {
        self.is_autostarted()
    }

    fn enable(&self) {
        if let Err(error) = self.set_autostart(true) {
            self.log(&format!("[autostart] {error}"));
        }
    }

    fn was_offered(&self) -> bool {
        self.facts.state_dir.join("autostart-offered").exists()
    }

    fn mark_offered(&self) {
        let now = hub_js::iso_string(facts::now());
        let file = self.facts.state_dir.join("autostart-offered");
        let _ = std::fs::write(file, now.unwrap_or_default());
    }

    fn ask(&self) -> BoxFuture<'_, bool> {
        let say = |key: &str| self.texts.text(&format!("autostartOffer.{key}"), &[]);
        let dialog = Dialog {
            title: String::new(),
            message: say("message"),
            detail: say("detail"),
            buttons: vec![say("accept"), say("decline")],
            default: 0,
            cancel: 1,
        };
        Box::pin(async move { dialogs::ask(&self.app, dialog).await == 0 })
    }
}

impl Modules for Shell {
    fn start(&self) {
        let Some(feeds) = self.feeds.get() else {
            return;
        };
        feeds.restarts.start();
        feeds.schedules.start();
        feeds.assistants.start();
        feeds.claude.start();
        feeds.recordings.start();
    }

    fn recording(&self) -> bool {
        self.recordings().is_some_and(Recordings::is_active)
    }

    fn stop_recording(&self) -> BoxFuture<'_, ()> {
        Box::pin(async {
            if let Some(recordings) = self.recordings() {
                recordings.leave().await;
            }
        })
    }

    fn close(&self) {
        let Some(feeds) = self.feeds.get() else {
            return;
        };
        feeds.restarts.close();
        feeds.schedules.close();
        feeds.assistants.close();
        feeds.claude.close();
    }
}
