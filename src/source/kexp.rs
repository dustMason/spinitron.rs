//! KEXP's Seattle schedule and play log share a broadcast ID. The API ignores
//! show filters on plays, so always check that ID after querying by airtime.
use anyhow::{ensure, Context, Result};
use chrono::{DateTime, Duration, FixedOffset, NaiveDate, Utc};
use reqwest::Client;
use serde::{de::DeserializeOwned, Deserialize};
use std::collections::HashSet;

use crate::models::{Show, Track};

pub struct KexpClient {
    client: Client,
}

#[derive(Deserialize)]
struct Page<T> {
    results: Vec<T>,
    next: Option<String>,
}

#[derive(Deserialize)]
struct Broadcast {
    id: u64,
    program_name: String,
    program: u64,
    hosts: Vec<u64>,
    start_time: DateTime<FixedOffset>,
}

#[derive(Deserialize)]
struct Play {
    id: u64,
    show: u64,
    airdate: DateTime<FixedOffset>,
    play_type: String,
    artist: Option<String>,
    song: Option<String>,
    album: Option<String>,
    labels: Option<Vec<String>>,
}

impl KexpClient {
    pub fn new() -> Self {
        Self {
            client: Client::new(),
        }
    }

    async fn range<T: DeserializeOwned>(
        &self,
        endpoint: &str,
        field: &str,
        start: DateTime<Utc>,
        end: DateTime<Utc>,
    ) -> Result<Vec<T>> {
        const LIMIT: usize = 100;
        let url = format!("https://api.kexp.org/v2/{endpoint}/");
        let mut records = Vec::new();
        loop {
            let request = self
                .client
                .get(&url)
                .timeout(std::time::Duration::from_secs(30))
                .query(&[
                    ("playlist_location", "3"), // Seattle, including the shared feed
                    ("ordering", field),
                    (&format!("{field}_after"), &start.to_rfc3339()),
                    (&format!("{field}_before"), &end.to_rfc3339()),
                    ("limit", &LIMIT.to_string()),
                    ("offset", &records.len().to_string()),
                ]);
            let page: Page<T> = request
                .send()
                .await?
                .error_for_status()?
                .json()
                .await
                .with_context(|| format!("Invalid KEXP {endpoint} response"))?;
            // KEXP returns a next link even beyond the end of a bounded play log.
            let last = page.results.len() < LIMIT || page.next.is_none();
            records.extend(page.results);
            if last {
                return Ok(records);
            }
            ensure!(
                records.len() < 5000,
                "KEXP {endpoint} exceeded the pagination limit"
            );
        }
    }

    pub async fn shows(&self, date: NaiveDate) -> Result<Vec<Show>> {
        // Cover the whole Pacific day and the following morning. KEXP supplies
        // local offsets for each start, including across DST transitions.
        let start = date.and_hms_opt(0, 0, 0).unwrap().and_utc();
        let schedule = self
            .range("shows", "start_time", start, start + Duration::days(2))
            .await?;
        broadcasts(schedule, date)
    }

    pub async fn tracks(&self, show: &Show) -> Result<Vec<Track>> {
        // Include boundary plays even when a DJ logs a song just before sign-on.
        let start = DateTime::parse_from_rfc3339(&show.start_time)?.to_utc();
        let end = DateTime::parse_from_rfc3339(&show.end_time)?.to_utc();
        let padding = Duration::minutes(5);
        let plays = self
            .range("plays", "airdate", start - padding, end + padding)
            .await?;
        tracks(plays, show)
    }
}

fn broadcasts(mut schedule: Vec<Broadcast>, date: NaiveDate) -> Result<Vec<Show>> {
    schedule.sort_by_key(|show| (show.start_time, show.id));
    let mut shows = Vec::new();
    // A DJ can split a single set across simultaneous show records. Use the
    // lowest ID as its stable key and the next distinct start as its end.
    let mut slots = schedule
        .chunk_by(|a, b| a.start_time == b.start_time)
        .peekable();
    while let Some(slot) = slots.next() {
        let current = &slot[0];
        if current.start_time.date_naive() != date {
            continue;
        }
        // Leave the on-air program for a later import.
        let Some(next) = slots.peek() else { break };
        ensure!(
            slot.iter()
                .all(|s| s.program == current.program && s.hosts == current.hosts),
            "Conflicting KEXP programs at {}",
            current.start_time
        );
        shows.push(Show {
            id: current.id,
            additional_ids: slot[1..].iter().map(|s| s.id).collect(),
            title: current.program_name.clone(),
            url: format!("https://api.kexp.org/v2/shows/{}/", current.id),
            start_time: current.start_time.to_rfc3339(),
            end_time: next[0].start_time.to_rfc3339(),
        });
    }
    Ok(shows)
}

fn tracks(mut plays: Vec<Play>, show: &Show) -> Result<Vec<Track>> {
    plays.sort_by_key(|p| (p.airdate, p.id));
    let mut seen = HashSet::new();
    let mut tracks = Vec::new();
    for play in plays {
        if play.play_type != "trackplay"
            || (play.show != show.id && !show.additional_ids.contains(&play.show))
        {
            continue;
        }
        ensure!(
            seen.insert(play.id),
            "Overlapping KEXP play pages at spin {}",
            play.id
        );
        let (Some(artist), Some(song)) = (play.artist, play.song) else {
            continue;
        };
        if artist.trim().is_empty() || song.trim().is_empty() {
            continue;
        }
        tracks.push(Track {
            artist,
            song,
            album: play.album.unwrap_or_default(),
            // KEXP's recording_id is a MusicBrainz UUID.
            isrc: None,
            label: play.labels.and_then(|labels| labels.into_iter().next()),
            time: Some(play.airdate.to_rfc3339()),
        });
    }
    Ok(tracks)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn broadcast(id: u64, time: &str) -> Broadcast {
        serde_json::from_value(json!({
            "id": id, "program": 1, "hosts": [89], "program_name": "Variety Mix", "start_time": time
        }))
        .unwrap()
    }

    #[test]
    fn multiple_logs_for_one_slot_form_one_ordered_broadcast() {
        let start = "2026-12-04T01:00:05-08:00";
        let schedule = vec![
            broadcast(68491, "2026-12-04T05:00:00-08:00"),
            broadcast(68490, start),
            broadcast(68488, start),
            broadcast(68489, start),
            broadcast(68487, "2026-12-03T22:03:49-08:00"),
        ];
        let shows = broadcasts(schedule, "2026-12-04".parse().unwrap()).unwrap();
        assert_eq!(shows.len(), 1);
        let show = &shows[0];
        assert_eq!(show.id, 68488);
        assert_eq!(show.additional_ids, [68489, 68490]);
        assert_eq!(show.end_time, "2026-12-04T05:00:00-08:00");
        let plays = serde_json::from_value(json!([
            {"id":5,"show":68491,"airdate":"2026-12-04T05:00:01-08:00","play_type":"trackplay","artist":"Other","song":"Adjacent"},
            {"id":4,"show":68488,"airdate":"2026-12-04T03:01:00-08:00","play_type":"trackplay","artist":"A","song":"Repeat"},
            {"id":2,"show":68490,"airdate":"2026-12-04T01:06:00-08:00","play_type":"airbreak"},
            {"id":3,"show":68489,"airdate":"2026-12-04T02:01:00-08:00","play_type":"trackplay","artist":"B","song":"Middle","album":"LP","labels":["Label"]},
            {"id":1,"show":68488,"airdate":"2026-12-04T01:02:00-08:00","play_type":"trackplay","artist":"A","song":"Repeat","recording_id":"not-an-isrc"}
        ])).unwrap();
        let songs = tracks(plays, show).unwrap();
        assert_eq!(
            songs.iter().map(|t| t.song.as_str()).collect::<Vec<_>>(),
            ["Repeat", "Middle", "Repeat"]
        );
        assert_eq!(songs[1].album, "LP");
        assert_eq!(songs[1].label.as_deref(), Some("Label"));
        assert_eq!(songs[0].isrc, None);
    }

    #[test]
    fn local_dates_and_elapsed_time_survive_midnight_and_dst() {
        let first = broadcast(1, "2026-10-31T23:30:00-07:00");
        let second = broadcast(2, "2026-11-01T01:00:00-07:00");
        let third = broadcast(3, "2026-11-01T01:00:00-08:00");
        let shows = broadcasts(vec![third, first, second], "2026-11-01".parse().unwrap()).unwrap();
        assert_eq!(shows.len(), 1);
        assert_eq!(shows[0].id, 2);
        assert_eq!(shows[0].end_time, "2026-11-01T01:00:00-08:00");
    }
}
