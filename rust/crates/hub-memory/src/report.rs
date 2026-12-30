//! A report of a problem that a person can publish as an issue.

use std::path::Path;

use hub_js::{JsValue, utf16_len};
use url::form_urlencoded::Serializer;

use crate::data::{head, js, object};
use crate::redact;

const ISSUES: &str = "https://github.com/aguara-guazu/agent-hub/issues/new";
/// A longer link may not open: it carries the newest lines, and the text all of them.
const MAX_URL: usize = 7000;
const LINES: [usize; 6] = [200, 120, 60, 30, 10, 0];

#[derive(Clone, Debug, Default)]
pub struct Problem<'a> {
    pub title: String,
    pub summary: String,
    pub error: String,
    pub environment: Vec<(&'a str, String)>,
    pub details: Vec<(&'a str, String)>,
    pub logs: Vec<(&'a str, Vec<String>)>,
}

#[derive(Clone, Debug, PartialEq)]
pub struct Report {
    pub title: String,
    pub text: String,
    /// A new issue with the title and what fits of the text.
    pub url: String,
}

impl Report {
    pub fn json(&self) -> JsValue {
        object([
            ("title", js(self.title.as_str())),
            ("text", js(self.text.as_str())),
            ("url", js(self.url.as_str())),
        ])
    }
}

fn list(values: &[(&str, String)]) -> String {
    let line = |(key, value): &(&str, String)| format!("- {key}: {value}");
    values.iter().map(line).collect::<Vec<_>>().join("\n")
}

fn fenced(text: &str) -> String {
    format!("```\n{}\n```\n", text.replace("```", "'''"))
}

fn body(problem: &Problem<'_>, lines: usize) -> String {
    let mut body = format!(
        "### Qué pasó\n{}\n\n### Entorno\n{}\n",
        problem.summary,
        list(&problem.environment)
    );
    if !problem.details.is_empty() {
        body += &format!("\n### Detalle\n{}\n", list(&problem.details));
    }
    body += &format!("\n### Error\n{}", fenced(&problem.error));
    for (name, log) in &problem.logs {
        let shown = &log[log.len().saturating_sub(lines)..];
        if !shown.is_empty() {
            let count = shown.len();
            body += &format!("\n### Log: {name} (últimas {count} líneas)\n");
            body += &fenced(&shown.join("\n"));
        }
    }
    if lines != LINES[0] {
        body += "\n_El log se recortó para que entre en el enlace; usá «Copiar reporte» para \
                 incluir el reporte completo._";
    }
    body
}

fn link(title: &str, body: &str) -> String {
    let mut query = Serializer::new(String::new());
    query.append_pair("title", title).append_pair("body", body);
    format!("{ISSUES}?{}", query.finish())
}

/// `home` is the folder of the person, that the report does not name.
pub fn build(problem: &Problem<'_>, home: &Path) -> Report {
    let public = |text: &str| redact::report(text, Some(home));
    let title = head(&public(&problem.title), 200).to_string_lossy();
    let mut links = LINES
        .iter()
        .map(|lines| link(&title, &public(&body(problem, *lines))));
    let fits = links.find(|link| utf16_len(link) <= MAX_URL);
    let url = fits.unwrap_or_else(|| {
        let text = "_Usá «Copiar reporte» en Agent Hub y pegá el texto aquí._";
        link(&title, text)
    });
    Report {
        text: public(&body(problem, LINES[0])),
        title,
        url,
    }
}
