//! `weather`: current conditions and a short forecast from Open-Meteo (no API key).

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant};

use async_trait::async_trait;
use chrono::NaiveDate;
use emily_llm::ToolSpec;
use serde_json::{Value, json};

use super::{Tool, ToolContext, http_error, opt_str_field, or_cancelled};
use crate::error::AgentError;

const GEOCODE_URL: &str = "https://geocoding-api.open-meteo.com/v1/search";
const FORECAST_URL: &str = "https://api.open-meteo.com/v1/forecast";
const DEFAULT_DAYS: u64 = 3;
/// How long a geocoded place is remembered; cities do not move.
const GEOCODE_TTL: Duration = Duration::from_secs(24 * 60 * 60);

/// Weather lookup tool.
pub struct Weather;

/// A geocoded place.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct Place {
    pub name: String,
    pub region: Option<String>,
    pub country: Option<String>,
    pub latitude: f64,
    pub longitude: f64,
}

impl Place {
    fn label(&self) -> String {
        let mut parts = vec![self.name.as_str()];
        if let Some(r) = self.region.as_deref().filter(|r| *r != self.name) {
            parts.push(r);
        }
        if let Some(c) = self.country.as_deref() {
            parts.push(c);
        }
        parts.join(", ")
    }
}

/// In-process geocoding cache keyed by the lowercased location name.
#[derive(Default)]
pub(crate) struct GeoCache {
    entries: HashMap<String, (Instant, Place)>,
}

impl GeoCache {
    fn key(name: &str) -> String {
        name.trim().to_lowercase()
    }

    /// A cached place that is younger than the TTL as of `now`.
    pub(crate) fn get(&mut self, name: &str, now: Instant) -> Option<Place> {
        let key = Self::key(name);
        match self.entries.get(&key) {
            Some((at, place)) if now.saturating_duration_since(*at) < GEOCODE_TTL => {
                Some(place.clone())
            }
            Some(_) => {
                self.entries.remove(&key);
                None
            }
            None => None,
        }
    }

    pub(crate) fn put(&mut self, name: &str, place: Place, now: Instant) {
        self.entries.insert(Self::key(name), (now, place));
    }
}

static GEOCODE_CACHE: LazyLock<Mutex<GeoCache>> = LazyLock::new(Mutex::default);

fn cached_place(name: &str) -> Option<Place> {
    GEOCODE_CACHE.lock().ok()?.get(name, Instant::now())
}

fn remember_place(name: &str, place: &Place) {
    if let Ok(mut cache) = GEOCODE_CACHE.lock() {
        cache.put(name, place.clone(), Instant::now());
    }
}

/// Human description of a WMO weather interpretation code.
pub(crate) fn wmo_description(code: i64) -> &'static str {
    match code {
        0 => "clear sky",
        1 => "mainly clear",
        2 => "partly cloudy",
        3 => "overcast",
        45 => "fog",
        48 => "freezing fog",
        51 => "light drizzle",
        53 => "drizzle",
        55 => "heavy drizzle",
        56 | 57 => "freezing drizzle",
        61 => "light rain",
        63 => "rain",
        65 => "heavy rain",
        66 | 67 => "freezing rain",
        71 => "light snow",
        73 => "snow",
        75 => "heavy snow",
        77 => "snow grains",
        80 => "light rain showers",
        81 => "rain showers",
        82 => "violent rain showers",
        85 => "light snow showers",
        86 => "heavy snow showers",
        95 => "thunderstorm",
        96 | 99 => "thunderstorm with hail",
        _ => "unknown conditions",
    }
}

/// First geocoding hit, if any.
pub(crate) fn parse_geocode(body: &Value) -> Option<Place> {
    let hit = body.get("results")?.as_array()?.first()?;
    Some(Place {
        name: hit.get("name")?.as_str()?.to_owned(),
        region: hit.get("admin1").and_then(Value::as_str).map(str::to_owned),
        country: hit
            .get("country")
            .and_then(Value::as_str)
            .map(str::to_owned),
        latitude: hit.get("latitude")?.as_f64()?,
        longitude: hit.get("longitude")?.as_f64()?,
    })
}

fn num(v: Option<&Value>) -> Option<f64> {
    v.and_then(Value::as_f64)
}

fn degrees(v: f64) -> String {
    format!("{}°C", v.round() as i64)
}

fn day_label(index: usize, date: &str) -> String {
    match index {
        0 => "Today".into(),
        1 => "Tomorrow".into(),
        _ => NaiveDate::parse_from_str(date, "%Y-%m-%d")
            .map(|d| d.format("%A").to_string())
            .unwrap_or_else(|_| date.to_owned()),
    }
}

/// Render an Open-Meteo forecast response as compact text.
pub(crate) fn format_forecast(
    place: &Place,
    body: &Value,
    days: usize,
) -> Result<String, AgentError> {
    let mut out = format!("Weather for {}:", place.label());
    if let Some(cur) = body.get("current") {
        let temp = num(cur.get("temperature_2m"));
        if let Some(t) = temp {
            out.push_str(&format!(" now {}", degrees(t)));
            if let Some(f) = num(cur.get("apparent_temperature")) {
                out.push_str(&format!(" (feels like {})", degrees(f)));
            }
        }
        if let Some(code) = cur.get("weather_code").and_then(Value::as_i64) {
            out.push_str(&format!(", {}", wmo_description(code)));
        }
        if let Some(w) = num(cur.get("wind_speed_10m")) {
            out.push_str(&format!(", wind {} km/h", w.round() as i64));
        }
        if let Some(h) = num(cur.get("relative_humidity_2m")) {
            out.push_str(&format!(", humidity {}%", h.round() as i64));
        }
        out.push('.');
    }
    let daily = body
        .get("daily")
        .ok_or_else(|| AgentError::tool("weather service returned no forecast data"))?;
    let series = |key: &str| daily.get(key).and_then(Value::as_array);
    let dates = series("time").ok_or_else(|| AgentError::tool("forecast has no dates"))?;
    for (i, date) in dates.iter().take(days).enumerate() {
        let date = date.as_str().unwrap_or_default();
        let at = |key: &str| series(key).and_then(|a| a.get(i));
        let mut line = format!("\n{}:", day_label(i, date));
        if let Some(code) = at("weather_code").and_then(Value::as_i64) {
            line.push_str(&format!(" {},", wmo_description(code)));
        }
        match (num(at("temperature_2m_max")), num(at("temperature_2m_min"))) {
            (Some(hi), Some(lo)) => {
                line.push_str(&format!(" high {}, low {}", degrees(hi), degrees(lo)))
            }
            (Some(hi), None) => line.push_str(&format!(" high {}", degrees(hi))),
            (None, Some(lo)) => line.push_str(&format!(" low {}", degrees(lo))),
            (None, None) => {}
        }
        if let Some(p) = num(at("precipitation_probability_max")) {
            line.push_str(&format!(", {}% chance of precipitation", p.round() as i64));
        }
        out.push_str(&line);
    }
    Ok(out)
}

fn forecast_url(place: &Place, days: u64) -> String {
    format!(
        "{FORECAST_URL}?latitude={}&longitude={}\
         &current=temperature_2m,apparent_temperature,relative_humidity_2m,weather_code,wind_speed_10m\
         &daily=weather_code,temperature_2m_max,temperature_2m_min,precipitation_probability_max\
         &timezone=auto&forecast_days={days}",
        place.latitude, place.longitude
    )
}

async fn get_json(ctx: &ToolContext, url: &str, what: &str) -> Result<Value, AgentError> {
    let resp = ctx
        .http
        .get(url)
        .timeout(std::time::Duration::from_secs(10))
        .send()
        .await
        .map_err(|e| http_error(what, e))?;
    if !resp.status().is_success() {
        return Err(AgentError::tool(format!(
            "{what}: HTTP {}",
            resp.status().as_u16()
        )));
    }
    resp.json().await.map_err(|e| http_error(what, e))
}

#[async_trait]
impl Tool for Weather {
    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "weather".into(),
            description:
                "Current weather and daily forecast for a place: temperature, feels-like, \
                          conditions, wind, high/low and chance of rain. Use for any weather or \
                          temperature question. Omit `location` to use the user's home location."
                    .into(),
            input_schema: json!({
                "type": "object",
                "properties": {
                    "location": {
                        "type": "string",
                        "description": "City or place name, e.g. \"Hanoi\". Defaults to the user's home location."
                    },
                    "days": {
                        "type": "integer", "minimum": 1, "maximum": 7,
                        "description": "Forecast days including today (default 3)."
                    }
                },
                "additionalProperties": false
            }),
        }
    }

    fn spoken_hint(&self, _input: &Value) -> Option<String> {
        Some("Checking the weather.".into())
    }

    async fn call(&self, input: Value, ctx: &ToolContext) -> Result<String, AgentError> {
        let location = opt_str_field(&input, "location")
            .map(str::to_owned)
            .or_else(|| {
                let home = ctx.config.agent.home_location.trim();
                (!home.is_empty()).then(|| home.to_owned())
            })
            .ok_or_else(|| {
                AgentError::tool(
                    "no location given and no home location configured; ask the user where",
                )
            })?;
        let days = input
            .get("days")
            .and_then(Value::as_u64)
            .unwrap_or(DEFAULT_DAYS)
            .clamp(1, 7);

        let place = match cached_place(&location) {
            Some(place) => place,
            None => {
                let geo_url = format!(
                    "{GEOCODE_URL}?name={}&count=1&language=en&format=json",
                    urlencoding::encode(&location)
                );
                let geo =
                    or_cancelled(&ctx.cancel, get_json(ctx, &geo_url, "weather lookup")).await??;
                let place = parse_geocode(&geo).ok_or_else(|| {
                    AgentError::tool(format!("could not find a place called \"{location}\""))
                })?;
                remember_place(&location, &place);
                place
            }
        };
        let forecast = or_cancelled(
            &ctx.cancel,
            get_json(ctx, &forecast_url(&place, days), "weather forecast"),
        )
        .await??;
        format_forecast(&place, &forecast, days as usize)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GEOCODE: &str = r#"{"results":[{"id":1581130,"name":"Hanoi","latitude":21.0245,"longitude":105.84117,
        "elevation":10.0,"feature_code":"PPLC","country_code":"VN","timezone":"Asia/Bangkok",
        "population":1431270,"country":"Vietnam","admin1":"Hà Nội"}],"generationtime_ms":0.9}"#;

    const FORECAST: &str = r#"{"latitude":21.0,"longitude":105.875,"timezone":"Asia/Bangkok",
        "current_units":{"temperature_2m":"°C"},
        "current":{"time":"2026-11-26T14:00","interval":900,"temperature_2m":24.3,
            "apparent_temperature":26.1,"relative_humidity_2m":71,"weather_code":2,"wind_speed_10m":11.6},
        "daily":{"time":["2026-11-26","2026-11-27","2026-11-28","2026-11-29"],
            "weather_code":[2,61,63,3],
            "temperature_2m_max":[27.4,25.0,22.6,23.0],
            "temperature_2m_min":[20.9,19.2,18.0,17.5],
            "precipitation_probability_max":[10,65,80,30]}}"#;

    fn hanoi() -> Place {
        parse_geocode(&serde_json::from_str(GEOCODE).unwrap()).unwrap()
    }

    #[test]
    fn wmo_codes() {
        assert_eq!(wmo_description(0), "clear sky");
        assert_eq!(wmo_description(2), "partly cloudy");
        assert_eq!(wmo_description(45), "fog");
        assert_eq!(wmo_description(63), "rain");
        assert_eq!(wmo_description(73), "snow");
        assert_eq!(wmo_description(81), "rain showers");
        assert_eq!(wmo_description(95), "thunderstorm");
        assert_eq!(wmo_description(99), "thunderstorm with hail");
        assert_eq!(wmo_description(1234), "unknown conditions");
    }

    #[test]
    fn geocode_parses_first_hit() {
        let p = hanoi();
        assert_eq!(p.name, "Hanoi");
        assert_eq!(p.label(), "Hanoi, Hà Nội, Vietnam");
        assert!((p.latitude - 21.0245).abs() < 1e-9);
        assert!(parse_geocode(&json!({"generationtime_ms": 0.5})).is_none());
        assert!(parse_geocode(&json!({"results": []})).is_none());
    }

    #[test]
    fn region_equal_to_name_is_not_repeated() {
        let p = Place {
            name: "Singapore".into(),
            region: Some("Singapore".into()),
            country: Some("Singapore".into()),
            latitude: 1.0,
            longitude: 103.0,
        };
        assert_eq!(p.label(), "Singapore, Singapore");
    }

    #[test]
    fn forecast_text() {
        let body: Value = serde_json::from_str(FORECAST).unwrap();
        let text = format_forecast(&hanoi(), &body, 3).unwrap();
        assert!(text.starts_with("Weather for Hanoi, Hà Nội, Vietnam: now 24°C (feels like 26°C), partly cloudy, wind 12 km/h, humidity 71%."));
        assert!(
            text.contains("Today: partly cloudy, high 27°C, low 21°C, 10% chance of precipitation")
        );
        assert!(text.contains("Tomorrow: light rain, high 25°C, low 19°C, 65% chance"));
        assert!(text.contains("Saturday: rain, high 23°C, low 18°C, 80% chance"));
        assert!(!text.contains("Sunday"));
    }

    #[test]
    fn forecast_one_day_and_missing_daily() {
        let body: Value = serde_json::from_str(FORECAST).unwrap();
        let one = format_forecast(&hanoi(), &body, 1).unwrap();
        assert!(!one.contains("Tomorrow"));
        assert!(format_forecast(&hanoi(), &json!({"current": {}}), 1).is_err());
    }

    #[test]
    fn urls_are_built_with_coordinates() {
        let url = forecast_url(&hanoi(), 5);
        assert!(url.contains("latitude=21.0245&longitude=105.84117"));
        assert!(url.ends_with("forecast_days=5"));
    }

    #[test]
    fn geocode_cache_hits_expire_and_ignore_case() {
        let mut cache = GeoCache::default();
        let t0 = Instant::now();
        assert!(cache.get("Hanoi", t0).is_none());
        cache.put("  Hanoi ", hanoi(), t0);
        assert_eq!(cache.get("hANOI", t0).unwrap().name, "Hanoi");
        let almost = t0 + GEOCODE_TTL - Duration::from_secs(1);
        assert!(cache.get("hanoi", almost).is_some());
        let expired = t0 + GEOCODE_TTL;
        assert!(cache.get("hanoi", expired).is_none());
        assert!(
            cache.get("hanoi", t0).is_none(),
            "expired entries are dropped"
        );
    }

    #[test]
    fn shared_cache_round_trip() {
        let name = "Test City For Cache";
        assert!(cached_place(name).is_none());
        remember_place(name, &hanoi());
        assert_eq!(cached_place("test city for cache"), Some(hanoi()));
    }
}
