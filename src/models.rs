use chrono;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Show {
    pub id: u64,
    /// Additional source records carrying spins from the same broadcast.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub additional_ids: Vec<u64>,
    pub title: String,
    pub url: String,
    pub start_time: String,
    pub end_time: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Track {
    pub artist: String,
    pub song: String,
    pub album: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub isrc: Option<String>,
    pub label: Option<String>,
    pub time: Option<String>,
}

/// Standard 12-character ISRC (country, registrant, year and designation).
pub fn valid_isrc(code: &str) -> bool {
    let b = code.as_bytes();
    b.len() == 12
        && b[..2].iter().all(u8::is_ascii_alphabetic)
        && b[2..5].iter().all(u8::is_ascii_alphanumeric)
        && b[5..].iter().all(u8::is_ascii_digit)
}

impl Track {
    pub fn cache_key(&self) -> String {
        format!("{} - {}", self.artist, self.song)
    }
}

#[derive(Debug, Clone)]
pub struct ShowGroup {
    pub station: String,
    pub show_name: String,
    pub episodes: Vec<ShowEpisode>,
}

#[derive(Debug, Clone)]
pub struct ShowEpisode {
    pub show: Show,
    pub tracks: Vec<Track>,
}

impl ShowGroup {
    pub fn playlist_name(&self) -> String {
        format!("{} - {}", self.station, self.sanitized_title())
    }

    fn sanitized_title(&self) -> String {
        self.show_name
            .replace("(((∞)))", "Infinity")
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .chars()
            .filter(|c| c.is_ascii() || c.is_whitespace())
            .collect::<String>()
            .trim()
            .to_string()
    }

    pub fn all_tracks(&self) -> Vec<Track> {
        use std::collections::HashSet;

        let mut all_tracks = Vec::new();
        let mut seen_tracks = HashSet::new();

        for episode in &self.episodes {
            for track in &episode.tracks {
                // Create a unique key for deduplication (artist + song)
                let track_key = track.cache_key();

                if !seen_tracks.contains(&track_key) {
                    seen_tracks.insert(track_key);
                    all_tracks.push(track.clone());
                }
            }
        }

        all_tracks
    }

    fn latest_episode_id(&self) -> u64 {
        self.episodes
            .iter()
            .map(|episode| episode.show.id)
            .max()
            .unwrap_or_default()
    }

    pub fn description(&self) -> String {
        format!(
            "Generated from radio playlists. Station: {} Show: {} Episodes: {} Latest ID: {} Last updated: {}",
            self.station,
            self.sanitized_title(),
            self.episodes.len(),
            self.latest_episode_id(),
            chrono::Utc::now().format("%Y-%m-%d %H:%M UTC")
        )
    }
}
