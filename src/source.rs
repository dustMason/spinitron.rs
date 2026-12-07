//! Providers expose schedules separately from tracks so the archive can skip
//! finished and still-airing broadcasts before requesting their playlists.
use anyhow::{bail, Result};
use chrono::NaiveDate;

mod kexp;
mod spinitron;

use crate::models::{Show, Track};
use kexp::KexpClient;
use spinitron::SpinitronClient;

pub enum Source {
    Spinitron(SpinitronClient),
    Kexp(KexpClient),
}

impl Source {
    pub fn new(provider: &str) -> Result<Self> {
        match provider {
            "spinitron" => Ok(Self::Spinitron(SpinitronClient::new())),
            "kexp" => Ok(Self::Kexp(KexpClient::new())),
            _ => bail!("Unknown playlist source '{provider}'"),
        }
    }

    pub async fn shows(&self, station: &str, date: NaiveDate) -> Result<Vec<Show>> {
        match self {
            Self::Spinitron(client) => client.shows(station, date).await,
            Self::Kexp(client) => client.shows(date).await,
        }
    }

    pub async fn tracks(&self, show: &Show, fresh: bool) -> Result<Vec<Track>> {
        match self {
            Self::Spinitron(client) => client.tracks(&show.url, fresh).await,
            Self::Kexp(client) => client.tracks(show).await,
        }
    }
}
