//! `main.ts`, `openStoredPdf`: a PDF of the memory in the program that the system opens them with.
//! Only what starts as a PDF is opened, and always as one, so that nothing stored is ever run.

use std::path::{Path, PathBuf};

use crate::BoxFuture;
use crate::clients::Outcome;
use crate::i18n::Texts;

const UNNAMED: &str = "documento";
/// In UTF-16 units.
const LONGEST_NAME: usize = 120;

/// A file as the core gives it.
#[derive(Clone, Debug, Default)]
pub struct File {
    pub status: u16,
    /// `Content-Disposition`.
    pub disposition: Option<String>,
    pub data: Vec<u8>,
}

pub trait Files: Send + Sync {
    /// An error means that there was no answer.
    fn file(&self, path: String) -> BoxFuture<'_, Result<File, String>>;
}

/// `None` when a `%` is not followed by two digits or what it says is not UTF-8.
fn decoded(text: &str) -> Option<String> {
    let mut bytes = Vec::with_capacity(text.len());
    let mut rest = text.as_bytes();
    while let [first, after @ ..] = rest {
        rest = after;
        if *first != b'%' {
            bytes.push(*first);
            continue;
        }
        let (digits, after) = rest.split_at_checked(2)?;
        let digit = |at: usize| char::from(digits[at]).to_digit(16);
        bytes.push(u8::try_from(digit(0)? * 16 + digit(1)?).ok()?);
        rest = after;
    }
    String::from_utf8(bytes).ok()
}

/// The names of the devices of Windows, with any extension.
fn is_device(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or_default();
    let stem = stem.to_ascii_lowercase();
    let numbered = |device: &str| {
        let number = stem.strip_prefix(device);
        number.is_some_and(|number| number.len() == 1 && number.as_bytes()[0].is_ascii_digit())
    };
    ["con", "prn", "aux", "nul"].contains(&stem.as_str()) || numbered("com") || numbered("lpt")
}

/// The name of the file without `.pdf`, as any system takes it.
fn name_of(disposition: Option<&str>) -> String {
    let given = disposition
        .and_then(|value| value.split_once("filename*=UTF-8''"))
        .map(|(_, name)| name.split(';').next().unwrap_or_default())
        .filter(|name| !name.is_empty())
        .and_then(decoded);
    let name = given.unwrap_or_else(|| UNNAMED.to_owned());
    let refused =
        |letter: char| r#"<>:"/\|?*"#.contains(letter) || letter < ' ' || letter == '\u{7f}';
    let name = name.replace(refused, "_");
    let bare = name
        .len()
        .checked_sub(4)
        .filter(|at| name.is_char_boundary(*at) && name[*at..].eq_ignore_ascii_case(".pdf"));
    let name = first(&name[..bare.unwrap_or(name.len())], LONGEST_NAME);
    let name = match name.trim_end_matches(['.', ' ']) {
        "" => UNNAMED,
        name => name,
    };
    if is_device(name) {
        return format!("_{name}");
    }
    name.to_owned()
}

/// The first `units` of UTF-16.
fn first(text: &str, units: usize) -> &str {
    let mut left = units;
    let end = text.char_indices().find(|(_, letter)| {
        let fits = letter.len_utf16() <= left;
        left -= letter.len_utf16().min(left);
        !fits
    });
    &text[..end.map_or(text.len(), |(at, _)| at)]
}

fn is_version(id: &str) -> bool {
    id.len() == 36 && id.bytes().all(|b| b.is_ascii_hexdigit() || b == b'-')
}

fn keep(folder: &Path, name: &str, data: &[u8]) -> std::io::Result<PathBuf> {
    let mut builder = std::fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(folder)?;
    let path = folder.join(format!("{name}.pdf"));
    // A version never changes, and Windows does not write over a file that somebody shows.
    let kept = std::fs::metadata(&path).is_ok_and(|kept| kept.len() == data.len() as u64);
    if !kept {
        let mut options = std::fs::OpenOptions::new();
        options.write(true).create(true).truncate(true);
        #[cfg(unix)]
        std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
        std::io::Write::write_all(&mut options.open(&path)?, data)?;
    }
    Ok(path)
}

/// Opens the version `id`, with a copy of its own under `temporary`.
pub async fn open(
    core: &dyn Files,
    id: &str,
    temporary: &Path,
    texts: &Texts,
    show: &(dyn Fn(&Path) -> Result<(), String> + Send + Sync),
) -> Outcome {
    let failed = |detail: String| Outcome { ok: false, detail };
    if !is_version(id) {
        return failed(texts.text("storedPdf.invalidId", &[]));
    }
    let file = match core.file(format!("/api/memory/files/{id}")).await {
        Ok(file) => file,
        Err(error) => return failed(error),
    };
    if !(200..300).contains(&file.status) {
        let status = file.status.to_string();
        return failed(texts.text("storedPdf.readFailed", &[("status", &status)]));
    }
    if !file.data.starts_with(b"%PDF-") {
        return failed(texts.text("storedPdf.notPdf", &[]));
    }
    let folder = temporary.join("agent-hub-files").join(id);
    let name = name_of(file.disposition.as_deref());
    let kept = tokio::task::spawn_blocking(move || keep(&folder, &name, &file.data)).await;
    let path = match kept {
        Ok(Ok(path)) => path,
        Ok(Err(error)) => return failed(error.to_string()),
        Err(error) => return failed(error.to_string()),
    };
    match show(&path) {
        Ok(()) => Outcome {
            ok: true,
            detail: path.to_string_lossy().into_owned(),
        },
        Err(error) => failed(error),
    }
}
