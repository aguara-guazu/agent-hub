//! `main.ts` and `i18n.ts`: the language that the person chose in the settings.

use std::path::PathBuf;
use std::sync::Mutex;

use crate::i18n::{Language, Texts};
use crate::{Log, lock};

const AUTO: &str = "auto";

/// The language to speak. Whoever has a system in another language is spoken to in Spanish.
pub fn resolve(preference: &str, locale: &str) -> Language {
    let base = match preference {
        AUTO => locale.split(['-', '_']).next().unwrap_or_default(),
        fixed => fixed,
    };
    if base.eq_ignore_ascii_case("en") {
        Language::En
    } else {
        Language::Es
    }
}

fn known(value: &str) -> Option<&'static str> {
    ["es", "en", AUTO].into_iter().find(|known| *known == value)
}

pub struct Preference {
    file: PathBuf,
    /// The one of the system.
    locale: String,
    chosen: Mutex<&'static str>,
}

impl Preference {
    pub fn read(file: PathBuf, locale: String) -> Self {
        let stored = std::fs::read_to_string(&file).unwrap_or_default();
        let chosen = known(stored.trim()).unwrap_or(AUTO);
        Self {
            file,
            locale,
            chosen: Mutex::new(chosen),
        }
    }

    pub fn chosen(&self) -> &'static str {
        *lock(&self.chosen)
    }

    pub fn language(&self) -> Language {
        resolve(self.chosen(), &self.locale)
    }

    /// Keeps it and speaks it, and gives the one that is left: what is not one changes nothing.
    pub fn choose(&self, value: &str, texts: &Texts, log: &Log) -> &'static str {
        let Some(value) = known(value) else {
            return self.chosen();
        };
        if let Err(error) = std::fs::write(&self.file, value) {
            log(&format!(
                "[language] no se pudo guardar la preferencia: {error}"
            ));
        }
        *lock(&self.chosen) = value;
        texts.speak(self.language());
        value
    }
}
