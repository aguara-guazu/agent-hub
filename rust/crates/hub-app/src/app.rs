//! The event loop: `whenReady`, the single instance, the shortcut and the end.

use std::hash::{DefaultHasher, Hash as _, Hasher as _};
use std::process::ExitCode;
use std::sync::Arc;

use hub_desktop::lifecycle::Desktop;
use hub_desktop::update::silent::hidden_update_launch;
use tauri::{AppHandle, Manager as _, RunEvent, WindowEvent};
use tauri_plugin_global_shortcut::ShortcutState;

use crate::facts::Facts;
use crate::shell::Shell;

fn shell(app: &AppHandle) -> Option<Arc<Shell>> {
    app.try_state::<Arc<Shell>>()
        .map(|shell| shell.inner().clone())
}

#[allow(unsafe_code)]
fn widen_path(facts: &Facts) {
    if let Some(path) = facts.path_variable() {
        // SAFETY: the process has one thread yet.
        unsafe { std::env::set_var("PATH", path) };
    }
}

/// Only for the keyboard: an app without a place in the Dock does not show its menu.
#[cfg(target_os = "macos")]
fn menu(app: &AppHandle) -> tauri::Result<tauri::menu::Menu<tauri::Wry>> {
    use tauri::menu::{Menu, MenuItem, PredefinedMenuItem, Submenu};

    let own = |id: &str, keys: &str| MenuItem::with_id(app, id, id, true, Some(keys));
    let name = crate::facts::APP_NAME;
    Menu::with_items(
        app,
        &[
            &Submenu::with_items(
                app,
                name,
                true,
                &[
                    &PredefinedMenuItem::hide(app, None)?,
                    &PredefinedMenuItem::hide_others(app, None)?,
                    &own("quit", "Command+Q")?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Edit",
                true,
                &[
                    &PredefinedMenuItem::undo(app, None)?,
                    &PredefinedMenuItem::redo(app, None)?,
                    &PredefinedMenuItem::separator(app)?,
                    &PredefinedMenuItem::cut(app, None)?,
                    &PredefinedMenuItem::copy(app, None)?,
                    &PredefinedMenuItem::paste(app, None)?,
                    &PredefinedMenuItem::select_all(app, None)?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "View",
                true,
                &[
                    &own("reload", "Command+R")?,
                    &own("zoom-reset", "Command+0")?,
                    &own("zoom-in", "Command+Plus")?,
                    &own("zoom-in", "Command+=")?,
                    &own("zoom-out", "Command+-")?,
                ],
            )?,
            &Submenu::with_items(
                app,
                "Window",
                true,
                &[
                    &PredefinedMenuItem::minimize(app, None)?,
                    &PredefinedMenuItem::close_window(app, None)?,
                    &PredefinedMenuItem::fullscreen(app, None)?,
                ],
            )?,
        ],
    )
}

#[cfg(not(target_os = "macos"))]
fn chosen(shell: &Arc<Shell>, id: &str) {
    shell.choose(id);
}

#[cfg(target_os = "macos")]
fn chosen(shell: &Arc<Shell>, id: &str) {
    shell.press(id);
}

fn open(app: &mut tauri::App, facts: Facts) -> Result<(), Box<dyn std::error::Error>> {
    #[cfg(target_os = "macos")]
    {
        app.set_activation_policy(tauri::ActivationPolicy::Accessory);
        let handle = app.handle().clone();
        crate::system::macos::before_terminate(move || {
            shell(&handle).is_none_or(|shell| {
                let ended = shell.is_over();
                if !ended {
                    shell.quit();
                }
                ended
            })
        });
    }
    crate::notices::prepare();
    if let Err(message) = hub_desktop::environment::prepare_state_dir(&facts.state_dir) {
        eprintln!("{message}");
        crate::dialogs::tell(crate::facts::APP_NAME, &message);
        std::process::exit(1);
    }
    let launch = facts.launch(app.package_info().version.to_string());
    let shell = Shell::new(app.handle().clone(), facts);
    let desktop = Desktop::new(launch, shell.texts.clone(), shell.clone())?;
    let weak = Arc::downgrade(&desktop);
    hub_desktop::record_panics(Arc::new(move |line| {
        if let Some(desktop) = weak.upgrade() {
            desktop.core_line(line);
        }
    }));
    shell.attach(desktop.clone());
    app.manage(shell.clone());
    tauri::async_runtime::spawn(async move { desktop.start(shell).await });
    Ok(())
}

pub fn run(arguments: Vec<String>) -> ExitCode {
    let facts = match Facts::read(arguments) {
        Ok(facts) => facts,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    #[cfg(windows)]
    if !crate::webview::is_ready(&facts) {
        return ExitCode::FAILURE;
    }
    widen_path(&facts);
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .thread_stack_size(hub_js::JSON_THREAD_STACK)
        .build();
    let runtime = match runtime {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    tauri::async_runtime::set(runtime.handle().clone());
    // What the system calls in the main thread starts tasks too.
    let _entered = runtime.enter();
    let mut context = tauri::generate_context!();
    if facts.isolated {
        // One for each folder of data, as the lock of Electron, which was inside it.
        let mut hasher = DefaultHasher::new();
        facts.state_dir.hash(&mut hasher);
        let identifier = &mut context.config_mut().identifier;
        // On Linux this names a D-Bus service, whose parts never start with a digit.
        *identifier = format!("{identifier}.s{:016x}", hasher.finish());
    }
    let shortcut = tauri_plugin_global_shortcut::Builder::new().with_handler(|app, _, event| {
        if event.state() == ShortcutState::Pressed
            && let Some(shell) = shell(app)
        {
            shell.toggle_window();
        }
    });
    let builder = tauri::Builder::default()
        .plugin(tauri_plugin_single_instance::init(|app, arguments, _| {
            if !hidden_update_launch(&arguments)
                && let Some(shell) = shell(app)
            {
                shell.show_window();
            }
        }))
        .plugin(shortcut.build())
        .invoke_handler(tauri::generate_handler![crate::bridge::bridge])
        .on_menu_event(|app, event| {
            if let Some(shell) = shell(app) {
                chosen(&shell, event.id().as_ref());
            }
        })
        .on_window_event(|window, event| {
            let Some(shell) = shell(window.app_handle()) else {
                return;
            };
            if window.label() != crate::window::MAIN {
                return;
            }
            if let WindowEvent::CloseRequested { api, .. } = event
                && !shell.windows_may_close()
            {
                api.prevent_close();
                shell.hide_window();
            }
            shell.look_at_window();
        })
        .setup(move |app| open(app, facts));
    #[cfg(target_os = "macos")]
    let builder = builder.menu(menu);
    let app = match builder.build(context) {
        Ok(app) => app,
        Err(error) => {
            eprintln!("{error}");
            return ExitCode::FAILURE;
        }
    };
    app.run(|app, event| {
        let Some(shell) = shell(app) else {
            return;
        };
        match event {
            // Without a code nobody of the app asked for it: the last window closed, or the system.
            RunEvent::ExitRequested {
                code: None, api, ..
            } => {
                api.prevent_exit();
            }
            RunEvent::Exit => shell.starts_again()(),
            #[cfg(target_os = "macos")]
            RunEvent::Reopen { .. } => shell.show_window(),
            _ => {}
        }
    });
    ExitCode::SUCCESS
}
