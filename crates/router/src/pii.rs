//! The patterns redaction looks for: built-ins that validate what they find (a card passes
//! Luhn, an IBAN mod 97, an IP address parses), and an operator's own named regexes. Each
//! pattern is compiled once, at load, alone.
use aho_corasick::AhoCorasick;
use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use regex::Regex;
use serde::Deserialize;
use sha2::Sha256;
use std::borrow::Cow;
use std::ops::Range;
use std::sync::LazyLock;

/// A pattern as an operator writes it: a built-in's name, a regex, or a named regex.
#[derive(Clone, Debug, Deserialize, PartialEq)]
#[serde(untagged)]
pub enum PatternSpec {
    Plain(String),
    Named { name: String, pattern: String },
}

/// How a match is hidden: `[REDACTED]`, a keyed hash label `[EMAIL:ab12cd34c6d70877]`, or nothing.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum With {
    /// A keyed hash of what matched: the same text hashes the same, so joins still work.
    Hash,
    #[default]
    Mask,
    Remove,
}

pub const MASK: &str = "[REDACTED]";

/// A regex that is never redacted when it matches what a pattern found.
#[derive(Clone, Debug)]
pub struct Allow(pub Regex);

impl PartialEq for Allow {
    fn eq(&self, o: &Allow) -> bool {
        self.0.as_str() == o.0.as_str()
    }
}

#[derive(Clone)]
pub struct Pattern {
    /// The label of a hash: `EMAIL` for the built-in `email`.
    pub label: String,
    /// (shared: a cloned `Regex` starts with an empty cache, and a plan is cloned for every span)
    re: std::sync::Arc<Regex>,
    valid: Option<Check>,
    /// A cheap test every match passes (a built-in's `@`, `eyJ`...): text that fails it is skipped
    /// without running the regex.
    needs: Option<fn(&str) -> bool>,
    /// The regex also matches what leads up to a value (`password=`): only its capture group is
    /// hidden, and `remove` masks it, since taking the value out would join its name to what follows.
    part: bool,
    /// A built-in, whose match may start with the escape before it (`start!`).
    builtin: bool,
    /// What this pattern never hides (an `allow` of the transform that names it).
    pub allow: Vec<Allow>,
}

impl std::fmt::Debug for Pattern {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Pattern({}: {})", self.label, self.re.as_str())
    }
}

impl PartialEq for Pattern {
    fn eq(&self, o: &Pattern) -> bool {
        self.label == o.label && self.re.as_str() == o.re.as_str() && self.allow == o.allow
    }
}

/// Where a word starts: also after an escape (a line break in a JSON string is `\n`, and its `n` is
/// a letter) or a terminal's colour (`ESC[32m`). `lead` says how much of a match is this.
/// (`(?-u:\b)`: a Unicode `\b` takes a regex off its fast path on text that is not all ASCII, tens
/// of times slower.)
macro_rules! start {
    () => {
        r"(?:(?-u:\b{start-half})|\\[nrtbf]|\\u[0-9A-Fa-f]{4}|\[[0-9;]*m)"
    };
}

/// How many bytes of `found` are the escape before it (`start!`).
fn lead(found: &str) -> usize {
    match found.as_bytes() {
        [b'\\', b'u', ..] => 6,
        [b'\\', ..] => 2,
        [b'[', ..] => found.find('m').map_or(0, |i| i + 1),
        _ => 0,
    }
}

const PHONE: &str = concat!(
    r"\+[0-9]{1,3}(?:[ .-]?\(?[0-9]{1,4}\)?){2,5}|\([0-9]{3}\)[ .-]?[0-9]{3}[ .-]?[0-9]{4}|",
    start!(),
    r"[0-9]{3}[ .-][0-9]{3}[ .-][0-9]{4}(?-u:\b)"
);
/// Keys known by their own prefix. A new one also needs its prefix in `API_KEY_NEEDS`.
const API_KEY: &str = concat!(
    start!(),
    r"(?:sk-ant-[A-Za-z0-9_-]{20,}|sk-(?:proj-)?[A-Za-z0-9_-]{20,}|A[KS]IA[0-9A-Z]{16}",
    r"|gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,}|glpat-[A-Za-z0-9_.-]{20,}",
    r"|xox[abcdeoprs]-[A-Za-z0-9.%-]{10,}|xapp-[A-Za-z0-9-]{10,}",
    r"|hooks\.slack\.com/(?:services|workflows|triggers)/[A-Za-z0-9/_-]{20,}",
    r"|AIza[0-9A-Za-z_-]{35}|GOCSPX-[A-Za-z0-9_-]{20,}|hf_[A-Za-z0-9]{30,}|gsk_[A-Za-z0-9]{32,}",
    r"|npm_[A-Za-z0-9]{36,}|pypi-[A-Za-z0-9_-]{50,}|[rs]k_(?:live|test)_[A-Za-z0-9]{16,}",
    r"|whsec_[A-Za-z0-9+/=]{24,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,}",
    r"|xai-[A-Za-z0-9]{40,}|pplx-[A-Za-z0-9]{40,}|r8_[A-Za-z0-9]{32,}|tvly-[A-Za-z0-9-]{20,}",
    r"|lsv2_[a-z]{2}_[A-Za-z0-9_]{32,}|dapi[0-9a-f]{32}(?:-[0-9]+)?|sb_secret_[A-Za-z0-9_-]{20,}",
    r"|sbp_[0-9a-f]{40}|shp(?:at|ca|pa|ss|ua|tka)_[0-9a-fA-F]{32}|do[opr]_v1_[0-9a-f]{64}",
    r"|dckr_[po]at_[A-Za-z0-9_-]{20,}|lin_(?:api|oauth)_[A-Za-z0-9]{32,}|ntn_[A-Za-z0-9]{40,}",
    r"|AT(?:AT|CT)T3[A-Za-z0-9_=-]{50,}|hv[sbr]\.[A-Za-z0-9_-]{24,}|dp\.(?:pt|st|ct|sa|scim|audit)\.[A-Za-z0-9._-]{40,}",
    r"|glsa_[A-Za-z0-9]{32}_[0-9a-fA-F]{8}|glc_[A-Za-z0-9+/=]{32,}|NR(?:AK|II|JS)-[A-Za-z0-9_-]{19,}|sntry[su]_[A-Za-z0-9_=+/-]{40,}",
    r"|fm(?:[12]|1[ar])_[A-Za-z0-9+/=]{20,}|AGE-SECRET-KEY-1[0-9A-Z]{50,}|(?:bot)?[0-9]{8,10}:AA[A-Za-z0-9_-]{32,}",
    r"|discord(?:app)?\.com/api/(?:v[0-9]+/)?webhooks/[0-9]+/[A-Za-z0-9_-]{20,})",
);
static API_KEY_NEEDS: LazyLock<AhoCorasick> = LazyLock::new(|| {
    AhoCorasick::new([
        "sk-",
        "AKIA",
        "ASIA",
        "ghp_",
        "gho_",
        "ghu_",
        "ghs_",
        "ghr_",
        "github_pat_",
        "glpat-",
        "xoxa-",
        "xoxb-",
        "xoxc-",
        "xoxd-",
        "xoxe-",
        "xoxo-",
        "xoxp-",
        "xoxr-",
        "xoxs-",
        "xapp-",
        "hooks.slack",
        "AIza",
        "GOCSPX-",
        "hf_",
        "gsk_",
        "npm_",
        "pypi-",
        "k_live_",
        "k_test_",
        "whsec_",
        "SG.",
        "xai-",
        "pplx-",
        "r8_",
        "tvly-",
        "lsv2_",
        "dapi",
        "sb_secret_",
        "sbp_",
        "shpat_",
        "shpca_",
        "shppa_",
        "shpss_",
        "shpua_",
        "shptka_",
        "_v1_",
        "dckr_",
        "lin_api_",
        "lin_oauth_",
        "ntn_",
        "ATATT3",
        "ATCTT3",
        "hvs.",
        "hvb.",
        "hvr.",
        "dp.",
        "glsa_",
        "glc_",
        "NRAK-",
        "NRII-",
        "NRJS-",
        "sntrys_",
        "sntryu_",
        "fm1_",
        "fm2_",
        "fm1r_",
        "fm1a_",
        "AGE-SECRET-KEY-",
        ":AA",
        "/webhooks/",
    ])
    .expect("built-in")
});

/// A PEM private key, or as much of one as is there: a tool may have cut it before its END line.
/// (The `-?` is a diff's own. The body stops at any `--`, so a BEGIN with no END is never scanned past the next line of
/// dashes, and text with many of them is still read once.)
const PRIVATE_KEY: &str = concat!(
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?:",
    r"(?:[^-]|-[^-])*-?-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
    r"|(?:(?:\s|\\+[nrt])*(?:Proc-Type|DEK-Info|Version|Comment):[^\n\\]*)*",
    r"(?:(?:\s|\\+[nrt])*[A-Za-z0-9+/=]{20,})+(?:(?:\s|\\+[nrt])*[A-Za-z0-9+/=]+)?)",
);

/// The names a secret goes by. `token` alone is not one: it is also a piece of text a model reads
/// or writes (`{"token": " the"}`), so it needs one of these before it, or a `=` after it.
macro_rules! names {
    () => {
        concat!(
            r"(?:password|passwd|passphrase|[_-]pass|(?:[_-]|;[ ]?)pwd",
            r"|secret(?:[_-]?access)?(?:[_-]?key(?:[_-]?base)?)?",
            r"|(?:api|access|private|account|signing|encryption|master|auth|app|service[_-]?role)[_-]?key",
            r"|(?:[_-]|access|api|auth|bearer|bot|client|id|refresh|session|user)token)(?:_?[0-9]+)?"
        )
    };
}

/// White space, as it is or escaped in a string.
macro_rules! ws {
    () => {
        r"(?:\s|\\+[nrt])*"
    };
}

/// A quoted value, up to its own quote, whether the text is JSON (`"`), JSON in a string (`\"`) or
/// deeper.
macro_rules! quoted {
    () => {
        concat!(
            r#"\\{3,}"((?:[^"\\]|\\+[^"\\])+)"#,
            r#"|\\"((?:[^"\\]|\\[^"\\]|\\\\(?:\\.|[^"\\]))+)"#,
            r#"|"((?:[^"\\]|\\.)+)|'((?:[^'\\\n]|\\[^'\n])+)"#
        )
    };
}

/// A secret known by what is before it: a name and `=` or `:`, a flag, a header, `-u user:`.
/// Every branch starts at its own secret, so none is passed over on the way to another.
/// (No `\b`: on text that is not all ASCII it takes the regex off its fast path, tens of times slower.)
///
/// A hash's own label (`[SECRET:ab12...]`) would read as a name and a value: it comes first, with no
/// group, so it is stepped over. A value may start with what another pattern hid of it
/// (`password=[REDACTED]!rest`): the rest is still its own.
const SECRET: &str = concat!(
    r"\[[A-Z0-9_]+:[0-9a-f]{16}\]|(?i:",
    // <password>...</password> (no more than a tag's attributes before the `>`: else any `password`
    // in code or prose is one, and the text after each is read to its end)
    names!(),
    r#"(?:[ \t]+[a-z0-9_:.-]+=(?:\\*"[^"<>\\]*\\*"|'[^'<>]*'))*[ \t]*>([^<>"]+)</|"#,
    // password=..., "password": "...", password: ["..."], password: ${NAME:-...}, **password:** `...`,
    // and {"name": "password", "value": "..."}, with a field or two between
    r#"(?:"#,
    names!(),
    r#"(?:["'\\*`]*[ \t]*(?::=|=>|[:=])\**|["'\\]*[ \t]*(?:,"#,
    ws!(),
    r#"["'\\]*[a-z_]{1,20}["'\\]*[ \t]*:[ \t]*["'\\]*[^\s"'\\,;{}]{0,40}["'\\]*[ \t]*){0,2},?"#,
    ws!(),
    r#"["'\\]*value["'\\]*[ \t]*[:=])"#,
    // (and what signs a link)
    r"|token=|x-(?:amz|goog)-(?:signature|credential|security-token)=|(?:[?&;]|\\u0026)sig=)",
    r"[ \t]*(?:(?:\[",
    ws!(),
    r")?(?:",
    quoted!(),
    r#")|\$\{(?:[a-z0-9_.]+(?::?-|:=)|(?-i:[A-Z][A-Z0-9_]*):)([^\s"'\\{}]+)\}"#,
    r#"|(\[[a-z0-9_]+(?::[0-9a-f]{16})?\][^\s"'`,;.:&\\{}()\[\]<>][^\s"'`;&\\{}<>]*)"#,
    r#"|`?([^\s"'`,;&\\{}\[\]()<>][^\s"'`;&\\{}<>]{5,}))"#,
    // --password ..., and "--password", "..."
    r"|--[a-z0-9-]*(?:",
    names!(),
    r"|token)[ \t]+(?:",
    quoted!(),
    r#"|([^\s"'\\-][^\s"'\\]{3,}))"#,
    r#"|["']--[a-z0-9-]*(?:"#,
    names!(),
    r#"|token)\\*["'][ \t]*,"#,
    ws!(),
    r"(?:",
    quoted!(),
    r")",
    // Authorization: Bearer ... (the scheme is not the secret, but a word that only may be one goes
    // too), and an AWS request's signature
    r#"|authorization["'\\]*[ \t]*[:=][ \t]*(?:\["#,
    ws!(),
    r#"(?:\\*["'])+|(?:\\*["'`])*)(?:"#,
    r#"(?:bearer|basic|token|digest|api[_-]?key|key|bot|ssws|splunk|geniekey|negotiate|ntlm|hmac|aws4-hmac-sha256)[ \t]+([^\s"'`\\]{6,})"#,
    r#"|([a-z_-]+(?:key|token|auth)(?:lite)?[ \t]+[^\s"'`\\]{6,})|([^\s"'`\\]{6,}))"#,
    r"|signature=([0-9a-f]{64})",
    r"|bearer[ \t]+([a-z0-9._~+/=-]{16,})",
    r#"|cookie["'\\]*[ \t]*:[ \t]*(?:\["#,
    ws!(),
    r#"(?:\\*["'])+|(?:\\*["'])*)([^\s"'\\=]+=[^\r\n"'\\]+)"#,
    // .netrc, and Docker's and npm's `auth`
    r"|machine(?:\s|\\+[nrt])+[^\s\\]+(?:\s|\\+[nrt])+login",
    r#"(?:\s|\\+[nrt])+[^\s\\]+(?:\s|\\+[nrt])+password(?:\s|\\+[nrt])+([^\s"'\\]+)"#,
    r#"|["'_]auth["'\\]*[ \t]*[:=][ \t]*(?:\\*["'])*([a-z0-9+/]{10,}={1,2}|[a-z0-9+]{20,})"#,
    r#"|:_auth=([^\s"'\\]+)"#,
    // mysql -uroot -p..., sshpass -p ...
    r#"|mysql[a-z]*(?:[ \t]+--?[^\s"'\\;|&]+(?:[ \t]+[^\s"'\\;|&-][^\s"'\\;|&]*)?){0,8}?[ \t]+"#,
    r#"(?-i:-p)(?:'([^'\\]+)'|\\*"([^"\\]+)|([^\s"'\\]+))"#,
    r#"|sshpass[ \t]+-p[ \t]*(?:'([^'\\]+)|\\*"([^"\\]+)|([^\s"'\\]+))"#,
    // -u user:..., and "-u", "user:..."
    r#"|(?:^|[ \t"'])(?:-u|--user)(?:[ =]|\\*["'][ \t]*,"#,
    ws!(),
    r")(?:",
    r#"\\*"[^\s"'\\:/]*[a-z][^\s"'\\:/]*:([^"\\/][^"\\]*)"#,
    r#"|'[^\s"'\\:/]*[a-z][^\s"'\\:/]*:([^'\\/][^'\\]*)"#,
    r#"|[^\s"'\\:/]*[a-z][^\s"'\\:/]*:([^\s"'\\/][^\s"'\\]*))"#,
    r")",
);

/// A field's name that says its value is a secret (`db.password`, `clientSecret`,
/// `http.request.header.authorization`).
static SECRET_NAME: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        "(?i)(?:",
        names!(),
        "|^pass|authorization|cookie)$"
    ))
    .expect("built-in")
});

/// Whether the name in `text` that starts (as `names!` found it) at `at` is about a model's tokens
/// or a test's result: `time_to_first_token`, `cost_per_token`, `eos_token`, `tests_pass`.
fn not_a_secrets_name(text: &str, at: usize) -> bool {
    let name = text[at..].trim_start_matches(['_', '-']);
    let starts = |w: &str| {
        name.get(..w.len())
            .is_some_and(|n| n.eq_ignore_ascii_case(w))
    };
    if !starts("token") && (!starts("pass") || starts("passw") || starts("passp")) {
        return false;
    }
    let before = &text[..at];
    let word = &before[before
        .trim_end_matches(|c: char| c.is_ascii_alphabetic())
        .len()..];
    [
        "per",
        "first",
        "last",
        "next",
        "page",
        "eos",
        "bos",
        "pad",
        "unk",
        "sep",
        "cls",
        "mask",
        "stop",
        "start",
        "end",
        "special",
        "max",
        "min",
        "total",
        "input",
        "output",
        "prompt",
        "completion",
        "reasoning",
        "cached",
        "num",
        "tests",
        "all",
        "second",
        "single",
        "multi",
    ]
    .iter()
    .any(|w| word.eq_ignore_ascii_case(w))
}

/// The password of a URL, up to the last `@` before its path.
const URL_PASSWORD: &str = r#"://[^\s/:@"'<>\\]*:([^\s/"'<>\\]+)@"#;

/// The account's name in a home folder's path (and in the folder Claude Code names after one).
/// (What is hidden already is matched whole, brackets and all, so that it is known for that.)
/// (A Windows name may have spaces in it: then the next `\` says where it ends. One of its own
/// backslashes is 1, 2, 4 or 8 in JSON of some depth; one more is the escape after it.)
const HOME_PATH: &str = r#"\\(?i:users)(?:\\{8}|\\{4}|\\{1,2})([^\s/\\"'`<>|:;,()\[\]{}$*-][^\s/\\"'`<>|:;,()\[\]{}$*]*(?: [^\s/\\"'`<>|:;,()\[\]{}$*]+){1,3})\\|(?:/home/|/Users/|\\(?i:users)(?:\\{8}|\\{4}|\\{1,2})|(?:/-(?:home|Users)|[A-Z]--Users)-)(\[[A-Z0-9_]+(?::[0-9a-f]{16})?\]|[^\s/\\"'`<>|:;,()\[\]{}$*-][^\s/\\"'`<>|:;,()\[\]{}$*]*)"#;

/// What redaction itself writes.
fn placeholder(s: &str) -> bool {
    s == MASK
        || (s.strip_prefix('[').and_then(|s| s.strip_suffix(']')))
            .and_then(|s| s.split_once(':'))
            .is_some_and(|(label, hash)| {
                (label.bytes()).all(|b| b.is_ascii_alphanumeric() || b == b'_')
                    && hash.len() == 16
                    && hash.bytes().all(|b| b.is_ascii_hexdigit())
            })
}

/// Whether `s` has in it what redaction wrote, with its brackets or, whole, without.
fn has_label(s: &str) -> bool {
    placeholder(&format!("[{s}]"))
        || (s.split('[').skip(1).filter_map(|p| p.split_once(']')))
            .any(|(label, _)| placeholder(&format!("[{label}]")))
}

/// Whether `m` is the hash inside a label redaction wrote (16 digits may well pass for a card).
fn is_label_hash(text: &str, m: &Range<usize>) -> bool {
    m.len() == 16
        && text[m.end..].starts_with(']')
        && (text[..m.start].strip_suffix(':'))
            .map(|t| t.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_'))
            .is_some_and(|t| t.ends_with('[') && placeholder(&text[t.len() - 1..=m.end]))
}

/// Whether `m` is what follows the point of a number (`0.4111111111111111`).
fn is_fraction(text: &str, m: &Range<usize>) -> bool {
    (text[..m.start].strip_suffix('.')).is_some_and(|t| t.ends_with(|c: char| c.is_ascii_digit()))
        && text[m.clone()].bytes().all(|b| b.is_ascii_digit())
}

/// Accounts that are a machine's, a tool's or everyone's: nobody's name.
const NO_ONE: [&str; 14] = [
    "runner",
    "root",
    "ubuntu",
    "debian",
    "ec2-user",
    "vscode",
    "codespace",
    "node",
    "circleci",
    "jenkins",
    "www-data",
    "linuxbrew",
    "Shared",
    "Public",
];

/// Whether what is before the `@` in `m` is only an escape's letter: `\n@app.route` is a decorator
/// on its own line, not an address of `n`.
fn is_escape_at(text: &str, m: &Range<usize>) -> bool {
    text[..m.start].ends_with('\\')
        && (text[m.clone()].split_once('@')).is_some_and(|(name, _)| {
            matches!(name, "n" | "r" | "t" | "b" | "f")
                || (name.strip_prefix('u'))
                    .is_some_and(|h| h.len() == 4 && h.bytes().all(|b| b.is_ascii_hexdigit()))
        })
}

/// A whole value that says where to find a secret (`${DB_PASSWORD}`, `<your-key>`) or what type it
/// is, not one, or a pair of ports (`docker run -p3306:3306`). (`${NAME:-default}` holds one.)
static REFERENCE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:\$\{(?:[A-Za-z_][A-Za-z0-9_.]*|(?:env|file|secret|vault):[^{}:]*)\}",
        r"|\$\{\{[^{}]*\}\}|\{\{[^{}]*\}\}|<[^<>]*>|\$[A-Z_]+|\$\([^()]*\)",
        r"|(?i:string|boolean|number|integer|undefined|required|optional|none|null|true|false)|[0-9]+:[0-9]+)$",
    ))
    .expect("built-in")
});

fn is_secret(s: &str) -> bool {
    !REFERENCE.is_match(s)
}

/// An unquoted value that is code: a type, a variable's field, a call.
static CODE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(concat!(
        r"^(?:\$\(|\$[A-Z_]+[,;)\]]*$|(?:process\.env|import\.meta\.env|os\.environ|System\.getenv)(?-u:\b)",
        r"|(?:self|this|settings|config|args|options|props|secrets)(?:\.[A-Za-z_][A-Za-z0-9_]*)+[,;)\]]*$",
        r"|[A-Za-z_][A-Za-z_.:]*\(\)[,;)]*$",
        r"|(?i:string|boolean|number|integer|undefined|required|optional|option)(?:\[[A-Za-z., |]*\]?)?[,;)\]?|]*$)",
    ))
    .expect("built-in")
});

/// Where a JSON string ends.
static STRING_END: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r#"\\*"\s*(?:[,:}\]]|$)"#).expect("built-in"));

/// Whether `value`, found in `text` without quotes, is code. (A call's own quote comes right after
/// it: `os.getenv("`.)
fn is_code(text: &str, value: &Range<usize>) -> bool {
    let v = &text[value.clone()];
    let call = v.strip_suffix(['(', '[']);
    CODE.is_match(v)
        || (text[value.end..].starts_with(['"', '\'']) || text[value.end..].starts_with("\\\""))
            && call.is_some_and(|f| {
                (f.bytes()).all(|b| b.is_ascii_alphabetic() || matches!(b, b'_' | b'.' | b':'))
            })
}

/// The built-in names.
pub const BUILTINS: [&str; 12] = [
    "email",
    "phone",
    "credit_card",
    "ssn",
    "iban",
    "ip",
    "api_key",
    "jwt",
    "private_key",
    "secret",
    "url_password",
    "home_path",
];

type Check = fn(&str) -> bool;

fn has_digit(t: &str) -> bool {
    t.bytes().any(|b| b.is_ascii_digit())
}

/// (Only an airline's card, of 15 digits, starts with a 1; a time in milliseconds or less does.)
fn luhn(s: &str) -> bool {
    let d: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    let time = d.first() == Some(&1) && d.len() != 15;
    if !(13..=19).contains(&d.len()) || time || d.iter().all(|x| *x == 0) {
        return false;
    }
    let sum: u32 = (d.iter().rev().enumerate())
        .map(|(i, &x)| match i % 2 {
            1 if x * 2 > 9 => x * 2 - 9,
            1 => x * 2,
            _ => x,
        })
        .sum();
    sum.is_multiple_of(10)
}

/// Where the card is in `s`, digits in groups: all of it, or the groups a card is written in
/// beside others (`4111111111111111 12`, an expiry date).
fn card(s: &str) -> Option<Range<usize>> {
    if luhn(s) {
        return Some(0..s.len());
    }
    let mut at = 0;
    let groups: Vec<Range<usize>> = (s.split([' ', '-']))
        .map(|g| {
            at += g.len() + 1;
            at - 1 - g.len()..at - 1
        })
        .collect();
    (0..groups.len()).find_map(|i| {
        [&[4, 4, 4, 4][..], &[4, 6, 5], &[groups[i].len()]]
            .into_iter()
            .filter_map(|shape| groups.get(i..i + shape.len()).map(|g| (shape, g)))
            .filter(|(shape, g)| g.iter().map(Range::len).eq(shape.iter().copied()))
            .map(|(_, g)| g[0].start..g[g.len() - 1].end)
            .find(|r| luhn(&s[r.clone()]))
    })
}

fn iban(s: &str) -> bool {
    let c: Vec<char> = s.chars().filter(|c| !c.is_whitespace()).collect();
    if !(15..=34).contains(&c.len()) {
        return false;
    }
    let rem = (c[4..].iter().chain(c[..4].iter())).try_fold(0u32, |acc, ch| {
        let v = ch.to_digit(36)?;
        Some(if v < 10 {
            (acc * 10 + v) % 97
        } else {
            (acc * 100 + v) % 97
        })
    });
    rem == Some(1)
}

fn ssn(s: &str) -> bool {
    let b = s.as_bytes();
    b.len() == 11
        && &b[..3] != b"000"
        && &b[..3] != b"666"
        && b[0] != b'9'
        && &b[4..6] != b"00"
        && &b[7..] != b"0000"
}

/// The shortest international numbers have 7 digits; a diff's `+656,18` and `+1000k` have fewer.
fn phone(s: &str) -> bool {
    s.bytes().filter(u8::is_ascii_digit).count() >= 7
}

fn ip(s: &str) -> bool {
    s.parse::<std::net::Ipv4Addr>().is_ok()
        || (s.len() >= 5 && s.parse::<std::net::Ipv6Addr>().is_ok())
}

impl Pattern {
    /// A built-in by name.
    pub fn builtin(name: &str) -> Option<Pattern> {
        type Needs = Option<fn(&str) -> bool>;
        let (src, valid, needs): (&str, Option<Check>, Needs) = match name {
            "email" => (
                concat!(start!(), r"?[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}"),
                None,
                Some(|t| t.contains('@')),
            ),
            "phone" => (PHONE, Some(phone), Some(has_digit)),
            "credit_card" => (
                concat!(start!(), r"[0-9](?:[ -]?[0-9]){12,18}(?-u:\b)"),
                Some(luhn),
                Some(has_digit),
            ),
            "ssn" => (
                concat!(start!(), r"[0-9]{3}-[0-9]{2}-[0-9]{4}(?-u:\b)"),
                Some(ssn),
                Some(|t| t.contains('-')),
            ),
            "iban" => (
                concat!(
                    start!(),
                    r"[A-Z]{2}[0-9]{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,3})?(?-u:\b)"
                ),
                Some(iban),
                Some(has_digit),
            ),
            "ip" => (
                concat!(
                    start!(),
                    // (a word on either side makes it a path in code: `StatusCode::FORBIDDEN`)
                    r"(?:(?:(?:[0-9A-Fa-f]{0,4}:){2,6})?[0-9]{1,3}(?:\.[0-9]{1,3}){3}|(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4})(?-u:\b{end-half})"
                ),
                Some(ip),
                Some(|t| t.contains(['.', ':'])),
            ),
            "api_key" => (API_KEY, None, Some(|t| API_KEY_NEEDS.is_match(t))),
            "jwt" => (
                concat!(
                    start!(),
                    r"eyJ[A-Za-z0-9_-]{5,}\.(?:[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*|eyJ[A-Za-z0-9_-]+)"
                ),
                None,
                Some(|t| t.contains("eyJ")),
            ),
            "private_key" => (PRIVATE_KEY, None, Some(|t| t.contains("PRIVATE KEY"))),
            "secret" => (
                SECRET,
                Some(is_secret),
                Some(|t| t.contains(['=', ':', ' ', ',', '>'])),
            ),
            "url_password" => (URL_PASSWORD, Some(is_secret), Some(|t| t.contains("://"))),
            "home_path" => (
                HOME_PATH,
                Some(|t| !NO_ONE.contains(&t)),
                Some(|t| t.contains("home") || t.contains("sers")),
            ),
            _ => return None,
        };
        Some(Pattern {
            label: name.to_uppercase(),
            re: std::sync::Arc::new(Regex::new(src).expect("built-in")),
            valid,
            needs,
            part: matches!(name, "secret" | "url_password" | "home_path"),
            builtin: true,
            allow: vec![],
        })
    }

    /// The pattern an operator wrote, compiled alone.
    pub fn from_spec(spec: &PatternSpec) -> Result<Pattern> {
        match spec {
            PatternSpec::Plain(p) => match Pattern::builtin(p) {
                Some(b) => Ok(b),
                None => Pattern::custom("HASH", p),
            },
            PatternSpec::Named { name, pattern } => {
                if name.is_empty() || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                {
                    bail!("{name:?}: a name of letters, digits and _");
                }
                Pattern::custom(&name.to_uppercase(), pattern)
            }
        }
    }

    fn custom(label: &str, src: &str) -> Result<Pattern> {
        let re = Regex::new(src).with_context(|| format!("pattern {src:?}"))?;
        Ok(Pattern {
            label: label.into(),
            re: std::sync::Arc::new(re),
            valid: None,
            needs: None,
            part: false,
            builtin: false,
            allow: vec![],
        })
    }

    /// What the pattern finds in `text`: valid, and not hidden already.
    fn find<'p, 't: 'p>(&'p self, text: &'t str) -> impl Iterator<Item = Range<usize>> + 'p {
        // (`find_iter` for a whole match: no capture slots to fill)
        let whole = (!self.part).then(|| {
            (self.re.find_iter(text)).map(|m| {
                let escape = if self.builtin { lead(m.as_str()) } else { 0 };
                let start = m.start() + escape;
                let card = (self.builtin && self.label == "CREDIT_CARD")
                    .then(|| card(&text[start..m.end()]));
                match card.flatten() {
                    Some(c) => start + c.start..start + c.end,
                    None => start..m.end(),
                }
            })
        });
        // (what is no secret may have one in it: the search goes on from where its value starts, as
        // long as that reads the text a few times over at most, whatever a sender put in it)
        let (mut at, mut again) = (0, 8 * text.len() + 4096);
        let next = move || {
            loop {
                let c = self.re.captures_at(text, at)?;
                at = c.get_match().end();
                let Some(m) = c.iter().skip(1).flatten().next() else {
                    continue;
                };
                match self.is_value(text, c.get_match().start(), m.range()) {
                    Some(v) => return Some(v),
                    None if again >= m.len() => {
                        again -= m.len();
                        at = m.start();
                    }
                    None => {}
                }
            }
        };
        let part = self.part.then(|| std::iter::from_fn(next));
        (whole.into_iter().flatten())
            .chain(part.into_iter().flatten())
            .filter(|m| self.valid.is_none_or(|v| v(&text[m.clone()])))
            .filter(|m| !self.part || !placeholder(&text[m.clone()]))
            .filter(|m| !self.builtin || self.label != "CREDIT_CARD" || !is_fraction(text, m))
            .filter(|m| !is_label_hash(text, m) && !(self.builtin && is_escape_at(text, m)))
    }

    /// `value`, what a part pattern found in `text` with what is before it `from` there, less a
    /// comma that ends it; `None` where the name or the value says it is no secret.
    fn is_value(&self, text: &str, from: usize, mut value: Range<usize>) -> Option<Range<usize>> {
        if self.valid.is_some_and(|v| !v(&text[value.clone()])) {
            return None;
        }
        if self.label != "SECRET" {
            return Some(value);
        }
        let quoted = text[..value.start].ends_with(['"', '\'']);
        if !quoted {
            value.end -= usize::from(text[value.clone()].ends_with(','));
        }
        // (`{"out":"password='"}`: the JSON string the name is in ends before the `'` does)
        if text[..value.start].ends_with('\'')
            && let Some(end) = STRING_END.find(&text[value.clone()])
        {
            value.end = value.start + end.start();
        }
        if value.is_empty() {
            return None;
        }
        // (`{"out":"password="}`: with no quote after the name, this one may end the JSON string the
        // name is in)
        let name = text[from..value.start - usize::from(quoted)]
            .trim_end_matches(|c: char| c.is_whitespace() || ",:=>[\\".contains(c));
        let ended = !name.ends_with(['"', '\''])
            && (text[value.clone()].trim_start()).starts_with([',', '}', ']', ':']);
        if quoted && ended {
            return None;
        }
        let v = text[value.clone()].trim_end_matches([',', ')', ']', ' ']);
        let name = name.trim_end_matches(|c: char| c.is_whitespace() || "\"'`*,:=>[\\".contains(c));
        // (`"Bearer " + token`; `api_key=api_key` and `password: req.body.password`: a variable)
        let scheme = (name.len().checked_sub(13)).and_then(|i| name.get(i..));
        let scheme = scheme.is_some_and(|n| n.eq_ignore_ascii_case("authorization"))
            && ["bearer", "basic", "digest"]
                .iter()
                .any(|w| v.eq_ignore_ascii_case(w));
        let ident = |c: char| c.is_ascii_alphabetic() || c == '_';
        let variable = !quoted
            && (v == name && !text[..from].ends_with(ident)
                || v.contains('.')
                    && name.contains(|c: char| c.is_ascii_lowercase())
                    && v.chars().all(|c| ident(c) || c == '.')
                    && self.names(v));
        let code = !quoted && is_code(text, &value);
        (!scheme && !variable && !code && !not_a_secrets_name(text, from)).then_some(value)
    }

    /// When the pattern runs, of a plan's: a key known by its shape keeps its own label, then what
    /// is known by the text around it goes whole, before another pattern can take a piece out of it.
    pub fn order(&self) -> u8 {
        match self.label.as_str() {
            _ if self.part => 1,
            "API_KEY" | "JWT" | "PRIVATE_KEY" => 0,
            _ => 2,
        }
    }

    /// Whether what it finds is looked for in the rest of the record.
    pub fn finds_secrets(&self) -> bool {
        self.part && self.label != "HOME_PATH"
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.needs.is_none_or(|n| n(text)) && self.find(text).next().is_some()
    }

    /// Whether a value under the name `key` is what this pattern hides, whatever it looks like.
    pub fn names(&self, key: &str) -> bool {
        self.label == "SECRET"
            && self.part
            && SECRET_NAME
                .find(key)
                .is_some_and(|m| !not_a_secrets_name(key, m.start()))
    }

    /// Whether `arg`, one of a list of arguments, is a flag that says the next is a secret.
    pub fn flags(&self, arg: &str) -> bool {
        (arg.strip_prefix("--"))
            .is_some_and(|f| self.names(f) || f == "token" && self.names("api_token"))
    }

    fn allowed(&self, found: &str) -> bool {
        self.allow.iter().any(|a| a.0.is_match(found))
    }

    /// What is put in place of `found`.
    fn hidden(&self, found: &str, with: With, key: Option<&[u8]>) -> String {
        match (with, key) {
            (With::Remove, _) if !self.part => String::new(),
            (With::Hash, Some(k)) => format!("[{}:{}]", self.label, hashed(k, found)),
            _ => MASK.into(),
        }
    }

    /// Tells `note` what of `found` to look for elsewhere, and what is put in its place: the
    /// secrets in it, less what they were found with, that can be nothing else (`postgres` is a
    /// password too, and a word).
    fn note(&self, found: &str, with: With, key: Option<&[u8]>, note: &mut dyn FnMut(&str, &str)) {
        if !self.finds_secrets() {
            return;
        }
        let known = |s: &str| {
            (8..=256).contains(&s.len())
                && has_digit(s)
                && s.bytes().any(|b| b.is_ascii_alphabetic())
                && !has_label(s)
        };
        for s in secrets(found).filter(|s| known(s) && !self.allowed(s)) {
            let hidden = self.hidden(s, with, key);
            note(s, &hidden);
            // (in JSON, and out of it, one with a quote or a backslash is spelled another way)
            if s.contains(['"', '\\']) {
                let json = serde_json::Value::from(s).to_string();
                note(&json[1..json.len() - 1], &hidden);
                if let Ok(s) = serde_json::from_str::<String>(&format!("\"{s}\""))
                    && known(&s)
                {
                    note(&s, &hidden);
                }
            }
        }
    }

    /// The whole of `text`, a value under a name this pattern `names`, hidden. `note` as in
    /// `hide_noting`.
    pub fn hide_all<'t>(
        &self,
        text: &'t str,
        with: With,
        key: Option<&[u8]>,
        note: &mut dyn FnMut(&str, &str),
    ) -> Cow<'t, str> {
        if text.is_empty() || placeholder(text) || !is_secret(text) || self.allowed(text) {
            return Cow::Borrowed(text);
        }
        self.note(text, with, key, note);
        Cow::Owned(self.hidden(text, with, key))
    }

    /// `text` with each match (that is valid, and that no `allow` regex matches) hidden;
    /// borrowed when nothing was hidden.
    pub fn hide<'t>(&self, text: &'t str, with: With, key: Option<&[u8]>) -> Cow<'t, str> {
        self.hide_noting(text, with, key, &mut |_, _| {})
    }

    /// As `hide`; `note` is told each secret found that may be repeated where nothing says it is
    /// one, and what was put in its place.
    pub fn hide_noting<'t>(
        &self,
        text: &'t str,
        with: With,
        key: Option<&[u8]>,
        note: &mut dyn FnMut(&str, &str),
    ) -> Cow<'t, str> {
        if !self.needs.is_none_or(|n| n(text)) {
            return Cow::Borrowed(text);
        }
        let mut out = String::new();
        let mut last = 0;
        let mut hidden = false;
        for m in self.find(text) {
            let found = &text[m.clone()];
            if self.allowed(found) {
                continue;
            }
            // (a call in code: `token = f(1)`)
            if !found.contains('(') || text[..m.start].ends_with(['"', '\'']) {
                self.note(found, with, key, note);
            }
            let quote = number_quote(text, &m).unwrap_or_default();
            out.push_str(&text[last..m.start]);
            if !quote.is_empty() && out.ends_with('-') {
                out.pop();
            }
            out.push_str(quote);
            out.push_str(&self.hidden(found, with, key));
            out.push_str(quote);
            last = m.end;
            hidden = true;
        }
        if !hidden {
            return Cow::Borrowed(text);
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }
}

/// The names of cookies that let someone in; the others (a path, a theme) are no secrets.
static SESSION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new("(?i)sid$|sess|auth|token|key|pass|jwt|csrf|xsrf|secret").expect("built-in")
});

/// The secrets in `found`, a value that may hold more: without the quotes and punctuation around
/// it, the scheme before it (`Bearer ...`), what follows a comma, or its names (`sid=...; a=b`).
fn secrets(found: &str) -> impl Iterator<Item = &str> {
    let scheme = (found.split_once(' '))
        .map(|(_, s)| s)
        .filter(|s| !s.trim().contains(' '));
    let cookies = (found.split(';').filter_map(|s| s.split_once('=')))
        .filter(|(name, _)| SESSION.is_match(name.trim()))
        .map(|(_, v)| v);
    ([Some(found), scheme, found.split(',').next()]
        .into_iter()
        .flatten())
    .chain(cookies)
    .map(|s| {
        let mut s = s;
        // (a backslash only with its quote: it may start the secret, as `\\u00fc`)
        loop {
            s = s.trim_start_matches(|c: char| c.is_whitespace() || "\"'`([{*".contains(c));
            match s.strip_prefix("\\\"") {
                Some(rest) => s = rest,
                None => break,
            }
        }
        s.trim_end_matches(|c: char| c.is_whitespace() || "\"'`.,;:!?)]}*\\".contains(c))
    })
}

/// The quotes a match needs in its place: JSON holds a number without any, and a label is none.
/// They are escaped as the text's own are.
fn number_quote<'t>(text: &'t str, m: &Range<usize>) -> Option<&'t str> {
    let number = |s| serde_json::from_str::<serde_json::Number>(s).is_ok();
    if !text[m.end..].trim_start().starts_with([',', '}', ']']) || !number(&text[m.clone()]) {
        return None;
    }
    let before = &text[..m.start];
    let before = before.strip_suffix('-').unwrap_or(before).trim_end();
    let first = (text.bytes().take(256)).find(|b| !b.is_ascii_whitespace());
    let near = match before.as_bytes().last()? {
        b':' => before[..before.len() - 1].trim_end(),
        // (in a list: the last quote before it says how, if it ends a string and does not start the
        // one the number is in. One that is far away is not looked for.)
        b'[' | b',' if matches!(first, Some(b'{' | b'[')) => {
            let from =
                (before.len().saturating_sub(256)..).find(|i| before.is_char_boundary(*i))?;
            let list = |s: &str| !s.contains(|c: char| c.is_alphabetic());
            match before[from..].rfind('"').map(|i| from + i) {
                Some(i)
                    if before[i + 1..]
                        .trim_start()
                        .starts_with([',', ':', ']', '}']) =>
                {
                    &before[..=i]
                }
                None if list(&before[from..]) => return Some("\""),
                _ => return None,
            }
        }
        _ => return None,
    };
    let slashes = near.strip_suffix('"')?.trim_end_matches('\\').len();
    Some(&near[slashes..])
}

/// How often the built-ins run over one text before it is given up on and masked whole.
const MAX_PASSES: usize = 8;

/// Hides what `patterns` find in `t`. Hiding one match can expose another (digits cut short beside
/// it may now pass for a card), so the built-ins run again until none finds more.
/// ponytail: an operator's own regexes run once, as they may match what hiding writes (`[0-9]+` and
/// a hash) and never settle; to run them again, skip what lies inside a label.
/// The first `done` patterns ran over `t` already and found all they could. `note` as in
/// `Pattern::hide_noting`.
pub fn redact(
    patterns: &[Pattern],
    done: usize,
    t: &mut String,
    with: With,
    key: Option<&[u8]>,
    note: &mut dyn FnMut(&str, &str),
) {
    for pass in 0..MAX_PASSES {
        let mut hidden = false;
        // (every built-in has a `needs`, and no custom pattern does)
        let run = patterns.iter().skip(if pass == 0 { done } else { 0 });
        for p in run.filter(|p| pass == 0 || p.needs.is_some()) {
            if let Cow::Owned(new) = p.hide_noting(t, with, key, note) {
                *t = new;
                hidden = true;
            }
        }
        if !hidden {
            return;
        }
    }
    *t = MASK.into();
}

/// The first 8 bytes of the HMAC-SHA256 of `text` under `key`, in hex.
pub fn hashed(key: &[u8], text: &str) -> String {
    let mut mac = Hmac::<Sha256>::new_from_slice(key).expect("HMAC takes any key length");
    mac.update(text.as_bytes());
    mac.finalize().into_bytes()[..8]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hit(name: &str, text: &str) -> bool {
        Pattern::builtin(name).unwrap().is_match(text)
    }

    /// Why: each built-in finds what it is named for and leaves look-alikes alone; the
    /// checked ones (card, IBAN, IP, SSN) refuse what fails the check.
    #[test]
    fn each_builtin_finds_its_kind_and_not_look_alikes() {
        for (name, yes, no) in [
            ("email", "write a.b+c@x-y.example.com now", "a@b"),
            (
                "phone",
                "call +44 20 7946 0958 or (415) 555-2671 or 415-555-2671",
                "version 1.2.3 build 20240101, @@ -656,7 +656,18 @@, -size +1000k and +16384",
            ),
            (
                "credit_card",
                "card 4111 1111 1111 1111 ok",
                "card 4111 1111 1111 1112",
            ),
            ("ssn", "ssn 123-45-6789", "ssn 000-12-3456 and 123-45-678"),
            (
                "iban",
                "pay GB82 WEST 1234 5698 7654 32 today",
                "pay GB00 WEST 1234 5698 7654 32",
            ),
            (
                "ip",
                "from 192.168.1.20 and 2001:db8::ff00:42:8329",
                "std::vec and 999.1.1.1 at 12:30:45, StatusCode::FORBIDDEN, f64::INFINITY, Cell::get, *::before",
            ),
            (
                "api_key",
                "key sk-ant-api03-abcdefghijklmnopqrstuvwx or AKIAIOSFODNN7EXAMPLE or ghp_abcdefghijklmnopqrstuvwxyz0123456789 or xoxb-1234567890-abc",
                "sk-short and AKIA123",
            ),
            (
                "jwt",
                "t eyJhbGciOiJIUzI1NiJ9.eyJzdWIiOiIxMjMifQ.dBjftJeZ4CVP-mB92K27uhbUJU1p1r_wW1gFWFOEjXk",
                "eyJ only",
            ),
        ] {
            assert!(hit(name, yes), "{name} should find in {yes:?}");
            assert!(!hit(name, no), "{name} should not find in {no:?}");
        }
        let extra = [
            "AIzaSyA1234567890abcdefghijklmnopqrstuv",
            "sk-proj-abcdefghijklmnopqrstuvwxyz",
        ];
        assert!(extra.iter().all(|k| hit("api_key", k)));
        assert!(luhn("4111111111111111") && !luhn("4111111111111112"));
        assert!(iban("GB82WEST12345698765432") && !iban("GB83WEST12345698765432"));
    }

    #[test]
    fn digit_free_fields_skip_numeric_regexes() {
        for name in ["phone", "credit_card", "iban"] {
            let p = Pattern::builtin(name).unwrap();
            assert!(
                p.needs.is_some_and(|guard| !guard("gen_ai.operation.name")),
                "{name}"
            );
        }
    }

    /// Why: a performance change (guards, `find_iter`) must not change what is hidden; text with
    /// nothing to hide, or whose matches fail their check, comes back borrowed, untouched.
    #[test]
    fn text_with_nothing_to_hide_is_borrowed() {
        for (name, t) in [
            ("email", "no at sign here"),
            ("email", "a@b"),
            ("credit_card", "card 4111 1111 1111 1112"),
            ("jwt", "eyJ is not enough"),
            ("api_key", "sk-short and ghost"),
            ("ip", "std::vec 999.1.1.1"),
        ] {
            let p = Pattern::builtin(name).unwrap();
            assert!(
                matches!(p.hide(t, With::Mask, None), Cow::Borrowed(_)),
                "{name} {t}"
            );
        }
        let p = Pattern::builtin("email").unwrap();
        assert_eq!(p.hide("a@b.io", With::Remove, None), "");
    }

    /// Why: hashing keeps joins (same text and key, same label) and a mask, remove and allow
    /// list do what they say.
    #[test]
    fn mask_hash_remove_and_allow() {
        let p = Pattern::builtin("email").unwrap();
        let t = "to a@b.io and ok@corp.com";
        assert_eq!(p.hide(t, With::Mask, None), "to [REDACTED] and [REDACTED]");
        assert_eq!(p.hide(t, With::Remove, None), "to  and ");
        let mut allowing = p.clone();
        allowing.allow = vec![Allow(Regex::new(r"@corp\.com$").unwrap())];
        assert_eq!(
            allowing.hide(t, With::Mask, None),
            "to [REDACTED] and ok@corp.com"
        );
        let h1 = p.hide(t, With::Hash, Some(b"k1")).into_owned();
        assert_eq!(h1, p.hide(t, With::Hash, Some(b"k1")));
        assert_ne!(h1, p.hide(t, With::Hash, Some(b"k2")));
        assert!(
            h1.starts_with("to [EMAIL:") && h1.contains("] and [EMAIL:"),
            "{h1}"
        );
        assert_eq!(hashed(b"k1", "a@b.io"), "7dca46cec6d70877");
        assert_eq!(hashed(b"k1", "a@b.io").len(), 16);
    }

    /// Why: a hash of digits only can pass for a card number; hashing it again would change a label
    /// other records are joined on.
    #[test]
    fn a_labels_own_hash_is_never_hidden_again() {
        let p = Pattern::builtin("credit_card").unwrap();
        assert!(p.is_match("4111111111111111") && p.is_match("[x 4111111111111111]"));
        assert!(!p.is_match("a [EMAIL:4111111111111111] b"));
    }

    /// Why: a custom pattern is named, compiled alone, and a bad one is refused.
    #[test]
    fn custom_patterns_are_named_and_checked() {
        let named = PatternSpec::Named {
            name: "ticket".into(),
            pattern: r"TCK-\d+".into(),
        };
        let p = Pattern::from_spec(&named).unwrap();
        assert_eq!(p.label, "TICKET");
        assert!(Pattern::from_spec(&PatternSpec::Plain("(".into())).is_err());
        assert!(
            Pattern::from_spec(&PatternSpec::Named {
                name: "a b".into(),
                pattern: "x".into()
            })
            .is_err()
        );
        assert_eq!(
            Pattern::from_spec(&PatternSpec::Plain("email".into()))
                .unwrap()
                .label,
            "EMAIL"
        );
        assert_eq!(
            Pattern::from_spec(&PatternSpec::Plain("x+".into()))
                .unwrap()
                .label,
            "HASH"
        );
    }

    proptest::proptest! {
        #[test]
        fn numeric_guards_preserve_redaction(prefix in ".{0,80}", suffix in ".{0,80}") {
            for (name, sample) in [("phone", "+1234567"), ("credit_card", "4111111111111111"), ("iban", "GB82 WEST 1234 5698 7654 32")] {
                let p = Pattern::builtin(name).unwrap();
                let mut reference = p.clone();
                reference.needs = None;
                for text in [format!("{prefix} {sample} {suffix}"), format!("{prefix}{suffix}")] {
                    assert_eq!(p.is_match(&text), reference.is_match(&text));
                    for mode in [With::Mask, With::Hash, With::Remove] {
                        assert_eq!(p.hide(&text, mode, Some(b"key")), reference.hide(&text, mode, Some(b"key")));
                    }
                }
            }
        }

        /// Why: built-in redaction (validators included) must never panic on any Unicode text,
        /// Arabic-Indic digits among it.
        #[test]
        fn builtins_never_panic_on_unicode(t in "\\PC{0,60}", d in "[0-9\u{0660}-\u{0669}\u{ff10}-\u{ff19}-]{0,30}") {
            for n in BUILTINS {
                let p = Pattern::builtin(n).unwrap();
                for x in [&t, &d] {
                    let _ = p.is_match(x);
                    let _ = p.hide(x, With::Mask, None);
                }
            }
        }
    }
    #[test]
    fn unicode_digit_ssn_does_not_panic() {
        let p = Pattern::builtin("ssn").unwrap();
        let _ = p.hide(
            "\u{0661}\u{0662}\u{0663}-\u{0664}\u{0665}-\u{0666}\u{0667}\u{0668}\u{0669}\u{0660}",
            With::Mask,
            None,
        );
    }
}
