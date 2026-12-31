//! JavaScript semantics embedded in stored data and wire formats.
//!
//! The reference is the V8 runtime of 1.0.1: hashes, signatures and stored JSON depend on its
//! property order, number formatting, UTF-16 strings, case mappings, collation and dates.

mod date;
mod error;
mod parse;
pub mod path;
pub mod process;
mod stringify;
mod text;
mod value;
pub mod zone;

pub use date::{iso_string, normalize_timestamp, parse_date, parse_date_in};
pub use error::Error;
pub use parse::{JSON_THREAD_STACK, MAX_DEPTH, parse};
pub use stringify::{KeyOrder, canonical, format_number, pretty, stringify};
pub use text::{locale_compare, lower, sort_compare, upper, utf16_len};
pub use value::{JsString, JsValue};
