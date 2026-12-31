//! What the recordings of the meetings ask of the app.

use std::sync::Arc;

use hub_capture::Recorder;
use hub_desktop::BoxFuture;
use hub_desktop::lifecycle::Dialog;
use hub_desktop::modules::transcriptions::{
    Capture, Click, Decide, Ear, Question, Source, Studio, Told, View,
};

use crate::question::{self, Texted};
use crate::shell::{Shell, lock};
use crate::{dialogs, window};

impl Studio for Shell {
    fn is_leaving(&self) -> bool {
        self.leaves()
    }

    fn microphone_allowed(&self) -> BoxFuture<'_, bool> {
        Box::pin(hub_capture::microphone_allowed())
    }

    fn capture(&self, ear: Ear) -> BoxFuture<'_, Result<Arc<dyn Capture>, String>> {
        Box::pin(async move { Ok(Arc::new(Recorder::new(ear)) as Arc<dyn Capture>) })
    }

    fn tell(&self, told: Told) {
        let click = told.click;
        let shown = self.notify(&told.title, &told.body, move |shell| match &click {
            Click::Nothing => {}
            Click::Home => {
                let recordings = shell.recordings();
                if recordings.is_some_and(|it| it.view().status.enabled) {
                    shell.open_route("/home");
                }
            }
            Click::Source(id) => shell.offer_sources(id.clone()),
        });
        lock(&self.told).extend(shown);
    }

    fn untell(&self) {
        for shown in lock(&self.told).drain(..) {
            shown.close();
        }
    }

    fn ask(
        &self,
        title: String,
        body: String,
        decide: Decide,
    ) -> Result<Box<dyn Question>, String> {
        let texted = Texted { title, body };
        let asked = question::ask(&self.app, &self.texts, texted, decide);
        Ok(Box::new(asked))
    }

    fn changed(&self, view: &View) {
        lock(&self.recording).clone_from(&view.tray);
        if let Some(window) = self.window() {
            let status = serde_json::to_value(&view.status).unwrap_or_default();
            window::push(&window, "recordingChanged", &status);
        }
        self.redraw();
    }
}

impl Shell {
    fn offer_sources(&self, id: String) {
        let Some(shell) = self.me().upgrade() else {
            return;
        };
        let say = |key: &str| self.texts.text(key, &[]);
        let dialog = Dialog {
            title: String::new(),
            message: say("recording.visualTitle"),
            detail: say("recording.visualHint"),
            buttons: vec![
                say("tray.recordTab"),
                say("tray.recordWindow"),
                say("recording.noVisual"),
            ],
            default: 0,
            cancel: 2,
        };
        tauri::async_runtime::spawn(async move {
            let source = match dialogs::ask(&shell.app, dialog).await {
                0 => Source::Tab,
                1 => Source::Window,
                _ => return,
            };
            if let Some(recordings) = shell.recordings() {
                recordings.read_names_of(&id, source).await;
            }
        });
    }
}
