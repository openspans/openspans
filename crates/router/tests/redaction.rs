//! What an agent's trace leaks, planted in the shapes coding agents record it (shell output,
//! `.env` files, JSON inside JSON, headers, attributes), and what must come through untouched.
use otlp::{Log, Span, Value};
use router::transform::{Plan, TransformConfig, apply, apply_log};

const PATTERNS: [&str; 5] = [
    "api_key",
    "private_key",
    "secret",
    "url_password",
    "home_path",
];

fn plan(with: &str) -> Plan {
    let t: TransformConfig = serde_json::from_value(serde_json::json!({
        "redact": {"patterns": PATTERNS, "with": with, "key": "k"}
    }))
    .unwrap();
    Plan::of(&t).unwrap()
}

fn redact(with: &str, text: &str) -> String {
    let log = Log {
        body: Value::Str(text.into()),
        ..Log::default()
    };
    let Value::Str(out) = apply_log(&plan(with), log).body else {
        panic!("the body stays a string")
    };
    out
}

/// (text, what must not be left of it, what must still be there)
fn planted() -> Vec<(String, &'static str, &'static str)> {
    let mut all: Vec<(String, &str, &str)> = [
        // settings and .env files
        ("DB_PASSWORD=hunter2x\nPORT=5432", "hunter2x", "PORT=5432"),
        (
            "export AWS_SECRET_ACCESS_KEY='wJalrXUtnFEMI/K7MDENG'",
            "wJalrXUtnFEMI",
            "AWS_SECRET_ACCESS_KEY",
        ),
        (
            "password: s3cr3t-pa55\nuser: bob",
            "s3cr3t-pa55",
            "user: bob",
        ),
        (
            "password = \"correct horse battery\" # note",
            "horse",
            "# note",
        ),
        (
            "API_KEY_2=0123456789abcdef",
            "0123456789abcdef",
            "API_KEY_2=",
        ),
        (
            "Server=db;Password=Zx9!mmQp;Database=app",
            "Zx9!mmQp",
            "Database=app",
        ),
        ("password=$ecretStart1", "ecretStart1", "password="),
        (
            "GET /cb?token=a1b2c3d4e5&state=ok",
            "a1b2c3d4e5",
            "&state=ok",
        ),
        // JSON, JSON in a string, and JSON in that
        (
            r#"{"password":"pa\"ss\\word","port":5432}"#,
            r"\\word",
            r#""port":5432"#,
        ),
        (
            r#"{"out":"{\"clientSecret\":\"abc\\\\def-9\",\"n\":1}"}"#,
            "def-9",
            r#"\"n\":1"#,
        ),
        (
            r#"{"out":"DB_PASSWORD=hunter2x\nPORT=1"}"#,
            "hunter2x",
            r"\nPORT=1",
        ),
        (
            r#"{"accessToken": "tok-value-1"}"#,
            "tok-value-1",
            "accessToken",
        ),
        // command lines and headers
        (
            "mysql --password hunter2x --host db",
            "hunter2x",
            "--host db",
        ),
        // (one secret on the way to another is not passed over)
        (
            "curl -H 'X-Api-Key: k3y-0123' https://x.io -u admin:pa55word -v",
            "k3y-0123",
            "-v",
        ),
        (
            "curl -H 'X-Api-Key: k3y-0123' https://x.io -u admin:pa55word -v",
            "pa55word",
            "-v",
        ),
        (
            "mysession_token: abcdef-12",
            "abcdef-12",
            "mysession_token: ",
        ),
        (
            "curl -s -u admin:pa55word https://api.x.io",
            "pa55word",
            "https://api.x.io",
        ),
        (
            "curl -H 'Authorization: Bearer abc.DEF-123_xyz' https://x.io",
            "DEF-123",
            "https://x.io",
        ),
        (
            "Authorization: Basic dXNlcjpwYXNz",
            "dXNlcjpwYXNz",
            "Authorization: Basic",
        ),
        (
            "sent bearer 0123456789abcdef0123",
            "0123456789abcdef",
            "sent bearer",
        ),
        (
            "Cookie: sid=9f8e7d; theme=dark\r\nHost: x.io",
            "9f8e7d",
            "Host: x.io",
        ),
        ("Set-Cookie: sid=9f8e7d; HttpOnly", "9f8e7d", "Set-Cookie"),
        // URLs
        (
            "postgres://billing:Tr0ub4dor@db-1/invoices",
            "Tr0ub4dor",
            "@db-1/invoices",
        ),
        ("redis://:p@ss@cache:6379/0", "p@ss", "@cache:6379/0"),
        // home folders
        ("/home/pnair/work/app.py", "pnair", "/work/app.py"),
        ("cat /Users/pnair", "pnair", "cat /Users/"),
        (r"C:\\Users\\pnair\\app", "pnair", r"\\app"),
        (
            "~/.claude/projects/-Users-pnair-work",
            "pnair",
            "~/.claude/projects/",
        ),
    ]
    .map(|(t, gone, kept)| (t.to_string(), gone, kept))
    .into();
    // Keys by their own shape, wherever they are. Joined here so that no scanner takes this
    // file for a leak.
    for (prefix, rest) in [
        ("github_pat_", "11ABCDEFG0abcdefghijkl_mnop"),
        ("glpat-", "abcdefghij0123456789"),
        ("hf_", "abcdefghijklmnopqrstuvwxyz01234567"),
        ("npm_", "abcdefghijklmnopqrstuvwxyz0123456789"),
        ("sk_live_", "abcdefghij0123456789abcd"),
        ("rk_test_", "abcdefghij0123456789abcd"),
        ("whsec_", "abcdefghij0123456789abcdef012345"),
        (
            "SG.",
            "abcdefghij0123456789ab.abcdefghij0123456789abcdefghij0123456789abc",
        ),
        ("ASIA", "IOSFODNN7EXAMPLE"),
        ("xoxe-", "1234567890-abcdef"),
        ("xapp-", "1-A012-345-abcdef"),
        ("gsk_", "abcdefghij0123456789abcdefghij0123456789"),
        ("GOCSPX-", "abcdefghij0123456789abcdefgh"),
        (
            "hooks.slack.com/services/",
            "T01234567/B01234567/abcdefghij0123456789abcd",
        ),
    ] {
        all.push((format!("ran with {prefix}{rest} ok"), rest, "ran with "));
    }
    let b64 = "MIIEvQIBADANBgkqhkiG9w0BAQEFAASC";
    for (kind, nl, end) in [
        ("RSA PRIVATE", "\n", true),
        ("PRIVATE", "\\n", true),
        // cut by the tool that recorded it: there is no END line
        ("OPENSSH PRIVATE", "\n", false),
    ] {
        let d = "-----";
        let mut t = format!("the key: {d}BEGIN {kind} KEY{d}{nl}{b64}{nl}{b64}");
        if end {
            t += &format!("{nl}{d}END {kind} KEY{d} was read");
        }
        all.push((t, "MIIEvQ", "the key: "));
    }
    all
}

/// Why: these are the leaks people find in shared agent traces. Each must go, by every method,
/// the text around it must stay readable, and redacting again must change nothing.
#[test]
fn planted_secrets_are_hidden_and_their_surroundings_stay() {
    for with in ["mask", "hash", "remove"] {
        for (text, gone, kept) in planted() {
            let out = redact(with, &text);
            assert!(!out.contains(gone), "{with}: {gone:?} left in {out:?}");
            assert!(out.contains(kept), "{with}: {kept:?} lost from {out:?}");
            assert_eq!(redact(with, &out), out, "{with}: idempotent");
        }
    }
}

/// Why: a redactor that eats ordinary agent output is turned off. Token counts, references to a
/// secret, code and prose come through as they were.
#[test]
fn ordinary_agent_text_is_untouched() {
    for t in [
        r#"{"input_tokens":123456,"max_tokens": 4096000}"#,
        r#"{"token":" the","logprob":-0.12}"#,
        "password=${DB_PASSWORD}",
        r#"api_key: "<your-api-key>""#,
        r#"os.environ["API_KEY"]"#,
        r#"{"password": {"type": "string"}}"#,
        "secretName: my-app",
        "docker run -u 1000:1000 -v /a:/b img",
        "PWD=/srv/app",
        "http://localhost:4318/v1/traces and git@github.com:o/r.git",
        "the basic internationalization guide, take-home-pay",
        "grep -- '-----BEGIN PRIVATE KEY-----' then read on, it goes on for a while",
        "mysql --password --host db",
        "/home and /homepage/x",
    ] {
        assert_eq!(redact("mask", t), t);
    }
}

/// Why: OpenTelemetry keeps a name and its value apart, so text alone cannot show that a value
/// is a secret: a value under a secret's name goes whole, at any depth, in spans and logs.
#[test]
fn a_value_under_a_secrets_name_is_hidden() {
    let s = |t: &str| Value::Str(t.into());
    let kvs = || {
        vec![
            ("db.password".to_string(), s("plain words")),
            (
                "http.request.header.authorization".into(),
                Value::Array(vec![s("Basic zzz")]),
            ),
            (
                "gen_ai.tool.call.arguments".into(),
                Value::Map(vec![
                    ("apiKey".into(), s("plain words")),
                    ("clientSecret".into(), Value::Bytes(b"plain words".to_vec())),
                    ("path".into(), s("a.txt")),
                ]),
            ),
            ("password".into(), s("${DB_PASSWORD}")),
            ("gen_ai.usage.input_tokens".into(), Value::Int(12)),
            ("token".into(), s(" the")),
        ]
    };
    for with in ["mask", "hash", "remove"] {
        let p = plan(with);
        let span = apply(
            &p,
            Span {
                attributes: kvs(),
                resource: kvs().into(),
                ..Span::default()
            },
        );
        let log = apply_log(
            &p,
            Log {
                body: Value::Map(kvs()),
                ..Log::default()
            },
        );
        for out in [
            format!("{:?}", span.attributes),
            format!("{:?}", span.resource),
            format!("{:?}", log.body),
        ] {
            assert!(
                !out.contains("plain words") && !out.contains("zzz"),
                "{out}"
            );
            for kept in [
                "db.password",
                "a.txt",
                "${DB_PASSWORD}",
                "Int(12)",
                "\" the\"",
            ] {
                assert!(out.contains(kept), "{kept} lost: {out}");
            }
        }
        assert_eq!(apply(&p, span.clone()), span, "idempotent");
        assert_eq!(apply_log(&p, log.clone()), log, "idempotent");
    }
}

/// Why: a hash is for joins, so one password is one label however it was written.
#[test]
fn a_secret_hashes_the_same_in_every_shape() {
    let label = |t: &str| {
        let out = redact("hash", t);
        let i = out.find("[SECRET:").unwrap_or_else(|| panic!("{out}"));
        out[i..i + 25].to_string()
    };
    let env = label("DB_PASSWORD=hunter2x");
    assert_eq!(env, label(r#"{"password":"hunter2x"}"#));
    assert_eq!(env, label("mysql --password hunter2x"));
}

/// Why: a sender must not be able to stall the router with text that makes a pattern rescan
/// what it has read.
#[test]
fn hostile_text_is_scanned_in_linear_time() {
    let b64 = "A".repeat(24);
    for unit in [
        format!("-----BEGIN PRIVATE KEY-----{b64}"),
        "-----BEGIN PRIVATE KEY-----".into(),
        "password=".into(),
        "curl -u a:b ".into(),
        "curl ".into(),
        "://a:".into(),
        "cookie: a".into(),
        "authorization: ".into(),
    ] {
        let t = unit.repeat(1_000_000 / unit.len());
        let start = std::time::Instant::now();
        redact("mask", &t);
        assert!(
            start.elapsed().as_secs() < 10,
            "{unit:?}: {:?}",
            start.elapsed()
        );
    }
}
