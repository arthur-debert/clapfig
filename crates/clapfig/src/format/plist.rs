//! Plist format adapter (XML property lists) — owned parse walk over
//! `quick-xml`; the `plist` crate renders every value clapfig writes.
//!
//! This file is the ONLY place in the crate that touches `plist` or
//! `quick-xml`. The split mirrors JSON's (ADR-0007, ADR-0011): `plist`
//! exposes no byte offsets and drops XML comments, so parse is a
//! clapfig-owned walk over `quick-xml` events (the XML parser `plist`
//! itself is built on) that emits the [`Value`] tree and the span index in
//! one pass. The file implements the full ADR-0002 matrix row set for
//! plist, with no known operation-level refusals:
//!
//! - [`parse`](PlistAdapter::parse): `<plist>` holding one root value;
//!   `<dict>`, `<array>`, `<string>`, `<integer>` (decimal, or `0x` hex as
//!   `plist` accepts), `<real>` (including `nan` / `inf` spellings),
//!   `<true/>`, `<false/>`, and `<date>`. XML comments, processing
//!   instructions, the declaration, and the doctype are skipped. A bare
//!   root value without the `<plist>` wrapper is accepted, as `plist`
//!   accepts it.
//! - [`serialize`](PlistAdapter::serialize): [`Value`] tree → `plist`'s
//!   own XML output (Apple's prologue and doctype, tab indentation).
//! - [`template`](PlistAdapter::template): the documented config template
//!   with native `<!-- -->` comments. Defaultless leaves and the one-entry
//!   examples for arrays, maps, and tagged variants are written as XML
//!   inside a comment, so uncommenting is deleting the comment markers.
//! - [`edit`](PlistAdapter::edit): set/unset by **splicing the source at
//!   the span index**: a replaced value swaps its element's byte range, a
//!   created key is inserted before its parent's `</dict>`, and an unset
//!   key removes its `<key>` through the end of its value. Everything
//!   outside that range — comments, blank lines, indentation — is kept
//!   byte for byte. Inserted XML follows the file's detected indentation
//!   unit. Each edit re-parses its result and checks it against the
//!   requested change, so a splice that would not read back refuses with a
//!   typed error instead of writing the file.
//!
//! Baseline mapping rules (ADR-0002's table): `<data>` is a typed error
//! naming the key (the value model holds no byte strings); an integer
//! outside `i64` is a typed error naming the key; a `<real>` literal that
//! overflows `f64` is a typed error, while the `nan` / `inf` spellings
//! read as non-finite floats. `<date>` reads as an offset [`Datetime`];
//! a UTC (`Z`) datetime writes back as `<date>`, and every other datetime
//! form writes as a `<string>` in its TOML lexical form, which the
//! schema-driven coercion pass reads back (ADR-0001). Strings and keys
//! holding a carriage return or a control character XML 1.0 cannot carry
//! refuse with a typed error at serialize, template, and edit — XML
//! line-end normalization would otherwise change the value on the next
//! read. Binary plists are not text and never reach this adapter.

use std::collections::BTreeMap;
use std::fmt::Write as _;

use quick_xml::Reader;
use quick_xml::escape::{escape, resolve_xml_entity};
use quick_xml::events::Event;

use crate::runtime::{Schema, Shape, TaggedShape, TaggedVariant};
use crate::value::{Datetime, Map, Offset, Value};

use super::template::{
    TemplateRenderer, ValueView, doc_lines, example_leaf_value, leaf_annotations,
    tagged_variant_example_schema, walk_level, walk_root,
};
use super::{
    ConfigPath, FileEdit, FormatAdapter, FormatError, Operation, Parsed, PathSegment, Span,
    SpanEntry, walk_label,
};

/// The canonical format name used in error messages.
const FORMAT: &str = "plist";

/// The XML prologue, doctype, and root element opening `plist` writes and
/// generated templates start with.
const PROLOGUE: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n<!DOCTYPE plist PUBLIC \"-//Apple//DTD PLIST 1.0//EN\" \"http://www.apple.com/DTDs/PropertyList-1.0.dtd\">\n<plist version=\"1.0\">\n";

/// The plist format behind the adapter contract.
///
/// Declares every ADR-0002 matrix row except the editor schema directive
/// (plist has none). See the [module docs](self) for the parse walk, the
/// splice edits, and the baseline mapping rules.
pub struct PlistAdapter;

impl FormatAdapter for PlistAdapter {
    fn name(&self) -> &'static str {
        FORMAT
    }

    fn extensions(&self) -> &'static [&'static str] {
        &["plist"]
    }

    fn capabilities(&self) -> &'static [Operation] {
        &[
            Operation::Parse,
            Operation::Template,
            Operation::Serialize,
            Operation::EditSet,
            Operation::EditCreateKey,
            Operation::EditCreateFile,
            Operation::EditUnset,
        ]
    }

    fn display_entry(&self, key: &str, value: &str) -> String {
        // The key goes through the XML text encoder so a runtime-schema
        // key holding `<`, `&`, or a newline renders as one honest line.
        format!("<key>{}</key> {value}", escape_inline(key))
    }

    fn display_comment(&self, line: &str) -> String {
        format!("<!-- {} -->", prose_comment(line))
    }

    fn parse(&self, text: &str) -> Result<Parsed, FormatError> {
        parse_document(text)
    }

    fn serialize(&self, value: &Value) -> Result<String, FormatError> {
        let plist = to_plist(value, &mut Vec::new(), serialize_error)?;
        Ok(render_document(&plist))
    }

    fn template(&self, shape: &Shape) -> Result<String, FormatError> {
        let mut out = String::from(PROLOGUE);
        for line in shape.field_doc() {
            push_prose(&mut out, "", line);
        }
        out.push_str("<dict>\n");
        let mut body = String::new();
        walk_root(&mut PlistTemplate, shape, &1, &mut body)?;
        trim_trailing_blank_line(&mut body);
        out.push_str(&body);
        out.push_str("</dict>\n</plist>\n");
        Ok(out)
    }

    fn edit(&self, source: &str, edit: FileEdit<'_>) -> Result<String, FormatError> {
        let (parsed, empty_plist) = parse_source(source)?;
        match edit {
            FileEdit::Set { path, value, .. } => {
                let keys = super::edit::map_key_segments(path, FORMAT)?;
                // A document with no root value (empty, `<plist/>`,
                // comments only) is the empty config: give it an empty
                // root dict, then insert into that. Unset needs none — its
                // key is absent, which leaves the document unchanged. (A
                // missing file is seeded from the template before the
                // edit reaches this adapter.)
                if !parsed.spans.contains_key(&ConfigPath::new()) {
                    let seeded = seed_root_dict(source, empty_plist);
                    let parsed = parse_document(&seeded)?;
                    return set_in_source(&seeded, &parsed, &keys, value);
                }
                set_in_source(source, &parsed, &keys, value)
            }
            FileEdit::Unset { path } => {
                let keys = super::edit::map_key_segments(path, FORMAT)?;
                unset_in_source(source, &parsed, &keys)
            }
        }
    }
}

// --- value mapping ---------------------------------------------------------

/// Build the typed error for the boundary a conversion runs at.
type ErrorAt = fn(String) -> FormatError;

fn serialize_error(message: String) -> FormatError {
    FormatError::Serialize {
        format: FORMAT,
        message,
    }
}

fn edit_error(message: String) -> FormatError {
    FormatError::Edit {
        format: FORMAT,
        message,
    }
}

/// Convert an owned [`Value`] into a `plist::Value`, refusing text XML
/// cannot carry. `error_at` names the boundary in the typed error.
fn to_plist(
    value: &Value,
    path: &mut Vec<PathSegment>,
    error_at: ErrorAt,
) -> Result<::plist::Value, FormatError> {
    Ok(match value {
        Value::String(s) => {
            check_text(s, "string", path, error_at)?;
            ::plist::Value::String(s.clone())
        }
        Value::Integer(i) => ::plist::Value::Integer((*i).into()),
        Value::Float(f) => ::plist::Value::Real(*f),
        Value::Boolean(b) => ::plist::Value::Boolean(*b),
        Value::Datetime(d) => match plist_date(d) {
            Some(date) => ::plist::Value::Date(date),
            // No `<date>` spelling: the TOML lexical form as a string,
            // which the schema-driven coercion pass reads back (ADR-0001).
            None => ::plist::Value::String(crate::value::lexical_string(d)),
        },
        Value::Array(items) => {
            let mut out = Vec::with_capacity(items.len());
            for (i, item) in items.iter().enumerate() {
                path.push(PathSegment::Index(i));
                out.push(to_plist(item, path, error_at)?);
                path.pop();
            }
            ::plist::Value::Array(out)
        }
        Value::Map(map) => {
            let mut dict = ::plist::Dictionary::new();
            for (key, entry) in map {
                path.push(PathSegment::Key(key.clone()));
                check_text(key, "key", path, error_at)?;
                dict.insert(key.clone(), to_plist(entry, path, error_at)?);
                path.pop();
            }
            ::plist::Value::Dictionary(dict)
        }
    })
}

/// The `<date>` for `d`, when the plist date reads back as exactly `d`:
/// an offset datetime at `Z` whose `plist` rendering parses to the same
/// value. Other forms (local datetimes, non-UTC offsets) have no lossless
/// `<date>` spelling.
fn plist_date(d: &Datetime) -> Option<::plist::Date> {
    if d.date.is_none() || d.time.is_none() || d.offset != Some(Offset::Z) {
        return None;
    }
    let date = ::plist::Date::from_xml_format(&crate::value::lexical_string(d)).ok()?;
    let round_trip: Datetime = date.to_xml_format().parse().ok()?;
    (round_trip == *d).then_some(date)
}

/// Whether XML 1.0 cannot hold `c` at all: control characters other than
/// tab, line feed, and carriage return, and the noncharacters U+FFFE /
/// U+FFFF.
fn not_xml_char(c: char) -> bool {
    (c < '\u{20}' && !matches!(c, '\t' | '\n' | '\r')) || c == '\u{FFFE}' || c == '\u{FFFF}'
}

/// Refuse text XML 1.0 cannot carry unchanged: characters it cannot hold
/// ([`not_xml_char`]), and a carriage return, which XML line-end
/// normalization would turn into a line feed on the next read.
fn check_text(
    text: &str,
    what: &str,
    path: &[PathSegment],
    error_at: ErrorAt,
) -> Result<(), FormatError> {
    let bad = text.chars().find(|&c| not_xml_char(c) || c == '\r');
    match bad {
        Some(c) => Err(error_at(format!(
            "{what} at {} contains U+{:04X}, which an XML property list cannot carry unchanged",
            walk_label(path),
            u32::from(c)
        ))),
        None => Ok(()),
    }
}

/// How `value` reads back after a write: datetimes without a `<date>`
/// spelling come back as their lexical string.
fn as_parsed(value: &Value) -> Value {
    match value {
        Value::Datetime(d) if plist_date(d).is_none() => {
            Value::String(crate::value::lexical_string(d))
        }
        Value::Array(items) => Value::Array(items.iter().map(as_parsed).collect()),
        Value::Map(map) => Value::Map(map.iter().map(|(k, v)| (k.clone(), as_parsed(v))).collect()),
        other => other.clone(),
    }
}

// --- rendering ---------------------------------------------------------------

/// One indentation step: `count` copies of the ASCII `ch`.
#[derive(Clone, Copy)]
struct Indent {
    ch: u8,
    count: usize,
}

impl Indent {
    /// `plist`'s default (and Apple's): one tab.
    const TAB: Indent = Indent {
        ch: b'\t',
        count: 1,
    };

    fn unit(self) -> String {
        char::from(self.ch).to_string().repeat(self.count)
    }
}

/// A whole document in `plist`'s own layout, with a trailing newline.
fn render_document(value: &::plist::Value) -> String {
    let mut buf = Vec::new();
    value
        .to_writer_xml(&mut buf)
        .expect("writing a plist to memory cannot fail");
    let mut out = String::from_utf8(buf).expect("plist writes UTF-8");
    out.push('\n');
    out
}

/// One value's XML without the prologue or root element, indented by
/// `indent` per level and starting at column zero.
fn fragment(value: &::plist::Value, indent: Indent) -> String {
    let mut buf = Vec::new();
    let options = ::plist::XmlWriteOptions::default()
        .root_element(false)
        .indent(indent.ch, indent.count);
    value
        .to_writer_xml_with_options(&mut buf, &options)
        .expect("writing a plist to memory cannot fail");
    String::from_utf8(buf).expect("plist writes UTF-8")
}

/// Prefix every line after the first with `indent`, except line breaks
/// inside `<string>` / `<key>` text — those belong to the value. The
/// writer escapes `<` in text, so the next `<` after an opening text tag
/// is always its closing tag.
fn reindent(fragment: &str, indent: &str) -> String {
    let mut out = String::with_capacity(fragment.len());
    let mut in_text = false;
    let mut rest = fragment;
    while let Some(c) = rest.chars().next() {
        match c {
            '<' => {
                let tag_end = rest.find('>').map_or(rest.len(), |i| i + 1);
                let tag = &rest[..tag_end];
                out.push_str(tag);
                in_text = tag == "<string>" || tag == "<key>";
                rest = &rest[tag_end..];
            }
            '\n' if !in_text => {
                out.push('\n');
                out.push_str(indent);
                rest = &rest[1..];
            }
            _ => {
                out.push(c);
                rest = &rest[c.len_utf8()..];
            }
        }
    }
    out
}

/// One value as a single line of XML, for comment lines (`Allowed:`
/// listings, placeholders). Line feeds and tabs in text become character
/// references so the value stays on its line and still reads back
/// unchanged once uncommented.
fn inline_xml(value: &Value, key: &str) -> Result<String, FormatError> {
    let mut path = vec![PathSegment::Key(key.to_string())];
    let plist = to_plist(value, &mut path, serialize_error)?;
    let mut out = String::new();
    write_inline(&plist, &mut out);
    Ok(out)
}

fn write_inline(value: &::plist::Value, out: &mut String) {
    match value {
        ::plist::Value::String(s) => {
            let _ = write!(out, "<string>{}</string>", escape_inline(s));
        }
        // The same spellings `plist`'s writer uses.
        ::plist::Value::Integer(i) => {
            let _ = write!(out, "<integer>{i}</integer>");
        }
        ::plist::Value::Real(f) => {
            let _ = write!(out, "<real>{f}</real>");
        }
        ::plist::Value::Boolean(true) => out.push_str("<true/>"),
        ::plist::Value::Boolean(false) => out.push_str("<false/>"),
        ::plist::Value::Date(d) => {
            let _ = write!(out, "<date>{}</date>", d.to_xml_format());
        }
        ::plist::Value::Array(items) if items.is_empty() => out.push_str("<array/>"),
        ::plist::Value::Array(items) => {
            out.push_str("<array>");
            for item in items {
                write_inline(item, out);
            }
            out.push_str("</array>");
        }
        ::plist::Value::Dictionary(dict) if dict.is_empty() => out.push_str("<dict/>"),
        ::plist::Value::Dictionary(dict) => {
            out.push_str("<dict>");
            for (key, entry) in dict {
                let _ = write!(out, "<key>{}</key>", escape_inline(key));
                write_inline(entry, out);
            }
            out.push_str("</dict>");
        }
        _ => unreachable!("to_plist emits only the value model's shapes"),
    }
}

/// XML-escaped text kept on one line: line feeds and tabs as character
/// references.
fn escape_inline(text: &str) -> String {
    escape(text).replace('\n', "&#10;").replace('\t', "&#9;")
}

// --- owned parse walk ---------------------------------------------------------

/// Matches the JSON walk's ceiling so a hostile nest is a typed parse
/// error, not a stack overflow.
const MAX_DEPTH: usize = 128;

/// One-pass parse: emit the [`Value`] tree and the span index together,
/// applying the baseline mapping rules as elements are consumed.
fn parse_document(text: &str) -> Result<Parsed, FormatError> {
    parse_source(text).map(|(parsed, _)| parsed)
}

/// [`parse_document`], plus the span of a `<plist>` element that holds no
/// value — where an edit adds the root dict.
fn parse_source(text: &str) -> Result<(Parsed, Option<Span>), FormatError> {
    // An empty file is "no config", matching TOML's empty document.
    if xml_trim(text).is_empty() {
        return Ok((Parsed::from_value(Value::Map(Map::new())), None));
    }
    let mut parser = Parser::new(text);
    let value = parser.document()?;
    Ok((
        Parsed {
            value,
            spans: parser.spans,
        },
        parser.empty_plist,
    ))
}

/// One XML event and the byte range it covers.
struct Token<'a> {
    event: Event<'a>,
    span: Span,
}

/// Event walker over one plist document.
struct Parser<'a> {
    text: &'a str,
    reader: Reader<&'a [u8]>,
    depth: usize,
    path: Vec<PathSegment>,
    spans: BTreeMap<ConfigPath, SpanEntry>,
    /// The `<plist>` element's span when it holds no value.
    empty_plist: Option<Span>,
}

/// Whether an event is whitespace between elements: XML whitespace
/// written directly, as a character reference (`&#10;`), or in a CDATA
/// section — as `plist` reads it.
fn is_blank(event: &Event<'_>) -> bool {
    match event {
        Event::Text(t) => t.xml10_content().chars().all(is_xml_space),
        Event::CData(c) => c.xml10_content().chars().all(is_xml_space),
        Event::GeneralRef(r) => matches!(r.resolve_char_ref(), Ok(Some(c)) if is_xml_space(c)),
        _ => false,
    }
}

/// XML's whitespace: space, tab, line feed, carriage return. Other
/// Unicode spaces (U+00A0, U+2003, …) are text.
fn is_xml_space(c: char) -> bool {
    matches!(c, ' ' | '\t' | '\n' | '\r')
}

/// `text` without leading and trailing XML whitespace.
fn xml_trim(text: &str) -> &str {
    text.trim_matches(is_xml_space)
}

impl<'a> Parser<'a> {
    fn new(text: &'a str) -> Self {
        let mut reader = Reader::from_str(text);
        let config = reader.config_mut();
        config.trim_text(false);
        config.check_end_names = true;
        config.expand_empty_elements = true;
        Self {
            text,
            reader,
            depth: 0,
            path: Vec::new(),
            spans: BTreeMap::new(),
            empty_plist: None,
        }
    }

    fn pos(&self) -> usize {
        usize::try_from(self.reader.buffer_position()).expect("offsets into a str fit usize")
    }

    /// A one-character span at `at` (empty at the end of the text).
    fn point(&self, at: usize) -> Span {
        let start = at.min(self.text.len());
        Span {
            start,
            end: self
                .text
                .ceil_char_boundary((start + 1).min(self.text.len())),
        }
    }

    fn error(&self, message: String, span: Span) -> FormatError {
        FormatError::Parse {
            format: FORMAT,
            message,
            span: Some(span),
        }
    }

    fn next(&mut self) -> Result<Token<'a>, FormatError> {
        let start = self.pos();
        match self.reader.read_event() {
            Ok(event) => Ok(Token {
                event,
                span: Span {
                    start,
                    end: self.pos(),
                },
            }),
            Err(e) => {
                let at = usize::try_from(self.reader.error_position())
                    .expect("offsets into a str fit usize");
                Err(self.error(format!("malformed XML: {e}"), self.point(at)))
            }
        }
    }

    /// The next event that is not blank text, a comment, or a processing
    /// instruction.
    fn next_significant(&mut self) -> Result<Token<'a>, FormatError> {
        loop {
            let token = self.next()?;
            if matches!(token.event, Event::Comment(_) | Event::PI(_)) || is_blank(&token.event) {
                continue;
            }
            return Ok(token);
        }
    }

    /// The typed error for an event that cannot appear where it did.
    fn unexpected(&self, token: &Token<'_>, context: &str) -> FormatError {
        let found = match &token.event {
            Event::Start(s) => format!("<{}>", s.name().as_ref()),
            Event::End(e) => format!("</{}>", e.name().as_ref()),
            Event::Eof => {
                return self.error(format!("unexpected end of input {context}"), token.span);
            }
            Event::Text(_) | Event::GeneralRef(_) | Event::CData(_) => "text".to_string(),
            _ => "markup".to_string(),
        };
        self.error(format!("unexpected {found} {context}"), token.span)
    }

    fn document(&mut self) -> Result<Value, FormatError> {
        let root = loop {
            let token = self.next()?;
            match &token.event {
                Event::Decl(_) | Event::DocType(_) | Event::Comment(_) | Event::PI(_) => {}
                event if is_blank(event) => {}
                // Declarations and comments only: no config.
                Event::Eof => return Ok(Value::Map(Map::new())),
                Event::Start(s) if s.local_name().as_ref() == "plist" => {
                    let body = self.plist_body()?;
                    if body.is_none() {
                        self.empty_plist = Some(self.span_from(token.span.start));
                    }
                    break body;
                }
                Event::Start(_) => break Some(self.value(token, None)?),
                _ => return Err(self.unexpected(&token, "before the plist root element")),
            }
        };
        loop {
            let token = self.next()?;
            match &token.event {
                Event::Eof => break,
                Event::Comment(_) | Event::PI(_) => {}
                event if is_blank(event) => {}
                _ => return Err(self.unexpected(&token, "after the plist root element")),
            }
        }
        Ok(root.unwrap_or_else(|| Value::Map(Map::new())))
    }

    /// The contents of `<plist>`: one root value, or none (an empty
    /// `<plist/>` is no config).
    fn plist_body(&mut self) -> Result<Option<Value>, FormatError> {
        let token = self.next_significant()?;
        let value = match &token.event {
            Event::End(_) => return Ok(None),
            Event::Start(_) => self.value(token, None)?,
            _ => return Err(self.unexpected(&token, "inside <plist>")),
        };
        let token = self.next_significant()?;
        match &token.event {
            Event::End(_) => Ok(Some(value)),
            _ => Err(self.unexpected(&token, "after the root value: <plist> holds one value")),
        }
    }

    /// Parse the element `start` opens at the current path, apply the
    /// mapping rules, and record its span. `key` is the `<key>` element's
    /// span, `None` at the root and on array elements (ADR-0006).
    fn value(&mut self, start: Token<'a>, key: Option<Span>) -> Result<Value, FormatError> {
        let Event::Start(element) = &start.event else {
            unreachable!("callers pass an opening tag")
        };
        let name = element.local_name().as_ref().to_string();
        let at = start.span.start;
        let value = match name.as_str() {
            "dict" => self.dict(start.span)?,
            "array" => self.array(start.span)?,
            "string" => Value::String(self.text_content(&name)?),
            "integer" => {
                let raw = self.text_content(&name)?;
                self.integer(xml_trim(&raw), self.span_from(at))?
            }
            "real" => {
                let raw = self.text_content(&name)?;
                self.real(xml_trim(&raw), self.span_from(at))?
            }
            "true" | "false" => {
                let raw = self.text_content(&name)?;
                if !xml_trim(&raw).is_empty() {
                    return Err(self.error(
                        format!("<{name}/> at {} must be empty", walk_label(&self.path)),
                        self.span_from(at),
                    ));
                }
                Value::Boolean(name == "true")
            }
            "date" => {
                let raw = self.text_content(&name)?;
                self.date(xml_trim(&raw), self.span_from(at))?
            }
            "data" => {
                self.text_content(&name)?;
                return Err(self.error(
                    format!(
                        "<data> at {} is not a configuration value: the value model holds no byte strings",
                        walk_label(&self.path)
                    ),
                    self.span_from(at),
                ));
            }
            "key" => return Err(self.error("<key> outside a <dict>".to_string(), start.span)),
            other => {
                return Err(self.error(format!("unknown plist element <{other}>"), start.span));
            }
        };
        let span = self.span_from(at);
        self.spans.insert(
            ConfigPath::from(self.path.clone()),
            SpanEntry { key, value: span },
        );
        Ok(value)
    }

    fn span_from(&self, start: usize) -> Span {
        Span {
            start,
            end: self.pos(),
        }
    }

    fn enter(&mut self, at: Span) -> Result<(), FormatError> {
        if self.depth >= MAX_DEPTH {
            return Err(self.error("nesting exceeds the plist parse limit".to_string(), at));
        }
        self.depth += 1;
        Ok(())
    }

    fn dict(&mut self, open: Span) -> Result<Value, FormatError> {
        self.enter(open)?;
        let mut map = Map::new();
        loop {
            let token = self.next_significant()?;
            match &token.event {
                Event::End(_) => break,
                Event::Start(s) if s.local_name().as_ref() == "key" => {
                    let key = self.text_content("key")?;
                    let key_span = self.span_from(token.span.start);
                    let value_token = self.next_significant()?;
                    if !matches!(value_token.event, Event::Start(_)) {
                        return Err(self.error(format!("<key>{key}</key> has no value"), key_span));
                    }
                    self.path.push(PathSegment::Key(key.clone()));
                    if map.contains_key(&key) {
                        self.drop_current_prefix();
                    }
                    let value = self.value(value_token, Some(key_span))?;
                    self.path.pop();
                    map.insert(key, value);
                }
                Event::Start(_) => {
                    return Err(self.unexpected(&token, "in a <dict>: expected <key>"));
                }
                _ => return Err(self.unexpected(&token, "in a <dict>")),
            }
        }
        self.depth -= 1;
        Ok(Value::Map(map))
    }

    fn array(&mut self, open: Span) -> Result<Value, FormatError> {
        self.enter(open)?;
        let mut items = Vec::new();
        loop {
            let token = self.next_significant()?;
            match &token.event {
                Event::End(_) => break,
                Event::Start(_) => {
                    self.path.push(PathSegment::Index(items.len()));
                    let item = self.value(token, None)?;
                    self.path.pop();
                    items.push(item);
                }
                _ => return Err(self.unexpected(&token, "in an <array>")),
            }
        }
        self.depth -= 1;
        Ok(Value::Array(items))
    }

    /// Drop the current path and every descendant. Used when a later
    /// duplicate key replaces an earlier member, so the index cannot
    /// retain paths the returned tree no longer has.
    fn drop_current_prefix(&mut self) {
        let prefix = self.path.as_slice();
        self.spans.retain(|path, _| {
            let segs = path.segments();
            !(segs.len() >= prefix.len() && segs[..prefix.len()] == *prefix)
        });
    }

    /// The text inside the element just opened: character data, CDATA,
    /// and entity references, with XML 1.0 line-end normalization.
    fn text_content(&mut self, element: &str) -> Result<String, FormatError> {
        let mut out = String::new();
        loop {
            let token = self.next()?;
            match &token.event {
                Event::Text(t) => out.push_str(&t.xml10_content()),
                Event::CData(c) => out.push_str(&c.xml10_content()),
                Event::GeneralRef(r) => {
                    let resolved = r.resolve_char_ref().map_err(|e| {
                        self.error(format!("invalid character reference: {e}"), token.span)
                    })?;
                    match resolved {
                        Some(ch) => out.push(ch),
                        None => {
                            let name = r.as_ref().to_string();
                            match resolve_xml_entity(&name) {
                                Some(text) => out.push_str(text),
                                None => {
                                    return Err(
                                        self.error(format!("unknown entity &{name};"), token.span)
                                    );
                                }
                            }
                        }
                    }
                }
                Event::Comment(_) | Event::PI(_) => {}
                Event::End(_) => return Ok(out),
                _ => return Err(self.unexpected(&token, &format!("inside <{element}>"))),
            }
        }
    }

    /// `<integer>`: decimal, or `0x` hex as `plist` reads it. A
    /// well-formed literal outside `i64` is a typed range error, never a
    /// float.
    fn integer(&self, lexeme: &str, span: Span) -> Result<Value, FormatError> {
        let (well_formed, value) = match lexeme.strip_prefix("0x") {
            Some(hex) => (
                !hex.is_empty() && hex.bytes().all(|b| b.is_ascii_hexdigit()),
                u64::from_str_radix(hex, 16)
                    .ok()
                    .and_then(|u| i64::try_from(u).ok()),
            ),
            None => {
                let digits = lexeme.strip_prefix(['+', '-']).unwrap_or(lexeme);
                (
                    !digits.is_empty() && digits.bytes().all(|b| b.is_ascii_digit()),
                    lexeme.parse::<i64>().ok(),
                )
            }
        };
        let label = walk_label(&self.path);
        match (well_formed, value) {
            (true, Some(i)) => Ok(Value::Integer(i)),
            (true, None) => Err(self.error(
                format!(
                    "integer {lexeme} at {label} is out of range: the value model's integers are 64-bit signed (i64)"
                ),
                span,
            )),
            (false, _) => Err(self.error(
                format!("invalid <integer> {lexeme:?} at {label}"),
                span,
            )),
        }
    }

    /// `<real>`: any `f64` literal, including the `nan` / `inf` spellings.
    /// A finite literal that overflows to infinity is a typed range error.
    fn real(&self, lexeme: &str, span: Span) -> Result<Value, FormatError> {
        let label = walk_label(&self.path);
        let Ok(f) = lexeme.parse::<f64>() else {
            return Err(self.error(format!("invalid <real> {lexeme:?} at {label}"), span));
        };
        let spelled_non_finite = {
            let unsigned = lexeme.strip_prefix(['+', '-']).unwrap_or(lexeme);
            ["inf", "infinity", "nan"]
                .iter()
                .any(|s| unsigned.eq_ignore_ascii_case(s))
        };
        if !f.is_finite() && !spelled_non_finite {
            return Err(self.error(
                format!(
                    "real {lexeme} at {label} is out of range: the value model's floats are 64-bit (f64)"
                ),
                span,
            ));
        }
        Ok(Value::Float(f))
    }

    /// `<date>`: an RFC 3339 instant (date, time, and offset).
    fn date(&self, lexeme: &str, span: Span) -> Result<Value, FormatError> {
        match lexeme.parse::<Datetime>() {
            Ok(d) if d.date.is_some() && d.time.is_some() && d.offset.is_some() => {
                Ok(Value::Datetime(d))
            }
            _ => Err(self.error(
                format!(
                    "invalid <date> {lexeme:?} at {}: expected an RFC 3339 date-time with an offset (2001-01-01T00:00:00Z)",
                    walk_label(&self.path)
                ),
                span,
            )),
        }
    }
}

// --- edit (source splices) -----------------------------------------------------

/// The noun and article the shared path-conflict wording uses.
const CONTAINER: &str = "dict";

fn conflict(message: String) -> FormatError {
    edit_error(format!("path conflict: {message}"))
}

/// Set `keys` to `value` by splicing `source`: replace the existing
/// value's element, or insert the first missing key (with any further
/// missing keys as nested dicts) before its parent's `</dict>`.
fn set_in_source(
    source: &str,
    parsed: &Parsed,
    keys: &[&str],
    value: &Value,
) -> Result<String, FormatError> {
    let display_path = keys.join(".");
    let mut value_path: Vec<PathSegment> = keys
        .iter()
        .map(|k| PathSegment::Key((*k).to_string()))
        .collect();
    for key in keys {
        check_text(key, "key", &value_path, edit_error)?;
    }
    let new_value = to_plist(value, &mut value_path, edit_error)?;

    let (leaf, parents) = keys
        .split_last()
        .expect("ConfigPath edits always carry at least one segment");
    let mut current = &parsed.value;
    let mut at = ConfigPath::new();
    let mut missing_from = None;
    for (i, segment) in parents.iter().enumerate() {
        let Value::Map(map) = current else {
            return Err(conflict(format!(
                "existing document has a non-{CONTAINER} value at the path before '{segment}' (setting '{display_path}')"
            )));
        };
        match map.get(*segment) {
            None => {
                missing_from = Some(i);
                break;
            }
            Some(child @ Value::Map(_)) => {
                current = child;
                at = at.key(*segment);
            }
            Some(_) => {
                return Err(conflict(format!(
                    "existing document has a non-{CONTAINER} value at '{segment}' (setting '{display_path}')"
                )));
            }
        }
    }
    let Value::Map(map) = current else {
        return Err(conflict(format!(
            "leaf parent is not a {CONTAINER} (setting '{display_path}')"
        )));
    };
    let parent_span = parsed.spans[&at].value;
    let text = match missing_from {
        Some(i) => {
            let nested = keys[i + 1..].iter().rev().fold(new_value, |inner, key| {
                let mut dict = ::plist::Dictionary::new();
                dict.insert((*key).to_string(), inner);
                ::plist::Value::Dictionary(dict)
            });
            insert_member(source, parent_span, keys[i], &nested)
        }
        None if map.contains_key(*leaf) => replace_value(
            source,
            parsed.spans[&at.clone().key(*leaf)].value,
            &new_value,
        ),
        None => insert_member(source, parent_span, leaf, &new_value),
    };

    let mut expected = parsed.value.clone();
    set_in_tree(&mut expected, keys, as_parsed(value));
    verify(&text, &expected)?;
    Ok(text)
}

/// Give a document with no root value an empty root dict: inside its
/// empty `<plist>` element when it has one, else as a new `<plist>`
/// after the existing prologue and comments.
fn seed_root_dict(source: &str, empty_plist: Option<Span>) -> String {
    if xml_trim(source).is_empty() {
        return render_document(&::plist::Value::Dictionary(::plist::Dictionary::new()));
    }
    match empty_plist {
        Some(span) => {
            let element = &source[span.start..span.end];
            let (before, after) = (&source[..span.start], &source[span.end..]);
            match element.strip_suffix("/>") {
                Some(open) => format!(
                    "{before}{}>\n<dict/>\n</plist>{after}",
                    open.trim_end_matches(is_xml_space)
                ),
                None => {
                    let close = span.start + element.rfind("</").expect("an open plist closes");
                    format!("{}<dict/>\n{}", &source[..close], &source[close..])
                }
            }
        }
        None => {
            let mut out = source.to_string();
            if !out.ends_with('\n') {
                out.push('\n');
            }
            out.push_str("<plist version=\"1.0\">\n<dict/>\n</plist>\n");
            out
        }
    }
}

/// Remove `keys` by deleting its `<key>` through the end of its value —
/// the whole lines when the entry has them to itself. A missing path
/// leaves the document unchanged.
fn unset_in_source(source: &str, parsed: &Parsed, keys: &[&str]) -> Result<String, FormatError> {
    let path = keys
        .iter()
        .fold(ConfigPath::new(), |path, key| path.key(*key));
    let Some(entry) = parsed.spans.get(&path) else {
        return Ok(source.to_string());
    };
    let key = entry.key.expect("dict members carry a key span");
    let mut start = key.start;
    let mut end = entry.value.end;
    let line_start = line_start(source, start);
    if source[line_start..start]
        .bytes()
        .all(|b| b == b' ' || b == b'\t')
    {
        let rest = &source[end..];
        let line_end = rest.find('\n').map_or(rest.len(), |n| n + 1);
        if xml_trim(&rest[..line_end]).is_empty() {
            start = line_start;
            end += line_end;
        }
    }
    let text = format!("{}{}", &source[..start], &source[end..]);

    let mut expected = parsed.value.clone();
    remove_from_tree(&mut expected, keys);
    verify(&text, &expected)?;
    Ok(text)
}

/// Swap the element at `span` for `value`, continuing lines at the
/// indentation of the line the element starts on.
fn replace_value(source: &str, span: Span, value: &::plist::Value) -> String {
    let indent = line_indent(source, span.start);
    let xml = reindent(&fragment(value, detect_indent(source)), indent);
    format!("{}{xml}{}", &source[..span.start], &source[span.end..])
}

/// Insert `<key>key</key>` and `value` as the last member of the dict at
/// `dict_span`, one indentation step deeper than the line the dict opens
/// on. An empty `<dict/>` is rewritten as an open/close pair.
fn insert_member(source: &str, dict_span: Span, key: &str, value: &::plist::Value) -> String {
    let unit = detect_indent(source);
    let indent = line_indent(source, dict_span.start);
    let child = format!("{indent}{}", unit.unit());
    let member = format!(
        "{child}<key>{}</key>\n{child}{}",
        escape(key),
        reindent(&fragment(value, unit), &child)
    );
    let dict = &source[dict_span.start..dict_span.end];
    let (at, insert, end) = if dict.ends_with("/>") {
        (
            dict_span.start,
            format!("<dict>\n{member}\n{indent}</dict>"),
            dict_span.end,
        )
    } else {
        let close = dict_span.start + dict.rfind("</").expect("an open dict ends in </dict>");
        let close_line = line_start(source, close);
        if source[close_line..close]
            .bytes()
            .all(|b| b == b' ' || b == b'\t')
        {
            (close_line, format!("{member}\n"), close_line)
        } else {
            (close, format!("\n{member}\n{indent}"), close)
        }
    };
    format!("{}{insert}{}", &source[..at], &source[end..])
}

/// Byte offset of the start of the line holding `at`.
fn line_start(source: &str, at: usize) -> usize {
    source[..at].rfind('\n').map_or(0, |i| i + 1)
}

/// The leading spaces and tabs of the line holding `at`.
fn line_indent(source: &str, at: usize) -> &str {
    let start = line_start(source, at);
    let rest = &source[start..];
    let len = rest
        .bytes()
        .take_while(|b| *b == b' ' || *b == b'\t')
        .count();
    &rest[..len]
}

/// The file's indentation step: the leading whitespace of its first
/// indented element line, when it is one repeated character; one tab
/// otherwise.
fn detect_indent(source: &str) -> Indent {
    for line in source.lines() {
        let content = line.trim_start_matches([' ', '\t']);
        let ws = &line.as_bytes()[..line.len() - content.len()];
        if ws.is_empty() || !content.starts_with('<') {
            continue;
        }
        if ws.iter().all(|b| *b == ws[0]) {
            return Indent {
                ch: ws[0],
                count: ws.len(),
            };
        }
        break;
    }
    Indent::TAB
}

/// Re-parse an edited document and require it to read back as
/// `expected`: a splice that changed anything else refuses typed.
fn verify(text: &str, expected: &Value) -> Result<(), FormatError> {
    let actual = parse_document(text)
        .map_err(|e| {
            edit_error(format!(
                "the edited document does not parse: {}",
                e.detail()
            ))
        })?
        .value;
    if trees_equal(&actual, expected) {
        Ok(())
    } else {
        Err(edit_error(
            "the edited document does not read back as the requested change (duplicate keys in the file?)"
                .to_string(),
        ))
    }
}

/// Structural equality that treats NaN as equal to NaN.
fn trees_equal(a: &Value, b: &Value) -> bool {
    match (a, b) {
        (Value::Float(x), Value::Float(y)) => (x.is_nan() && y.is_nan()) || x == y,
        (Value::Array(xs), Value::Array(ys)) => {
            xs.len() == ys.len() && xs.iter().zip(ys).all(|(x, y)| trees_equal(x, y))
        }
        (Value::Map(xm), Value::Map(ym)) => {
            xm.len() == ym.len()
                && xm
                    .iter()
                    .zip(ym)
                    .all(|((xk, xv), (yk, yv))| xk == yk && trees_equal(xv, yv))
        }
        _ => a == b,
    }
}

fn set_in_tree(root: &mut Value, keys: &[&str], value: Value) {
    let (leaf, parents) = keys.split_last().expect("at least one segment");
    let mut current = root;
    for key in parents {
        let Value::Map(map) = current else {
            unreachable!("conflicts are refused before the expected tree is built")
        };
        current = map
            .entry((*key).to_string())
            .or_insert_with(|| Value::Map(Map::new()));
    }
    let Value::Map(map) = current else {
        unreachable!("conflicts are refused before the expected tree is built")
    };
    map.insert((*leaf).to_string(), value);
}

fn remove_from_tree(root: &mut Value, keys: &[&str]) {
    let (leaf, parents) = keys.split_last().expect("at least one segment");
    let mut current = root;
    for key in parents {
        match current {
            Value::Map(map) => match map.get_mut(*key) {
                Some(next) => current = next,
                None => return,
            },
            _ => return,
        }
    }
    if let Value::Map(map) = current {
        map.remove(*leaf);
    }
}

// --- template emission (native XML comments) -----------------------------------

/// The plist template renderer: `<key>`/value pairs inside `<dict>`
/// levels, one tab per depth (the context). Leaves come first, like the
/// TOML and YAML templates, so cross-format templates read alike.
struct PlistTemplate;

fn tabs(depth: usize) -> String {
    "\t".repeat(depth)
}

impl TemplateRenderer for PlistTemplate {
    type Ctx = usize;
    type Out = String;

    const LEAVES_FIRST: bool = true;

    /// Every schema field name becomes `<key>` text, so it must be text
    /// XML 1.0 carries unchanged.
    fn check_field_name(&self, name: &str) -> Result<(), FormatError> {
        let path = [PathSegment::Key(name.to_string())];
        check_text(name, "key", &path, serialize_error)
    }

    fn leaf(
        &mut self,
        out: &mut String,
        depth: &usize,
        name: &str,
        field: ValueView<'_>,
    ) -> Result<(), FormatError> {
        let indent = tabs(*depth);
        for line in leaf_annotations(field, "plist", &mut |v| inline_xml(v, name))? {
            push_prose(out, &indent, &line);
        }
        match field.default {
            Some(default) => {
                let mut path = vec![PathSegment::Key(name.to_string())];
                let value = to_plist(default, &mut path, serialize_error)?;
                push_member(out, &indent, name, &value);
            }
            None => {
                let hint = placeholder(field.shape, name)?;
                push_example_line(
                    out,
                    &indent,
                    &format!("<key>{}</key> {hint}", escape_inline(name)),
                );
            }
        }
        out.push('\n');
        Ok(())
    }

    fn nested(
        &mut self,
        out: &mut String,
        depth: &usize,
        name: &str,
        child: &Schema,
    ) -> Result<(), FormatError> {
        let indent = tabs(*depth);
        for line in &child.doc {
            push_prose(out, &indent, line);
        }
        // An all-commented section still opens its dict: an empty
        // `<dict/>` is a valid (empty) table, unlike YAML's bare key.
        let _ = writeln!(out, "{indent}<key>{}</key>", escape_inline(name));
        let _ = writeln!(out, "{indent}<dict>");
        let mut body = String::new();
        walk_level(self, child, &(depth + 1), &mut body)?;
        trim_trailing_blank_line(&mut body);
        out.push_str(&body);
        let _ = writeln!(out, "{indent}</dict>");
        out.push('\n');
        Ok(())
    }

    fn array_of(
        &mut self,
        out: &mut String,
        depth: &usize,
        name: &str,
        item: &Shape,
    ) -> Result<(), FormatError> {
        // Entry count is the user's call: a commented one-entry example
        // (one per tagged variant), no real key.
        let indent = tabs(*depth);
        for line in doc_lines(item.field_doc()) {
            push_prose(out, &indent, &line);
        }
        let examples = match item {
            Shape::Tagged(tagged) => variant_examples(tagged)?
                .into_iter()
                .map(|v| ::plist::Value::Array(vec![v]))
                .collect(),
            _ => vec![::plist::Value::Array(vec![example_value(item, name)?])],
        };
        for example in examples {
            push_example_block(out, &indent, &[(name.to_string(), example)]);
        }
        out.push('\n');
        Ok(())
    }

    fn map_of(
        &mut self,
        out: &mut String,
        depth: &usize,
        name: &str,
        item: &Shape,
    ) -> Result<(), FormatError> {
        // Entry keys are user-supplied: a commented example keyed by the
        // `<key>` placeholder (one per tagged variant), no real key.
        let indent = tabs(*depth);
        for line in doc_lines(item.field_doc()) {
            push_prose(out, &indent, &line);
        }
        for entry in map_entry_examples(item, name)? {
            let mut dict = ::plist::Dictionary::new();
            dict.insert("<key>".to_string(), entry);
            push_example_block(
                out,
                &indent,
                &[(name.to_string(), ::plist::Value::Dictionary(dict))],
            );
        }
        out.push('\n');
        Ok(())
    }

    fn root_map(
        &mut self,
        out: &mut String,
        depth: &usize,
        item: &Shape,
        _doc: &[String],
    ) -> Result<(), FormatError> {
        // The root map's own prose is emitted by `template` before the
        // walk; the example entry is keyed by the `<key>` placeholder.
        let indent = tabs(*depth);
        if item.is_value_field() {
            let field = ValueView::from_shape(item);
            for line in leaf_annotations(field, "plist", &mut |v| inline_xml(v, "<key>"))? {
                push_prose(out, &indent, &line);
            }
            let example = match field.default {
                Some(value) => inline_xml(value, "<key>")?,
                None => placeholder(field.shape, "<key>")?,
            };
            push_example_line(out, &indent, &format!("<key>&lt;key&gt;</key> {example}"));
            return Ok(());
        }
        for line in doc_lines(item.field_doc()) {
            push_prose(out, &indent, &line);
        }
        for entry in map_entry_examples(item, "<key>")? {
            push_example_block(out, &indent, &[("<key>".to_string(), entry)]);
        }
        Ok(())
    }

    fn tagged(
        &mut self,
        out: &mut String,
        depth: &usize,
        name: Option<&str>,
        tagged: &TaggedShape,
    ) -> Result<(), FormatError> {
        // At the document root, `template` already emitted the prose and
        // each example is the root dict's members.
        let indent = tabs(*depth);
        if name.is_some() {
            for line in doc_lines(&tagged.doc) {
                push_prose(out, &indent, &line);
            }
        }
        for variant in &tagged.variants {
            let dict = variant_dict(tagged, variant)?;
            match name {
                Some(name) => push_example_block(
                    out,
                    &indent,
                    &[(name.to_string(), ::plist::Value::Dictionary(dict))],
                ),
                None => {
                    let members: Vec<_> = dict.into_iter().collect();
                    push_example_block(out, &indent, &members);
                }
            }
        }
        out.push('\n');
        Ok(())
    }
}

/// The one-entry example values for a map-of item: one per tagged
/// variant (also through an array-of-tagged item), else one.
fn map_entry_examples(item: &Shape, context_key: &str) -> Result<Vec<::plist::Value>, FormatError> {
    match item {
        Shape::Tagged(tagged) => variant_examples(tagged),
        Shape::Array(array) => match array.item.as_ref() {
            Shape::Tagged(tagged) => Ok(variant_examples(tagged)?
                .into_iter()
                .map(|v| ::plist::Value::Array(vec![v]))
                .collect()),
            _ => Ok(vec![example_value(item, context_key)?]),
        },
        _ => Ok(vec![example_value(item, context_key)?]),
    }
}

/// One complete example dict per tagged variant.
fn variant_examples(tagged: &TaggedShape) -> Result<Vec<::plist::Value>, FormatError> {
    tagged
        .variants
        .iter()
        .map(|variant| variant_dict(tagged, variant).map(::plist::Value::Dictionary))
        .collect()
}

/// The complete example dict for one tagged variant: its tag plus every
/// field, in declaration order.
fn variant_dict(
    tagged: &TaggedShape,
    variant: &TaggedVariant,
) -> Result<::plist::Dictionary, FormatError> {
    example_dict(
        &tagged_variant_example_schema(tagged, variant),
        &variant.discriminator,
    )
}

/// Example dict for an object schema, in declaration order: defaults where
/// declared, example values elsewhere. `context_key` names the field in
/// conversion errors.
fn example_dict(schema: &Schema, context_key: &str) -> Result<::plist::Dictionary, FormatError> {
    let mut dict = ::plist::Dictionary::new();
    for nf in &schema.fields {
        let path = [PathSegment::Key(nf.name.clone())];
        check_text(&nf.name, "key", &path, serialize_error)?;
        dict.insert(nf.name.clone(), example_value(&nf.field, context_key)?);
    }
    Ok(dict)
}

/// One example value for a shape: a declared default when present,
/// otherwise the shared leaf table
/// ([`example_leaf_value`](super::template::example_leaf_value)) or a
/// one-entry nested example. Tagged shapes use the first variant.
fn example_value(shape: &Shape, context_key: &str) -> Result<::plist::Value, FormatError> {
    let convert = |value: &Value| {
        let mut path = vec![PathSegment::Key(context_key.to_string())];
        to_plist(value, &mut path, serialize_error)
    };
    match shape {
        Shape::Leaf(leaf) => convert(
            &leaf
                .default
                .clone()
                .unwrap_or_else(|| example_leaf_value(&leaf.ty)),
        ),
        Shape::Object(child) => Ok(::plist::Value::Dictionary(example_dict(
            child,
            context_key,
        )?)),
        Shape::Array(array) => match &array.default {
            Some(default) => convert(default),
            None => Ok(::plist::Value::Array(vec![example_value(
                &array.item,
                context_key,
            )?])),
        },
        Shape::Map(map) => match &map.default {
            Some(default) => convert(default),
            None => {
                let mut entry = ::plist::Dictionary::new();
                entry.insert("<key>".to_string(), example_value(&map.item, context_key)?);
                Ok(::plist::Value::Dictionary(entry))
            }
        },
        Shape::Tagged(tagged) => match tagged.variants.first() {
            Some(variant) => Ok(::plist::Value::Dictionary(variant_dict(tagged, variant)?)),
            None => Ok(::plist::Value::Dictionary(::plist::Dictionary::new())),
        },
    }
}

/// The commented-out value of a defaultless value-shaped field: empty
/// containers for arrays and maps, the shared example leaf otherwise.
fn placeholder(shape: &Shape, name: &str) -> Result<String, FormatError> {
    match shape {
        Shape::Array(_) => Ok("<array/>".to_string()),
        Shape::Map(_) => Ok("<dict/>".to_string()),
        Shape::Leaf(leaf) => inline_xml(&example_leaf_value(&leaf.ty), name),
        Shape::Object(_) | Shape::Tagged(_) => unreachable!("not a value field"),
    }
}

/// Append one `<key>` + value member at `indent`.
fn push_member(out: &mut String, indent: &str, name: &str, value: &::plist::Value) {
    let _ = writeln!(out, "{indent}<key>{}</key>", escape(name));
    let _ = writeln!(
        out,
        "{indent}{}",
        reindent(&fragment(value, Indent::TAB), indent)
    );
}

/// Append one prose comment line. XML comments cannot hold `--`, so each
/// pair is split with a space (`--port` reads `- -port`).
fn push_prose(out: &mut String, indent: &str, line: &str) {
    let text = prose_comment(line);
    if text.is_empty() {
        let _ = writeln!(out, "{indent}<!-- -->");
    } else {
        let _ = writeln!(out, "{indent}<!-- {text} -->");
    }
}

/// Doc prose as comment text: characters XML cannot hold are spelled
/// `U+0007`, and each `--` is split with a space.
fn prose_comment(line: &str) -> String {
    let mut text = String::with_capacity(line.len());
    for c in line.trim_end().chars() {
        if not_xml_char(c) {
            let _ = write!(text, "U+{:04X}", u32::from(c));
        } else {
            text.push(c);
        }
    }
    while text.contains("--") {
        text = text.replace("--", "- -");
    }
    text
}

/// Append one commented-out XML line, which reads as config once the
/// comment markers are deleted.
fn push_example_line(out: &mut String, indent: &str, xml: &str) {
    let _ = writeln!(out, "{indent}<!-- {} -->", example_comment(xml));
}

/// Append a commented-out block of `<key>` + value members at `indent`:
/// the `<!--` and `-->` markers sit on lines of their own, so deleting
/// those two lines uncomments the example.
fn push_example_block(out: &mut String, indent: &str, members: &[(String, ::plist::Value)]) {
    let mut block = String::new();
    for (name, value) in members {
        push_member(&mut block, indent, name, value);
    }
    let _ = writeln!(out, "{indent}<!--");
    out.push_str(&example_comment(&block));
    let _ = writeln!(out, "{indent}-->");
}

/// Make XML safe inside a comment while keeping it valid XML once
/// uncommented: the second `-` of any `--` becomes `&#45;`, which only
/// occurs in text (element names hold no `--`) and reads back as `-`.
fn example_comment(xml: &str) -> String {
    let mut out = String::with_capacity(xml.len());
    let mut previous_dash = false;
    for c in xml.chars() {
        if c == '-' && previous_dash {
            out.push_str("&#45;");
            previous_dash = false;
        } else {
            out.push(c);
            previous_dash = c == '-';
        }
    }
    out
}

/// Drop the blank separator after a level's last field, so `</dict>`
/// follows the content directly.
fn trim_trailing_blank_line(body: &mut String) {
    if body.ends_with("\n\n") {
        body.pop();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::error::DiscoveryRecord;
    use crate::format::SetTarget;
    use crate::origin::OriginMap;
    use crate::runtime::{DocumentRoot, Field, Schema as RtSchema};
    use crate::schema_walk::finalize_root;

    fn wrap(body: &str) -> String {
        format!("{PROLOGUE}{body}</plist>\n")
    }

    fn parse_map(text: &str) -> Map {
        match PlistAdapter.parse(text).unwrap().value {
            Value::Map(map) => map,
            other => panic!("expected a map root, got {other:?}"),
        }
    }

    fn parse_err(text: &str) -> (String, Span) {
        match PlistAdapter.parse(text).unwrap_err() {
            FormatError::Parse {
                format,
                message,
                span,
            } => {
                assert_eq!(format, "plist");
                (message, span.expect("parse errors carry a span"))
            }
            other => panic!("expected a parse error, got {other:?}"),
        }
    }

    fn set(source: &str, path: &ConfigPath, value: &Value) -> Result<String, FormatError> {
        PlistAdapter.edit(
            source,
            FileEdit::Set {
                path,
                value,
                target: SetTarget::ExistingValue,
            },
        )
    }

    fn unset(source: &str, path: &ConfigPath) -> Result<String, FormatError> {
        PlistAdapter.edit(source, FileEdit::Unset { path })
    }

    fn path(dotted: &str) -> ConfigPath {
        dotted
            .split('.')
            .fold(ConfigPath::new(), |path, key| path.key(key))
    }

    fn edit_message(err: FormatError) -> String {
        match err {
            FormatError::Edit { format, message } => {
                assert_eq!(format, "plist");
                message
            }
            other => panic!("expected an edit error, got {other:?}"),
        }
    }

    // --- parse ---------------------------------------------------------------

    #[test]
    fn parse_reads_every_element_kind() {
        let map = parse_map(&wrap(
            r#"<!-- leading comment -->
<dict>
	<key>s</key>
	<string>a &amp; b&#33;<![CDATA[<raw>]]></string>
	<key>empty</key>
	<string/>
	<key>i</key>
	<integer>-42</integer>
	<key>hex</key>
	<integer>0x1F</integer>
	<key>f</key>
	<real>1.5</real>
	<key>whole</key>
	<real>2</real>
	<key>yes</key>
	<true/>
	<key>no</key>
	<false/>
	<key>when</key>
	<date>2020-05-27T07:32:00Z</date>
	<key>list</key>
	<array>
		<integer>1</integer>
		<!-- between items -->
		<string>two</string>
	</array>
	<key>nested</key>
	<dict>
		<key>k</key>
		<string>v</string>
	</dict>
</dict>
"#,
        ));
        assert_eq!(map["s"], Value::String("a & b!<raw>".into()));
        assert_eq!(map["empty"], Value::String(String::new()));
        assert_eq!(map["i"], Value::Integer(-42));
        assert_eq!(map["hex"], Value::Integer(31));
        assert_eq!(map["f"], Value::Float(1.5));
        assert_eq!(map["whole"], Value::Float(2.0));
        assert_eq!(map["yes"], Value::Boolean(true));
        assert_eq!(map["no"], Value::Boolean(false));
        assert_eq!(
            map["when"],
            Value::Datetime("2020-05-27T07:32:00Z".parse().unwrap())
        );
        assert_eq!(
            map["list"],
            Value::Array(vec![Value::Integer(1), Value::String("two".into())])
        );
        assert_eq!(
            map["nested"].as_map().unwrap()["k"],
            Value::String("v".into())
        );
    }

    #[test]
    fn parse_normalizes_crlf_line_ends_in_text() {
        let map = parse_map("<plist><dict><key>s</key><string>a\r\nb</string></dict></plist>");
        assert_eq!(map["s"], Value::String("a\nb".into()));
    }

    #[test]
    fn parse_reads_non_finite_real_spellings() {
        let map = parse_map(&wrap(
            "<dict><key>a</key><real>nan</real><key>b</key><real>+infinity</real><key>c</key><real>-inf</real></dict>\n",
        ));
        assert!(matches!(map["a"], Value::Float(f) if f.is_nan()));
        assert_eq!(map["b"], Value::Float(f64::INFINITY));
        assert_eq!(map["c"], Value::Float(f64::NEG_INFINITY));
    }

    #[test]
    fn documents_without_a_value_are_the_empty_config() {
        for text in [
            "",
            "  \n",
            "<?xml version=\"1.0\"?>\n<!-- nothing -->\n",
            "<plist version=\"1.0\"/>",
            &wrap(""),
        ] {
            let parsed = PlistAdapter.parse(text).unwrap();
            assert_eq!(parsed.value, Value::Map(Map::new()), "{text:?}");
            assert!(parsed.spans.is_empty(), "{text:?}");
        }
    }

    #[test]
    fn a_bare_root_value_without_the_plist_element_parses() {
        let map = parse_map("<dict><key>a</key><integer>1</integer></dict>");
        assert_eq!(map["a"], Value::Integer(1));
    }

    #[test]
    fn parse_fills_span_index_for_every_path_including_the_root() {
        let text = wrap(
            "<dict>\n\t<key>a</key>\n\t<integer>1</integer>\n\t<key>t</key>\n\t<dict>\n\t\t<key>n</key>\n\t\t<true/>\n\t</dict>\n\t<key>arr</key>\n\t<array>\n\t\t<string>x</string>\n\t\t<dict/>\n\t</array>\n</dict>\n",
        );
        let parsed = PlistAdapter.parse(&text).unwrap();
        let slice = |span: Span| &text[span.start..span.end];
        let root = &parsed.spans[&ConfigPath::new()];
        assert_eq!(root.key, None);
        assert!(slice(root.value).starts_with("<dict>") && slice(root.value).ends_with("</dict>"));

        let a = &parsed.spans[&path("a")];
        assert_eq!(slice(a.key.unwrap()), "<key>a</key>");
        assert_eq!(slice(a.value), "<integer>1</integer>");
        let n = &parsed.spans[&path("t.n")];
        assert_eq!(slice(n.key.unwrap()), "<key>n</key>");
        assert_eq!(slice(n.value), "<true/>");

        let item0 = &parsed.spans[&path("arr").index(0)];
        assert_eq!(item0.key, None, "array elements carry no key span");
        assert_eq!(slice(item0.value), "<string>x</string>");
        assert_eq!(slice(parsed.spans[&path("arr").index(1)].value), "<dict/>");

        // root, a, t, t.n, arr, arr[0], arr[1]
        assert_eq!(parsed.spans.len(), 7);
    }

    #[test]
    fn duplicate_keys_keep_the_last_member_and_its_spans() {
        let text = wrap(
            "<dict><key>a</key><dict><key>x</key><integer>1</integer></dict><key>a</key><dict><key>y</key><integer>2</integer></dict></dict>",
        );
        let parsed = PlistAdapter.parse(&text).unwrap();
        let a = parsed.value.as_map().unwrap()["a"]
            .as_map()
            .unwrap()
            .clone();
        assert!(!a.contains_key("x"));
        assert_eq!(a["y"], Value::Integer(2));
        assert!(!parsed.spans.contains_key(&path("a.x")));
        assert!(parsed.spans.contains_key(&path("a.y")));
    }

    #[test]
    fn mapping_errors_name_the_key_and_locate_the_element() {
        let cases = [
            (
                "<dict><key>blob</key><data>AAEC</data></dict>",
                "<data> at 'blob' is not a configuration value",
                "<data>AAEC</data>",
            ),
            (
                "<dict><key>big</key><integer>9223372036854775808</integer></dict>",
                "integer 9223372036854775808 at 'big' is out of range",
                "<integer>9223372036854775808</integer>",
            ),
            (
                "<dict><key>big</key><integer>0xFFFFFFFFFFFFFFFF</integer></dict>",
                "integer 0xFFFFFFFFFFFFFFFF at 'big' is out of range",
                "<integer>0xFFFFFFFFFFFFFFFF</integer>",
            ),
            (
                "<dict><key>n</key><integer>12abc</integer></dict>",
                "invalid <integer> \"12abc\" at 'n'",
                "<integer>12abc</integer>",
            ),
            (
                "<dict><key>f</key><real>1e999</real></dict>",
                "real 1e999 at 'f' is out of range",
                "<real>1e999</real>",
            ),
            (
                "<dict><key>d</key><date>2020-05-27T07:32:00</date></dict>",
                "invalid <date> \"2020-05-27T07:32:00\" at 'd'",
                "<date>2020-05-27T07:32:00</date>",
            ),
            (
                "<dict><key>b</key><true>x</true></dict>",
                "<true/> at 'b' must be empty",
                "<true>x</true>",
            ),
            (
                "<dict><key>u</key><uid>1</uid></dict>",
                "unknown plist element <uid>",
                "<uid>",
            ),
            (
                "<dict><key>orphan</key></dict>",
                "<key>orphan</key> has no value",
                "<key>orphan</key>",
            ),
            (
                "<dict><string>no key</string></dict>",
                "unexpected <string> in a <dict>: expected <key>",
                "<string>",
            ),
            ("<dict>stray</dict>", "unexpected text in a <dict>", "stray"),
            (
                "<array><key>k</key></array>",
                "<key> outside a <dict>",
                "<key>",
            ),
        ];
        for (body, message, located) in cases {
            let text = wrap(body);
            let (got, span) = parse_err(&text);
            assert!(got.contains(message), "{body}: {got}");
            assert_eq!(&text[span.start..span.end], located, "{body}");
        }
    }

    #[test]
    fn structural_errors_are_typed_parse_errors() {
        let (message, span) = parse_err("<plist><dict><key>a</dict></plist>");
        assert!(message.starts_with("malformed XML"), "{message}");
        assert_eq!(span.start, 19, "caret at the mismatched end tag");

        let (message, _) = parse_err("<plist><dict/><dict/></plist>");
        assert!(message.contains("<plist> holds one value"), "{message}");

        let (message, _) = parse_err("<plist><dict/></plist>\n<dict/>");
        assert!(
            message.contains("after the plist root element"),
            "{message}"
        );

        let (message, _) = parse_err("{ key = value; }");
        assert!(
            message.contains("before the plist root element"),
            "{message}"
        );

        let (message, _) =
            parse_err("<plist><dict><key>s</key><string>&bogus;</string></dict></plist>");
        assert!(message.contains("unknown entity &bogus;"), "{message}");
    }

    #[test]
    fn only_xml_whitespace_is_blank() {
        // U+00A0 is text to XML, not the whitespace between elements.
        let (message, span) = parse_err("<plist><dict>\u{a0}</dict></plist>");
        assert!(message.contains("unexpected text in a <dict>"), "{message}");
        assert_eq!(span.start, "<plist><dict>".len());
        let (message, _) =
            parse_err("<plist><dict><key>n</key><integer>\u{2003}5</integer></dict></plist>");
        assert!(message.contains("invalid <integer>"), "{message}");
        let (message, _) = parse_err("\u{a0}");
        assert!(
            message.contains("before the plist root element"),
            "{message}"
        );
        // XML whitespace around a number is still fine.
        let map = parse_map("<plist><dict><key>n</key><integer>\r\n\t5 </integer></dict></plist>");
        assert_eq!(map["n"], Value::Integer(5));
    }

    #[test]
    fn whitespace_written_as_references_or_cdata_is_blank() {
        let map = parse_map(
            "<plist>&#10;<dict>&#9;<key>a</key>&#x20;<integer>1</integer><![CDATA[ \n]]></dict>&#13;</plist>",
        );
        assert_eq!(map["a"], Value::Integer(1));
        let (message, _) = parse_err("<plist><dict>&#65;</dict></plist>");
        assert!(message.contains("unexpected text in a <dict>"), "{message}");
    }

    #[test]
    fn hostile_nesting_is_a_typed_error() {
        let text = format!("{}{}", "<array>".repeat(200), "</array>".repeat(200));
        let (message, _) = parse_err(&text);
        assert!(message.contains("nesting exceeds"), "{message}");
    }

    // --- serialize -----------------------------------------------------------

    fn sample_tree() -> Value {
        let mut inner = Map::new();
        inner.insert("flag".into(), Value::Boolean(true));
        inner.insert("ratio".into(), Value::Float(0.25));
        let mut map = Map::new();
        map.insert("name".into(), Value::String("a < b & \"c\"\nnext".into()));
        map.insert("count".into(), Value::Integer(-7));
        map.insert(
            "when".into(),
            Value::Datetime("2020-05-27T07:32:00Z".parse().unwrap()),
        );
        map.insert(
            "items".into(),
            Value::Array(vec![Value::Integer(1), Value::Map(Map::new())]),
        );
        map.insert("inner".into(), Value::Map(inner));
        Value::Map(map)
    }

    #[test]
    fn serialize_writes_plist_layout_and_round_trips() {
        let text = PlistAdapter.serialize(&sample_tree()).unwrap();
        assert!(text.starts_with(PROLOGUE), "{text}");
        assert!(text.ends_with("</dict>\n</plist>\n"), "{text}");
        assert!(
            text.contains("\t<key>when</key>\n\t<date>2020-05-27T07:32:00Z</date>"),
            "{text}"
        );
        assert_eq!(PlistAdapter.parse(&text).unwrap().value, sample_tree());
    }

    #[test]
    fn non_utc_datetimes_serialize_as_lexical_strings() {
        let mut map = Map::new();
        for (key, lexical) in [
            ("offset", "2020-05-27T07:32:00-03:00"),
            ("local", "2020-05-27T07:32:00"),
            ("day", "2020-05-27"),
            ("clock", "07:32:00"),
        ] {
            map.insert(key.into(), Value::Datetime(lexical.parse().unwrap()));
        }
        let text = PlistAdapter.serialize(&Value::Map(map)).unwrap();
        let back = parse_map(&text);
        assert_eq!(
            back["offset"],
            Value::String("2020-05-27T07:32:00-03:00".into())
        );
        assert_eq!(back["local"], Value::String("2020-05-27T07:32:00".into()));
        assert_eq!(back["day"], Value::String("2020-05-27".into()));
        assert_eq!(back["clock"], Value::String("07:32:00".into()));
    }

    #[test]
    fn non_finite_floats_round_trip() {
        let mut map = Map::new();
        map.insert("nan".into(), Value::Float(f64::NAN));
        map.insert("neg".into(), Value::Float(f64::NEG_INFINITY));
        let back = parse_map(&PlistAdapter.serialize(&Value::Map(map)).unwrap());
        assert!(matches!(back["nan"], Value::Float(f) if f.is_nan()));
        assert_eq!(back["neg"], Value::Float(f64::NEG_INFINITY));
    }

    #[test]
    fn serialize_refuses_text_xml_cannot_carry() {
        for (key, value, needle) in [
            ("cr", "a\rb", "string at 'cr' contains U+000D"),
            ("bell", "a\u{7}", "string at 'bell' contains U+0007"),
            (
                "bad\u{1}key",
                "x",
                "key at '\"bad\\u{1}key\"' contains U+0001",
            ),
        ] {
            let mut map = Map::new();
            map.insert(key.into(), Value::String(value.into()));
            match PlistAdapter.serialize(&Value::Map(map)).unwrap_err() {
                FormatError::Serialize { format, message } => {
                    assert_eq!(format, "plist");
                    assert!(message.contains(needle), "{message}");
                }
                other => panic!("expected a serialize error, got {other:?}"),
            }
        }
    }

    // --- display ---------------------------------------------------------------

    #[test]
    fn display_spells_xml_keys_and_comments() {
        assert_eq!(
            PlistAdapter.display_entry("db.url", "pg://"),
            "<key>db.url</key> pg://"
        );
        assert_eq!(
            PlistAdapter.display_entry("a<b\nc", "1"),
            "<key>a&lt;b&#10;c</key> 1"
        );
        assert_eq!(
            PlistAdapter.display_comment("Use --port"),
            "<!-- Use - -port -->"
        );
    }

    // --- template ------------------------------------------------------------

    fn golden_schema() -> RtSchema {
        RtSchema::object("App")
            .doc("Demo runtime schema")
            .field("host", Field::string().doc("App host").default("localhost"))
            .field("port", Field::integer().doc("Port number").default(8080i64))
            .field(
                "level",
                Field::enum_of(["debug", "info"])
                    .doc("Log verbosity")
                    .default("info"),
            )
            .field("name", Field::string().doc("Required name."))
            .field("rule", Field::value().doc("Any value."))
            .nested(
                "db",
                RtSchema::object("Db")
                    .doc("Database settings")
                    .field("url", Field::string().optional())
                    .field("pool_size", Field::integer().default(5i64)),
            )
            .build()
    }

    #[test]
    fn template_matches_golden() {
        // Mirrors the TOML and YAML adapters' golden schema.
        let golden = r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<!-- Demo runtime schema -->
<dict>
	<!-- App host -->
	<key>host</key>
	<string>localhost</string>

	<!-- Port number -->
	<key>port</key>
	<integer>8080</integer>

	<!-- Log verbosity -->
	<!-- Allowed: <string>debug</string> | <string>info</string> -->
	<key>level</key>
	<string>info</string>

	<!-- Required name. -->
	<!-- Required. -->
	<!-- <key>name</key> <string></string> -->

	<!-- Any value. -->
	<!-- Accepts: any plist value -->
	<!-- Required. -->
	<!-- <key>rule</key> <string></string> -->

	<!-- Database settings -->
	<key>db</key>
	<dict>
		<!-- <key>url</key> <string></string> -->

		<key>pool_size</key>
		<integer>5</integer>
	</dict>
</dict>
</plist>
"#;
        assert_eq!(
            PlistAdapter
                .template(&Shape::Object(golden_schema()))
                .unwrap(),
            golden
        );
    }

    #[test]
    fn template_round_trips_through_parse() {
        let text = PlistAdapter
            .template(&Shape::Object(crate::fixtures::test::test_schema()))
            .unwrap();
        let map = parse_map(&text);
        assert_eq!(map["host"], Value::String("localhost".into()));
        assert_eq!(map["port"], Value::Integer(8080));
        assert_eq!(map["debug"], Value::Boolean(false));
        let db = map["database"].as_map().unwrap();
        assert_eq!(db["pool_size"], Value::Integer(5));
        assert!(
            !db.contains_key("url"),
            "commented placeholder must not parse"
        );
    }

    /// Uncomment every one-line example and the listed example blocks
    /// (counted from zero in document order).
    fn uncomment(template: &str, chosen: &[usize]) -> String {
        let mut out = String::new();
        let mut blocks = 0;
        let mut in_target = false;
        for line in template.lines() {
            let trimmed = line.trim();
            if trimmed == "<!--" {
                in_target = chosen.contains(&blocks);
                blocks += 1;
                if in_target {
                    continue;
                }
            } else if trimmed == "-->" && in_target {
                in_target = false;
                continue;
            } else if let Some(inner) = trimmed
                .strip_prefix("<!-- <key>")
                .and_then(|rest| rest.strip_suffix(" -->"))
            {
                let _ = writeln!(out, "<key>{inner}");
                continue;
            }
            out.push_str(line);
            out.push('\n');
        }
        out
    }

    fn finalize_object(map: Map, schema: &RtSchema, text: &str) {
        finalize_root(
            map,
            &OriginMap::new(),
            DocumentRoot::Object(schema),
            &DiscoveryRecord::empty(),
        )
        .unwrap_or_else(|e| panic!("uncommented template must load: {e}\n{text}"));
    }

    #[test]
    fn uncommented_placeholders_are_valid_values() {
        let quoted = r#"a"b\c<&>"#;
        let broken = "line\nbreak";
        let schema = RtSchema::object("App")
            .field("ratio", Field::enum_of([1.5_f64]))
            .field("label", Field::enum_of([quoted]))
            .field("note", Field::enum_of([broken]))
            .field("dashes", Field::enum_of(["a--b"]))
            .field("tags", Field::array_of_type(Field::string()))
            .field("env", Field::map_of(Field::string()))
            .build();
        let text = PlistAdapter
            .template(&Shape::Object(schema.clone()))
            .unwrap();
        let uncommented = uncomment(&text, &[]);
        let map = parse_map(&uncommented);
        assert_eq!(map["ratio"], Value::Float(1.5), "{uncommented}");
        assert_eq!(map["label"], Value::String(quoted.into()), "{uncommented}");
        assert_eq!(map["note"], Value::String(broken.into()), "{uncommented}");
        assert_eq!(map["dashes"], Value::String("a--b".into()), "{uncommented}");
        assert_eq!(map["tags"], Value::Array(Vec::new()));
        assert_eq!(map["env"], Value::Map(Map::new()));
        finalize_object(map, &schema, &uncommented);
    }

    #[test]
    fn comments_never_hold_a_double_dash() {
        let schema = RtSchema::object("App")
            .doc("Run with --verbose---or not")
            .field("flag", Field::string().doc("See --flag").default("x--y"))
            .field("other", Field::enum_of(["p--q"]))
            .build();
        let text = PlistAdapter
            .template(&Shape::Object(schema.clone()))
            .unwrap();
        for comment in text.split("<!--").skip(1) {
            let body = comment.split("-->").next().unwrap();
            assert!(!body.contains("--"), "comment holds --: {body:?}\n{text}");
        }
        // The real assignment keeps its text verbatim; the commented
        // example reads back unchanged once uncommented.
        assert_eq!(parse_map(&text)["flag"], Value::String("x--y".into()));
        let map = parse_map(&uncomment(&text, &[]));
        assert_eq!(map["other"], Value::String("p--q".into()));
    }

    fn containers_schema() -> RtSchema {
        let server = RtSchema::object("Server")
            .doc("One upstream server.")
            .field("host", Field::string())
            .field("port", Field::integer().default(80i64));
        let tagged = Shape::tagged("Source", "kind")
            .doc("Where blocks come from.")
            .variant(
                "file",
                RtSchema::object("File")
                    .field("path", Field::string())
                    .build(),
            )
            .variant(
                "url",
                RtSchema::object("Url")
                    .field("href", Field::string())
                    .field("retries", Field::integer().default(3i64))
                    .build(),
            )
            .build();
        RtSchema::object("App")
            .array_of("servers", server.clone())
            .map_of("pools", server)
            .field("source", tagged)
            .build()
    }

    #[test]
    fn each_container_example_block_uncomments_into_a_valid_config() {
        let schema = containers_schema();
        let text = PlistAdapter
            .template(&Shape::Object(schema.clone()))
            .unwrap();
        // The commented template itself is an empty-but-valid document.
        assert!(parse_map(&text).is_empty(), "{text}");
        let blocks = text.lines().filter(|l| l.trim() == "<!--").count();
        assert_eq!(
            blocks, 4,
            "servers, pools, and one per source variant:\n{text}"
        );
        // `source` is required, so each variant loads alongside the
        // servers (block 0) and pools (block 1) examples.
        for (n, kind) in [(2, "file"), (3, "url")] {
            let uncommented = uncomment(&text, &[0, 1, n]);
            let map = parse_map(&uncommented);
            let entry = map["servers"].as_array().unwrap()[0]
                .as_map()
                .unwrap()
                .clone();
            assert_eq!(entry["port"], Value::Integer(80));
            assert!(map["pools"].as_map().unwrap().contains_key("<key>"));
            assert_eq!(
                map["source"].as_map().unwrap()["kind"],
                Value::String(kind.into())
            );
            finalize_object(map, &schema, &uncommented);
        }
    }

    #[test]
    fn root_tagged_examples_uncomment_one_variant_at_a_time() {
        let shape = Shape::tagged("Source", "kind")
            .doc("Pick one source.")
            .variant(
                "file",
                RtSchema::object("File")
                    .field("path", Field::string())
                    .build(),
            )
            .variant(
                "url",
                RtSchema::object("Url")
                    .field("href", Field::string())
                    .build(),
            )
            .build();
        let text = PlistAdapter.template(&Shape::Tagged(shape)).unwrap();
        assert!(text.contains("<!-- Pick one source. -->"), "{text}");
        for (n, kind) in ["file", "url"].into_iter().enumerate() {
            let map = parse_map(&uncomment(&text, &[n]));
            assert_eq!(map["kind"], Value::String(kind.into()), "{text}");
        }
    }

    #[test]
    fn root_map_template_shows_a_keyed_example() {
        let shape = Shape::map("Env", Field::string().doc("A variable value.")).build();
        let text = PlistAdapter.template(&Shape::Map(shape)).unwrap();
        assert!(text.contains("<!-- A variable value. -->"), "{text}");
        assert!(
            text.contains("<!-- <key>&lt;key&gt;</key> <string></string> -->"),
            "{text}"
        );
        assert!(parse_map(&text).is_empty());
    }

    // --- edit ----------------------------------------------------------------

    const COMMENTED: &str = r#"<?xml version="1.0" encoding="UTF-8"?>
<plist version="1.0">
<!-- top note -->
<dict>
	<!-- The host. -->
	<key>host</key>
	<string>old</string>

	<!-- Database. -->
	<key>db</key>
	<dict>
		<key>port</key>
		<integer>5432</integer>
	</dict>
</dict>
</plist>
"#;

    #[test]
    fn set_replaces_only_the_value_element() {
        let out = set(COMMENTED, &path("host"), &Value::String("new".into())).unwrap();
        assert_eq!(
            out,
            COMMENTED.replace("<string>old</string>", "<string>new</string>")
        );
        let out = set(COMMENTED, &path("db.port"), &Value::Integer(6000)).unwrap();
        assert_eq!(out, COMMENTED.replace("5432", "6000"));
    }

    #[test]
    fn set_can_change_a_value_s_type_and_shape() {
        let out = set(
            COMMENTED,
            &path("host"),
            &Value::Array(vec![
                Value::String("a".into()),
                Value::String("b\nc".into()),
            ]),
        )
        .unwrap();
        assert!(
            out.contains(
                "\t<key>host</key>\n\t<array>\n\t\t<string>a</string>\n\t\t<string>b\nc</string>\n\t</array>\n"
            ),
            "{out}"
        );
        assert!(out.contains("<!-- The host. -->"));
    }

    #[test]
    fn set_creates_keys_before_the_closing_tag() {
        let out = set(COMMENTED, &path("db.user"), &Value::String("me".into())).unwrap();
        assert_eq!(
            out,
            COMMENTED.replace(
                "\t\t<integer>5432</integer>\n",
                "\t\t<integer>5432</integer>\n\t\t<key>user</key>\n\t\t<string>me</string>\n"
            )
        );
        let out = set(COMMENTED, &path("cache.ttl.seconds"), &Value::Integer(30)).unwrap();
        assert!(
            out.ends_with(
                "\t</dict>\n\t<key>cache</key>\n\t<dict>\n\t\t<key>ttl</key>\n\t\t<dict>\n\t\t\t<key>seconds</key>\n\t\t\t<integer>30</integer>\n\t\t</dict>\n\t</dict>\n</dict>\n</plist>\n"
            ),
            "{out}"
        );
    }

    #[test]
    fn set_follows_the_file_s_indentation() {
        let source = "<plist>\n<dict>\n  <key>a</key>\n  <dict/>\n</dict>\n</plist>\n";
        let out = set(source, &path("a.b.c"), &Value::Boolean(true)).unwrap();
        assert_eq!(
            out,
            "<plist>\n<dict>\n  <key>a</key>\n  <dict>\n    <key>b</key>\n    <dict>\n      <key>c</key>\n      <true/>\n    </dict>\n  </dict>\n</dict>\n</plist>\n"
        );
    }

    #[test]
    fn set_into_a_one_line_dict_keeps_it_parseable() {
        let source = "<plist><dict><key>a</key><integer>1</integer></dict></plist>";
        let out = set(source, &path("b"), &Value::Integer(2)).unwrap();
        let map = parse_map(&out);
        assert_eq!(map["a"], Value::Integer(1));
        assert_eq!(map["b"], Value::Integer(2));
    }

    #[test]
    fn set_on_an_empty_document_starts_from_the_empty_dict() {
        let out = set("", &path("db.port"), &Value::Integer(1)).unwrap();
        assert!(out.starts_with(PROLOGUE), "{out}");
        assert_eq!(
            parse_map(&out)["db"].as_map().unwrap()["port"],
            Value::Integer(1)
        );
    }

    #[test]
    fn set_seeds_onto_the_generated_template() {
        let template = PlistAdapter
            .template(&Shape::Object(crate::fixtures::test::test_schema()))
            .unwrap();
        let out = PlistAdapter
            .edit(
                &template,
                FileEdit::Set {
                    path: &path("database.url"),
                    value: &Value::String("pg://x".into()),
                    target: SetTarget::MissingFile,
                },
            )
            .unwrap();
        assert!(out.contains("<!-- Connection string URL. -->"), "{out}");
        assert_eq!(
            parse_map(&out)["database"].as_map().unwrap()["url"],
            Value::String("pg://x".into())
        );
    }

    #[test]
    fn set_writes_non_utc_datetimes_as_strings() {
        let when: Datetime = "2020-05-27T07:32:00-03:00".parse().unwrap();
        let out = set(COMMENTED, &path("when"), &Value::Datetime(when)).unwrap();
        assert!(
            out.contains("<string>2020-05-27T07:32:00-03:00</string>"),
            "{out}"
        );
        let utc: Datetime = "2020-05-27T07:32:00Z".parse().unwrap();
        let out = set(COMMENTED, &path("when"), &Value::Datetime(utc)).unwrap();
        assert!(out.contains("<date>2020-05-27T07:32:00Z</date>"), "{out}");
    }

    #[test]
    fn set_conflicts_are_typed_with_the_shared_wording() {
        let message =
            edit_message(set(COMMENTED, &path("host.x"), &Value::Integer(1)).unwrap_err());
        assert_eq!(
            message,
            "path conflict: existing document has a non-dict value at 'host' (setting 'host.x')"
        );
        let array_root = "<plist><array/></plist>";
        let message = edit_message(set(array_root, &path("a.b"), &Value::Integer(1)).unwrap_err());
        assert_eq!(
            message,
            "path conflict: existing document has a non-dict value at the path before 'a' (setting 'a.b')"
        );
        let message = edit_message(set(array_root, &path("a"), &Value::Integer(1)).unwrap_err());
        assert_eq!(
            message,
            "path conflict: leaf parent is not a dict (setting 'a')"
        );
    }

    #[test]
    fn set_refuses_index_paths_and_text_xml_cannot_carry() {
        let indexed = ConfigPath::new().key("list").index(0);
        let message = edit_message(set(COMMENTED, &indexed, &Value::Integer(1)).unwrap_err());
        assert!(message.contains("array index [0]"), "{message}");

        let message =
            edit_message(set(COMMENTED, &path("host"), &Value::String("a\rb".into())).unwrap_err());
        assert!(message.contains("U+000D"), "{message}");
    }

    #[test]
    fn set_adds_a_root_dict_to_a_document_without_one() {
        for (source, kept) in [
            ("<plist version=\"1.0\"/>", "<plist version=\"1.0\">"),
            (
                "<?xml version=\"1.0\"?>\n<plist>\n</plist>\n",
                "<?xml version=\"1.0\"?>",
            ),
            ("<plist></plist>", "<plist>"),
            ("<!-- only a comment -->", "<!-- only a comment -->"),
        ] {
            let out = set(source, &path("db.port"), &Value::Integer(1)).unwrap();
            assert!(out.starts_with(kept), "{source:?} -> {out}");
            assert_eq!(
                parse_map(&out)["db"].as_map().unwrap()["port"],
                Value::Integer(1),
                "{source:?} -> {out}"
            );
        }
    }

    #[test]
    fn unset_on_a_document_with_no_root_dict_is_a_no_op() {
        for source in ["<plist version=\"1.0\"/>", "<!-- only a comment -->\n"] {
            assert_eq!(unset(source, &path("port")).unwrap(), source);
        }
    }

    #[test]
    fn template_refuses_field_names_xml_cannot_carry() {
        let nested = RtSchema::object("App")
            .nested(
                "a\rb",
                RtSchema::object("Inner").field("x", Field::integer().default(1i64)),
            )
            .build();
        let defaultless = RtSchema::object("App")
            .field("c\rd", Field::string())
            .build();
        for schema in [nested, defaultless] {
            match PlistAdapter.template(&Shape::Object(schema)).unwrap_err() {
                FormatError::Serialize { message, .. } => {
                    assert!(message.contains("U+000D"), "{message}");
                }
                other => panic!("expected a serialize error, got {other:?}"),
            }
        }
    }

    #[test]
    fn unset_on_an_empty_document_returns_it_unchanged() {
        for source in ["", "  \n"] {
            assert_eq!(unset(source, &path("port")).unwrap(), source);
        }
    }

    #[test]
    fn doc_prose_spells_characters_xml_cannot_hold() {
        let schema = RtSchema::object("App")
            .doc("bell\u{7}here")
            .field("a", Field::string().doc("nul\u{0}x").default("v"))
            .build();
        let text = PlistAdapter.template(&Shape::Object(schema)).unwrap();
        assert!(text.contains("<!-- bellU+0007here -->"), "{text}");
        assert!(text.contains("<!-- nulU+0000x -->"), "{text}");
        assert!(!text.chars().any(not_xml_char), "{text:?}");
        assert_eq!(parse_map(&text)["a"], Value::String("v".into()));
        assert_eq!(
            PlistAdapter.display_comment("a\u{1b}b"),
            "<!-- aU+001Bb -->"
        );
    }

    #[test]
    fn a_splice_that_does_not_read_back_is_refused() {
        // The earlier duplicate would resurface after the later one is
        // removed: verification refuses instead of writing it.
        let source = "<plist><dict><key>a</key><integer>1</integer><key>a</key><integer>2</integer></dict></plist>";
        let message = edit_message(unset(source, &path("a")).unwrap_err());
        assert!(message.contains("does not read back"), "{message}");
    }

    #[test]
    fn unset_removes_the_entry_lines_and_keeps_comments() {
        let out = unset(COMMENTED, &path("host")).unwrap();
        assert_eq!(
            out,
            COMMENTED.replace("\t<key>host</key>\n\t<string>old</string>\n", "")
        );
        let out = unset(COMMENTED, &path("db")).unwrap();
        assert!(out.contains("<!-- Database. -->"), "{out}");
        assert!(!parse_map(&out).contains_key("db"));
    }

    #[test]
    fn unset_of_a_missing_path_leaves_the_document_unchanged() {
        assert_eq!(unset(COMMENTED, &path("nope")).unwrap(), COMMENTED);
        assert_eq!(unset(COMMENTED, &path("host.deep")).unwrap(), COMMENTED);
        assert_eq!(unset(COMMENTED, &path("db.nope")).unwrap(), COMMENTED);
    }

    #[test]
    fn unset_inside_a_line_removes_just_the_member() {
        let source = "<plist><dict><key>a</key><integer>1</integer><key>b</key><integer>2</integer></dict></plist>";
        let out = unset(source, &path("a")).unwrap();
        assert_eq!(
            out,
            "<plist><dict><key>b</key><integer>2</integer></dict></plist>"
        );
    }

    #[test]
    fn reindent_leaves_line_breaks_inside_text_alone() {
        let xml = "<array>\n\t<string>a\nb</string>\n\t<key>k\nk</key>\n</array>";
        assert_eq!(
            reindent(xml, "  "),
            "<array>\n  \t<string>a\nb</string>\n  \t<key>k\nk</key>\n  </array>"
        );
    }
}
