//! `tray.ts`: what the menu of the tray shows, before it becomes a menu of the system.

use crate::i18n::Texts;
use crate::supervisor::State;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Action {
    Show,
    Hide,
    ToggleAutostart,
    RestartCore,
    RestartClient,
    RecordingStart,
    RecordingStop,
    RecordingWindow,
    RecordingTab,
    CancelQuit,
    Quit,
}

impl Action {
    const ALL: [Self; 11] = [
        Self::Show,
        Self::Hide,
        Self::ToggleAutostart,
        Self::RestartCore,
        Self::RestartClient,
        Self::RecordingStart,
        Self::RecordingStop,
        Self::RecordingWindow,
        Self::RecordingTab,
        Self::CancelQuit,
        Self::Quit,
    ];

    pub fn named(name: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|action| action.name() == name)
    }

    pub fn name(self) -> &'static str {
        match self {
            Self::Show => "show",
            Self::Hide => "hide",
            Self::ToggleAutostart => "toggle-autostart",
            Self::RestartCore => "restart-core",
            Self::RestartClient => "restart-client",
            Self::RecordingStart => "recording-start",
            Self::RecordingStop => "recording-stop",
            Self::RecordingWindow => "recording-window",
            Self::RecordingTab => "recording-tab",
            Self::CancelQuit => "cancel-quit",
            Self::Quit => "quit",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Item {
    Separator,
    /// Something to read, which cannot be chosen.
    Note(String),
    Choice {
        action: Action,
        label: String,
        enabled: bool,
    },
    Check {
        action: Action,
        label: String,
        checked: bool,
    },
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Shortcut {
    pub label: String,
    pub registered: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Recording {
    /// Of the one in course.
    pub title: Option<String>,
    pub busy: bool,
}

pub struct View {
    pub core: State,
    pub window_visible: bool,
    pub autostart: bool,
    pub shortcut: Option<Shortcut>,
    /// A desktop client goes on with an old list of tools.
    pub client_restart: bool,
    /// The person is leaving and the teams are being stopped: how it goes, with the time left.
    pub quit_status: Option<String>,
    /// `None` where meetings cannot be recorded.
    pub recording: Option<Recording>,
}

pub fn menu(view: &View, texts: &Texts) -> Vec<Item> {
    let say = |key: &str| texts.text(key, &[]);
    let choice = |action: Action, key: &str| Item::Choice {
        action,
        label: say(key),
        enabled: true,
    };
    let mut items = vec![Item::Note(say(&format!("tray.core.{}", view.core.name())))];
    items.extend(view.quit_status.clone().map(Item::Note));
    items.push(Item::Separator);
    items.push(if view.window_visible {
        choice(Action::Hide, "tray.hide")
    } else {
        choice(Action::Show, "tray.show")
    });
    if let Some(shortcut) = &view.shortcut {
        let key = if shortcut.registered {
            "tray.shortcut"
        } else {
            "tray.shortcutUnavailable"
        };
        items.push(Item::Note(
            texts.text(key, &[("shortcut", &shortcut.label)]),
        ));
    }
    items.push(Item::Check {
        action: Action::ToggleAutostart,
        label: say("tray.autostart"),
        checked: view.autostart,
    });
    items.push(Item::Choice {
        action: Action::RestartCore,
        label: say("tray.restartCore"),
        enabled: !matches!(view.core, State::Starting | State::Restarting),
    });
    if view.client_restart {
        items.push(choice(Action::RestartClient, "tray.restartClient"));
    }
    if let Some(recording) = &view.recording {
        items.extend(recording_items(recording, texts));
    }
    items.push(Item::Separator);
    if view.quit_status.is_some() {
        items.push(choice(Action::CancelQuit, "tray.cancelQuit"));
    }
    items.push(choice(Action::Quit, "tray.quit"));
    items
}

fn recording_items(recording: &Recording, texts: &Texts) -> Vec<Item> {
    let choice = |action: Action, key: &str| Item::Choice {
        action,
        label: texts.text(key, &[]),
        enabled: !recording.busy,
    };
    let Some(title) = &recording.title else {
        return vec![
            Item::Separator,
            choice(Action::RecordingStart, "tray.recordStart"),
        ];
    };
    vec![
        Item::Separator,
        Item::Note(texts.text("tray.recording", &[("title", title)])),
        choice(Action::RecordingTab, "tray.recordTab"),
        choice(Action::RecordingWindow, "tray.recordWindow"),
        choice(Action::RecordingStop, "tray.recordStop"),
    ]
}

/// What the icon says, with the shortcut when it works.
pub fn tooltip(shortcut: Option<&str>, texts: &Texts) -> String {
    shortcut.map_or_else(
        || texts.text("tray.tooltip", &[]),
        |shortcut| texts.text("tray.tooltipShortcut", &[("shortcut", shortcut)]),
    )
}
