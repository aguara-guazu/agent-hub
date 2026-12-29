use crate::{Error, JsString, JsValue};
use std::collections::HashMap;

/// Deepest accepted nesting; bounds the recursion of parsing, serialization and drop.
pub const MAX_DEPTH: usize = 1000;

/// Stack size for any thread that handles outside JSON. Parsing, converting, validating,
/// writing and dropping a value all recurse once per level, up to [`MAX_DEPTH`].
pub const JSON_THREAD_STACK: usize = 8 * 1024 * 1024;

/// `JSON.parse` over text already decoded as Node decodes it.
pub fn parse(text: &str) -> Result<JsValue, Error> {
    let mut parser = Parser {
        bytes: text.as_bytes(),
        text,
        at: 0,
    };
    let value = parser.value(0)?;
    parser.space();
    if parser.at == parser.bytes.len() {
        Ok(value)
    } else {
        Err(parser.fail())
    }
}

struct Parser<'a> {
    bytes: &'a [u8],
    text: &'a str,
    at: usize,
}

impl Parser<'_> {
    fn fail(&self) -> Error {
        Error::Syntax { offset: self.at }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.at).copied()
    }

    fn space(&mut self) {
        while matches!(self.peek(), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.at += 1;
        }
    }

    fn eat(&mut self, byte: u8) -> bool {
        self.space();
        let found = self.peek() == Some(byte);
        if found {
            self.at += 1;
        }
        found
    }

    fn value(&mut self, depth: usize) -> Result<JsValue, Error> {
        self.space();
        match self.peek() {
            Some(b'"') => self.string().map(JsValue::String),
            Some(b'[' | b'{') if depth >= MAX_DEPTH => Err(Error::Depth),
            Some(b'[') => self.array(depth + 1),
            Some(b'{') => self.object(depth + 1),
            Some(b'-' | b'0'..=b'9') => self.number(),
            Some(b'n') => self.literal("null", JsValue::Null),
            Some(b't') => self.literal("true", JsValue::Bool(true)),
            Some(b'f') => self.literal("false", JsValue::Bool(false)),
            _ => Err(self.fail()),
        }
    }

    fn literal(&mut self, word: &str, value: JsValue) -> Result<JsValue, Error> {
        if self.bytes[self.at..].starts_with(word.as_bytes()) {
            self.at += word.len();
            Ok(value)
        } else {
            Err(self.fail())
        }
    }

    fn digits(&mut self) -> Result<(), Error> {
        let start = self.at;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.at += 1;
        }
        if self.at == start {
            Err(self.fail())
        } else {
            Ok(())
        }
    }

    fn number(&mut self) -> Result<JsValue, Error> {
        let start = self.at;
        if self.peek() == Some(b'-') {
            self.at += 1;
        }
        if self.peek() == Some(b'0') {
            self.at += 1;
        } else {
            self.digits()?;
        }
        if self.peek() == Some(b'.') {
            self.at += 1;
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.at += 1;
            if matches!(self.peek(), Some(b'+' | b'-')) {
                self.at += 1;
            }
            self.digits()?;
        }
        self.text[start..self.at]
            .parse()
            .map(JsValue::Number)
            .map_err(|_| self.fail())
    }

    fn unit(&mut self) -> Result<u16, Error> {
        let digits = self
            .bytes
            .get(self.at..self.at + 4)
            .filter(|part| part.iter().all(u8::is_ascii_hexdigit))
            .ok_or_else(|| self.fail())?;
        let unit = digits.iter().fold(0u16, |acc, &b| {
            let digit = match b {
                b'0'..=b'9' => b - b'0',
                b'a'..=b'f' => b - b'a' + 10,
                _ => b - b'A' + 10,
            };
            (acc << 4) | u16::from(digit)
        });
        self.at += 4;
        Ok(unit)
    }

    fn string(&mut self) -> Result<JsString, Error> {
        self.at += 1;
        let mut units = Vec::new();
        loop {
            let start = self.at;
            while self
                .peek()
                .is_some_and(|b| b != b'"' && b != b'\\' && b >= 0x20)
            {
                self.at += 1;
            }
            units.extend(self.text[start..self.at].encode_utf16());
            match self.peek() {
                Some(b'"') => {
                    self.at += 1;
                    return Ok(JsString::from_units(units));
                }
                Some(b'\\') => {
                    self.at += 1;
                    let escape = self.peek().ok_or_else(|| self.fail())?;
                    self.at += 1;
                    units.push(match escape {
                        b'"' | b'\\' | b'/' => u16::from(escape),
                        b'b' => 0x08,
                        b'f' => 0x0c,
                        b'n' => 0x0a,
                        b'r' => 0x0d,
                        b't' => 0x09,
                        b'u' => self.unit()?,
                        _ => return Err(self.fail()),
                    });
                }
                _ => return Err(self.fail()),
            }
        }
    }

    fn array(&mut self, depth: usize) -> Result<JsValue, Error> {
        self.at += 1;
        let mut items = Vec::new();
        if self.eat(b']') {
            return Ok(JsValue::Array(items));
        }
        loop {
            items.push(self.value(depth)?);
            if self.eat(b']') {
                return Ok(JsValue::Array(items));
            }
            if !self.eat(b',') {
                return Err(self.fail());
            }
        }
    }

    fn object(&mut self, depth: usize) -> Result<JsValue, Error> {
        self.at += 1;
        let mut entries: Vec<(JsString, JsValue)> = Vec::new();
        let mut positions: HashMap<JsString, usize> = HashMap::new();
        if self.eat(b'}') {
            return Ok(JsValue::Object(entries));
        }
        loop {
            self.space();
            if self.peek() != Some(b'"') {
                return Err(self.fail());
            }
            let key = self.string()?;
            if !self.eat(b':') {
                return Err(self.fail());
            }
            let value = self.value(depth)?;
            // A repeated key keeps its first position and takes the last value.
            match positions.get(&key) {
                Some(&index) => entries[index].1 = value,
                None => {
                    positions.insert(key.clone(), entries.len());
                    entries.push((key, value));
                }
            }
            if self.eat(b'}') {
                return Ok(JsValue::Object(entries));
            }
            if !self.eat(b',') {
                return Err(self.fail());
            }
        }
    }
}
