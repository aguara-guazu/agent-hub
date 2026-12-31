//! What the life of the app asks of the one that shows it.

use hub_desktop::BoxFuture;
use hub_desktop::lifecycle::{Dialog, Surface};
use hub_desktop::session::Upgrading;
use tauri::Manager as _;

use crate::shell::{Shell, lock};
use crate::{dialogs, system, window};

/// What the event loop has to end by itself before the process ends anyway. A dialog on the screen
/// keeps it busy.
const LEAVE: std::time::Duration = std::time::Duration::from_secs(2);

impl Surface for Shell {
    fn upgrading(&self) -> Box<dyn Upgrading> {
        Box::new(window::Upgrade::new(self.app.clone()))
    }

    fn ask(&self, dialog: Dialog) -> BoxFuture<'_, usize> {
        Box::pin(dialogs::ask(&self.app, dialog))
    }

    /// Returns once the person read it.
    fn error_box(&self, title: &str, message: &str) {
        let dialog = Dialog {
            title: title.to_owned(),
            message: title.to_owned(),
            detail: message.to_owned(),
            buttons: vec!["OK".to_owned()],
            default: 0,
            cancel: 0,
        };
        let app = self.app.clone();
        let (read, waits) = std::sync::mpsc::channel();
        tauri::async_runtime::spawn(async move {
            dialogs::ask(&app, dialog).await;
            let _ = read.send(());
        });
        let _ = tokio::task::block_in_place(|| waits.recv());
    }

    fn copy(&self, text: &str) {
        let text = text.to_owned();
        let _ = self.app.run_on_main_thread(move || system::copy(&text));
    }

    fn open_external(&self, url: &str) {
        if let Err(error) = system::open(url) {
            self.log(&format!("[desktop] no se pudo abrir el enlace: {error}"));
        }
    }

    fn ready(&self, hidden: bool) {
        if let Some(shell) = self.me().upgrade() {
            shell.open(hidden);
        }
    }

    fn refresh(&self) {
        self.core_changed();
    }

    fn destroy_windows(&self) {
        for window in self.app.webview_windows().into_values() {
            let _ = window.destroy();
        }
    }

    fn show(&self) {
        self.show_window();
    }

    fn release_single_instance(&self) {
        tauri_plugin_single_instance::destroy(&self.app);
    }

    fn relaunch(&self, arguments: Option<Vec<String>>) {
        let arguments = arguments.unwrap_or_else(|| self.facts.arguments.clone());
        *lock(&self.relaunch) = Some(arguments);
    }

    fn exit(&self, code: i32) {
        self.end();
        self.leave_later(code);
        self.app.exit(code);
    }
}

impl Shell {
    fn leave_later(&self, code: i32) {
        let relaunch = self.starts_again();
        let waiting = std::thread::Builder::new().name("exit".to_owned());
        let _ = waiting.spawn(move || {
            std::thread::sleep(LEAVE);
            relaunch();
            std::process::exit(code);
        });
    }

    /// Starts the app again when it was asked to, and only once.
    pub fn starts_again(&self) -> impl Fn() + Send + 'static {
        let shell = self.me();
        move || {
            let Some(shell) = shell.upgrade() else {
                return;
            };
            let Some(arguments) = lock(&shell.relaunch).take() else {
                return;
            };
            tauri_plugin_single_instance::destroy(&shell.app);
            #[cfg(unix)]
            hub_desktop::legacy::release(&shell.facts.state_dir);
            let mut next = std::process::Command::new(shell.facts.opened());
            hub_desktop::appimage::clean(&mut next);
            next.args(arguments)
                .stdin(std::process::Stdio::null())
                .stdout(std::process::Stdio::null())
                .stderr(std::process::Stdio::null());
            // It does not end with the group of a terminal.
            #[cfg(unix)]
            std::os::unix::process::CommandExt::process_group(&mut next, 0);
            if let Err(error) = next.spawn() {
                shell.log(&format!("[desktop] no pudo volver a abrir: {error}"));
            }
        }
    }
}
