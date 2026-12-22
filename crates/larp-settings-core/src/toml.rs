//! Lossless value and table handling for lmb.toml, including legacy Notepad edits.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, OpenOptions};
use std::io::{self, Write as _};
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};

pub(crate) mod migration;
pub use migration::{MigrationReport, migrate_in_place};

#[derive(Clone, Debug, PartialEq)]
pub enum LmbValue {
    Bool(bool),
    Int(i64),
    Float(f64),
    Str(String),
    Array(Vec<LmbValue>),
    InlineTable(BTreeMap<String, LmbValue>),
    /// A local date, local time or date-time. Invalid literals serialize as strings.
    DateTime(String),
}

impl LmbValue {
    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Str(value) => Some(value),
            _ => None,
        }
    }

    pub fn as_bool(&self) -> Option<bool> {
        match self {
            Self::Bool(value) => Some(*value),
            Self::Int(0) => Some(false),
            Self::Int(1) => Some(true),
            Self::Str(value) => parse_tolerant_bool(value),
            _ => None,
        }
    }

    pub fn scalar_text(&self) -> Option<String> {
        match self {
            Self::Bool(value) => Some(value.to_string()),
            Self::Int(value) => Some(value.to_string()),
            Self::Float(value) => Some(value.to_string()),
            Self::Str(value) => Some(value.clone()),
            _ => None,
        }
    }
}

impl From<&str> for LmbValue {
    fn from(value: &str) -> Self {
        Self::Str(value.into())
    }
}

pub fn parse_tolerant_bool(value: &str) -> Option<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "true" | "on" | "1" | "yes" => Some(true),
        "false" | "off" | "0" | "no" => Some(false),
        _ => None,
    }
}

#[derive(Clone, Debug, PartialEq)]
enum Entry {
    Value(LmbValue),
    Table(Table),
    ArrayOfTables(Vec<Table>),
}

type Table = BTreeMap<String, Entry>;

#[derive(Clone, Debug, Default, PartialEq)]
pub struct LmbDoc {
    root: Table,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ParseIssue {
    pub line: usize,
    pub message: &'static str,
}

impl LmbDoc {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn parse(text: &str) -> Self {
        Self::parse_with_issues(text).0
    }

    /// Returns all recoverable records and identifies records that could not be parsed.
    pub fn parse_with_issues(text: &str) -> (Self, Vec<ParseIssue>) {
        let mut input = Input::new(text.strip_prefix('\u{feff}').unwrap_or(text));
        let mut doc = Self::new();
        let mut issues = Vec::new();
        let mut section = Vec::new();
        loop {
            input.trivia(true);
            if input.peek().is_none() {
                break;
            }
            let line = input.line;
            let result = if input.take("[") {
                let array = input.take("[");
                let header = input
                    .key_path()
                    .and_then(|path| input.take(if array { "]]" } else { "]" }).then_some(path));
                match header {
                    Some(path) if input.end_of_record() => {
                        section = path;
                        doc.open_section(&section, array)
                    }
                    _ => {
                        section.clear();
                        Err("Invalid table header")
                    }
                }
            } else {
                match input.assignment(0) {
                    Some((path, value)) if input.end_of_record() => {
                        doc.insert_value(&section, &path, value)
                    }
                    _ => Err("Invalid key or value"),
                }
            };
            if let Err(message) = result {
                issues.push(ParseIssue { line, message });
                input.skip_line();
            }
        }
        (doc, issues)
    }

    pub fn get(&self, section: &str, key: &str) -> Option<&LmbValue> {
        match read_section(&self.root, section)?.get(key)? {
            Entry::Value(value) => Some(value),
            _ => None,
        }
    }

    pub fn set(&mut self, section: &str, key: &str, value: impl Into<LmbValue>) {
        let path = section_path(section);
        if let Some(table) = open_table(&mut self.root, &path)
            && matches!(table.get(key), None | Some(Entry::Value(_)))
        {
            table.insert(key.into(), Entry::Value(value.into()));
        }
    }

    pub fn remove(&mut self, section: &str, key: &str) -> Option<LmbValue> {
        let table = if simple_section(section) {
            lookup_table_mut(
                &mut self.root,
                section.split('.').filter(|part| !part.is_empty()),
            )
        } else {
            lookup_table_mut(
                &mut self.root,
                section_path(section).iter().map(String::as_str),
            )
        }?;
        if !matches!(table.get(key), Some(Entry::Value(_))) {
            return None;
        }
        match table.remove(key)? {
            Entry::Value(value) => Some(value),
            _ => unreachable!("entry type checked before removal"),
        }
    }

    pub(crate) fn remove_empty_section(&mut self, section: &str) {
        let path = section_path(section);
        if let Some((key, ancestors)) = path.split_last()
            && let Some(parent) =
                lookup_table_mut(&mut self.root, ancestors.iter().map(String::as_str))
            && matches!(parent.get(key), Some(Entry::Table(table)) if table.is_empty())
        {
            parent.remove(key);
        }
    }

    pub fn section(&self, section: &str) -> impl Iterator<Item = (&str, &LmbValue)> {
        read_section(&self.root, section)
            .into_iter()
            .flatten()
            .filter_map(|(key, entry)| match entry {
                Entry::Value(value) => Some((key.as_str(), value)),
                _ => None,
            })
    }

    pub(crate) fn entries(&self) -> Vec<(Vec<String>, &str, &LmbValue)> {
        fn walk<'a>(
            table: &'a Table,
            path: &mut Vec<String>,
            entries: &mut Vec<(Vec<String>, &'a str, &'a LmbValue)>,
        ) {
            for (key, entry) in table {
                match entry {
                    Entry::Value(value) => entries.push((path.clone(), key, value)),
                    Entry::Table(child) => {
                        path.push(key.clone());
                        walk(child, path, entries);
                        path.pop();
                    }
                    Entry::ArrayOfTables(rows) => {
                        // Array headers are deliberately not eligible setting locations.
                        path.push(format!("[{key}]"));
                        for row in rows {
                            walk(row, path, entries);
                        }
                        path.pop();
                    }
                }
            }
        }
        let mut entries = Vec::new();
        walk(&self.root, &mut Vec::new(), &mut entries);
        entries
    }

    pub fn to_toml(&self) -> String {
        let mut out = String::new();
        let mut canonical = self.clone();
        migrate_in_place(&mut canonical);
        write_table(&canonical.root, &mut Vec::new(), &mut out);
        out
    }

    fn open_section(&mut self, path: &[String], array: bool) -> Result<(), &'static str> {
        if !array {
            return open_table(&mut self.root, path)
                .map(|_| ())
                .ok_or("Table conflicts with a value");
        }
        let (key, ancestors) = path.split_last().ok_or("Missing array table name")?;
        let table = open_table(&mut self.root, ancestors).ok_or("Table conflicts with a value")?;
        match table
            .entry(key.clone())
            .or_insert_with(|| Entry::ArrayOfTables(Vec::new()))
        {
            Entry::ArrayOfTables(rows) => {
                rows.push(Table::new());
                Ok(())
            }
            _ => Err("Array table conflicts with another entry"),
        }
    }

    fn insert_value(
        &mut self,
        section: &[String],
        path: &[String],
        value: LmbValue,
    ) -> Result<(), &'static str> {
        let (key, ancestors) = path.split_last().ok_or("Missing key")?;
        let table = open_table(&mut self.root, section).ok_or("Table conflicts with a value")?;
        let table = open_table(table, ancestors).ok_or("Dotted key conflicts with a value")?;
        match table.get(key) {
            Some(Entry::Value(_)) => {
                table.insert(key.clone(), Entry::Value(value));
                Err("Duplicate key (last value used)")
            }
            Some(_) => Err("Value conflicts with a table"),
            None => {
                table.insert(key.clone(), Entry::Value(value));
                Ok(())
            }
        }
    }
}

fn section_path(section: &str) -> Vec<String> {
    if section.is_empty() {
        return Vec::new();
    }
    let mut input = Input::new(section);
    input
        .key_path()
        .filter(|_| input.peek().is_none())
        .unwrap_or_else(|| vec![section.into()])
}

fn simple_section(section: &str) -> bool {
    section.is_empty()
        || section
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(bare))
}

fn read_section<'a>(table: &'a Table, section: &str) -> Option<&'a Table> {
    if simple_section(section) {
        lookup_table(table, section.split('.').filter(|part| !part.is_empty()))
    } else {
        lookup_table(table, section_path(section).iter().map(String::as_str))
    }
}

fn lookup_table<'a, 'b>(
    mut table: &'a Table,
    path: impl Iterator<Item = &'b str>,
) -> Option<&'a Table> {
    for key in path {
        table = match table.get(key)? {
            Entry::Table(child) => child,
            Entry::ArrayOfTables(rows) => rows.last()?,
            Entry::Value(_) => return None,
        };
    }
    Some(table)
}

fn lookup_table_mut<'a, 'b>(
    mut table: &'a mut Table,
    path: impl Iterator<Item = &'b str>,
) -> Option<&'a mut Table> {
    for key in path {
        table = match table.get_mut(key)? {
            Entry::Table(child) => child,
            Entry::ArrayOfTables(rows) => rows.last_mut()?,
            Entry::Value(_) => return None,
        };
    }
    Some(table)
}

fn open_table<'a>(mut table: &'a mut Table, path: &[String]) -> Option<&'a mut Table> {
    for key in path {
        table = match table
            .entry(key.clone())
            .or_insert_with(|| Entry::Table(Table::new()))
        {
            Entry::Table(child) => child,
            Entry::ArrayOfTables(rows) => rows.last_mut()?,
            Entry::Value(_) => return None,
        };
    }
    Some(table)
}

const MAX_DEPTH: usize = 64;

struct Input<'a> {
    rest: &'a str,
    line: usize,
}

impl<'a> Input<'a> {
    fn new(rest: &'a str) -> Self {
        Self { rest, line: 1 }
    }

    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn bump(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.rest = &self.rest[ch.len_utf8()..];
        self.line += usize::from(ch == '\n');
        Some(ch)
    }

    fn take(&mut self, prefix: &str) -> bool {
        if let Some(tail) = self.rest.strip_prefix(prefix) {
            self.rest = tail;
            self.line += prefix.bytes().filter(|&ch| ch == b'\n').count();
            true
        } else {
            false
        }
    }

    fn skip_line(&mut self) {
        while let Some(ch) = self.bump() {
            if ch == '\n' {
                break;
            }
        }
    }

    fn spaces(&mut self) {
        while matches!(self.peek(), Some(' ' | '\t' | '\r')) {
            self.bump();
        }
    }

    fn trivia(&mut self, multiline: bool) {
        loop {
            self.spaces();
            if multiline && matches!(self.peek(), Some('#' | ';')) {
                self.skip_line();
            } else if !multiline || !self.take("\n") {
                return;
            }
        }
    }

    fn end_of_record(&mut self) -> bool {
        self.spaces();
        matches!(self.peek(), None | Some('\n' | '#' | ';'))
    }

    fn key_path(&mut self) -> Option<Vec<String>> {
        let mut path = Vec::new();
        loop {
            self.spaces();
            let part = if matches!(self.peek(), Some('"' | '\'')) {
                self.quoted(false)?
            } else {
                let length = self.rest.bytes().take_while(|ch| bare(*ch)).count();
                if length == 0 {
                    return None;
                }
                let (part, rest) = self.rest.split_at(length);
                self.rest = rest;
                part.to_owned()
            };
            path.push(part);
            self.spaces();
            if !self.take(".") {
                return Some(path);
            }
            if path.len() >= MAX_DEPTH {
                return None;
            }
        }
    }

    fn quoted(&mut self, allow_multiline: bool) -> Option<String> {
        let delim = self.bump()?;
        let triple = if delim == '"' { "\"\"" } else { "''" };
        let multiline = allow_multiline && self.take(triple);
        if multiline && !self.take("\r\n") {
            self.take("\n");
        }
        let mut raw = String::new();
        loop {
            let ch = self.peek()?;
            if ch == '\n' && !multiline {
                return None;
            }
            self.bump();
            if ch == delim {
                if !multiline {
                    break;
                }
                if self.take(triple) {
                    for _ in 0..2 {
                        if self.peek() == Some(delim) {
                            raw.push(self.bump()?);
                        }
                    }
                    break;
                }
            } else if ch == '\\' && delim == '"' {
                // Keep escapes intact until the string's Windows path style is determined.
                raw.push(ch);
                if !multiline
                    && unescaped_windows_path(&raw)
                    && self.rest.strip_prefix('"').is_some_and(|tail| {
                        tail.trim_start_matches([' ', '\t', '\r'])
                            .chars()
                            .next()
                            .is_none_or(|ch| matches!(ch, '\n' | '#' | ';' | ',' | ']' | '}'))
                    })
                {
                    self.bump();
                    break;
                }
                if self.peek() == Some('\n') && !multiline {
                    return None;
                }
                raw.push(self.bump()?);
                continue;
            }
            raw.push(ch);
        }
        if delim == '\'' {
            return Some(raw.replace("\r\n", "\n"));
        }
        Some(decode_string(&raw, multiline))
    }

    fn assignment(&mut self, depth: usize) -> Option<(Vec<String>, LmbValue)> {
        let key = self.key_path()?;
        self.take("=").then_some(())?;
        self.spaces();
        Some((key, self.value(depth)?))
    }

    fn value(&mut self, depth: usize) -> Option<LmbValue> {
        if depth >= MAX_DEPTH {
            return None;
        }
        match self.peek()? {
            '"' | '\'' => self.quoted(true).map(LmbValue::Str),
            '[' => self.array(depth + 1),
            '{' => self.inline_table(depth + 1),
            _ => {
                let end = self
                    .rest
                    .find([',', ']', '}', '#', ';', '\n'])
                    .unwrap_or(self.rest.len());
                let (literal, rest) = self.rest.split_at(end);
                self.rest = rest;
                let literal = literal.trim();
                if literal.is_empty() {
                    return None;
                }
                Some(scalar(literal))
            }
        }
    }

    fn array(&mut self, depth: usize) -> Option<LmbValue> {
        self.take("[");
        let mut values = Vec::new();
        loop {
            self.trivia(true);
            if self.take("]") {
                break;
            }
            values.push(self.value(depth)?);
            self.trivia(true);
            if self.take("]") {
                break;
            }
            self.take(",").then_some(())?;
        }
        Some(LmbValue::Array(values))
    }

    fn inline_table(&mut self, depth: usize) -> Option<LmbValue> {
        self.take("{");
        let mut fields = BTreeMap::new();
        loop {
            self.spaces();
            if self.take("}") {
                break;
            }
            let (path, value) = self.assignment(depth)?;
            insert_inline(&mut fields, &path, value)?;
            self.spaces();
            if self.take("}") {
                break;
            }
            self.take(",").then_some(())?;
        }
        Some(LmbValue::InlineTable(fields))
    }
}

fn insert_inline(
    fields: &mut BTreeMap<String, LmbValue>,
    path: &[String],
    value: LmbValue,
) -> Option<()> {
    let (key, ancestors) = path.split_last()?;
    let mut fields = fields;
    for key in ancestors {
        match fields
            .entry(key.clone())
            .or_insert_with(|| LmbValue::InlineTable(BTreeMap::new()))
        {
            LmbValue::InlineTable(child) => fields = child,
            _ => return None,
        }
    }
    fields.insert(key.clone(), value);
    Some(())
}

fn unescaped_windows_path(raw: &str) -> bool {
    let drive = raw
        .as_bytes()
        .get(0..3)
        .is_some_and(|start| start[0].is_ascii_alphabetic() && start[1..] == *b":\\");
    let unc = raw
        .strip_prefix("\\\\")
        .and_then(|raw| raw.split_once('\\'))
        .is_some_and(|(host, share)| {
            !host.is_empty()
                && host.bytes().all(|ch| bare(ch) || ch == b'.')
                && !share.starts_with(['\\', '"'])
                && !share.is_empty()
        });
    (drive && !raw.as_bytes().get(3).is_some_and(|&ch| ch == b'\\')) || unc
}

fn decode_string(raw: &str, multiline: bool) -> String {
    if unescaped_windows_path(raw) {
        return raw.to_owned();
    }

    let mut decoded = String::new();
    let mut chars = raw.chars().peekable();
    while let Some(ch) = chars.next() {
        match ch {
            '\r' if chars.peek() == Some(&'\n') => {}
            '\\' => match chars.next() {
                Some('n') => decoded.push('\n'),
                Some('r') => decoded.push('\r'),
                Some('t') => decoded.push('\t'),
                Some('b') => decoded.push('\u{8}'),
                Some('f') => decoded.push('\u{c}'),
                Some('"') => decoded.push('"'),
                Some('\\') => decoded.push('\\'),
                Some(escape @ ('u' | 'U')) => {
                    let count = if escape == 'u' { 4 } else { 8 };
                    let candidate: String = chars.clone().take(count).collect();
                    if candidate.len() == count
                        && candidate.bytes().all(|byte| byte.is_ascii_hexdigit())
                        && let Ok(number) = u32::from_str_radix(&candidate, 16)
                        && let Some(value) = char::from_u32(number)
                    {
                        for _ in 0..count {
                            chars.next();
                        }
                        decoded.push(value);
                    } else {
                        decoded.push('\\');
                        decoded.push(escape);
                    }
                }
                Some(space @ (' ' | '\t' | '\r' | '\n')) if multiline => {
                    let mut tail = chars.clone();
                    while matches!(tail.peek(), Some(' ' | '\t' | '\r')) {
                        tail.next();
                    }
                    if space == '\n' || tail.peek() == Some(&'\n') {
                        while chars.peek().is_some_and(|next| next.is_ascii_whitespace()) {
                            chars.next();
                        }
                    } else {
                        decoded.push('\\');
                        decoded.push(space);
                    }
                }
                Some(other) => {
                    decoded.push('\\');
                    decoded.push(other);
                }
                None => decoded.push('\\'),
            },
            _ => decoded.push(ch),
        }
    }
    decoded
}

fn scalar(literal: &str) -> LmbValue {
    match literal {
        "true" => return LmbValue::Bool(true),
        "false" => return LmbValue::Bool(false),
        "nan" | "+nan" | "-nan" => return LmbValue::Float(f64::NAN),
        "inf" | "+inf" => return LmbValue::Float(f64::INFINITY),
        "-inf" => return LmbValue::Float(f64::NEG_INFINITY),
        _ => {}
    }
    if datetime(literal) {
        return LmbValue::DateTime(literal.into());
    }
    if let Some(number) = number(literal) {
        return number;
    }
    LmbValue::Str(literal.into())
}

fn number(literal: &str) -> Option<LmbValue> {
    for (prefix, base) in [("0x", 16), ("0o", 8), ("0b", 2)] {
        if let Some(digits) = literal.strip_prefix(prefix) {
            let valid = |ch: u8| char::from(ch).is_digit(base);
            if digits.is_empty() || !separators(digits, valid) {
                return None;
            }
            return i64::from_str_radix(&digits.replace('_', ""), base)
                .ok()
                .map(LmbValue::Int);
        }
    }
    if !separators(literal, |ch| ch.is_ascii_digit()) {
        return None;
    }
    let number = literal.replace('_', "");
    let unsigned = number.trim_start_matches(['+', '-']);
    if unsigned.starts_with('0') && unsigned.as_bytes().get(1).is_some_and(u8::is_ascii_digit) {
        return None;
    }
    if let Ok(integer) = number.parse() {
        return Some(LmbValue::Int(integer));
    }
    let has_float_marker = number.contains(['.', 'e', 'E']);
    if !has_float_marker {
        return None;
    }
    if let Some((before, after)) = number.split_once('.')
        && (!before.as_bytes().last().is_some_and(u8::is_ascii_digit)
            || !after.as_bytes().first().is_some_and(u8::is_ascii_digit))
    {
        return None;
    }
    number
        .parse::<f64>()
        .ok()
        .filter(|value| value.is_finite())
        .map(LmbValue::Float)
}

fn separators(text: &str, digit: impl Fn(u8) -> bool) -> bool {
    let bytes = text.as_bytes();
    bytes.iter().enumerate().all(|(index, &ch)| {
        ch != b'_'
            || (index > 0
                && index + 1 < bytes.len()
                && digit(bytes[index - 1])
                && digit(bytes[index + 1]))
    })
}

fn datetime(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits = |part: &[u8]| part.iter().all(u8::is_ascii_digit);
    let two = |part: &[u8]| u32::from(part[0] - b'0') * 10 + u32::from(part[1] - b'0');
    let clock = |part: &[u8]| {
        part.len() == 8
            && part[2] == b':'
            && part[5] == b':'
            && digits(&part[..2])
            && digits(&part[3..5])
            && digits(&part[6..])
            && two(&part[..2]) <= 23
            && two(&part[3..5]) <= 59
            && two(&part[6..]) <= 60
    };

    let mut tail = bytes;
    let date = bytes.len() >= 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && digits(&bytes[..4])
        && digits(&bytes[5..7])
        && digits(&bytes[8..10]);
    if date {
        let year = two(&bytes[..2]) * 100 + two(&bytes[2..4]);
        let month = two(&bytes[5..7]);
        let day = two(&bytes[8..10]);
        let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
        let max_day = match month {
            1 | 3 | 5 | 7 | 8 | 10 | 12 => 31,
            4 | 6 | 9 | 11 => 30,
            2 => {
                if leap {
                    29
                } else {
                    28
                }
            }
            _ => return false,
        };
        if day == 0 || day > max_day {
            return false;
        }
        if bytes.len() == 10 {
            return true;
        }
        if !matches!(bytes[10], b'T' | b't' | b' ') {
            return false;
        }
        tail = &bytes[11..];
    }
    if !tail.get(..8).is_some_and(clock) {
        return false;
    }
    tail = &tail[8..];
    if let Some(fraction) = tail.strip_prefix(b".") {
        let count = fraction
            .iter()
            .take_while(|digit| digit.is_ascii_digit())
            .count();
        if count == 0 {
            return false;
        }
        tail = &fraction[count..];
    }
    tail.is_empty()
        || (date
            && (matches!(tail, b"Z" | b"z")
                || (tail.len() == 6
                    && matches!(tail[0], b'+' | b'-')
                    && tail[3] == b':'
                    && digits(&tail[1..3])
                    && digits(&tail[4..6])
                    && two(&tail[1..3]) <= 23
                    && two(&tail[4..6]) <= 59)))
}

const SECTION_ORDER: &[&str] = &[
    "meta",
    "display",
    "graphics",
    "controls",
    "addons",
    "ui",
    "achievements",
    "updates",
    "raw_block",
    "overrides",
];

fn write_table(table: &Table, path: &mut Vec<String>, out: &mut String) {
    for (key, entry) in table {
        if let Entry::Value(value) = entry {
            write_key(out, key);
            out.push_str(" = ");
            write_value(out, value);
            out.push('\n');
        }
    }
    let mut children: Vec<_> = table
        .iter()
        .filter(|(_, entry)| !matches!(entry, Entry::Value(_)))
        .collect();
    if path.is_empty() {
        children.sort_by_key(|(name, _)| {
            SECTION_ORDER
                .iter()
                .position(|section| section == name)
                .unwrap_or(SECTION_ORDER.len())
        });
    }
    for (key, entry) in children {
        path.push(key.clone());
        match entry {
            Entry::Table(child) => {
                write_header(out, path, false);
                write_table(child, path, out);
            }
            Entry::ArrayOfTables(rows) => {
                for row in rows {
                    write_header(out, path, true);
                    write_table(row, path, out);
                }
            }
            Entry::Value(_) => unreachable!("value entries already written"),
        }
        path.pop();
    }
}

fn write_header(out: &mut String, path: &[String], array: bool) {
    if !out.is_empty() {
        out.push('\n');
    }
    out.push_str(if array { "[[" } else { "[" });
    for (index, key) in path.iter().enumerate() {
        if index > 0 {
            out.push('.');
        }
        write_key(out, key);
    }
    out.push_str(if array { "]]\n" } else { "]\n" });
}

fn bare(ch: u8) -> bool {
    ch.is_ascii_alphanumeric() || ch == b'_' || ch == b'-'
}

fn write_key(out: &mut String, key: &str) {
    if !key.is_empty() && key.bytes().all(bare) {
        out.push_str(key);
    } else {
        write_string(out, key);
    }
}

fn write_string(out: &mut String, text: &str) {
    out.push('"');
    for (index, ch) in text.char_indices() {
        match ch {
            '\\' if index == 0 && !text.starts_with("\\\\") => out.push_str("\\u005C"),
            ':' if index == 1
                && text.as_bytes()[0].is_ascii_alphabetic()
                && text[2..].starts_with(|ch: char| ch.is_ascii_control() || ch == '"') =>
            {
                out.push_str("\\u003A")
            }
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            '\u{8}' => out.push_str("\\b"),
            '\u{c}' => out.push_str("\\f"),
            '\u{0}'..='\u{1f}' | '\u{7f}' => {
                let _ = write!(out, "\\u{:04X}", u32::from(ch));
            }
            _ => out.push(ch),
        }
    }
    out.push('"');
}

fn write_value(out: &mut String, value: &LmbValue) {
    match value {
        LmbValue::Bool(value) => {
            let _ = write!(out, "{value}");
        }
        LmbValue::Int(value) => {
            let _ = write!(out, "{value}");
        }
        LmbValue::Float(value) if value.is_nan() => out.push_str("nan"),
        LmbValue::Float(value) if value.is_infinite() => {
            out.push_str(if value.is_sign_negative() {
                "-inf"
            } else {
                "inf"
            });
        }
        LmbValue::Float(value) => {
            let _ = write!(out, "{value:?}");
        }
        LmbValue::DateTime(value) if datetime(value) => out.push_str(value),
        LmbValue::Str(value) | LmbValue::DateTime(value) => write_string(out, value),
        LmbValue::Array(values) => {
            out.push('[');
            for (index, value) in values.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_value(out, value);
            }
            out.push(']');
        }
        LmbValue::InlineTable(fields) => {
            out.push('{');
            for (index, (key, value)) in fields.iter().enumerate() {
                if index > 0 {
                    out.push_str(", ");
                }
                write_key(out, key);
                out.push_str(" = ");
                write_value(out, value);
            }
            out.push('}');
        }
    }
}

static NEXT_TEMP: AtomicU64 = AtomicU64::new(0);

/// Write in the destination directory, then atomically replace the existing file.
pub fn save_atomic(path: impl AsRef<Path>, doc: &LmbDoc) -> io::Result<()> {
    let path = path.as_ref();
    let name = path
        .file_name()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "missing file name"))?;
    let contents = doc.to_toml();
    loop {
        let nonce = NEXT_TEMP.fetch_add(1, Ordering::Relaxed);
        let mut temp_name = name.to_os_string();
        temp_name.push(format!(".{}.{}.tmp", std::process::id(), nonce));
        let temp = path.with_file_name(temp_name);
        let mut file = match OpenOptions::new().write(true).create_new(true).open(&temp) {
            Ok(file) => file,
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        };
        let result = file
            .write_all(contents.as_bytes())
            .and_then(|()| file.sync_all());
        drop(file);
        let result = result.and_then(|()| fs::rename(&temp, path));
        if result.is_err() {
            let _ = fs::remove_file(&temp);
        }
        return result;
    }
}
