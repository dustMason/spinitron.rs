use anyhow::{anyhow, Result};
use base64::{engine::general_purpose, Engine as _};
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::Path;

use crate::catalog::{ArchiveSpotify, CreationRejected, Entry, RemotePlaylist, ResolvedTracks};
use crate::models::{ShowGroup, Track};

const CACHE_DIR: &str = "spotify_cache";
const TRACK_CACHE_FILE: &str = "track_cache.json";
// Spotify rejects search queries longer than 250 characters. A UTF-8 byte
// budget is conservative for both Unicode scalar and UTF-16 character counts.
const SEARCH_QUERY_LIMIT: usize = 250;
const READ_RETRY_DELAYS: [u64; 4] = [2, 5, 10, 20];

fn search_query(track: &Track) -> (String, bool) {
    let query = format!("track:{} artist:{}", track.song, track.artist);
    if query.len() <= SEARCH_QUERY_LIMIT {
        return (query, false);
    }
    fn prefix(value: &str, budget: usize) -> &str {
        let mut end = budget.min(value.len());
        while !value.is_char_boundary(end) {
            end -= 1;
        }
        value[..end].trim_end()
    }
    let available = SEARCH_QUERY_LIMIT - "track: artist:".len();
    // Reserve space for both filters; a short artist leaves more room for the
    // title. Never truncate the combined query and accidentally lose artist:.
    let artist_budget = track.artist.len().min(available / 2);
    let song = prefix(&track.song, available - artist_budget);
    let artist = prefix(&track.artist, available - song.len());
    (format!("track:{song} artist:{artist}"), true)
}

fn normalize_metadata(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn matches_artist(candidate: &Value, artist: &str) -> bool {
    !artist.is_empty()
        && candidate["artists"].as_array().is_some_and(|artists| {
            artists.iter().any(|value| {
                value["name"]
                    .as_str()
                    .is_some_and(|name| normalize_metadata(name) == artist)
            })
        })
}

fn matches_full_metadata(candidate: &Value, track: &Track) -> bool {
    // A shortened query may return another recording with the same prefix.
    // Require the complete original title and artist before accepting it.
    // Spinitron may cut titles at 255 characters (as in the failed medley),
    // so only that boundary permits a longer returned title sharing the prefix.
    let title = normalize_metadata(&track.song);
    let artist = normalize_metadata(&track.artist);
    !title.is_empty()
        && !artist.is_empty()
        && candidate["name"].as_str().is_some_and(|name| {
            let name = normalize_metadata(name);
            name == title || (track.song.chars().count() == 255 && name.starts_with(&title))
        })
        && matches_artist(candidate, &artist)
}

fn track_search_cache_key(track: &Track) -> String {
    // Version the policy so old first-result matches cannot bypass ranking.
    // Album is significant: the same song can explicitly request another edition.
    if let Some(code) = &track.isrc {
        return format!(
            "recording-v1:{}",
            serde_json::json!([code, track.artist, track.song, track.album])
        );
    }
    format!(
        "metadata-v1:{}",
        serde_json::json!([track.artist, track.song, track.album])
    )
}

fn candidate_release_date(candidate: &Value) -> chrono::NaiveDate {
    let date = candidate["album"]["release_date"].as_str().unwrap_or("");
    let padded = match date.len() {
        4 => format!("{date}-01-01"),
        7 => format!("{date}-01"),
        10 => date.to_string(),
        _ => return chrono::NaiveDate::MAX,
    };
    chrono::NaiveDate::parse_from_str(&padded, "%Y-%m-%d").unwrap_or(chrono::NaiveDate::MAX)
}

fn album_names_annotation(album: &str, annotation: &str) -> bool {
    let words = |value: &str| {
        value
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .map(str::to_owned)
            .collect::<Vec<_>>()
    };
    let album_words = words(album);
    let annotation_words = words(annotation);
    !annotation_words.is_empty()
        && album_words
            .windows(annotation_words.len())
            .any(|window| window == annotation_words)
}

fn best_search_match<'a>(
    candidates: &'a [Value],
    track: &Track,
    shortened: bool,
) -> Option<&'a Value> {
    let title = normalize_metadata(&track.song);
    let artist = normalize_metadata(&track.artist);
    let album = normalize_metadata(&track.album);
    let eligible = |candidate: &&Value| {
        candidate["is_playable"].as_bool() != Some(false)
            && (!shortened || matches_full_metadata(candidate, track))
    };

    candidates
        .iter()
        .filter(eligible)
        .enumerate()
        .filter_map(|(index, candidate)| {
            let name = normalize_metadata(candidate["name"].as_str()?);
            let exact_title = !title.is_empty() && name == title;
            let exact_album = !album.is_empty()
                && candidate["album"]["name"]
                    .as_str()
                    .is_some_and(|name| normalize_metadata(name) == album);
            // An explicitly listed edition may put its version on the Spotify
            // title too. Require the added label to appear in the source album;
            // an undecorated album name alone does not request a remaster.
            // Do not strip words such as Live or maintain a version dictionary.
            let annotated_title = !title.is_empty()
                && name.strip_prefix(&title).is_some_and(|suffix| {
                    [" - ", " (", " [", " – ", " — "]
                        .iter()
                        .filter_map(|delimiter| suffix.strip_prefix(delimiter))
                        .any(|annotation| album_names_annotation(&album, annotation))
                });
            let same_recording = track.isrc.as_deref().is_some_and(|code| {
                candidate["external_ids"]["isrc"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(code))
            });
            if !same_recording
                && (!matches_artist(candidate, &artist)
                    || !(exact_title || (exact_album && annotated_title)))
            {
                return None;
            }
            // Source metadata outranks age. Dates only break ties between
            // plausible versions, never promote an older unrelated search hit.
            Some((
                (
                    !same_recording,
                    !exact_album,
                    !exact_title,
                    candidate_release_date(candidate),
                    index,
                ),
                candidate,
            ))
        })
        .min_by_key(|(rank, _)| *rank)
        .map(|(_, candidate)| candidate)
        // Keep Spotify's relevance order when metadata cannot distinguish the
        // results, including when only remasters are available in this market.
        .or_else(|| candidates.iter().find(eligible))
}

#[cfg(test)]
#[path = "spotify_sync_tests.rs"]
mod sync_tests;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyTrack {
    pub id: String,
    pub name: String,
    pub artists: Vec<SpotifyArtist>,
    pub uri: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyArtist {
    pub name: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyPlaylist {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub uri: String,
    pub external_url: Option<String>,
    pub track_count: u32,
}

#[derive(Debug)]
pub enum PlaylistUpdate {
    Created(SpotifyPlaylist),
    Updated(SpotifyPlaylist),
    Unchanged(SpotifyPlaylist),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SpotifyFolder {
    pub id: String,
    pub name: String,
}

#[derive(Debug, Serialize, Deserialize)]
struct CachedTrackEntry {
    track: Option<SpotifyTrack>,
    expires_at: u64, // Unix timestamp
}

#[derive(Debug, Serialize, Deserialize)]
struct TrackSearchCache {
    entries: HashMap<String, CachedTrackEntry>,
}

#[derive(Debug, Serialize, Deserialize)]
struct PlaylistCache {
    playlists: HashMap<String, SpotifyPlaylist>, // Key is spinitron_id
}

struct ArchiveInventory {
    playlists: Vec<RemotePlaylist>,
    // Keep returned order and repetitions so the confirmation scan cannot hide
    // changed membership behind deduplication. Only these fields are compared.
    entries: Vec<Value>,
    confirm_scan: bool,
}

// Ignore volatile fields such as cover-image URLs when comparing two reads.
fn inventory_identity(item: &Value) -> Value {
    serde_json::json!([
        item["id"],
        item["owner"]["id"],
        item["name"],
        item["description"]
    ])
}

struct PlaylistTrack {
    uri: String,
    linked_from: Option<String>,
    isrc: Option<String>,
}

pub struct SpotifyClient {
    client: Client,
    api_base_url: String,
    access_token: String,
    user_id: String,
    track_cache: TrackSearchCache,
    playlist_cache: PlaylistCache,
    cache_dir: String,
    total_cache_hits: u32,
    total_api_calls: u32,
    archive_inventory: Option<Vec<RemotePlaylist>>,
    archive_inventory_error: Option<String>,
}

impl SpotifyClient {
    pub async fn new() -> Result<Self> {
        let client_id = std::env::var("SPOTIFY_CLIENT_ID")
            .map_err(|_| anyhow!("SPOTIFY_CLIENT_ID environment variable not set"))?;
        let client_secret = std::env::var("SPOTIFY_CLIENT_SECRET")
            .map_err(|_| anyhow!("SPOTIFY_CLIENT_SECRET environment variable not set"))?;
        let refresh_token = std::env::var("SPOTIFY_REFRESH_TOKEN")
            .map_err(|_| anyhow!("SPOTIFY_REFRESH_TOKEN environment variable not set. Run get_spotify_token.py to get one."))?;

        let client = Client::new();
        let cache_dir = CACHE_DIR.to_string();

        // Ensure cache directory exists
        if !Path::new(&cache_dir).exists() {
            fs::create_dir_all(&cache_dir)?;
        }

        // Get access token
        let access_token =
            Self::get_access_token(&client, &client_id, &client_secret, &refresh_token).await?;

        // Get user ID and verify permissions
        let user_id = Self::get_user_id(&client, &access_token).await?;

        let track_cache = Self::load_track_cache(&cache_dir);
        let playlist_cache = PlaylistCache {
            playlists: std::collections::HashMap::new(),
        };

        Ok(Self {
            client,
            api_base_url: "https://api.spotify.com/v1".into(),
            access_token,
            user_id,
            track_cache,
            playlist_cache,
            cache_dir,
            total_cache_hits: 0,
            total_api_calls: 0,
            archive_inventory: None,
            archive_inventory_error: None,
        })
    }

    async fn get_access_token(
        client: &Client,
        client_id: &str,
        client_secret: &str,
        refresh_token: &str,
    ) -> Result<String> {
        let auth_header =
            general_purpose::STANDARD.encode(format!("{}:{}", client_id, client_secret));

        let params = [
            ("grant_type", "refresh_token"),
            ("refresh_token", refresh_token),
        ];

        let response = client
            .post("https://accounts.spotify.com/api/token")
            .header("Authorization", format!("Basic {}", auth_header))
            .form(&params)
            .send()
            .await?;

        let status = response.status();
        let body = response.text().await?;
        Self::parse_access_token_response(status, &body)
    }

    fn parse_access_token_response(status: reqwest::StatusCode, body: &str) -> Result<String> {
        // Never include the raw response: successful responses contain credentials.
        let json: Value = serde_json::from_str(body).map_err(|_| {
            anyhow!(
                "Spotify token refresh failed (HTTP {}): invalid JSON response",
                status
            )
        })?;

        if !status.is_success() {
            let error = json["error"].as_str().unwrap_or("unknown_error");
            let guidance = match error {
                "invalid_grant" => concat!(
                    "The refresh token is expired, revoked, or invalid. Reauthorize with ",
                    "python3 scripts/get_spotify_token.py, then replace SPOTIFY_REFRESH_TOKEN ",
                    "in your environment and GitHub Actions repository secrets. ",
                    "Spotify refresh tokens expire after 6 months; retrying this token will not renew it."
                ),
                "invalid_client" => concat!(
                    "Check SPOTIFY_CLIENT_ID and SPOTIFY_CLIENT_SECRET; they must belong ",
                    "to the same Spotify app used to obtain the refresh token."
                ),
                _ => "Spotify rejected the token refresh request.",
            };
            return Err(anyhow!(
                "Spotify token refresh failed (HTTP {}, {}): {}",
                status,
                error,
                guidance
            ));
        }

        json["access_token"]
            .as_str()
            .filter(|token| !token.is_empty())
            .map(|s| s.to_string())
            .ok_or_else(|| {
                anyhow!(
                    "Spotify token response (HTTP {}) is missing a non-empty access_token",
                    status
                )
            })
    }

    async fn get_user_id(client: &Client, access_token: &str) -> Result<String> {
        let response = client
            .get("https://api.spotify.com/v1/me")
            .header("Authorization", format!("Bearer {}", access_token))
            .send()
            .await?;

        let json: Value = response.json().await?;

        json["id"]
            .as_str()
            .map(|s| s.to_string())
            .ok_or_else(|| anyhow!("Failed to get user ID from Spotify"))
    }

    fn load_track_cache(cache_dir: &str) -> TrackSearchCache {
        let cache_path = format!("{}/{}", cache_dir, TRACK_CACHE_FILE);
        if let Ok(content) = fs::read_to_string(&cache_path) {
            if let Ok(cache) = serde_json::from_str(&content) {
                return cache;
            }
        }
        TrackSearchCache {
            entries: HashMap::new(),
        }
    }

    fn save_track_cache(&mut self) -> Result<()> {
        let cache_path = format!("{}/{}", self.cache_dir, TRACK_CACHE_FILE);
        let content = serde_json::to_string(&self.track_cache)?;
        fs::write(cache_path, content)?;
        Ok(())
    }

    pub fn purge_expired_cache_entries(&mut self) -> Result<()> {
        let current_time = Self::current_timestamp();
        let initial_count = self.track_cache.entries.len();
        self.track_cache
            .entries
            .retain(|_, entry| entry.expires_at > current_time);
        let expired_count = initial_count - self.track_cache.entries.len();

        if expired_count > 0 {
            println!("🗑️  Removed {} expired cache entries", expired_count);
            self.save_track_cache()?;
        }

        Ok(())
    }

    fn current_timestamp() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    async fn search_items(&mut self, query: &str) -> Result<Vec<Value>> {
        let encoded = urlencoding::encode(query);
        let mut response = self
            .archive_request(
                reqwest::Method::GET,
                &format!("search?q={encoded}&type=track&limit=10"),
                None,
            )
            .await?;
        self.total_api_calls += 1;
        response
            .get_mut("tracks")
            .and_then(|tracks| tracks.get_mut("items"))
            .and_then(Value::as_array_mut)
            .map(std::mem::take)
            .ok_or_else(|| anyhow!("Spotify search response is missing tracks.items"))
    }

    async fn find_track(&mut self, track: &Track) -> Result<Option<Value>> {
        if let Some(code) = &track.isrc {
            let mut hits = self.search_items(&format!("isrc:{code}")).await?;
            hits.retain(|hit| {
                hit["external_ids"]["isrc"]
                    .as_str()
                    .is_some_and(|id| id.eq_ignore_ascii_case(code))
                    && hit["uri"]
                        .as_str()
                        .is_some_and(|uri| uri.starts_with("spotify:track:"))
            });
            if let Some(hit) = best_search_match(&hits, track, false) {
                return Ok(Some(hit.clone()));
            }
        }
        let (query, shortened) = search_query(track);
        Ok(best_search_match(&self.search_items(&query).await?, track, shortened).cloned())
    }

    async fn search_track_with_cache_info(
        &mut self,
        track: &Track,
    ) -> Result<(Option<SpotifyTrack>, bool)> {
        let search_key = track_search_cache_key(track);

        // Check cache first
        if let Some(cached_entry) = self
            .track_cache
            .entries
            .get(&search_key)
            .filter(|entry| entry.expires_at > Self::current_timestamp())
        {
            self.total_cache_hits += 1;
            return Ok((cached_entry.track.clone(), false)); // false = no API call made
        }

        let spotify_track = {
            if let Some(track_data) = self.find_track(track).await? {
                Some(SpotifyTrack {
                    id: track_data["id"].as_str().unwrap_or("").to_string(),
                    name: track_data["name"].as_str().unwrap_or("").to_string(),
                    artists: track_data["artists"]
                        .as_array()
                        .unwrap_or(&vec![])
                        .iter()
                        .map(|artist| SpotifyArtist {
                            name: artist["name"].as_str().unwrap_or("").to_string(),
                        })
                        .collect(),
                    uri: track_data["uri"].as_str().unwrap_or("").to_string(),
                })
            } else {
                None
            }
        };

        // Cache the result with 14-day expiration
        let current_time = Self::current_timestamp();
        let expires_at = current_time + (14 * 24 * 60 * 60); // 14 days in seconds
        let cache_entry = CachedTrackEntry {
            track: spotify_track.clone(),
            expires_at,
        };
        self.track_cache.entries.insert(search_key, cache_entry);

        Ok((spotify_track, true)) // true = API call was made
    }

    pub async fn create_or_update_show_playlist(
        &mut self,
        show_group: &ShowGroup,
    ) -> Result<Option<PlaylistUpdate>> {
        let playlist_name = show_group.playlist_name();
        let description = show_group.description();
        let latest_id = show_group.latest_spinitron_id();
        let all_tracks = show_group.all_tracks();

        // Skip creating playlist if no tracks
        if all_tracks.is_empty() {
            println!("  ⚠️  Skipping playlist creation - no tracks found");
            return Ok(None);
        }

        // Check if playlist already exists by name
        let existing_playlist = self
            .playlist_cache
            .playlists
            .values()
            .find(|p| p.name == playlist_name)
            .cloned();

        let playlist = if let Some(existing) = existing_playlist {
            // Finish fallible track searches before removing existing music.
            let track_uris = self.resolve_tracks(&all_tracks).await?.uris;
            if track_uris.is_empty() {
                return Err(anyhow!(
                    "No Spotify tracks matched; preserving existing playlist"
                ));
            }
            let current_uris: Vec<_> = self
                .get_playlist_tracks(&existing.id)
                .await?
                .into_iter()
                .map(|track| track.uri)
                .collect();
            // Compare the complete ordered sequence, including repeated tracks.
            // A new scrape/date alone must not change Spotify's activity or our
            // website's Last updated date, which comes from the description.
            if current_uris == track_uris {
                return Ok(Some(PlaylistUpdate::Unchanged(existing)));
            }
            self.clear_playlist_tracks(&existing.id, &current_uris)
                .await?;

            self.add_track_uris_to_playlist(&existing.id, &track_uris)
                .await?;

            // Update the playlist description with new latest ID
            self.update_playlist_description(&existing.id, &description)
                .await?;

            let mut updated_existing = existing;
            updated_existing.description = Some(description);
            updated_existing.track_count = track_uris.len() as u32;

            // Update in-memory cache
            self.playlist_cache
                .playlists
                .insert(latest_id.to_string(), updated_existing.clone());

            Some(PlaylistUpdate::Updated(updated_existing))
        } else {
            if playlist_name.is_empty() {
                return Err(anyhow!("Playlist name cannot be empty"));
            }
            if playlist_name.len() > 100 {
                return Err(anyhow!(
                    "Playlist name too long: {} characters (max 100)",
                    playlist_name.len()
                ));
            }
            if description.len() > 300 {
                return Err(anyhow!(
                    "Description too long: {} characters (max 300)",
                    description.len()
                ));
            }

            // Do not create an empty playlist if track lookup fails.
            let track_uris = self.resolve_tracks(&all_tracks).await?.uris;
            if track_uris.is_empty() {
                return Err(anyhow!("No Spotify tracks matched; no playlist created"));
            }
            // Create new playlist
            let playlist_data = serde_json::json!({
                "name": playlist_name,
                "description": description,
                "public": true
            });
            let playlist_json = self
                .archive_request(reqwest::Method::POST, "me/playlists", Some(playlist_data))
                .await?;

            let playlist = SpotifyPlaylist {
                id: playlist_json["id"].as_str().unwrap_or("").to_string(),
                name: playlist_json["name"].as_str().unwrap_or("").to_string(),
                description: playlist_json["description"].as_str().map(|s| s.to_string()),
                uri: playlist_json["uri"].as_str().unwrap_or("").to_string(),
                external_url: playlist_json["external_urls"]["spotify"]
                    .as_str()
                    .map(|s| s.to_string()),
                track_count: 0, // Will be updated after tracks are added
            };

            self.add_track_uris_to_playlist(&playlist.id, &track_uris)
                .await?;
            let mut updated_playlist = playlist.clone();
            updated_playlist.track_count = track_uris.len() as u32;

            // Cache the playlist in memory
            self.playlist_cache
                .playlists
                .insert(latest_id.to_string(), updated_playlist.clone());

            Some(PlaylistUpdate::Created(updated_playlist))
        };

        Ok(playlist)
    }

    async fn update_playlist_description(
        &self,
        playlist_id: &str,
        description: &str,
    ) -> Result<()> {
        let update_data = serde_json::json!({
            "description": description
        });

        let response = self
            .client
            .put(&format!("{}/playlists/{}", self.api_base_url, playlist_id))
            .header("Authorization", format!("Bearer {}", self.access_token))
            .header("Content-Type", "application/json")
            .json(&update_data)
            .send()
            .await?;

        if !response.status().is_success() {
            let error_text = response.text().await?;
            return Err(anyhow!(
                "Failed to update playlist description: {}",
                error_text
            ));
        }

        Ok(())
    }

    async fn resolve_tracks(&mut self, tracks: &[Track]) -> Result<ResolvedTracks> {
        let mut matched = ResolvedTracks::default();
        let mut found_tracks = 0;
        let mut not_found_tracks = 0;
        let mut api_calls_made = 0;
        let mut cache_hits = 0;

        // For very large playlists, limit to first 5000 tracks to avoid timeouts
        let tracks_to_process = if tracks.len() > 5000 {
            &tracks[..5000]
        } else {
            tracks
        };

        for track in tracks_to_process.iter() {
            let (result, made_api_call) = self.search_track_with_cache_info(track).await?;

            match result {
                Some(spotify_track) => {
                    matched.uris.push(spotify_track.uri);
                    if let Some(code) = &track.isrc {
                        matched
                            .source_isrcs
                            .insert(matched.uris.len(), code.clone());
                    }
                    found_tracks += 1;
                }
                None => {
                    not_found_tracks += 1;
                }
            }

            // Track cache hits vs API calls
            if made_api_call {
                api_calls_made += 1;
                if api_calls_made % 10 == 0 {
                    tokio::time::sleep(tokio::time::Duration::from_millis(100)).await;
                }
            } else {
                cache_hits += 1;
            }
        }

        if api_calls_made > 0 {
            self.save_track_cache()?;
        }

        println!(
            "Track search complete: {} found, {} not found ({} cache hits, {} API calls)",
            found_tracks, not_found_tracks, cache_hits, api_calls_made
        );

        Ok(matched)
    }

    async fn add_track_uris_to_playlist(
        &self,
        playlist_id: &str,
        track_uris: &[String],
    ) -> Result<()> {
        if !track_uris.is_empty() {
            for (i, chunk) in track_uris.chunks(100).enumerate() {
                let add_tracks_data = serde_json::json!({
                    "uris": chunk
                });

                let response = self
                    .client
                    .post(&format!(
                        "{}/playlists/{}/tracks",
                        self.api_base_url, playlist_id
                    ))
                    .header("Authorization", format!("Bearer {}", self.access_token))
                    .header("Content-Type", "application/json")
                    .json(&add_tracks_data)
                    .send()
                    .await?;

                if !response.status().is_success() {
                    let error_text = response.text().await?;
                    return Err(anyhow!(
                        "Failed to add tracks batch {}: {}",
                        i + 1,
                        error_text
                    ));
                }
            }
        }

        Ok(())
    }

    async fn get_playlist_tracks(&self, playlist_id: &str) -> Result<Vec<PlaylistTrack>> {
        let mut tracks = Vec::new();
        let mut url = Some(format!(
            "{}/playlists/{}/tracks?limit=100",
            self.api_base_url, playlist_id
        ));

        while let Some(current_url) = url {
            let response = self
                .client
                .get(&current_url)
                .header("Authorization", format!("Bearer {}", self.access_token))
                .send()
                .await?;

            if !response.status().is_success() {
                let error_text = response.text().await?;
                return Err(anyhow!("Failed to get playlist tracks: {}", error_text));
            }

            let json: serde_json::Value = response.json().await?;

            let items = json["items"].as_array().ok_or_else(|| {
                anyhow!("Cannot compare playlist contents: Spotify response is missing items")
            })?;
            for item in items {
                let uri = item["track"]["uri"]
                    .as_str()
                    .filter(|uri| !uri.is_empty())
                    .ok_or_else(|| {
                        anyhow!("Cannot compare playlist contents: track URI unavailable")
                    })?;
                tracks.push(PlaylistTrack {
                    uri: uri.to_owned(),
                    linked_from: item["track"]["linked_from"]["uri"]
                        .as_str()
                        .map(str::to_owned),
                    isrc: item["track"]["external_ids"]["isrc"]
                        .as_str()
                        .filter(|s| crate::models::valid_isrc(s))
                        .map(str::to_ascii_uppercase),
                });
            }

            url = match json.get("next") {
                Some(Value::Null) => None,
                Some(Value::String(next)) if !next.is_empty() => Some(next.clone()),
                _ => {
                    return Err(anyhow!(
                        "Cannot compare playlist contents: invalid pagination"
                    ))
                }
            };
        }

        Ok(tracks)
    }

    /// Fetch up to `limit` tracks for a preview (track name, artists, and largest album image URL).
    pub async fn get_playlist_preview(
        &self,
        playlist_id: &str,
        limit: usize,
    ) -> Result<Vec<(String, Vec<String>, String)>> {
        let url = format!(
            "{}/playlists/{}/tracks?limit={}&fields=items(track(name,artists(name),album(images)))",
            self.api_base_url, playlist_id, limit
        );
        let response = self
            .client
            .get(&url)
            .header("Authorization", format!("Bearer {}", self.access_token))
            .send()
            .await?;
        if !response.status().is_success() {
            let error_text = response.text().await?;
            return Err(anyhow!("Spotify preview API error: {}", error_text));
        }
        let json: Value = response.json().await?;
        let mut previews = Vec::new();
        if let Some(items) = json["items"].as_array() {
            for item in items {
                let track = &item["track"];
                let name = track["name"].as_str().unwrap_or("").to_string();
                let artists = track["artists"]
                    .as_array()
                    .unwrap_or(&vec![])
                    .iter()
                    .filter_map(|a| a["name"].as_str().map(|s| s.to_string()))
                    .collect();
                let image_url = track["album"]["images"]
                    .as_array()
                    .and_then(|imgs| imgs.first())
                    .and_then(|img| img["url"].as_str())
                    .unwrap_or("")
                    .to_string();
                previews.push((name, artists, image_url));
            }
        }
        Ok(previews)
    }

    async fn clear_playlist_tracks(&self, playlist_id: &str, track_uris: &[String]) -> Result<()> {
        if track_uris.is_empty() {
            return Ok(());
        }

        // Remove tracks in batches of 100 (Spotify limit)
        for (i, chunk) in track_uris.chunks(100).enumerate() {
            let tracks_to_remove: Vec<serde_json::Value> = chunk
                .iter()
                .map(|uri| serde_json::json!({"uri": uri}))
                .collect();

            let remove_tracks_data = serde_json::json!({
                "tracks": tracks_to_remove
            });

            let response = self
                .client
                .delete(&format!(
                    "{}/playlists/{}/tracks",
                    self.api_base_url, playlist_id
                ))
                .header("Authorization", format!("Bearer {}", self.access_token))
                .header("Content-Type", "application/json")
                .json(&remove_tracks_data)
                .send()
                .await?;

            if !response.status().is_success() {
                let error_text = response.text().await?;
                return Err(anyhow!(
                    "Failed to remove tracks batch {}: {}",
                    i + 1,
                    error_text
                ));
            }
        }

        Ok(())
    }

    pub async fn refresh_playlist_cache(&mut self) -> Result<()> {
        let mut offset = 0;
        let limit = 50;
        let mut all_playlists = Vec::new();

        loop {
            let url = format!(
                "https://api.spotify.com/v1/me/playlists?limit={}&offset={}",
                limit, offset
            );

            let response = self
                .client
                .get(&url)
                .header("Authorization", format!("Bearer {}", self.access_token))
                .send()
                .await?;

            let status = response.status();
            if !status.is_success() {
                let error_text = response.text().await?;
                return Err(anyhow!("Spotify API error ({}): {}", status, error_text));
            }

            let response_text = response.text().await?;
            let json: Value = serde_json::from_str(&response_text).map_err(|e| {
                anyhow!(
                    "Failed to parse JSON response: {}. Response body: {}",
                    e,
                    response_text
                )
            })?;

            if let Some(items) = json["items"].as_array() {
                for item in items {
                    // Skip playlists without proper names to avoid hash collisions
                    let Some(playlist_name) = item["name"].as_str() else {
                        continue;
                    };

                    if let Some(description) = item["description"].as_str() {
                        let has_generated =
                            description.contains("Generated from Spinitron playlists");
                        let has_latest_id = description.contains("Latest ID:");

                        if has_generated || has_latest_id {
                            // Extract ID from "Latest ID: " format
                            let spinitron_id =
                                if let Some(id_str) = description.split("Latest ID: ").nth(1) {
                                    id_str.split_whitespace().next().unwrap_or("0").to_string()
                                } else {
                                    // Fallback: use a hash of the playlist name for unique identification
                                    use std::collections::hash_map::DefaultHasher;
                                    use std::hash::{Hash, Hasher};
                                    let mut hasher = DefaultHasher::new();
                                    playlist_name.hash(&mut hasher);
                                    hasher.finish().to_string()
                                };

                            let track_count = item["tracks"]["total"].as_u64().unwrap_or(0) as u32;

                            let playlist = SpotifyPlaylist {
                                id: item["id"].as_str().unwrap_or("").to_string(),
                                name: playlist_name.to_string(),
                                description: Some(description.to_string()),
                                uri: item["uri"].as_str().unwrap_or("").to_string(),
                                external_url: item["external_urls"]["spotify"]
                                    .as_str()
                                    .map(|s| s.to_string()),
                                track_count,
                            };
                            all_playlists.push((spinitron_id, playlist));
                        }
                    }
                }

                if items.len() < limit {
                    break;
                }
                offset += limit;
            } else {
                break;
            }
        }

        // Update cache
        self.playlist_cache.playlists.clear();
        for (spinitron_id, playlist) in all_playlists {
            self.playlist_cache.playlists.insert(spinitron_id, playlist);
        }

        Ok(())
    }

    pub fn get_cached_playlists(&self) -> &std::collections::HashMap<String, SpotifyPlaylist> {
        &self.playlist_cache.playlists
    }

    pub fn restrict_to_playlists(&mut self, playlist_ids: &[String]) -> Result<HashSet<String>> {
        let requested: HashSet<_> = playlist_ids.iter().collect();
        if requested.is_empty() {
            return Err(anyhow!("At least one existing playlist ID is required"));
        }
        let selected: Vec<_> = self
            .playlist_cache
            .playlists
            .values()
            .filter(|playlist| requested.contains(&playlist.id))
            .collect();
        let found: HashSet<_> = selected.iter().map(|playlist| &playlist.id).collect();
        if found != requested {
            return Err(anyhow!(
                "Some selected playlist IDs were not found in this account's Spinitron playlists"
            ));
        }
        let names: HashSet<_> = selected
            .iter()
            .map(|playlist| playlist.name.clone())
            .collect();
        if names.len() != selected.len() {
            return Err(anyhow!("Select only one playlist ID per show name"));
        }
        self.playlist_cache
            .playlists
            .retain(|_, playlist| requested.contains(&playlist.id));
        Ok(names)
    }

    pub fn get_cache_stats(&self) -> (u32, u32) {
        (self.total_cache_hits, self.total_api_calls)
    }
}

impl SpotifyClient {
    async fn track_isrc(&self, uri: &str) -> Result<Option<String>> {
        let Some(id) = uri
            .strip_prefix("spotify:track:")
            .filter(|id| id.len() == 22 && id.bytes().all(|b| b.is_ascii_alphanumeric()))
        else {
            return Ok(None);
        };
        let track = self
            .archive_request(reqwest::Method::GET, &format!("tracks/{id}"), None)
            .await?;
        if track["uri"].as_str() != Some(uri) && track["linked_from"]["uri"].as_str() != Some(uri) {
            return Ok(None);
        }
        Ok(track["external_ids"]["isrc"]
            .as_str()
            .filter(|s| crate::models::valid_isrc(s))
            .map(str::to_ascii_uppercase))
    }

    async fn recording_matches(
        &self,
        track: &PlaylistTrack,
        expected: &str,
        source: Option<&str>,
    ) -> Result<bool> {
        if track.uri == expected || track.linked_from.as_deref() == Some(expected) {
            return Ok(true);
        }
        // Only mismatches require recording evidence. Some playlist responses
        // omit the ISRC, and older archive records have only a Spotify URI.
        let actual = match &track.isrc {
            Some(code) => code.clone(),
            None => match self.track_isrc(&track.uri).await? {
                Some(code) => code,
                None => return Ok(false),
            },
        };
        if let Some(code) = source {
            return Ok(actual.eq_ignore_ascii_case(code));
        }
        Ok(self.track_isrc(expected).await?.as_ref() == Some(&actual))
    }

    async fn archive_request(
        &self,
        method: reqwest::Method,
        path: &str,
        body: Option<Value>,
    ) -> Result<Value> {
        for attempt in 0..=READ_RETRY_DELAYS.len() {
            // Only reads can be repeated. A lost write response is ambiguous.
            let can_retry = method == reqwest::Method::GET && attempt < READ_RETRY_DELAYS.len();
            let backoff = READ_RETRY_DELAYS[attempt.min(READ_RETRY_DELAYS.len() - 1)];
            let mut request = self
                .client
                .request(method.clone(), format!("{}/{path}", self.api_base_url))
                .bearer_auth(&self.access_token)
                .timeout(std::time::Duration::from_secs(30));
            if let Some(body) = &body {
                request = request.json(body);
            }
            let response = match request.send().await {
                Ok(response) => response,
                Err(error) if can_retry && (error.is_timeout() || error.is_connect()) => {
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            let status = response.status();
            if !status.is_success() {
                let delay = response
                    .headers()
                    .get(reqwest::header::RETRY_AFTER)
                    .and_then(|v| v.to_str().ok())
                    .and_then(|v| v.parse::<u64>().ok())
                    .unwrap_or(backoff);
                if can_retry
                    && (status.is_server_error()
                        || status == reqwest::StatusCode::TOO_MANY_REQUESTS)
                    && delay <= 30
                {
                    eprintln!("Retrying Spotify GET {path} in {delay}s (HTTP {status})");
                    tokio::time::sleep(std::time::Duration::from_secs(delay)).await;
                    continue;
                }
                let text = response.text().await.unwrap_or_default();
                let detail = serde_json::from_str::<Value>(&text)
                    .ok()
                    .and_then(|json| json["error"]["message"].as_str().map(str::to_owned))
                    .map(|message| {
                        message
                            .replace(&self.access_token, "[REDACTED]")
                            .chars()
                            .filter(|c| !c.is_control())
                            .take(300)
                            .collect::<String>()
                    })
                    .filter(|message| !message.is_empty())
                    .map(|message| format!(": {message}"))
                    .unwrap_or_default();
                let cooldown = if status == reqwest::StatusCode::TOO_MANY_REQUESTS {
                    format!("; Retry-After: {delay}s")
                } else {
                    String::new()
                };
                let message =
                    format!("Spotify {method} {path} failed (HTTP {status}){detail}{cooldown}");
                if method == reqwest::Method::POST
                    && (path == "me/playlists"
                        || path == format!("users/{}/playlists", self.user_id))
                    && matches!(status.as_u16(), 400 | 401 | 403 | 404 | 405 | 422 | 429)
                {
                    return Err(CreationRejected(message).into());
                }
                return Err(anyhow!(message));
            }
            let text = match response.text().await {
                Ok(text) => text,
                Err(error) if can_retry && (error.is_timeout() || error.is_body()) => {
                    tokio::time::sleep(std::time::Duration::from_secs(backoff)).await;
                    continue;
                }
                Err(error) => return Err(error.into()),
            };
            return if text.is_empty() {
                Ok(Value::Null)
            } else {
                Ok(serde_json::from_str(&text)?)
            };
        }
        unreachable!("last attempt returns without retrying")
    }

    async fn read_inventory_page(
        &self,
        offset: u64,
        limit: u64,
        total: &mut Option<u64>,
        repair_reads: &mut usize,
    ) -> Result<Vec<Value>> {
        let response = self
            .archive_request(
                reqwest::Method::GET,
                &format!("me/playlists?limit={limit}&offset={offset}"),
                None,
            )
            .await?;
        let page_total = response["total"]
            .as_u64()
            .ok_or_else(|| anyhow!("Spotify library response is missing total"))?;
        if page_total > 100_000 || total.is_some_and(|count| count != page_total) {
            return Err(anyhow!("Spotify library changed during pagination or is too large; retry the inventory later"));
        }
        *total = Some(page_total);
        let items = response["items"]
            .as_array()
            .ok_or_else(|| anyhow!("Spotify library response is missing items"))?;
        if response["offset"].as_u64() != Some(offset) || items.len() as u64 > limit {
            return Err(anyhow!(
                "Spotify library page has an unexpected offset or size"
            ));
        }

        // The advertised next offset delimits this page, even if Spotify omitted
        // a row in the middle. Appending from offset + items.len() can duplicate
        // the last row and silently skip the missing playlist.
        let end = match response.get("next") {
            Some(Value::Null) => page_total,
            Some(Value::String(link)) => reqwest::Url::parse(link)
                .ok()
                .and_then(|url| {
                    url.query_pairs()
                        .find(|(k, _)| k == "offset")
                        .and_then(|(_, value)| value.parse::<u64>().ok())
                })
                .filter(|next| *next > offset && *next < page_total)
                .ok_or_else(|| anyhow!("Spotify library returned an invalid next offset"))?,
            _ => {
                return Err(anyhow!(
                    "Spotify library response is missing valid pagination"
                ))
            }
        };
        if end < offset || end > offset + limit || items.len() as u64 > end - offset {
            return Err(anyhow!("Spotify library pagination disagrees at offset {offset} (end {end}, limit {limit}, total {page_total})"));
        }
        if items.len() as u64 == end - offset {
            return Ok(items.clone());
        }
        let span = end - offset;
        if span == 1 {
            return Err(anyhow!("Spotify library inventory is incomplete at offset {offset} of {page_total}; refusing to infer that a playlist is missing"));
        }

        let chunk = span.div_ceil(2).min(20);
        let mut recovered = Vec::new();
        let mut cursor = offset;
        while cursor < end {
            *repair_reads += 1;
            if *repair_reads > 100 {
                return Err(anyhow!(
                    "Spotify library inventory is incomplete after 100 additional reads"
                ));
            }
            let page = Box::pin(self.read_inventory_page(
                cursor,
                chunk.min(end - cursor),
                total,
                repair_reads,
            ))
            .await?;
            cursor += page.len() as u64;
            recovered.extend(page);
        }
        // Every row from the short response must still occur in the same order.
        let mut confirmed = recovered.iter().map(inventory_identity);
        if !items
            .iter()
            .map(inventory_identity)
            .all(|row| confirmed.any(|other| other == row))
        {
            return Err(anyhow!(
                "Spotify library changed while recovering a short page at offset {offset}"
            ));
        }
        Ok(recovered)
    }

    async fn read_archive_inventory(&self, refresh: bool) -> Result<ArchiveInventory> {
        let mut inventory = Vec::new();
        let mut offset = 0;
        let mut total = None;
        let mut seen = HashMap::new();
        let mut entries = Vec::new();
        let mut saw_repeat = false;
        let mut repair_reads = 0;
        loop {
            let items = self
                .read_inventory_page(offset, 50, &mut total, &mut repair_reads)
                .await?;
            offset += items.len() as u64;
            for item in &items {
                let id = item["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| anyhow!("Spotify library item is missing its ID"))?;
                let owner = item["owner"]["id"]
                    .as_str()
                    .filter(|id| !id.is_empty())
                    .ok_or_else(|| anyhow!("Spotify library item is missing its owner"))?;
                // Compare only identity/recovery metadata. Image URLs and track
                // counts can change independently of library membership.
                let identity = inventory_identity(item);
                entries.push(identity.clone());
                if let Some(previous) = seen.insert(id.to_owned(), identity.clone()) {
                    if previous != identity {
                        return Err(anyhow!("Spotify library returned conflicting metadata for repeated playlist {id}; retry the inventory later"));
                    }
                    saw_repeat = true;
                    continue;
                }
                // The list endpoint can omit descriptions. A manual retry
                // must inspect those owned playlists before claiming there
                // is no matching marker.
                if refresh && owner == self.user_id && !item["description"].is_string() {
                    let detail = self.inspect(id).await?;
                    if detail.id != id || detail.owner_id != owner {
                        return Err(anyhow!(
                            "Spotify playlist identity changed during recovery inventory"
                        ));
                    }
                    if detail.description.starts_with("Spinitron archive: ") {
                        inventory.push(detail);
                    }
                    continue;
                }
                if owner == self.user_id
                    && item["description"]
                        .as_str()
                        .is_some_and(|s| s.starts_with("Spinitron archive: "))
                {
                    inventory.push(Self::archive_metadata(item)?);
                }
            }
            if Some(offset) == total {
                break;
            }
        }
        Ok(ArchiveInventory {
            playlists: inventory,
            entries,
            confirm_scan: saw_repeat || repair_reads > 0,
        })
    }

    fn archive_metadata(value: &Value) -> Result<RemotePlaylist> {
        let required = |field: &Value, name: &str| {
            field
                .as_str()
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .ok_or_else(|| anyhow!("Spotify playlist response is missing {name}"))
        };
        Ok(RemotePlaylist {
            id: required(&value["id"], "id")?,
            owner_id: required(&value["owner"]["id"], "owner.id")?,
            name: required(&value["name"], "name")?,
            description: value["description"].as_str().unwrap_or("").into(),
        })
    }
}

impl ArchiveSpotify for SpotifyClient {
    fn owner_id(&self) -> &str {
        &self.user_id
    }

    async fn resolve(&mut self, tracks: &[Track]) -> Result<ResolvedTracks> {
        if tracks.len() > 5000 {
            return Err(anyhow!(
                "Broadcast exceeds 5000 tracks; refusing to truncate the archive"
            ));
        }
        self.resolve_tracks(tracks).await
    }

    async fn find_archive(
        &mut self,
        marker: &str,
        refresh: bool,
    ) -> Result<Option<RemotePlaylist>> {
        if refresh {
            self.archive_inventory = None;
            self.archive_inventory_error = None;
        }
        if let Some(error) = &self.archive_inventory_error {
            return Err(anyhow!(
                "Recovery inventory failed earlier in this run: {error}"
            ));
        }
        if self.archive_inventory.is_none() {
            let scan = async {
                let inventory = self.read_archive_inventory(refresh).await?;
                if inventory.confirm_scan {
                    eprintln!(
                        "Confirming the recovered Spotify inventory with a second complete scan"
                    );
                    let confirmation = self.read_archive_inventory(refresh).await?;
                    if inventory.entries != confirmation.entries
                        || inventory.playlists != confirmation.playlists
                    {
                        return Err(anyhow!(
                            "Spotify library changed between scans; refusing to use the inventory"
                        ));
                    }
                }
                Ok(inventory.playlists)
            }
            .await;
            match scan {
                Ok(playlists) => self.archive_inventory = Some(playlists),
                Err(error) => {
                    // A failed scan is not evidence of absence. Avoid repeating
                    // the same full-library failure for every pending broadcast.
                    self.archive_inventory_error = Some(error.to_string());
                    return Err(error);
                }
            }
        }
        let matches: Vec<_> = self
            .archive_inventory
            .as_ref()
            .unwrap()
            .iter()
            .filter(|p| p.matches_marker(marker))
            .collect();
        if matches.len() > 1 {
            return Err(anyhow!("Multiple playlists have archive marker {marker}; choose the correct ID before continuing"));
        }
        Ok(matches.first().map(|p| (*p).clone()))
    }

    async fn create_archive(&mut self, name: &str, description: &str) -> Result<RemotePlaylist> {
        let value = self
            .archive_request(
                reqwest::Method::POST,
                "me/playlists",
                Some(serde_json::json!({
                    "name":name, "description":description, "public":true,
                })),
            )
            .await?;
        let playlist = Self::archive_metadata(&value)?;
        if let Some(inventory) = &mut self.archive_inventory {
            inventory.push(playlist.clone());
        }
        Ok(playlist)
    }

    async fn replace_draft(&self, id: &str, uris: &[String]) -> Result<()> {
        if uris.is_empty() {
            return Err(anyhow!("Refusing to publish an empty broadcast"));
        }
        self.archive_request(
            reqwest::Method::PUT,
            &format!("playlists/{id}/tracks"),
            Some(serde_json::json!({"uris":&uris[..uris.len().min(100)]})),
        )
        .await?;
        for chunk in uris.get(100..).unwrap_or_default().chunks(100) {
            self.archive_request(
                reqwest::Method::POST,
                &format!("playlists/{id}/tracks"),
                Some(serde_json::json!({"uris":chunk})),
            )
            .await?;
        }
        Ok(())
    }

    async fn inspect(&self, id: &str) -> Result<RemotePlaylist> {
        Self::archive_metadata(
            &self
                .archive_request(reqwest::Method::GET, &format!("playlists/{id}"), None)
                .await?,
        )
    }

    async fn comparable_uris(&self, id: &str, entry: &Entry) -> Result<Vec<String>> {
        let tracks = self.get_playlist_tracks(id).await?;
        if tracks.len() != entry.desired_uris.len() {
            return Ok(tracks.into_iter().map(|track| track.uri).collect());
        }
        let mut uris = Vec::with_capacity(tracks.len());
        for (i, (track, expected)) in tracks.into_iter().zip(&entry.desired_uris).enumerate() {
            let source = entry.source_isrcs.get(&(i + 1)).map(String::as_str);
            uris.push(if self.recording_matches(&track, expected, source).await? {
                expected.clone()
            } else {
                track.uri
            });
        }
        Ok(uris)
    }

    async fn rename_archive(&self, id: &str, name: &str) -> Result<()> {
        self.archive_request(
            reqwest::Method::PUT,
            &format!("playlists/{id}"),
            Some(serde_json::json!({"name": name})),
        )
        .await?;
        Ok(())
    }

    async fn preview(&self, id: &str) -> Result<Value> {
        let preview = self.get_playlist_preview(id, 12).await?.into_iter()
            .map(|(name,artists,image_url)| serde_json::json!({"name":name,"artists":artists,"image_url":image_url})).collect::<Vec<_>>();
        Ok(serde_json::json!(preview))
    }
}

#[cfg(test)]
mod tests {
    use super::{PlaylistCache, SpotifyClient, SpotifyPlaylist, TrackSearchCache};
    use crate::models::{Show, ShowEpisode, ShowGroup, Track};
    use reqwest::StatusCode;

    pub(super) fn offline_client() -> SpotifyClient {
        SpotifyClient {
            client: reqwest::Client::builder()
                .proxy(reqwest::Proxy::all("http://127.0.0.1:0").unwrap())
                .timeout(std::time::Duration::from_secs(1))
                .build()
                .unwrap(),
            api_base_url: "https://api.spotify.com/v1".into(),
            access_token: "test-token".into(),
            user_id: "test-user".into(),
            track_cache: TrackSearchCache {
                entries: Default::default(),
            },
            playlist_cache: PlaylistCache {
                playlists: Default::default(),
            },
            cache_dir: String::new(),
            total_cache_hits: 0,
            total_api_calls: 0,
            archive_inventory: None,
            archive_inventory_error: None,
        }
    }

    fn playlist(id: &str, name: &str) -> SpotifyPlaylist {
        SpotifyPlaylist {
            id: id.into(),
            name: name.into(),
            description: None,
            uri: String::new(),
            external_url: None,
            track_count: 42,
        }
    }

    #[test]
    fn selection_requires_known_unambiguous_ids_and_excludes_other_playlists() {
        let mut spotify = offline_client();
        for (id, name) in [
            ("a", "KALX - FREEFORM"),
            ("b", "KALX - FREEFORM"),
            ("c", "KPOO - More Overnight"),
        ] {
            spotify
                .playlist_cache
                .playlists
                .insert(id.into(), playlist(id, name));
        }
        for invalid in [vec![], vec!["missing".into()], vec!["a".into(), "b".into()]] {
            assert!(spotify.restrict_to_playlists(&invalid).is_err());
            assert_eq!(spotify.playlist_cache.playlists.len(), 3);
        }
        let names = spotify
            .restrict_to_playlists(&["a".into(), "c".into()])
            .unwrap();
        assert_eq!(names.len(), 2);
        assert!(names.contains("KALX - FREEFORM"));
        assert!(names.contains("KPOO - More Overnight"));
        assert_eq!(spotify.playlist_cache.playlists.len(), 2);
        assert!(!spotify.playlist_cache.playlists.contains_key("b"));
    }

    #[tokio::test]
    async fn failed_track_lookup_precedes_any_playlist_request() {
        let show = ShowGroup {
            station: "KALX".into(),
            show_name: "Test Show".into(),
            episodes: vec![ShowEpisode {
                show: Show {
                    id: 1,
                    title: "Test Show".into(),
                    url: String::new(),
                    start_time: String::new(),
                    end_time: String::new(),
                },
                tracks: vec![Track {
                    artist: "Test Artist".into(),
                    song: "Test Song".into(),
                    album: String::new(),
                    isrc: None,
                    label: None,
                    time: None,
                }],
            }],
        };

        for existing in [true, false] {
            // Port zero cannot host a proxy: every request fails locally, and
            // the error URL identifies which operation was attempted first.
            // No real Spotify credentials or external API calls are used.
            let mut spotify = offline_client();
            if existing {
                spotify.playlist_cache.playlists.insert(
                    "1".into(),
                    playlist("existing-playlist", &show.playlist_name()),
                );
            }

            let error = spotify
                .create_or_update_show_playlist(&show)
                .await
                .unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("https://api.spotify.com/v1/search?"),
                "playlist request happened before track lookup (existing={existing}): {error}"
            );
        }
    }

    #[test]
    fn accepts_successful_token_response() {
        let token = SpotifyClient::parse_access_token_response(
            StatusCode::OK,
            r#"{"access_token":"test-access-token","expires_in":3600}"#,
        )
        .unwrap();
        assert_eq!(token, "test-access-token");
    }

    #[test]
    fn expired_refresh_token_explains_how_to_reauthorize() {
        let error = SpotifyClient::parse_access_token_response(
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_grant","error_description":"Refresh token expired"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("400"));
        assert!(error.contains("invalid_grant"));
        assert!(error.contains("scripts/get_spotify_token.py"));
        assert!(error.contains("SPOTIFY_REFRESH_TOKEN"));
        assert!(error.contains("GitHub Actions repository secrets"));
    }

    #[test]
    fn invalid_client_points_to_app_credentials() {
        let error = SpotifyClient::parse_access_token_response(
            StatusCode::UNAUTHORIZED,
            r#"{"error":"invalid_client"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("401"));
        assert!(error.contains("SPOTIFY_CLIENT_ID"));
        assert!(error.contains("SPOTIFY_CLIENT_SECRET"));
    }

    #[test]
    fn non_json_error_preserves_http_status_without_body() {
        let error = SpotifyClient::parse_access_token_response(
            StatusCode::SERVICE_UNAVAILABLE,
            "<html>private upstream details</html>",
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("503"));
        assert!(!error.contains("private upstream details"));
    }

    #[test]
    fn rejects_missing_or_empty_access_token_without_exposing_response() {
        for body in [
            r#"{"refresh_token":"secret-refresh-token"}"#,
            r#"{"access_token":"","refresh_token":"secret-refresh-token"}"#,
        ] {
            let error = SpotifyClient::parse_access_token_response(StatusCode::OK, body)
                .unwrap_err()
                .to_string();
            assert!(error.contains("missing a non-empty access_token"));
            assert!(!error.contains("secret-refresh-token"));
        }
    }

    #[test]
    fn does_not_accept_token_in_failed_http_response() {
        let error = SpotifyClient::parse_access_token_response(
            StatusCode::BAD_REQUEST,
            r#"{"error":"invalid_request","access_token":"secret-access-token","error_description":"private details"}"#,
        )
        .unwrap_err()
        .to_string();
        assert!(error.contains("invalid_request"));
        assert!(!error.contains("secret-access-token"));
        assert!(!error.contains("private details"));
    }
}
