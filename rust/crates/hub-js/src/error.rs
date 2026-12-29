use std::fmt;

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Error {
    /// `JSON.parse` rejection, with the byte offset where parsing stopped.
    Syntax { offset: usize },
    /// Nesting beyond [`crate::MAX_DEPTH`].
    Depth,
    /// `new Date(value)` produced an invalid date; carries `String(value)`.
    InvalidDate(String),
}

impl Error {
    pub fn code(&self) -> &'static str {
        match self {
            Self::Syntax { .. } => "invalid_json",
            Self::Depth => "json_too_deep",
            Self::InvalidDate(_) => "invalid_date",
        }
    }

    pub fn status(&self) -> u16 {
        500
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Syntax { offset } => write!(f, "Unexpected token in JSON at position {offset}"),
            Self::Depth => f.write_str("Maximum call stack size exceeded"),
            Self::InvalidDate(value) => write!(f, "Fecha inválida: {value}"),
        }
    }
}

impl std::error::Error for Error {}
