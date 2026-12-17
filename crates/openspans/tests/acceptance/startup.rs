//! What an operator sees at start: a good config runs, a bad one refuses, with the reason and a nonzero exit.
use crate::support::*;
use std::process::Stdio;

fn run(args: &[&str], path: &std::path::Path) -> (i32, String) {
    let out = binary()
        .args(args)
        .arg("--config")
        .arg(path)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .output()
        .unwrap();
    let text = format!(
        "{}{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    (out.status.code().unwrap_or(-1), text)
}

/// A config that would not hold stops the router before it listens, saying what and where.
#[test]
fn a_bad_config_refuses_to_start() {
    let dir = tempfile::tempdir().unwrap();
    for (bad, why) in [
        (
            "destinations: {a: {url: 'https://x.example.com', retries: 3}}",
            "unknown field `retries`",
        ),
        (
            "destinations: {a: {url: 'http://x.example.com'}}",
            "https only",
        ),
        ("routing: {routes: [{name: r, to: [nowhere]}]}", "nowhere"),
        (
            "destinations: {a: {url: 'https://x.example.com', headers: {k: '${env:OPENSPANS_SURELY_UNSET}'}}}",
            "OPENSPANS_SURELY_UNSET",
        ),
        ("transforms: {t: {redact: {patterns: ['(']}}}", "patterns"),
        (
            "ingest: {auth: {mode: bearer, keys: {k: {tenant: t}}}, passthrough_headers: [Authorization]}",
            "carries the router's own key",
        ),
        ("this: is: not: yaml", "YAML"),
    ] {
        let path = write(dir.path(), "bad.yaml", bad);
        for command in ["run", "check"] {
            let (code, text) = run(&[command], &path);
            assert_eq!(code, 2, "{command} {bad}\n{text}");
            assert!(
                text.contains(why),
                "{command} {bad}: wanted {why:?} in\n{text}"
            );
        }
    }
    let (code, text) = run(&["run"], &dir.path().join("missing.yaml"));
    assert_eq!(code, 2);
    assert!(text.contains("missing.yaml"), "{text}");
}

/// A secret is named in an error, never shown.
#[test]
fn a_secret_is_never_printed() {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("key"), "hunter2-secret").unwrap();
    let text = format!(
        "server: {{secrets_dir: {}}}\ndestinations: {{a: {{url: 'http://x.example.com', headers: {{k: '${{secret:key}}'}}}}}}",
        dir.path().display()
    );
    let path = write(dir.path(), "c.yaml", &text);
    let (code, out) = run(&["check"], &path);
    assert_eq!(code, 2);
    assert!(!out.contains("hunter2"), "{out}");
}

/// The example config is valid, and the router runs on it.
#[test]
fn the_example_config_checks() {
    let example =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../../examples/config.yaml");
    let (code, text) = run(&["check"], &example);
    assert_eq!(code, 0, "{text}");
    assert!(text.contains("ok"), "{text}");
}

/// A port already in use stops the router, saying which.
#[tokio::test]
async fn a_port_in_use_refuses_to_start() {
    let held = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let port = held.local_addr().unwrap().port();
    let dir = tempfile::tempdir().unwrap();
    let path = write(
        dir.path(),
        "c.yaml",
        &format!("server: {{otlp_http: '127.0.0.1:{port}'}}\n"),
    );
    let (code, text) = run(&["run"], &path);
    assert_eq!(code, 2);
    assert!(
        text.contains("otlp_http") && text.contains(&port.to_string()),
        "{text}"
    );
}

/// The quick start listens on fixed ports. When one is taken, and something else answers 200 on
/// the admin port, the harness must not call the quick start ready: it reports the bind error.
#[tokio::test]
async fn a_quick_start_that_lost_a_port_is_not_ready_whoever_answers_readyz() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let turn = quick_start_turn().await;
    let _taken = std::net::TcpListener::bind("127.0.0.1:4318").unwrap();
    let stranger = tokio::net::TcpListener::bind("127.0.0.1:8888")
        .await
        .unwrap();
    tokio::spawn(async move {
        loop {
            let Ok((mut s, _)) = stranger.accept().await else {
                return;
            };
            tokio::spawn(async move {
                let _ = s.read(&mut [0; 1024]).await;
                let ok = b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n";
                let _ = s.write_all(ok).await;
            });
        }
    });
    let started = std::time::Instant::now();
    let env = [
        ("OPENSPANS_DESTINATIONS", "a=http://127.0.0.1:1/v1/traces"),
        ("OPENSPANS_KEY", "quick-start-key-0123456789"),
    ];
    let why = match Router::try_quick_start(&env, turn).await {
        Ok(_) => panic!("ready, though it could not bind and a stranger answered /readyz"),
        Err(why) => why,
    };
    assert!(why.contains("Address already in use"), "{why}");
    assert!(
        started.elapsed() < std::time::Duration::from_secs(10),
        "the bind error is reported at once, not at the timeout"
    );
}
