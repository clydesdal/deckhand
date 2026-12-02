//! Live strip segments: a clock, the date and the weather, redrawn as they
//! change. The weather comes from Open-Meteo (free, no key), for the place
//! given under `[weather]` in config.toml, every 15 minutes.

use std::{
    sync::{
        Mutex,
        atomic::{AtomicU32, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, anyhow};
use chrono::Local;
use serde::Deserialize;

use crate::{QUIT, log};

/// `[weather]`: where, by name (`place = "Leeds, GB"`) or by
/// `latitude`/`longitude`, and whether in Celsius (Fahrenheit otherwise).
#[derive(Deserialize, Default, Clone, Debug, PartialEq)]
pub struct WeatherConfig {
    pub place: Option<String>,
    pub latitude: Option<f64>,
    pub longitude: Option<f64>,
    #[serde(default)]
    pub celsius: bool,
}

impl WeatherConfig {
    fn is_set(&self) -> bool {
        self.place.as_deref().is_some_and(|p| !p.trim().is_empty())
            || (self.latitude.is_some() && self.longitude.is_some())
    }
}

/// The weather now: temperature in the configured unit, WMO weather code,
/// and whether it is daytime there.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Weather {
    pub temp: f64,
    pub code: u8,
    pub day: bool,
}

static WEATHER: Mutex<Option<Weather>> = Mutex::new(None);
/// Bumped each time the weather changes, so the decks know to redraw.
static GENERATION: AtomicU32 = AtomicU32::new(0);

const REFRESH: Duration = Duration::from_secs(15 * 60);
const RETRY: Duration = Duration::from_secs(5 * 60);

/// What a live segment shows: a big line, a small line under it, and its
/// background colour. `show` is "clock", "date" or "weather"; `format`
/// (strftime) replaces the big line of the clock or the date.
pub fn face(show: &str, format: Option<&str>, color: &str) -> Option<(String, String, String)> {
    let now = Local::now();
    Some(match show {
        "clock" => (now.format(format.unwrap_or("%-I:%M")).to_string(), now.format("%p").to_string(), color.into()),
        "date" => (now.format(format.unwrap_or("%-d")).to_string(), now.format("%a %b").to_string(), color.into()),
        "weather" => match *WEATHER.lock().unwrap() {
            Some(w) => (format!("{:.0}°", w.temp), describe(w.code).into(), weather_color(w).into()),
            None => ("--°".into(), "Weather".into(), color.into()),
        },
        _ => return None,
    })
}

/// Changes whenever a live segment would look different: each minute, and
/// each time the weather comes in.
pub fn stamp() -> String {
    format!("{}/{}", Local::now().format("%Y%m%d%H%M"), GENERATION.load(Ordering::Relaxed))
}

/// The WMO weather code in a word or two.
pub fn describe(code: u8) -> &'static str {
    match code {
        0 => "Clear",
        1 => "Mostly clear",
        2 => "Partly cloudy",
        3 => "Cloudy",
        45 | 48 => "Fog",
        51..=57 => "Drizzle",
        61..=67 => "Rain",
        71..=77 => "Snow",
        80..=82 => "Showers",
        85 | 86 => "Snow showers",
        95..=99 => "Storm",
        _ => "—",
    }
}

fn weather_color(w: Weather) -> &'static str {
    match w.code {
        0 | 1 if w.day => "#e67e22",
        0 | 1 => "#2c3e70",
        2 | 3 | 45 | 48 => "#7f8c8d",
        51..=67 | 80..=82 => "#2471a3",
        71..=77 | 85 | 86 => "#5d8aa8",
        95..=99 => "#6c3483",
        _ => "#34495e",
    }
}

/// Runs until QUIT: fetches the weather for the configured place now and
/// every 15 minutes, and again straight away when `[weather]` changes.
pub fn weather_worker(load: impl Fn() -> Option<WeatherConfig>) {
    let agent: ureq::Agent = ureq::Agent::config_builder().timeout_global(Some(Duration::from_secs(20))).build().into();
    let mut coords: Option<(WeatherConfig, f64, f64)> = None;
    while !QUIT.load(Ordering::Relaxed) {
        let cfg = load().unwrap_or_default();
        let wait = if !cfg.is_set() {
            *WEATHER.lock().unwrap() = None;
            Duration::from_secs(60)
        } else {
            let result = (|| -> Result<Weather> {
                let (lat, lon) = match &coords {
                    Some((c, lat, lon)) if *c == cfg => (*lat, *lon),
                    _ => {
                        let (lat, lon) = locate(&agent, &cfg)?;
                        coords = Some((cfg.clone(), lat, lon));
                        (lat, lon)
                    }
                };
                fetch(&agent, lat, lon, cfg.celsius)
            })();
            match result {
                Ok(w) => {
                    *WEATHER.lock().unwrap() = Some(w);
                    GENERATION.fetch_add(1, Ordering::Relaxed);
                    REFRESH
                }
                Err(e) => {
                    log(format!("weather: {e:#}"));
                    RETRY
                }
            }
        };
        // Sleep, but wake for quitting or a change to [weather].
        let start = Instant::now();
        let mut checked = Instant::now();
        while start.elapsed() < wait {
            if QUIT.load(Ordering::Relaxed) {
                return;
            }
            if checked.elapsed() >= Duration::from_secs(10) {
                checked = Instant::now();
                if load().unwrap_or_default() != cfg {
                    break;
                }
            }
            thread::sleep(Duration::from_millis(500));
        }
    }
}

fn get(agent: &ureq::Agent, url: &str, query: &[(&str, String)]) -> Result<serde_json::Value> {
    let mut req = agent.get(url);
    for (k, v) in query {
        req = req.query(*k, v);
    }
    let body = req.call()?.body_mut().read_to_string()?;
    Ok(serde_json::from_str(&body)?)
}

/// Latitude and longitude: as given, or looked up from the place name.
fn locate(agent: &ureq::Agent, cfg: &WeatherConfig) -> Result<(f64, f64)> {
    if let (Some(lat), Some(lon)) = (cfg.latitude, cfg.longitude) {
        return Ok((lat, lon));
    }
    let place = cfg.place.as_deref().unwrap_or_default();
    let (name, qualifier) = split_place(place);
    let found = get(
        agent,
        "https://geocoding-api.open-meteo.com/v1/search",
        &[("name", name.to_string()), ("count", "20".into()), ("format", "json".into())],
    )
    .context("looking up the place")?;
    let results = found["results"].as_array().cloned().unwrap_or_default();
    let hit = pick(&results, qualifier).ok_or_else(|| anyhow!("can't find the place {place:?}"))?;
    let (lat, lon) = (hit["latitude"].as_f64(), hit["longitude"].as_f64());
    let (Some(lat), Some(lon)) = (lat, lon) else { return Err(anyhow!("no position for {place:?}")) };
    log(format!(
        "weather: {place} is {}, {} ({lat:.2}, {lon:.2})",
        hit["name"].as_str().unwrap_or("?"),
        hit["admin1"].as_str().or(hit["country"].as_str()).unwrap_or("?")
    ));
    Ok((lat, lon))
}

/// "Portland, OR" → ("Portland", "OR"); the lookup takes the name alone.
fn split_place(place: &str) -> (&str, &str) {
    match place.split_once(',') {
        Some((n, q)) => (n.trim(), q.trim()),
        None => (place.trim(), ""),
    }
}

/// The first result whose state, region, country or country code matches
/// what came after the comma (US states by their two-letter code too).
fn pick<'a>(results: &'a [serde_json::Value], qualifier: &str) -> Option<&'a serde_json::Value> {
    if qualifier.is_empty() {
        return results.first();
    }
    let q = qualifier.to_lowercase();
    let state = us_state(&q);
    results.iter().find(|r| {
        ["admin1", "admin2", "country", "country_code"].iter().any(|f| {
            r[*f].as_str().is_some_and(|v| {
                let v = v.to_lowercase();
                v == q || state.is_some_and(|s| v == s)
            })
        })
    })
}

fn us_state(code: &str) -> Option<&'static str> {
    const STATES: &[(&str, &str)] = &[
        ("al", "alabama"), ("ak", "alaska"), ("az", "arizona"), ("ar", "arkansas"), ("ca", "california"),
        ("co", "colorado"), ("ct", "connecticut"), ("de", "delaware"), ("fl", "florida"), ("ga", "georgia"),
        ("hi", "hawaii"), ("id", "idaho"), ("il", "illinois"), ("in", "indiana"), ("ia", "iowa"),
        ("ks", "kansas"), ("ky", "kentucky"), ("la", "louisiana"), ("me", "maine"), ("md", "maryland"),
        ("ma", "massachusetts"), ("mi", "michigan"), ("mn", "minnesota"), ("ms", "mississippi"), ("mo", "missouri"),
        ("mt", "montana"), ("ne", "nebraska"), ("nv", "nevada"), ("nh", "new hampshire"), ("nj", "new jersey"),
        ("nm", "new mexico"), ("ny", "new york"), ("nc", "north carolina"), ("nd", "north dakota"), ("oh", "ohio"),
        ("ok", "oklahoma"), ("or", "oregon"), ("pa", "pennsylvania"), ("ri", "rhode island"), ("sc", "south carolina"),
        ("sd", "south dakota"), ("tn", "tennessee"), ("tx", "texas"), ("ut", "utah"), ("vt", "vermont"),
        ("va", "virginia"), ("wa", "washington"), ("wv", "west virginia"), ("wi", "wisconsin"), ("wy", "wyoming"),
        ("dc", "district of columbia"),
    ];
    STATES.iter().find(|(c, _)| *c == code).map(|(_, n)| *n)
}

fn fetch(agent: &ureq::Agent, lat: f64, lon: f64, celsius: bool) -> Result<Weather> {
    let v = get(
        agent,
        "https://api.open-meteo.com/v1/forecast",
        &[
            ("latitude", format!("{lat:.4}")),
            ("longitude", format!("{lon:.4}")),
            ("current", "temperature_2m,weather_code,is_day".into()),
            ("temperature_unit", if celsius { "celsius" } else { "fahrenheit" }.into()),
        ],
    )
    .context("fetching the weather")?;
    parse_current(&v)
}

fn parse_current(v: &serde_json::Value) -> Result<Weather> {
    let c = &v["current"];
    Ok(Weather {
        temp: c["temperature_2m"].as_f64().ok_or_else(|| anyhow!("no temperature in the reply"))?,
        code: c["weather_code"].as_u64().unwrap_or(255).min(255) as u8,
        day: c["is_day"].as_u64() != Some(0),
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn places_split_and_pick_the_right_one() {
        assert_eq!(split_place("Portland, OR"), ("Portland", "OR"));
        assert_eq!(split_place(" Leeds "), ("Leeds", ""));
        let r = vec![
            json!({"name": "Portland", "admin1": "Maine", "country_code": "US"}),
            json!({"name": "Portland", "admin1": "Oregon", "country_code": "US"}),
            json!({"name": "Portland", "admin1": "Victoria", "country_code": "AU"}),
        ];
        assert_eq!(pick(&r, "").unwrap()["admin1"], "Maine");
        assert_eq!(pick(&r, "OR").unwrap()["admin1"], "Oregon");
        assert_eq!(pick(&r, "au").unwrap()["admin1"], "Victoria");
        assert!(pick(&r, "Texas").is_none());
    }

    #[test]
    fn the_reply_reads() {
        let v = json!({"current": {"temperature_2m": 41.6, "weather_code": 61, "is_day": 0}});
        assert_eq!(parse_current(&v).unwrap(), Weather { temp: 41.6, code: 61, day: false });
        assert!(parse_current(&json!({})).is_err());
        assert_eq!(describe(61), "Rain");
    }

    #[test]
    fn faces_for_each_kind() {
        let (big, small, color) = face("clock", None, "#111111").unwrap();
        assert!(big.contains(':') && (small == "AM" || small == "PM") && color == "#111111");
        assert!(face("clock", Some("%H:%M"), "#111111").unwrap().0.len() == 5);
        assert!(!face("date", None, "#111111").unwrap().1.is_empty());
        assert!(face("weather", None, "#111111").is_some());
        assert!(face("nonsense", None, "#111111").is_none());
    }
}
