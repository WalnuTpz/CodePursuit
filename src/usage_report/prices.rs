use codepursuit_core::{ProviderUsage, UsageFinality, UsageSource};
use rustix::fs::{Mode, OFlags, open};
use serde::de::{MapAccess, Visitor, value::MapAccessDeserializer};
use serde::{Deserialize, Deserializer};
use std::collections::HashMap;
use std::fs::File;
use std::io::Read;
use std::path::Path;

const MAX_PRICE_BYTES: usize = 128 * 1024;

pub(super) struct Prices(HashMap<String, [f64; 4]>);

#[derive(Deserialize)]
#[serde(remote = "Self", deny_unknown_fields)]
struct Row {
    model: String,
    input: f64,
    output: f64,
    #[serde(default, deserialize_with = "optional_rate")]
    cached_input: Option<f64>,
    #[serde(default, deserialize_with = "optional_rate")]
    cache_creation_input: Option<f64>,
}

// Serde also accepts positional arrays for structs. Require a map before
// delegating field and duplicate-key checks to the derived Row deserializer.
impl<'de> Deserialize<'de> for Row {
    fn deserialize<D: Deserializer<'de>>(de: D) -> Result<Self, D::Error> {
        struct Object;

        impl<'de> Visitor<'de> for Object {
            type Value = Row;

            fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
                f.write_str("a price object")
            }

            fn visit_map<M: MapAccess<'de>>(self, map: M) -> Result<Row, M::Error> {
                Row::deserialize(MapAccessDeserializer::new(map))
            }
        }

        de.deserialize_map(Object)
    }
}

// Only an omitted rate inherits the input price. An explicit null is invalid.
fn optional_rate<'de, D: Deserializer<'de>>(de: D) -> Result<Option<f64>, D::Error> {
    f64::deserialize(de).map(Some)
}

impl Prices {
    pub(super) fn read(path: &Path) -> Result<Self, String> {
        let flags = OFlags::RDONLY | OFlags::CLOEXEC | OFlags::NONBLOCK;
        let file = File::from(
            open(path, flags, Mode::empty())
                .map_err(|e| format!("Cannot open price table: {e}"))?,
        );
        if !file
            .metadata()
            .map_err(|e| format!("Cannot inspect price table: {e}"))?
            .is_file()
        {
            return Err("Select a regular file for the price table.".to_owned());
        }
        let mut bytes = Vec::new();
        file.take((MAX_PRICE_BYTES + 1) as u64)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("Cannot read price table: {e}"))?;
        if bytes.len() > MAX_PRICE_BYTES {
            return Err("Price table exceeds the 128 KiB limit.".to_owned());
        }
        let rows: Vec<Row> = serde_json::from_slice(&bytes).map_err(|e| {
            format!(
                "Invalid price table at line {}, column {}. Each entry must be an object with model, input and output. Only cached_input and cache_creation_input are optional.",
                e.line(),
                e.column()
            )
        })?;
        let mut prices = HashMap::new();
        for (index, row) in rows.into_iter().enumerate() {
            let number = index + 1;
            if row.model.trim().is_empty() {
                return Err(format!("Price table entry {number} needs a model ID."));
            }
            let rates = [
                row.input,
                row.output,
                row.cached_input.unwrap_or(row.input),
                row.cache_creation_input.unwrap_or(row.input),
            ];
            if rates.iter().any(|rate| !rate.is_finite() || *rate < 0.0) {
                return Err(format!(
                    "Price table entry {number} requires finite, nonnegative rates."
                ));
            }
            if prices.insert(row.model, rates).is_some() {
                return Err(format!(
                    "Price table entry {number} repeats an earlier model ID."
                ));
            }
        }
        Ok(Self(prices))
    }

    pub(super) fn estimate_usd(
        &self,
        reported: Option<&str>,
        usage: &ProviderUsage,
    ) -> Option<f64> {
        if usage.source() != UsageSource::ProviderReported
            || usage.finality() != UsageFinality::Final
        {
            return None;
        }
        let &[input, output, read, create] = self.0.get(reported?)?;
        let mut ordinary = usage.input_tokens()?;
        let generated = usage.output_tokens()?;
        let total = ordinary.checked_add(generated)?;
        if usage.total_tokens().is_some_and(|n| n != total)
            || usage.reasoning_tokens().is_some_and(|n| n > generated)
            || usage.cached_input_tokens().is_some_and(|n| n > ordinary)
        {
            return None;
        }
        let cost = |tokens: u64, rate: f64| tokens as f64 / 1_000_000.0 * rate;
        let mut usd = cost(generated, output);
        for (rate, count) in [
            (read, usage.cached_input_tokens()),
            (create, usage.cache_creation_input_tokens()),
        ] {
            if rate != input {
                let count = count?;
                ordinary = ordinary.checked_sub(count)?;
                usd += cost(count, rate);
            }
        }
        usd += cost(ordinary, input);
        usd.is_finite().then_some(usd)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use UsageFinality::{Final, Provisional};
    use UsageSource::{LocalEstimate, ProviderReported};

    fn table(json: &str) -> Result<Prices, String> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("prices.json");
        std::fs::write(&path, json).unwrap();
        Prices::read(&path)
    }

    fn usage(read: Option<u64>, create: Option<u64>) -> ProviderUsage {
        ProviderUsage::new(
            ProviderReported,
            Final,
            Some(100),
            Some(20),
            read,
            Some(10),
            Some(120),
        )
        .unwrap()
        .with_cache_creation_input_tokens(create)
        .unwrap()
    }

    #[test]
    fn uses_only_the_reported_model_and_prices_each_token_once() {
        let prices = table(
            r#"[
                {"model":"requested","input":9,"output":9},
                {"model":"served","input":1,"output":2,"cached_input":0.1,"cache_creation_input":1.2}
            ]"#,
        )
        .unwrap();
        let observed = usage(Some(10), Some(20));
        let usd = prices.estimate_usd(Some("served"), &observed).unwrap();
        assert!((usd - 0.000135).abs() < 1e-12);
        for id in [None, Some("Served"), Some("served "), Some("other")] {
            assert_eq!(prices.estimate_usd(id, &observed), None);
        }
        for incomplete in [usage(None, Some(20)), usage(Some(10), None)] {
            assert_eq!(prices.estimate_usd(Some("served"), &incomplete), None);
        }
    }

    #[test]
    fn missing_cache_counts_require_equal_prices_and_explicit_zero_is_known() {
        let prices = table(
            r#"[
                {"model":"flat","input":1,"output":2,"cached_input":1},
                {"model":"free","input":0,"output":0,"cache_creation_input":2}
            ]"#,
        )
        .unwrap();
        let unknown = usage(None, None);
        let usd = prices.estimate_usd(Some("flat"), &unknown).unwrap();
        assert!((usd - 0.000140).abs() < 1e-12);
        assert_eq!(prices.estimate_usd(Some("free"), &unknown), None);
        assert_eq!(
            prices.estimate_usd(Some("free"), &usage(None, Some(0))),
            Some(0.0)
        );
    }

    #[test]
    fn incomplete_provisional_and_inconsistent_counts_have_no_estimate() {
        let prices = table(r#"[{"model":"m","input":1,"output":2}]"#).unwrap();
        for source in [ProviderReported, LocalEstimate] {
            let provisional =
                ProviderUsage::new(source, Provisional, Some(1), Some(2), None, None, None)
                    .unwrap();
            assert_eq!(prices.estimate_usd(Some("m"), &provisional), None);
        }
        for (input, output, read, reasoning, total) in [
            (None, None, None, None, Some(3)),
            (Some(1), Some(2), Some(2), None, None),
            (Some(1), Some(2), None, Some(3), None),
            (Some(1), Some(2), None, None, Some(4)),
            (Some(u64::MAX), Some(1), None, None, None),
        ] {
            let observed = ProviderUsage::new(
                ProviderReported,
                Final,
                input,
                output,
                read,
                reasoning,
                total,
            )
            .unwrap();
            assert_eq!(prices.estimate_usd(Some("m"), &observed), None);
        }
    }

    #[test]
    fn price_entries_require_named_fields() {
        assert!(table(r#"[["m",2,8,0.5,2.5]]"#).is_err());
        assert!(table(r#"[{"model":"m","input":2,"input":8,"output":2.5}]"#).is_err());
    }

    #[test]
    fn invalid_entries_never_echo_the_table() {
        for invalid in [
            r#"[{"model":"secret","input":1,"output":2},{"model":"secret","input":2,"output":3}]"#,
            r#"[{"model":"m","input":1,"output":2,"secret":3}]"#,
            r#"[{"model":"secret","input":1,"output":2,"cached_input":null}]"#,
            r#"[{"model":"secret","input":1,"output":2,"cache_creation_input":-1}]"#,
            r#"[{"model":"secret","input":1e999,"output":2}]"#,
            r#"[{"model":"secret","input":1}]"#,
        ] {
            let error = table(invalid).err().expect("invalid table was accepted");
            assert!(!error.contains("secret"));
        }
        let large = format!("[]{}", " ".repeat(MAX_PRICE_BYTES));
        assert!(table(&large).err().unwrap().contains("128 KiB"));
    }
}
