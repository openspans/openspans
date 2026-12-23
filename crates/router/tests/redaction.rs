//! What an agent's trace leaks, planted in the shapes coding agents record it (shell output,
//! `.env` files, JSON inside JSON, headers, attributes), and what must come through untouched.
use otlp::{Log, Span, Value};
use router::transform::{Plan, TransformConfig, apply, apply_log};
use std::collections::HashMap;
use std::sync::{Arc, LazyLock, Mutex};

const PATTERNS: [&str; 5] = [
    "api_key",
    "private_key",
    "secret",
    "url_password",
    "home_path",
];

/// (Compiled once each: a plan's regexes take longer to build than a test to run.)
fn plan_of(patterns: &[&str], with: &str) -> Arc<Plan> {
    static PLANS: LazyLock<Mutex<HashMap<String, Arc<Plan>>>> = LazyLock::new(Default::default);
    let mut plans = PLANS.lock().unwrap();
    let make = || {
        let t: TransformConfig = serde_json::from_value(serde_json::json!({
            "redact": {"patterns": patterns, "with": with, "key": "k"}
        }))
        .unwrap();
        Arc::new(Plan::of(&t).unwrap())
    };
    (plans.entry(format!("{patterns:?} {with}")))
        .or_insert_with(make)
        .clone()
}

fn plan(with: &str) -> Arc<Plan> {
    plan_of(&PATTERNS, with)
}

fn redact_by(patterns: &[&str], with: &str, text: &str) -> String {
    let log = Log {
        body: Value::Str(text.into()),
        ..Log::default()
    };
    let Value::Str(out) = apply_log(&plan_of(patterns, with), log).body else {
        panic!("the body stays a string")
    };
    out
}

fn redact(with: &str, text: &str) -> String {
    redact_by(&PATTERNS, with, text)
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

/// Why: agents read and write code, and a path in it (`StatusCode::FORBIDDEN`), a diff's line numbers
/// or a file size is no address and no phone number: hiding one garbles the trace. Real ones beside
/// them, after a line break kept as `\n` too, still go.
#[test]
fn code_and_diffs_are_not_addresses_or_phone_numbers() {
    for code in [
        "return Err(StatusCode::FORBIDDEN);",
        "let max = f64::INFINITY; std::cell::Cell::get; Device::from_pixmap; Sha256::new()",
        "*::before,*::after{content:none}",
        "@@ -656,7 +656,18 @@ async fn main",
        "find . -size +1000k",
        r#"{"out":"f64::MAX\n@@ -98,7 +100,7 @@"}"#,
    ] {
        assert_eq!(redact_by(&["ip", "phone"], "mask", code), code);
    }
    for (text, want) in [
        (
            "[2001:db8::1]:443, ::ffff:1, fe80::1%eth0",
            "[[REDACTED]]:443, [REDACTED], [REDACTED]%eth0",
        ),
        // (how a dual-stack server, Node's by default, writes an IPv4 client)
        (
            "::ffff:203.0.113.9, [::ffff:10.0.0.1]:443, 64:ff9b::192.0.2.33",
            "[REDACTED], [[REDACTED]]:443, [REDACTED]",
        ),
        (
            r"up\n2001:db8::1\n10.0.0.1\n+14155552671",
            r"up\n[REDACTED]\n[REDACTED]\n[REDACTED]",
        ),
        ("+44 20 7946 0958, +3725551234", "[REDACTED], [REDACTED]"),
    ] {
        assert_eq!(redact_by(&["ip", "phone"], "mask", text), want);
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
        "password=[".into(),
        "password=${a:-".into(),
        r#""--password","#.into(),
        r#"password \"#.into(),
        r"C:\Users\a b ".into(),
        r"C:\Users\a ".into(),
        r"\n".into(),
        "\x1b[0m".into(),
        "[0;".into(),
        "a@".into(),
        "-u \"a".into(),
        "mysql -u a ".into(),
        "mysql -u a -h b -pc ".into(),
        "<password a".into(),
        "<password>a".into(),
        " login a password ".into(),
        "password\\n".into(),
        "password, value".into(),
        "sshpass -p '".into(),
        "?sig=".into(),
        "eos_token='".into(),
        "eos_token=\"".into(),
        "eos_token=\\\"".into(),
        "eos_token=\"\\\"".into(),
        "eos_token=\\\\\\\"a".into(),
        "eos_token=".into(),
        "eyJaaaaa.eyJ".into(),
        "authorization: [".into(),
        r"cookie: [\n".into(),
        "password =hunter2 >".into(),
        "password =hunter2 >x".into(),
        "access_token =hunter2 >x ".into(),
        "secret : abcdef9 >\n".into(),
        "<password a=\"b\"".into(),
        "machine a login a password ".into(),
        "mysql -a b -c d -e ".into(),
        "password, a: b, ".into(),
        "[4111111111111111,".into(),
        "password=`".into(),
        "sid=a1b2c3d4; ".into(),
        "Authorization: a-key ".into(),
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

/// One of each key, told by its own shape. Joined here so that no scanner takes this file for a
/// leak, and with no letters that another key's quick check would let through.
fn keys() -> Vec<String> {
    let x = |n: usize| "Zz09".repeat(n / 4 + 1)[..n].to_string();
    let hex = |n: usize| "0a1b2c3d".repeat(n / 8 + 1)[..n].to_string();
    [
        ("sk-ant-", x(24)),
        ("sk-", x(24)),
        ("sk-proj-", x(24)),
        ("AKIA", "Z234567890ABCDEF".into()),
        ("ASIA", "Z234567890ABCDEF".into()),
        ("ghp_", x(36)),
        ("gho_", x(36)),
        ("ghu_", x(36)),
        ("ghs_", x(36)),
        ("ghr_", x(36)),
        ("github_pat_", x(40)),
        ("glpat-", x(20)),
        ("xoxb-", x(20)),
        ("xapp-", x(20)),
        ("hooks.slack.com/services/", x(30)),
        ("AIza", x(35)),
        ("GOCSPX-", x(24)),
        ("hf_", x(34)),
        ("gsk_", x(40)),
        ("npm_", x(36)),
        ("pypi-", x(60)),
        ("sk_live_", x(24)),
        ("rk_test_", x(24)),
        ("whsec_", x(32)),
        ("SG.", format!("{}.{}", x(22), x(43))),
        ("xai-", x(80)),
        ("pplx-", x(48)),
        ("r8_", x(37)),
        ("tvly-", x(32)),
        ("lsv2_pt_", format!("{}_{}", hex(32), hex(10))),
        ("dapi", hex(32)),
        ("sb_secret_", x(31)),
        ("sbp_", hex(40)),
        ("shpat_", hex(32)),
        ("dop_v1_", hex(64)),
        ("dckr_pat_", x(27)),
        ("lin_api_", x(40)),
        ("ntn_", x(46)),
        ("ATATT3", x(180)),
        ("hvs.", x(90)),
        ("dp.pt.", x(43)),
        ("glsa_", format!("{}_{}", x(32), hex(8))),
        ("NRAK-", "Z234567890".repeat(3)[..27].into()),
        ("sntryu_", hex(64)),
        ("fm2_", x(80)),
        ("AGE-SECRET-KEY-1", "Z234567890".repeat(6)[..58].into()),
        ("1234567890:AA", x(33)),
        ("discord.com/api/webhooks/123456789012345678/", x(68)),
        ("discord.com/api/v10/webhooks/123456789012345678/", x(68)),
        ("bot1234567890:AA", x(33)),
        ("dp.st.dev_personal.", x(43)),
        ("dp.st.prd-aws.", x(43)),
        ("fm1r_", x(80)),
        ("xoxd-", format!("{}%2B{}", x(20), x(20))),
        ("glc_", x(80)),
        ("lin_oauth_", x(64)),
        ("ATCTT3", x(180)),
        ("hvr.", x(90)),
        ("shpua_", hex(32)),
        ("NRII-", x(32)),
    ]
    .into_iter()
    .map(|(p, rest)| format!("{p}{rest}"))
    .collect()
}

/// Why: tools' output is recorded as JSON in a string, where a line break is `\n`, and in colour.
/// Neither may hide where a key starts, and what is before it must stay (`\` alone is not JSON).
#[test]
fn a_match_after_an_escape_is_found_and_the_json_still_reads() {
    let mut all: Vec<(&str, String)> = keys().into_iter().map(|k| ("api_key", k)).collect();
    all.extend(
        [
            ("jwt", "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.sig-nature"),
            ("email", "bob@corp.io"),
            ("credit_card", "4111111111111111"),
            ("ssn", "123-45-6789"),
            ("ip", "10.1.2.3"),
            ("iban", "GB82WEST12345698765432"),
            ("phone", "415-555-2671"),
        ]
        .map(|(p, s)| (p, s.to_string())),
    );
    for (pattern, secret) in all {
        let bare = redact_by(&[pattern], "hash", &secret);
        assert!(!bare.contains(&secret), "{pattern}: {bare}");
        for before in [
            "",
            "at ",
            "\n",
            "\t",
            r"\n",
            r"\r\n",
            r"\t",
            r"\\n",
            r"\\\\n",
            r"\u003c",
            r"\\u003c",
            "\x1b[32m",
            "\x1b[1;32m",
            r"\u001b[0m",
            "(",
            "\"",
            "=",
            "é ",
        ] {
            let text = format!("x{before}{secret} y");
            // (an `x` that touches what follows is part of it)
            let text = if before.is_empty() { &text[1..] } else { &text };
            let out = redact_by(&[pattern], "hash", text);
            let x = if before.is_empty() { "" } else { "x" };
            assert_eq!(out, format!("{x}{before}{bare} y"), "{pattern} in {text:?}");
            assert_eq!(redact_by(&[pattern], "hash", &out), out, "idempotent");
        }
        // as a real serializer writes it, one and two levels deep
        let one = serde_json::json!({"out": format!("a\n{secret}\nb")}).to_string();
        let two = serde_json::json!({"r": one}).to_string();
        for (depth, t) in [one, two].into_iter().enumerate() {
            let out = redact_by(&[pattern], "mask", &t);
            assert!(!out.contains(&secret), "{pattern}: {out}");
            let mut v: serde_json::Value = serde_json::from_str(&out).expect("still JSON");
            if depth == 1 {
                v = serde_json::from_str(v["r"].as_str().unwrap()).expect("still JSON inside");
            }
            assert_eq!(v["out"], "a\n[REDACTED]\nb");
        }
    }
    // a decorator on its own line is no address, and `\n` is not its first letter
    let t = r#"{"src":"\n@app.route('/x')\n\u003c@x.io"}"#;
    assert_eq!(redact_by(&["email"], "mask", t), t);
    let t = serde_json::json!({ "r": t }).to_string();
    assert_eq!(redact_by(&["email"], "mask", &t), t);
    // a Windows account is one, and so is a key in a folder whose `\n` is no line break
    let t = r"CORP\ursula@x.io dir\npm_Zz09Zz09Zz09Zz09Zz09Zz09Zz09Zz09Zz09";
    let out = redact_by(&["email", "api_key"], "mask", t);
    assert_eq!(out, r"CORP\[REDACTED] dir\[REDACTED]");
}

/// Why: the same credential comes in as many shapes as there are tools; each of these was seen to
/// get through while its plainer sibling was caught.
#[test]
fn a_secret_is_hidden_in_its_less_plain_shapes() {
    for (text, want) in [
        // schemes other than Bearer: the scheme is not the secret
        (
            "Authorization: ApiKey hunter2xyz",
            "Authorization: ApiKey [REDACTED]",
        ),
        (
            "Authorization: Bot hunter2xyz",
            "Authorization: Bot [REDACTED]",
        ),
        (
            "authorization: SSWS hunter2xyz",
            "authorization: SSWS [REDACTED]",
        ),
        (
            "Authorization: AWS4-HMAC-SHA256 Credential=x/2026, Signature=0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef",
            "Authorization: AWS4-HMAC-SHA256 [REDACTED], Signature=[REDACTED]",
        ),
        // headers as Go and Node print them: a list of values
        (
            r#"{"Authorization":["Basic hunter2x"]}"#,
            r#"{"Authorization":["Basic [REDACTED]"]}"#,
        ),
        (
            r#"{"X-Api-Key":["hunter2x"]}"#,
            r#"{"X-Api-Key":["[REDACTED]"]}"#,
        ),
        (
            r#"{"Set-Cookie":["sid=9f8e7d; Path=/"]}"#,
            r#"{"Set-Cookie":["[REDACTED]"]}"#,
        ),
        // a command as a list of arguments
        (
            r#"["mysql","--password","hunter2x"]"#,
            r#"["mysql","--password","[REDACTED]"]"#,
        ),
        (
            r#"[\"gh\", \"--token\", \"hunter2x\"]"#,
            r#"[\"gh\", \"--token\", \"[REDACTED]\"]"#,
        ),
        (
            r#"["curl","-u","admin:hunter2x"]"#,
            r#"["curl","-u","admin:[REDACTED]"]"#,
        ),
        // quotes with spaces in them
        (
            "x --password \"correct horse\" -v",
            "x --password \"[REDACTED]\" -v",
        ),
        (
            "x --password 'correct horse' -v",
            "x --password '[REDACTED]' -v",
        ),
        (
            "curl -u 'admin:correct horse' x",
            "curl -u 'admin:[REDACTED]' x",
        ),
        (r"password: 'back\slash'", "password: '[REDACTED]'"),
        // a reference's default is the secret itself
        (
            "POSTGRES_PASSWORD: ${PW:-hunter2x}",
            "POSTGRES_PASSWORD: ${PW:-[REDACTED]}",
        ),
        (
            "password: ${DB_PASSWORD:hunter2x}",
            "password: ${DB_PASSWORD:[REDACTED]}",
        ),
        ("PASSWORD=\"${PW:-hunter2x}\"", "PASSWORD=\"[REDACTED]\""),
        ("password=\"${A}hunter2x${B}\"", "password=\"[REDACTED]\""),
        (
            "postgres://app:${PW:-hunter2x}@db/app",
            "postgres://app:[REDACTED]@db/app",
        ),
        // deeper than one string in another
        (
            r#"\\\"password\\\":\\\"pa\\\\ss\\\",\\\"n\\\":1"#,
            r#"\\\"password\\\":\\\"[REDACTED]\\\",\\\"n\\\":1"#,
        ),
        // Windows paths
        (r"C:\Users\Jane Doe\app", r"C:\Users\[REDACTED]\app"),
        (r"C:\\Users\\Jane Doe\\app", r"C:\\Users\\[REDACTED]\\app"),
        (r"c:\users\pnair\app", r"c:\users\[REDACTED]\app"),
        (
            r"cd C:\Users\pnair and D:\x",
            r"cd C:\Users\[REDACTED] and D:\x",
        ),
        (
            "projects/C--Users-pnair-work",
            "projects/C--Users-[REDACTED]",
        ),
    ] {
        for with in ["mask", "remove"] {
            let out = redact(with, text);
            assert_eq!(out, want, "{with}");
            assert_eq!(redact(with, &out), out, "{with}: idempotent");
        }
    }
}

/// Why: a trace router's text is full of token counts, special tokens, types and code. None is a
/// secret, and hiding them breaks the numbers and the code a reader came for.
#[test]
fn model_tokens_types_and_code_are_untouched() {
    for t in [
        r#"{"input_cost_per_token": 0.000003,"time_to_first_token":0.123456}"#,
        r#"{"eos_token":"<|endoftext|>","pad_token": "[PAD]","stop_token":"|END_OF_TURN|"}"#,
        "max_token=1234567 next_token=abcdef0123",
        "first_pass: success, tests_pass: complete",
        "interface User { password: string; apiKey?: string | null }",
        "def login(password: Optional[str], api_key: string, token=undefined)",
        r#"{"password":"string","secret":"required"}"#,
        "api_key = os.environ[\"OPENAI\"]",
        "api_key = os.getenv(\"OPENAI\")",
        "apiKey: process.env.API_KEY,",
        "apiKey: import.meta.env.VITE_KEY",
        "password = get_password()",
        "password=settings.db_password, api_key=self.api_key)",
        "Authorization: Bearer $GITHUB_TOKEN",
        "curl -u admin:$ADMIN_PASSWORD https://x.io",
        "password: \"{{ .Values.password }}\"",
        "password: ${{ secrets.DB_PASSWORD }}",
        "PASSWORD=$(vault kv get x)",
        "password: ${env:DB_PASSWORD}",
        "postgres://app:${DB_PASSWORD}@db/app",
    ] {
        assert_eq!(redact("mask", t), t);
    }
}

/// Why: the exemptions above are for whole values. One that only starts like a reference, a type
/// or code is still a secret.
#[test]
fn what_only_looks_like_a_reference_is_hidden() {
    for v in [
        "${A}hunter2",
        "$ecret2Start",
        "$SECRET2",
        "stringent9",
        "nullify99",
        "required!",
        "process.envhunter2",
        "get_password(9",
        "self-hunter2",
        "settings9.x!",
        "<hunter2",
        "optional[x]9",
    ] {
        for t in [format!("password=\"{v}\""), format!("token=\"{v}\"")] {
            let out = redact("mask", &t);
            assert!(out.ends_with("=\"[REDACTED]\""), "{t} -> {out}");
        }
    }
}

/// Why: patterns run one after another. One that hides the middle of a password must not make the
/// next one take the rest of it for something already hidden.
#[test]
fn the_order_of_patterns_never_leaves_a_tail() {
    for (text, tails) in [
        ("DB_PASSWORD=bob@corp.com!x9Qz\nA=1", vec!["x9Qz", "bob"]),
        ("DB_PASSWORD=Qz9!bob@corp.com!x9Qz\nA=1", vec!["Qz", "bob"]),
        ("password: 415-555-2671xYz", vec!["2671", "xYz"]),
        ("password: 10.0.0.1-xYz9", vec!["10.0", "xYz"]),
        ("x --password bob@corp.com!x9Qz", vec!["x9Qz", "bob"]),
        ("curl -u me:bob@corp.com!x9Qz x", vec!["x9Qz", "bob"]),
        ("pg://me:415-555-2671xYz@db/x", vec!["2671", "xYz"]),
    ] {
        for first in ["email", "phone", "ip"] {
            for with in ["mask", "hash", "remove"] {
                for p in [
                    [first, "secret", "url_password"],
                    ["secret", "url_password", first],
                ] {
                    let out = redact_by(&p, with, text);
                    for t in &tails {
                        assert!(!out.contains(t), "{p:?} {with}: {t} left in {out:?}");
                    }
                    assert_eq!(redact_by(&p, with, &out), out, "{p:?} {with}: idempotent");
                }
            }
        }
    }
    // a key hidden by its own shape keeps its own label, whatever follows it
    let key = &keys()[0];
    let out = redact("hash", &format!("f(api_key={key}, x=1)"));
    assert!(
        out.starts_with("f(api_key=[API_KEY:") && out.ends_with("], x=1)"),
        "{out}"
    );
}

/// Why: `rename` runs first and could take away the name that says a value is a secret; a list of
/// arguments and a number say it in other ways than text does.
#[test]
fn a_named_value_is_hidden_after_a_rename_in_a_list_and_as_a_number() {
    let s = |t: &str| Value::Str(t.into());
    let t: TransformConfig = serde_json::from_value(serde_json::json!({
        "rename": {"db.password": "db.pw", "http.request.header.x-api-key": "k"},
        "redact": {"patterns": ["secret"]}
    }))
    .unwrap();
    let p = Plan::of(&t).unwrap();
    let kvs = || {
        vec![
            ("db.password".to_string(), s("plain words")),
            (
                "http.request.header.x-api-key".into(),
                Value::Array(vec![s("plain words")]),
            ),
            (
                "process.command_args".into(),
                Value::Array(vec![
                    s("mysql"),
                    s("--password"),
                    s("plain words"),
                    s("--host"),
                    s("db"),
                ]),
            ),
            ("app.password".into(), Value::Int(12345678)),
            ("tests_pass".into(), Value::Int(12345)),
            ("tests.secret".into(), Value::Bool(true)),
            ("gen_ai.server.time_to_first_token".into(), s("0.25 s")),
        ]
    };
    let span = apply(
        &p,
        Span {
            attributes: kvs(),
            events: vec![otlp::Event {
                attributes: kvs(),
                ..Default::default()
            }],
            links: vec![otlp::Link {
                attributes: kvs(),
                ..Default::default()
            }],
            ..Span::default()
        },
    );
    let log = apply_log(
        &p,
        Log {
            attributes: kvs(),
            ..Log::default()
        },
    );
    for got in [
        &span.attributes,
        &span.events[0].attributes,
        &span.links[0].attributes,
        &log.attributes,
    ] {
        let out = format!("{got:?}");
        assert!(
            !out.contains("plain words") && !out.contains("12345678"),
            "{out}"
        );
        for kept in [
            "db.pw",
            "--password",
            "--host",
            "\"db\"",
            "Int(12345)",
            "Bool(true)",
            "0.25 s",
        ] {
            assert!(out.contains(kept), "{kept} lost: {out}");
        }
    }
    assert_eq!(apply(&p, span.clone()), span, "idempotent");
}

/// Every built-in, in the order the docs list them.
fn all() -> Vec<&'static str> {
    router::pii::BUILTINS.to_vec()
}

proptest::proptest! {
    #![proptest_config(proptest::prelude::ProptestConfig::with_cases(400))]

    /// Why: a password is whatever a person made up, not one of this file's. Any value goes, from
    /// every place a tool prints it, by every method and with every other pattern on.
    #[test]
    fn any_password_is_hidden_wherever_it_is_printed(
        v in "[A-Za-z0-9][A-Za-z0-9!@#%^*_+=.~-]{7,23}",
        with in proptest::sample::select(vec!["mask", "hash", "remove"]),
    ) {
        // (`@` ends a URL's password, `https://user:pass@host`, at the last one before its path)
        for (text, kept) in [
            (format!("DB_PASSWORD={v}\nPORT=5432"), "\nPORT=5432"),
            (format!("password: \"{v}\" # x"), "\" # x"),
            (format!("password: '{v}'\nuser: b"), "'\nuser: b"),
            (serde_json::json!({"apiKey": v, "n": 1}).to_string(), ",\"n\":1}"),
            (serde_json::json!({"o": serde_json::json!({"client_secret": v}).to_string()}).to_string(), "\\\"}\"}"),
            (serde_json::json!(["x", "--token", v, "y"]).to_string(), ",\"y\"]"),
            (format!("x --password {v} --host db"), " --host db"),
            (format!("curl -u bob:{v} https://x.io"), " https://x.io"),
            (format!("X-Api-Key: {v}\r\nHost: x"), "\r\nHost: x"),
            (format!("Authorization: Basic {v}\r\nHost: x"), "\r\nHost: x"),
            (format!("postgres://app:{v}@db-1/app"), "@db-1/app"),
            (format!("PASSWORD: ${{PW:-{v}}}\nx"), "}\nx"),
            (serde_json::json!({"name": "API_KEY", "value": v}).to_string(), "\"}"),
            (format!("- name: API_KEY\n  value: {v}\n- x"), "\n- x"),
            (format!("<password>{v}</password> x"), "</password> x"),
            (format!("mysql -uroot -p{v} db"), " db"),
            (format!("machine x login b password {v}\nx"), "\nx"),
        ] {
            for patterns in [PATTERNS.to_vec(), all()] {
                let out = redact_by(&patterns, with, &text);
                proptest::prop_assert!(!out.contains(&v), "{text:?} -> {out:?}");
                proptest::prop_assert!(out.ends_with(kept), "{kept:?} lost: {text:?} -> {out:?}");
                proptest::prop_assert_eq!(redact_by(&patterns, with, &out), out);
            }
        }
    }

    /// Why: messages and tool results are JSON in strings, and what reads them next (a mapping, a
    /// viewer) parses them. Whatever is hidden in one, it is still JSON, at any depth.
    #[test]
    fn redacted_json_is_still_json(
        parts in proptest::collection::vec(
            proptest::prop_oneof![
                "bob@corp\\.io", "password[=:] ?[a-z0-9\\\\\"']{0,9}", "415-555-2671", "10\\.0\\.0\\.1",
                "4111111111111111", "/home/[a-z]{1,5}", r"C:\\Users\\[a-z ]{1,9}\\", "://a:[a-z\"\\\\]{1,5}@h",
                "--token [a-z\"'\\\\]{0,9}", "cookie: a=[a-z\"\\\\]{0,5}", "-u a:[a-z\"\\\\]{1,5}",
                "-----BEGIN PRIVATE KEY-----\n[A-Za-z0-9+/]{24}", "mysql -u a -p[a-z\"'\\\\]{0,5}", "<password>[a-z\"\\\\]{0,5}</p", "sshpass -p [a-z\"'\\\\]{0,5}",
                "a login b password [a-z\"\\\\]{0,5}", "password[\"\\\\ ,]{0,3}value=[a-z\"\\\\]{0,7}", "[?]sig=[a-z\"\\\\]{0,7}", "a:_auth=[a-z\"\\\\]{0,4}",
                "authorization: \\[?\"?[a-z\\\\]{0,9}",
                "[\\n\\t\\r\"'\\\\ ,<>\\[\\]{}]{1,3}", "\\PC{0,5}",
            ],
            0..8,
        ),
        with in proptest::sample::select(vec!["mask", "hash", "remove"]),
    ) {
        let one = serde_json::json!({"out": parts.concat(), "n": 1}).to_string();
        let two = serde_json::json!({"r": one}).to_string();
        for (depth, t) in [&one, &two].into_iter().enumerate() {
            let out = redact_by(&all(), with, t);
            let v: Result<serde_json::Value, _> = serde_json::from_str(&out);
            proptest::prop_assert!(v.is_ok(), "{t} -> {out}");
            if depth == 1 {
                let v = v.unwrap();
                let inner = v["r"].as_str().unwrap();
                let v: Result<serde_json::Value, _> = serde_json::from_str(inner);
                proptest::prop_assert!(v.is_ok(), "inside: {t} -> {out}");
            }
            proptest::prop_assert_eq!(redact_by(&all(), with, &out), out);
        }
    }

    /// Why: the same, for numbers and lists beside the text, a list in the text, and a secret of any
    /// spelling that another attribute gave away.
    #[test]
    fn json_with_numbers_and_a_repeated_secret_is_still_json(
        secret in "[a-c\\\\\"nu0é.,;:(\\[' ]{7,12}[a-c]1",
        numbers in proptest::collection::vec(proptest::sample::select(vec![
            4111111111111111i64, -4111111111111111, 1766400000001, 12, 0,
        ]), 0..6),
        words in "[a-z \"\\\\\\[]{0,6}",
        with in proptest::sample::select(vec!["mask", "hash", "remove"]),
    ) {
        let csv = numbers.iter().map(i64::to_string).collect::<Vec<_>>().join(",");
        let one = serde_json::json!({
            "a": numbers, "b": words, "c": [&numbers, &numbers], "csv": format!("{words}{csv}"),
            "in": format!("[{csv}]"), "password": numbers.first(), "s": format!("x {secret} y"),
        });
        let two = serde_json::json!({"r": one.to_string()}).to_string();
        for t in [one.to_string(), serde_json::to_string_pretty(&one).unwrap(), two] {
            let span = Span {
                name: t.clone(),
                attributes: vec![("db.password".into(), Value::Str(secret.clone()))],
                ..Span::default()
            };
            let plan = plan_of(&all(), with);
            let out = apply(&plan, span);
            let v: Result<serde_json::Value, _> = serde_json::from_str(&out.name);
            proptest::prop_assert!(v.is_ok(), "{t} -> {}", out.name);
            if let Some(inner) = v.unwrap()["r"].as_str() {
                let v: Result<serde_json::Value, _> = serde_json::from_str(inner);
                proptest::prop_assert!(v.is_ok(), "inside: {t} -> {}", out.name);
            }
            proptest::prop_assert_eq!(&apply(&plan, out.clone()), &out);
        }
    }
}

/// Why: what an operator's own pattern matches goes whole: only a built-in knows where an escape
/// before its match ends.
#[test]
fn an_operators_pattern_is_hidden_whole() {
    for (pattern, text, want) in [
        (r"\[[0-9;]*m", "a [32mb", "a [REDACTED]b"),
        (r"\[team [a-z]+\]", "a [team alpha] b", "a [REDACTED] b"),
        (r"\\n[a-z]+", r"a\nbcd e", "a[REDACTED] e"),
        (r"n@[a-z]+", r"a\n@bcd e", r"a\[REDACTED] e"),
    ] {
        assert_eq!(redact_by(&[pattern], "mask", text), want, "{pattern}");
    }
    // (a Windows account's name may look like an escape's start)
    assert_eq!(
        redact_by(&["email"], "mask", r"CORP\uncle@x.io CORP\ted@x.io"),
        r"CORP\[REDACTED] CORP\t[REDACTED]"
    );
}

/// Why: settings are also kept as a name beside a value, and commands and signed links have their
/// own places for a secret. The text around it stays.
#[test]
fn a_secret_is_hidden_in_settings_files_commands_and_signed_links() {
    for (text, want) in [
        // a name and a value: Kubernetes, `docker inspect`, headers, .NET, HTML
        (
            r#"{"name":"DB_PASSWORD","value":"hunter2x"}"#,
            r#"{"name":"DB_PASSWORD","value":"[REDACTED]"}"#,
        ),
        (
            r#"{\"key\": \"apiKey\", \"value\": \"hunter2x\"}"#,
            r#"{\"key\": \"apiKey\", \"value\": \"[REDACTED]\"}"#,
        ),
        (
            "- name: DB_PASSWORD\n  value: hunter2x\n- name: B",
            "- name: DB_PASSWORD\n  value: [REDACTED]\n- name: B",
        ),
        (
            r"- name: DB_PASSWORD\n  value: hunter2x\n",
            r"- name: DB_PASSWORD\n  value: [REDACTED]\n",
        ),
        (
            r#"<add key="ApiKey" value="hunter2x" />"#,
            r#"<add key="ApiKey" value="[REDACTED]" />"#,
        ),
        (
            r#"{"name":"DB_PASSWORD","type":"plain","value":"hunter2x"}"#,
            r#"{"name":"DB_PASSWORD","type":"plain","value":"[REDACTED]"}"#,
        ),
        // Markdown
        ("**Password:** hunter2x", "**Password:** [REDACTED]"),
        ("- `password`: `hunter2x`", "- `password`: `[REDACTED]`"),
        // a scheme of a vendor's own, or a value that only ends like one
        (
            "authorization: 0a1b2c3d4e5fkey request_id=77",
            "authorization: [REDACTED] request_id=77",
        ),
        (
            "authorization: my-secret-key user-agent: curl/8",
            "authorization: [REDACTED] curl/8",
        ),
        (
            "Authorization: DeepL-Auth-Key 0a1b-hunter2x:fx",
            "Authorization: [REDACTED]",
        ),
        (
            "Authorization: OAuth hunter2xyz",
            "Authorization: [REDACTED]",
        ),
        // XML: Maven, and any other
        (
            "<password>hunter2x</password><id>x</id>",
            "<password>[REDACTED]</password><id>x</id>",
        ),
        (
            r#"<Password enc="no">two words</Password>"#,
            r#"<Password enc="no">[REDACTED]</Password>"#,
        ),
        // names of other keys
        ("Uid=sa;Pwd=hunter2x;App=y", "Uid=sa;Pwd=[REDACTED];App=y"),
        ("MYSQL_PWD=hunter2x mysql", "MYSQL_PWD=[REDACTED] mysql"),
        (
            "AccountName=x;AccountKey=aGk1aGk1==;E=y",
            "AccountName=x;AccountKey=[REDACTED];E=y",
        ),
        ("secret_key_base: hunter2x", "secret_key_base: [REDACTED]"),
        ("ENCRYPTION_KEY=hunter2x", "ENCRYPTION_KEY=[REDACTED]"),
        ("DD_APP_KEY=hunter2x", "DD_APP_KEY=[REDACTED]"),
        // .netrc, .npmrc, Docker's config
        (
            "machine x.io login bob password hunter2x",
            "machine x.io login bob password [REDACTED]",
        ),
        (
            "machine x.io\n  login bob\n  password hunter2x\n",
            "machine x.io\n  login bob\n  password [REDACTED]\n",
        ),
        ("//r.io/:_auth=dXNlcjpwYXNz\n", "//r.io/:_auth=[REDACTED]\n"),
        (
            r#"{"auths":{"r.io":{"auth":"dXNlcjpwYXNzdzE="}}}"#,
            r#"{"auths":{"r.io":{"auth":"[REDACTED]"}}}"#,
        ),
        // commands
        ("mysql -uroot -phunter2x db", "mysql -uroot -p[REDACTED] db"),
        (
            "mysqldump -h db -u root -phunter2x app",
            "mysqldump -h db -u root -p[REDACTED] app",
        ),
        (
            "mysql -u root -p'two words' db",
            "mysql -u root -p'[REDACTED]' db",
        ),
        (
            "mysql -h db -P 3306 -u root -phunter2x app",
            "mysql -h db -P 3306 -u root -p[REDACTED] app",
        ),
        (
            "mysqldump --single-transaction --user=root -phunter2x app",
            "mysqldump --single-transaction --user=root -p[REDACTED] app",
        ),
        (
            "mysql -D app -uroot -p\"two words\" db",
            "mysql -D app -uroot -p\"[REDACTED]\" db",
        ),
        ("sshpass -p hunter2x ssh x", "sshpass -p [REDACTED] ssh x"),
        (
            "sshpass -p 'two words' ssh x",
            "sshpass -p '[REDACTED]' ssh x",
        ),
        // signed links
        (
            "https://b.s3.amazonaws.com/k?X-Amz-Credential=AbCd%2F2026&X-Amz-Signature=0a1b2c3d&x=1",
            "https://b.s3.amazonaws.com/k?X-Amz-Credential=[REDACTED]&X-Amz-Signature=[REDACTED]&x=1",
        ),
        (
            "https://a.blob.core.windows.net/c?sv=2026&sig=aB3%2Bz9%3D&se=1",
            "https://a.blob.core.windows.net/c?sv=2026&sig=[REDACTED]&se=1",
        ),
        (
            "https://storage.googleapis.com/b?X-Goog-Signature=0a1b2c3d",
            "https://storage.googleapis.com/b?X-Goog-Signature=[REDACTED]",
        ),
    ] {
        let out = redact("mask", text);
        assert_eq!(out, want);
        assert_eq!(redact("mask", &out), out, "idempotent");
    }
}

/// Why: the new shapes are near a lot of ordinary text.
#[test]
fn what_is_near_those_shapes_is_untouched() {
    for t in [
        r#"{"name":"DB_HOST","value":"db-1.internal"}"#,
        "- name: DB_PASSWORD\n  valueFrom:\n    secretKeyRef: {name: db, key: pw}",
        "<label>Password</label> <h2>Reset your password</h2>",
        "mysql -uroot -P3306 db",
        "mysql -uroot -p db",
        "git log -p main ssh -p 2222 x",
        "auth: optional, authentication: internationalization_is_long",
        "PWD=/srv/app OLDPWD=/srv/other",
        "primary_key: customer_id",
        "the login page asks for a password again",
        "config&signal=enabled99",
        "<button disabled={!password || loading} onClick={() => submit()}>Sign in</button>",
        "({ email, password }) => {\n  await api.post(email);\n};\n// </",
        "<p>Your password must be > 8 characters and have a digit</p>",
        "<label>Password (min > 8)</label>",
        r#"{"tag": "<password>", "html": "see</p>"}"#,
        "Enter your login and password below",
        "Invalid login or password provided",
        "the user login with password authentication",
        "# Return with login / password\n login_i = 0",
        "OpenAI(api_key=api_key)",
        "{ password: req.body.password, apiKey: apiKey }",
        "headers = {\"Authorization\": \"Bearer \" + token}",
        "headers: { Authorization: `Bearer ${token}` }",
        "`password`: `string`",
        "headers: Authorization: `Bearer ${t}`",
        "The default login and password are admin",
        "the default login is password protected",
        "f(password, user=bob, value=someval)",
        "docker run --name mysql -e A=b -p3306:3306 mysql:8",
        "/home/runner/work /home/ubuntu/x /Users/Shared/y /home/vscode",
    ] {
        assert_eq!(redact("mask", t), t);
    }
}

/// Why: a number in JSON has no quotes to stand between, and `[REDACTED]` alone is no JSON: the
/// destination could no longer read the record. A time in milliseconds is no card either, though
/// one in ten passes a card's check.
#[test]
fn a_number_hidden_in_json_leaves_json() {
    let all = ["secret", "credit_card"];
    for (t, want) in [
        (r#"{"card":4111111111111111}"#, r#"{"card":"[REDACTED]"}"#),
        (
            r#"{"cards": [1, 4111111111111111, 4111111111111111]}"#,
            r#"{"cards": [1, "[REDACTED]", "[REDACTED]"]}"#,
        ),
        (
            r#"{"name":"API_KEY","value":1234567}"#,
            r#"{"name":"API_KEY","value":"[REDACTED]"}"#,
        ),
        (
            "{\"password\": 54321234\n}",
            "{\"password\": \"[REDACTED]\"\n}",
        ),
        (
            r#"{"in":"{\"card\":4111111111111111}"}"#,
            r#"{"in":"{\"card\":\"[REDACTED]\"}"}"#,
        ),
        (
            r#"{"k":"csv 1,4111111111111111,bob"}"#,
            r#"{"k":"csv 1,[REDACTED],bob"}"#,
        ),
        (
            r#"{"k":"order [4111111111111111, 2]"}"#,
            r#"{"k":"order [[REDACTED], 2]"}"#,
        ),
        (
            r#"{"r":"[4111111111111111, 2]"}"#,
            r#"{"r":"[[REDACTED], 2]"}"#,
        ),
        ("\n [1, 4111111111111111]", "\n [1, \"[REDACTED]\"]"),
        (
            r#"{"password":-12345678,"a":-4111111111111111}"#,
            r#"{"password":"[REDACTED]","a":"[REDACTED]"}"#,
        ),
        (r#"{"password":123456.78}"#, r#"{"password":"[REDACTED]"}"#),
        ("pay 4111111111111111, ok", "pay [REDACTED], ok"),
        ("password: 54321234", "password: [REDACTED]"),
        (r#"{"ts":1766400000001}"#, r#"{"ts":1766400000001}"#),
        ("1.4111 1111 1111 1111", "1.[REDACTED]"),
    ] {
        let out = redact_by(&all, "mask", t);
        assert_eq!(out, want);
        assert_eq!(redact_by(&all, "mask", &out), out, "idempotent");
        for with in ["hash", "remove"] {
            let out = redact_by(&all, with, t);
            let json = serde_json::from_str::<serde_json::Value>(&out);
            assert!(json.is_ok() || !t.starts_with('{'), "{out}");
        }
    }
}

/// Why: a commit that takes a private key out of a repository prints it, a `-` before each line.
#[test]
fn a_private_key_in_a_diff_is_hidden() {
    let body = "MIIEvQIBADANBgkqhkiG9w0BAQEF";
    let key =
        format!("------BEGIN PRIVATE KEY-----\n-{body}\n-{body}\n------END PRIVATE KEY-----\n+x");
    assert_eq!(redact("mask", &key), "-[REDACTED]\n+x");
}

/// Why: what follows `C:\Users\` may be a line break; taking its backslash breaks the JSON.
#[test]
fn a_bare_windows_home_leaves_json() {
    let t = r#"{"o": "PS C:\\Users\\\nfoo"}"#;
    assert_eq!(redact("mask", t), t);
    let t = r#"{"o": "C:\\Users\\bob\\x"}"#;
    assert_eq!(redact("mask", t), r#"{"o": "C:\\Users\\[REDACTED]\\x"}"#);
}

/// Why: a tool cuts long output anywhere; a token without its end still says who it is for.
#[test]
fn a_token_cut_short_is_hidden() {
    let t = "got eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjM";
    assert_eq!(redact_by(&["jwt"], "mask", t), "got [REDACTED]");
    // its header alone says nothing
    let t = "got eyJhbGciOiJIUzI1NiJ9 and eyJhbGciOiJIUzI1NiJ9.txt";
    assert_eq!(redact_by(&["jwt"], "mask", t), t);
}

/// Why: a trace is full of long decimals (scores, embeddings). One in ten passes a card's check,
/// and hiding it breaks the number and the JSON it is in.
#[test]
fn a_decimal_is_not_a_card() {
    for t in [
        r#"{"score":0.4111111111111111,"e":[-1.4111111111111111]}"#,
        "0000000000000000 and 0000 0000 0000 0000",
    ] {
        assert_eq!(redact_by(&["credit_card"], "mask", t), t);
    }
    for t in [
        "card.4111111111111111",
        "no. 4111111111111111",
        "4111111111111111.5",
    ] {
        let out = redact_by(&["credit_card"], "mask", t);
        assert!(!out.contains("41111"), "{t} -> {out}");
    }
}

/// Why: an agent reads a password in one place, where its name says what it is, and then uses it
/// or repeats it where nothing does. Once known, it goes from the whole span or log record, by the
/// same label.
#[test]
fn a_secret_found_once_is_hidden_everywhere_in_the_record() {
    let s = |t: &str| Value::Str(t.into());
    for (with, label) in [
        ("mask", "[REDACTED]"),
        ("remove", "[REDACTED]"),
        ("hash", "[SECRET:"),
    ] {
        let p = plan(with);
        let kvs = || {
            vec![
                // before the place that names it, and after
                ("said".to_string(), s("I will log in with hunter2x-Q now")),
                (
                    "hunter2x-Q".into(),
                    Value::Bytes(b"echo hunter2x-Q".to_vec()),
                ),
                ("env".into(), s("DB_PASSWORD=hunter2x-Q")),
                ("url".into(), s("pg://a:0ther-pw@db then 0ther-pw")),
                (
                    "list".into(),
                    Value::Array(vec![Value::Map(vec![("x".into(), s("(hunter2x-Q)"))])]),
                ),
            ]
        };
        let span = Span {
            name: "run hunter2x-Q".into(),
            status_message: "denied: hunter2x-Q".into(),
            trace_state: "a=hunter2x-Q".into(),
            attributes: kvs(),
            resource: vec![("r".to_string(), s("hunter2x-Q"))].into(),
            events: vec![otlp::Event {
                name: "hunter2x-Q".into(),
                attributes: kvs(),
                ..Default::default()
            }],
            links: vec![otlp::Link {
                attributes: vec![("l".into(), s("hunter2x-Q"))],
                ..Default::default()
            }],
            ..Span::default()
        };
        let out = apply(&p, span);
        let text = format!("{out:?}");
        assert!(
            !text.contains("hunter2x") && !text.contains("0ther"),
            "{with}: {text}"
        );
        assert!(
            out.name.starts_with(&format!("run {label}")),
            "{}",
            out.name
        );
        assert_eq!(apply(&p, out.clone()), out, "{with}: idempotent");

        let log = Log {
            body: s("hunter2x-Q"),
            event_name: "hunter2x-Q".into(),
            attributes: kvs(),
            ..Log::default()
        };
        let out = apply_log(&p, log);
        assert!(!format!("{out:?}").contains("hunter2x"), "{with}: {out:?}");
        assert_eq!(apply_log(&p, out.clone()), out, "{with}: idempotent");
    }
    // the name goes in a rename, the value is still known
    let t: TransformConfig = serde_json::from_value(serde_json::json!({
        "rename": {"db.password": "x"}, "redact": {"patterns": ["secret"]}
    }))
    .unwrap();
    let out = apply(
        &Plan::of(&t).unwrap(),
        Span {
            name: "use hunter2x".into(),
            attributes: vec![("db.password".into(), s("hunter2x"))],
            ..Span::default()
        },
    );
    assert_eq!(out.name, "use [REDACTED]");
}

/// Why: a weak password is also a word. Hiding every `postgres` or `password` would leave nothing
/// to read; a value is looked for elsewhere only when it can be nothing else. And what an operator
/// allows stays, wherever it is.
#[test]
fn a_word_used_as_a_password_is_hidden_only_there() {
    for (t, want) in [
        (
            "POSTGRES_PASSWORD=postgres, run postgres",
            "POSTGRES_PASSWORD=[REDACTED], run postgres",
        ),
        ("DB_PASSWORD=abc123 abc123", "DB_PASSWORD=[REDACTED] abc123"),
        (
            "DB_PASSWORD=12345678 12345678",
            "DB_PASSWORD=[REDACTED] 12345678",
        ),
    ] {
        assert_eq!(redact("mask", t), want);
    }
    let t: TransformConfig = serde_json::from_value(serde_json::json!({
        "redact": {"patterns": ["secret"], "allow": ["^example-9"]}
    }))
    .unwrap();
    let text = "API_KEY=example-9-key use example-9-key";
    let out = apply_log(
        &Plan::of(&t).unwrap(),
        Log {
            body: Value::Str(text.into()),
            ..Log::default()
        },
    );
    assert_eq!(out.body, Value::Str(text.into()));
}

/// Why: OpenTelemetry and tools also keep a setting as a map of `name` and `value`.
#[test]
fn a_map_of_a_name_and_a_value_is_read_as_one_setting() {
    let s = |t: &str| Value::Str(t.into());
    let pair =
        |n: &str, k: &str, v: &str| Value::Map(vec![(k.into(), s(n)), ("value".into(), s(v))]);
    let aws = |v: &str| {
        Value::Map(vec![
            ("Name".into(), s("DB_PASSWORD")),
            ("Value".into(), s(v)),
        ])
    };
    let env = Value::Array(vec![
        pair("DB_PASSWORD", "name", "plain words"),
        pair("DB_HOST", "key", "db one"),
        aws("plain words"),
    ]);
    let out = apply_log(
        &plan("mask"),
        Log {
            body: env,
            ..Log::default()
        },
    );
    let want = Value::Array(vec![
        pair("DB_PASSWORD", "name", "[REDACTED]"),
        pair("DB_HOST", "key", "db one"),
        aws("[REDACTED]"),
    ]);
    assert_eq!(out.body, want);
}

/// Why: thousands of secrets in one record are each hidden where they are named, in bounded time.
#[test]
fn thousands_of_secrets_in_one_record_are_hidden_in_bounded_time() {
    let t: String = (0..40_000)
        .map(|i| format!("password=pw{i:06}x said ok\n"))
        .collect();
    let start = std::time::Instant::now();
    let out = redact("mask", &t);
    assert!(!out.contains("pw0"), "{}", &out[..200]);
    assert!(start.elapsed().as_secs() < 10, "{:?}", start.elapsed());
}

/// A span named `name` with one attribute, through a transform; its name and the attribute after.
fn name_after(transform: serde_json::Value, name: &str, k: &str, v: &str) -> (String, String) {
    let t: TransformConfig = serde_json::from_value(transform).unwrap();
    let plan = Plan::of(&t).unwrap();
    let out = apply(
        &plan,
        Span {
            name: name.into(),
            attributes: vec![(k.into(), Value::Str(v.into()))],
            ..Span::default()
        },
    );
    assert_eq!(apply(&plan, out.clone()), out, "{k}={v}: idempotent");
    let said = match out.attributes.first() {
        Some((_, Value::Str(s))) => s.clone(),
        _ => String::new(),
    };
    (out.name, said)
}

/// Why: a secret is rarely found alone: a full stop, a bracket, a scheme or a cookie's name comes
/// with it. What is repeated elsewhere is the secret without them.
#[test]
fn a_secret_is_known_again_without_what_it_was_found_with() {
    let both = || serde_json::json!({"redact": {"patterns": ["secret", "url_password"]}});
    for (k, v) in [
        ("a", "The DB password: hunter2x. ok"),
        ("a", "(password=hunter2x)"),
        ("a", "[password=hunter2x]"),
        ("a", "password=hunter2x!"),
        ("a", "is it password=hunter2x?"),
        ("a", "**password: hunter2x**"),
        ("a", "password=hunter2x: ok"),
        ("a", "password=hunter2x,host=db"),
        ("http.request.header.authorization", "Bearer hunter2x"),
        (
            "http.request.header.cookie",
            "a=b; sid=hunter2x; theme=dark",
        ),
        ("a", "Cookie: sid=hunter2x; theme=dark"),
        ("db.password", "hunter2x\n"),
        ("db.password", "\"hunter2x\""),
        ("a", "mysql -uroot -phunter2x dbmysql -uroot -pother db"),
    ] {
        let (name, _) = name_after(both(), "log in with hunter2x now", k, v);
        assert_eq!(name, "log in with [REDACTED] now", "{k}={v:?}");
    }
    // the longest goes first, where one secret starts another
    let two = "password=hunter2x b.password=hunter2x-Q99";
    let (name, _) = name_after(both(), "use hunter2x-Q99 or hunter2x", "a", two);
    assert_eq!(name, "use [REDACTED] or [REDACTED]");
    // and the same secret has the same hash, whatever stood beside it
    let hash = serde_json::json!({"redact": {"patterns": ["secret"], "with": "hash", "key": "k"}});
    let (a, _) = name_after(hash.clone(), "hunter2x", "a", "password: hunter2x. ok");
    let (b, _) = name_after(hash, "hunter2x", "db.password", "hunter2x");
    assert_eq!(a, b);
}

/// Why: a cookie's path or its preferences are no secret: hiding each `/api/v1/orders` or model
/// takes the fields a trace is read by. Nor is a label another pattern wrote.
#[test]
fn what_stands_beside_a_secret_is_not_looked_for() {
    let t = serde_json::json!({"redact": {"patterns": ["secret"]}});
    for (k, v, name) in [
        (
            "set-cookie",
            "sid=9f8e7d6c5b; Path=/api/v1/orders; Domain=shop1.example.com",
            "GET /api/v1/orders shop1.example.com",
        ),
        (
            "http.request.header.cookie",
            "sid=9f8e7d6c5b; model=gpt-4o-mini",
            "chat gpt-4o-mini",
        ),
        (
            "a",
            "nextPageToken = _m.StringField(1)",
            "_m.StringField(1)",
        ),
    ] {
        assert_eq!(name_after(t.clone(), name, k, v).0, name);
    }
    let hash = serde_json::json!({
        "redact": {"patterns": ["jwt", "secret"], "with": "hash", "key": "k"}
    });
    let jwt = "eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.c2lnbmF0dXJl";
    let alone = name_after(hash.clone(), jwt, "a", "b").0;
    let cookie = format!("curl -H 'Cookie: session={jwt}; a=b' x");
    assert_eq!(name_after(hash, jwt, "a", &cookie).0, alone);
}

/// Why: a secret with a quote or a backslash is spelled another way in JSON than on its own, and
/// taking either out must leave the JSON readable.
#[test]
fn a_secret_is_known_again_in_and_out_of_json() {
    let both = || serde_json::json!({"redact": {"patterns": ["secret"]}});
    let (name, _) = name_after(
        both(),
        "use hunt\"er2x9 now",
        "a",
        r#"{"password":"hunt\"er2x9"}"#,
    );
    assert_eq!(name, "use [REDACTED] now");
    for (secret, json, want) in [
        (
            "hunt\"er2x9",
            r#"{"x":"hunt\"er2x9"}"#,
            r#"{"x":"[REDACTED]"}"#,
        ),
        (
            "\"hunter2x\"",
            r#"{"x":"hunter2x"}"#,
            r#"{"x":"[REDACTED]"}"#,
        ),
        (
            "\\u00fcber1234x",
            r#"{"a":"say \u00fcber1234x"}"#,
            r#"{"a":"say [REDACTED]"}"#,
        ),
        (
            "\\a.b9cdef1",
            r#"{"x":"a \\a.b9cdef1"}"#,
            r#"{"x":"a [REDACTED]"}"#,
        ),
        (
            "n9abcdefg",
            r#"{"x":"a\n9abcdefg"}"#,
            r#"{"x":"a\n[REDACTED]"}"#,
        ),
    ] {
        assert_eq!(name_after(both(), json, "db.password", secret).0, want);
    }
    let (json, _) = name_after(
        both(),
        r#"{"x":"hunter22\\","n":1}"#,
        "db.password",
        "hunter22\\",
    );
    let read: serde_json::Value = serde_json::from_str(&json).expect(&json);
    assert!(!json.contains("hunter22") && read["n"] == 1, "{json}");
}

/// Why: asking for more to go must not let more through. A secret whose attribute is deleted is
/// still known where it is repeated.
#[test]
fn a_secret_in_a_deleted_attribute_is_still_hidden_elsewhere() {
    let redact = serde_json::json!({"patterns": ["secret"]});
    for t in [
        serde_json::json!({"redact": {"patterns": ["secret"], "attributes": ["db.password"]}}),
        serde_json::json!({"delete": ["db.password"], "redact": redact}),
        serde_json::json!({"include_only": ["other"], "redact": redact}),
        serde_json::json!({"set": {"db.password": "gone"}, "redact": redact}),
    ] {
        let (name, _) = name_after(t.clone(), "use hunter2x", "db.password", "hunter2x");
        assert_eq!(name, "use [REDACTED]", "{t}");
    }
    let t: TransformConfig =
        serde_json::from_value(serde_json::json!({"delete": ["db.password"], "redact": redact}))
            .unwrap();
    let kv = || ("db.password".to_string(), Value::Str("hunter2x".into()));
    let log = Log {
        body: Value::Str("use hunter2x".into()),
        resource: vec![kv()].into(),
        ..Log::default()
    };
    let out = apply_log(&Plan::of(&t).unwrap(), log);
    assert_eq!(out.body, Value::Str("use [REDACTED]".into()));
}

/// Why: `email` or `ip` finds something in the middle of a password that is repeated bare. The
/// whole password goes, not its middle.
#[test]
fn another_pattern_does_not_take_a_piece_of_a_repeated_secret() {
    let t = serde_json::json!({"redact": {"patterns": ["email", "ip", "phone", "secret"]}});
    for secret in ["tr0ub4dor@home.net-Q7zz", "Zx9!10.0.0.1!mmQp"] {
        let name = format!("use {secret} now, a@b.com");
        let (name, _) = name_after(t.clone(), &name, "db.password", secret);
        assert_eq!(name, "use [REDACTED] now, [REDACTED]");
    }
}

/// Why: `--secret=checkout-v2` names a secret, and a service. What the operator or the resource
/// calls a service, a tenant or an environment is no secret, or nobody can tell whose trace it is.
#[test]
fn what_names_the_service_is_not_hidden_as_a_repeat() {
    let t: TransformConfig = serde_json::from_value(serde_json::json!({
        "set": {"env": "prod-eu-1"}, "enrich": {"tenant": "team-a1b2"},
        "redact": {"patterns": ["secret"]}
    }))
    .unwrap();
    let s = |t: &str| Value::Str(t.into());
    let cmd = "x --secret=checkout-v2 --token=team-a1b2 token=prod-eu-1 password=hunter2x";
    let out = apply(
        &Plan::of(&t).unwrap(),
        Span {
            name: "use hunter2x".into(),
            attributes: vec![("cmd".into(), s(cmd))],
            resource: vec![
                ("service.name".to_string(), s("checkout-v2")),
                ("service.note".to_string(), s("db hunter2x")),
            ]
            .into(),
            ..Span::default()
        },
    );
    assert_eq!(out.name, "use [REDACTED]");
    assert_eq!(out.resource[0].1, s("checkout-v2"));
    assert_eq!(out.resource[1].1, s("db [REDACTED]"));
    for (k, want) in [("env", "prod-eu-1"), ("router.tenant", "team-a1b2")] {
        let v = out.attributes.iter().find(|(n, _)| n == k);
        assert_eq!(v.map(|(_, v)| v), Some(&s(want)), "{k}");
    }
}

/// Why: a card is written beside its expiry date, its code or a count. Read as one number they
/// fail the card's check, and the card passed whole.
#[test]
fn a_card_beside_other_digits_is_found() {
    for (t, want) in [
        ("4111111111111111 12/27", "[REDACTED] 12/27"),
        ("4111 1111 1111 1111 12/27 123", "[REDACTED] 12/27 123"),
        ("qty 1 4111-1111-1111-1111", "qty 1 [REDACTED]"),
        ("3782 822463 10005 1234", "[REDACTED] 1234"),
        ("10.0.0.1 4111111111111111", "10.0.0.1 [REDACTED]"),
    ] {
        assert_eq!(redact_by(&["credit_card"], "mask", t), want);
    }
    for t in [
        "1 4111111111111112",
        "12 34 56 78 90 12 34 56",
        "2026 1234 5678 9012 3456",
    ] {
        assert_eq!(redact_by(&["credit_card"], "mask", t), t);
    }
}

/// Why: what is not a secret may hold one: the search goes on inside it, not after it.
#[test]
fn a_secret_inside_what_is_not_one_is_found() {
    for (t, want) in [
        (
            r#"{"eos_token":"DB_PASSWORD=hunter2x"}"#,
            r#"{"eos_token":"DB_PASSWORD=[REDACTED]"}"#,
        ),
        (
            "next_token='api_key: hunter2x'",
            "next_token='api_key: [REDACTED]'",
        ),
        (
            "Authorization: <password>hunter2x</password>",
            "Authorization: [REDACTED]",
        ),
        (
            "password=$(vault --token hunter2x)",
            "password=$(vault --token [REDACTED]",
        ),
    ] {
        assert_eq!(redact("mask", t), want);
    }
}
