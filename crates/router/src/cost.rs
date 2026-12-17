//! What a call cost: tokens times a price. A built-in table of common models, overridable per
//! model in `routing.prices`, matched by the longest model-name prefix (so `gpt-4o-2024-08-06`
//! is `gpt-4o`, and `gpt-4o-mini` is not).
use serde::Deserialize;
use std::collections::BTreeMap;
use std::sync::OnceLock;

/// When the built-in table was last compared with the vendors' price pages.
pub const TABLE_AS_OF: &str = "2026-06";

/// USD per 1M tokens: (model-name prefix, input, output). List prices, rounded as vendors print
/// them. **They change and differ by region, tier, batch and cache use: check them against the
/// vendors' pages before you rely on a figure for billing**, and override a model in
/// `routing.prices` where yours differs. Hosted open models (Llama) vary most by provider.
const TABLE: &[(&str, f64, f64)] = &[
    // OpenAI
    ("gpt-5-nano", 0.05, 0.40),
    ("gpt-5-mini", 0.25, 2.00),
    ("gpt-5", 1.25, 10.00),
    ("gpt-4.1-nano", 0.10, 0.40),
    ("gpt-4.1-mini", 0.40, 1.60),
    ("gpt-4.1", 2.00, 8.00),
    ("gpt-4o-mini", 0.15, 0.60),
    ("gpt-4o", 2.50, 10.00),
    ("gpt-4-turbo", 10.00, 30.00),
    ("gpt-4", 30.00, 60.00),
    ("gpt-3.5-turbo", 0.50, 1.50),
    ("o1-mini", 1.10, 4.40),
    ("o1", 15.00, 60.00),
    ("o3-mini", 1.10, 4.40),
    ("o3", 2.00, 8.00),
    ("o4-mini", 1.10, 4.40),
    ("text-embedding-3-small", 0.02, 0.0),
    ("text-embedding-3-large", 0.13, 0.0),
    // Anthropic
    ("claude-opus-4-5", 5.00, 25.00),
    ("claude-opus-4", 15.00, 75.00),
    ("claude-sonnet-4", 3.00, 15.00),
    ("claude-haiku-4-5", 1.00, 5.00),
    ("claude-3-7-sonnet", 3.00, 15.00),
    ("claude-3-5-sonnet", 3.00, 15.00),
    ("claude-3-5-haiku", 0.80, 4.00),
    ("claude-3-opus", 15.00, 75.00),
    ("claude-3-haiku", 0.25, 1.25),
    // Google
    ("gemini-2.5-pro", 1.25, 10.00),
    ("gemini-2.5-flash-lite", 0.10, 0.40),
    ("gemini-2.5-flash", 0.30, 2.50),
    ("gemini-2.0-flash", 0.10, 0.40),
    ("gemini-1.5-pro", 1.25, 5.00),
    ("gemini-1.5-flash", 0.075, 0.30),
    // Mistral
    ("mistral-large", 2.00, 6.00),
    ("mistral-medium", 0.40, 2.00),
    ("mistral-small", 0.10, 0.30),
    ("codestral", 0.30, 0.90),
    ("open-mistral-nemo", 0.15, 0.15),
    // Meta (typical hosted rates)
    ("llama-3.1-405b", 3.00, 3.00),
    ("llama-3.1-70b", 0.88, 0.88),
    ("llama-3.1-8b", 0.18, 0.18),
    ("llama-3.3-70b", 0.88, 0.88),
    ("llama-4-maverick", 0.27, 0.85),
    ("llama-4-scout", 0.18, 0.59),
    // DeepSeek
    ("deepseek-chat", 0.27, 1.10),
    ("deepseek-reasoner", 0.55, 2.19),
];

/// A price in USD per 1M tokens.
#[derive(Clone, Copy, Debug, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    pub output: f64,
}

#[derive(Clone, PartialEq)]
pub struct Prices(BTreeMap<String, Price>);

impl std::fmt::Debug for Prices {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Prices({} models)", self.0.len())
    }
}

impl Prices {
    /// The built-in table with `overrides` on top.
    pub fn with(overrides: &BTreeMap<String, Price>) -> Prices {
        let mut m: BTreeMap<String, Price> = TABLE
            .iter()
            .map(|(k, i, o)| {
                (
                    (*k).to_string(),
                    Price {
                        input: *i,
                        output: *o,
                    },
                )
            })
            .collect();
        m.extend(overrides.iter().map(|(k, v)| (k.to_lowercase(), *v)));
        Prices(m)
    }

    pub fn builtin() -> &'static Prices {
        static T: OnceLock<Prices> = OnceLock::new();
        T.get_or_init(|| Prices::with(&BTreeMap::new()))
    }

    /// The price of `model`: the longest table key it starts with, after a `vendor/` prefix.
    pub fn price(&self, model: &str) -> Option<Price> {
        let m = model.to_lowercase();
        let m = m.rsplit('/').next().unwrap_or(&m);
        (self.0.iter())
            .filter(|(k, _)| m.starts_with(k.as_str()))
            .max_by_key(|(k, _)| k.len())
            .map(|(_, p)| *p)
    }

    /// The cost in USD of a call, when its model has a price and it reports tokens.
    pub fn cost(&self, model: &str, input: Option<f64>, output: Option<f64>) -> Option<f64> {
        if input.is_none() && output.is_none() {
            return None;
        }
        let p = self.price(model)?;
        Some((input.unwrap_or(0.0) * p.input + output.unwrap_or(0.0) * p.output) / 1e6)
    }

    pub fn check(overrides: &BTreeMap<String, Price>) -> anyhow::Result<()> {
        for (k, p) in overrides {
            anyhow::ensure!(
                !k.is_empty()
                    && p.input >= 0.0
                    && p.output >= 0.0
                    && p.input.is_finite()
                    && p.output.is_finite(),
                "routing.prices.{k}: a model name and non-negative input and output prices"
            );
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Why: a price is the longest matching prefix, so a dated or vendor-prefixed name finds
    /// its model and a `-mini` is never billed as its parent.
    #[test]
    fn the_longest_prefix_prices_a_model() {
        let p = Prices::builtin();
        assert_eq!(p.price("gpt-4o-2024-08-06").unwrap().input, 2.5);
        assert_eq!(p.price("gpt-4o-mini-2024-07-18").unwrap().input, 0.15);
        assert_eq!(p.price("openai/gpt-4o").unwrap().output, 10.0);
        assert_eq!(p.price("Claude-3-5-Sonnet-20241022").unwrap().output, 15.0);
        assert!(p.price("some-private-model").is_none());
        assert!(TABLE.len() >= 40);
    }

    /// Why: cost is tokens times the per-million price; no tokens or no price means no figure,
    /// not zero; an override wins over the table.
    #[test]
    fn cost_is_tokens_times_price_and_overridable() {
        let p = Prices::builtin();
        let c = p
            .cost("gpt-4o", Some(1_000_000.0), Some(500_000.0))
            .unwrap();
        assert!((c - 7.5).abs() < 1e-9);
        assert_eq!(p.cost("gpt-4o", None, None), None);
        assert_eq!(p.cost("nope", Some(1.0), None), None);
        let o = Prices::with(
            &[(
                "gpt-4o".to_string(),
                Price {
                    input: 1.0,
                    output: 2.0,
                },
            )]
            .into(),
        );
        assert_eq!(o.cost("gpt-4o", Some(1e6), Some(1e6)), Some(3.0));
        assert!(
            Prices::check(
                &[(
                    "m".to_string(),
                    Price {
                        input: -1.0,
                        output: 0.0
                    }
                )]
                .into()
            )
            .is_err()
        );
    }
}
