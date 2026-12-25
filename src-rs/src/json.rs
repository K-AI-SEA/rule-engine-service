//! The counterpart of .NET's `JsonDocument`: a flat index over the caller's own bytes. Nothing is deserialised into
//! models or a node tree; strings and numbers are read in place, and only when something asks for them.
//! The writers reproduce `System.Text.Json` byte for byte, because stored ETags are hashes of those bytes.

use std::borrow::Cow;
use std::fmt::Write as _;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Object,
    Array,
    String,
    Number,
    True,
    False,
    Null,
}

#[derive(Debug, Clone, Copy)]
struct Node {
    kind: Kind,
    /// A string holding a backslash: its text has to be decoded before use.
    escaped: bool,
    start: u32,
    end: u32,
    /// Index of the node after this one and everything inside it.
    next: u32,
}

/// The index of one parsed text. Object members are stored as key node, value node, key node, …
#[derive(Debug, Default, Clone)]
pub struct Index {
    nodes: Vec<Node>,
}

#[derive(Debug, Clone, Copy)]
pub struct Elem<'a> {
    text: &'a str,
    nodes: &'a [Node],
    at: usize,
}

const MAX_DEPTH: usize = 64;

struct Parser<'a> {
    bytes: &'a [u8],
    pos: usize,
    nodes: Vec<Node>,
}

/// Parses one JSON value, refusing what `System.Text.Json` refuses by default: comments, trailing commas, depth over 64.
pub fn parse(text: &str) -> Option<Index> {
    if text.len() >= u32::MAX as usize {
        return None;
    }
    let mut p = Parser { bytes: text.as_bytes(), pos: 0, nodes: Vec::with_capacity(text.len() / 12 + 4) };
    p.space();
    p.value(0)?;
    p.space();
    (p.pos == p.bytes.len()).then_some(Index { nodes: p.nodes })
}

impl Parser<'_> {
    fn space(&mut self) {
        while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
            self.pos += 1;
        }
    }

    fn peek(&self) -> Option<u8> {
        self.bytes.get(self.pos).copied()
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.peek() == Some(byte);
        self.pos += found as usize;
        found
    }

    fn push(&mut self, kind: Kind, start: usize) -> usize {
        self.nodes.push(Node { kind, escaped: false, start: start as u32, end: 0, next: 0 });
        self.nodes.len() - 1
    }

    fn close(&mut self, at: usize) {
        let next = self.nodes.len() as u32;
        let node = &mut self.nodes[at];
        node.end = self.pos as u32;
        node.next = next;
    }

    fn value(&mut self, depth: usize) -> Option<()> {
        let start = self.pos;
        match self.peek()? {
            b'{' => self.container(Kind::Object, b'}', depth),
            b'[' => self.container(Kind::Array, b']', depth),
            b'"' => self.string(),
            b't' => self.literal(b"true", Kind::True),
            b'f' => self.literal(b"false", Kind::False),
            b'n' => self.literal(b"null", Kind::Null),
            b'-' | b'0'..=b'9' => {
                self.number()?;
                let at = self.push(Kind::Number, start);
                self.close(at);
                Some(())
            }
            _ => None,
        }
    }

    fn container(&mut self, kind: Kind, closing: u8, depth: usize) -> Option<()> {
        if depth >= MAX_DEPTH {
            return None;
        }
        let at = self.push(kind, self.pos);
        self.pos += 1;
        self.space();
        if !self.eat(closing) {
            loop {
                if kind == Kind::Object {
                    if self.peek()? != b'"' {
                        return None;
                    }
                    self.string()?;
                    self.space();
                    if !self.eat(b':') {
                        return None;
                    }
                    self.space();
                }
                self.value(depth + 1)?;
                self.space();
                if self.eat(closing) {
                    break;
                }
                if !self.eat(b',') {
                    return None;
                }
                self.space();
            }
        }
        self.close(at);
        Some(())
    }

    fn string(&mut self) -> Option<()> {
        let at = self.push(Kind::String, self.pos);
        self.pos += 1;
        loop {
            match self.peek()? {
                b'"' => break,
                b'\\' => {
                    self.nodes[at].escaped = true;
                    self.pos += 1;
                    match self.peek()? {
                        b'"' | b'\\' | b'/' | b'b' | b'f' | b'n' | b'r' | b't' => {}
                        b'u' => {
                            let hex = self.bytes.get(self.pos + 1..self.pos + 5)?;
                            if !hex.iter().all(u8::is_ascii_hexdigit) {
                                return None;
                            }
                            self.pos += 4;
                        }
                        _ => return None,
                    }
                }
                0..=0x1f => return None,
                _ => {}
            }
            self.pos += 1;
        }
        self.pos += 1;
        self.close(at);
        Some(())
    }

    fn literal(&mut self, word: &[u8], kind: Kind) -> Option<()> {
        let at = self.push(kind, self.pos);
        if !self.bytes[self.pos..].starts_with(word) {
            return None;
        }
        self.pos += word.len();
        self.close(at);
        Some(())
    }

    fn digits(&mut self) -> Option<()> {
        let start = self.pos;
        while matches!(self.peek(), Some(b'0'..=b'9')) {
            self.pos += 1;
        }
        (self.pos > start).then_some(())
    }

    fn number(&mut self) -> Option<()> {
        self.eat(b'-');
        if !self.eat(b'0') {
            self.digits()?;
        }
        if self.eat(b'.') {
            self.digits()?;
        }
        if matches!(self.peek(), Some(b'e' | b'E')) {
            self.pos += 1;
            if !self.eat(b'+') {
                self.eat(b'-');
            }
            self.digits()?;
        }
        Some(())
    }
}

impl Index {
    /// The root, read against the text this index was parsed from.
    pub fn root<'a>(&'a self, text: &'a str) -> Elem<'a> {
        Elem { text, nodes: &self.nodes, at: 0 }
    }
}

/// A parsed text that owns itself, for what outlives the request: stored documents and compiled fragments.
#[derive(Debug, Clone)]
pub struct Doc {
    text: Box<str>,
    index: Index,
}

impl Doc {
    pub fn parse(text: impl Into<Box<str>>) -> Option<Doc> {
        let text = text.into();
        let index = parse(&text)?;
        Some(Doc { text, index })
    }

    pub fn root(&self) -> Elem<'_> {
        self.index.root(&self.text)
    }

    pub fn text(&self) -> &str {
        &self.text
    }
}

impl<'a> Elem<'a> {
    fn node(self) -> Node {
        self.nodes[self.at]
    }

    fn at(self, at: usize) -> Elem<'a> {
        Elem { at, ..self }
    }

    pub fn kind(self) -> Kind {
        self.node().kind
    }

    /// The value exactly as it was written.
    pub fn raw(self) -> &'a str {
        let node = self.node();
        &self.text[node.start as usize..node.end as usize]
    }

    /// The decoded text of a string; borrowed unless it holds an escape.
    pub fn str(self) -> Option<Cow<'a, str>> {
        let node = self.node();
        if node.kind != Kind::String {
            return None;
        }
        let inner = &self.text[node.start as usize + 1..node.end as usize - 1];
        Some(if node.escaped { Cow::Owned(unescape(inner)) } else { Cow::Borrowed(inner) })
    }

    /// Object members in document order, duplicates included. Empty for anything else.
    pub fn members(self) -> Members<'a> {
        let end = if self.kind() == Kind::Object { self.node().next as usize } else { 0 };
        Members { of: self, at: self.at + 1, end }
    }

    /// Array elements. Empty for anything else.
    pub fn elements(self) -> Elements<'a> {
        let end = if self.kind() == Kind::Array { self.node().next as usize } else { 0 };
        Elements { of: self, at: self.at + 1, end }
    }

    /// Case-sensitive lookup; the last of duplicate names wins, as `TryGetProperty` does.
    pub fn get(self, name: &str) -> Option<Elem<'a>> {
        self.members().filter(|(key, _)| key.str().is_some_and(|k| k == name)).last().map(|(_, v)| v)
    }
}

pub struct Members<'a> {
    of: Elem<'a>,
    at: usize,
    end: usize,
}

impl<'a> Iterator for Members<'a> {
    type Item = (Elem<'a>, Elem<'a>);

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.end {
            return None;
        }
        let key = self.of.at(self.at);
        let value = self.of.at(self.at + 1);
        self.at = value.node().next as usize;
        Some((key, value))
    }
}

pub struct Elements<'a> {
    of: Elem<'a>,
    at: usize,
    end: usize,
}

impl<'a> Iterator for Elements<'a> {
    type Item = Elem<'a>;

    fn next(&mut self) -> Option<Self::Item> {
        if self.at >= self.end {
            return None;
        }
        let value = self.of.at(self.at);
        self.at = value.node().next as usize;
        Some(value)
    }
}

fn unescape(inner: &str) -> String {
    let mut out = String::with_capacity(inner.len());
    let mut chars = inner.chars();
    let mut units = Vec::new();
    let flush = |units: &mut Vec<u16>, out: &mut String| {
        out.extend(char::decode_utf16(units.drain(..)).map(|c| c.unwrap_or('\u{fffd}')));
    };
    while let Some(c) = chars.next() {
        if c != '\\' {
            flush(&mut units, &mut out);
            out.push(c);
            continue;
        }
        let escape = chars.next().unwrap_or('\\');
        if escape == 'u' {
            let hex: String = chars.by_ref().take(4).collect();
            units.push(u16::from_str_radix(&hex, 16).unwrap_or(0xfffd));
            continue;
        }
        flush(&mut units, &mut out);
        out.push(match escape {
            'b' => '\u{8}',
            'f' => '\u{c}',
            'n' => '\n',
            'r' => '\r',
            't' => '\t',
            other => other,
        });
    }
    flush(&mut units, &mut out);
    out
}

/// Which `JavaScriptEncoder` to reproduce.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Encoder {
    /// `Default`: stored documents, ETag input and evaluate results.
    Strict,
    /// `UnsafeRelaxedJsonEscaping`: what ASP.NET's own JSON responses use.
    Relaxed,
}

fn must_escape(c: char, encoder: Encoder) -> bool {
    match encoder {
        Encoder::Strict => !matches!(c, ' '..='~') || matches!(c, '"' | '\\' | '<' | '>' | '&' | '\'' | '+' | '`'),
        Encoder::Relaxed => matches!(c,
            '"' | '\\' | '\0'..='\u{1f}' | '\u{7f}'..='\u{a0}' | '\u{ad}' | '\u{1680}' | '\u{2000}'..='\u{200f}'
            | '\u{2028}'..='\u{202f}' | '\u{205f}'..='\u{2064}' | '\u{2066}'..='\u{206f}' | '\u{3000}'
            | '\u{e000}'..='\u{f8ff}' | '\u{feff}' | '\u{fff9}'..='\u{fffb}' | '\u{10000}'..),
    }
}

/// Appends `s` as a quoted JSON string.
pub fn write_str(out: &mut String, s: &str, encoder: Encoder) {
    out.push('"');
    let mut done = 0;
    for (at, c) in s.char_indices() {
        if !must_escape(c, encoder) {
            continue;
        }
        out.push_str(&s[done..at]);
        done = at + c.len_utf8();
        match c {
            '\\' => out.push_str("\\\\"),
            '"' if encoder == Encoder::Relaxed => out.push_str("\\\""),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            _ => {
                for unit in c.encode_utf16(&mut [0; 2]) {
                    let _ = write!(out, "\\u{unit:04X}");
                }
            }
        }
    }
    out.push_str(&s[done..]);
    out.push('"');
}

/// Writes a parsed value compactly: strings re-escaped, numbers as written.
pub fn write(out: &mut String, value: Elem<'_>, encoder: Encoder) {
    match value.kind() {
        Kind::Object => {
            out.push('{');
            for (i, (key, v)) in value.members().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(out, key, encoder);
                out.push(':');
                write(out, v, encoder);
            }
            out.push('}');
        }
        Kind::Array => {
            out.push('[');
            for (i, v) in value.elements().enumerate() {
                if i > 0 {
                    out.push(',');
                }
                write(out, v, encoder);
            }
            out.push(']');
        }
        Kind::String => write_str(out, &value.str().unwrap_or_default(), encoder),
        _ => out.push_str(value.raw()),
    }
}

pub fn to_string(value: Elem<'_>, encoder: Encoder) -> String {
    let mut out = String::with_capacity(value.raw().len());
    write(&mut out, value, encoder);
    out
}
