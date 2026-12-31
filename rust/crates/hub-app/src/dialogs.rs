//! The dialogs of the system.

use hub_desktop::lifecycle::Dialog;
use tauri::AppHandle;
use tokio::sync::oneshot;

/// The index of the button. When the app is leaving, the one that cancels.
pub async fn ask(app: &AppHandle, dialog: Dialog) -> usize {
    let cancel = dialog.cancel;
    let (answer, answered) = oneshot::channel();
    let shown = app.run_on_main_thread(move || show(dialog, answer));
    if shown.is_err() {
        return cancel;
    }
    answered.await.unwrap_or(cancel)
}

#[cfg(target_os = "macos")]
fn show(dialog: Dialog, answer: oneshot::Sender<usize>) {
    let answered = objc2::MainThreadMarker::new().map_or(dialog.cancel, |thread| {
        crate::system::macos::alert(&dialog, thread)
    });
    let _ = answer.send(answered);
}

#[cfg(not(target_os = "macos"))]
fn show(dialog: Dialog, answer: oneshot::Sender<usize>) {
    use rfd::{AsyncMessageDialog, MessageButtons, MessageDialogResult};

    let buttons = match dialog.buttons.as_slice() {
        [first, second, third, ..] => {
            MessageButtons::YesNoCancelCustom(first.clone(), second.clone(), third.clone())
        }
        [first, second] => MessageButtons::OkCancelCustom(first.clone(), second.clone()),
        [only] => MessageButtons::OkCustom(only.clone()),
        [] => MessageButtons::Ok,
    };
    let title = match dialog.title.as_str() {
        "" => crate::facts::APP_NAME,
        title => title,
    };
    let text = if dialog.message == title {
        dialog.detail.clone()
    } else {
        format!("{}\n\n{}", dialog.message, dialog.detail)
    };
    let asked = AsyncMessageDialog::new()
        .set_title(title)
        .set_description(text)
        .set_buttons(buttons)
        .show();
    tauri::async_runtime::spawn(async move {
        let chosen = match asked.await {
            MessageDialogResult::Custom(label) => {
                dialog.buttons.iter().position(|button| *button == label)
            }
            MessageDialogResult::Ok | MessageDialogResult::Yes => Some(0),
            MessageDialogResult::No => Some(1),
            MessageDialogResult::Cancel => None,
        };
        let _ = answer.send(chosen.unwrap_or(dialog.cancel));
    });
}
