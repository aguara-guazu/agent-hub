//! The visible screen of a native interface, kept from what it writes.

use std::time::Duration;

use alacritty_terminal::Term;
use alacritty_terminal::event::VoidListener;
use alacritty_terminal::grid::Dimensions;
use alacritty_terminal::index::{Column, Line};
use alacritty_terminal::term::Config;
use alacritty_terminal::term::cell::{Cell, Flags};
use alacritty_terminal::vte::ansi::{Processor, Timeout};

use super::detect::without_virtual_text;

/// Synchronized updates apply as they arrive: the screen is only read, never painted.
#[derive(Default)]
struct Immediately;

impl Timeout for Immediately {
    fn set_timeout(&mut self, _: Duration) {}

    fn clear_timeout(&mut self) {}

    fn pending_timeout(&self) -> bool {
        false
    }
}

#[derive(Clone, Copy)]
struct Size {
    cols: usize,
    rows: usize,
}

impl Dimensions for Size {
    fn total_lines(&self) -> usize {
        self.rows
    }

    fn screen_lines(&self) -> usize {
        self.rows
    }

    fn columns(&self) -> usize {
        self.cols
    }
}

pub struct Screen {
    term: Term<VoidListener>,
    parser: Processor<Immediately>,
}

impl Screen {
    pub fn new(cols: u16, rows: u16) -> Self {
        let config = Config {
            scrolling_history: 0,
            ..Config::default()
        };
        let size = Size {
            cols: cols.into(),
            rows: rows.into(),
        };
        Self {
            term: Term::new(config, &size, VoidListener),
            parser: Processor::new(),
        }
    }

    pub fn write(&mut self, bytes: &[u8]) {
        self.parser.advance(&mut self.term, bytes);
    }

    pub fn resize(&mut self, cols: u16, rows: u16) {
        self.term.resize(Size {
            cols: cols.into(),
            rows: rows.into(),
        });
    }

    /// Column and row of the cursor; the column passes the last one while a wrap is pending.
    pub fn cursor(&self) -> (usize, usize) {
        let cursor = &self.term.grid().cursor;
        let row = usize::try_from(cursor.point.line.0).unwrap_or_default();
        (
            cursor.point.column.0 + usize::from(cursor.input_needs_wrap),
            row,
        )
    }

    /// The text of a row without its trailing blanks; `undimmed` blanks the dim cells, which is
    /// how placeholders and suggestions are drawn.
    pub fn row(&self, row: usize, undimmed: bool) -> String {
        let grid = self.term.grid();
        let mut text = String::new();
        let Ok(line) = i32::try_from(row) else {
            return text;
        };
        if row >= grid.screen_lines() {
            return text;
        }
        for column in 0..grid.columns() {
            let cell: &Cell = &grid[Line(line)][Column(column)];
            if cell
                .flags
                .intersects(Flags::WIDE_CHAR_SPACER | Flags::LEADING_WIDE_CHAR_SPACER)
            {
                continue;
            }
            if undimmed && cell.flags.contains(Flags::DIM) {
                text.push(' ');
                continue;
            }
            text.push(if cell.c == '\t' { ' ' } else { cell.c });
            text.extend(cell.zerowidth().into_iter().flatten());
        }
        text.truncate(text.trim_end().len());
        text
    }

    /// The rows as the detection reads them. In Claude Code the cursor row drops what the client
    /// draws there by itself.
    pub fn lines(&self, kind: &str, typed: bool) -> Vec<String> {
        let (cursor_x, cursor_y) = self.cursor();
        (0..self.term.grid().screen_lines())
            .map(|row| {
                if kind == "claude_code" && row == cursor_y {
                    without_virtual_text(&self.row(row, true), cursor_x, typed)
                } else {
                    self.row(row, false)
                }
            })
            .collect()
    }
}
