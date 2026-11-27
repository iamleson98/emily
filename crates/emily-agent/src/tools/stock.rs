//! `stock_quote`: latest price for a ticker or company name via Finnhub (keyed) with a Yahoo Finance fallback.

use async_trait::async_trait;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, http_error, or_cancelled, str_field};
use crate::error::AgentError;

const FINNHUB_QUOTE_URL: &str = "https://finnhub.io/api/v1/quote";
const FINNHUB_SEARCH_URL: &str = "https://finnhub.io/api/v1/search";
const SEARCH_URL: &str = "https://query2.finance.yahoo.com/v1/finance/search";
const CHART_URL: &str = "https://query1.finance.yahoo.com/v8/finance/chart";
/// Yahoo rejects requests without a browser-like User-Agent.
const USER_AGENT: &str = "Mozilla/5.0 (Macintosh; Intel Mac OS X 10_15_7) AppleWebKit/605.1.15 \
                          (KHTML, like Gecko) Version/17.5 Safari/605.1.15";

/// Stock / ETF / index / crypto quote tool.
pub struct StockQuote;

/// Whether `input` is shaped like a ticker symbol as opposed to a company name.
///
/// Tickers are written upper-case with no spaces: `NVDA`, `BRK-B`, `^GSPC`, `BTC-USD`,
/// `EURUSD=X`, `7203.T`. Anything else (`nvidia`, `Nvidia`, `and video stock`) is treated as a
/// name, which is what a mis-heard spoken request usually is.
pub(crate) fn looks_like_symbol(input: &str) -> bool {
    let s = input.trim().trim_start_matches('$');
    let s = s.strip_prefix('^').unwrap_or(s);
    if s.is_empty() || s.len() > 12 {
        return false;
    }
    let (base, suffix) = match s.find(['.', '-', '=']) {
        Some(i) => (&s[..i], Some(&s[i + 1..])),
        None => (s, None),
    };
    let ok = |part: &str, max: usize| {
        (1..=max).contains(&part.len())
            && part
                .bytes()
                .all(|b| b.is_ascii_uppercase() || b.is_ascii_digit())
    };
    ok(base, 6) && suffix.is_none_or(|x| ok(x, 5))
}

/// Strip filler a speaker adds around a company name ("nvidia stock price").
pub(crate) fn clean_company_query(input: &str) -> String {
    const FILLER: &[&str] = &[
        "stock", "stocks", "share", "shares", "price", "prices", "quote", "of", "the", "for",
        "ticker",
    ];
    let words: Vec<&str> = input
        .split_whitespace()
        .filter(|w| !FILLER.contains(&w.to_ascii_lowercase().as_str()))
        .collect();
    if words.is_empty() {
        input.trim().to_owned()
    } else {
        words.join(" ")
    }
}

/// A search hit worth quoting.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct SearchHit {
    pub symbol: String,
    pub name: Option<String>,
}

/// Pick the best symbol from a Yahoo search response, preferring tradable instruments.
pub(crate) fn parse_search(body: &Value) -> Option<SearchHit> {
    let quotes = body.get("quotes")?.as_array()?;
    let rank = |q: &Value| match q.get("quoteType").and_then(Value::as_str) {
        Some("EQUITY") => 0,
        Some("ETF") => 1,
        Some("INDEX") | Some("CRYPTOCURRENCY") | Some("CURRENCY") | Some("FUTURE") => 2,
        Some("MUTUALFUND") => 3,
        _ => 4,
    };
    let best = quotes
        .iter()
        .filter(|q| q.get("symbol").and_then(Value::as_str).is_some())
        .min_by_key(|q| rank(q))?;
    Some(SearchHit {
        symbol: best.get("symbol")?.as_str()?.to_owned(),
        name: ["longname", "shortname"]
            .iter()
            .find_map(|k| best.get(*k).and_then(Value::as_str))
            .map(str::to_owned),
    })
}

/// Format a price; sub-dollar instruments get four decimals. `scale` is the instrument's price.
fn price(v: f64, scale: f64) -> String {
    if scale.abs() < 1.0 {
        format!("{v:.4}")
    } else {
        format!("{v:.2}")
    }
}

/// Render a Yahoo chart response as compact text.
pub(crate) fn format_quote(
    body: &Value,
    fallback_name: Option<&str>,
) -> Result<String, AgentError> {
    let chart = body
        .get("chart")
        .ok_or_else(|| AgentError::tool("unexpected response from the quote service"))?;
    if let Some(err) = chart.get("error").filter(|e| !e.is_null()) {
        let desc = err
            .get("description")
            .and_then(Value::as_str)
            .unwrap_or("unknown symbol");
        return Err(AgentError::tool(format!("quote lookup failed: {desc}")));
    }
    let meta = chart
        .get("result")
        .and_then(Value::as_array)
        .and_then(|r| r.first())
        .and_then(|r| r.get("meta"))
        .ok_or_else(|| AgentError::tool("no quote data returned"))?;
    let text = |k: &str| meta.get(k).and_then(Value::as_str);
    let symbol = text("symbol").unwrap_or("?");
    let last = meta
        .get("regularMarketPrice")
        .and_then(Value::as_f64)
        .ok_or_else(|| AgentError::tool(format!("no price available for {symbol}")))?;
    let name = text("longName")
        .or_else(|| text("shortName"))
        .or(fallback_name)
        .unwrap_or(symbol);
    let currency = text("currency").unwrap_or("");
    let exchange = text("fullExchangeName").or_else(|| text("exchangeName"));

    let mut out = format!("{name} ({symbol}");
    if let Some(ex) = exchange {
        out.push_str(&format!(", {ex}"));
    }
    out.push_str(&format!("): {} {currency}", price(last, last)));
    let prev = meta
        .get("previousClose")
        .and_then(Value::as_f64)
        .or_else(|| meta.get("chartPreviousClose").and_then(Value::as_f64))
        .filter(|p| *p != 0.0);
    if let Some(prev) = prev {
        let change = last - prev;
        let pct = change / prev * 100.0;
        let dir = if change > 0.0 {
            "up"
        } else if change < 0.0 {
            "down"
        } else {
            "unchanged"
        };
        if change == 0.0 {
            out.push_str(&format!(
                ", unchanged from previous close {}",
                price(prev, last)
            ));
        } else {
            out.push_str(&format!(
                ", {dir} {} ({pct:+.2}%) from previous close {}",
                price(change.abs(), last),
                price(prev, last)
            ));
        }
    }
    if let Some(state) = text("marketState") {
        out.push_str(&format!(". Market state: {state}"));
    }
    out.push('.');
    Ok(out)
}

async fn yahoo_json(ctx: &ToolContext, url: &str, what: &str) -> Result<(u16, Value), AgentError> {
    let resp = ctx
        .http
        .get(url)
        .header(reqwest::header::USER_AGENT, USER_AGENT)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| http_error(what, e))?;
    let status = resp.status().as_u16();
    // Yahoo answers unknown symbols with a 404 and a JSON error body; keep the body if parseable.
    let body = resp.json::<Value>().await.unwrap_or(Value::Null);
    Ok((status, body))
}

async fn search_symbol(ctx: &ToolContext, query: &str) -> Result<Option<SearchHit>, AgentError> {
    let url = format!(
        "{SEARCH_URL}?q={}&quotesCount=3&newsCount=0&listsCount=0",
        urlencoding::encode(query)
    );
    let (status, body) = yahoo_json(ctx, &url, "stock search").await?;
    if status == 429 {
        return Err(AgentError::tool(
            "stock search is rate limiting requests (HTTP 429)",
        ));
    }
    if status >= 500 {
        return Err(AgentError::tool(format!(
            "stock search unavailable (HTTP {status})"
        )));
    }
    Ok(parse_search(&body))
}

async fn chart(ctx: &ToolContext, symbol: &str) -> Result<(u16, Value), AgentError> {
    let url = format!(
        "{CHART_URL}/{}?range=1d&interval=1d",
        urlencoding::encode(symbol)
    );
    yahoo_json(ctx, &url, "quote lookup").await
}

fn check_status(status: u16) -> Result<(), AgentError> {
    if status == 429 {
        Err(AgentError::tool(
            "quote service is rate limiting requests (HTTP 429)",
        ))
    } else if status >= 500 {
        Err(AgentError::tool(format!(
            "quote service unavailable (HTTP {status})"
        )))
    } else {
        Ok(())
    }
}

async fn yahoo_quote(input: &str, ctx: &ToolContext) -> Result<String, AgentError> {
    if looks_like_symbol(input) {
        let (status, body) = chart(ctx, input.trim().trim_start_matches('$')).await?;
        check_status(status)?;
        if let Ok(text) = format_quote(&body, None) {
            return Ok(text);
        }
        // Looked like a ticker but isn't one: fall through to a name search.
    }
    let hit = search_symbol(ctx, &clean_company_query(input))
        .await?
        .ok_or_else(|| {
            AgentError::tool(format!(
                "could not find a stock, fund or index matching \"{input}\""
            ))
        })?;
    let (status, body) = chart(ctx, &hit.symbol).await?;
    check_status(status)?;
    format_quote(&body, hit.name.as_deref())
}

/// Whether the input clearly names an exchange (e.g. "Toyota Tokyo", "7203.T"), so non-US
/// listings should not be filtered out of Finnhub search results.
fn names_exchange(input: &str) -> bool {
    const EXCHANGES: &[&str] = &[
        "tokyo",
        "london",
        "toronto",
        "hong kong",
        "frankfurt",
        "xetra",
        "paris",
        "shanghai",
        "shenzhen",
        "sydney",
        "asx",
        "lse",
        "tsx",
        "hkex",
        "nse",
        "bse",
        "mexico",
    ];
    let l = input.to_ascii_lowercase();
    input.contains('.') || EXCHANGES.iter().any(|e| l.contains(e))
}

/// Pick the best symbol from a Finnhub `/search` response: common stocks first, US listings
/// (no `.` suffix) first unless `allow_foreign` is set.
pub(crate) fn parse_finnhub_search(body: &Value, allow_foreign: bool) -> Option<SearchHit> {
    let results = body.get("result")?.as_array()?;
    let best = results
        .iter()
        .filter_map(|r| {
            let sym = r
                .get("symbol")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())?;
            Some((r, sym))
        })
        .min_by_key(|(r, sym)| {
            let ty = if r.get("type").and_then(Value::as_str) == Some("Common Stock") {
                0
            } else {
                1
            };
            let foreign = if sym.contains('.') && !allow_foreign {
                1
            } else {
                0
            };
            (foreign, ty)
        })?;
    let name = best
        .0
        .get("description")
        .and_then(Value::as_str)
        .filter(|d| !d.is_empty())
        .map(str::to_owned);
    Some(SearchHit {
        symbol: best.1.to_owned(),
        name,
    })
}

/// Render a Finnhub `/quote` response. All zeros means Finnhub does not know the symbol.
pub(crate) fn format_finnhub_quote(
    body: &Value,
    symbol: &str,
    name: Option<&str>,
) -> Result<String, AgentError> {
    let num = |k: &str| body.get(k).and_then(Value::as_f64);
    let last = num("c").filter(|c| *c != 0.0).ok_or_else(|| {
        AgentError::tool(format!("no quote data for \"{symbol}\" (unknown symbol)"))
    })?;
    let label = match name {
        Some(n) => format!("{n} ({symbol})"),
        None => symbol.to_owned(),
    };
    let mut out = format!("{label}: {}", price(last, last));
    if let Some(prev) = num("pc").filter(|p| *p != 0.0) {
        let change = num("d").unwrap_or(last - prev);
        let pct = num("dp").unwrap_or(change / prev * 100.0);
        if change == 0.0 {
            out.push_str(&format!(
                ", unchanged from previous close {}",
                price(prev, last)
            ));
        } else {
            let dir = if change > 0.0 { "up" } else { "down" };
            out.push_str(&format!(
                ", {dir} {} ({pct:+.2}%) from previous close {}",
                price(change.abs(), last),
                price(prev, last)
            ));
        }
    }
    out.push('.');
    Ok(out)
}

async fn finnhub_json(
    ctx: &ToolContext,
    key: &str,
    url: &str,
    what: &str,
) -> Result<Value, AgentError> {
    let resp = ctx
        .http
        .get(url)
        .header("X-Finnhub-Token", key)
        .header(reqwest::header::ACCEPT, "application/json")
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| http_error(what, e))?;
    let status = resp.status().as_u16();
    if status == 429 {
        return Err(AgentError::tool("Finnhub rate limit reached (HTTP 429)"));
    }
    if status == 401 || status == 403 {
        return Err(AgentError::tool(format!(
            "Finnhub rejected the API key (HTTP {status})"
        )));
    }
    if status >= 400 {
        return Err(AgentError::tool(format!("Finnhub error (HTTP {status})")));
    }
    resp.json::<Value>().await.map_err(|e| http_error(what, e))
}

async fn finnhub_quote_symbol(
    ctx: &ToolContext,
    key: &str,
    symbol: &str,
    name: Option<&str>,
) -> Result<String, AgentError> {
    let url = format!("{FINNHUB_QUOTE_URL}?symbol={}", urlencoding::encode(symbol));
    let body = finnhub_json(ctx, key, &url, "quote lookup").await?;
    format_finnhub_quote(&body, symbol, name)
}

async fn finnhub_quote(input: &str, key: &str, ctx: &ToolContext) -> Result<String, AgentError> {
    if looks_like_symbol(input) {
        let sym = input.trim().trim_start_matches('$');
        if let Ok(text) = finnhub_quote_symbol(ctx, key, sym, None).await {
            return Ok(text);
        }
        // Not a known ticker: fall through to a name search.
    }
    let url = format!(
        "{FINNHUB_SEARCH_URL}?q={}",
        urlencoding::encode(&clean_company_query(input))
    );
    let body = finnhub_json(ctx, key, &url, "stock search").await?;
    let hit = parse_finnhub_search(&body, names_exchange(input))
        .ok_or_else(|| AgentError::tool(format!("could not find a stock matching \"{input}\"")))?;
    finnhub_quote_symbol(ctx, key, &hit.symbol, hit.name.as_deref()).await
}

const UNAVAILABLE: &str = "The stock quote service is unavailable right now. Tell the user they \
    can add a free Finnhub API key with `emily keys set finnhub` for reliable quotes, and use \
    web_search instead if it is available.";

async fn quote(input: &str, ctx: &ToolContext) -> Result<String, AgentError> {
    // Resolved per call so a key added at runtime takes effect immediately.
    let mut finnhub_err = None;
    if let Ok(key) = emily_core::secrets::resolve("finnhub", None) {
        match finnhub_quote(input, &key, ctx).await {
            Ok(text) => return Ok(text),
            Err(e) => finnhub_err = Some(e),
        }
    }
    match yahoo_quote(input, ctx).await {
        Ok(text) => Ok(text),
        Err(e) => {
            let msg = e.to_string();
            let unavailable = msg.contains("unavailable")
                || msg.contains("rate limit")
                || msg.contains("429")
                || msg.contains("failed");
            // A clean "not found" from the primary source is a real answer, not an outage.
            if !unavailable {
                if let Some(f) = finnhub_err {
                    return Err(f);
                }
                return Err(e);
            }
            Err(AgentError::tool(format!("{UNAVAILABLE} (details: {msg})")))
        }
    }
}

#[async_trait]
impl Tool for StockQuote {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "stock_quote".into(),
            description: "Latest price, change and percent change for a stock, ETF, index or \
                          cryptocurrency. Accepts a ticker (NVDA) or a company name (Nvidia, \
                          Apple). Passing the ticker is best when you know it (you know common \
                          tickers, which helps when a spoken company name was misheard); \
                          otherwise pass the name as heard. Use for any price or market question."
                .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "symbol_or_company": {
                        "type": "string",
                        "description": "Ticker like \"NVDA\" (preferred when known) or a company name like \"Nvidia\"."
                    }
                },
                "required": ["symbol_or_company"],
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Looking up the price.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let q = str_field(&input, "symbol_or_company")?.to_owned();
        or_cancelled(&ctx.cancel, quote(&q, ctx)).await?
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEARCH: &str = r#"{"explains":[],"count":3,"quotes":[
        {"exchange":"NMS","shortname":"NVIDIA Corporation","quoteType":"EQUITY","symbol":"NVDA",
         "index":"quotes","score":2000000,"typeDisp":"Equity","longname":"NVIDIA Corporation",
         "exchDisp":"NASDAQ","sector":"Technology","isYahooFinance":true},
        {"exchange":"MEX","shortname":"NVIDIA CORP","quoteType":"EQUITY","symbol":"NVDA.MX"}],
        "news":[]}"#;

    const CHART: &str = r#"{"chart":{"result":[{"meta":{"currency":"USD","symbol":"NVDA",
        "exchangeName":"NMS","fullExchangeName":"NasdaqGS","instrumentType":"EQUITY",
        "regularMarketPrice":182.45,"chartPreviousClose":180.14,"previousClose":180.14,
        "longName":"NVIDIA Corporation","shortName":"NVIDIA Corporation","marketState":"REGULAR"},
        "timestamp":[1764000000],"indicators":{"quote":[{"close":[182.45]}]}}],"error":null}}"#;

    const CHART_ERR: &str = r#"{"chart":{"result":null,"error":{"code":"Not Found",
        "description":"No data found, symbol may be delisted"}}}"#;

    #[test]
    fn symbol_vs_name() {
        for sym in [
            "NVDA", "AAPL", "BRK-B", "BRK.B", "^GSPC", "BTC-USD", "EURUSD=X", "7203.T", "$TSLA",
            "0700.HK",
        ] {
            assert!(looks_like_symbol(sym), "{sym} should be a symbol");
        }
        for name in [
            "nvidia",
            "Nvidia",
            "apple",
            "and video stock",
            "Tesla Motors",
            "nvidia corporation",
            "",
            "$",
            "TOOLONGSYMBOLXX",
            "tsla",
        ] {
            assert!(!looks_like_symbol(name), "{name:?} should be a name");
        }
    }

    #[test]
    fn company_query_cleanup() {
        assert_eq!(clean_company_query("Nvidia stock price"), "Nvidia");
        assert_eq!(clean_company_query("the price of Apple"), "Apple");
        assert_eq!(clean_company_query("and video stock"), "and video");
        assert_eq!(clean_company_query("stock"), "stock");
    }

    #[test]
    fn search_prefers_equities() {
        let hit = parse_search(&serde_json::from_str(SEARCH).unwrap()).unwrap();
        assert_eq!(hit.symbol, "NVDA");
        assert_eq!(hit.name.as_deref(), Some("NVIDIA Corporation"));
        let mixed = json!({"quotes": [
            {"symbol": "XYZF", "quoteType": "MUTUALFUND"},
            {"symbol": "XYZ", "quoteType": "ETF"}]});
        assert_eq!(parse_search(&mixed).unwrap().symbol, "XYZ");
        assert!(parse_search(&json!({"quotes": []})).is_none());
        assert!(parse_search(&json!({})).is_none());
    }

    #[test]
    fn quote_text() {
        let text = format_quote(&serde_json::from_str(CHART).unwrap(), None).unwrap();
        assert_eq!(
            text,
            "NVIDIA Corporation (NVDA, NasdaqGS): 182.45 USD, up 2.31 (+1.28%) from previous close 180.14. Market state: REGULAR."
        );
    }

    #[test]
    fn quote_down_without_market_state() {
        let body = json!({"chart": {"result": [{"meta": {
            "symbol": "F", "currency": "USD", "exchangeName": "NYQ",
            "regularMarketPrice": 9.5, "chartPreviousClose": 10.0}}], "error": null}});
        let text = format_quote(&body, Some("Ford Motor Company")).unwrap();
        assert_eq!(
            text,
            "Ford Motor Company (F, NYQ): 9.50 USD, down 0.50 (-5.00%) from previous close 10.00."
        );
    }

    #[test]
    fn quote_errors() {
        let err = format_quote(&serde_json::from_str(CHART_ERR).unwrap(), None).unwrap_err();
        assert!(err.to_string().contains("symbol may be delisted"));
        assert!(
            format_quote(
                &json!({"chart": {"result": [{"meta": {"symbol": "X"}}]}}),
                None
            )
            .is_err()
        );
        assert!(format_quote(&json!({}), None).is_err());
    }

    const FH_QUOTE: &str = r#"{"c":182.45,"d":2.31,"dp":1.2823,"h":183.9,"l":180.5,"o":181.0,"pc":180.14,"t":1764000000}"#;
    const FH_ZERO: &str = r#"{"c":0,"d":null,"dp":null,"h":0,"l":0,"o":0,"pc":0,"t":0}"#;
    const FH_SEARCH: &str = r#"{"count":4,"result":[
        {"description":"NVIDIA CORP","displaySymbol":"NVDA.MX","symbol":"NVDA.MX","type":"Common Stock"},
        {"description":"NVIDIA CORP-CDR","displaySymbol":"NVDA.NE","symbol":"NVDA.NE","type":"Common Stock"},
        {"description":"NVIDIA CORP WARRANT","displaySymbol":"NVDAW","symbol":"NVDAW","type":"Equity WRT"},
        {"description":"NVIDIA CORP","displaySymbol":"NVDA","symbol":"NVDA","type":"Common Stock"}]}"#;

    #[test]
    fn finnhub_quote_text() {
        let body: Value = serde_json::from_str(FH_QUOTE).unwrap();
        assert_eq!(
            format_finnhub_quote(&body, "NVDA", Some("NVIDIA CORP")).unwrap(),
            "NVIDIA CORP (NVDA): 182.45, up 2.31 (+1.28%) from previous close 180.14."
        );
        assert_eq!(
            format_finnhub_quote(&body, "NVDA", None).unwrap(),
            "NVDA: 182.45, up 2.31 (+1.28%) from previous close 180.14."
        );
    }

    #[test]
    fn finnhub_unknown_symbol() {
        let body: Value = serde_json::from_str(FH_ZERO).unwrap();
        assert!(format_finnhub_quote(&body, "ZZZZ", None).is_err());
        assert!(format_finnhub_quote(&json!({}), "ZZZZ", None).is_err());
    }

    #[test]
    fn finnhub_search_ranking() {
        let body: Value = serde_json::from_str(FH_SEARCH).unwrap();
        let hit = parse_finnhub_search(&body, false).unwrap();
        assert_eq!(hit.symbol, "NVDA");
        assert_eq!(hit.name.as_deref(), Some("NVIDIA CORP"));
        // With an exchange named, the first common stock wins.
        assert_eq!(parse_finnhub_search(&body, true).unwrap().symbol, "NVDA.MX");
        assert!(parse_finnhub_search(&json!({"count":0,"result":[]}), false).is_none());
        assert!(names_exchange("Toyota Tokyo"));
        assert!(!names_exchange("Nvidia"));
    }
}
