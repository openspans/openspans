//! The patterns redaction looks for: built-ins that validate what they find (a card passes
//! Luhn, an IBAN mod 97, an IP address parses), and an operator's own named regexes. Each
//! pattern is compiled once, at load, alone.
use anyhow::{Context, Result, bail};
use hmac::{Hmac, Mac};
use regex::{Match, Regex};
use serde::Deserialize;
use sha2::Sha256;
use std::borrow::Cow;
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

const PHONE: &str = r"\+[0-9]{1,3}(?:[ .-]?\(?[0-9]{1,4}\)?){2,5}|\([0-9]{3}\)[ .-]?[0-9]{3}[ .-]?[0-9]{4}|\b[0-9]{3}[ .-][0-9]{3}[ .-][0-9]{4}\b";
/// Keys known by their own prefix. A new one also needs its prefix in `API_KEY_NEEDS`.
const API_KEY: &str = concat!(
    r"\b(?:sk-ant-[A-Za-z0-9_-]{20,}|sk-(?:proj-)?[A-Za-z0-9_-]{20,}|A[KS]IA[0-9A-Z]{16}",
    r"|gh[pousr]_[A-Za-z0-9]{36,}|github_pat_[A-Za-z0-9_]{22,}|glpat-[A-Za-z0-9_.-]{20,}",
    r"|xox[abceoprs]-[A-Za-z0-9.-]{10,}|xapp-[A-Za-z0-9-]{10,}",
    r"|hooks\.slack\.com/(?:services|workflows|triggers)/[A-Za-z0-9/_-]{20,}",
    r"|AIza[0-9A-Za-z_-]{35}|GOCSPX-[A-Za-z0-9_-]{20,}|hf_[A-Za-z0-9]{30,}|gsk_[A-Za-z0-9]{32,}",
    r"|npm_[A-Za-z0-9]{36,}|pypi-[A-Za-z0-9_-]{50,}|[rs]k_(?:live|test)_[A-Za-z0-9]{16,}",
    r"|whsec_[A-Za-z0-9+/=]{24,}|SG\.[A-Za-z0-9_-]{16,}\.[A-Za-z0-9_-]{16,})",
);
const API_KEY_NEEDS: [&str; 16] = [
    "sk-", "AKIA", "ASIA", "gh", "glpat-", "xox", "xapp-", "hooks.", "AIza", "GOCSPX-", "hf_",
    "gsk_", "npm_", "pypi-", "k_", "SG.",
];

/// A PEM private key, or as much of one as is there: a tool may have cut it before its END line.
/// (The body stops at any `--`, so a BEGIN with no END is never scanned past the next line of
/// dashes, and text with many of them is still read once.)
const PRIVATE_KEY: &str = concat!(
    r"-----BEGIN [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----(?:",
    r"(?:[^-]|-[^-])*-----END [A-Z0-9 ]*PRIVATE KEY(?: BLOCK)?-----",
    r"|(?:(?:\s|\\+[nrt])*(?:Proc-Type|DEK-Info|Version|Comment):[^\n\\]*)*",
    r"(?:(?:\s|\\+[nrt])*[A-Za-z0-9+/=]{20,})+(?:(?:\s|\\+[nrt])*[A-Za-z0-9+/=]+)?)",
);

/// The names a secret goes by. `token` alone is not one: it is also a piece of text a model reads
/// or writes (`{"token": " the"}`), so it needs one of these before it, or a `=` after it.
macro_rules! names {
    () => {
        r"(?:password|passwd|passphrase|[_-]pass|secret(?:[_-]?access)?(?:[_-]?key)?|api[_-]?key|access[_-]?key|private[_-]?key|(?:[_-]|access|api|auth|bearer|bot|client|id|refresh|session|user)token)(?:_?[0-9]+)?"
    };
}

/// A secret known by what is before it: a name and `=` or `:`, a flag, a header, `-u user:`.
/// Every branch starts at its own secret, so none is passed over on the way to another.
/// (No `\b`: on text that is not all ASCII it takes the regex off its fast path, tens of times slower.)
/// A quoted value ends at its own quote, whether the text is JSON (`"`), JSON in a string (`\"`)
/// or deeper.
///
/// A hash's own label (`[SECRET:ab12...]`) would read as a name and a value: it comes first, with no
/// group, so it is stepped over.
const SECRET: &str = concat!(
    r"\[[A-Z0-9_]+:[0-9a-f]{16}\]|(?i:",
    r#"(?:"#,
    names!(),
    r#"["'\\]*[ \t]*(?::=|=>|[:=])|token=)[ \t]*(?:"#,
    r#"\\{3,}"([^"\\]+)|\\"((?:[^"\\]|\\\\(?:\\.|[^\\]))+)|"((?:[^"\\]|\\.)+)|'([^'\\\n]+)"#,
    r#"|([^\s"'`,;&\\{}\[\]()<>][^\s"'`;&\\{}<>]{5,}))"#,
    r"|--[a-z0-9-]*(?:",
    names!(),
    r#"|token)[ \t]+["'\\]*([^\s"'\\-][^\s"'\\]{3,})"#,
    r#"|authorization["'\\]*[ \t]*[:=][ \t]*["'\\]*(?:(?:bearer|basic|token|digest)[ \t]+)?([^\s"'\\]{6,})"#,
    r"|bearer[ \t]+([a-z0-9._~+/=-]{16,})",
    r#"|cookie["'\\]*[ \t]*:[ \t]*["'\\]*([^\s"'\\=]+=[^\r\n"'\\]+)"#,
    r#"|[ \t](?:-u|--user)[ =]["'\\]*[^\s"'\\:/]*[a-z][^\s"'\\:/]*:([^\s"'\\/][^\s"'\\]*)"#,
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

/// The password of a URL, up to the last `@` before its path.
const URL_PASSWORD: &str = r#"://[^\s/:@"'<>\\]*:([^\s/"'<>\\]+)@"#;

/// The account's name in a home folder's path (and in the folder Claude Code names after one).
/// (What is hidden already is matched whole, brackets and all, so that it is known for that.)
const HOME_PATH: &str = r#"(?:/home/|/Users/|\\Users\\+|/-(?:home|Users)-)(\[[A-Z0-9_]+(?::[0-9a-f]{16})?\]|[^\s/\\"'`<>|:;,()\[\]{}$*-][^\s/\\"'`<>|:;,()\[\]{}$*]*)"#;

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

/// Whether `m` is the hash inside a label redaction wrote (16 digits may well pass for a card).
fn is_label_hash(text: &str, m: &Match) -> bool {
    m.len() == 16
        && text[m.end()..].starts_with(']')
        && (text[..m.start()].strip_suffix(':'))
            .map(|t| t.trim_end_matches(|c: char| c.is_ascii_alphanumeric() || c == '_'))
            .is_some_and(|t| t.ends_with('[') && placeholder(&text[t.len() - 1..=m.end()]))
}

/// Not where to find a secret (`${DB_PASSWORD}`, `<your-key>`), but one.
fn is_secret(s: &str) -> bool {
    !(s.starts_with("${") || s.starts_with('<')) || !s.ends_with(['}', '>'])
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

fn luhn(s: &str) -> bool {
    let d: Vec<u32> = s.chars().filter_map(|c| c.to_digit(10)).collect();
    if !(13..=19).contains(&d.len()) {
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
                r"[A-Za-z0-9._%+-]+@[A-Za-z0-9.-]+\.[A-Za-z]{2,}",
                None,
                Some(|t| t.contains('@')),
            ),
            "phone" => (PHONE, None, Some(has_digit)),
            "credit_card" => (
                r"\b[0-9](?:[ -]?[0-9]){12,18}\b",
                Some(luhn),
                Some(has_digit),
            ),
            "ssn" => (
                r"\b[0-9]{3}-[0-9]{2}-[0-9]{4}\b",
                Some(ssn),
                Some(|t| t.contains('-')),
            ),
            "iban" => (
                r"\b[A-Z]{2}[0-9]{2}(?: ?[A-Z0-9]{4}){2,7}(?: ?[A-Z0-9]{1,3})?\b",
                Some(iban),
                Some(has_digit),
            ),
            "ip" => (
                r"\b[0-9]{1,3}(?:\.[0-9]{1,3}){3}\b|(?:[0-9A-Fa-f]{0,4}:){2,7}[0-9A-Fa-f]{0,4}",
                Some(ip),
                Some(|t| t.contains(['.', ':'])),
            ),
            "api_key" => (
                API_KEY,
                None,
                Some(|t| API_KEY_NEEDS.iter().any(|p| t.contains(p))),
            ),
            "jwt" => (
                r"\beyJ[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]{5,}\.[A-Za-z0-9_-]*",
                None,
                Some(|t| t.contains("eyJ")),
            ),
            "private_key" => (PRIVATE_KEY, None, Some(|t| t.contains("PRIVATE KEY"))),
            "secret" => (
                SECRET,
                Some(is_secret),
                Some(|t| t.contains(['=', ':', ' '])),
            ),
            "url_password" => (URL_PASSWORD, Some(is_secret), Some(|t| t.contains("://"))),
            "home_path" => (
                HOME_PATH,
                None,
                Some(|t| t.contains("home") || t.contains("Users")),
            ),
            _ => return None,
        };
        Some(Pattern {
            label: name.to_uppercase(),
            re: std::sync::Arc::new(Regex::new(src).expect("built-in")),
            valid,
            needs,
            part: matches!(name, "secret" | "url_password" | "home_path"),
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
            allow: vec![],
        })
    }

    /// What the pattern finds in `text`: valid, and not hidden already.
    fn find<'p, 't: 'p>(&'p self, text: &'t str) -> impl Iterator<Item = Match<'t>> + 'p {
        // (`find_iter` for a whole match: no capture slots to fill)
        let whole = (!self.part).then(|| self.re.find_iter(text));
        let part = self.part.then(|| {
            (self.re.captures_iter(text)).filter_map(|c| c.iter().skip(1).flatten().next())
        });
        (whole.into_iter().flatten())
            .chain(part.into_iter().flatten())
            .filter(|m| self.valid.is_none_or(|v| v(m.as_str())))
            .filter(|m| !self.part || !placeholder(m.as_str()))
            .filter(|m| !is_label_hash(text, m))
    }

    pub fn is_match(&self, text: &str) -> bool {
        self.needs.is_none_or(|n| n(text)) && self.find(text).next().is_some()
    }

    /// Whether a value under the name `key` is what this pattern hides, whatever it looks like.
    pub fn names(&self, key: &str) -> bool {
        self.label == "SECRET" && self.part && SECRET_NAME.is_match(key)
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

    /// The whole of `text`, a value under a name this pattern `names`, hidden.
    pub fn hide_all<'t>(&self, text: &'t str, with: With, key: Option<&[u8]>) -> Cow<'t, str> {
        if text.is_empty() || placeholder(text) || !is_secret(text) || self.allowed(text) {
            return Cow::Borrowed(text);
        }
        Cow::Owned(self.hidden(text, with, key))
    }

    /// `text` with each match (that is valid, and that no `allow` regex matches) hidden;
    /// borrowed when nothing was hidden.
    pub fn hide<'t>(&self, text: &'t str, with: With, key: Option<&[u8]>) -> Cow<'t, str> {
        if !self.needs.is_none_or(|n| n(text)) {
            return Cow::Borrowed(text);
        }
        let mut out = String::new();
        let mut last = 0;
        let mut hidden = false;
        for m in self.find(text) {
            if self.allowed(m.as_str()) {
                continue;
            }
            out.push_str(&text[last..m.start()]);
            out.push_str(&self.hidden(m.as_str(), with, key));
            last = m.end();
            hidden = true;
        }
        if !hidden {
            return Cow::Borrowed(text);
        }
        out.push_str(&text[last..]);
        Cow::Owned(out)
    }
}

/// How often the built-ins run over one text before it is given up on and masked whole.
const MAX_PASSES: usize = 8;

/// Hides what `patterns` find in `t`. Hiding one match can expose another (digits cut short beside
/// it may now pass for a card), so the built-ins run again until none finds more.
/// ponytail: an operator's own regexes run once, as they may match what hiding writes (`[0-9]+` and
/// a hash) and never settle; to run them again, skip what lies inside a label.
pub fn redact(patterns: &[Pattern], t: &mut String, with: With, key: Option<&[u8]>) {
    for pass in 0..MAX_PASSES {
        let mut hidden = false;
        // (every built-in has a `needs`, and no custom pattern does)
        for p in patterns.iter().filter(|p| pass == 0 || p.needs.is_some()) {
            if let Cow::Owned(new) = p.hide(t, with, key) {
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
                "version 1.2.3 build 20240101",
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
                "std::vec and 999.1.1.1 at 12:30:45",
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
            for (name, sample) in [("phone", "+123"), ("credit_card", "4111111111111111"), ("iban", "GB82 WEST 1234 5698 7654 32")] {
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
