use anyhow::{Context, Result};
use chrono::NaiveDate;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::fs;
use std::path::Path;

use crate::models::Show;
use crate::source::Source;

pub struct AppConfig {
    pub stations: HashMap<String, StationConfig>,
}

pub struct StationConfig {
    pub source: Source,
    pub ignore_patterns: Vec<Regex>,
}

#[derive(Debug, Deserialize, Serialize)]
struct StationConfigRaw {
    source: Option<String>,
    #[serde(default)]
    pub ignores: Vec<String>,
}

impl StationConfig {
    fn new(raw: &StationConfigRaw) -> Result<Self> {
        let source = Source::new(raw.source.as_deref().unwrap_or("spinitron"))?;
        let mut ignore_patterns = Vec::new();

        for pattern in &raw.ignores {
            match Regex::new(pattern) {
                Ok(regex) => ignore_patterns.push(regex),
                Err(e) => {
                    eprintln!("Warning: Invalid regex pattern '{}': {}", pattern, e);
                }
            }
        }

        Ok(StationConfig {
            source,
            ignore_patterns,
        })
    }

    pub async fn shows(&self, station: &str, date: NaiveDate) -> Result<Vec<Show>> {
        let mut shows = self.source.shows(station, date).await?;
        shows.retain(|show| {
            !self
                .ignore_patterns
                .iter()
                .any(|pattern| pattern.is_match(&show.title))
        });
        Ok(shows)
    }
}

impl AppConfig {
    pub fn load<P: AsRef<Path>>(path: P) -> Result<Self> {
        let content = fs::read_to_string(path)?;
        let raw_config: HashMap<String, HashMap<String, StationConfigRaw>> =
            toml::from_str(&content)?;

        let mut stations = HashMap::new();

        if let Some(stations_raw) = raw_config.get("stations") {
            for (station_name, station_raw) in stations_raw {
                let settings = StationConfig::new(station_raw)
                    .with_context(|| format!("Invalid station {station_name}"))?;
                stations.insert(station_name.clone(), settings);
            }
        }

        Ok(AppConfig { stations })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn config_defaults_to_spinitron_and_rejects_unknown_sources() {
        let config = AppConfig::load("config.toml").unwrap();
        assert!(matches!(
            config.stations["KALX"].source,
            Source::Spinitron(_)
        ));
        assert!(matches!(config.stations["KEXP"].source, Source::Kexp(_)));
        let bad = toml::from_str("source = 'typo'").unwrap();
        assert!(StationConfig::new(&bad).is_err());
    }
}
