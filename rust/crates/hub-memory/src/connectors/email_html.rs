//! HTML of the mail the hub sends to the own account. It reads the subset of markdown of the
//! viewer of the app: text is always escaped, no HTML of the source is emitted, links only take
//! http, https and mailto, and images are shown as links. Styles go inline and the layout uses
//! tables, because mail clients drop style sheets and flexible layouts.

use std::sync::LazyLock;

use hub_contracts::memory::trimmed;
use regress::{Match, Regex};
use url::Url;

use crate::data::head;

const MAX_CHARS: usize = 200_000;
const MAX_INLINE_CHARS: usize = 4_000;
const MAX_DEPTH: usize = 6;

const FONT: &str = "-apple-system,BlinkMacSystemFont,'Segoe UI',Roboto,Helvetica,Arial,sans-serif";
const MONO: &str = "ui-monospace,SFMono-Regular,Menlo,Consolas,monospace";
const INK: &str = "#1d2329";
const MUTED: &str = "#5f6b76";
const LINE: &str = "#e3e7eb";
const ACCENT: &str = "#0f8a5f";
const SOFT: &str = "#f3f6f8";

fn style_p() -> String {
    format!("margin:0 0 14px;font:15px/1.6 {FONT};color:{INK};")
}

fn style_h(level: usize) -> String {
    let top = if level <= 2 { 22 } else { 18 };
    let size = [0, 20, 18, 16, 15, 14, 14][level];
    format!("margin:{top}px 0 8px;font:600 {size}px/1.35 {FONT};color:{INK};")
}

fn style_list() -> String {
    format!("margin:0 0 14px;padding-left:22px;font:15px/1.6 {FONT};color:{INK};")
}

const STYLE_LI: &str = "margin:0 0 6px;";

fn compiled(source: &str) -> Option<Regex> {
    Regex::new(source).ok()
}

macro_rules! patterns {
    ($($name:ident = $source:expr;)*) => {
        $(static $name: LazyLock<Option<Regex>> = LazyLock::new(|| compiled($source));)*
    };
}

patterns! {
    ESCAPED = r"^\\([\\`*_{}\[\]()#+\-.!>|~])";
    CODE = r"^`([^`]+)`";
    LINK = r#"^\[([^\]]+)\]\(([^)\s]+)(?:\s+"[^"]*")?\)"#;
    IMAGE = r#"^!\[([^\]]*)\]\(([^)\s]+)(?:\s+"[^"]*")?\)"#;
    STRONG = r"^(\*\*|__)(?=\S)(.+?)(?<=\S)\1";
    EMPHASIS = r"^(\*|_)(?=\S)(.+?)(?<=\S)\1";
    DELETED = r"^~~(?=\S)(.+?)(?<=\S)~~";
    FENCE = r"^\s{0,3}(```+|~~~+)";
    RULE = r"^\s{0,3}([-*_])(\s*\1){2,}\s*$";
    LIST_ITEM = r"^(\s*)([-*+]|\d{1,9}[.)])\s+(.*)$";
    TABLE_SEPARATOR = r"^\s*(?:\|\s*)?:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)*(?:\|\s*)?$";
    QUOTE = r"^\s{0,3}>";
    QUOTE_MARK = r"^\s{0,3}>\s?";
    INDENTED = r"^\s+\S";
    INDENT = r"^\s*";
    MARKUP = r"[#*_`>|\-\[\]()]";
    SPACES = r"\s+";
}

fn found<'a>(pattern: &LazyLock<Option<Regex>>, text: &'a str) -> Option<(&'a str, Match)> {
    Some((text, pattern.as_ref()?.find(text)?))
}

fn matches(pattern: &LazyLock<Option<Regex>>, text: &str) -> bool {
    found(pattern, text).is_some()
}

/// The level and title of a heading, as `^\s{0,3}(#{1,6})\s+(.*?)\s*#*\s*$` captures them in 1.0.3,
/// read in one pass: that pattern takes cubic time over a long run of spaces inside a title.
fn heading(line: &str) -> Option<(usize, &str)> {
    let space = |c: char| trimmed(c.encode_utf8(&mut [0; 4])).is_empty();
    let marked = line.trim_start_matches(space);
    if line[..line.len() - marked.len()].chars().count() > 3 {
        return None;
    }
    let rest = marked.trim_start_matches('#');
    let marks = marked.len() - rest.len();
    let text = rest.trim_start_matches(space);
    if !(1..=6).contains(&marks) || text.len() == rest.len() {
        return None;
    }
    let text = text.trim_end_matches(space).trim_end_matches('#');
    let text = text.trim_end_matches(space);
    (!text.contains(['\n', '\r', '\u{2028}', '\u{2029}'])).then_some((marks, text))
}

fn group<'a>((text, found): &(&'a str, Match), index: usize) -> &'a str {
    found.group(index).map_or("", |range| &text[range])
}

fn replace(pattern: &LazyLock<Option<Regex>>, text: &str, with: &str) -> String {
    let Some(pattern) = pattern.as_ref() else {
        return text.to_owned();
    };
    let (mut out, mut end) = (String::new(), 0);
    for found in pattern.find_iter(text) {
        out.push_str(&text[end..found.start()]);
        out.push_str(with);
        end = found.end();
    }
    out.push_str(&text[end..]);
    out
}

pub fn escape_html(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for char in value.chars() {
        match char {
            '&' => out.push_str("&amp;"),
            '<' => out.push_str("&lt;"),
            '>' => out.push_str("&gt;"),
            '"' => out.push_str("&quot;"),
            '\'' => out.push_str("&#39;"),
            other => out.push(other),
        }
    }
    out
}

/// `None` but for http, https and mailto without embedded credentials.
pub fn safe_href(raw: &str) -> Option<String> {
    let url = Url::parse(trimmed(raw)).ok()?;
    let allowed = matches!(url.scheme(), "http" | "https" | "mailto");
    let plain = url.username().is_empty() && url.password().is_none_or(str::is_empty);
    (allowed && plain).then(|| url.into())
}

fn anchor(href: Option<String>, label: &str) -> String {
    match href {
        Some(href) => format!(
            "<a href=\"{}\" style=\"color:{ACCENT};text-decoration:underline;\">{label}</a>",
            escape_html(&href)
        ),
        None => format!("<span>{label}</span>"),
    }
}

fn inline(text: &str, depth: usize) -> String {
    if hub_js::utf16_len(text) > MAX_INLINE_CHARS {
        return escape_html(text);
    }
    let nested = |content: &str| inline(content, depth + 1);
    let mut out = String::new();
    let mut rest = text;
    while let Some(first) = rest.chars().next() {
        let (piece, length) = if let Some(one) = found(&ESCAPED, rest) {
            (escape_html(group(&one, 1)), one.1.end())
        } else if let Some(one) = found(&CODE, rest) {
            let code = format!(
                "<code style=\"padding:1px 5px;background:{SOFT};border-radius:4px;font:13px \
                 {MONO};color:{INK};\">{}</code>",
                escape_html(group(&one, 1))
            );
            (code, one.1.end())
        } else if let Some(one) = found(&IMAGE, rest) {
            let alt = Some(group(&one, 1)).filter(|alt| !alt.is_empty());
            let label = format!("Imagen: {}", alt.unwrap_or("sin descripción"));
            (
                anchor(safe_href(group(&one, 2)), &escape_html(&label)),
                one.1.end(),
            )
        } else if let Some(one) = found(&LINK, rest) {
            let label = if depth < MAX_DEPTH {
                nested(group(&one, 1))
            } else {
                escape_html(group(&one, 1))
            };
            (anchor(safe_href(group(&one, 2)), &label), one.1.end())
        } else if depth < MAX_DEPTH
            && let Some(one) = found(&STRONG, rest)
        {
            let strong = format!("<strong>{}</strong>", nested(group(&one, 2)));
            (strong, one.1.end())
        } else if depth < MAX_DEPTH
            && let Some(one) = found(&EMPHASIS, rest)
        {
            (format!("<em>{}</em>", nested(group(&one, 2))), one.1.end())
        } else if depth < MAX_DEPTH
            && let Some(one) = found(&DELETED, rest)
        {
            (
                format!("<del>{}</del>", nested(group(&one, 1))),
                one.1.end(),
            )
        } else {
            let length = first.len_utf8();
            (escape_html(&rest[..length]), length)
        };
        out.push_str(&piece);
        rest = &rest[length..];
    }
    out
}

fn cells(line: &str) -> Vec<String> {
    let line = trimmed(line);
    let line = line.strip_prefix('|').unwrap_or(line);
    let line = line.strip_suffix('|').unwrap_or(line);
    let mut cells = vec![String::new()];
    let mut previous = None;
    for char in line.chars() {
        if char == '|' && previous != Some('\\') {
            cells.push(String::new());
        } else if let Some(cell) = cells.last_mut() {
            cell.push(char);
        }
        previous = Some(char);
    }
    cells
        .iter()
        .map(|cell| trimmed(cell).replace("\\|", "|"))
        .collect()
}

fn indent_of(line: &str) -> usize {
    found(&INDENT, line).map_or(0, |one| group(&one, 0).chars().count())
}

fn dedent(lines: &[&str]) -> Vec<String> {
    let text = lines.iter().filter(|line| !trimmed(line).is_empty());
    let indent = text.map(|line| indent_of(line)).min().unwrap_or(0);
    lines
        .iter()
        .map(|line| line.chars().skip(indent).collect())
        .collect()
}

fn table_follows(line: &str, next: Option<&&str>) -> bool {
    line.contains('|')
        && next.is_some_and(|next| matches(&TABLE_SEPARATOR, next) && next.contains('-'))
}

fn starts_block(line: &str, next: Option<&&str>) -> bool {
    matches(&FENCE, line)
        || heading(line).is_some()
        || matches(&RULE, line)
        || matches(&QUOTE, line)
        || matches(&LIST_ITEM, line)
        || table_follows(line, next)
}

fn blocks(lines: &[&str], depth: usize) -> String {
    let mut out = String::new();
    let mut i = 0;
    while i < lines.len() {
        let line = lines[i];
        if trimmed(line).is_empty() {
            i += 1;
            continue;
        }
        if let Some(fence) = found(&FENCE, line) {
            let marker = group(&fence, 1);
            let mut body = Vec::new();
            i += 1;
            while i < lines.len() && !trimmed(lines[i]).starts_with(marker) {
                body.push(lines[i]);
                i += 1;
            }
            i += 1;
            out.push_str(&format!(
                "<pre style=\"margin:0 0 14px;padding:12px 14px;background:{SOFT};border-radius:8px;\
                 font:13px/1.5 {MONO};color:{INK};white-space:pre-wrap;word-break:break-word;\">{}\
                 </pre>",
                escape_html(&body.join("\n"))
            ));
            continue;
        }
        if let Some((marks, title)) = heading(line) {
            let level = (marks + 1).min(6);
            out.push_str(&format!(
                "<h{level} style=\"{}\">{}</h{level}>",
                style_h(level),
                inline(title, 0)
            ));
            i += 1;
            continue;
        }
        if matches(&RULE, line) {
            out.push_str(&format!(
                "<hr style=\"border:0;border-top:1px solid {LINE};margin:20px 0;\">"
            ));
            i += 1;
            continue;
        }
        if matches(&QUOTE, line) {
            let mut quoted = Vec::new();
            while i < lines.len() {
                let Some(mark) = found(&QUOTE_MARK, lines[i]) else {
                    break;
                };
                quoted.push(&lines[i][mark.1.end()..]);
                i += 1;
            }
            let content = if depth < MAX_DEPTH {
                blocks(&quoted, depth + 1)
            } else {
                escape_html(&quoted.join(" "))
            };
            out.push_str(&format!(
                "<blockquote style=\"margin:0 0 14px;padding:4px 0 4px 14px;border-left:3px solid \
                 {LINE};color:{MUTED};\">{content}</blockquote>"
            ));
            continue;
        }
        if table_follows(line, lines.get(i + 1)) {
            let columns = cells(line);
            i += 2;
            let mut rows = Vec::new();
            while i < lines.len() && !trimmed(lines[i]).is_empty() && lines[i].contains('|') {
                rows.push(cells(lines[i]));
                i += 1;
            }
            out.push_str(&table(&columns, &rows));
            continue;
        }
        if let Some(first) = found(&LIST_ITEM, line) {
            let base = hub_js::utf16_len(group(&first, 1));
            let numbered = |marker: &str| marker.chars().any(|char| char.is_ascii_digit());
            let ordered = numbered(group(&first, 2));
            let mut items: Vec<(&str, Vec<&str>)> = Vec::new();
            while i < lines.len() {
                let current = lines[i];
                let item = found(&LIST_ITEM, current);
                match &item {
                    Some(item) if hub_js::utf16_len(group(item, 1)) <= base => {
                        if numbered(group(item, 2)) != ordered && !items.is_empty() {
                            break;
                        }
                        items.push((group(item, 3), Vec::new()));
                    }
                    _ => {
                        let child = !trimmed(current).is_empty()
                            && (item.is_some() || matches(&INDENTED, current));
                        match items.last_mut() {
                            Some((_, children)) if child => children.push(current),
                            _ => break,
                        }
                    }
                }
                i += 1;
            }
            let tag = if ordered { "ol" } else { "ul" };
            let items: String = items
                .iter()
                .map(|(text, children)| {
                    let nested = if !children.is_empty() && depth < MAX_DEPTH {
                        let children = dedent(children);
                        let children: Vec<&str> = children.iter().map(String::as_str).collect();
                        blocks(&children, depth + 1)
                    } else {
                        String::new()
                    };
                    format!("<li style=\"{STYLE_LI}\">{}{nested}</li>", inline(text, 0))
                })
                .collect();
            out.push_str(&format!(
                "<{tag} style=\"{}\">{items}</{tag}>",
                style_list()
            ));
            continue;
        }
        let mut paragraph = vec![line];
        i += 1;
        while i < lines.len()
            && !trimmed(lines[i]).is_empty()
            && !starts_block(lines[i], lines.get(i + 1))
        {
            paragraph.push(lines[i]);
            i += 1;
        }
        let paragraph: Vec<&str> = paragraph.iter().map(|part| trimmed(part)).collect();
        out.push_str(&format!(
            "<p style=\"{}\">{}</p>",
            style_p(),
            inline(&paragraph.join(" "), 0)
        ));
    }
    out
}

fn table(columns: &[String], rows: &[Vec<String>]) -> String {
    let header: String = columns
        .iter()
        .map(|cell| {
            format!(
                "<th style=\"text-align:left;padding:8px 10px;border-bottom:2px solid {LINE};\
                 font-weight:600;\">{}</th>",
                inline(cell, 0)
            )
        })
        .collect();
    let body: String = rows
        .iter()
        .map(|row| {
            let cells: String = (0..columns.len())
                .map(|column| {
                    let cell = row.get(column).map_or("", String::as_str);
                    format!(
                        "<td style=\"padding:8px 10px;border-bottom:1px solid {LINE};\
                         vertical-align:top;\">{}</td>",
                        inline(cell, 0)
                    )
                })
                .collect();
            format!("<tr>{cells}</tr>")
        })
        .collect();
    format!(
        "<table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\" \
         style=\"border-collapse:collapse;width:100%;margin:0 0 14px;font:14px/1.5 {FONT};\
         color:{INK};\"><thead><tr>{header}</tr></thead><tbody>{body}</tbody></table>"
    )
}

/// HTML fragment of a markdown artifact; what exceeds the limit is cut and said.
pub fn markdown_to_email_html(source: &str) -> String {
    let truncated = hub_js::utf16_len(source) > MAX_CHARS;
    let text = if truncated {
        head(source, MAX_CHARS).to_string_lossy()
    } else {
        source.to_owned()
    };
    let text = text.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = text.split('\n').collect();
    let mut out = blocks(&lines, 0);
    if truncated {
        out.push_str(&format!(
            "<p style=\"{}color:{MUTED};\">El contenido es demasiado largo y se muestra recortado; \
             el completo está en la app.</p>",
            style_p()
        ));
    }
    out
}

/// The decision block: pending items as `(ordinal, summary)`, the reply line and the expiry.
#[derive(Clone, Debug)]
pub struct EmailDecision {
    pub items: Vec<(i64, String)>,
    pub reply_line: String,
    pub expires: String,
}

fn decision_html(decision: &EmailDecision) -> String {
    let items: String = decision
        .items
        .iter()
        .map(|(ordinal, summary)| {
            format!(
                "<li style=\"{STYLE_LI}\" value=\"{ordinal}\">{}</li>",
                escape_html(summary)
            )
        })
        .collect();
    let list = style_list();
    let reply = escape_html(&decision.reply_line);
    let expires = escape_html(&decision.expires);
    format!(
        "<tr><td style=\"padding:0 32px 28px;\"><table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" style=\"background:{SOFT};border:1px solid {LINE};border-radius:10px;\">\
         <tr><td style=\"padding:18px 20px;font:15px/1.6 {FONT};color:{INK};\">\
         <p style=\"margin:0 0 10px;font-weight:600;\">Para decidir, responde a este mismo correo con una sola línea</p>\
         <ol style=\"{list}margin-bottom:12px;\">{items}</ol>\
         <p style=\"margin:0 0 10px;padding:10px 12px;background:#ffffff;border:1px solid {LINE};border-radius:8px;font:13px/1.6 {MONO};color:{INK};\">{reply}</p>\
         <p style=\"margin:0;font-size:13px;color:{MUTED};\">Vence: {expires}. También puedes aprobar desde la app.</p>\
         </td></tr></table></td></tr>"
    )
}

/// The whole document of the mail. `preheader` is the preview text of the inbox, hidden in the
/// body; by default it comes from the markdown.
pub fn render_self_email(
    title: &str,
    markdown: &str,
    decision: Option<&EmailDecision>,
    preheader: Option<&str>,
) -> String {
    let preheader = preheader.map_or_else(
        || trimmed(&replace(&SPACES, &replace(&MARKUP, markdown, " "), " ")).to_owned(),
        str::to_owned,
    );
    let preheader = escape_html(&head(&preheader, 140).to_string_lossy());
    let title = escape_html(title);
    let content = markdown_to_email_html(markdown);
    let decision = decision.map(decision_html).unwrap_or_default();
    format!(
        "<!doctype html><html lang=\"es\"><head><meta charset=\"utf-8\"><meta name=\"viewport\" content=\"width=device-width,initial-scale=1\">\
         <meta name=\"color-scheme\" content=\"light\"><meta name=\"supported-color-schemes\" content=\"light\"><title>{title}</title></head>\
         <body style=\"margin:0;padding:0;background:#eef1f4;\">\
         <div style=\"display:none;max-height:0;overflow:hidden;opacity:0;color:transparent;\">{preheader}</div>\
         <table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" style=\"background:#eef1f4;\"><tr><td align=\"center\" style=\"padding:28px 12px;\">\
         <table role=\"presentation\" width=\"100%\" cellpadding=\"0\" cellspacing=\"0\" style=\"max-width:640px;background:#ffffff;border:1px solid {LINE};border-radius:14px;\">\
         <tr><td style=\"padding:22px 32px 0;\"><table role=\"presentation\" cellpadding=\"0\" cellspacing=\"0\"><tr>\
         <td style=\"width:28px;height:28px;background:{ACCENT};border-radius:8px;text-align:center;vertical-align:middle;font:700 15px/28px {FONT};color:#ffffff;\">Y</td>\
         <td style=\"padding-left:10px;font:600 14px {FONT};color:{MUTED};letter-spacing:0.2px;\">Agent Hub</td></tr></table></td></tr>\
         <tr><td style=\"padding:18px 32px 6px;\"><h1 style=\"margin:0;font:700 22px/1.3 {FONT};color:{INK};\">{title}</h1></td></tr>\
         <tr><td style=\"padding:12px 32px 14px;\">{content}</td></tr>\
         {decision}\
         <tr><td style=\"padding:16px 32px 22px;border-top:1px solid {LINE};font:12px/1.6 {FONT};color:{MUTED};\">\
         Agent Hub envió este correo a tu propia cuenta. Los canales de cada automatización se cambian en la app, en Automatizaciones.</td></tr>\
         </table></td></tr></table></body></html>"
    )
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;

    #[test]
    fn a_separator_row_is_told_as_its_first_pattern_told_it() {
        let form =
            regress::Regex::new(r"^\s*\|?\s*:?-{1,}:?\s*(\|\s*:?-{1,}:?\s*)*\|?\s*$").unwrap();
        let mut texts = vec![String::new()];
        for _ in 0..7 {
            texts = texts
                .iter()
                .flat_map(|text| [' ', '|', ':', '-', 'a'].map(|next| format!("{text}{next}")))
                .collect();
            for text in &texts {
                let expected = form.find(text).is_some();
                assert_eq!(matches(&TABLE_SEPARATOR, text), expected, "{text:?}");
            }
        }
    }

    #[test]
    fn a_row_of_spaces_is_read_once() {
        let from = Instant::now();
        assert!(!matches(
            &TABLE_SEPARATOR,
            &format!("{}a", " ".repeat(200_000))
        ));
        assert!(from.elapsed() < Duration::from_secs(10));
    }
}
