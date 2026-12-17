// Imported from aperiodic-io/darkfiber crates/otlp/src/lib.rs @ pr979 (482d63b), Apache-2.0; leader0 storage, route and span_json parts dropped.
//! OTLP traces and logs: the model, protobuf and JSON decode, the protobuf encoder, request
//! bounds and the answers OTLP/HTTP gives.
#![forbid(unsafe_code)]
pub mod encoding;
pub mod grpc;
pub mod json_out;
pub use json_out::{encode_logs_json, encode_spans_json};

/// The GenAI attributes stored as fields of their own (a string's not empty, a count an
/// integer: of another value, the attribute stays among the others), by the field's name.
/// Message content is `Content`'s.
pub const TYPED: [(&str, &str); 7] = [
    ("gen_ai.conversation.id", "conversationId"),
    ("gen_ai.operation.name", "operationName"),
    ("gen_ai.provider.name", "providerName"),
    ("gen_ai.system", "system"),
    ("gen_ai.request.model", "requestModel"),
    ("gen_ai.usage.input_tokens", "inputTokens"),
    ("gen_ai.usage.output_tokens", "outputTokens"),
];
/// How deep values nest in arrays and maps: deeper is refused. (A map is 4 levels of
/// OTLP/JSON, whose parser stops at 128: 16 is where both encodings take the same values.)
pub const MAX_DEPTH: usize = 16;

/// Why a request's bytes are not records.
pub type Bad = &'static str;

/// A record whose ids are not a trace id of 16 bytes and a span id of 8 (a log record's may be
/// none; a span's links' must be): not taken, and named in `partialSuccess` (the request's
/// other records are).
pub const BAD_ID: Bad = "a trace id of other than 16 bytes, or a span id of other than 8";
/// Most records a request holds: past it, 413 (an SDK's batch is 512, a collector's 8,192).
pub const MAX_SPANS: usize = 1 << 14;
/// Most events a span keeps, and most links (an SDK's default, 128): past it, dropped and
/// counted (`droppedEventsCount`, `droppedLinksCount`). Review of #696: each is 2 bytes on the
/// wire and far more stored, and a span of a million took the door to 1.6 GB.
pub const MAX_EVENTS: usize = 128;
/// Most values a request decodes to (attributes, the values in them, events, links): past
/// it, 413. A value is 2 bytes on the wire at least and ~100 decoded, so `MAX_REQUEST` bytes
/// of empty ones were ~800 MB (review of #696); an SDK's batch of 512 spans of 100 attributes
/// is 100K, a collector's of 8,192, 1.6M.
pub const MAX_VALUES: usize = MAX_REQUEST / 8;
pub const TOO_MANY: Bad = "more records than a request may hold";

/// A request's records, and how many it held whose ids were bad (`BAD_ID`).
#[derive(Debug, PartialEq)]
pub struct Decoded<R> {
    pub records: Vec<R>,
    pub bad_ids: u64,
}

impl<R> Decoded<R> {
    /// Takes one more record, or counts a bad one: refused past `MAX_SPANS`.
    fn add(&mut self, s: Result<R, Bad>) -> Result<(), Bad> {
        if self.records.len() + self.bad_ids as usize >= MAX_SPANS {
            return Err(TOO_MANY);
        }
        match s {
            Ok(s) => self.records.push(s),
            Err(BAD_ID) => self.bad_ids += 1,
            Err(why) => return Err(why),
        }
        Ok(())
    }
}

/// An attribute's value (OTLP's `AnyValue`; `Empty` is one with none set).
#[derive(Clone, Debug, Default, PartialEq)]
pub enum Value {
    #[default]
    Empty,
    Str(String),
    Bool(bool),
    Int(i64),
    Double(f64),
    Bytes(Vec<u8>),
    Array(Vec<Value>),
    Map(Vec<(String, Value)>),
}

type Resource = std::sync::Arc<Vec<(String, Value)>>;

/// An instrumentation scope and its schema URL.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Scope {
    pub name: String,
    pub version: String,
    pub attributes: Vec<(String, Value)>,
    pub dropped_attributes: u32,
    pub schema_url: String,
    /// ResourceSpans/ResourceLogs schema, independent of the instrumentation scope.
    pub resource_schema_url: String,
}

/// A span as sent.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Span {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub parent_span_id: Option<[u8; 8]>,
    pub name: String,
    pub kind: i32,
    pub start_ns: u64,
    pub end_ns: u64,
    pub status_code: i32,
    pub status_message: String,
    /// Every one, in the order sent.
    pub attributes: Vec<(String, Value)>,
    /// The attributes its SDK dropped, its own, its events' and its links' together.
    pub dropped_attributes: u32,
    /// Up to `MAX_EVENTS` each, in the order sent; those past it, and those its SDK dropped,
    /// counted.
    pub events: Vec<Event>,
    pub dropped_events: u32,
    pub links: Vec<Link>,
    pub dropped_links: u32,
    /// The trace state and flags as sent.
    pub trace_state: String,
    pub flags: u32,
    /// The instrumentation scope (name, version, attributes, schema URL) as sent.
    pub scope: Scope,
    /// Its resource's attributes (`service.name` among them), as sent: one copy for the spans
    /// of its group.
    pub resource: Resource,
}

/// A span's decoded weight in bytes: its strings, values and fixed share, for the memory budget.
pub fn span_weight(s: &Span) -> usize {
    fn value(v: &Value) -> usize {
        16 + match v {
            Value::Str(s) => s.len(),
            Value::Bytes(b) => b.len(),
            Value::Array(a) => a.iter().map(value).sum(),
            Value::Map(m) => kvs(m),
            _ => 0,
        }
    }
    fn kvs(kv: &[(String, Value)]) -> usize {
        kv.iter().map(|(k, v)| 24 + k.len() + value(v)).sum()
    }
    let events: usize = s
        .events
        .iter()
        .map(|e| 32 + e.name.len() + kvs(&e.attributes))
        .sum();
    let links: usize = s.links.iter().map(|l| 48 + kvs(&l.attributes)).sum();
    160 + s.name.len()
        + s.status_message.len()
        + kvs(&s.attributes)
        + kvs(&s.resource)
        + events
        + links
}

/// A log record's decoded weight in bytes.
pub fn log_weight(l: &Log) -> usize {
    fn value(v: &Value) -> usize {
        16 + match v {
            Value::Str(s) => s.len(),
            Value::Bytes(b) => b.len(),
            Value::Array(a) => a.iter().map(value).sum(),
            Value::Map(m) => kvs(m),
            _ => 0,
        }
    }
    fn kvs(kv: &[(String, Value)]) -> usize {
        kv.iter().map(|(k, v)| 24 + k.len() + value(v)).sum()
    }
    128 + l.severity_text.len()
        + l.event_name.len()
        + value(&l.body)
        + kvs(&l.attributes)
        + kvs(&l.resource)
}

/// A span's event (`Span.Event`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Event {
    pub time_ns: u64,
    pub name: String,
    pub attributes: Vec<(String, Value)>,
}

/// A span's link to another (`Span.Link`).
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Link {
    pub trace_id: [u8; 16],
    pub span_id: [u8; 8],
    pub attributes: Vec<(String, Value)>,
}

/// A log record as sent (`LogRecord`), with the trace and span it was written in, if any.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Log {
    pub time_ns: u64,
    pub observed_ns: u64,
    pub severity_number: i32,
    pub severity_text: String,
    pub event_name: String,
    pub body: Value,
    pub attributes: Vec<(String, Value)>,
    pub dropped_attributes: u32,
    pub trace_id: Option<[u8; 16]>,
    pub span_id: Option<[u8; 8]>,
    pub flags: u32,
    pub scope: Scope,
    pub resource: Resource,
}

/// What `/v1/traces` and `/v1/logs` take: a request is resources of scopes of records, the
/// same field numbers in either.
pub trait Record: Sized + Send + 'static {
    /// OTLP/JSON's names of a request's groups, a group's scopes, and a scope's records.
    const JSON: [&'static str; 3];
    /// `partialSuccess`'s count of those not taken, in OTLP/JSON.
    const REJECTED: &'static str;
    /// It decoded, taking each value it holds of the request's `left` (`MAX_VALUES`).
    fn pb(b: &[u8], left: &mut usize) -> Result<Self, Bad>;
    fn js(v: &Json, left: &mut usize) -> Result<Self, Bad>;
    fn set_resource(&mut self, r: Resource);
    fn set_scope(&mut self, scope: Scope, schema_url: String);
    fn fill_schema(&mut self, schema_url: &str);
    fn attributes(&self) -> &[(String, Value)];
    fn trace(&self) -> Option<[u8; 16]>;
}

impl Record for Span {
    const JSON: [&'static str; 3] = ["resourceSpans", "scopeSpans", "spans"];
    const REJECTED: &'static str = "rejectedSpans";
    fn pb(b: &[u8], left: &mut usize) -> Result<Self, Bad> {
        pb_span(b, left)
    }
    fn js(v: &Json, left: &mut usize) -> Result<Self, Bad> {
        js_span(v, left)
    }
    fn set_resource(&mut self, r: Resource) {
        self.resource = r;
    }
    fn set_scope(&mut self, scope: Scope, schema_url: String) {
        self.scope = Scope {
            schema_url,
            ..scope
        };
    }
    fn fill_schema(&mut self, schema_url: &str) {
        self.scope.resource_schema_url = schema_url.to_owned();
    }
    fn attributes(&self) -> &[(String, Value)] {
        &self.attributes
    }
    fn trace(&self) -> Option<[u8; 16]> {
        Some(self.trace_id)
    }
}

impl Record for Log {
    const JSON: [&'static str; 3] = ["resourceLogs", "scopeLogs", "logRecords"];
    const REJECTED: &'static str = "rejectedLogRecords";
    fn pb(b: &[u8], left: &mut usize) -> Result<Self, Bad> {
        pb_log(b, left)
    }
    fn js(v: &Json, left: &mut usize) -> Result<Self, Bad> {
        js_log(v, left)
    }
    fn set_resource(&mut self, r: Resource) {
        self.resource = r;
    }
    fn set_scope(&mut self, scope: Scope, schema_url: String) {
        self.scope = Scope {
            schema_url,
            ..scope
        };
    }
    fn fill_schema(&mut self, schema_url: &str) {
        self.scope.resource_schema_url = schema_url.to_owned();
    }
    fn attributes(&self) -> &[(String, Value)] {
        &self.attributes
    }
    fn trace(&self) -> Option<[u8; 16]> {
        self.trace_id
    }
}

// ---- protobuf (opentelemetry/proto/collector/{trace,logs}/v1, {trace,logs}/v1, common/v1) ----

/// A field's value, by its wire type (groups, 3 and 4, are refused).
enum Wire<'a> {
    Varint(u64),
    I64(u64),
    Len(&'a [u8]),
    I32(u32),
}

fn varint(b: &mut &[u8]) -> Result<u64, Bad> {
    let (mut x, mut shift) = (0u64, 0);
    loop {
        let (&c, rest) = b.split_first().ok_or("a varint cut short")?;
        *b = rest;
        // (the tenth byte holds the 64th bit alone: it ends the varint, or it is too long)
        if shift == 63 && c > 1 {
            return Err("a varint past 64 bits");
        }
        x |= ((c & 0x7f) as u64) << shift;
        if c < 0x80 {
            return Ok(x);
        }
        shift += 7;
    }
}

fn take<'a>(b: &mut &'a [u8], n: usize) -> Result<&'a [u8], Bad> {
    let (head, rest) = b.split_at_checked(n).ok_or("a field cut short")?;
    *b = rest;
    Ok(head)
}

/// Each field of a message, in order: its number and value.
fn fields<'a>(mut b: &'a [u8]) -> impl Iterator<Item = Result<(u64, Wire<'a>), Bad>> {
    std::iter::from_fn(move || {
        if b.is_empty() {
            return None;
        }
        let mut field = || {
            let tag = varint(&mut b)?;
            let number = tag >> 3;
            if number == 0 || number > (1 << 29) - 1 {
                return Err("a field numbered out of range");
            }
            let w = match tag & 7 {
                0 => Wire::Varint(varint(&mut b)?),
                1 => Wire::I64(u64::from_le_bytes(take(&mut b, 8)?.try_into().unwrap())),
                2 => {
                    let n = usize::try_from(varint(&mut b)?).map_err(|_| "a field cut short")?;
                    Wire::Len(take(&mut b, n)?)
                }
                5 => {
                    let x = u32::from_le_bytes(take(&mut b, 4)?.try_into().unwrap());
                    Wire::I32(x)
                }
                _ => return Err("a wire type OTLP does not use"),
            };
            Ok((number, w))
        };
        let f = field();
        if f.is_err() {
            b = &[]; // (nothing after the error)
        }
        Some(f)
    })
}

const WRONG: Bad = "a field of the wrong wire type";

fn len_of(w: Wire<'_>) -> Result<&[u8], Bad> {
    match w {
        Wire::Len(b) => Ok(b),
        _ => Err(WRONG),
    }
}

fn string(w: Wire<'_>) -> Result<String, Bad> {
    String::from_utf8(len_of(w)?.to_vec()).map_err(|_| "a string that is not UTF-8")
}

fn varint_of(w: Wire<'_>) -> Result<u64, Bad> {
    match w {
        Wire::Varint(x) => Ok(x),
        _ => Err(WRONG),
    }
}

/// A `uint32` count: the low 32 bits of its varint, as protobuf reads one.
fn count(w: Wire<'_>) -> Result<u32, Bad> {
    varint_of(w).map(|x| x as u32)
}

fn fixed64(w: Wire<'_>) -> Result<u64, Bad> {
    match w {
        Wire::I64(x) => Ok(x),
        _ => Err(WRONG),
    }
}

fn fixed32(w: Wire<'_>) -> Result<u32, Bad> {
    match w {
        Wire::I32(x) => Ok(x),
        _ => Err(WRONG),
    }
}

fn id<const N: usize>(b: &[u8]) -> Result<[u8; N], Bad> {
    b.try_into().map_err(|_| BAD_ID)
}

/// An id that may be none (empty, or all zeros: OTLP's none): a log record's, a parent's.
fn maybe_id<const N: usize>(b: &[u8]) -> Result<Option<[u8; N]>, Bad> {
    Ok(nonzero((!b.is_empty()).then(|| id(b)).transpose()?))
}

/// An id of all zeros is none (review of #696: no `traces/000…` stream).
fn nonzero<const N: usize>(id: Option<[u8; N]>) -> Option<[u8; N]> {
    id.filter(|i| *i != [0; N])
}

/// Takes one of a request's `MAX_VALUES` values: past them, `TOO_LARGE`.
fn charge(left: &mut usize) -> Result<(), Bad> {
    *left = left.checked_sub(1).ok_or(TOO_LARGE)?;
    Ok(())
}

/// The records of an `Export{Trace,Logs}ServiceRequest`.
pub fn decode_protobuf<R: Record>(b: &[u8]) -> Result<Decoded<R>, Bad> {
    let mut out = Decoded {
        records: vec![],
        bad_ids: 0,
    };
    let (mut budget, mut left) = (0, MAX_VALUES);
    for f in fields(b) {
        if let (1, w) = f? {
            // Resource{Spans,Logs}: its resource (1), scope groups (2), schema url (3)
            let (from, mut resource, mut bytes, mut rs_schema) =
                (out.records.len(), vec![], 0, String::new());
            for f in fields(len_of(w)?) {
                match f? {
                    (1, w) => {
                        let r = len_of(w)?;
                        bytes += r.len();
                        for f in fields(r) {
                            if let (1, w) = f? {
                                resource.push(pb_kv(len_of(w)?, 0, &mut left)?);
                            }
                        }
                    }
                    (2, w) => {
                        // Scope{Spans,Logs}: scope (1), records (2), schema url (3)
                        let scope_from = out.records.len();
                        let mut scope = Scope::default();
                        let mut schema = String::new();
                        for f in fields(len_of(w)?) {
                            match f? {
                                (1, w) => {
                                    for f in fields(len_of(w)?) {
                                        match f? {
                                            (1, w) => scope.name = string(w)?,
                                            (2, w) => scope.version = string(w)?,
                                            (3, w) => scope.attributes.push(pb_kv(
                                                len_of(w)?,
                                                0,
                                                &mut left,
                                            )?),
                                            (4, w) => {
                                                scope.dropped_attributes = scope
                                                    .dropped_attributes
                                                    .saturating_add(count(w)?)
                                            }
                                            _ => {}
                                        }
                                    }
                                }
                                (2, w) => out.add(R::pb(len_of(w)?, &mut left))?,
                                (3, w) => schema = string(w)?,
                                _ => {}
                            }
                        }
                        for r in &mut out.records[scope_from..] {
                            r.set_scope(scope.clone(), schema.clone());
                        }
                    }
                    (3, w) => rs_schema = string(w)?,
                    _ => {}
                }
            }
            if !rs_schema.is_empty() {
                for r in &mut out.records[from..] {
                    r.fill_schema(&rs_schema);
                }
            }
            share(&mut out.records[from..], resource, bytes, &mut budget)?;
        }
    }
    Ok(out)
}

/// A group's resource (`bytes` of the request) on each of its records, one copy shared,
/// counted against `MAX_RESOURCES` as it is stored with each.
fn share<R: Record>(
    records: &mut [R],
    resource: Vec<(String, Value)>,
    bytes: usize,
    budget: &mut usize,
) -> Result<(), Bad> {
    *budget = budget.saturating_add(bytes.saturating_mul(records.len()));
    if *budget > MAX_RESOURCES {
        return Err(RESOURCE_TOO_LARGE);
    }
    let resource = std::sync::Arc::new(resource);
    records
        .iter_mut()
        .for_each(|s| s.set_resource(resource.clone()));
    Ok(())
}

/// Attributes (`KeyValue`s) as they come, one at a time.
fn pb_attribute(w: Wire<'_>, to: &mut Vec<(String, Value)>, left: &mut usize) -> Result<(), Bad> {
    to.push(pb_kv(len_of(w)?, 0, left)?);
    Ok(())
}

fn pb_span(b: &[u8], left: &mut usize) -> Result<Span, Bad> {
    let (mut trace, mut span, mut parent): (&[u8], &[u8], &[u8]) = (&[], &[], &[]);
    let (mut s, mut bad_link) = (Span::default(), false);
    for f in fields(b) {
        match f? {
            (1, w) => trace = len_of(w)?,
            (2, w) => span = len_of(w)?,
            (3, w) => s.trace_state = string(w)?,
            (4, w) => parent = len_of(w)?,
            (5, w) => s.name = string(w)?,
            (6, w) => s.kind = varint_of(w)? as i32,
            (7, w) => s.start_ns = fixed64(w)?,
            (8, w) => s.end_ns = fixed64(w)?,
            (9, w) => pb_attribute(w, &mut s.attributes, left)?,
            (10, w) => s.dropped_attributes = s.dropped_attributes.saturating_add(count(w)?),
            (11, _) if s.events.len() == MAX_EVENTS => {
                s.dropped_events = s.dropped_events.saturating_add(1)
            }
            (11, w) => {
                // Event: its time (1), name (2), attributes (3), those dropped (4)
                charge(left)?;
                let mut e = Event::default();
                for f in fields(len_of(w)?) {
                    match f? {
                        (1, w) => e.time_ns = fixed64(w)?,
                        (2, w) => e.name = string(w)?,
                        (3, w) => pb_attribute(w, &mut e.attributes, left)?,
                        (4, w) => {
                            s.dropped_attributes = s.dropped_attributes.saturating_add(count(w)?)
                        }
                        _ => {}
                    }
                }
                s.events.push(e);
            }
            (12, w) => s.dropped_events = s.dropped_events.saturating_add(count(w)?),
            (13, _) if s.links.len() == MAX_EVENTS => {
                s.dropped_links = s.dropped_links.saturating_add(1)
            }
            (13, w) => {
                // Link: its trace id (1), span id (2), attributes (4), those dropped (5)
                charge(left)?;
                let (mut trace, mut span): (&[u8], &[u8]) = (&[], &[]);
                let mut attributes = vec![];
                for f in fields(len_of(w)?) {
                    match f? {
                        (1, w) => trace = len_of(w)?,
                        (2, w) => span = len_of(w)?,
                        (4, w) => pb_attribute(w, &mut attributes, left)?,
                        (5, w) => {
                            s.dropped_attributes = s.dropped_attributes.saturating_add(count(w)?)
                        }
                        _ => {}
                    }
                }
                // (a link of bad ids is the span's: not taken, the others' errors still said)
                bad_link |= trace.len() != 16 || span.len() != 8;
                s.links.push(Link {
                    trace_id: id(trace).unwrap_or_default(),
                    span_id: id(span).unwrap_or_default(),
                    attributes,
                });
            }
            (14, w) => s.dropped_links = s.dropped_links.saturating_add(count(w)?),
            (16, w) => s.flags = fixed32(w)?,
            (15, w) => {
                for f in fields(len_of(w)?) {
                    match f? {
                        (2, w) => s.status_message = string(w)?,
                        (3, w) => s.status_code = varint_of(w)? as i32,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    (s.trace_id, s.span_id) = (id(trace)?, id(span)?);
    s.parent_span_id = maybe_id(parent)?;
    if bad_link {
        return Err(BAD_ID);
    }
    Ok(s)
}

fn pb_log(b: &[u8], left: &mut usize) -> Result<Log, Bad> {
    let (mut trace, mut span): (&[u8], &[u8]) = (&[], &[]);
    let mut l = Log::default();
    for f in fields(b) {
        match f? {
            (1, w) => l.time_ns = fixed64(w)?,
            (2, w) => l.severity_number = varint_of(w)? as i32,
            (3, w) => l.severity_text = string(w)?,
            (5, w) => l.body = pb_value(len_of(w)?, 0, left)?,
            (6, w) => pb_attribute(w, &mut l.attributes, left)?,
            (7, w) => l.dropped_attributes = l.dropped_attributes.saturating_add(count(w)?),
            (8, w) => l.flags = fixed32(w)?,
            (9, w) => trace = len_of(w)?,
            (10, w) => span = len_of(w)?,
            (11, w) => l.observed_ns = fixed64(w)?,
            (12, w) => l.event_name = string(w)?,
            _ => {}
        }
    }
    (l.trace_id, l.span_id) = (maybe_id(trace)?, maybe_id(span)?);
    Ok(l)
}

fn pb_kv(b: &[u8], depth: usize, left: &mut usize) -> Result<(String, Value), Bad> {
    charge(left)?;
    let (mut k, mut v) = (String::new(), Value::Empty);
    for f in fields(b) {
        match f? {
            (1, w) => k = string(w)?,
            (2, w) => v = pb_value(len_of(w)?, depth, left)?,
            _ => {}
        }
    }
    Ok((k, v))
}

fn pb_value(b: &[u8], depth: usize, left: &mut usize) -> Result<Value, Bad> {
    if depth > MAX_DEPTH {
        return Err(DEEP);
    }
    let mut v = Value::Empty;
    for f in fields(b) {
        v = match f? {
            (1, w) => Value::Str(string(w)?),
            (2, w) => Value::Bool(varint_of(w)? != 0),
            (3, w) => Value::Int(varint_of(w)? as i64),
            (4, w) => Value::Double(f64::from_bits(fixed64(w)?)),
            (5, w) => {
                let mut a = vec![];
                for f in fields(len_of(w)?) {
                    if let (1, w) = f? {
                        charge(left)?;
                        a.push(pb_value(len_of(w)?, depth + 1, left)?);
                    }
                }
                Value::Array(a)
            }
            (6, w) => {
                let mut m = vec![];
                for f in fields(len_of(w)?) {
                    if let (1, w) = f? {
                        m.push(pb_kv(len_of(w)?, depth + 1, left)?);
                    }
                }
                Value::Map(m)
            }
            (7, w) => Value::Bytes(len_of(w)?.to_vec()),
            _ => continue,
        };
    }
    Ok(v)
}

const DEEP: Bad = "a value nested too deep";

// ---- JSON (OTLP/JSON: protobuf's JSON, with hex ids and integer enums) ----

type Json = serde_json::Value;
use serde::de::DeserializeSeed as _;

/// `v[key]` as a list: absent or null is none.
fn list<'a>(v: &'a Json, key: &str) -> Result<&'a [Json], Bad> {
    match v.get(key) {
        None | Some(Json::Null) => Ok(&[]),
        Some(Json::Array(a)) => Ok(a),
        Some(_) => Err("a list that is not one"),
    }
}

fn text<'a>(v: &'a Json, key: &str) -> Result<&'a str, Bad> {
    match v.get(key) {
        None | Some(Json::Null) => Ok(""),
        Some(Json::String(s)) => Ok(s),
        Some(_) => Err("a string that is not one"),
    }
}

/// A 64-bit number, as a number or a string.
fn number<T: TryFrom<i64> + TryFrom<u64> + std::str::FromStr>(
    v: &Json,
    key: &str,
) -> Result<Option<T>, Bad> {
    const NOT: Bad = "a number that is not one, or out of range";
    let n = match v.get(key) {
        None | Some(Json::Null) => return Ok(None),
        Some(Json::String(s)) => s.parse().ok(),
        Some(Json::Number(n)) => match (n.as_u64(), n.as_i64()) {
            (Some(u), _) => T::try_from(u).ok(),
            (_, Some(i)) => T::try_from(i).ok(),
            _ => None,
        },
        Some(_) => None,
    };
    n.ok_or(NOT).map(Some)
}

fn hex_id<const N: usize>(v: &Json, key: &str) -> Result<Option<[u8; N]>, Bad> {
    let s = text(v, key)?;
    if s.is_empty() {
        return Ok(None);
    }
    let b = s.as_bytes();
    // (hex digits alone: `from_str_radix` takes a sign, "+f")
    if b.len() != 2 * N || !b.iter().all(u8::is_ascii_hexdigit) {
        return Err(BAD_ID);
    }
    let mut out = [0u8; N];
    for (o, pair) in out.iter_mut().zip(b.chunks(2)) {
        let pair = std::str::from_utf8(pair).expect("hex digits");
        *o = u8::from_str_radix(pair, 16).expect("hex digits");
    }
    Ok(Some(out))
}

/// The records of an `Export{Trace,Logs}ServiceRequest` in OTLP/JSON.
/// The most JSON tree nodes a request may hold before its tree is built: four per OTLP value
/// (the wrapper objects, keys and containers). Enough for a request of `MAX_VALUES` attributes;
/// a tiny document of millions of values is refused before `serde_json` allocates it.
const MAX_JSON_NODES: usize = MAX_VALUES * 4;
/// How deep a JSON document may nest before the tree is built (each OTLP map is ~3 JSON levels;
/// this allows `MAX_DEPTH` maps while stopping a nesting bomb before serde_json's own limit).
const MAX_JSON_LEVEL: usize = 128;

/// What `serde_json::Value` costs on a 64-bit target, charged by the pre-scan so that the
/// estimate bounds the real tree (proved by `tests/json_estimate.rs`, which measures peak live bytes).
mod cost {
    /// Every node: `size_of::<serde_json::Value>()`.
    pub const NODE: usize = 32;
    /// An object's first `BTreeMap` leaf.
    pub const MAP_LEAF: usize = 768;
    /// Every object member: its key `String` (24) and its `Value` (32) in a `BTreeMap` leaf, which
    /// splits at half full: a leaf is ~630 bytes for 5 to 11 members (up to ~126 each), and the
    /// internal nodes above add the rest.
    pub const MEMBER: usize = 160;
    /// Every array element, extra: `Vec` growth doubles its capacity (up to 2 slots per element),
    /// and a realloc holds old and new at once (1.5x): 96 bytes of slots per element in the worst
    /// case, 32 of them the node's own.
    pub const ELEMENT: usize = 64;
    /// A non-empty array's first allocation: `Vec` starts at 4 slots of 32 bytes.
    pub const SEQ_MIN: usize = 128;
    /// A string's or key's bytes on the heap, rounded up to 8.
    pub const fn text(len: usize) -> usize {
        len.div_ceil(8) * 8
    }
}

struct Prep {
    nodes: usize,
    bytes: usize,
    /// The largest scratch buffer `serde_json` needs for one string (it decodes escapes into a
    /// `Vec` that grows by doubling, then copies): live only while that string is parsed.
    scratch: usize,
    max_nodes: usize,
    max_level: usize,
    deep: bool,
}

impl Prep {
    /// Counts a node at `level` and charges it `extra` bytes on top of the node's own.
    fn charge(&mut self, level: usize, extra: usize) -> Result<(), Bad> {
        if level > self.max_level {
            self.deep = true;
            return Err(DEEP);
        }
        self.nodes += 1;
        if self.nodes > self.max_nodes {
            return Err(TOO_LARGE);
        }
        self.bytes = self.bytes.saturating_add(cost::NODE.saturating_add(extra));
        Ok(())
    }
    /// Charges `extra` bytes with no node of its own (a member's key, an element's slack).
    fn text(&mut self, len: usize) {
        self.scratch = self.scratch.max(len.saturating_mul(3));
    }
    fn add(&mut self, extra: usize) {
        self.bytes = self.bytes.saturating_add(extra);
    }
}

struct Scan<'a> {
    p: &'a mut Prep,
    level: usize,
}

struct ScanKey<'a> {
    p: &'a mut Prep,
}

impl<'de> serde::de::DeserializeSeed<'de> for ScanKey<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_str(KeyVisitor { p: self.p })
    }
}

struct KeyVisitor<'a> {
    p: &'a mut Prep,
}
impl serde::de::Visitor<'_> for KeyVisitor<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON key")
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        // (the member's own 56 bytes are charged with it; this is the key's heap)
        self.p.add(cost::text(v.len()));
        self.p.text(v.len());
        Ok(())
    }
}

impl<'de> serde::de::DeserializeSeed<'de> for Scan<'_> {
    type Value = ();
    fn deserialize<D: serde::Deserializer<'de>>(self, d: D) -> Result<(), D::Error> {
        d.deserialize_any(self)
    }
}

impl<'de> serde::de::Visitor<'de> for Scan<'_> {
    type Value = ();
    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("a JSON value")
    }
    fn visit_bool<E: serde::de::Error>(self, _: bool) -> Result<(), E> {
        self.p.charge(self.level, 0).map_err(E::custom)
    }
    fn visit_i64<E: serde::de::Error>(self, _: i64) -> Result<(), E> {
        self.p.charge(self.level, 0).map_err(E::custom)
    }
    fn visit_u64<E: serde::de::Error>(self, _: u64) -> Result<(), E> {
        self.p.charge(self.level, 0).map_err(E::custom)
    }
    fn visit_f64<E: serde::de::Error>(self, _: f64) -> Result<(), E> {
        self.p.charge(self.level, 0).map_err(E::custom)
    }
    fn visit_str<E: serde::de::Error>(self, v: &str) -> Result<(), E> {
        self.p.text(v.len());
        (self.p.charge(self.level, cost::text(v.len()))).map_err(E::custom)
    }
    fn visit_unit<E: serde::de::Error>(self) -> Result<(), E> {
        self.p.charge(self.level, 0).map_err(E::custom)
    }
    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
        self.p
            .charge(self.level, 0)
            .map_err(serde::de::Error::custom)?;
        let mut first = true;
        while seq
            .next_element_seed(Scan {
                p: &mut *self.p,
                level: self.level + 1,
            })?
            .is_some()
        {
            if std::mem::take(&mut first) {
                self.p.add(cost::SEQ_MIN);
            }
            self.p.add(cost::ELEMENT);
        }
        Ok(())
    }
    fn visit_map<A: serde::de::MapAccess<'de>>(self, mut map: A) -> Result<(), A::Error> {
        self.p
            .charge(self.level, 0)
            .map_err(serde::de::Error::custom)?;
        let mut first = true;
        while map.next_key_seed(ScanKey { p: &mut *self.p })?.is_some() {
            if std::mem::take(&mut first) {
                self.p.add(cost::MAP_LEAF);
            }
            self.p.add(cost::MEMBER);
            map.next_value_seed(Scan {
                p: &mut *self.p,
                level: self.level + 1,
            })?;
        }
        Ok(())
    }
}

/// A streaming pre-pass over OTLP/JSON: counts nodes, checks depth and estimates the decoded
/// tree size before `serde_json` allocates it. Returns that estimate in bytes.
pub fn json_estimate(b: &[u8]) -> Result<usize, Bad> {
    let mut p = Prep {
        nodes: 0,
        bytes: 0,
        scratch: 0,
        max_nodes: MAX_JSON_NODES,
        max_level: MAX_JSON_LEVEL,
        deep: false,
    };
    let mut de = serde_json::Deserializer::from_slice(b);
    let parsed = Scan {
        p: &mut p,
        level: 0,
    }
    .deserialize(&mut de);
    if parsed.is_err() {
        if p.deep {
            return Err(DEEP);
        }
        if p.nodes > p.max_nodes {
            return Err(TOO_LARGE);
        }
        return Err("not JSON");
    }
    de.end().map_err(|_| "not JSON")?;
    Ok(p.bytes.saturating_add(p.scratch))
}

pub fn decode_json<R: Record>(b: &[u8]) -> Result<Decoded<R>, Bad> {
    let _ = json_estimate(b)?;
    let v: Json = serde_json::from_slice(b).map_err(|_| "not JSON")?;
    if !v.is_object() {
        return Err("not an object");
    }
    let mut out = Decoded {
        records: vec![],
        bad_ids: 0,
    };
    let [groups, scopes, records] = R::JSON;
    let (mut budget, mut left) = (0, MAX_VALUES);
    for rs in list(&v, groups)? {
        let from = out.records.len();
        let rs_schema = text(rs, "schemaUrl")?.to_string();
        for ss in list(rs, scopes)? {
            let scope_from = out.records.len();
            for s in list(ss, records)? {
                out.add(R::js(s, &mut left))?;
            }
            let mut scope = match ss.get("scope").filter(|s| !s.is_null()) {
                Some(sc) => Scope {
                    name: text(sc, "name")?.into(),
                    version: text(sc, "version")?.into(),
                    attributes: js_attributes(sc, &mut left)?,
                    dropped_attributes: js_dropped(sc)?,
                    ..Scope::default()
                },
                None => Scope::default(),
            };
            scope.resource_schema_url = rs_schema.clone();
            scope.schema_url = text(ss, "schemaUrl")?.to_owned();
            for r in &mut out.records[scope_from..] {
                r.set_scope(scope.clone(), scope.schema_url.clone());
            }
        }
        let (resource, bytes) = match rs.get("resource").filter(|r| !r.is_null()) {
            Some(r) => (js_attributes(r, &mut left)?, r.to_string().len()),
            None => (vec![], 0),
        };
        share(&mut out.records[from..], resource, bytes, &mut budget)?;
    }
    Ok(out)
}

fn js_attributes(v: &Json, left: &mut usize) -> Result<Vec<(String, Value)>, Bad> {
    (list(v, "attributes")?.iter())
        .map(|kv| js_kv(kv, 0, left))
        .collect()
}

/// `droppedAttributesCount`, a `uint32` (0 if none).
fn js_dropped(v: &Json) -> Result<u32, Bad> {
    Ok(number(v, "droppedAttributesCount")?.unwrap_or(0))
}

fn js_span(v: &Json, left: &mut usize) -> Result<Span, Bad> {
    let missing = || BAD_ID;
    let mut s = Span {
        trace_id: hex_id(v, "traceId")?.ok_or_else(missing)?,
        span_id: hex_id(v, "spanId")?.ok_or_else(missing)?,
        parent_span_id: nonzero(hex_id(v, "parentSpanId")?),
        name: text(v, "name")?.into(),
        kind: number(v, "kind")?.unwrap_or(0),
        start_ns: number(v, "startTimeUnixNano")?.unwrap_or(0),
        end_ns: number(v, "endTimeUnixNano")?.unwrap_or(0),
        attributes: js_attributes(v, left)?,
        dropped_attributes: js_dropped(v)?,
        dropped_events: number(v, "droppedEventsCount")?.unwrap_or(0),
        dropped_links: number(v, "droppedLinksCount")?.unwrap_or(0),
        trace_state: text(v, "traceState")?.into(),
        flags: number(v, "flags")?.unwrap_or(0),
        ..Span::default()
    };
    if let Some(st) = v.get("status").filter(|s| !s.is_null()) {
        s.status_code = number(st, "code")?.unwrap_or(0);
        s.status_message = text(st, "message")?.into();
    }
    for e in list(v, "events")? {
        if s.events.len() == MAX_EVENTS {
            s.dropped_events = s.dropped_events.saturating_add(1);
            continue;
        }
        charge(left)?;
        s.dropped_attributes = s.dropped_attributes.saturating_add(js_dropped(e)?);
        s.events.push(Event {
            time_ns: number(e, "timeUnixNano")?.unwrap_or(0),
            name: text(e, "name")?.into(),
            attributes: js_attributes(e, left)?,
        });
    }
    for l in list(v, "links")? {
        if s.links.len() == MAX_EVENTS {
            s.dropped_links = s.dropped_links.saturating_add(1);
            continue;
        }
        charge(left)?;
        s.dropped_attributes = s.dropped_attributes.saturating_add(js_dropped(l)?);
        s.links.push(Link {
            trace_id: hex_id(l, "traceId")?.ok_or_else(missing)?,
            span_id: hex_id(l, "spanId")?.ok_or_else(missing)?,
            attributes: js_attributes(l, left)?,
        });
    }
    Ok(s)
}

fn js_log(v: &Json, left: &mut usize) -> Result<Log, Bad> {
    let body = match v.get("body") {
        None | Some(Json::Null) => Value::Empty,
        Some(b) => js_value(b, 0, left)?,
    };
    Ok(Log {
        time_ns: number(v, "timeUnixNano")?.unwrap_or(0),
        observed_ns: number(v, "observedTimeUnixNano")?.unwrap_or(0),
        severity_number: number(v, "severityNumber")?.unwrap_or(0),
        severity_text: text(v, "severityText")?.into(),
        event_name: text(v, "eventName")?.into(),
        body,
        attributes: js_attributes(v, left)?,
        dropped_attributes: js_dropped(v)?,
        trace_id: nonzero(hex_id(v, "traceId")?),
        span_id: nonzero(hex_id(v, "spanId")?),
        flags: number(v, "flags")?.unwrap_or(0),
        resource: Default::default(),
        ..Log::default()
    })
}

fn js_kv(v: &Json, depth: usize, left: &mut usize) -> Result<(String, Value), Bad> {
    charge(left)?;
    let k = text(v, "key")?.to_string();
    match v.get("value") {
        None | Some(Json::Null) => Ok((k, Value::Empty)),
        Some(x) => Ok((k, js_value(x, depth, left)?)),
    }
}

fn js_value(v: &Json, depth: usize, left: &mut usize) -> Result<Value, Bad> {
    if depth > MAX_DEPTH {
        return Err(DEEP);
    }
    let Json::Object(o) = v else {
        return Err("a value that is not an object");
    };
    let some = |k: &str| o.get(k).filter(|x| !x.is_null());
    let x = if let Some(s) = some("stringValue") {
        Value::Str(s.as_str().ok_or("a string that is not one")?.into())
    } else if let Some(b) = some("boolValue") {
        Value::Bool(b.as_bool().ok_or("a bool that is not one")?)
    } else if some("intValue").is_some() {
        Value::Int(number(v, "intValue")?.unwrap_or(0))
    } else if let Some(d) = some("doubleValue") {
        Value::Double(d.as_f64().ok_or("a double that is not one")?)
    } else if let Some(a) = some("arrayValue") {
        let values = list(a, "values")?.iter();
        Value::Array(
            values
                .map(|x| {
                    charge(left)?;
                    js_value(x, depth + 1, left)
                })
                .collect::<Result<_, _>>()?,
        )
    } else if let Some(m) = some("kvlistValue") {
        let values = list(m, "values")?.iter();
        Value::Map(
            values
                .map(|x| js_kv(x, depth + 1, left))
                .collect::<Result<_, _>>()?,
        )
    } else if let Some(b) = some("bytesValue") {
        use base64::Engine;
        let b = b.as_str().ok_or("bytes that are not a string")?;
        let b = base64::engine::general_purpose::STANDARD.decode(b);
        Value::Bytes(b.map_err(|_| "bytes that are not base64")?)
    } else {
        Value::Empty
    };
    Ok(x)
}

// ---- the route ----

/// Most bytes of a request, as sent and inflated: past it, 413 (a collector's default is
/// 20 MiB; an SDK's batch of 512 spans is far below).
pub const MAX_REQUEST: usize = 16 << 20;
pub const TOO_LARGE: Bad = "a request inflated past its bound";
/// The bytes a request's resources may come to on their spans, each stored with every span of
/// its group (review of #693: one large resource on many spans).
pub const MAX_RESOURCES: usize = 4 * MAX_REQUEST;
pub const RESOURCE_TOO_LARGE: Bad = "a resource repeated on its spans past its bound";
/// Spans the door remembers it stored, a tenant (`Spans`): about 24 bytes each.
pub const SEEN: usize = 1 << 16;
/// How long a request's spans are stored for: past it, between two spans, 503 for the rest
/// (each append has its own deadline: `Config::append_deadline_ms`).
pub const STORE_FOR: std::time::Duration = std::time::Duration::from_secs(30);

/// `b` inflated from gzip, `most` bytes at most.
pub fn gunzip(b: &[u8], most: usize) -> Result<Vec<u8>, Bad> {
    use std::io::Read;
    let mut out = vec![];
    // (every member: a body of several, `cat a.gz b.gz`, is one gzip stream to HTTP)
    let mut z = flate2::read::MultiGzDecoder::new(b).take(most as u64 + 1);
    z.read_to_end(&mut out)
        .map_err(|_| "a body that is not gzip")?;
    if out.len() > most {
        return Err(TOO_LARGE);
    }
    Ok(out)
}

// ---- writing what `decode_protobuf` reads (the route streams' events, the router's sends) ----
fn put_varint(mut x: u64, out: &mut Vec<u8>) {
    while x >= 0x80 {
        out.push(x as u8 | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

fn put_tag(field: u32, wire: u8, out: &mut Vec<u8>) {
    put_varint(((field as u64) << 3) | wire as u64, out);
}

fn put_len(field: u32, b: &[u8], out: &mut Vec<u8>) {
    put_tag(field, 2, out);
    put_varint(b.len() as u64, out);
    out.extend_from_slice(b);
}

fn put_u64(field: u32, x: u64, out: &mut Vec<u8>) {
    put_tag(field, 0, out);
    put_varint(x, out);
}

fn put_fixed64(field: u32, x: u64, out: &mut Vec<u8>) {
    put_tag(field, 1, out);
    out.extend_from_slice(&x.to_le_bytes());
}

fn encode_value(v: &Value) -> Vec<u8> {
    let mut o = vec![];
    match v {
        Value::Empty => {}
        Value::Str(s) => put_len(1, s.as_bytes(), &mut o),
        Value::Bool(b) => put_u64(2, *b as u64, &mut o),
        Value::Int(i) => put_u64(3, *i as u64, &mut o),
        Value::Double(d) => put_fixed64(4, d.to_bits(), &mut o),
        Value::Array(a) => {
            let mut inner = vec![];
            a.iter()
                .for_each(|v| put_len(1, &encode_value(v), &mut inner));
            put_len(5, &inner, &mut o);
        }
        Value::Map(m) => put_len(6, &encode_attributes(1, m), &mut o),
        Value::Bytes(b) => put_len(7, b, &mut o),
    }
    o
}

/// `kv` as `KeyValue`s, each as field `field`.
fn encode_attributes(field: u32, kv: &[(String, Value)]) -> Vec<u8> {
    let mut o = vec![];
    for (k, v) in kv {
        let mut x = vec![];
        put_len(1, k.as_bytes(), &mut x);
        put_len(2, &encode_value(v), &mut x);
        put_len(field, &x, &mut o);
    }
    o
}

fn encode_span(s: &Span) -> Vec<u8> {
    let mut o = vec![];
    put_len(1, &s.trace_id, &mut o);
    put_len(2, &s.span_id, &mut o);
    if !s.trace_state.is_empty() {
        put_len(3, s.trace_state.as_bytes(), &mut o);
    }
    if let Some(p) = s.parent_span_id {
        put_len(4, &p, &mut o);
    }
    put_len(5, s.name.as_bytes(), &mut o);
    put_u64(6, s.kind as i64 as u64, &mut o);
    put_fixed64(7, s.start_ns, &mut o);
    put_fixed64(8, s.end_ns, &mut o);
    o.extend(encode_attributes(9, &s.attributes));
    // (its events' and links' dropped attributes are counted in the span's: the door adds
    // them up when it reads them)
    put_u64(10, s.dropped_attributes as u64, &mut o);
    for e in &s.events {
        let mut x = vec![];
        put_fixed64(1, e.time_ns, &mut x);
        put_len(2, e.name.as_bytes(), &mut x);
        x.extend(encode_attributes(3, &e.attributes));
        put_len(11, &x, &mut o);
    }
    put_u64(12, s.dropped_events as u64, &mut o);
    for l in &s.links {
        let mut x = vec![];
        put_len(1, &l.trace_id, &mut x);
        put_len(2, &l.span_id, &mut x);
        x.extend(encode_attributes(4, &l.attributes));
        put_len(13, &x, &mut o);
    }
    put_u64(14, s.dropped_links as u64, &mut o);
    let mut status = vec![];
    put_len(2, s.status_message.as_bytes(), &mut status);
    put_u64(3, s.status_code as i64 as u64, &mut status);
    put_len(15, &status, &mut o);
    put_tag(16, 5, &mut o);
    o.extend_from_slice(&s.flags.to_le_bytes());
    o
}

fn encode_scope(scope: &Scope) -> Vec<u8> {
    let mut o = vec![];
    if !scope.name.is_empty() {
        put_len(1, scope.name.as_bytes(), &mut o);
    }
    if !scope.version.is_empty() {
        put_len(2, scope.version.as_bytes(), &mut o);
    }
    o.extend(encode_attributes(3, &scope.attributes));
    if scope.dropped_attributes > 0 {
        put_u64(4, scope.dropped_attributes as u64, &mut o);
    }
    o
}

type SpanGroup<'a> = (&'a Scope, &'a Resource, Vec<&'a Span>);
type LogGroup<'a> = (&'a Scope, &'a Resource, Vec<&'a Log>);

/// Two spans' resources are the same one: the same allocation, or equal.
fn same_resource(a: &Resource, b: &Resource) -> bool {
    std::sync::Arc::ptr_eq(a, b) || a == b
}

/// Where in `groups` a record of `scope` and `resource` goes: the last group first (records
/// mostly arrive grouped), then the others in order.
fn group_of<T>(
    groups: &[(&Scope, &Resource, T)],
    scope: &Scope,
    resource: &Resource,
) -> Option<usize> {
    let is = |g: &(&Scope, &Resource, T)| g.0 == scope && same_resource(g.1, resource);
    match groups.last() {
        Some(g) if is(g) => Some(groups.len() - 1),
        _ => groups.iter().position(is),
    }
}

/// Groups spans by resource and scope (its schema URL and dropped count included), in the
/// order each group is first seen. A batch that interleaves groups (A, B, A) is therefore
/// encoded reordered (A, A, B): OTLP has no order across spans, and a trace's spans are
/// matched by id. The search is O(n * groups) at worst, O(n) for spans that arrive grouped.
fn span_groups(spans: &[Span]) -> Vec<SpanGroup<'_>> {
    let mut groups: Vec<SpanGroup<'_>> = vec![];
    for s in spans {
        match group_of(&groups, &s.scope, &s.resource) {
            Some(i) => groups[i].2.push(s),
            None => groups.push((&s.scope, &s.resource, vec![s])),
        }
    }
    groups
}

/// `logs` as an OTLP `ExportLogsServiceRequest`, one resource logs per resource and scope, in
/// the order each is first seen (reordered as `span_groups` says).
pub fn encode_logs(logs: &[Log]) -> Vec<u8> {
    let mut out = vec![];
    let mut groups: Vec<LogGroup<'_>> = vec![];
    for l in logs {
        match group_of(&groups, &l.scope, &l.resource) {
            Some(i) => groups[i].2.push(l),
            None => groups.push((&l.scope, &l.resource, vec![l])),
        }
    }
    for (scope_meta, resource, logs) in groups {
        let schema = scope_meta.schema_url.as_str();
        let mut scope = vec![];
        let sc = encode_scope(scope_meta);
        if !sc.is_empty() {
            put_len(1, &sc, &mut scope);
        }
        for l in logs {
            let mut r = vec![];
            put_fixed64(1, l.time_ns, &mut r);
            put_u64(2, l.severity_number as i64 as u64, &mut r);
            put_len(3, l.severity_text.as_bytes(), &mut r);
            put_len(5, &encode_value(&l.body), &mut r);
            r.extend(encode_attributes(6, &l.attributes));
            put_u64(7, l.dropped_attributes as u64, &mut r);
            put_tag(8, 5, &mut r);
            r.extend_from_slice(&l.flags.to_le_bytes());
            if let Some(t) = l.trace_id {
                put_len(9, &t, &mut r);
            }
            if let Some(s) = l.span_id {
                put_len(10, &s, &mut r);
            }
            put_fixed64(11, l.observed_ns, &mut r);
            put_len(12, l.event_name.as_bytes(), &mut r);
            put_len(2, &r, &mut scope);
        }
        if !schema.is_empty() {
            put_len(3, schema.as_bytes(), &mut scope);
        }
        let mut rl = vec![];
        put_len(1, &encode_attributes(1, resource.as_slice()), &mut rl);
        put_len(2, &scope, &mut rl);
        if !scope_meta.resource_schema_url.is_empty() {
            put_len(3, scope_meta.resource_schema_url.as_bytes(), &mut rl);
        }
        put_len(1, &rl, &mut out);
    }
    out
}

/// `spans` as an OTLP `ExportTraceServiceRequest`, each in a resource spans of its own with
/// its resource: what `decode_protobuf` reads back as they are. Two such requests one after
/// the other are one request of both (protobuf's repeated fields), so the router sends a
/// batch of the route stream's events joined.
pub fn encode_spans(spans: &[Span]) -> Vec<u8> {
    let mut out = vec![];
    for (scope_meta, resource, group) in span_groups(spans) {
        let schema = scope_meta.schema_url.as_str();
        let sc = encode_scope(scope_meta);
        let mut scope = vec![];
        if !sc.is_empty() {
            put_len(1, &sc, &mut scope);
        }
        for s in group {
            put_len(2, &encode_span(s), &mut scope);
        }
        if !schema.is_empty() {
            put_len(3, schema.as_bytes(), &mut scope);
        }
        let mut rs = vec![];
        put_len(1, &encode_attributes(1, resource.as_slice()), &mut rs);
        put_len(2, &scope, &mut rs);
        if !scope_meta.resource_schema_url.is_empty() {
            put_len(3, scope_meta.resource_schema_url.as_bytes(), &mut rs);
        }
        put_len(1, &rs, &mut out);
    }
    out
}

/// The id a span or log record's conversation goes by: `gen_ai.conversation.id`, else
/// `session.id` (Claude Code's), the last non-empty string attribute of that name.
pub fn conversation_id(attrs: &[(String, Value)]) -> Option<&str> {
    let named_by = |key: &str| {
        attrs.iter().rev().find_map(|(k, v)| match v {
            Value::Str(c) if k == key && !c.is_empty() => Some(c.as_str()),
            _ => None,
        })
    };
    named_by("gen_ai.conversation.id").or_else(|| named_by("session.id"))
}

/// Trace and log export replies share the same protobuf field numbers.
pub fn rejected_records(body: &[u8], protobuf: bool) -> Result<u64, Bad> {
    if body.is_empty() {
        return Ok(0);
    }
    if !protobuf {
        let reply: Json = serde_json::from_slice(body).map_err(|_| "invalid OTLP response")?;
        let p = &reply["partialSuccess"];
        // (an int64: a negative count is no rejection)
        let n: i64 = number(p, "rejectedSpans")?
            .or(number(p, "rejectedLogRecords")?)
            .unwrap_or_default();
        return Ok(n.max(0) as u64);
    }
    let mut count = 0;
    for field in fields(body) {
        if let (1, partial) = field? {
            for inner in fields(len_of(partial)?) {
                if let (1, n) = inner? {
                    // (an int64: a negative count is no rejection)
                    count = (varint_of(n)? as i64).max(0) as u64;
                }
            }
        }
    }
    Ok(count)
}

/// Why: only a positive `rejected*` count is a rejection: it is an int64 on the wire, so a
/// negative one is a damaged or hostile reply and counts as none, not as a huge unsigned number
/// that fails every span of the batch.
#[test]
fn export_rejections_exclude_warnings() {
    for proto in [true, false] {
        for field in ["rejectedSpans", "rejectedLogRecords"] {
            assert_eq!(
                rejected_records(&answer_body(proto, 130, "bad", field), proto),
                Ok(130)
            );
        }
    }
    assert_eq!(rejected_records(&[10, 3, 18, 1, 65], true), Ok(0));
    assert_eq!(
        rejected_records(br#"{"partialSuccess":{"errorMessage":"warning"}}"#, false),
        Ok(0)
    );
    assert!(rejected_records(&[10, 3, 8], true).is_err());
    for field in ["rejectedSpans", "rejectedLogRecords"] {
        for negative in [-1i64, -130, i64::MIN] {
            assert_eq!(
                rejected_records(&answer_body(true, negative as u64, "bad", field), true),
                Ok(0),
                "{negative} in protobuf"
            );
            for shown in [format!("{negative}"), format!("\"{negative}\"")] {
                let json = format!(r#"{{"partialSuccess":{{"{field}":{shown}}}}}"#);
                assert_eq!(rejected_records(json.as_bytes(), false), Ok(0), "{json}");
            }
        }
    }
}

pub fn answer_body(protobuf: bool, rejected: u64, why: &str, what: &str) -> Vec<u8> {
    match (protobuf, rejected) {
        (false, 0) => b"{}".to_vec(),
        (true, 0) => vec![],
        (false, _) => serde_json::to_vec(&serde_json::json!({
            "partialSuccess": { what: rejected.to_string(), "errorMessage": why },
        }))
        .expect("JSON"),
        (true, _) => {
            let mut partial = vec![0x08];
            varint_to(rejected, &mut partial);
            partial.push(0x12);
            varint_to(why.len() as u64, &mut partial);
            partial.extend_from_slice(why.as_bytes());
            let mut out = vec![0x0a];
            varint_to(partial.len() as u64, &mut out);
            out.extend_from_slice(&partial);
            out
        }
    }
}
fn varint_to(mut x: u64, out: &mut Vec<u8>) {
    while x >= 0x80 {
        out.push(x as u8 | 0x80);
        x >>= 7;
    }
    out.push(x as u8);
}

/// The `google.rpc.Code` an HTTP refusal status answers with (in a protobuf or a JSON body).
pub fn status_code(status: u16) -> u64 {
    match status {
        400 | 411 | 413 | 415 => 3, // INVALID_ARGUMENT
        401 => 16,                  // UNAUTHENTICATED
        403 => 7,                   // PERMISSION_DENIED
        408 => 4,                   // DEADLINE_EXCEEDED
        429 | 507 => 8,             // RESOURCE_EXHAUSTED
        503 => 14,                  // UNAVAILABLE
        _ => 2,                     // UNKNOWN
    }
}

/// A refusal as a `google.rpc.Status`: its gRPC code (`INVALID_ARGUMENT`, `UNAVAILABLE`, …) and message.
pub fn status_body(status: u16, why: &str) -> Vec<u8> {
    let code = status_code(status);
    let mut out = vec![0x08];
    varint_to(code, &mut out);
    out.push(0x12);
    varint_to(why.len() as u64, &mut out);
    out.extend_from_slice(why.as_bytes());
    out
}

#[cfg(test)]
mod props {
    use super::*;
    use base64::Engine;
    use proptest::prelude::*;

    /// The decoders as these tests read them: a span with a bad id is refused (where the
    /// route takes the others and names it in `partialSuccess`).
    fn pb_records<R: Record>(b: &[u8]) -> Result<Vec<R>, Bad> {
        let d = decode_protobuf(b)?;
        if d.bad_ids > 0 {
            return Err(BAD_ID);
        }
        Ok(d.records)
    }

    fn js_records<R: Record>(b: &[u8]) -> Result<Vec<R>, Bad> {
        let d = decode_json(b)?;
        if d.bad_ids > 0 {
            return Err(BAD_ID);
        }
        Ok(d.records)
    }

    fn pb_spans(b: &[u8]) -> Result<Vec<Span>, Bad> {
        pb_records(b)
    }

    fn js_spans(b: &[u8]) -> Result<Vec<Span>, Bad> {
        js_records(b)
    }

    // ---- an exporter's encodings, for the tests ----

    fn varint(mut x: u64, out: &mut Vec<u8>) {
        while x >= 0x80 {
            out.push(x as u8 | 0x80);
            x >>= 7;
        }
        out.push(x as u8);
    }

    fn tag(field: u32, wire: u8, out: &mut Vec<u8>) {
        varint(((field as u64) << 3) | wire as u64, out);
    }

    fn len(field: u32, b: &[u8], out: &mut Vec<u8>) {
        tag(field, 2, out);
        varint(b.len() as u64, out);
        out.extend_from_slice(b);
    }

    fn pb_value(v: &Value) -> Vec<u8> {
        let mut o = vec![];
        tag(8, 0, &mut o); // (unknown: skipped)
        varint(1, &mut o);
        match v {
            Value::Empty => {}
            Value::Str(s) => len(1, s.as_bytes(), &mut o),
            Value::Bool(b) => {
                tag(2, 0, &mut o);
                varint(*b as u64, &mut o);
            }
            Value::Int(i) => {
                tag(3, 0, &mut o);
                varint(*i as u64, &mut o);
            }
            Value::Double(d) => {
                tag(4, 1, &mut o);
                o.extend_from_slice(&d.to_le_bytes());
            }
            Value::Array(a) => {
                let mut inner = vec![];
                a.iter().for_each(|v| len(1, &pb_value(v), &mut inner));
                len(5, &inner, &mut o);
            }
            Value::Map(m) => {
                let mut inner = vec![];
                m.iter().for_each(|(k, v)| len(1, &pb_kv(k, v), &mut inner));
                len(6, &inner, &mut o);
            }
            Value::Bytes(b) => len(7, b, &mut o),
        }
        o
    }

    fn pb_kv(k: &str, v: &Value) -> Vec<u8> {
        let mut o = vec![];
        tag(3, 0, &mut o); // (unknown: skipped)
        varint(7, &mut o);
        len(1, k.as_bytes(), &mut o);
        len(2, &pb_value(v), &mut o);
        o
    }

    fn pb_span(s: &Span) -> Vec<u8> {
        let mut o = vec![];
        len(1, &s.trace_id, &mut o);
        len(2, &s.span_id, &mut o);
        len(3, s.trace_state.as_bytes(), &mut o);
        if let Some(p) = s.parent_span_id {
            len(4, &p, &mut o);
        }
        len(5, s.name.as_bytes(), &mut o);
        tag(6, 0, &mut o);
        varint(s.kind as i64 as u64, &mut o);
        tag(7, 1, &mut o);
        o.extend_from_slice(&s.start_ns.to_le_bytes());
        tag(8, 1, &mut o);
        o.extend_from_slice(&s.end_ns.to_le_bytes());
        for (k, v) in &s.attributes {
            len(9, &pb_kv(k, v), &mut o);
        }
        // (the dropped count said in parts: the span's, its first event's and its first link's)
        let (span_dropped, event_dropped, link_dropped) = dropped_parts(s);
        tag(10, 0, &mut o);
        varint(span_dropped as u64, &mut o);
        for (i, e) in s.events.iter().enumerate() {
            let mut x = vec![];
            tag(1, 1, &mut x);
            x.extend_from_slice(&e.time_ns.to_le_bytes());
            len(2, e.name.as_bytes(), &mut x);
            len(5, b"x", &mut x); // (unknown: skipped)
            (e.attributes.iter()).for_each(|(k, v)| len(3, &pb_kv(k, v), &mut x));
            if i == 0 {
                tag(4, 0, &mut x);
                varint(event_dropped as u64, &mut x);
            }
            len(11, &x, &mut o);
        }
        for (i, l) in s.links.iter().enumerate() {
            let mut x = vec![];
            len(1, &l.trace_id, &mut x);
            len(2, &l.span_id, &mut x);
            len(3, b"k=v", &mut x); // (its trace state: not kept)
            (l.attributes.iter()).for_each(|(k, v)| len(4, &pb_kv(k, v), &mut x));
            if i == 0 {
                tag(5, 0, &mut x);
                varint(link_dropped as u64, &mut x);
            }
            len(13, &x, &mut o);
        }
        tag(12, 0, &mut o);
        varint(s.dropped_events as u64, &mut o);
        tag(14, 0, &mut o);
        varint(s.dropped_links as u64, &mut o);
        let mut status = vec![];
        len(1, b"unknown", &mut status);
        len(2, s.status_message.as_bytes(), &mut status);
        tag(3, 0, &mut status);
        varint(s.status_code as i64 as u64, &mut status);
        len(15, &status, &mut o);
        tag(16, 5, &mut o);
        o.extend_from_slice(&s.flags.to_le_bytes());
        o
    }

    /// A span's dropped count as an exporter may say it: some on its first event, some on its
    /// first link, the rest on the span (the door adds them up).
    fn dropped_parts(s: &Span) -> (u32, u32, u32) {
        let d = s.dropped_attributes;
        let e = if s.events.is_empty() { 0 } else { d / 3 };
        let l = if s.links.is_empty() { 0 } else { d / 3 };
        (d - e - l, e, l)
    }

    /// The spans in `groups` resource spans of one scope spans each.
    fn protobuf(spans: &[Span], groups: usize) -> Vec<u8> {
        let resources: Vec<_> = spans.iter().map(|s| &s.resource[..]).collect();
        let records: Vec<_> = spans.iter().map(pb_span).collect();
        pb_request(&records, &resources, groups)
    }

    /// Records encoded, with their resources, in `groups` resources of one scope each.
    fn pb_request(records: &[Vec<u8>], resources: &[&[(String, Value)]], groups: usize) -> Vec<u8> {
        let mut out = vec![];
        let n = records.len().div_ceil(groups).max(1);
        for (part, rs) in records.chunks(n).zip(resources.chunks(n)) {
            let mut scope = vec![];
            part.iter().for_each(|s| len(2, s, &mut scope));
            let mut resource = vec![];
            for (k, v) in rs[0].iter() {
                len(1, &pb_kv(k, v), &mut resource);
            }
            let mut rs = vec![];
            len(1, &resource, &mut rs);
            len(2, &scope, &mut rs);
            len(1, &rs, &mut out);
        }
        out
    }

    fn hex(b: &[u8]) -> String {
        b.iter().map(|x| format!("{x:02x}")).collect()
    }

    /// A 64-bit number as a string or a number, as an exporter may send it.
    fn n(x: impl ToString + Into<serde_json::Value>, string: bool) -> serde_json::Value {
        match string {
            true => serde_json::Value::String(x.to_string()),
            false => x.into(),
        }
    }

    fn js_value(v: &Value, strings: bool) -> serde_json::Value {
        use serde_json::json;
        match v {
            Value::Empty => json!({}),
            Value::Str(s) => json!({ "stringValue": s }),
            Value::Bool(b) => json!({ "boolValue": b }),
            Value::Int(i) => json!({ "intValue": n(*i, strings) }),
            Value::Double(d) => json!({ "doubleValue": d }),
            Value::Bytes(b) => {
                json!({ "bytesValue": base64::engine::general_purpose::STANDARD.encode(b) })
            }
            Value::Array(a) => {
                let values: Vec<_> = a.iter().map(|v| js_value(v, strings)).collect();
                json!({ "arrayValue": { "values": values } })
            }
            Value::Map(m) => {
                let values: Vec<_> = m.iter().map(|(k, v)| js_kv(k, v, strings)).collect();
                json!({ "kvlistValue": { "values": values } })
            }
        }
    }

    /// (a key-value of no value has none, where an array's empty value is `{}`)
    fn js_kv(k: &str, v: &Value, strings: bool) -> serde_json::Value {
        match v {
            Value::Empty => serde_json::json!({ "key": k }),
            v => serde_json::json!({ "key": k, "value": js_value(v, strings) }),
        }
    }

    fn json(spans: &[Span], strings: bool) -> Vec<u8> {
        let resource: Vec<_> = (spans.first().map(|s| &s.resource[..]).unwrap_or_default())
            .iter()
            .map(|(k, v)| js_kv(k, v, strings))
            .collect();
        let spans: Vec<_> = spans
            .iter()
            .map(|s| {
                let attributes: Vec<_> = s
                    .attributes
                    .iter()
                    .map(|(k, v)| js_kv(k, v, strings))
                    .collect();
                let mut j = serde_json::json!({
                    "traceId": hex(&s.trace_id),
                    "spanId": hex(&s.span_id),
                    "name": s.name,
                    "kind": s.kind,
                    "startTimeUnixNano": n(s.start_ns, strings),
                    "endTimeUnixNano": n(s.end_ns, strings),
                    "attributes": attributes,
                    "status": { "code": s.status_code, "message": s.status_message },
                    "flags": s.flags,
                    "traceState": s.trace_state,
                    "droppedAttributesCount": dropped_parts(s).0,
                    "droppedEventsCount": s.dropped_events,
                    "droppedLinksCount": s.dropped_links,
                    "events": s.events.iter().enumerate().map(|(i, e)| serde_json::json!({
                        "timeUnixNano": n(e.time_ns, strings),
                        "name": e.name,
                        "attributes": e.attributes.iter().map(|(k, v)| js_kv(k, v, strings)).collect::<Vec<_>>(),
                        "droppedAttributesCount": if i == 0 { dropped_parts(s).1 } else { 0 },
                    })).collect::<Vec<_>>(),
                    "links": s.links.iter().enumerate().map(|(i, l)| serde_json::json!({
                        "traceId": hex(&l.trace_id),
                        "spanId": hex(&l.span_id),
                        "traceState": "k=v",
                        "attributes": l.attributes.iter().map(|(k, v)| js_kv(k, v, strings)).collect::<Vec<_>>(),
                        "droppedAttributesCount": if i == 0 { dropped_parts(s).2 } else { 0 },
                    })).collect::<Vec<_>>(),
                });
                if let Some(p) = s.parent_span_id {
                    j["parentSpanId"] = hex(&p).into();
                }
                j
            })
            .collect();
        let req = serde_json::json!({ "resourceSpans": [{
            "resource": { "attributes": resource },
            "scopeSpans": [{ "spans": spans }],
        }]});
        serde_json::to_vec(&req).unwrap()
    }

    // ---- the spans an exporter sends ----

    fn value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Empty),
            ".{0,8}".prop_map(Value::Str),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(Value::Int),
            (-1e9f64..1e9).prop_map(Value::Double),
            proptest::collection::vec(any::<u8>(), 0..8).prop_map(Value::Bytes),
        ];
        leaf.prop_recursive(3, 12, 4, |inner| {
            prop_oneof![
                proptest::collection::vec(inner.clone(), 0..4).prop_map(Value::Array),
                proptest::collection::vec(("[a-z]{1,4}", inner), 0..4).prop_map(Value::Map),
            ]
        })
    }

    fn key() -> impl Strategy<Value = String> {
        let typed: Vec<&str> = TYPED.iter().map(|(a, _)| *a).collect();
        prop_oneof![
            proptest::sample::select(typed).prop_map(String::from),
            proptest::sample::select(&["gen_ai.input.messages", "gen_ai.prompt.0.content"][..])
                .prop_map(String::from),
            "[a-z.]{1,12}",
        ]
    }

    fn attributes(most: usize) -> impl Strategy<Value = Vec<(String, Value)>> {
        proptest::collection::vec((key(), value()), 0..most)
    }

    fn event() -> impl Strategy<Value = Event> {
        (any::<u64>(), ".{0,8}", attributes(3)).prop_map(|(time_ns, name, attributes)| Event {
            time_ns,
            name,
            attributes,
        })
    }

    fn link() -> impl Strategy<Value = Link> {
        (any::<[u8; 16]>(), any::<[u8; 8]>(), attributes(3)).prop_map(
            |(trace_id, span_id, attributes)| Link {
                trace_id,
                span_id,
                attributes,
            },
        )
    }

    fn span() -> impl Strategy<Value = Span> {
        (
            (
                any::<[u8; 16]>(),
                any::<[u8; 8]>(),
                any::<Option<[u8; 8]>>(),
            ),
            (
                ".{0,12}",
                0i32..6,
                any::<u64>(),
                any::<u64>(),
                0i32..3,
                ".{0,8}",
            ),
            (
                attributes(6),
                any::<u32>(),
                proptest::collection::vec(event(), 0..3),
                proptest::collection::vec(link(), 0..2),
                any::<(u32, u32)>(),
            ),
        )
            .prop_map(
                |(
                    (t, s, p),
                    (name, kind, a, b, code, msg),
                    (
                        attributes,
                        dropped_attributes,
                        events,
                        links,
                        (dropped_events, dropped_links),
                    ),
                )| Span {
                    trace_id: t,
                    span_id: s,
                    parent_span_id: p,
                    name,
                    kind,
                    start_ns: a,
                    end_ns: b,
                    status_code: code,
                    status_message: msg,
                    attributes,
                    dropped_attributes,
                    events,
                    dropped_events,
                    links,
                    dropped_links,
                    trace_state: String::new(),
                    flags: 0,
                    scope: Scope::default(),
                    resource: Default::default(),
                },
            )
    }

    /// Why: scope, schema URL, trace state and flags survive both encodings, and spans of one
    /// resource/scope are grouped instead of duplicating the resource on every span.
    #[test]
    fn scope_schema_trace_state_and_flags_survive_and_group() {
        let scope = Scope {
            name: "opentelemetry.instrumentation.openai_v2".into(),
            version: "1.0.0".into(),
            attributes: vec![("sdk".into(), Value::Str("otel".into()))],
            dropped_attributes: 3,
            schema_url: "https://opentelemetry.io/schemas/1.37.0".into(),
            ..Default::default()
        };
        let resource: Resource = vec![("service.name".into(), Value::Str("svc".into()))].into();
        let s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            name: "chat".into(),
            trace_state: "vendor=1".into(),
            flags: 1,
            scope: scope.clone(),
            resource,
            ..Span::default()
        };
        let two = vec![s.clone(), s.clone()];
        let pb = encode_spans(&two);
        let decoded = decode_protobuf::<Span>(&pb).unwrap().records;
        assert_eq!(decoded, two);
        // one ResourceSpans group holds both spans
        let mut rs_groups = 0;
        for f in fields(&pb) {
            if let (1, _) = f.unwrap() {
                rs_groups += 1;
            }
        }
        assert_eq!(
            rs_groups, 1,
            "spans of one resource and scope share a group"
        );
        let js = encode_spans_json(&two);
        assert_eq!(decode_json::<Span>(&js).unwrap().records, two);
        let v: Json = serde_json::from_slice(&js).unwrap();
        assert_eq!(v["resourceSpans"].as_array().unwrap().len(), 1);
        assert_eq!(
            v["resourceSpans"][0]["scopeSpans"][0]["scope"]["name"],
            scope.name
        );
        // scopes that differ only in their dropped count are not one group, in either encoding
        let mut other = s.clone();
        other.scope.dropped_attributes = 4;
        let mixed = vec![s.clone(), other];
        let v: Json = serde_json::from_slice(&encode_spans_json(&mixed)).unwrap();
        assert_eq!(v["resourceSpans"].as_array().unwrap().len(), 2);
        assert_eq!(
            decode_json::<Span>(&encode_spans_json(&mixed))
                .unwrap()
                .records,
            mixed
        );
    }

    /// Why: a log record forwarded to a destination reads back as it was received.
    #[test]
    fn encoded_logs_decode_to_the_same_logs() {
        let l = Log {
            time_ns: 7,
            observed_ns: 8,
            severity_number: 9,
            severity_text: "INFO".into(),
            event_name: "e".into(),
            body: Value::Str("hi".into()),
            attributes: vec![("k".into(), Value::Int(1))],
            trace_id: Some([1; 16]),
            span_id: Some([2; 8]),
            flags: 1,
            scope: Scope {
                name: "log-sdk".into(),
                version: "0.1".into(),
                schema_url: "https://opentelemetry.io/schemas/1.37.0".into(),
                ..Scope::default()
            },
            resource: vec![("service.name".to_string(), Value::Str("s".into()))].into(),
            ..Log::default()
        };
        let back = decode_protobuf::<Log>(&encode_logs(&[l.clone(), l.clone()])).unwrap();
        assert_eq!(back.records, [l.clone(), l]);
    }

    fn pb_log(l: &Log) -> Vec<u8> {
        let mut o = vec![];
        tag(1, 1, &mut o);
        o.extend_from_slice(&l.time_ns.to_le_bytes());
        tag(11, 1, &mut o);
        o.extend_from_slice(&l.observed_ns.to_le_bytes());
        tag(2, 0, &mut o);
        varint(l.severity_number as i64 as u64, &mut o);
        len(3, l.severity_text.as_bytes(), &mut o);
        len(5, &pb_value(&l.body), &mut o);
        l.attributes
            .iter()
            .for_each(|(k, v)| len(6, &pb_kv(k, v), &mut o));
        tag(7, 0, &mut o);
        varint(l.dropped_attributes as u64, &mut o);
        tag(8, 5, &mut o);
        o.extend_from_slice(&l.flags.to_le_bytes());
        if let Some(t) = l.trace_id {
            len(9, &t, &mut o);
        }
        if let Some(s) = l.span_id {
            len(10, &s, &mut o);
        }
        len(12, l.event_name.as_bytes(), &mut o);
        o
    }

    fn pb_logs(logs: &[Log], groups: usize) -> Vec<u8> {
        let resources: Vec<_> = logs.iter().map(|l| &l.resource[..]).collect();
        let records: Vec<_> = logs.iter().map(pb_log).collect();
        pb_request(&records, &resources, groups)
    }

    fn js_logs(logs: &[Log], strings: bool) -> Vec<u8> {
        let resource: Vec<_> = (logs.first().map(|s| &s.resource[..]).unwrap_or_default())
            .iter()
            .map(|(k, v)| js_kv(k, v, strings))
            .collect();
        let records: Vec<_> = logs
            .iter()
            .map(|l| {
                serde_json::json!({
                    "timeUnixNano": n(l.time_ns, strings),
                    "observedTimeUnixNano": n(l.observed_ns, strings),
                    "severityNumber": l.severity_number,
                    "severityText": l.severity_text,
                    "body": js_value(&l.body, strings),
                    "attributes": l.attributes.iter().map(|(k, v)| js_kv(k, v, strings)).collect::<Vec<_>>(),
                    "droppedAttributesCount": l.dropped_attributes,
                    "flags": l.flags,
                    "traceId": l.trace_id.map_or(String::new(), |t| hex(&t)),
                    "spanId": l.span_id.map_or(String::new(), |s| hex(&s)),
                    "eventName": l.event_name,
                })
            })
            .collect();
        let req = serde_json::json!({ "resourceLogs": [{
            "resource": { "attributes": resource },
            "scopeLogs": [{ "logRecords": records }],
        }]});
        serde_json::to_vec(&req).unwrap()
    }

    fn log() -> impl Strategy<Value = Log> {
        (
            (any::<u64>(), any::<u64>(), 0i32..25, ".{0,6}", ".{0,10}"),
            (value(), attributes(4), any::<u32>()),
            (any::<Option<[u8; 16]>>(), any::<Option<[u8; 8]>>()),
        )
            .prop_map(
                |(
                    (time_ns, observed_ns, severity_number, severity_text, event_name),
                    (body, attributes, dropped_attributes),
                    (trace_id, span_id),
                )| Log {
                    time_ns,
                    observed_ns,
                    severity_number,
                    severity_text,
                    event_name,
                    body,
                    attributes,
                    dropped_attributes,
                    trace_id,
                    span_id,
                    flags: 0,
                    scope: Scope::default(),
                    resource: Default::default(),
                },
            )
    }

    proptest! {
        /// Why (E4): GenAI instrumentations write message content in log records, each with the
        /// trace and span it was written in; a log record is the same record, with its ids,
        /// body and every attribute, in either encoding, and a request cut short or damaged
        /// stores none that was not sent.
        #[test]
        fn log_records_decode_the_same_from_json_and_protobuf(
            logs in proptest::collection::vec(log(), 1..4),
            resource in attributes(3),
            groups in 1usize..3,
            strings in any::<bool>(),
            cut in any::<proptest::sample::Index>(),
        ) {
            let logs: Vec<Log> = logs.into_iter().map(|l| Log { resource: resource.clone().into(), ..l }).collect();
            let pb = pb_logs(&logs, groups);
            prop_assert_eq!(pb_records::<Log>(&pb), Ok(logs.clone()));
            prop_assert_eq!(js_records::<Log>(&js_logs(&logs, strings)), Ok(logs.clone()));
            if let Ok(got) = pb_records::<Log>(&pb[..cut.index(pb.len())]) {
                prop_assert!(logs.starts_with(&got) && got.len() < logs.len());
            }
            let js = js_logs(&logs, strings);
            prop_assert!(js_records::<Log>(&js[..cut.index(js.len())]).is_err());
        }

        /// Why: the bytes are the network's: no input panics the log records' decoders.
        #[test]
        fn any_bytes_are_log_records_or_refused(b in proptest::collection::vec(any::<u8>(), 0..64)) {
            let _ = pb_records::<Log>(&b);
            let _ = js_records::<Log>(&b);
        }
    }

    /// Why (E4): a log record's ids are what joins it to its span: a trace id of other than 16
    /// bytes, or a span id of other than 8, is not taken (none at all is: a log record need not
    /// be in a span), and a span's link of bad ids is the span's.
    #[test]
    fn a_log_record_or_link_of_bad_ids_is_not_taken() {
        let mut o = vec![];
        len(9, &[1; 15], &mut o);
        let (mut scope, mut rs, mut req) = (vec![], vec![], vec![]);
        len(2, &o, &mut scope);
        len(2, &[], &mut scope); // (a record of no ids: taken)
        len(2, &scope, &mut rs);
        len(1, &rs, &mut req);
        let d = decode_protobuf::<Log>(&req).unwrap();
        assert_eq!((d.records.len(), d.bad_ids), (1, 1));
        let r = serde_json::json!({ "resourceLogs": [{ "scopeLogs": [{ "logRecords": [
            { "traceId": "ab".repeat(16), "spanId": "cd".repeat(7) }, {},
        ]}]}]});
        let d = decode_json::<Log>(&serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!((d.records.len(), d.bad_ids), (1, 1));
        let mut s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            links: vec![Link::default()],
            ..Span::default()
        };
        // (a trace id cut short; a good trace id with no span id)
        for trace in [&[1; 15][..], &[1; 16]] {
            let mut pb = pb_span(&s);
            let mut link = vec![];
            len(1, trace, &mut link);
            len(13, &link, &mut pb);
            let (mut scope, mut rs, mut req) = (vec![], vec![], vec![]);
            len(2, &pb, &mut scope);
            len(2, &scope, &mut rs);
            len(1, &rs, &mut req);
            let d = decode_protobuf::<Span>(&req).unwrap();
            assert_eq!((d.records.len(), d.bad_ids), (0, 1));
        }
        s.links[0].trace_id = [3; 16];
        assert_eq!(
            pb_spans(&protobuf(std::slice::from_ref(&s), 1)),
            Ok(vec![s])
        );
        let r = serde_json::json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [
            { "traceId": "ab".repeat(16), "spanId": "cd".repeat(8), "links": [{ "traceId": "ab".repeat(16) }] },
        ]}]}]});
        let d = decode_json::<Span>(&serde_json::to_vec(&r).unwrap()).unwrap();
        assert_eq!((d.records.len(), d.bad_ids), (0, 1));
    }

    proptest! {
        /// Why (review of #696): an event or a link is 2 bytes on the wire and far more
        /// stored; a span of a million took the door to 1.6 GB. A span keeps `MAX_EVENTS`
        /// events and as many links, in either encoding; those past it are dropped and
        /// counted, with those its SDK said it dropped.
        #[test]
        fn a_span_s_events_and_links_past_their_bound_are_dropped_and_counted(
            events in 0..300usize,
            links in 0..300usize,
            said in 0..9u32,
            strings in any::<bool>(),
        ) {
            let link = Link { trace_id: [3; 16], span_id: [4; 8], ..Link::default() };
            let spans = [Span {
                trace_id: [1; 16],
                span_id: [2; 8],
                events: vec![Event::default(); events],
                links: vec![link; links],
                dropped_events: said,
                dropped_links: said,
                ..Span::default()
            }];
            let kept = |n: usize| n.min(MAX_EVENTS);
            let dropped = |n: usize| Some((n - kept(n)) as u64 + u64::from(said));
            for got in [pb_spans(&protobuf(&spans, 1)), js_spans(&json(&spans, strings))] {
                let got = got.unwrap();
                prop_assert_eq!((got[0].events.len(), got[0].links.len()), (kept(events), kept(links)));
                prop_assert_eq!(u64::from(got[0].dropped_events), dropped(events).unwrap());
                prop_assert_eq!(u64::from(got[0].dropped_links), dropped(links).unwrap());
            }
        }
    }

    /// Why (review of #696): a value is 2 bytes on the wire and ~100 decoded: a request of
    /// `MAX_REQUEST` bytes of empty attributes took ~800 MB. A request of `MAX_VALUES` values
    /// is taken; of one more, refused as too large, in either encoding.
    #[test]
    fn a_request_of_more_values_than_its_bound_is_refused() {
        for (n, taken) in [(MAX_VALUES, true), (MAX_VALUES + 1, false)] {
            // (an attribute of no value is one value: its key)
            let s = Span {
                attributes: vec![(String::new(), Value::Empty); n],
                ..Span::default()
            };
            let want = if taken { Ok(1) } else { Err(TOO_LARGE) };
            let spans = std::slice::from_ref(&s);
            assert_eq!(pb_spans(&protobuf(spans, 1)).map(|s| s.len()), want);
            assert_eq!(js_spans(&json(spans, false)).map(|s| s.len()), want);
        }
    }

    /// Why (review of #696): an all-zero trace or span id is OTLP's "none": a log record of
    /// them is in no trace (no `traces/000…` stream), and a span of an all-zero parent is a
    /// root, in either encoding.
    #[test]
    fn an_id_of_zeros_is_none() {
        let mut o = vec![];
        len(9, &[0; 16], &mut o);
        len(10, &[0; 8], &mut o);
        let (mut scope, mut rs, mut req) = (vec![], vec![], vec![]);
        len(2, &o, &mut scope);
        len(2, &scope, &mut rs);
        len(1, &rs, &mut req);
        let r = serde_json::json!({ "resourceLogs": [{ "scopeLogs": [{ "logRecords": [
            { "traceId": "0".repeat(32), "spanId": "0".repeat(16) },
        ]}]}]});
        for got in [
            pb_records::<Log>(&req),
            js_records::<Log>(&serde_json::to_vec(&r).unwrap()),
        ] {
            let l = &got.unwrap()[0];
            assert_eq!((l.trace_id, l.span_id), (None, None));
        }
        let mut s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            parent_span_id: Some([0; 8]),
            ..Span::default()
        };
        let spans = [s.clone()];
        s.parent_span_id = None;
        assert_eq!(pb_spans(&protobuf(&spans, 1)), Ok(vec![s.clone()]));
        assert_eq!(js_spans(&json(&spans, false)), Ok(vec![s]));
    }

    // ---- message content, from every place it is sent (E4) ----
    #[test]
    fn a_large_resource_on_many_spans_is_refused() {
        let base = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            parent_span_id: None,
            name: "s".into(),
            kind: 1,
            start_ns: 1,
            end_ns: 2,
            status_code: 0,
            status_message: String::new(),
            attributes: vec![],
            resource: vec![("big".into(), Value::Str("x".repeat(64 << 10)))].into(),
            ..Span::default()
        };
        for (n, ok) in [(512, true), (2048, false)] {
            let spans = vec![base.clone(); n];
            let pb = pb_spans(&protobuf(&spans, 1)).map(|s| s.len());
            let js = js_spans(&json(&spans, true)).map(|s| s.len());
            let want = if ok { Ok(n) } else { Err(RESOURCE_TOO_LARGE) };
            assert_eq!((pb, js), (want, want), "{n} spans");
        }
        // The bound itself is taken; a byte past it is not.
        for (bytes, ok) in [(MAX_RESOURCES, true), (MAX_RESOURCES + 1, false)] {
            let mut budget = 0;
            let r = share(&mut [base.clone()], vec![], bytes, &mut budget);
            assert_eq!(r.is_ok(), ok, "{bytes} bytes");
        }
    }

    /// What the door keeps of `spans`: all of each (#689 E4: every attribute, event and link).
    fn kept(spans: Vec<Span>) -> Vec<Span> {
        spans
    }

    proptest! {
        /// Why (docs/TRACE-ROUTER.md §3.2): a route stream's event is its span encoded as a
        /// request of its own, and the router sends a batch of them joined; each must decode
        /// to the span the door took, its resource with it, and a batch to its spans in order.
        #[test]
        fn spans_encoded_decode_as_they_were_and_requests_join(
            a in proptest::collection::vec(span(), 0..4),
            b in proptest::collection::vec(span(), 0..4),
            resource in proptest::collection::vec((key(), value()), 0..4),
        ) {
            let a: Vec<Span> = a.into_iter().map(|s| Span { resource: resource.clone().into(), ..s }).collect();
            prop_assert_eq!(pb_spans(&encode_spans(&a)), Ok(a.clone()));
            let joined = [encode_spans(&a), encode_spans(&b)].concat();
            prop_assert_eq!(pb_spans(&joined), Ok([a, b].concat()));
        }
    }

    proptest! {
        /// Why: an exporter sends either encoding (the Python SDK's protobuf by default, a
        /// browser's JSON); a span must be the same span, the same stored JSON, whichever.
        #[test]
        fn json_and_protobuf_decode_to_the_same_spans(
            spans in proptest::collection::vec(span(), 0..5),
            groups in 1usize..3,
            strings in any::<bool>(),
        ) {
            let want = kept(spans.clone());
            prop_assert_eq!(pb_spans(&protobuf(&spans, groups)), Ok(want.clone()));
            prop_assert_eq!(js_spans(&json(&spans, strings)), Ok(want));
        }

        /// Why: a request cut short (a client that died mid-send, a proxy's limit) must never
        /// store a span that was not sent: it is refused, or (cut between two resource spans,
        /// where protobuf cannot tell) it holds the spans before the cut and no other.
        #[test]
        fn a_cut_request_is_refused_or_holds_only_whole_spans_that_were_sent(
            spans in proptest::collection::vec(span(), 1..4),
            groups in 1usize..3,
            cut in any::<proptest::sample::Index>(),
        ) {
            let want = kept(spans.clone());
            let pb = protobuf(&spans, groups);
            let at = cut.index(pb.len());
            if let Ok(got) = pb_spans(&pb[..at]) {
                prop_assert!(want.starts_with(&got), "{got:?}");
                prop_assert!(got.len() < want.len());
            }
            let js = json(&spans, false);
            prop_assert!(js_spans(&js[..cut.index(js.len())]).is_err());
        }

        /// Why: the bytes are the network's: no input panics either decoder.
        #[test]
        fn any_bytes_are_spans_or_refused(b in proptest::collection::vec(any::<u8>(), 0..64)) {
            let _ = pb_spans(&b);
            let _ = js_spans(&b);
        }

        /// Why: a byte changed in transit is caught where the format can catch it, and never
        /// panics where it cannot (a string's byte is still a string).
        #[test]
        fn a_damaged_request_never_panics(
            spans in proptest::collection::vec(span(), 1..3),
            at in any::<proptest::sample::Index>(),
            x in 1u8..,
        ) {
            let mut pb = protobuf(&spans, 1);
            let i = at.index(pb.len());
            pb[i] ^= x;
            let _ = pb_spans(&pb);
        }
    }

    /// Why: a value nested past `MAX_DEPTH` would recurse on the network's say-so: refused,
    /// in either encoding.
    #[test]
    fn a_value_nested_too_deep_is_refused() {
        // in maps
        let mut map = Value::Int(1);
        for _ in 0..MAX_DEPTH + 1 {
            map = Value::Map(vec![("k".into(), map)]);
        }
        let s = |v| Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            attributes: vec![("gen_ai.input.messages".into(), v)],
            ..Span::default()
        };
        assert!(pb_spans(&protobuf(&[s(map.clone())], 1)).is_err());
        assert!(js_spans(&json(&[s(map.clone())], false)).is_err());
        let Value::Map(m) = map else { unreachable!() };
        let fits = s(m[0].1.clone());
        assert_eq!(
            pb_spans(&protobuf(std::slice::from_ref(&fits), 1)),
            Ok(vec![fits.clone()])
        );
        assert_eq!(
            js_spans(&json(std::slice::from_ref(&fits), false)),
            Ok(vec![fits])
        );
        // in arrays
        let mut deep = Value::Int(1);
        for _ in 0..MAX_DEPTH + 1 {
            deep = Value::Array(vec![deep]);
        }
        let mut s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            parent_span_id: None,
            name: "chat".into(),
            kind: 3,
            start_ns: 1,
            end_ns: 2,
            status_code: 0,
            status_message: String::new(),
            attributes: vec![("gen_ai.input.messages".into(), deep)],
            ..Span::default()
        };
        assert!(pb_spans(&protobuf(&[s.clone()], 1)).is_err());
        assert!(js_spans(&json(&[s.clone()], false)).is_err());
        let Value::Array(a) = s.attributes[0].1.clone() else {
            unreachable!()
        };
        s.attributes[0].1 = a[0].clone();
        assert!(pb_spans(&protobuf(&[s.clone()], 1)).is_ok());
        assert!(js_spans(&json(&[s], false)).is_ok());
    }

    /// Why: ids are what a span is found by and deduplicated on: a trace id of other than 16
    /// bytes, a span id of other than 8, an id that is not hex, is no span; it is named among
    /// those not taken, and the request's other spans are (an exporter never sends a 400
    /// again: the batch would be lost for one span).
    #[test]
    fn a_span_whose_ids_are_not_their_length_is_not_taken_and_the_others_are() {
        let good = |o: &mut Vec<u8>| {
            len(1, &[1; 16], o);
            len(2, &[2; 8], o);
        };
        let (mut bad, mut ok) = (vec![], vec![]);
        len(1, &[1; 15], &mut bad);
        len(2, &[2; 8], &mut bad);
        good(&mut ok);
        let (mut scope, mut rs, mut req) = (vec![], vec![], vec![]);
        len(2, &bad, &mut scope);
        len(2, &ok, &mut scope);
        len(2, &scope, &mut rs);
        len(1, &rs, &mut req);
        let d = decode_protobuf::<Span>(&req).unwrap();
        assert_eq!((d.records.len(), d.bad_ids), (1, 1));
        let j = |t: &str, s: &str| {
            let r = serde_json::json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [
                { "traceId": t, "spanId": s },
                { "traceId": "ab".repeat(16), "spanId": "cd".repeat(8) },
            ]}]}]});
            let d = decode_json::<Span>(&serde_json::to_vec(&r).unwrap()).unwrap();
            (d.records.len(), d.bad_ids)
        };
        assert_eq!(j(&"ab".repeat(16), &"cd".repeat(8)), (2, 0));
        assert_eq!(j(&"ab".repeat(15), &"cd".repeat(8)), (1, 1));
        assert_eq!(j(&"ab".repeat(16), &"cd".repeat(9)), (1, 1));
        assert_eq!(j(&"zz".repeat(16), &"cd".repeat(8)), (1, 1), "not hex");
        assert_eq!(
            j(&format!("+f{}", "ab".repeat(15)), &"cd".repeat(8)),
            (1, 1),
            "a sign"
        );
        assert_eq!(j("", &"cd".repeat(8)), (1, 1), "none");
        // (base64, as protobuf's own JSON writes bytes, is not OTLP's)
        let b64 = base64::engine::general_purpose::STANDARD.encode([1u8; 16]);
        assert_eq!(j(&b64, &"cd".repeat(8)), (1, 1));
    }

    /// Why: a request's spans are held while they are stored, one append each: past
    /// `MAX_SPANS` a request of small spans would hold more than its bytes say, for long.
    #[test]
    fn a_request_of_more_spans_than_its_bound_is_refused() {
        let req = |n: usize| {
            let mut scope = vec![];
            for _ in 0..n {
                let mut o = vec![];
                len(1, &[1; 16], &mut o);
                len(2, &[2; 8], &mut o);
                len(2, &o, &mut scope);
            }
            let (mut rs, mut req) = (vec![], vec![]);
            len(2, &scope, &mut rs);
            len(1, &rs, &mut req);
            req
        };
        assert_eq!(
            decode_protobuf::<Span>(&req(MAX_SPANS))
                .unwrap()
                .records
                .len(),
            MAX_SPANS
        );
        assert_eq!(decode_protobuf::<Span>(&req(MAX_SPANS + 1)), Err(TOO_MANY));
        let span = serde_json::json!({ "traceId": "ab".repeat(16), "spanId": "cd".repeat(8) });
        let req = |n: usize| {
            let r = serde_json::json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": vec![span.clone(); n] }]}]});
            serde_json::to_vec(&r).unwrap()
        };
        assert_eq!(
            decode_json::<Span>(&req(MAX_SPANS)).unwrap().records.len(),
            MAX_SPANS
        );
        assert_eq!(decode_json::<Span>(&req(MAX_SPANS + 1)), Err(TOO_MANY));
    }

    /// Why: a field of a known number in the wrong wire type is a sender that is not
    /// speaking OTLP: refused, where an unknown field is skipped whatever its type.
    #[test]
    fn a_known_field_of_the_wrong_type_is_refused_and_an_unknown_one_skipped() {
        let mut req = vec![];
        tag(1, 0, &mut req); // resource_spans as a varint
        varint(5, &mut req);
        assert!(pb_spans(&req).is_err());
        let mut req = vec![];
        tag(9, 0, &mut req);
        varint(5, &mut req);
        tag(10, 5, &mut req);
        req.extend_from_slice(&[0; 4]);
        len(11, b"x", &mut req);
        tag(12, 1, &mut req);
        req.extend_from_slice(&[0; 8]);
        assert_eq!(pb_spans(&req), Ok(vec![]));
        for wire in [3, 4, 6, 7] {
            let mut req = vec![];
            tag(9, wire, &mut req);
            assert!(pb_spans(&req).is_err(), "wire type {wire}");
        }
        // a span whose kind is bytes
        let mut o = vec![];
        len(1, &[1; 16], &mut o);
        len(2, &[2; 8], &mut o);
        len(6, b"x", &mut o);
        let (mut scope, mut rs, mut req) = (vec![], vec![], vec![]);
        len(2, &o, &mut scope);
        len(2, &scope, &mut rs);
        len(1, &rs, &mut req);
        assert_eq!(pb_spans(&req), Err(WRONG));
        // and one whose start time is a varint
        let mut o = vec![];
        len(1, &[1; 16], &mut o);
        len(2, &[2; 8], &mut o);
        tag(7, 0, &mut o);
        varint(5, &mut o);
        let (mut scope, mut rs, mut req) = (vec![], vec![], vec![]);
        len(2, &o, &mut scope);
        len(2, &scope, &mut rs);
        len(1, &rs, &mut req);
        assert_eq!(pb_spans(&req), Err(WRONG));
        // field numbers stop at 2^29 - 1
        let mut req = vec![];
        tag((1 << 29) - 1, 0, &mut req);
        varint(5, &mut req);
        assert_eq!(pb_spans(&req), Ok(vec![]));
        let mut req = vec![];
        varint((1 << 29) << 3, &mut req);
        varint(5, &mut req);
        assert!(pb_spans(&req).is_err(), "field 2^29");
        let req = [0x00, 0x00]; // field 0
        assert!(pb_spans(&req).is_err());
        let req = [
            0x08, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0xff, 0x02,
        ];
        assert!(pb_spans(&req).is_err(), "a varint past 64 bits");
        assert!(js_spans(b"[]").is_err(), "not an object");
        let span = |extra: serde_json::Value| {
            let mut s = serde_json::json!({ "traceId": "ab".repeat(16), "spanId": "cd".repeat(8) });
            s.as_object_mut()
                .unwrap()
                .extend(extra.as_object().unwrap().clone());
            let r = serde_json::json!({ "resourceSpans": [{ "scopeSpans": [{ "spans": [s] }] }] });
            js_spans(&serde_json::to_vec(&r).unwrap())
        };
        assert!(span(serde_json::json!({})).is_ok());
        let attribute =
            |v| serde_json::json!({ "attributes": [{ "key": "gen_ai.system", "value": v }] });
        for (why, extra) in [
            ("a name that is no string", serde_json::json!({ "name": 5 })),
            ("a kind of a fraction", serde_json::json!({ "kind": 1.5 })),
            (
                "a kind that is no number",
                serde_json::json!({ "kind": true }),
            ),
            (
                "a time past 64 bits",
                serde_json::json!({ "endTimeUnixNano": "18446744073709551616" }),
            ),
            ("a value that is no object", attribute(serde_json::json!(5))),
            (
                "an int that is no number",
                attribute(serde_json::json!({ "intValue": "x" })),
            ),
        ] {
            assert!(span(extra).is_err(), "{why}");
        }
        assert!(js_spans(br#"{"resourceSpans": {}}"#).is_err(), "not a list");
        assert_eq!(js_spans(b"{}"), Ok(vec![]));
    }

    /// Why: a conversation's spans share a key whatever the SDK calls it: `gen_ai.conversation.id`
    /// before `session.id`, the last of its name, never an empty one.
    #[test]
    fn a_conversation_is_named_by_its_id_else_its_session() {
        let kv = |k: &str, v: &str| (k.to_string(), Value::Str(v.into()));
        assert_eq!(conversation_id(&[]), None);
        assert_eq!(conversation_id(&[kv("session.id", "s")]), Some("s"));
        let both = [
            kv("session.id", "s"),
            kv("gen_ai.conversation.id", "c1"),
            kv("gen_ai.conversation.id", "c2"),
        ];
        assert_eq!(conversation_id(&both), Some("c2"));
        assert_eq!(
            conversation_id(&[kv("gen_ai.conversation.id", ""), kv("session.id", "s")]),
            Some("s")
        );
        assert_eq!(
            conversation_id(&[("session.id".into(), Value::Int(1))]),
            None
        );
    }

    /// Why: an exporter reads a success as `{}` or an empty body, and a partial success as the
    /// count and the reason, in the encoding it sent.
    #[test]
    fn answers_are_otlp_successes_and_partial_successes() {
        assert_eq!(answer_body(false, 0, "", "rejectedSpans"), b"{}");
        assert!(answer_body(true, 0, "", "rejectedSpans").is_empty());
        let j: serde_json::Value =
            serde_json::from_slice(&answer_body(false, 2, "bad", "rejectedSpans")).unwrap();
        assert_eq!(j["partialSuccess"]["rejectedSpans"], "2");
        assert_eq!(
            answer_body(true, 2, "bad", "x"),
            [0x0a, 7, 0x08, 2, 0x12, 3, b'b', b'a', b'd']
        );
        assert_eq!(status_body(400, "no"), [0x08, 3, 0x12, 2, b'n', b'o']);
        assert_eq!(status_body(429, "")[1], 8);
        assert_eq!(status_body(503, "")[1], 14);
    }
}

#[test]
fn separate_schemas_round_trip_on_both_signals() {
    for (resource, scope) in [("r", "s"), ("r", ""), ("", "s")] {
        let span = serde_json::json!({"traceId":"11".repeat(16),"spanId":"22".repeat(8),"droppedAttributesCount":1,"droppedLinksCount":3,"droppedEventsCount":2});
        let mut rs = serde_json::json!({"scopeSpans":[{"spans":[span]}]});
        if !resource.is_empty() {
            rs["schemaUrl"] = resource.into();
        }
        if !scope.is_empty() {
            rs["scopeSpans"][0]["schemaUrl"] = scope.into();
        }
        let raw = serde_json::json!({"resourceSpans":[rs]}).to_string();
        let data = decode_json::<Span>(raw.as_bytes()).unwrap().records;
        let got = decode_protobuf::<Span>(&encode_spans(&data))
            .unwrap()
            .records;
        let v: Json = serde_json::from_slice(&encode_spans_json(&got)).unwrap();
        let group = &v["resourceSpans"][0];
        assert_eq!(group["schemaUrl"], rs["schemaUrl"]);
        assert_eq!(
            group["scopeSpans"][0]["schemaUrl"],
            rs["scopeSpans"][0]["schemaUrl"]
        );
        assert_eq!(
            decode_json::<Span>(&encode_spans_json(&got))
                .unwrap()
                .records,
            data
        );
        let logs = vec![Log {
            scope: got[0].scope.clone(),
            ..Default::default()
        }];
        let back = decode_protobuf::<Log>(&encode_logs(&logs)).unwrap().records;
        let v: Json = serde_json::from_slice(&encode_logs_json(&back)).unwrap();
        assert_eq!(v["resourceLogs"][0]["schemaUrl"], rs["schemaUrl"]);
        assert_eq!(
            v["resourceLogs"][0]["scopeLogs"][0]["schemaUrl"],
            rs["scopeSpans"][0]["schemaUrl"]
        );
    }
}
