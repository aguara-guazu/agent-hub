//! `Intl.DateTimeFormat` in the two languages of the app, in the zone of the computer.

use hub_js::zone::{civil, system_zone};

use super::{Language, Texts};

const ES: [&str; 12] = [
    "ene", "feb", "mar", "abr", "may", "jun", "jul", "ago", "sept", "oct", "nov", "dic",
];
const EN: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

impl Texts {
    /// The hour, as in `timeStyle: "short"`. Nothing for what is not a time.
    pub fn hour(&self, millis: i64) -> String {
        let Some(at) = civil(system_zone(), millis) else {
            return String::new();
        };
        let (hour, minute) = (at.hour, at.minute);
        match self.language() {
            Language::Es => format!("{hour}:{minute:02}"),
            Language::En => {
                let half = if hour < 12 { "AM" } else { "PM" };
                format!("{}:{minute:02} {half}", (hour + 11) % 12 + 1)
            }
        }
    }

    /// The day and the hour, as in `dateStyle: "medium", timeStyle: "short"`.
    pub fn moment(&self, millis: i64) -> String {
        let Some(at) = civil(system_zone(), millis) else {
            return String::new();
        };
        let months = match self.language() {
            Language::Es => ES,
            Language::En => EN,
        };
        let month = usize::try_from(at.month).ok();
        let month = month.and_then(|month| months.get(month.checked_sub(1)?));
        let (month, hour) = (month.copied().unwrap_or_default(), self.hour(millis));
        let (day, year) = (at.day, at.year);
        match self.language() {
            Language::Es => format!("{day} {month} {year}, {hour}"),
            Language::En => format!("{month} {day}, {year}, {hour}"),
        }
    }
}
