//! Statement parameters and result rows with the typing rules of 1.0.1.

use crate::{Error, Result};
use hub_js::JsValue;
use std::sync::Arc;

#[derive(Debug, Clone, PartialEq)]
pub enum Param {
    Null,
    Bool(bool),
    /// A JavaScript `bigint`.
    Integer(i64),
    /// A JavaScript number, bound as `REAL`.
    Number(f64),
    Text(String),
    Blob(Vec<u8>),
    /// Stored as its `JSON.stringify` form.
    Json(JsValue),
    /// Query vector of `vec_distance`, bound once per statement.
    Vector(Vec<f32>),
}

impl From<bool> for Param {
    fn from(value: bool) -> Self {
        Self::Bool(value)
    }
}

impl From<i32> for Param {
    fn from(value: i32) -> Self {
        Self::Number(f64::from(value))
    }
}

impl From<f64> for Param {
    fn from(value: f64) -> Self {
        Self::Number(value)
    }
}

impl From<&str> for Param {
    fn from(value: &str) -> Self {
        Self::Text(value.to_owned())
    }
}

impl From<String> for Param {
    fn from(value: String) -> Self {
        Self::Text(value)
    }
}

impl From<Vec<u8>> for Param {
    fn from(value: Vec<u8>) -> Self {
        Self::Blob(value)
    }
}

impl<T: Into<Param>> From<Option<T>> for Param {
    fn from(value: Option<T>) -> Self {
        value.map_or(Self::Null, Into::into)
    }
}

#[derive(Debug, Clone, PartialEq)]
pub enum Cell {
    Null,
    Number(f64),
    Text(String),
    Blob(Vec<u8>),
    Bool(bool),
    Json(JsValue),
    /// A JSON column nested beyond [`hub_js::MAX_DEPTH`]; only its own reading fails.
    Unreadable(hub_js::Error),
}

/// A result row. A column declared `JSON` or `BOOLEAN`, or aliased `name:json` or `name:bool`,
/// is converted; the `rid` rowid alias is never returned.
#[derive(Debug, Clone)]
pub struct Row {
    pub(crate) names: Arc<[String]>,
    pub(crate) cells: Vec<Cell>,
}

impl Row {
    pub fn names(&self) -> &[String] {
        &self.names
    }

    pub fn cells(&self) -> &[Cell] {
        &self.cells
    }

    pub fn get(&self, name: &str) -> Option<&Cell> {
        let at = self.names.iter().position(|n| n == name)?;
        self.cells.get(at)
    }

    pub fn text(&self, name: &str) -> Option<&str> {
        match self.get(name)? {
            Cell::Text(text) => Some(text),
            _ => None,
        }
    }

    pub fn number(&self, name: &str) -> Option<f64> {
        match self.get(name)? {
            Cell::Number(x) => Some(*x),
            _ => None,
        }
    }

    pub fn flag(&self, name: &str) -> Option<bool> {
        match self.get(name)? {
            Cell::Bool(b) => Some(*b),
            _ => None,
        }
    }

    pub fn blob(&self, name: &str) -> Option<&[u8]> {
        match self.get(name)? {
            Cell::Blob(bytes) => Some(bytes),
            _ => None,
        }
    }

    pub fn json(&self, name: &str) -> Result<Option<&JsValue>> {
        match self.get(name) {
            Some(Cell::Json(value)) => Ok(Some(value)),
            Some(Cell::Unreadable(error)) => Err(Error::Js(error.clone())),
            _ => Ok(None),
        }
    }
}
