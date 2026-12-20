#![no_main]
use libfuzzer_sys::fuzz_target;
use otlp::{Event, Span, Value};
use router::transform::{Plan, TransformConfig, apply};
use std::sync::OnceLock;

fn plan() -> &'static Plan {
    static PLAN: OnceLock<Plan> = OnceLock::new();
    PLAN.get_or_init(|| {
        let t: TransformConfig = serde_json::from_value(serde_json::json!({"redact": {
            "patterns": ["email", "phone", "credit_card", "ssn", "iban", "ip", "api_key", "jwt"],
            "with": "hash", "key": "k"
        }}))
        .unwrap();
        Plan::of(&t).unwrap()
    })
}

fuzz_target!(|text: &str| {
    let s = || Value::Str(text.to_string());
    let span = Span {
        name: text.to_string(),
        status_message: text.to_string(),
        attributes: vec![
            (text.to_string(), s()),
            ("a".into(), Value::Array(vec![s()])),
        ],
        events: vec![Event {
            name: text.to_string(),
            attributes: vec![("e".into(), s())],
            ..Default::default()
        }],
        ..Default::default()
    };
    let out = apply(plan(), span);
    // idempotent: redacting what is redacted changes nothing
    let again = apply(plan(), out.clone());
    assert_eq!(
        format!("{:?}", out.attributes),
        format!("{:?}", again.attributes)
    );
});
