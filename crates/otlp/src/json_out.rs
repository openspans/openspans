//! A span as OTLP/JSON, for what the router shows an operator (`/v1/debug/route`, `openspans test`).
use crate::{Span, Value};
use base64::Engine;
use serde_json::{Value as Json, json};

fn hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

fn value(v: &Value) -> Json {
    match v {
        Value::Empty => json!({}),
        Value::Str(s) => json!({ "stringValue": s }),
        Value::Bool(b) => json!({ "boolValue": b }),
        Value::Int(i) => json!({ "intValue": i.to_string() }),
        Value::Double(d) => json!({ "doubleValue": d }),
        Value::Bytes(b) => {
            json!({ "bytesValue": base64::engine::general_purpose::STANDARD.encode(b) })
        }
        Value::Array(a) => {
            json!({ "arrayValue": { "values": a.iter().map(value).collect::<Vec<_>>() } })
        }
        Value::Map(m) => json!({ "kvlistValue": { "values": kvs(m) } }),
    }
}

fn kvs(kv: &[(String, Value)]) -> Vec<Json> {
    kv.iter()
        .map(|(k, v)| json!({ "key": k, "value": value(v) }))
        .collect()
}

/// `s` as one `ExportTraceServiceRequest` in OTLP/JSON.
pub fn span_json(s: &Span) -> Json {
    let mut span = json!({
        "traceId": hex(&s.trace_id),
        "spanId": hex(&s.span_id),
        "name": s.name,
        "kind": s.kind,
        "startTimeUnixNano": s.start_ns.to_string(),
        "endTimeUnixNano": s.end_ns.to_string(),
        "attributes": kvs(&s.attributes),
        "status": { "code": s.status_code, "message": s.status_message },
        "events": s.events.iter().map(|e| json!({
            "timeUnixNano": e.time_ns.to_string(), "name": e.name, "attributes": kvs(&e.attributes),
        })).collect::<Vec<_>>(),
        "links": s.links.iter().map(|l| json!({
            "traceId": hex(&l.trace_id), "spanId": hex(&l.span_id), "attributes": kvs(&l.attributes),
        })).collect::<Vec<_>>(),
    });
    for (field, count) in [
        ("droppedAttributesCount", s.dropped_attributes),
        ("droppedEventsCount", s.dropped_events),
        ("droppedLinksCount", s.dropped_links),
    ] {
        if count > 0 {
            span[field] = json!(count);
        }
    }
    if let Some(p) = s.parent_span_id {
        span["parentSpanId"] = json!(hex(&p));
    }
    if !s.trace_state.is_empty() {
        span["traceState"] = json!(s.trace_state);
    }
    if s.flags != 0 {
        span["flags"] = json!(s.flags);
    }
    let mut ss = json!({ "spans": [span] });
    let sc = &s.scope;
    if !sc.name.is_empty()
        || !sc.version.is_empty()
        || !sc.attributes.is_empty()
        || sc.dropped_attributes > 0
    {
        let mut sc = json!({ "name": s.scope.name, "version": s.scope.version });
        if s.scope.dropped_attributes > 0 {
            sc["droppedAttributesCount"] = json!(s.scope.dropped_attributes);
        }
        if !s.scope.attributes.is_empty() {
            sc["attributes"] = json!(kvs(&s.scope.attributes));
        }
        ss["scope"] = sc;
    }
    if !s.scope.schema_url.is_empty() {
        ss["schemaUrl"] = json!(s.scope.schema_url);
    }
    let mut export = json!({ "resourceSpans": [{
        "resource": { "attributes": kvs(&s.resource) },
        "scopeSpans": [ss],
    }] });
    if !s.scope.resource_schema_url.is_empty() {
        export["resourceSpans"][0]["schemaUrl"] = json!(s.scope.resource_schema_url);
    }
    export
}

/// `spans` as one OTLP/JSON `ExportTraceServiceRequest`: spans of the same resource and scope
/// share a group, in first-seen order, and decode back to the spans as they are (JSON is for
/// destinations that read it: the protobuf encoder is `encode_spans`).
pub fn encode_spans_json(spans: &[Span]) -> Vec<u8> {
    // (spans of one resource and scope share their resourceSpans/scopeSpans, as protobuf does,
    // in the order each group is first seen: A, B, A is encoded A, A, B)
    let mut groups: Vec<(&Span, Vec<&Span>)> = vec![];
    for s in spans {
        let is = |f: &Span| f.scope == s.scope && crate::same_resource(&f.resource, &s.resource);
        let at = match groups.last() {
            Some((f, _)) if is(f) => Some(groups.len() - 1),
            _ => groups.iter().position(|(f, _)| is(f)),
        };
        match at {
            Some(i) => groups[i].1.push(s),
            None => groups.push((s, vec![s])),
        }
    }
    let resource_spans: Vec<Json> = groups
        .into_iter()
        .map(|(f, g)| {
            let one = span_json(f);
            let mut rs = one["resourceSpans"][0].clone();
            let mut ss = rs["scopeSpans"][0].clone();
            ss["spans"] = Json::Array(
                g.iter()
                    .map(|s| span_json(s)["resourceSpans"][0]["scopeSpans"][0]["spans"][0].clone())
                    .collect(),
            );
            rs["scopeSpans"] = json!([ss]);
            rs
        })
        .collect();
    serde_json::to_vec(&json!({ "resourceSpans": resource_spans })).expect("a JSON value")
}

fn log_json(l: &crate::Log) -> Json {
    let mut r = json!({
        "timeUnixNano": l.time_ns.to_string(),
        "observedTimeUnixNano": l.observed_ns.to_string(),
        "severityNumber": l.severity_number,
        "severityText": l.severity_text,
        "eventName": l.event_name,
        "body": value(&l.body),
        "attributes": kvs(&l.attributes),
        "droppedAttributesCount": l.dropped_attributes,
    });
    if let Some(t) = l.trace_id {
        r["traceId"] = json!(hex(&t));
    }
    if let Some(s) = l.span_id {
        r["spanId"] = json!(hex(&s));
    }
    if l.flags != 0 {
        r["flags"] = json!(l.flags);
    }
    let mut sl = json!({ "logRecords": [r] });
    let sc = &l.scope;
    if !sc.name.is_empty()
        || !sc.version.is_empty()
        || !sc.attributes.is_empty()
        || sc.dropped_attributes > 0
    {
        let mut sc = json!({ "name": l.scope.name, "version": l.scope.version });
        if l.scope.dropped_attributes > 0 {
            sc["droppedAttributesCount"] = json!(l.scope.dropped_attributes);
        }
        if !l.scope.attributes.is_empty() {
            sc["attributes"] = json!(kvs(&l.scope.attributes));
        }
        sl["scope"] = sc;
    }
    if !l.scope.schema_url.is_empty() {
        sl["schemaUrl"] = json!(l.scope.schema_url);
    }
    let mut export = json!({ "resourceLogs": [{
        "resource": { "attributes": kvs(&l.resource) },
        "scopeLogs": [sl],
    }] });
    if !l.scope.resource_schema_url.is_empty() {
        export["resourceLogs"][0]["schemaUrl"] = json!(l.scope.resource_schema_url);
    }
    export
}

/// `logs` as one OTLP/JSON `ExportLogsServiceRequest`: logs of the same resource and scope share
/// a group, in first-seen order, as `encode_logs` does in protobuf.
pub fn encode_logs_json(logs: &[crate::Log]) -> Vec<u8> {
    let mut groups: Vec<(&crate::Log, Vec<&crate::Log>)> = vec![];
    for l in logs {
        let is =
            |f: &crate::Log| f.scope == l.scope && crate::same_resource(&f.resource, &l.resource);
        let at = match groups.last() {
            Some((f, _)) if is(f) => Some(groups.len() - 1),
            _ => groups.iter().position(|(f, _)| is(f)),
        };
        match at {
            Some(i) => groups[i].1.push(l),
            None => groups.push((l, vec![l])),
        }
    }
    let resource_logs: Vec<Json> = groups
        .into_iter()
        .map(|(f, g)| {
            let one = log_json(f);
            let mut rl = one["resourceLogs"][0].clone();
            let mut sl = rl["scopeLogs"][0].clone();
            sl["logRecords"] = Json::Array(
                g.iter()
                    .map(|l| {
                        log_json(l)["resourceLogs"][0]["scopeLogs"][0]["logRecords"][0].clone()
                    })
                    .collect(),
            );
            rl["scopeLogs"] = json!([sl]);
            rl
        })
        .collect();
    serde_json::to_vec(&json!({ "resourceLogs": resource_logs })).expect("a JSON value")
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: a destination that reads OTLP/JSON must see exactly the spans the protobuf encoder sends.
    #[test]
    fn a_batch_in_json_decodes_to_the_spans_protobuf_carries() {
        let spans: Vec<Span> = (1..4u8)
            .map(|n| Span {
                trace_id: [n; 16],
                span_id: [n; 8],
                name: format!("s{n}"),
                start_ns: u64::MAX - 1,
                attributes: vec![("i".into(), Value::Int(i64::MIN))],
                resource: vec![("service.name".to_string(), Value::Str("svc".into()))].into(),
                ..Span::default()
            })
            .collect();
        let js = crate::decode_json::<Span>(&encode_spans_json(&spans)).unwrap();
        let pb = crate::decode_protobuf::<Span>(&crate::encode_spans(&spans)).unwrap();
        assert_eq!((js.records, pb.records), (spans.clone(), spans));
        assert!(
            crate::decode_json::<Span>(&encode_spans_json(&[]))
                .unwrap()
                .records
                .is_empty()
        );
        let j: Json = serde_json::from_slice(&encode_spans_json(&[Span::default()])).unwrap();
        assert_eq!(
            j["resourceSpans"][0]["scopeSpans"][0]["spans"][0]["startTimeUnixNano"],
            "0"
        );
    }

    /// Why: what an operator reads in a route test decodes back to the span it describes.
    /// Why: a destination with `encoding: json` gets logs it can decode back unchanged.
    #[test]
    fn a_batch_of_logs_in_json_decodes_to_the_same_logs() {
        let logs = vec![crate::Log {
            time_ns: 7,
            observed_ns: 8,
            severity_number: 9,
            severity_text: "INFO".into(),
            event_name: "e".into(),
            body: Value::Str("hi".into()),
            attributes: vec![("k".into(), Value::Int(1))],
            trace_id: Some([1; 16]),
            span_id: Some([2; 8]),
            resource: vec![("service.name".to_string(), Value::Str("s".into()))].into(),
            ..crate::Log::default()
        }];
        let back = crate::decode_json::<crate::Log>(&encode_logs_json(&logs)).unwrap();
        assert_eq!(back.records, logs);
        let two = vec![logs[0].clone(), logs[0].clone()];
        let j: Json = serde_json::from_slice(&encode_logs_json(&two)).unwrap();
        assert_eq!(
            j["resourceLogs"].as_array().unwrap().len(),
            1,
            "logs of one resource and scope share a group"
        );
        assert_eq!(
            crate::decode_json::<crate::Log>(&encode_logs_json(&two))
                .unwrap()
                .records,
            two
        );
        let mut other = logs[0].clone();
        other.scope.version = "other".into();
        let j: Json = serde_json::from_slice(&encode_logs_json(&[logs[0].clone(), other])).unwrap();
        assert_eq!(j["resourceLogs"].as_array().unwrap().len(), 2);
    }

    #[test]
    fn a_span_shown_decodes_back_to_the_same_span() {
        let s = Span {
            trace_id: [1; 16],
            span_id: [2; 8],
            parent_span_id: Some([3; 8]),
            name: "chat".into(),
            start_ns: 5,
            end_ns: 9,
            attributes: vec![
                ("a".into(), Value::Str("x".into())),
                ("n".into(), Value::Int(-3)),
                (
                    "m".into(),
                    Value::Map(vec![("k".into(), Value::Bool(true))]),
                ),
            ],
            resource: vec![("service.name".to_string(), Value::Str("svc".into()))].into(),
            ..Span::default()
        };
        let back =
            crate::decode_json::<Span>(&serde_json::to_vec(&span_json(&s)).unwrap()).unwrap();
        assert_eq!(back.records, [s]);
    }
}
