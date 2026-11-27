//! `exchange_rate`: currency conversion with free daily rates from open.er-api.com (no key).

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::calculate::{evaluate, format_sig};
use super::{Tool, ToolContext, http_error, or_cancelled, str_field};
use crate::error::AgentError;

const RATES_URL: &str = "https://open.er-api.com/v6/latest/";
/// How long a base currency's rate table is reused.
const CACHE_TTL: Duration = Duration::from_secs(60 * 60);

/// Rates for one base currency.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct RateTable {
    pub rates: HashMap<String, f64>,
    /// Human-readable provider update time, e.g. "Thu, 27 Nov 2026 00:02 UTC".
    pub updated: String,
}

/// Currency conversion tool.
pub struct ExchangeRate {
    cache: Mutex<HashMap<String, (Instant, RateTable)>>,
}

impl Default for ExchangeRate {
    fn default() -> Self {
        Self::new()
    }
}

impl ExchangeRate {
    /// Create the tool with an empty rate cache.
    pub fn new() -> Self {
        Self {
            cache: Mutex::new(HashMap::new()),
        }
    }

    fn cached(&self, base: &str, now: Instant) -> Option<RateTable> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        match cache.get(base) {
            Some((at, table)) if now.saturating_duration_since(*at) < CACHE_TTL => {
                Some(table.clone())
            }
            Some(_) => {
                cache.remove(base);
                None
            }
            None => None,
        }
    }

    fn store(&self, base: &str, table: RateTable, now: Instant) {
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .insert(base.to_owned(), (now, table));
    }

    async fn table(&self, base: &str, ctx: &ToolContext) -> Result<RateTable, AgentError> {
        if let Some(t) = self.cached(base, Instant::now()) {
            return Ok(t);
        }
        let resp = ctx
            .http
            .get(format!("{RATES_URL}{base}"))
            .timeout(Duration::from_secs(15))
            .send()
            .await
            .map_err(|e| http_error("exchange rate", e))?;
        let status = resp.status();
        let body: Value = match resp.json().await {
            Ok(b) => b,
            Err(_) if !status.is_success() => {
                return Err(AgentError::tool(format!(
                    "exchange rate lookup failed with HTTP {}",
                    status.as_u16()
                )));
            }
            Err(e) => return Err(http_error("exchange rate", e)),
        };
        let table = parse_rates(&body, base)?;
        self.store(base, table.clone(), Instant::now());
        Ok(table)
    }
}

/// Format the provider's RFC 2822 timestamp ("Fri, 27 Nov 2026 00:02:31 +0000") as
/// "Fri, 27 Nov 2026 00:02 UTC"; unparseable text is passed through.
fn format_updated(raw: &str) -> String {
    match chrono::DateTime::parse_from_rfc2822(raw.trim()) {
        Ok(dt) => dt
            .with_timezone(&chrono::Utc)
            .format("%a, %d %b %Y %H:%M UTC")
            .to_string(),
        Err(_) => raw.trim().to_owned(),
    }
}

/// Parse an open.er-api.com `latest` response.
pub(crate) fn parse_rates(body: &Value, base: &str) -> Result<RateTable, AgentError> {
    if body.get("result").and_then(Value::as_str) != Some("success") {
        let kind = body
            .get("error-type")
            .and_then(Value::as_str)
            .unwrap_or("unknown error");
        return Err(match kind {
            "unsupported-code" => AgentError::tool(format!(
                "`{base}` is not a currency code this source supports; use a 3-letter ISO code like USD or EUR"
            )),
            k => AgentError::tool(format!("exchange rate source returned an error: {k}")),
        });
    }
    let rates: HashMap<String, f64> = body
        .get("rates")
        .and_then(Value::as_object)
        .map(|m| {
            m.iter()
                .filter_map(|(k, v)| Some((k.to_ascii_uppercase(), v.as_f64()?)))
                .collect()
        })
        .unwrap_or_default();
    if rates.is_empty() {
        return Err(AgentError::tool("exchange rate source returned no rates"));
    }
    let updated = body
        .get("time_last_update_utc")
        .and_then(Value::as_str)
        .map(format_updated)
        .unwrap_or_else(|| "unknown time".into());
    Ok(RateTable { rates, updated })
}

/// Names and symbols (normalized: lowercase, no dots, single spaces) mapped to ISO codes.
const CURRENCY_NAMES: &[(&str, &str)] = &[
    ("dollar", "USD"),
    ("us dollar", "USD"),
    ("american dollar", "USD"),
    ("buck", "USD"),
    ("bucks", "USD"),
    ("euro", "EUR"),
    ("dong", "VND"),
    ("vietnamese dong", "VND"),
    ("vnd", "VND"),
    ("yen", "JPY"),
    ("japanese yen", "JPY"),
    ("pound", "GBP"),
    ("pound sterling", "GBP"),
    ("pounds sterling", "GBP"),
    ("sterling", "GBP"),
    ("british pound", "GBP"),
    ("quid", "GBP"),
    ("won", "KRW"),
    ("korean won", "KRW"),
    ("south korean won", "KRW"),
    ("yuan", "CNY"),
    ("rmb", "CNY"),
    ("renminbi", "CNY"),
    ("chinese yuan", "CNY"),
    ("baht", "THB"),
    ("thai baht", "THB"),
    ("singapore dollar", "SGD"),
    ("singaporean dollar", "SGD"),
    ("aussie dollar", "AUD"),
    ("aussie", "AUD"),
    ("australian dollar", "AUD"),
    ("canadian dollar", "CAD"),
    ("loonie", "CAD"),
    ("new zealand dollar", "NZD"),
    ("kiwi dollar", "NZD"),
    ("hong kong dollar", "HKD"),
    ("taiwan dollar", "TWD"),
    ("new taiwan dollar", "TWD"),
    ("swiss franc", "CHF"),
    ("franc", "CHF"),
    ("indian rupee", "INR"),
    ("rupee", "INR"),
    ("indonesian rupiah", "IDR"),
    ("rupiah", "IDR"),
    ("malaysian ringgit", "MYR"),
    ("ringgit", "MYR"),
    ("philippine peso", "PHP"),
    ("mexican peso", "MXN"),
    ("russian ruble", "RUB"),
    ("rouble", "RUB"),
    ("ruble", "RUB"),
    ("turkish lira", "TRY"),
    ("lira", "TRY"),
    ("brazilian real", "BRL"),
    ("swedish krona", "SEK"),
    ("norwegian krone", "NOK"),
    ("danish krone", "DKK"),
    ("polish zloty", "PLN"),
    ("zloty", "PLN"),
    ("south african rand", "ZAR"),
    ("rand", "ZAR"),
    ("uae dirham", "AED"),
    ("dirham", "AED"),
    ("saudi riyal", "SAR"),
    ("riyal", "SAR"),
    ("israeli shekel", "ILS"),
    ("shekel", "ILS"),
];

/// Names of things this source does not price.
const CRYPTO_NAMES: &[&str] = &[
    "bitcoin",
    "btc",
    "ethereum",
    "ether",
    "eth",
    "dogecoin",
    "doge",
    "litecoin",
    "ltc",
    "solana",
    "sol",
    "ripple",
    "xrp",
    "tether",
    "usdt",
    "usdc",
    "bnb",
    "cardano",
    "ada",
    "crypto",
    "cryptocurrency",
    "xbt",
];

/// Resolve an ISO code or common name ("US dollars", "euro", "dong") to an upper-case ISO code.
pub(crate) fn resolve_currency(input: &str) -> Result<String, AgentError> {
    let norm = input
        .trim()
        .to_lowercase()
        .replace('.', "")
        .replace(['_', '-'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    let norm = norm.strip_prefix("the ").unwrap_or(&norm).to_owned();
    // Singular candidates: as typed, then without a plural "s"/"es".
    let mut candidates = vec![norm.clone()];
    for suffix in ["es", "s"] {
        if let Some(stem) = norm.strip_suffix(suffix) {
            candidates.push(stem.to_owned());
        }
    }
    if candidates
        .iter()
        .any(|c| CRYPTO_NAMES.contains(&c.as_str()))
    {
        return Err(AgentError::tool(format!(
            "`{}`: cryptocurrency is not supported by this source; only fiat currencies are",
            input.trim()
        )));
    }
    for c in &candidates {
        if let Some((_, code)) = CURRENCY_NAMES.iter().find(|(n, _)| n == c) {
            return Ok((*code).to_owned());
        }
    }
    let t = input.trim();
    if t.len() == 3 && t.chars().all(|c| c.is_ascii_alphabetic()) {
        return Ok(t.to_ascii_uppercase());
    }
    Err(AgentError::tool(format!(
        "unknown currency `{t}`; use a 3-letter ISO code such as USD, EUR or VND"
    )))
}

/// Format a money amount: two decimals for amounts of 1 and up, four significant digits below.
fn format_money(x: f64) -> String {
    let a = x.abs();
    if a >= 1.0 {
        let int_digits = (a.log10().floor() as usize).saturating_add(1);
        format_sig(x, (int_digits + 2).min(17))
    } else {
        format_sig(x, 4)
    }
}

/// Render the conversion line.
pub(crate) fn format_conversion(
    amount: f64,
    from: &str,
    to: &str,
    rate: f64,
    updated: &str,
) -> String {
    format!(
        "{} {from} = {} {to} (rate 1 {from} = {} {to}, updated {updated})",
        format_sig(amount, 10),
        format_money(amount * rate),
        format_sig(rate, 6),
    )
}

fn amount_field(input: &Value) -> Result<f64, AgentError> {
    let amount = match input.get("amount") {
        None | Some(Value::Null) => 1.0,
        Some(Value::Number(n)) => n.as_f64().unwrap_or(f64::NAN),
        Some(Value::String(s)) if s.trim().is_empty() => 1.0,
        Some(Value::String(s)) => evaluate(s).map_err(AgentError::tool)?,
        Some(_) => return Err(AgentError::tool("`amount` must be a number")),
    };
    if amount.is_finite() {
        Ok(amount)
    } else {
        Err(AgentError::tool("`amount` is not a finite number"))
    }
}

#[async_trait]
impl Tool for ExchangeRate {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "exchange_rate".into(),
            description: "Convert an amount of money between currencies at the current market \
                          rate (updated daily). Accepts ISO codes (USD, EUR, VND) or names \
                          (\"dollars\", \"euro\", \"dong\", \"yen\"). Fiat currencies only, no \
                          cryptocurrency. Use for any currency question; do not guess rates."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "amount": {"type": "number", "description": "Amount of the 'from' currency. Defaults to 1."},
                    "from": {"type": "string", "description": "Currency to convert from, e.g. \"USD\" or \"dollars\"."},
                    "to": {"type": "string", "description": "Currency to convert to, e.g. \"VND\" or \"dong\"."}
                },
                "required": ["from", "to"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Checking the exchange rate.".into())
    }

    fn timeout(&self) -> Duration {
        Duration::from_secs(20)
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let amount = amount_field(&input)?;
        let from = resolve_currency(str_field(&input, "from")?)?;
        let to = resolve_currency(str_field(&input, "to")?)?;
        let table = or_cancelled(&ctx.cancel, self.table(&from, ctx)).await??;
        let rate = if from == to {
            1.0
        } else {
            *table.rates.get(&to).ok_or_else(|| {
                AgentError::tool(format!(
                    "`{to}` is not a currency code this source supports; use a 3-letter ISO code like USD or EUR"
                ))
            })?
        };
        Ok(format_conversion(amount, &from, &to, rate, &table.updated))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const FIXTURE: &str = r#"{
        "result": "success",
        "provider": "https://www.exchangerate-api.com",
        "documentation": "https://www.exchangerate-api.com/docs/free",
        "terms_of_use": "https://www.exchangerate-api.com/terms",
        "time_last_update_unix": 1796083351,
        "time_last_update_utc": "Fri, 27 Nov 2026 00:02:31 +0000",
        "time_next_update_unix": 1796170781,
        "time_next_update_utc": "Sat, 28 Nov 2026 00:19:41 +0000",
        "time_eol_unix": 0,
        "base_code": "USD",
        "rates": {"USD": 1, "EUR": 0.9234, "JPY": 154.32, "VND": 25400, "GBP": 0.7891}
    }"#;

    #[test]
    fn parses_fixture() {
        let t = parse_rates(&serde_json::from_str(FIXTURE).unwrap(), "USD").unwrap();
        assert_eq!(t.rates.len(), 5);
        assert_eq!(t.rates["VND"], 25400.0);
        assert_eq!(t.rates["USD"], 1.0);
        assert_eq!(t.updated, "Fri, 27 Nov 2026 00:02 UTC");
    }

    #[test]
    fn error_responses() {
        let bad = json!({"result": "error", "error-type": "unsupported-code"});
        let e = parse_rates(&bad, "XYZ").unwrap_err().to_string();
        assert!(e.contains("`XYZ`") && e.contains("ISO"), "{e}");
        let other = json!({"result": "error", "error-type": "quota-reached"});
        assert!(
            parse_rates(&other, "USD")
                .unwrap_err()
                .to_string()
                .contains("quota-reached")
        );
        assert!(parse_rates(&json!({}), "USD").is_err());
        let empty = json!({"result": "success", "rates": {}});
        assert!(parse_rates(&empty, "USD").is_err());
    }

    #[test]
    fn unparseable_timestamp_passes_through() {
        assert_eq!(format_updated("yesterday"), "yesterday");
        let body = json!({"result": "success", "rates": {"EUR": 1.0}});
        assert_eq!(parse_rates(&body, "USD").unwrap().updated, "unknown time");
    }

    #[test]
    fn resolves_codes_and_names() {
        let ok = |s: &str| resolve_currency(s).unwrap();
        assert_eq!(ok("usd"), "USD");
        assert_eq!(ok("VND"), "VND");
        assert_eq!(ok("dollars"), "USD");
        assert_eq!(ok("US dollars"), "USD");
        assert_eq!(ok("U.S. Dollars"), "USD");
        assert_eq!(ok("euro"), "EUR");
        assert_eq!(ok("Euros"), "EUR");
        assert_eq!(ok("dong"), "VND");
        assert_eq!(ok("Vietnamese dong"), "VND");
        assert_eq!(ok("yen"), "JPY");
        assert_eq!(ok("pound"), "GBP");
        assert_eq!(ok("pounds sterling"), "GBP");
        assert_eq!(ok("won"), "KRW");
        assert_eq!(ok("yuan"), "CNY");
        assert_eq!(ok("RMB"), "CNY");
        assert_eq!(ok("baht"), "THB");
        assert_eq!(ok("Singapore dollars"), "SGD");
        assert_eq!(ok("Aussie dollars"), "AUD");
        assert_eq!(ok("  the euro "), "EUR");
        assert_eq!(ok("chf"), "CHF");
    }

    #[test]
    fn rejects_crypto_and_unknown() {
        for c in ["bitcoin", "BTC", "Ethereum", "dogecoins", "crypto"] {
            let e = resolve_currency(c).unwrap_err().to_string();
            assert!(e.contains("cryptocurrency is not supported"), "{c}: {e}");
        }
        let e = resolve_currency("zorkmids").unwrap_err().to_string();
        assert!(e.contains("unknown currency"), "{e}");
        assert!(resolve_currency("").is_err());
        assert!(resolve_currency("us1").is_err());
    }

    #[test]
    fn formats_conversion_line() {
        assert_eq!(
            format_conversion(100.0, "USD", "VND", 25400.0, "Fri, 27 Nov 2026 00:02 UTC"),
            "100 USD = 2,540,000 VND (rate 1 USD = 25,400 VND, updated Fri, 27 Nov 2026 00:02 UTC)"
        );
        assert_eq!(
            format_conversion(1.0, "USD", "EUR", 0.9234, "t"),
            "1 USD = 0.9234 EUR (rate 1 USD = 0.9234 EUR, updated t)"
        );
        assert_eq!(
            format_conversion(250.0, "USD", "JPY", 154.32, "t"),
            "250 USD = 38,580 JPY (rate 1 USD = 154.32 JPY, updated t)"
        );
        assert_eq!(
            format_conversion(1_000_000.0, "VND", "USD", 0.00003937, "t"),
            "1,000,000 VND = 39.37 USD (rate 1 VND = 0.00003937 USD, updated t)"
        );
        assert_eq!(
            format_conversion(19.99, "EUR", "USD", 1.0829, "t"),
            "19.99 EUR = 21.65 USD (rate 1 EUR = 1.0829 USD, updated t)"
        );
    }

    #[test]
    fn amount_parsing() {
        assert_eq!(amount_field(&json!({})).unwrap(), 1.0);
        assert_eq!(amount_field(&json!({"amount": 12.5})).unwrap(), 12.5);
        assert_eq!(amount_field(&json!({"amount": "1,500"})).unwrap(), 1500.0);
        assert_eq!(amount_field(&json!({"amount": null})).unwrap(), 1.0);
        assert!(amount_field(&json!({"amount": "lots"})).is_err());
        assert!(amount_field(&json!({"amount": true})).is_err());
    }

    #[test]
    fn cache_expires_after_an_hour() {
        let tool = ExchangeRate::new();
        let table = parse_rates(&serde_json::from_str(FIXTURE).unwrap(), "USD").unwrap();
        let t0 = Instant::now();
        assert!(tool.cached("USD", t0).is_none());
        tool.store("USD", table.clone(), t0);
        assert_eq!(
            tool.cached("USD", t0 + Duration::from_secs(59 * 60)),
            Some(table)
        );
        assert!(tool.cached("EUR", t0).is_none());
        assert!(
            tool.cached("USD", t0 + Duration::from_secs(61 * 60))
                .is_none()
        );
        // expired entries are evicted
        assert!(tool.cached("USD", t0).is_none());
    }

    #[test]
    fn tool_metadata() {
        let t = ExchangeRate::new();
        assert_eq!(t.spec().name, "exchange_rate");
        assert!(!t.untrusted());
        assert!(!t.sensitive());
        assert_eq!(
            t.spoken_hint(&json!({})).as_deref(),
            Some("Checking the exchange rate.")
        );
        assert!(t.timeout() >= Duration::from_secs(10));
    }
}
