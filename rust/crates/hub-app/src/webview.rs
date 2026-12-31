//! Windows 10 may not have WebView2: no window opens then, and nothing says why.

use std::process::Command;

use hub_desktop::i18n::Texts;
use hub_desktop::language::Preference;
use rfd::{MessageButtons, MessageDialog, MessageDialogResult, MessageLevel};

use crate::facts::{APP_NAME, Facts};

/// Whether windows can open, once the person was offered what is missing.
pub fn is_ready(facts: &Facts) -> bool {
    let is_here = || tauri::webview_version().is_ok();
    if is_here() {
        return true;
    }
    let language = facts.state_dir.join("language");
    let preference = Preference::read(language, crate::shell::system_locale());
    let texts = Texts::new(preference.language());
    let install = texts.text("webview.install", &[]);
    loop {
        let leave = texts.text("webview.leave", &[]);
        let answer = MessageDialog::new()
            .set_level(MessageLevel::Warning)
            .set_title(APP_NAME)
            .set_description(texts.text("webview.missing", &[]))
            .set_buttons(MessageButtons::OkCancelCustom(install.clone(), leave))
            .show();
        if answer != MessageDialogResult::Custom(install.clone()) {
            return false;
        }
        // The installer of Microsoft shows how it goes, and asks again when it could not.
        let _ = Command::new(facts.webview_setup()).arg("/install").status();
        if is_here() {
            return true;
        }
    }
}
