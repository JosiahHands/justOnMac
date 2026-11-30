//! Reads VDF, the text format Steam uses for its library and game files.
//!
//! Supports only what Steam writes in those files: quoted keys, each followed
//! by a quoted value or a `{ ... }` block.

use std::iter::Peekable;
use std::str::Chars;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Value {
    Text(String),
    Block(Block),
}

/// Keys and values in file order.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Block(Vec<(String, Value)>);

impl Block {
    pub fn text(&self, key: &str) -> Option<&str> {
        match self.get(key)? {
            Value::Text(text) => Some(text),
            Value::Block(_) => None,
        }
    }

    pub fn block(&self, key: &str) -> Option<&Block> {
        match self.get(key)? {
            Value::Block(block) => Some(block),
            Value::Text(_) => None,
        }
    }

    /// The blocks directly inside this one.
    pub fn blocks(&self) -> impl Iterator<Item = &Block> {
        self.0.iter().filter_map(|(_, value)| match value {
            Value::Block(block) => Some(block),
            Value::Text(_) => None,
        })
    }

    /// Ignores case, because Steam is not consistent about it.
    fn get(&self, key: &str) -> Option<&Value> {
        self.0
            .iter()
            .find(|(name, _)| name.eq_ignore_ascii_case(key))
            .map(|(_, value)| value)
    }
}

/// Parses a whole file. The error says what is wrong with it.
pub fn parse(input: &str) -> Result<Block, String> {
    parse_block(&mut input.chars().peekable(), false)
}

fn parse_block(chars: &mut Peekable<Chars>, nested: bool) -> Result<Block, String> {
    let mut entries = Vec::new();
    loop {
        let key = match next_char(chars) {
            Some('"') => parse_text(chars)?,
            Some('}') if nested => return Ok(Block(entries)),
            None if !nested => return Ok(Block(entries)),
            None => return Err("the file ends too early".into()),
            Some(other) => return Err(format!("unexpected character {other:?}")),
        };
        let value = match next_char(chars) {
            Some('"') => Value::Text(parse_text(chars)?),
            Some('{') => Value::Block(parse_block(chars, true)?),
            _ => return Err(format!("{key:?} has no value")),
        };
        entries.push((key, value));
    }
}

/// Reads the rest of a quoted string, after its opening quote.
fn parse_text(chars: &mut Peekable<Chars>) -> Result<String, String> {
    let mut text = String::new();
    while let Some(c) = chars.next() {
        match c {
            '"' => return Ok(text),
            '\\' => match chars.next() {
                Some('n') => text.push('\n'),
                Some('t') => text.push('\t'),
                Some(escaped @ ('"' | '\\')) => text.push(escaped),
                Some(other) => text.extend(['\\', other]),
                None => break,
            },
            _ => text.push(c),
        }
    }
    Err("a quoted value is not closed".into())
}

fn next_char(chars: &mut Peekable<Chars>) -> Option<char> {
    while chars.next_if(|c| c.is_whitespace()).is_some() {}
    chars.next()
}
