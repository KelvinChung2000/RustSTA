// SPDX-License-Identifier: Apache-2.0
// SPDX-FileCopyrightText: 2026 RustSTA contributors

//! Bounded streaming readers shared by the power input formats.

use std::io::BufRead;

use super::PowerError;

pub(super) struct Lines<R> {
    reader: R,
    line: Vec<u8>,
    bytes_left: u64,
    max_line: usize,
}

impl<R: BufRead> Lines<R> {
    pub fn new(reader: R, bytes_left: u64, max_line: usize) -> Self {
        Self {
            reader,
            line: Vec::new(),
            bytes_left,
            max_line,
        }
    }

    pub fn next(&mut self) -> Result<Option<&str>, PowerError> {
        self.line.clear();
        loop {
            let buffer = self.reader.fill_buf()?;
            if buffer.is_empty() {
                break;
            }
            let newline = buffer.iter().position(|&b| b == b'\n');
            let count = newline.map_or(buffer.len(), |index| index + 1);
            if count > self.max_line.saturating_sub(self.line.len()) {
                return Err(PowerError::Limit("VCD line length"));
            }
            self.bytes_left = self
                .bytes_left
                .checked_sub(count as u64)
                .ok_or(PowerError::Limit("VCD file size"))?;
            self.line.extend_from_slice(&buffer[..count]);
            self.reader.consume(count);
            if newline.is_some() {
                break;
            }
        }
        if self.line.is_empty() {
            Ok(None)
        } else {
            let line = std::str::from_utf8(&self.line)
                .map_err(|_| PowerError::input("invalid UTF-8 in VCD"))?;
            Ok(Some(line))
        }
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(super) enum Token {
    Text(String),
    Punct(u8),
}

pub(super) struct Lexer<R> {
    reader: R,
    bytes_left: u64,
    max_token: usize,
    punctuation: &'static [u8],
    format: &'static str,
}

impl<R: BufRead> Lexer<R> {
    pub fn new(
        reader: R,
        bytes_left: u64,
        max_token: usize,
        punctuation: &'static [u8],
        format: &'static str,
    ) -> Self {
        Self {
            reader,
            bytes_left,
            max_token,
            punctuation,
            format,
        }
    }

    fn peek(&mut self) -> Result<Option<u8>, PowerError> {
        Ok(self.reader.fill_buf()?.first().copied())
    }

    fn pop(&mut self) -> Result<Option<u8>, PowerError> {
        let byte = self.peek()?;
        if byte.is_some() {
            self.bytes_left = self
                .bytes_left
                .checked_sub(1)
                .ok_or(PowerError::Limit(self.format))?;
            self.reader.consume(1);
        }
        Ok(byte)
    }

    fn push(&self, bytes: &mut Vec<u8>, byte: u8) -> Result<(), PowerError> {
        if bytes.len() == self.max_token {
            return Err(PowerError::Limit("Liberty or SAIF token length"));
        }
        bytes.push(byte);
        Ok(())
    }

    fn quoted(&mut self) -> Result<Token, PowerError> {
        let mut bytes = Vec::new();
        loop {
            match self.pop()? {
                Some(b'"') => break,
                Some(b'\\') => match self.pop()? {
                    Some(b'\n') => {}
                    Some(b'\r') if self.peek()? == Some(b'\n') => {
                        self.pop()?;
                    }
                    Some(byte) => {
                        if !matches!(byte, b'"' | b'\\') {
                            self.push(&mut bytes, b'\\')?;
                        }
                        self.push(&mut bytes, byte)?;
                    }
                    None => return Err(self.error("unterminated quoted string")),
                },
                Some(byte) => self.push(&mut bytes, byte)?,
                None => return Err(self.error("unterminated quoted string")),
            }
        }
        self.text(bytes)
    }

    fn text(&self, bytes: Vec<u8>) -> Result<Token, PowerError> {
        String::from_utf8(bytes)
            .map(Token::Text)
            .map_err(|_| self.error("invalid UTF-8"))
    }

    pub fn next(&mut self) -> Result<Option<Token>, PowerError> {
        let first = loop {
            match self.pop()? {
                Some(byte) if byte.is_ascii_whitespace() => {}
                Some(b'\\') if self.peek()?.is_some_and(|b| matches!(b, b'\n' | b'\r')) => {
                    self.pop()?;
                }
                Some(b'/') if self.peek()? == Some(b'/') => {
                    while self.pop()?.is_some_and(|byte| byte != b'\n') {}
                }
                Some(b'/') if self.peek()? == Some(b'*') => {
                    self.pop()?;
                    loop {
                        match self.pop()? {
                            Some(b'*') if self.peek()? == Some(b'/') => {
                                self.pop()?;
                                break;
                            }
                            Some(_) => {}
                            None => return Err(self.error("unterminated block comment")),
                        }
                    }
                }
                Some(byte) => break byte,
                None => return Ok(None),
            }
        };
        if first == b'"' {
            return self.quoted().map(Some);
        }
        if self.punctuation.contains(&first) {
            return Ok(Some(Token::Punct(first)));
        }
        let mut bytes = Vec::new();
        self.push(&mut bytes, first)?;
        while let Some(byte) = self.peek()? {
            if byte.is_ascii_whitespace() || self.punctuation.contains(&byte) {
                break;
            }
            self.pop()?;
            self.push(&mut bytes, byte)?;
        }
        self.text(bytes).map(Some)
    }

    pub fn token(&mut self) -> Result<Token, PowerError> {
        self.next()?
            .ok_or_else(|| self.error("unexpected end of file"))
    }

    pub fn word(&mut self) -> Result<String, PowerError> {
        match self.token()? {
            Token::Text(word) => Ok(word),
            Token::Punct(_) => Err(self.error("expected a name or value")),
        }
    }

    pub fn expect(&mut self, byte: u8) -> Result<(), PowerError> {
        if self.token()? == Token::Punct(byte) {
            Ok(())
        } else {
            Err(self.error(format!("expected '{}'", char::from(byte))))
        }
    }

    pub fn skip_group(&mut self, open: u8, close: u8, max_depth: usize) -> Result<(), PowerError> {
        let mut depth = 1;
        loop {
            if depth > max_depth {
                return Err(PowerError::Limit("Liberty or SAIF group depth"));
            }
            match self.token()? {
                Token::Punct(byte) if byte == open => depth += 1,
                Token::Punct(byte) if byte == close => {
                    depth -= 1;
                    if depth == 0 {
                        return Ok(());
                    }
                }
                _ => {}
            }
        }
    }

    pub fn error(&self, message: impl std::fmt::Display) -> PowerError {
        PowerError::input(format!("{}: {message}", self.format))
    }
}

/// Seconds per integral timestamp tick. Accepts both split and attached time units.
pub(super) fn time_scale(words: &[impl AsRef<str>]) -> Result<f64, PowerError> {
    let bad = || PowerError::input("invalid waveform timescale");
    let (magnitude, unit) = match words {
        [one] => {
            let text = one.as_ref();
            let split = text
                .find(|c: char| c.is_ascii_alphabetic())
                .ok_or_else(bad)?;
            text.split_at(split)
        }
        [magnitude, unit] => (magnitude.as_ref(), unit.as_ref()),
        _ => return Err(bad()),
    };
    let magnitude = magnitude.parse::<u64>().map_err(|_| bad())?;
    let scale = match unit.to_ascii_lowercase().as_str() {
        "s" => 1.0,
        "ms" => 1e-3,
        "us" => 1e-6,
        "ns" => 1e-9,
        "ps" => 1e-12,
        "fs" => 1e-15,
        _ => return Err(bad()),
    };
    if magnitude == 0 {
        return Err(bad());
    }
    Ok(magnitude as f64 * scale)
}

/// Normalizes an escaped identifier or scope to the revision's spelling.
pub(super) fn signal_name(name: &str) -> &str {
    name.strip_prefix('\\').unwrap_or(name)
}

/// Offsets of hierarchy separators outside a canonical name's escaped segments.
pub(super) fn hierarchy_separators(name: &str) -> impl Iterator<Item = usize> {
    let mut escaped = false;
    name.bytes().enumerate().filter_map(move |(offset, byte)| {
        let separator = !escaped && byte == b'/';
        escaped = !escaped && byte == b'\\';
        separator.then_some(offset)
    })
}
