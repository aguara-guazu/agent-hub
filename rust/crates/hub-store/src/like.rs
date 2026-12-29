//! `LIKE` over lowercased text with a single retry position.

use crate::{Error, Result};

enum Token {
    Literal(char),
    Any,
    One,
}

pub(crate) struct Like {
    tokens: Vec<Token>,
    /// Literal of a plain substring, prefix or suffix pattern, with its open ends.
    literal: Option<(bool, String, bool)>,
}

impl Like {
    pub(crate) fn new(pattern: &str) -> Result<Self> {
        let lowered = hub_js::lower(pattern);
        let mut chars = lowered.chars();
        let mut tokens = Vec::new();
        while let Some(next) = chars.next() {
            match next {
                '\\' => tokens.push(Token::Literal(chars.next().ok_or_else(|| {
                    Error::rejected("El patrón LIKE no puede terminar con un escape")
                })?)),
                '%' if matches!(tokens.last(), Some(Token::Any)) => {}
                '%' => tokens.push(Token::Any),
                '_' => tokens.push(Token::One),
                other => tokens.push(Token::Literal(other)),
            }
        }
        let head = matches!(tokens.first(), Some(Token::Any));
        let tail = tokens.len() > usize::from(head) && matches!(tokens.last(), Some(Token::Any));
        let literal = tokens[usize::from(head)..tokens.len() - usize::from(tail)]
            .iter()
            .map(|token| match token {
                Token::Literal(c) => Some(*c),
                _ => None,
            })
            .collect::<Option<String>>()
            .map(|text| (head, text, tail));
        Ok(Self { tokens, literal })
    }

    pub(crate) fn matches(&self, value: &str) -> bool {
        let lowered = hub_js::lower(value);
        if let Some((head, literal, tail)) = &self.literal {
            return match (head, tail) {
                (true, true) => lowered.contains(literal),
                (true, false) => lowered.ends_with(literal),
                (false, true) => lowered.starts_with(literal),
                (false, false) => lowered == *literal,
            };
        }
        let text: Vec<char> = lowered.chars().collect();
        let (mut at, mut token, mut star, mut retry) = (0, 0, None, 0);
        while at < text.len() {
            match self.tokens.get(token) {
                Some(Token::One) => {
                    at += 1;
                    token += 1;
                }
                Some(Token::Literal(c)) if *c == text[at] => {
                    at += 1;
                    token += 1;
                }
                Some(Token::Any) => {
                    star = Some(token);
                    token += 1;
                    retry = at;
                }
                _ => match star {
                    Some(position) => {
                        token = position + 1;
                        retry += 1;
                        at = retry;
                    }
                    None => return false,
                },
            }
        }
        while matches!(self.tokens.get(token), Some(Token::Any)) {
            token += 1;
        }
        token == self.tokens.len()
    }
}
