//! `openspans doctor`: what a person's own spans hold, told without repeating any of it.
use crate::support::*;
use std::io::{BufRead, BufReader, Read};
use std::process::{Command, Stdio};

macro_rules! capture {
    ($name:literal) => {
        concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../router/tests/fixtures/conventions/",
            $name
        )
    };
}
const CLAUDE: &str = capture!("claude_code.json");

fn doctor(args: &[&str]) -> String {
    let o = binary().arg("doctor").args(args).output().unwrap();
    assert!(o.status.success(), "{}", String::from_utf8_lossy(&o.stderr));
    String::from_utf8(o.stdout).unwrap()
}

/// The report's lines with their padding collapsed, so an assertion reads as a sentence.
fn squeezed(report: &str) -> String {
    let line = |l: &str| l.split_whitespace().collect::<Vec<_>>().join(" ");
    report.lines().map(line).collect::<Vec<_>>().join("\n")
}

fn has(report: &str, lines: &[&str]) {
    let text = squeezed(report);
    for l in lines {
        assert!(text.contains(l), "{l:?} is not in:\n{report}");
    }
}

/// What the report says of the Claude Code capture, however it got there.
fn says_what_claude_code_sent(report: &str) {
    has(
        report,
        &[
            "6 spans in 1 trace from claude-code",
            "2 model calls claude-opus-5-6 (2)",
            "1 tool call Bash (1)",
            "3 others",
            "format gen_ai",
            "tokens 1924 in, 14 out",
            "What `content: drop` removes",
            "user_prompt 1 span",
            "full_command 1 span",
        ],
    );
}

#[test]
fn a_real_capture_is_reported_from_a_file() {
    says_what_claude_code_sent(&doctor(&[CLAUDE]));
}

/// Why: the Vercel AI SDK puts the model and tokens on the outer span too: counted twice, the
/// report would double what a person spent.
#[test]
fn an_outer_span_does_not_count_its_model_call_twice() {
    has(
        &doctor(&[capture!("vercel_ai.json")]),
        &[
            "1 model call gpt-4o-mini (1)",
            "1 other",
            "tokens 80 in, 20 out",
            "cost $0.000024",
        ],
    );
}

/// Why: the report is pasted into tickets and chats. It names fields, spans and patterns, and
/// never repeats a value, not even from a name that holds one.
#[test]
fn no_value_is_ever_printed() {
    let (email, card) = ("zanzibar.quux@example.org", "4111 1111 1111 1111");
    let key = "sk-ant-api03-Zq9xWv8uTs7rQp6oNm5lKj4i";
    let prompt = "Flibbertigibbet wombats juggle turquoise marmalade";
    let s = |v: &str| serde_json::json!({ "stringValue": v });
    let kv = |k: &str, v: &str| serde_json::json!({"key": k, "value": s(v)});
    let export = serde_json::json!({"resourceSpans": [{
        "resource": {"attributes": [kv("service.name", &format!("bot-{email}"))]},
        "scopeSpans": [{"scope": {"name": email}, "spans": [{
            "traceId": "0102030405060708090a0b0c0d0e0f10", "spanId": "0102030405060708",
            "name": format!("ask {email}\u{1b}[2J\u{202e}"),
            "traceState": format!("k={email}"),
            "events": [{"name": "123-45-6789"}, {"name": format!("mail to {email}")}],
            "attributes": [
                kv("traceloop.entity.name", &format!("mail to {email}")),
                kv("llm.input_messages.0.message.content", &format!("{prompt} {email}")),
                kv("llm.input_messages.1.message.content", &format!("pay with {card}")),
                kv("llm.model_name", &format!("ft:{key}")),
                kv("gen_ai.tool.name", &format!("mail_{email}")),
                kv("user.id", email),
                kv(&format!("note.{email}"), key),
            ],
        }]}],
    }]});
    let dir = tempfile::tempdir().unwrap();
    let trace = write(dir.path(), "t.json", &export.to_string());
    let report = doctor(&[trace.to_str().unwrap()]);
    has(
        &report,
        &[
            "llm.input_messages.*.message.content 1 span credit_card in 1, email in 1",
            "span name 1 span email in 1",
            "Personal data that it keeps",
            "user.id 1 span email in 1",
        ],
    );
    let (removed, kept) = report.split_once("Personal data").unwrap();
    has(removed, &["event name 1 span email in 1"]);
    has(removed, &["traceloop.entity.name 1 span email in 1"]);
    has(
        kept,
        &[
            "event name 1 span ssn in 1",
            "scope name 1 span email in 1",
            "trace state 1 span email in 1",
        ],
    );
    for secret in [email, card, key].into_iter().chain(prompt.split(' ')) {
        assert!(!report.contains(secret), "{secret:?} is in:\n{report}");
    }
    assert!(!report.contains(['\u{1b}', '\u{202e}', '@']), "{report}");
}

/// `doctor` receiving, once it has said how to reach it.
fn listen() -> (std::process::Child, impl Read) {
    let mut child = binary()
        .arg("doctor")
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut said = BufReader::new(child.stderr.take().unwrap());
    let mut line = String::new();
    while !line.contains("Ctrl-C") {
        line.clear();
        assert!(said.read_line(&mut line).unwrap() > 0, "it stopped early");
    }
    (child, said)
}

fn interrupted((mut child, _said): (std::process::Child, impl Read)) -> String {
    // (Ctrl-C is heard from the first turn of the server's loop, just after it says it listens)
    std::thread::sleep(std::time::Duration::from_millis(100));
    let kill = Command::new("kill")
        .args(["-INT", &child.id().to_string()])
        .status();
    assert!(kill.unwrap().success());
    let mut report = String::new();
    let mut out = child.stdout.take().unwrap();
    out.read_to_string(&mut report).unwrap();
    assert!(child.wait().unwrap().success());
    report
}

/// One test, because `doctor` listens where SDKs send by default: 4318 and 4317.
#[tokio::test(flavor = "multi_thread")]
async fn listening_reports_what_arrived_when_interrupted() {
    let running = listen();
    let sent = reqwest::Client::new()
        .post("http://127.0.0.1:4318/v1/traces")
        .header("content-type", "application/json")
        .body(std::fs::read(CLAUDE).unwrap())
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200);
    says_what_claude_code_sent(&interrupted(running));

    // (memory is bounded: past what it keeps, spans are counted, not held)
    let running = listen();
    let many = vec![otlp::Span::default(); 10_001];
    let sent = reqwest::Client::new()
        .post("http://127.0.0.1:4318/v1/traces")
        .header("content-type", "application/x-protobuf")
        .body(otlp::encode_spans(&many))
        .send()
        .await
        .unwrap();
    assert_eq!(sent.status(), 200);
    has(
        &interrupted(running),
        &["10000 spans in 1 trace", "past what doctor keeps: 1 span"],
    );

    let report = interrupted(listen());
    has(&report, &["No spans", "4318", "4317", "OTLP"]);
    assert_eq!(report.lines().count(), 2, "{report}");
}
