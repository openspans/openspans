//! What a call cost: tokens times a price. A built-in table of common models, whose names match
//! exactly or with a version or date suffix (`gpt-4o-2024-08-06` is `gpt-4o`; `gpt-5.9` is
//! nothing), overridable in `routing.prices`, whose keys are model-name prefixes.
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// When the built-in table was last compared with the vendors' price pages.
pub const TABLE_AS_OF: &str = "2026-12";

/// USD per 1M tokens: (model name, input, output, cache read, cache write). Standard list prices:
/// long-prompt, batch, priority, regional and audio rates are not modelled, a time-of-day price
/// is the peak one, an announced increase is already applied, and a cache write is the shortest
/// one (5 minutes at Anthropic, 30 at OpenAI). **They change: check them against the vendors'
/// pages before you rely on a figure for billing**, and override a model in `routing.prices`
/// where yours differs. Hosted open models (Llama) vary most by provider.
#[rustfmt::skip]
const TABLE: &[(&str, f64, f64, f64, f64)] = &[
    // OpenAI: developers.openai.com/api/docs/pricing, and /api/docs/models/<name> for older ones
    ("gpt-6.3-astra", 8.00, 40.00, 0.40, 10.00),
    ("gpt-6.2-astra", 8.00, 40.00, 0.40, 10.00),
    ("gpt-6.2-sol", 2.00, 10.00, 0.10, 2.50),
    ("gpt-6.1-sol", 2.00, 10.00, 0.10, 2.50),
    ("gpt-6.1-terra", 1.00, 5.00, 0.05, 1.25),
    ("gpt-6-astra", 10.00, 50.00, 1.00, 12.50),
    ("gpt-6-sol", 2.00, 10.00, 0.20, 2.50),
    ("gpt-6-luna", 0.10, 0.50, 0.01, 0.125),
    ("gpt-5.6-sol", 5.00, 30.00, 0.50, 6.25),
    ("gpt-5.6-terra", 2.00, 12.00, 0.20, 2.50),
    ("gpt-5.6-luna", 0.20, 1.20, 0.02, 0.25),
    ("gpt-5.5-pro", 30.00, 180.00, 30.00, 30.00),
    ("gpt-5.5", 5.00, 30.00, 0.50, 5.00),
    ("gpt-5.4-pro", 30.00, 180.00, 30.00, 30.00),
    ("gpt-5.4-mini", 0.75, 4.50, 0.075, 0.75),
    ("gpt-5.4-nano", 0.20, 1.25, 0.02, 0.20),
    ("gpt-5.4", 2.50, 15.00, 0.25, 2.50),
    ("gpt-5.3-codex", 1.75, 14.00, 0.175, 1.75),
    ("gpt-5.2-pro", 21.00, 168.00, 21.00, 21.00),
    ("gpt-5.2", 1.75, 14.00, 0.175, 1.75),
    ("gpt-5.1", 1.25, 10.00, 0.125, 1.25),
    ("gpt-5-nano", 0.05, 0.40, 0.005, 0.05),
    ("gpt-5-mini", 0.25, 2.00, 0.025, 0.25),
    ("gpt-5", 1.25, 10.00, 0.125, 1.25),
    ("gpt-4.1-nano", 0.10, 0.40, 0.025, 0.10),
    ("gpt-4.1-mini", 0.40, 1.60, 0.10, 0.40),
    ("gpt-4.1", 2.00, 8.00, 0.50, 2.00),
    ("gpt-4o-mini", 0.15, 0.60, 0.075, 0.15),
    ("gpt-4o", 2.50, 10.00, 1.25, 2.50),
    ("gpt-4-turbo", 10.00, 30.00, 10.00, 10.00),
    ("gpt-4", 30.00, 60.00, 30.00, 30.00),
    ("gpt-3.5-turbo", 0.50, 1.50, 0.50, 0.50),
    ("o1-mini", 1.10, 4.40, 0.55, 1.10),
    ("o1", 15.00, 60.00, 7.50, 15.00),
    ("o3-mini", 1.10, 4.40, 0.55, 1.10),
    ("o3", 2.00, 8.00, 0.50, 2.00),
    ("o4-mini", 1.10, 4.40, 0.275, 1.10),
    ("text-embedding-3-small", 0.02, 0.00, 0.02, 0.02),
    ("text-embedding-3-large", 0.13, 0.00, 0.13, 0.13),
    // Anthropic: platform.claude.com/docs/en/about-claude/pricing
    ("claude-fable-5-2", 8.00, 40.00, 0.20, 10.00),
    ("claude-mythos-5-2", 8.00, 40.00, 0.20, 10.00),
    ("claude-fable-5-1", 10.00, 50.00, 0.25, 12.50),
    ("claude-mythos-5-1", 10.00, 50.00, 0.25, 12.50),
    ("claude-fable-5", 10.00, 50.00, 1.00, 12.50),
    ("claude-mythos-5", 10.00, 50.00, 1.00, 12.50),
    ("claude-opus-5-6", 4.00, 20.00, 0.20, 5.00),
    ("claude-opus-5-5", 4.00, 20.00, 0.20, 5.00),
    ("claude-opus-5", 5.00, 25.00, 0.50, 6.25),
    ("claude-opus-4-8", 5.00, 25.00, 0.50, 6.25),
    ("claude-opus-4-7", 5.00, 25.00, 0.50, 6.25),
    ("claude-opus-4-6", 5.00, 25.00, 0.50, 6.25),
    ("claude-opus-4-5", 5.00, 25.00, 0.50, 6.25),
    ("claude-opus-4-1", 15.00, 75.00, 1.50, 18.75),
    ("claude-opus-4", 15.00, 75.00, 1.50, 18.75),
    ("claude-sonnet-5-6", 2.00, 10.00, 0.10, 2.50),
    ("claude-sonnet-5-5", 2.00, 10.00, 0.10, 2.50),
    ("claude-sonnet-5", 2.00, 10.00, 0.20, 2.50),
    ("claude-sonnet-4-6", 3.00, 15.00, 0.30, 3.75),
    ("claude-sonnet-4-5", 3.00, 15.00, 0.30, 3.75),
    ("claude-sonnet-4", 3.00, 15.00, 0.30, 3.75),
    ("claude-haiku-5-5", 0.10, 0.50, 0.01, 0.125),
    ("claude-haiku-4-5", 1.00, 5.00, 0.10, 1.25),
    // Google: ai.google.dev/gemini-api/docs/pricing; 2.x Pro and Flash, 3.5 and 3.7 Flash:
    // cloud.google.com/vertex-ai/generative-ai/pricing
    ("gemini-4-carbon", 4.00, 20.00, 0.20, 5.00),
    ("gemini-4-neon", 3.00, 15.00, 0.15, 3.75),
    ("gemini-4-hydrogen", 1.50, 7.50, 0.075, 1.875),
    ("gemini-helium", 1.50, 7.50, 0.075, 1.50),
    ("gemini-3.8-flash", 1.50, 7.50, 0.15, 1.50),
    ("gemini-3.7-flash", 1.50, 7.50, 0.15, 1.50),
    ("gemini-3.6-flash", 1.50, 7.50, 0.15, 1.50),
    ("gemini-3.5-flash", 1.50, 9.00, 0.15, 1.50),
    ("gemini-3.5-flash-lite", 0.30, 2.50, 0.03, 0.30),
    ("gemini-3.1-pro-preview", 2.00, 12.00, 0.20, 2.00),
    ("gemini-3.1-pro-preview-customtools", 2.00, 12.00, 0.20, 2.00),
    ("gemini-3.1-flash-lite", 0.25, 1.50, 0.025, 0.25),
    ("gemini-3-flash-preview", 0.50, 3.00, 0.05, 0.50),
    ("gemini-2.5-pro", 1.25, 10.00, 0.125, 1.25),
    ("gemini-2.5-flash", 0.30, 2.50, 0.03, 0.30),
    ("gemini-2.5-flash-lite", 0.10, 0.40, 0.01, 0.10),
    ("gemini-2.0-flash", 0.15, 0.60, 0.15, 0.15),
    ("gemini-2.0-flash-lite", 0.075, 0.30, 0.075, 0.075),
    // Mistral: docs.mistral.ai/models/<name>
    ("mistral-large-latest", 0.70, 2.10, 0.07, 0.70),
    ("mistral-large-4-0", 0.70, 2.10, 0.07, 0.70),
    ("mistral-small-latest", 0.15, 0.60, 0.15, 0.15),
    ("mistral-small-2603", 0.15, 0.60, 0.15, 0.15),
    // Meta (typical hosted rates)
    ("llama-3.1-405b", 3.00, 3.00, 3.00, 3.00),
    ("llama-3.1-70b", 0.88, 0.88, 0.88, 0.88),
    ("llama-3.1-8b", 0.18, 0.18, 0.18, 0.18),
    ("llama-3.3-70b", 0.88, 0.88, 0.88, 0.88),
    ("llama-4-maverick", 0.27, 0.85, 0.27, 0.27),
    ("llama-4-scout", 0.18, 0.59, 0.18, 0.18),
    // DeepSeek: api-docs.deepseek.com/quick_start/pricing
    ("deepseek-flash", 0.30, 1.20, 0.006, 0.30),
    ("deepseek-v4-flash", 0.30, 1.20, 0.006, 0.30),
    ("deepseek-v4-pro", 1.32, 3.96, 0.044, 1.32),
];

/// A price in USD per 1M tokens. Unset, a cache read costs the input price and a cache write
/// twice that (the dearest write Anthropic lists), so neither is understated.
#[derive(Clone, Copy, Debug, Default, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// A call's tokens. `input` includes the cached ones (`cache_read`, `cache_write`).
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub struct Tokens {
    pub input: Option<f64>,
    pub output: Option<f64>,
    pub cache_read: Option<f64>,
    pub cache_write: Option<f64>,
}

/// The operator's prices, over the built-in table.
#[derive(Clone, Default, PartialEq)]
pub struct Prices(BTreeMap<String, Price>);

impl std::fmt::Debug for Prices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Prices({} overrides)", self.0.len())
    }
}

/// `model` without its last version or date suffix: `-latest`, `-20250929`, `@20250929`,
/// `-2024-08-06`, `-0613`, `-001`, `-v1:0`. Any suffix of a Llama name goes: each host ends them its
/// own way (`-instruct`, `-versatile`).
fn unversioned(model: &str) -> Option<&str> {
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit());
    let dated = model
        .len()
        .checked_sub(11)
        .and_then(|i| model.split_at_checked(i));
    if let Some((head, date)) = dated
        && date.bytes().zip(*b"-0000-00-00").all(|(c, m)| match m {
            b'0' => c.is_ascii_digit(),
            _ => c == m,
        })
    {
        return Some(head);
    }
    let (head, tail) = model.rsplit_once(['-', '@'])?;
    let version = tail.strip_prefix('v').is_some_and(|v| {
        let (major, minor) = v.split_once(':').unwrap_or((v, "0"));
        digits(major) && digits(minor)
    });
    let date = matches!(tail.len(), 3 | 4 | 8) && digits(tail);
    (tail == "latest" || version || date || model.starts_with("llama-")).then_some(head)
}

impl Prices {
    /// The built-in table with `overrides` on top.
    pub fn with(overrides: &BTreeMap<String, Price>) -> Prices {
        Prices(
            overrides
                .iter()
                .map(|(k, v)| (k.to_lowercase(), *v))
                .collect(),
        )
    }

    pub fn builtin() -> &'static Prices {
        static T: OnceLock<Prices> = OnceLock::new();
        T.get_or_init(Prices::default)
    }

    /// The override `model` starts with, the longest one.
    fn own(&self, model: &str) -> Option<(&String, &Price)> {
        let m = model.to_lowercase();
        let m = m.rsplit('/').next().unwrap_or(&m);
        (self.0.iter())
            .filter(|(k, _)| m.starts_with(k.as_str()))
            .max_by_key(|(k, _)| k.len())
    }

    /// The price of `model`, after a `vendor/` prefix: the longer of the override key it starts
    /// with and the table name it is a version of, the override on a tie.
    pub fn price(&self, model: &str) -> Option<Price> {
        let m = model.to_lowercase();
        let m = m.rsplit('/').next().unwrap_or(&m);
        let listed = std::iter::successors(Some(m), |n| unversioned(n))
            .find_map(|n| TABLE.iter().find(|row| row.0 == n));
        match (self.own(m), listed) {
            (Some((k, p)), Some(row)) if k.len() >= row.0.len() => Some(*p),
            (own, None) => own.map(|(_, p)| *p),
            (_, Some(&(_, input, output, read, write))) => Some(Price {
                input,
                output,
                cache_read: Some(read),
                cache_write: Some(write),
            }),
        }
    }

    /// The cost in USD of a call `model` answered, when it reports tokens that add up (none
    /// negative, and no more cached than went in) and has a price: its own, or the one the operator
    /// set for the model that was `asked` for.
    pub fn cost(&self, model: &str, asked: Option<&str>, t: Tokens) -> Option<f64> {
        if t.input.is_none() && t.output.is_none() {
            return None;
        }
        let [input, output, read, write] =
            [t.input, t.output, t.cache_read, t.cache_write].map(|n| n.unwrap_or(0.0));
        let fresh = input - (read + write);
        if [fresh, output, read, write]
            .iter()
            .any(|n| !n.is_finite() || *n < 0.0)
        {
            return None;
        }
        let p = (self.price(model)).or_else(|| Some(*self.own(asked?)?.1))?;
        Some(
            (fresh * p.input
                + read * p.cache_read.unwrap_or(p.input)
                + write * p.cache_write.unwrap_or(2.0 * p.input)
                + output * p.output)
                / 1e6,
        )
    }

    pub fn check(overrides: &BTreeMap<String, Price>) -> anyhow::Result<()> {
        let ok = |n: f64| n >= 0.0 && n.is_finite();
        for (k, p) in overrides {
            anyhow::ensure!(
                !k.is_empty()
                    && [Some(p.input), Some(p.output), p.cache_read, p.cache_write]
                        .into_iter()
                        .flatten()
                        .all(ok),
                "routing.prices.{k}: a model name and non-negative prices"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tokens(input: f64, output: f64) -> Tokens {
        Tokens {
            input: Some(input),
            output: Some(output),
            ..Default::default()
        }
    }

    fn over(model: &str, input: f64, output: f64) -> Prices {
        let price = Price {
            input,
            output,
            ..Default::default()
        };
        Prices::with(&[(model.to_string(), price)].into())
    }

    /// Why: a dated or vendor-prefixed name finds its model, and so does a Llama name however its
    /// host ends it. Nothing else does: a `-mini`, a newer number or another size is never billed
    /// as its neighbour.
    #[test]
    fn a_table_name_matches_itself_and_its_versions() {
        let p = Prices::builtin();
        for (name, known) in [
            ("openai/GPT-4o", "gpt-4o"),
            ("gpt-4o-2024-08-06", "gpt-4o"),
            ("gpt-4o-mini-2024-07-18", "gpt-4o-mini"),
            ("gpt-4-0613", "gpt-4"),
            ("gemini-2.0-flash-001", "gemini-2.0-flash"),
            ("claude-sonnet-4-5-20250929", "claude-sonnet-4-5"),
            ("claude-sonnet-4-5@20250929", "claude-sonnet-4-5"),
            ("claude-sonnet-4-5-20250929-v1:0", "claude-sonnet-4-5"),
            ("claude-sonnet-4-5-latest", "claude-sonnet-4-5"),
            ("claude-opus-4-20250514", "claude-opus-4"),
            ("meta-llama/Llama-3.1-70B-Instruct", "llama-3.1-70b"),
            ("llama-3.3-70b-versatile", "llama-3.3-70b"),
            ("llama-3.1-8b-instant", "llama-3.1-8b"),
            ("llama-4-scout-17b-16e-instruct", "llama-4-scout"),
        ] {
            assert!(p.price(known).is_some(), "{known}");
            assert_eq!(p.price(name), p.price(known), "{name}");
        }
        for unknown in [
            "claude-opus-4-9",
            "claude-opus-4-9-20270101",
            "gpt-4o-realtime-preview",
            "gpt-4-32k",
            "mistral-large-2411",
            "llama-3.1-nemotron-70b-instruct",
            "llama-3.1-80b-instruct",
            "some-private-model",
            "é-2024-08-06",
        ] {
            assert_eq!(p.price(unknown), None, "{unknown}");
        }
    }

    /// Why: an operator's key is a prefix, as documented, and wins over a table name no longer
    /// than it; a longer table name is still its own model.
    #[test]
    fn an_override_is_a_prefix() {
        let o = over("gpt-4o", 1.0, 2.0);
        assert_eq!(o.cost("gpt-4o", None, tokens(1e6, 1e6)), Some(3.0));
        assert_eq!(o.cost("gpt-4o-audio", None, tokens(1e6, 1e6)), Some(3.0));
        assert_eq!(o.price("gpt-4o-mini").unwrap().input, 0.15);
        assert_eq!(o.price("claude-opus-5").unwrap().input, 5.0);
    }

    /// Why: cost is tokens times the per-million price, cached ones at theirs; no tokens, no
    /// price or counts that cannot be true mean no figure, not a wrong one.
    #[test]
    fn cost_is_tokens_times_price() {
        let p = Prices::builtin();
        assert_eq!(p.cost("gpt-4o", None, tokens(1e6, 5e5)), Some(7.5));
        let cached = |read, write| Tokens {
            cache_read: Some(read),
            cache_write: Some(write),
            ..tokens(1000.0, 0.0)
        };
        let c = p
            .cost("claude-sonnet-4-5", None, cached(900.0, 50.0))
            .unwrap();
        assert!((c - (50.0 * 3.0 + 900.0 * 0.3 + 50.0 * 3.75) / 1e6).abs() < 1e-12);
        assert_eq!(p.cost("gpt-4o", None, Tokens::default()), None);
        assert_eq!(p.cost("nope", None, tokens(1.0, 1.0)), None);
        assert_eq!(p.cost("gpt-4o", None, cached(900.0, 200.0)), None);
        assert_eq!(p.cost("gpt-4o", None, tokens(-1.0, 0.0)), None);
        assert_eq!(p.cost("gpt-4o", None, tokens(f64::NAN, 0.0)), None);
    }

    /// Why: an override that states no cache price must not make cached tokens look free or
    /// cheap, and one that does is believed; a negative price is refused.
    #[test]
    fn unstated_cache_prices_do_not_understate() {
        let t = Tokens {
            cache_read: Some(1e6),
            cache_write: Some(1e6),
            ..tokens(2e6, 0.0)
        };
        assert_eq!(over("m", 1.0, 1.0).cost("m", None, t), Some(3.0));
        let stated = Price {
            input: 1.0,
            cache_read: Some(0.1),
            cache_write: Some(1.25),
            ..Default::default()
        };
        let c = Prices::with(&[("m".into(), stated)].into()).cost("m", None, t);
        assert!((c.unwrap() - 1.35).abs() < 1e-12);
        let bad = Price {
            cache_read: Some(-1.0),
            ..Default::default()
        };
        assert!(Prices::check(&[("m".into(), bad)].into()).is_err());
    }
}

#[cfg(test)]
mod props {
    use super::*;
    use proptest::prelude::*;

    proptest! {
        /// Why: caching a token never costs more than sending it fresh, and no count, however
        /// odd, gives a negative cost.
        #[test]
        fn cost_is_not_negative_and_does_not_rise_with_cache_reads(
            row in 0..TABLE.len(),
            input in 0u32..2_000_000, output in 0u32..100_000,
            read in 0u32..2_000_000, more in 0u32..2_000_000, write in any::<i32>(),
        ) {
            let p = Prices::builtin();
            let cost = |read: u32| p.cost(TABLE[row].0, None, Tokens {
                input: Some(input.into()),
                output: Some(output.into()),
                cache_read: Some(read.into()),
                cache_write: Some(write.into()),
            });
            let (a, b) = (cost(read), cost(read.saturating_add(more)));
            prop_assert!(a.is_none_or(|c| c >= 0.0) && b.is_none_or(|c| c >= 0.0));
            if let (Some(a), Some(b)) = (a, b) {
                prop_assert!(b <= a + 1e-9, "{b} > {a}");
            }
        }

        /// Why: an unlisted suffix never borrows a price (a Llama's is its host's, not a model's).
        #[test]
        fn an_unknown_suffix_has_no_price(row in 0..TABLE.len(), suffix in "[-.:][a-ku-z]{1,8}") {
            let name = format!("{}{suffix}", TABLE[row].0);
            prop_assume!(!name.starts_with("llama-") && !name.ends_with("-latest"));
            prop_assume!(TABLE.iter().all(|r| r.0 != name));
            prop_assert_eq!(Prices::builtin().price(&name), None);
        }
    }
}
