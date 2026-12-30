//! Line editing over a terminal in raw mode, as `readline` does for 1.0.x: the terminal neither
//! limits the length of a line nor turns Ctrl-C into a signal for the process group, so the CLI
//! behind the conversation never receives it.
//!
//! Every character takes one column; wide ones leave the cursor short while a line is edited.

/// The prompt a redrawn line starts with.
const PROMPT: &str = "> ";

/// What the keys amount to.
#[derive(Debug, PartialEq, Eq)]
pub enum Key {
    Line(String),
    Interrupt,
    /// Ctrl-D on an empty line.
    End,
    /// Ctrl-Z.
    Suspend,
}

/// What the keys produced and what to write so that the terminal shows the line.
#[derive(Debug, Default)]
pub struct Fed {
    pub keys: Vec<Key>,
    pub echo: String,
}

#[derive(Default)]
pub struct LineEditor {
    line: Vec<char>,
    cursor: usize,
    history: Vec<Vec<char>>,
    /// Entry of the history being shown; `history.len()` for the line being written.
    shown: usize,
    /// The line being written while the history is shown.
    draft: Vec<char>,
    /// Bytes of a character or of an escape sequence cut by the end of a read.
    pending: Vec<u8>,
    /// Rows between the first row of the line and the cursor.
    row: usize,
    after_return: bool,
}

/// Bytes of the UTF-8 character that starts with `first`.
fn width(first: u8) -> usize {
    match first {
        0xf0.. => 4,
        0xe0.. => 3,
        0xc0.. => 2,
        _ => 1,
    }
}

/// Bytes of the escape sequence at the start of `bytes`, `None` while it is not whole.
fn escape(bytes: &[u8]) -> Option<usize> {
    match bytes.get(1)? {
        b'[' => {
            let end = bytes
                .iter()
                .skip(2)
                .position(|byte| (0x40..=0x7e).contains(byte))?;
            Some(end + 3)
        }
        b'O' => bytes.get(2).map(|_| 3),
        _ => Some(2),
    }
}

impl LineEditor {
    /// Takes what a read gave, on a terminal of `columns`.
    pub fn feed(&mut self, bytes: &[u8], columns: usize) -> Fed {
        let columns = columns.max(1);
        let mut fed = Fed::default();
        let mut input = std::mem::take(&mut self.pending);
        input.extend_from_slice(bytes);
        let mut at = 0;
        while let Some(rest) = input.get(at..).filter(|rest| !rest.is_empty()) {
            let first = rest[0];
            let length = if first == 0x1b {
                escape(rest)
            } else {
                Some(width(first)).filter(|length| *length <= rest.len())
            };
            let Some(length) = length else {
                self.pending = rest.to_vec();
                break;
            };
            self.key(&rest[..length], columns, &mut fed);
            at += length;
        }
        fed
    }

    fn key(&mut self, key: &[u8], columns: usize, fed: &mut Fed) {
        let after_return = std::mem::replace(&mut self.after_return, key == b"\r");
        match key {
            b"\n" if after_return => {}
            b"\r" | b"\n" => self.enter(columns, fed),
            [0x03] => fed.keys.push(Key::Interrupt),
            [0x04] if self.line.is_empty() => fed.keys.push(Key::End),
            [0x04] => self.delete(columns, fed),
            [0x1a] => fed.keys.push(Key::Suspend),
            [0x7f | 0x08] => self.erase(self.cursor.saturating_sub(1), columns, fed),
            [0x15] => self.erase(0, columns, fed),
            [0x17] => self.erase(self.word_start(), columns, fed),
            [0x0b] => {
                self.line.truncate(self.cursor);
                self.draw(columns, fed);
            }
            [0x01] => self.go(0, columns, fed),
            [0x05] => self.go(self.line.len(), columns, fed),
            [0x02] => self.go(self.cursor.saturating_sub(1), columns, fed),
            [0x06] => self.go(self.cursor + 1, columns, fed),
            [0x10] => self.recall(self.shown.checked_sub(1), columns, fed),
            [0x0e] => self.recall(Some(self.shown + 1), columns, fed),
            [0x0c] => {
                fed.echo.push_str("\u{1b}[H\u{1b}[2J");
                self.row = 0;
                self.draw(columns, fed);
            }
            [0x1b, rest @ ..] => match rest {
                b"[A" | b"OA" => self.recall(self.shown.checked_sub(1), columns, fed),
                b"[B" | b"OB" => self.recall(Some(self.shown + 1), columns, fed),
                b"[C" | b"OC" => self.go(self.cursor + 1, columns, fed),
                b"[D" | b"OD" => self.go(self.cursor.saturating_sub(1), columns, fed),
                b"[H" | b"OH" | b"[1~" | b"[7~" => self.go(0, columns, fed),
                b"[F" | b"OF" | b"[4~" | b"[8~" => self.go(self.line.len(), columns, fed),
                b"[3~" => self.delete(columns, fed),
                _ => {}
            },
            [first, ..] if *first < 0x20 && *first != b'\t' => {}
            text => {
                for letter in String::from_utf8_lossy(text).chars() {
                    self.insert(letter, columns, fed);
                }
            }
        }
    }

    fn enter(&mut self, columns: usize, fed: &mut Fed) {
        self.go(self.line.len(), columns, fed);
        fed.echo.push('\n');
        let line = std::mem::take(&mut self.line);
        if !line.is_empty() && self.history.last() != Some(&line) {
            self.history.push(line.clone());
        }
        (self.cursor, self.row, self.shown) = (0, 0, self.history.len());
        fed.keys.push(Key::Line(line.into_iter().collect()));
    }

    fn insert(&mut self, letter: char, columns: usize, fed: &mut Fed) {
        self.line.insert(self.cursor, letter);
        self.cursor += 1;
        if self.cursor < self.line.len() {
            return self.draw(columns, fed);
        }
        fed.echo.push(letter);
        let end = PROMPT.len() + self.cursor;
        // At the last column the terminal waits for one more character before it wraps.
        if end.is_multiple_of(columns) {
            fed.echo.push('\n');
        }
        self.row = end / columns;
    }

    /// Removes from `from` to the cursor.
    fn erase(&mut self, from: usize, columns: usize, fed: &mut Fed) {
        if from < self.cursor {
            self.line.drain(from..self.cursor);
            self.cursor = from;
            self.draw(columns, fed);
        }
    }

    fn delete(&mut self, columns: usize, fed: &mut Fed) {
        if self.cursor < self.line.len() {
            self.line.remove(self.cursor);
            self.draw(columns, fed);
        }
    }

    fn word_start(&self) -> usize {
        let before = &self.line[..self.cursor];
        let word = before.iter().rposition(|letter| !letter.is_whitespace());
        let Some(word) = word else {
            return 0;
        };
        let space = before[..word]
            .iter()
            .rposition(|letter| letter.is_whitespace());
        space.map_or(0, |space| space + 1)
    }

    fn go(&mut self, to: usize, columns: usize, fed: &mut Fed) {
        let to = to.min(self.line.len());
        if to != self.cursor {
            self.cursor = to;
            self.draw(columns, fed);
        }
    }

    fn recall(&mut self, entry: Option<usize>, columns: usize, fed: &mut Fed) {
        let Some(entry) = entry.filter(|entry| *entry <= self.history.len()) else {
            return;
        };
        if self.shown == self.history.len() {
            self.draft = self.line.clone();
        }
        self.shown = entry;
        self.line = self.history.get(entry).unwrap_or(&self.draft).clone();
        self.cursor = self.line.len();
        self.draw(columns, fed);
    }

    /// Writes the prompt and the line again over the rows they took.
    fn draw(&mut self, columns: usize, fed: &mut Fed) {
        if self.row > 0 {
            fed.echo.push_str(&format!("\u{1b}[{}A", self.row));
        }
        fed.echo.push_str("\r\u{1b}[J");
        fed.echo.push_str(PROMPT);
        fed.echo.extend(&self.line);
        let end = PROMPT.len() + self.line.len();
        if end.is_multiple_of(columns) {
            fed.echo.push('\n');
        }
        let target = PROMPT.len() + self.cursor;
        let up = end / columns - target / columns;
        if up > 0 {
            fed.echo.push_str(&format!("\u{1b}[{up}A"));
        }
        fed.echo.push('\r');
        if !target.is_multiple_of(columns) {
            fed.echo.push_str(&format!("\u{1b}[{}C", target % columns));
        }
        self.row = target / columns;
    }
}
