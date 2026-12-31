//! `i18n.ts`: what the app says outside its window, in its two languages. The texts of the updater
//! are in [`crate::update::text`].

mod dates;
mod table;

use tokio::sync::watch;

pub use crate::update::text::Language;

/// The language in use and the texts in it.
pub struct Texts(watch::Sender<Language>);

impl Texts {
    pub fn new(language: Language) -> Self {
        Self(watch::Sender::new(language))
    }

    pub fn language(&self) -> Language {
        *self.0.borrow()
    }

    /// Those who listen are told only when it is another one.
    pub fn speak(&self, language: Language) {
        self.0.send_if_modified(|active| {
            let changes = *active != language;
            *active = language;
            changes
        });
    }

    pub fn changes(&self) -> watch::Receiver<Language> {
        self.0.subscribe()
    }

    /// The text of a key with its `{names}` replaced. Without that key, the key.
    pub fn text(&self, key: &str, values: &[(&str, &str)]) -> String {
        let template = find(self.language(), key).unwrap_or(key);
        fill(template, values)
    }

    /// The text for one or for several, which also knows `{count}`.
    pub fn many(&self, key: &str, count: usize, values: &[(&str, &str)]) -> String {
        let form = if count == 1 { "one" } else { "other" };
        let language = self.language();
        let template = find(language, &format!("{key}_{form}")).or_else(|| find(language, key));
        let number = count.to_string();
        let values = [&[("count", number.as_str())], values].concat();
        fill(template.unwrap_or(key), &values)
    }
}

fn find(language: Language, key: &str) -> Option<&'static str> {
    let (_, es, en) = table::TABLE.iter().find(|(name, ..)| *name == key)?;
    Some(match language {
        Language::Es => es,
        Language::En => en,
    })
}

/// What is not known stays as it is. The values are not looked at again.
fn fill(template: &str, values: &[(&str, &str)]) -> String {
    let mut text = String::with_capacity(template.len());
    let mut rest = template;
    while let Some(at) = rest.find('{') {
        text.push_str(&rest[..at]);
        rest = &rest[at..];
        let name = rest[1..].split('}').next().unwrap_or_default();
        let known = values.iter().find(|(known, _)| *known == name);
        if let Some((_, value)) = known.filter(|_| rest.len() > name.len() + 1) {
            text.push_str(value);
            rest = &rest[name.len() + 2..];
        } else {
            text.push('{');
            rest = &rest[1..];
        }
    }
    text + rest
}
