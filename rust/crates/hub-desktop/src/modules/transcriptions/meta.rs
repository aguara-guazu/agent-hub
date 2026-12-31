//! What is written beside the audio of a recording, in its `meta.json`.

use serde::Serialize;
use serde_json::Value;

pub const FILE: &str = "meta.json";

/// The microphone and what the rest of the call says.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Track {
    Mic,
    System,
}

impl Track {
    pub const ALL: [Self; 2] = [Self::Mic, Self::System];

    pub fn name(self) -> &'static str {
        match self {
            Self::Mic => "mic",
            Self::System => "system",
        }
    }

    pub fn file(self) -> String {
        format!("{}.webm", self.name())
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct TrackMeta {
    pub file: String,
    /// `None` when it never opened. It aligns the tracks with each other.
    pub started_at: Option<String>,
    pub bytes: usize,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub error: Option<String>,
    /// It opened and is not complete. All the audio that arrived is kept.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<String>,
}

impl TrackMeta {
    pub fn is_broken(&self) -> bool {
        self.error.is_some() || self.interrupted.is_some()
    }
}

#[derive(Clone, Debug, Default, Serialize)]
pub struct Tracks {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mic: Option<TrackMeta>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<TrackMeta>,
}

impl Tracks {
    pub fn of(&self, track: Track) -> Option<&TrackMeta> {
        match track {
            Track::Mic => self.mic.as_ref(),
            Track::System => self.system.as_ref(),
        }
    }

    pub fn slot(&mut self, track: Track) -> &mut Option<TrackMeta> {
        match track {
            Track::Mic => &mut self.mic,
            Track::System => &mut self.system,
        }
    }

    pub fn iter_mut(&mut self) -> impl Iterator<Item = &mut TrackMeta> {
        [&mut self.mic, &mut self.system].into_iter().flatten()
    }
}

/// Who talked, as the picture of the call showed it.
#[derive(Clone, Debug, Serialize)]
pub struct Hint {
    pub at: Value,
    pub name: String,
}

#[derive(Clone, Debug, Serialize)]
pub struct Meta {
    pub schema: u8,
    pub id: String,
    pub title: String,
    pub event_id: Option<String>,
    pub scheduled_end: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub calendar_event: Option<Value>,
    /// The calendar may still tell which meeting it was.
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub match_calendar_on_save: bool,
    pub started_at: String,
    pub ended_at: Option<String>,
    pub tracks: Tracks,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub speaker_hints: Vec<Hint>,
    pub app_version: String,
    #[serde(skip_serializing_if = "std::ops::Not::not")]
    pub incomplete: bool,
}
