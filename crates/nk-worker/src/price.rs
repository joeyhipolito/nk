//! An optional price table, used only when a program reports tokens but no cost.
//!
//! There are no built-in prices: a guessed price is a wrong price. The table is empty
//! until the caller sets entries or loads a JSON file. The file is one JSON object whose keys are
//! model names and whose values give dollars per million tokens of each kind, all four required:
//!
//! ```json
//! { "some-model": { "input": 3.0, "output": 15.0, "cache_read": 0.3, "cache_write": 3.75 } }
//! ```
//!
//! `nk` looks for it at `NK_PRICES`, else at `~/.alluka/engine/prices.json` when that file exists.

use nk_core::{Fault, Outcome, Usage};
use serde::Deserialize;
use std::collections::HashMap;

/// What one model costs, in US dollars per million tokens of each kind.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ModelPrice {
    /// Per million input tokens (not counting cached ones).
    pub input: f64,
    /// Per million output tokens.
    pub output: f64,
    /// Per million tokens read from the prompt cache.
    pub cache_read: f64,
    /// Per million tokens written to the prompt cache.
    pub cache_write: f64,
}

impl ModelPrice {
    /// The cost in dollars of `usage` at this price.
    pub fn cost_usd(&self, usage: &Usage) -> f64 {
        (usage.input_tokens as f64 * self.input
            + usage.output_tokens as f64 * self.output
            + usage.cache_read_tokens as f64 * self.cache_read
            + usage.cache_write_tokens as f64 * self.cache_write)
            / 1_000_000.0
    }
}

/// Reads a price table from JSON text: an object whose keys are model names and whose
/// values are `{"input": .., "output": .., "cache_read": .., "cache_write": ..}`.
/// `source` names where the text came from, for error messages. Anything malformed,
/// missing a field, carrying an unknown field, negative or not finite is `Fault::invalid`.
pub(crate) fn parse_prices(text: &str, source: &str) -> Outcome<HashMap<String, ModelPrice>> {
    let table: HashMap<String, ModelPrice> =
        serde_json::from_str(text).map_err(|e| Fault::invalid(format!("price file {source}: {e}")))?;
    for (model, price) in &table {
        for (field, value) in [
            ("input", price.input),
            ("output", price.output),
            ("cache_read", price.cache_read),
            ("cache_write", price.cache_write),
        ] {
            if !value.is_finite() || value < 0.0 {
                return Err(Fault::invalid(format!(
                    "price file {source}: {model}.{field} must be a number of dollars per million tokens, 0 or more"
                )));
            }
        }
    }
    Ok(table)
}

/// Fills `usage.cost_usd` from the table, but only when the program reported no cost,
/// reported some tokens, and `model` (the name the program reported, else the requested
/// one) has a price. In every other case the cost is left as it is.
pub(crate) fn fill_cost(usage: &mut Usage, model: Option<&str>, prices: &HashMap<String, ModelPrice>) {
    if usage.cost_usd.is_some() {
        return;
    }
    let reported_tokens =
        usage.input_tokens + usage.output_tokens + usage.cache_read_tokens + usage.cache_write_tokens;
    if reported_tokens == 0 {
        return;
    }
    if let Some(price) = model.and_then(|name| prices.get(name)) {
        usage.cost_usd = Some(price.cost_usd(usage));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nk_core::FaultKind;

    const PRICE: ModelPrice = ModelPrice { input: 3.0, output: 15.0, cache_read: 0.3, cache_write: 3.75 };

    fn table() -> HashMap<String, ModelPrice> {
        HashMap::from([("m1".to_string(), PRICE)])
    }

    fn usage(cost: Option<f64>) -> Usage {
        Usage { input_tokens: 1_000_000, output_tokens: 100_000, cost_usd: cost, ..Usage::default() }
    }

    fn close(a: Option<f64>, b: f64) -> bool {
        a.is_some_and(|a| (a - b).abs() < 1e-9)
    }

    #[test]
    fn cost_is_dollars_per_million_for_each_kind_of_token() {
        let u = Usage {
            input_tokens: 1_000_000,
            output_tokens: 1_000_000,
            cache_read_tokens: 1_000_000,
            cache_write_tokens: 1_000_000,
            ..Usage::default()
        };
        assert!((PRICE.cost_usd(&u) - 22.05).abs() < 1e-9);
    }

    #[test]
    fn a_reported_cost_wins_over_the_table() {
        let mut u = usage(Some(0.5));
        fill_cost(&mut u, Some("m1"), &table());
        assert_eq!(u.cost_usd, Some(0.5));
    }

    #[test]
    fn a_missing_cost_is_computed_from_the_tokens() {
        let mut u = usage(None);
        fill_cost(&mut u, Some("m1"), &table());
        assert!(close(u.cost_usd, 4.5), "{:?}", u.cost_usd);
    }

    #[test]
    fn an_unknown_model_or_no_model_leaves_the_cost_empty() {
        let mut u = usage(None);
        fill_cost(&mut u, Some("other"), &table());
        assert_eq!(u.cost_usd, None);
        fill_cost(&mut u, None, &table());
        assert_eq!(u.cost_usd, None);
        fill_cost(&mut u, Some("m1"), &HashMap::new());
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn no_reported_tokens_never_becomes_a_zero_cost() {
        let mut u = Usage::default();
        fill_cost(&mut u, Some("m1"), &table());
        assert_eq!(u.cost_usd, None);
    }

    #[test]
    fn a_good_file_text_parses_into_a_table() {
        let text = r#"{"m1": {"input": 3, "output": 15, "cache_read": 0.3, "cache_write": 3.75}}"#;
        assert_eq!(parse_prices(text, "prices.json").ok(), Some(table()));
        assert_eq!(parse_prices("{}", "prices.json").ok(), Some(HashMap::new()));
    }

    #[test]
    fn bad_price_files_are_invalid_faults_that_name_the_problem() {
        let cases = [
            ("not json", "price file x"),
            (r#"[1,2]"#, "price file x"),
            (r#"{"m": {"input": 1, "output": 2, "cache_read": 3}}"#, "cache_write"),
            (r#"{"m": {"input": 1, "output": 2, "cache_read": 3, "cache_write": 4, "extra": 5}}"#, "extra"),
            (r#"{"m": {"input": "3", "output": 2, "cache_read": 3, "cache_write": 4}}"#, "price file x"),
            (r#"{"m": {"input": -1, "output": 2, "cache_read": 3, "cache_write": 4}}"#, "m.input"),
        ];
        for (text, needle) in cases {
            match parse_prices(text, "x") {
                Err(fault) => {
                    assert_eq!(fault.kind, FaultKind::Invalid, "{text}");
                    assert!(fault.message.contains(needle), "{text}: {fault}");
                }
                Ok(t) => panic!("{text} was accepted as {t:?}"),
            }
        }
    }
}
