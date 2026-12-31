//! `ipc.ts`: what the interface asks of the app. `bridge.js` names the calls.

use std::path::Path;
use std::sync::Arc;

use hub_desktop::clients::Outcome;
use hub_desktop::stored_pdf;
use serde_json::{Value, json};
use tauri::State;

use crate::shell::Shell;
use crate::{downloads, system, window};

fn told(outcome: &Outcome) -> Value {
    json!({ "ok": outcome.ok, "detail": outcome.detail })
}

fn text(args: &[Value], at: usize) -> &str {
    args.get(at).and_then(Value::as_str).unwrap_or_default()
}

fn on(args: &[Value]) -> bool {
    args.first() == Some(&Value::Bool(true))
}

/// The only command of the app. An error is the message that the page gets.
#[tauri::command]
pub async fn bridge(
    shell: State<'_, Arc<Shell>>,
    name: String,
    args: Vec<Value>,
) -> Result<Value, String> {
    answer(&shell, &name, &args).await
}

async fn answer(shell: &Arc<Shell>, name: &str, args: &[Value]) -> Result<Value, String> {
    let desktop = shell.desktop().cloned().ok_or("the app is still opening")?;
    let failed = |error: hub_desktop::Error| error.to_string();
    Ok(match name {
        "getSession" => {
            let token = desktop.session().await.map_err(failed)?;
            token.expose().into()
        }
        "syncNow" => {
            desktop.sync_now().await.map_err(failed)?;
            Value::Null
        }
        "getCoreStatus" => shell.core_status(),
        "restartCore" => {
            shell.restart_core().await?;
            Value::Null
        }
        "getWindowVisibility" => shell.window_is_seen().into(),
        "openStoredPdf" => {
            let files = desktop.files();
            let temporary = std::env::temp_dir();
            let show = |path: &Path| system::open(path);
            let id = text(args, 0);
            told(&stored_pdf::open(&*files, id, &temporary, &shell.texts, &show).await)
        }
        "restartClient" => {
            let restarts = shell.restarts().ok_or("the app is still opening")?;
            told(&restarts.restart(text(args, 0)).await)
        }
        "attachNavigation" => {
            let pending = shell.navigation.attach();
            let delivers = pending
                .as_ref()
                .map(|route| format!("; entrega la ruta pendiente {route}"));
            shell.log(&format!(
                "[navigation] renderer escuchando{}",
                delivers.unwrap_or_default()
            ));
            pending.into()
        }
        "getLanguage" => shell.preference.chosen().into(),
        "setLanguage" => {
            let log = shell.logger();
            let chosen = shell.preference.choose(text(args, 0), &shell.texts, &log);
            shell.redraw();
            chosen.into()
        }
        "getVersionInfo" => {
            let info = shell.versions.read().await;
            json!({
                "current": info.current,
                "latest": info.latest,
                "page": info.page,
                "state": info.state,
                "checkedAt": hub_js::iso_string(info.checked_at),
            })
        }
        "getAppVersion" => shell.app.package_info().version.to_string().into(),
        "getUpdateStatus" => {
            let (enabled, report) = desktop.update_status().map_err(failed)?;
            let mut status = json!({ "enabled": enabled });
            let report = serde_json::to_value(report).map_err(|error| error.to_string())?;
            if let (Value::Object(status), Value::Object(report)) = (&mut status, report) {
                status.extend(report);
            }
            status
        }
        "getAutoUpdate" => desktop.auto_update().map_err(failed)?.into(),
        "setAutoUpdate" => {
            // Only what the page says with a boolean changes it.
            match args.first() {
                Some(Value::Bool(enabled)) => {
                    desktop.set_auto_update(*enabled).map_err(failed)?.into()
                }
                _ => desktop.auto_update().map_err(failed)?.into(),
            }
        }
        "getAutostart" => shell.autostart().into(),
        "setAutostart" => shell.set_autostart(on(args))?.into(),
        "openExternal" => {
            let url = window::external(text(args, 0)).ok_or("this address is not opened")?;
            system::open(url.as_str())?;
            Value::Null
        }
        "copy" => {
            let copied = text(args, 0).to_owned();
            let main = shell.app.run_on_main_thread(move || system::copy(&copied));
            main.map_err(|error| error.to_string())?;
            Value::Null
        }
        "pickFile" => {
            let place = downloads::choose(&shell.app, text(args, 0)).await;
            place.map(|place| shell.places.keep(place)).into()
        }
        "download" => {
            let place = shell.places.take(text(args, 0));
            let place = place.ok_or("the place of the file is no longer known")?;
            let path = text(args, 1);
            if !path.starts_with("/api/") {
                return Err("only files of the core are written".to_owned());
            }
            let token = desktop.session().await.map_err(failed)?;
            let url = format!("{}{path}", desktop.base_url());
            downloads::write(url, token.expose(), &place).await?;
            Value::Null
        }
        #[cfg(target_os = "linux")]
        "press" => {
            shell.press(text(args, 0));
            Value::Null
        }
        name if name.contains("Recording") => recording(shell, name, args).await?,
        #[cfg(debug_assertions)]
        "probe" => crate::probe::answer(shell, args).await,
        _ => return Err(format!("unknown call: {name}")),
    })
}

/// The interface gets how the recordings are after each call.
async fn recording(shell: &Shell, name: &str, args: &[Value]) -> Result<Value, String> {
    let recordings = shell.recordings().ok_or("the app is still opening")?;
    let status = match name {
        "getRecordingStatus" => recordings.status().await,
        "setRecordingEnabled" => {
            let Some(Value::Bool(enabled)) = args.first() else {
                return Err("Invalid recording setting".to_owned());
            };
            recordings.enable(*enabled).await?;
            return Ok(Value::Null);
        }
        "startRecording" => recordings.record_offer(text(args, 0)).await,
        "stopRecording" => recordings.stop().await,
        "dismissRecordingOffer" => recordings.dismiss(text(args, 0)),
        "chooseRecordingCalendar" => {
            let key = args.get(1).and_then(Value::as_str);
            recordings.choose_calendar(text(args, 0), key)
        }
        _ => return Err(format!("unknown call: {name}")),
    };
    serde_json::to_value(status).map_err(|error| error.to_string())
}
