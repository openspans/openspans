//! The command line: `check`, `test`, `presets`, `version`, a reader that leaves early, and the
//! env-only quick start.
use crate::support::*;
use std::process::Stdio;

fn out(args: &[&str], env: &[(&str, &str)]) -> (i32, String, String) {
    let mut c = binary();
    c.args(args).envs(env.iter().copied());
    let o = c
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    (
        o.status.code().unwrap_or(-1),
        String::from_utf8_lossy(&o.stdout).into(),
        String::from_utf8_lossy(&o.stderr).into(),
    )
}

#[test]
fn version_and_presets_are_printed() {
    let (code, text, _) = out(&["version"], &[]);
    assert_eq!(
        (code, text.trim()),
        (0, concat!("openspans ", env!("CARGO_PKG_VERSION")))
    );
    let (code, text, _) = out(&["presets"], &[]);
    assert_eq!(code, 0);
    assert!(
        text.contains("langfuse") && text.contains("public_key") && text.contains("otel_collector"),
        "{text}"
    );
    assert!(
        text.contains("verified: verified (2026-12-17:")
            && text.contains("verified: unverified (as of 2026-12-17:")
            && !text.contains("(verified ")
            && !text.contains("(unverified ")
            && !text.contains("(as of as of "),
        "presets say what is verified and when without doubled labels: {text}"
    );
}

/// `check --probe` sends each destination an empty export: one that answers passes, one that does not fails the check.
#[tokio::test(flavor = "multi_thread")]
async fn check_probe_reaches_each_destination() {
    let a = Destination::start(Answer::Ok).await;
    let dir = tempfile::tempdir().unwrap();
    let good = write(
        dir.path(),
        "good.yaml",
        &format!(
            "destinations: {{a: {{url: {}, allow_private: true}}}}",
            a.url()
        ),
    );
    let p = good.to_str().unwrap();
    let (code, text, err) = out(&["check", "--probe", "--config", p], &[]);
    assert_eq!(code, 0, "{text}{err}");
    assert!(text.contains("a: HTTP 200"), "{text}");
    assert_eq!(*a.requests.lock().unwrap(), 1);
    let bad = write(
        dir.path(),
        "bad.yaml",
        &format!(
            "destinations: {{d: {{url: {}, allow_private: true, retry: {{timeout: 300ms}}}}}}",
            dead_url()
        ),
    );
    let (code, text, err) = out(
        &["check", "--probe", "--config", bad.to_str().unwrap()],
        &[],
    );
    assert_eq!(code, 2, "{text}{err}");
    assert!(
        text.contains("d: no answer") && err.contains("not reachable"),
        "{text}{err}"
    );
    let (code, _, _) = out(&["check", "--config", bad.to_str().unwrap()], &[]);
    assert_eq!(code, 0, "without --probe nothing is sent");
}

const ONE_SPAN: &str = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"s"}]}]}]}"#;

/// A pipe whose reader has already left, as `| head` does once it has its lines.
fn unread() -> std::io::PipeWriter {
    std::io::pipe().unwrap().1
}

/// Why: `openspans doctor … | head -9` ended in a panic. A reader that has what it wanted is no
/// error: the command says nothing about it and keeps its exit code, a failed probe's included.
#[test]
fn a_reader_that_leaves_early_ends_a_printing_command_quietly() {
    let dir = tempfile::tempdir().unwrap();
    let span = write(dir.path(), "span.json", ONE_SPAN);
    let empty = write(dir.path(), "empty.json", "{}");
    let config = format!(
        "destinations: {{d: {{url: {}, allow_private: true, retry: {{timeout: 300ms}}}}}}",
        dead_url()
    );
    let config = write(dir.path(), "config.yaml", &config);
    let [span, empty, config] = [&span, &empty, &config].map(|p| p.to_str().unwrap());
    let failed = "error: not reachable or not accepted: d\n";
    for (args, code, says) in [
        (&["version"][..], 0, ""),
        (&["presets"], 0, ""),
        (&["doctor", span], 0, ""),
        (&["doctor", empty], 0, ""),
        (&["test", "--config", config, span], 0, ""),
        (&["check", "--config", config], 0, ""),
        (&["check", "--probe", "--config", config], 2, failed),
    ] {
        let o = binary().args(args).stdout(unread()).output().unwrap();
        let err = String::from_utf8_lossy(&o.stderr);
        assert_eq!((o.status.code(), &*err), (Some(code), says), "{args:?}");
    }
    // (a warning goes to stderr: nobody reading that is no error either)
    let config = "destinations: {d: {url: 'https://x.example.com', headers: {k: '${env:EMPTY}'}}}";
    let config = write(dir.path(), "empty.yaml", config);
    let mut check = binary();
    check.args(["check", "--config", config.to_str().unwrap()]);
    check.env("EMPTY", "").stdout(unread()).stderr(unread());
    assert_eq!(check.status().unwrap().code(), Some(0));
}

/// Why: only the printing commands end with their reader. A router whose log nobody reads any
/// more still delivers.
#[tokio::test(flavor = "multi_thread")]
async fn a_router_whose_log_reader_left_keeps_delivering() {
    let a = Destination::start(Answer::Ok).await;
    let ports = Ports::new();
    let dir = tempfile::tempdir().unwrap();
    let config = ports.config(&format!(
        "destinations: {{a: {{url: {}, allow_private: true}}}}\nrouting: {{default: {{to: [a]}}}}\n",
        a.url()
    ));
    let config = write(dir.path(), "config.yaml", &config);
    let mut run = tokio::process::Command::from(binary())
        .args(["run", "--config", config.to_str().unwrap()])
        .stdout(unread())
        .stderr(Stdio::null())
        .kill_on_drop(true)
        .spawn()
        .unwrap();
    let http = reqwest::Client::new();
    for _ in 0..500 {
        let post = http
            .post(format!("http://127.0.0.1:{}/v1/traces", ports.otlp))
            .header("content-type", "application/json")
            .body(ONE_SPAN);
        if post.send().await.is_ok() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    }
    wait_until("the span to arrive", || a.received() == 1).await;
    assert!(run.try_wait().unwrap().is_none(), "the router ended");
}

/// `openspans test` gives offline the same answer the running router's `/v1/debug/route` does.
#[tokio::test]
async fn test_answers_as_the_debug_endpoint_does() {
    let a = Destination::start(Answer::Ok).await;
    let router = Router::spawn(|p| p.config(&format!("destinations:\n  a: {{url: {}, allow_private: true}}\ntransforms:\n  pii: {{redact: {{patterns: [email]}}}}\nrouting:\n  routes:\n    - {{name: scrub, to: [a], transforms: [pii]}}\n", a.url()))).await;
    let span = r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"s","attributes":[{"key":"n","value":{"stringValue":"me@x.io"}}]}]}]}]}"#;
    let span_file = write(router.dir.path(), "span.json", span);
    let config = router.dir.path().join("config.yaml");
    let (code, text, err) = out(
        &[
            "test",
            "--config",
            config.to_str().unwrap(),
            span_file.to_str().unwrap(),
        ],
        &[],
    );
    assert_eq!(code, 0, "{text}{err}");
    let offline: serde_json::Value = serde_json::from_str(&text).unwrap();
    let live = reqwest::Client::new()
        .post(format!(
            "http://127.0.0.1:{}/v1/debug/route",
            router.ports.admin
        ))
        .body(span)
        .send()
        .await
        .unwrap();
    let live: serde_json::Value = serde_json::from_slice(&live.bytes().await.unwrap()).unwrap();
    assert_eq!(offline, live);
    assert!(text.contains("[REDACTED]") && !text.contains("me@x.io"));
    let (code, _, err) = out(
        &["test", "--config", config.to_str().unwrap(), "missing.json"],
        &[],
    );
    assert_eq!(code, 2);
    assert!(err.contains("missing.json"));
}

/// `preset: raindrop` is checked with its write key from the environment (and refused without it,
/// the key never printed), `test` shows the model span Raindrop would get in GenAI 1.37, and
/// `presets` says it maps to that by default.
#[test]
fn a_raindrop_destination_is_checked_and_tested_in_genai_1_37() {
    let dir = tempfile::tempdir().unwrap();
    let config = write(
        dir.path(),
        "config.yaml",
        "destinations:\n  raindrop:\n    preset: raindrop\n    api_key: ${env:RAINDROP_WRITE_KEY}\nrouting: {default: {to: [raindrop]}}\n",
    );
    let c = config.to_str().unwrap();
    let key = [("RAINDROP_WRITE_KEY", "rk-secret")];
    let (code, text, err) = out(&["check", "--config", c], &key);
    assert_eq!(code, 0, "{text}{err}");
    assert!(text.contains("1 destinations"), "{text}");
    let (code, text, err) = out(&["check", "--config", c], &[]);
    assert_eq!(code, 2, "{text}{err}");
    assert!(err.contains("${env:RAINDROP_WRITE_KEY}"), "{err}");
    let span = write(
        dir.path(),
        "span.json",
        r#"{"resourceSpans":[{"scopeSpans":[{"spans":[{"traceId":"01010101010101010101010101010101","spanId":"0101010101010101","name":"ChatCompletion","attributes":[{"key":"llm.provider","value":{"stringValue":"openai"}},{"key":"llm.model_name","value":{"stringValue":"gpt-4o"}},{"key":"llm.token_count.prompt","value":{"intValue":"12"}},{"key":"llm.input_messages.0.message.role","value":{"stringValue":"user"}},{"key":"llm.input_messages.0.message.content","value":{"stringValue":"hi"}}]}]}]}]}"#,
    );
    let (code, text, err) = out(&["test", "--config", c, span.to_str().unwrap()], &key);
    assert_eq!(code, 0, "{text}{err}");
    let got: serde_json::Value = serde_json::from_str(&text).unwrap();
    let sent = got["spans"][0]["destinations"]["raindrop"]["span"].to_string();
    for k in [
        "gen_ai.input.messages",
        "gen_ai.system",
        "gen_ai.usage.input_tokens",
    ] {
        assert!(sent.contains(k), "{k}: {sent}");
    }
    assert!(!text.contains("rk-secret") && !err.contains("rk-secret"));
    let (code, text, _) = out(&["presets"], &[]);
    assert_eq!(code, 0);
    assert!(
        text.contains("raindrop (otlp)\n    needs: api_key\n    map: genai_1_37\n"),
        "{text}"
    );
}

/// A server that refuses a login may quote it: what the client library logs of that stays out of
/// `check --probe`, whose output ends up in CI logs.
#[test]
fn a_probe_never_prints_a_token_the_server_quotes_back() {
    use std::io::{BufRead, Write};
    let server = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let config = format!(
        "destinations: {{bus: {{kind: nats, servers: 'nats://{}', subject: llm, token: '${{env:TOKEN}}', allow_private: true}}}}",
        server.local_addr().unwrap()
    );
    std::thread::spawn(move || {
        for client in server.incoming() {
            let mut client = client.unwrap();
            let _ = client.write_all(b"INFO {\"server_id\":\"x\",\"version\":\"2.10.0\",\"max_payload\":1048576,\"auth_required\":true}\r\n");
            let mut login = String::new();
            let _ = std::io::BufReader::new(&client).read_line(&mut login);
            let _ = client.write_all(format!("-ERR '{}'\r\n", login.trim()).as_bytes());
        }
    });
    let dir = tempfile::tempdir().unwrap();
    let config = write(dir.path(), "config.yaml", &config);
    let args = ["check", "--probe", "--config", config.to_str().unwrap()];
    let (code, text, err) = out(&args, &[("TOKEN", "hunter2hunter2")]);
    assert_eq!(code, 2, "{text}{err}");
    assert_eq!(err, "error: not reachable or not accepted: bus\n");
    assert!(!text.contains("hunter2"), "{text}");
}

/// A variable that is set but empty (`KEY=` in an env file, a CI secret nobody created) gives a
/// destination an empty key, and it refuses every span: `check` names the variable, and only that one.
#[test]
fn check_names_a_secret_that_is_empty() {
    let dir = tempfile::tempdir().unwrap();
    let config = write(
        dir.path(),
        "config.yaml",
        "destinations: {a: {preset: langfuse, public_key: '${env:PUBLIC}', secret_key: '${env:SECRET}'}}",
    );
    let args = ["check", "--config", config.to_str().unwrap()];
    for empty in ["", " "] {
        let (code, text, err) = out(&args, &[("PUBLIC", "pk-1"), ("SECRET", empty)]);
        assert_eq!(code, 0, "a warning, not a refusal: {err}");
        assert!(text.contains("ok (1 destinations"), "{text}");
        assert!(
            err.contains("${env:SECRET}: its value is empty") && !err.contains("PUBLIC"),
            "{err}"
        );
    }
    let (code, _, err) = out(&args, &[("PUBLIC", "pk-1"), ("SECRET", "sk-1")]);
    assert_eq!((code, err.as_str()), (0, ""));
}

/// With no config file, `OPENSPANS_DESTINATIONS` is a config that routes everything to those endpoints.
#[test]
fn the_env_only_quick_start_is_a_config() {
    let env = [
        (
            "OPENSPANS_DESTINATIONS",
            "langfuse=http://127.0.0.1:4318, jaeger=http://127.0.0.1:14318/v1/traces",
        ),
        ("OPENSPANS_KEY", "quick-start-key-0123456789"),
    ];
    let (code, text, err) = out(&["check"], &env);
    assert_eq!(code, 0, "{text}{err}");
    assert!(text.contains("2 destinations"), "{text}");
    let env = [env[1], ("OPENSPANS_DESTINATIONS", "nourl")];
    let (code, _, err) = out(&["check"], &env);
    assert_eq!(code, 2);
    assert!(err.contains("name=url"), "{err}");
}

/// The quick start listens on every interface: without `OPENSPANS_KEY` it would relay anyone's
/// spans to your destinations, so it refuses to start, saying which variable to set.
#[test]
fn the_quick_start_refuses_to_start_without_a_key() {
    let env = [("OPENSPANS_DESTINATIONS", "a=http://127.0.0.1:1")];
    let (code, _, err) = out(&["check"], &[env[0], ("OPENSPANS_KEY", "")]);
    assert_eq!(code, 2, "an empty key is no key: {err}");
    // (a `run` that started would serve until killed: wait a bounded time for its exit)
    let mut run = binary()
        .arg("run")
        .envs(env)
        .stdout(Stdio::null())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let start = std::time::Instant::now();
    let status = loop {
        if let Some(s) = run.try_wait().unwrap() {
            break s;
        }
        if start.elapsed() > std::time::Duration::from_secs(10) {
            run.kill().unwrap();
            panic!("the quick start ran without a key");
        }
        std::thread::sleep(std::time::Duration::from_millis(20));
    };
    let err = std::io::read_to_string(run.stderr.take().unwrap()).unwrap();
    assert!(
        status.code() == Some(2) && err.contains("OPENSPANS_KEY"),
        "{err}"
    );
}
