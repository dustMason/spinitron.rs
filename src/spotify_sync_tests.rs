use super::*;
use crate::models::{Show, ShowEpisode};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

struct Exchange {
    method: &'static str,
    path: String,
    status: u16,
    reply: Value,
    headers: Vec<(&'static str, &'static str)>,
}

fn exchange(method: &'static str, path: &str, reply: Value) -> Exchange {
    Exchange {
        method,
        path: path.into(),
        status: 200,
        reply,
        headers: vec![],
    }
}

fn track_page(uris: &[String], next: Option<String>) -> Value {
    serde_json::json!({"items":uris.iter().map(|uri| serde_json::json!({"track":{"uri":uri}})).collect::<Vec<_>>(),"next":next})
}

// Exercise the real HTTP update path on loopback with cached track matches.
// The server accepts only the expected requests; an extra write fails the test.
async fn mock_client(
    plan: impl FnOnce(&str) -> Vec<Exchange>,
) -> (SpotifyClient, tokio::task::JoinHandle<Vec<Value>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}/v1", listener.local_addr().unwrap());
    let exchanges = plan(&base);
    let server = tokio::spawn(async move {
        let mut bodies = Vec::new();
        for expected in exchanges {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            let header_end = loop {
                assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
                if let Some(end) = request.windows(4).position(|w| w == b"\r\n\r\n") {
                    break end + 4;
                }
            };
            let headers = String::from_utf8(request[..header_end].to_vec()).unwrap();
            assert_eq!(
                headers.lines().next().unwrap(),
                format!("{} {} HTTP/1.1", expected.method, expected.path)
            );
            let length: usize = headers
                .lines()
                .find_map(|line| {
                    let (name, value) = line.split_once(':')?;
                    name.eq_ignore_ascii_case("content-length")
                        .then(|| value.trim().parse().unwrap())
                })
                .unwrap_or(0);
            while request.len() < header_end + length {
                assert_ne!(stream.read_buf(&mut request).await.unwrap(), 0);
            }
            bodies.push(if length == 0 {
                Value::Null
            } else {
                serde_json::from_slice(&request[header_end..header_end + length]).unwrap()
            });
            let body = expected.reply.to_string();
            let extra_headers: String = expected
                .headers
                .iter()
                .map(|(name, value)| format!("{name}: {value}\r\n"))
                .collect();
            let response = format!("HTTP/1.1 {} Test\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{extra_headers}Connection: close\r\n\r\n{}", expected.status, body.len(), body);
            stream.write_all(response.as_bytes()).await.unwrap();
        }
        bodies
    });
    let mut client = super::tests::offline_client();
    client.client = Client::builder()
        .no_proxy()
        .timeout(std::time::Duration::from_secs(2))
        .build()
        .unwrap();
    client.api_base_url = base;
    (client, server)
}

async fn requests(server: tokio::task::JoinHandle<Vec<Value>>) -> Vec<Value> {
    tokio::time::timeout(std::time::Duration::from_secs(3), server)
        .await
        .unwrap()
        .unwrap()
}

fn archive_item(id: &str, marker: &str) -> Value {
    serde_json::json!({"id":id, "name":"Archive", "owner":{"id":"test-user"}, "description":marker})
}

#[tokio::test]
async fn recovery_inventory_refresh_replaces_cached_absence_and_reads_all_pages() {
    let marker = "Spinitron archive: KALX:1";
    let (mut client, server) = mock_client(|base| vec![
        exchange("GET", "/v1/me/playlists?limit=50&offset=0",
            serde_json::json!({"items":[], "offset":0, "total":0, "next":null})),
        exchange("GET", "/v1/me/playlists?limit=50&offset=0",
            serde_json::json!({"items":[archive_item("other", "Other")], "offset":0, "total":2,
                "next":format!("{base}/me/playlists?limit=50&offset=1")})),
        exchange("GET", "/v1/me/playlists?limit=50&offset=1",
            serde_json::json!({"items":[archive_item("found", marker)], "offset":1, "total":2, "next":null})),
    ]).await;
    assert!(client.find_archive(marker, false).await.unwrap().is_none());
    assert!(client.find_archive(marker, false).await.unwrap().is_none());
    assert_eq!(
        client.find_archive(marker, true).await.unwrap().unwrap().id,
        "found"
    );
    assert_eq!(requests(server).await.len(), 3);
}

#[tokio::test]
async fn recovery_inventory_deduplicates_stable_repeats_and_keeps_raw_offsets() {
    let marker = "Spinitron archive: KALX:1";
    for refresh in [false, true] {
        let (mut client, server) = mock_client(|base| {
            let mut plan = Vec::new();
            for pass in 0..2 {
                // Image URLs are temporary; only identity and recovery metadata
                // must agree. Pagination counts every returned entry, not IDs.
                let mut found = archive_item("found", marker);
                found["images"] = serde_json::json!([{"url":format!("image-{pass}")}]);
                plan.extend([
                    exchange("GET", "/v1/me/playlists?limit=50&offset=0",
                        serde_json::json!({"items":[found.clone(), archive_item("other", "Other")],
                            "offset":0,"total":5,"next":format!("{base}/me/playlists?limit=50&offset=2")})),
                    exchange("GET", "/v1/me/playlists?limit=50&offset=2",
                        serde_json::json!({"items":[archive_item("other", "Other"), found],
                            "offset":2,"total":5,"next":format!("{base}/me/playlists?limit=50&offset=4")})),
                    exchange("GET", "/v1/me/playlists?limit=50&offset=4",
                        serde_json::json!({"items":[archive_item("tail", "Spinitron archive: KPOO:2")],
                            "offset":4,"total":5,"next":null})),
                ]);
            }
            plan
        }).await;
        assert_eq!(
            client
                .find_archive(marker, refresh)
                .await
                .unwrap()
                .unwrap()
                .id,
            "found"
        );
        assert_eq!(
            client
                .find_archive("Spinitron archive: KPOO:2", false)
                .await
                .unwrap()
                .unwrap()
                .id,
            "tail"
        );
        assert!(client
            .find_archive("Spinitron archive: KALX:3", false)
            .await
            .unwrap()
            .is_none());
        assert_eq!(client.archive_inventory.as_ref().unwrap().len(), 2);
        assert_eq!(requests(server).await.len(), 6);
    }
}

#[tokio::test]
async fn recovery_inventory_repeated_id_does_not_hide_two_matching_playlists() {
    let marker = "Spinitron archive: KALX:1";
    for other_id in ["one", "two"] {
        let (mut client, server) = mock_client(|_| {
            (0..2).map(|_| exchange("GET", "/v1/me/playlists?limit=50&offset=0",
                serde_json::json!({"items":[archive_item("one", marker), archive_item("one", marker),
                    archive_item(other_id, marker)],"offset":0,"total":3,"next":null}))).collect()
        }).await;
        let result = client.find_archive(marker, true).await;
        if other_id == "one" {
            assert_eq!(result.unwrap().unwrap().id, "one");
        } else {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("Multiple playlists"));
        }
        assert_eq!(requests(server).await.len(), 2);
    }
}

#[tokio::test]
async fn recovery_inventory_rejects_conflicting_metadata_for_repeated_id() {
    let marker = "Spinitron archive: KALX:1";
    for field in ["owner", "description", "name"] {
        let mut conflicting = archive_item("same", marker);
        conflicting[field] = if field == "owner" {
            serde_json::json!({"id":"someone-else"})
        } else {
            "Changed".into()
        };
        let (mut client, server) = mock_client(|_| vec![exchange("GET", "/v1/me/playlists?limit=50&offset=0",
            serde_json::json!({"items":[archive_item("same", marker),conflicting],"offset":0,"total":2,"next":null}))]).await;
        client.archive_inventory = Some(Vec::new());
        let error = client.find_archive(marker, true).await.unwrap_err();
        assert!(
            error.to_string().contains("conflicting metadata"),
            "{error}"
        );
        assert!(client.archive_inventory.is_none());
        assert_eq!(requests(server).await.len(), 1);
    }
}

#[tokio::test]
async fn recovery_inventory_rejects_changes_or_failure_during_repeat_confirmation() {
    let marker = "Spinitron archive: KALX:1";
    for change in ["id", "order", "metadata", "failure"] {
        let first = vec![
            archive_item("one", marker),
            archive_item("one", marker),
            archive_item("other", "Other"),
        ];
        let mut changed = first.clone();
        match change {
            "id" => changed[2]["id"] = "new-id".into(),
            "order" => changed.swap(1, 2),
            "metadata" => changed[2]["description"] = "Changed".into(),
            _ => {}
        }
        let (mut client, server) = mock_client(|_| {
            vec![
                exchange(
                    "GET",
                    "/v1/me/playlists?limit=50&offset=0",
                    serde_json::json!({"items":first,"offset":0,"total":3,"next":null}),
                ),
                Exchange {
                    status: if change == "failure" { 403 } else { 200 },
                    ..exchange(
                        "GET",
                        "/v1/me/playlists?limit=50&offset=0",
                        serde_json::json!({"items":changed,"offset":0,"total":3,"next":null}),
                    )
                },
            ]
        })
        .await;
        client.archive_inventory = Some(Vec::new());
        let error = client.find_archive(marker, true).await.unwrap_err();
        assert!(
            error.to_string().contains(if change == "failure" {
                "403"
            } else {
                "changed between scans"
            }),
            "{error}"
        );
        assert!(client.archive_inventory.is_none());
        assert_eq!(requests(server).await.len(), 2);
    }
}

#[tokio::test]
async fn recovery_inventory_confirms_details_once_per_repeated_owned_id() {
    let marker = "Spinitron archive: KALX:1";
    for changed in [false, true] {
        let (mut client, server) = mock_client(|_| {
            let mut summary = archive_item("hidden", marker);
            summary["description"] = Value::Null;
            let mut plan = Vec::new();
            for pass in 0..2 {
                let description = if changed && pass == 1 {
                    "Spinitron archive: KALX:2"
                } else {
                    marker
                };
                plan.extend([
                    exchange(
                        "GET",
                        "/v1/me/playlists?limit=50&offset=0",
                        serde_json::json!({"items":[summary.clone(),summary.clone()],
                            "offset":0,"total":2,"next":null}),
                    ),
                    exchange(
                        "GET",
                        "/v1/playlists/hidden",
                        archive_item("hidden", description),
                    ),
                ]);
            }
            plan
        })
        .await;
        let result = client.find_archive(marker, true).await;
        if changed {
            assert!(result
                .unwrap_err()
                .to_string()
                .contains("changed between scans"));
            assert!(client.archive_inventory.is_none());
        } else {
            assert_eq!(result.unwrap().unwrap().id, "hidden");
        }
        assert_eq!(requests(server).await.len(), 4);
    }
}

#[tokio::test]
async fn recovery_inventory_recovers_missing_middle_row_and_confirms_before_retry() {
    let marker = "Spinitron archive: KALX:23415640";
    for (refresh, desc) in [(false, marker), (true, "different broadcast")] {
        let (mut client, server) = mock_client(|base| {
            let a = archive_item("a", "other");
            let b = archive_item("b", desc);
            let c = archive_item("c", "other");
            vec![
                // Spotify reports three positions on the terminal page but
                // silently omits the middle one. It appears in a smaller slice.
                exchange("GET", "/v1/me/playlists?limit=50&offset=0",
                    serde_json::json!({"items":[a,c],"offset":0,"total":3,"next":null})),
                exchange("GET", "/v1/me/playlists?limit=2&offset=0",
                    serde_json::json!({"items":[a,b],"offset":0,"total":3,"next":format!("{base}/users/test-user/playlists?offset=2&limit=2")})),
                exchange("GET", "/v1/me/playlists?limit=1&offset=2",
                    serde_json::json!({"items":[c],"offset":2,"total":3,"next":null})),
                exchange("GET", "/v1/me/playlists?limit=50&offset=0",
                    serde_json::json!({"items":[a,b,c],"offset":0,"total":3,"next":null})),
            ]
        }).await;
        let found = client.find_archive(marker, refresh).await.unwrap();
        assert_eq!(
            found.as_ref().map(|p| p.id.as_str()),
            if refresh { None } else { Some("b") }
        );
        assert_eq!(requests(server).await.len(), 4);
    }
}

#[tokio::test]
async fn short_nonterminal_page_cannot_discard_an_observed_archive_marker() {
    let marker = "Spinitron archive: KALX:23415640";
    let (mut client, server) = mock_client(|base| vec![
        exchange("GET", "/v1/me/playlists?limit=50&offset=0",
            serde_json::json!({"items":[archive_item("seen",marker)],"offset":0,"total":3,"next":format!("{base}/me/playlists?offset=2")})),
        exchange("GET", "/v1/me/playlists?limit=1&offset=0",
            serde_json::json!({"items":[archive_item("other","other")],"offset":0,"total":3,"next":format!("{base}/me/playlists?offset=1")})),
        exchange("GET", "/v1/me/playlists?limit=1&offset=1",
            serde_json::json!({"items":[archive_item("unrelated","other")],"offset":1,"total":3,"next":format!("{base}/me/playlists?offset=2")})),
    ]).await;
    let error = client.find_archive(marker, true).await.unwrap_err();
    assert!(
        error.to_string().contains("changed while recovering"),
        "{error}"
    );
    assert!(client.archive_inventory.is_none());
    assert_eq!(requests(server).await.len(), 3);
}

#[tokio::test]
async fn recovery_inventory_repeated_ids_do_not_excuse_an_incomplete_scan() {
    let marker = "Spinitron archive: KALX:1";
    let (mut client, server) = mock_client(|base| vec![
        exchange("GET", "/v1/me/playlists?limit=50&offset=0",
            serde_json::json!({"items":[archive_item("one", marker),archive_item("one", marker)],
                "offset":0,"total":3,"next":format!("{base}/me/playlists?limit=50&offset=2")})),
        exchange("GET", "/v1/me/playlists?limit=50&offset=2",
            serde_json::json!({"items":[],"offset":2,"total":3,"next":null})),
    ]).await;
    let error = client.find_archive(marker, false).await.unwrap_err();
    assert!(
        error.to_string().contains("inventory is incomplete"),
        "{error}"
    );
    assert!(client.archive_inventory.is_none());
    assert_eq!(requests(server).await.len(), 2);
}

#[tokio::test]
async fn recovery_inventory_rejects_incomplete_malformed_and_ambiguous_results() {
    let marker = "Spinitron archive: KALX:1";
    let good = serde_json::json!({"items":[], "offset":0, "total":0, "next":null});
    let cases = vec![
        serde_json::json!({"items":[], "offset":0, "total":1, "next":null}),
        serde_json::json!({"items":[], "offset":0, "total":1, "next":"more"}),
        serde_json::json!({"items":[], "offset":1, "total":0, "next":null}),
        serde_json::json!({"items":[], "offset":0, "total":0}),
        serde_json::json!({"items":[], "offset":0, "next":null}),
        serde_json::json!({"items":[null], "offset":0, "total":1, "next":null}),
        serde_json::json!({"items":[{"id":"unknown-owner"}], "offset":0, "total":1, "next":null}),
        serde_json::json!({"items":[archive_item("one", marker),archive_item("two", marker)], "offset":0,"total":2,"next":null}),
    ];
    for bad in cases {
        let (mut client, server) = mock_client(|_| {
            vec![
                exchange("GET", "/v1/me/playlists?limit=50&offset=0", good.clone()),
                exchange("GET", "/v1/me/playlists?limit=50&offset=0", bad),
            ]
        })
        .await;
        assert!(client.find_archive(marker, false).await.unwrap().is_none());
        assert!(client.find_archive(marker, true).await.is_err());
        assert_eq!(requests(server).await.len(), 2);
    }
}

#[tokio::test]
async fn recovery_inventory_ignores_wrong_owners_and_partial_markers() {
    let marker = "Spinitron archive: KALX:1";
    let mut other_owner = archive_item("other-owner", marker);
    other_owner["owner"]["id"] = "someone-else".into();
    let (mut client, server) = mock_client(|_| vec![exchange("GET", "/v1/me/playlists?limit=50&offset=0",
        serde_json::json!({"items":[other_owner, archive_item("other-broadcast", "Spinitron archive: KALX:10")],
            "offset":0, "total":2, "next":null}))]).await;
    assert!(client.find_archive(marker, true).await.unwrap().is_none());
    assert_eq!(requests(server).await.len(), 1);
}

#[tokio::test]
async fn recovery_inventory_inspects_owned_playlists_with_omitted_descriptions() {
    let marker = "Spinitron archive: KALX:1";
    let mut summary = archive_item("hidden", marker);
    summary["description"] = Value::Null;
    let (mut client, server) = mock_client(|_| {
        vec![
            exchange(
                "GET",
                "/v1/me/playlists?limit=50&offset=0",
                serde_json::json!({"items":[summary],"offset":0,"total":1,"next":null}),
            ),
            exchange(
                "GET",
                "/v1/playlists/hidden",
                archive_item("hidden", marker),
            ),
        ]
    })
    .await;
    assert_eq!(
        client.find_archive(marker, true).await.unwrap().unwrap().id,
        "hidden"
    );
    assert_eq!(requests(server).await.len(), 2);
}

#[tokio::test]
async fn recovery_inventory_discards_cached_absence_if_a_later_page_fails() {
    let (mut client, server) = mock_client(|base| {
        vec![
            exchange(
                "GET",
                "/v1/me/playlists?limit=50&offset=0",
                serde_json::json!({"items":[archive_item("other", "Other")],"offset":0,"total":2,
                "next":format!("{base}/me/playlists?limit=50&offset=1")}),
            ),
            Exchange {
                status: 403,
                ..exchange("GET", "/v1/me/playlists?limit=50&offset=1", Value::Null)
            },
        ]
    })
    .await;
    client.archive_inventory = Some(Vec::new());
    assert!(client
        .find_archive("Spinitron archive: KALX:1", true)
        .await
        .is_err());
    assert!(client.archive_inventory.is_none());
    assert_eq!(requests(server).await.len(), 2);
}

#[tokio::test]
async fn archive_rename_writes_only_name_and_does_not_retry_uncertain_write() {
    let (client, server) = mock_client(|_| {
        vec![
            exchange("PUT", "/v1/playlists/p1", Value::Null),
            Exchange {
                status: 502,
                ..exchange("PUT", "/v1/playlists/p2", Value::Null)
            },
        ]
    })
    .await;
    client
        .rename_archive("p1", "KALX - Radio Dunya - 2026-09-09")
        .await
        .unwrap();
    assert!(client
        .rename_archive("p2", "KALX - FREEFORM - 2026-09-09 5:00pm")
        .await
        .is_err());
    let bodies = requests(server).await;
    assert_eq!(
        bodies,
        vec![
            serde_json::json!({"name":"KALX - Radio Dunya - 2026-09-09"}),
            serde_json::json!({"name":"KALX - FREEFORM - 2026-09-09 5:00pm"}),
        ]
    );
}

fn seed_show(client: &mut SpotifyClient, uris: &[String], existing: bool) -> ShowGroup {
    let tracks: Vec<_> = uris
        .iter()
        .enumerate()
        .map(|(i, uri)| {
            let track = Track {
                artist: "Artist".into(),
                song: format!("Song {i}"),
                album: String::new(),
                isrc: None,
                label: None,
                time: None,
            };
            client.track_cache.entries.insert(
                track_search_cache_key(&track),
                CachedTrackEntry {
                    track: (!uri.is_empty()).then(|| SpotifyTrack {
                        id: uri.clone(),
                        uri: uri.clone(),
                        name: track.song.clone(),
                        artists: vec![],
                    }),
                    expires_at: u64::MAX,
                },
            );
            track
        })
        .collect();
    let show = ShowGroup {
        station: "KALX".into(),
        show_name: "Test".into(),
        episodes: vec![ShowEpisode {
            show: Show {
                id: 2,
                additional_ids: Vec::new(),
                title: "Test".into(),
                url: String::new(),
                start_time: String::new(),
                end_time: String::new(),
            },
            tracks,
        }],
    };
    if existing {
        client.playlist_cache.playlists.insert(
            "existing".into(),
            SpotifyPlaylist {
                id: "existing".into(),
                name: show.playlist_name(),
                description: Some("Last updated: 2020-01-01 00:00 UTC".into()),
                uri: "spotify:playlist:existing".into(),
                external_url: None,
                track_count: 42,
            },
        );
    }
    show
}

fn uris(names: &[&str]) -> Vec<String> {
    names
        .iter()
        .map(|name| format!("spotify:track:{name}"))
        .collect()
}

fn search_track() -> Track {
    Track {
        artist: "Test Artist".into(),
        song: "Test Song".into(),
        album: String::new(),
        isrc: None,
        label: None,
        time: None,
    }
}

fn search_exchange(status: u16, reply: Value) -> Exchange {
    let mut response = exchange(
        "GET",
        "/v1/search?q=track%3ATest%20Song%20artist%3ATest%20Artist&type=track&limit=10",
        reply,
    );
    response.status = status;
    response
}

fn search_match() -> Value {
    serde_json::json!({"tracks":{"items":[{
        "id":"matched", "uri":"spotify:track:matched", "name":"Test Song",
        "artists":[{"name":"Test Artist"}]
    }]}})
}

fn recording(id: &str, name: &str, album: &str, date: &str) -> Value {
    serde_json::json!({
        "id":id, "uri":format!("spotify:track:{id}"), "name":name,
        "artists":[{"name":"Test Artist"}],
        "album":{"name":album, "release_date":date}
    })
}

fn chosen_recording(candidates: &[Value], track: &Track) -> String {
    best_search_match(candidates, track, false).unwrap()["id"]
        .as_str()
        .unwrap()
        .to_string()
}

#[test]
fn ranking_prefers_the_source_title_to_unspecified_versions() {
    let candidates = vec![
        recording(
            "remaster",
            "Test Song - 2025 Remaster",
            "Original Album",
            "1970",
        ),
        recording("live", "Test Song (Live)", "Original Album", "1969"),
        recording("original", "Test Song", "Original Album", "1970"),
    ];
    for album in ["", "Original Album"] {
        let track = Track {
            album: album.into(),
            ..search_track()
        };
        assert_eq!(chosen_recording(&candidates, &track), "original");
    }
    let track = Track {
        song: "Test Song - 2025 Remaster".into(),
        ..search_track()
    };
    assert_eq!(chosen_recording(&candidates, &track), "remaster");
    let track = Track {
        song: "Test Song (Live)".into(),
        ..search_track()
    };
    assert_eq!(chosen_recording(&candidates, &track), "live");
}

#[test]
fn ranking_honors_an_explicit_album_edition_even_with_an_added_title_annotation() {
    for suffix in [
        " - 2025 Remaster",
        " (2025 Remaster)",
        " [Mono]",
        " – Live",
        " — Remix",
    ] {
        let edition_album = format!("Original Album{suffix}");
        let candidates = vec![
            recording("original", "Test Song", "Original Album", "1970"),
            recording(
                "edition",
                &format!("Test Song{suffix}"),
                &edition_album,
                "2025",
            ),
        ];
        let track = Track {
            album: edition_album,
            ..search_track()
        };
        assert_eq!(chosen_recording(&candidates, &track), "edition");
    }
    let candidates = vec![
        recording(
            "different-song",
            "Test Song Reprise",
            "Requested Edition",
            "1960",
        ),
        recording("original", "Test Song", "Original Album", "1970"),
    ];
    let track = Track {
        album: "Requested Edition".into(),
        ..search_track()
    };
    assert_eq!(chosen_recording(&candidates, &track), "original");
}

#[test]
fn ranking_does_not_infer_a_requested_version_from_an_undecorated_album_name() {
    let candidates = vec![
        recording(
            "remaster",
            "Test Song - 2025 Remaster",
            "Original Album",
            "1970",
        ),
        recording("original", "Test Song", "Compilation", "1980"),
    ];
    let track = Track {
        album: "Original Album".into(),
        ..search_track()
    };
    assert_eq!(chosen_recording(&candidates, &track), "original");
}

#[test]
fn ranking_uses_album_then_earliest_date_for_equally_matching_titles() {
    let candidates = vec![
        recording("new", "Test Song", "Recent Compilation", "2025-09-22"),
        recording("oldest", "Test Song", "Original Album", "1970"),
        recording("requested", "Test Song", "Broadcast Album", "1985-06"),
    ];
    assert_eq!(chosen_recording(&candidates, &search_track()), "oldest");
    let track = Track {
        album: "Broadcast Album".into(),
        ..search_track()
    };
    assert_eq!(chosen_recording(&candidates, &track), "requested");
}

#[test]
fn ranking_does_not_promote_older_wrong_artists_or_unplayable_tracks() {
    let mut cover = recording("cover", "Test Song", "Broadcast Album", "1960");
    cover["artists"][0]["name"] = "Cover Artist".into();
    let mut unavailable = recording("unavailable", "Test Song", "Broadcast Album", "1970");
    unavailable["is_playable"] = false.into();
    let candidates = vec![
        cover,
        unavailable,
        recording("correct", "Test Song", "Other Album", "2025"),
    ];
    let track = Track {
        album: "Broadcast Album".into(),
        ..search_track()
    };
    assert_eq!(chosen_recording(&candidates, &track), "correct");
}

#[test]
fn ranking_handles_missing_dates_and_preserves_relevance_order_for_ties() {
    let candidates = vec![
        recording("unknown", "Test Song", "Album", ""),
        recording("invalid", "Test Song", "Album", "1960-99-99"),
        recording("first", "  TEST   Song ", "Album", "1970-06"),
        recording("second", "Test Song", "Album", "1970-06-01"),
        recording("later", "Test Song", "Album", "1970-07-01"),
    ];
    assert_eq!(chosen_recording(&candidates, &search_track()), "first");
    assert_eq!(
        chosen_recording(&candidates[..2], &search_track()),
        "unknown"
    );
}

#[test]
fn ranking_keeps_spotify_fallback_when_no_confident_metadata_match_exists() {
    // Avoid dropping music solely because the original mastering is unavailable.
    let candidates = vec![
        recording("first", "Test Song - 2025 Remaster", "Album", "2025"),
        recording("second", "Test Song - 1990 Remaster", "Album", "1990"),
    ];
    assert_eq!(chosen_recording(&candidates, &search_track()), "first");
    assert!(best_search_match(&[], &search_track(), false).is_none());
}

#[tokio::test]
async fn search_ranks_one_response_and_caches_album_specific_choices() {
    let choices = serde_json::json!({"tracks":{"items":[
        recording("edition", "Test Song - 2025 Remaster", "Original Album (2025 Remaster)", "2025"),
        recording("original", "Test Song", "Original Album", "1970")
    ]}});
    let (mut client, server) = mock_client(|_| {
        vec![
            search_exchange(200, choices.clone()),
            search_exchange(200, choices),
        ]
    })
    .await;
    // Simulate the legacy 14-day cache entry that must no longer decide a match.
    client.track_cache.entries.insert(
        search_track().cache_key(),
        CachedTrackEntry {
            track: Some(SpotifyTrack {
                id: "old-result".into(),
                name: "Test Song - Remaster".into(),
                uri: "spotify:track:old-result".into(),
                artists: vec![],
            }),
            expires_at: u64::MAX,
        },
    );
    let edition = Track {
        album: "Original Album (2025 Remaster)".into(),
        ..search_track()
    };
    for (track, expected) in [(search_track(), "original"), (edition, "edition")] {
        for expected_call in [true, false] {
            let (found, made_call) = client.search_track_with_cache_info(&track).await.unwrap();
            assert_eq!(found.unwrap().id, expected);
            assert_eq!(made_call, expected_call);
        }
    }
    assert_eq!(requests(server).await.len(), 2);
}

#[test]
fn search_queries_preserve_short_metadata_and_bound_long_unicode_fields() {
    let ordinary = search_track();
    assert_eq!(
        search_query(&ordinary),
        ("track:Test Song artist:Test Artist".into(), false)
    );
    let mut boundary = ordinary.clone();
    boundary.song = "A".repeat(225);
    assert_eq!(search_query(&boundary).0.len(), 250);
    assert!(!search_query(&boundary).1);
    boundary.song.push('A');
    assert!(search_query(&boundary).1);

    for (song, artist) in [
        ("Medley / ".repeat(50), "Various Artists".into()),
        ("音楽🎷 ".repeat(80), "Zurnacı Emin".into()),
        ("Test Song".into(), "Å🎸".repeat(80)),
        ("音楽".repeat(100), "演奏者".repeat(100)),
    ] {
        let track = Track {
            song,
            artist,
            ..ordinary.clone()
        };
        let (query, shortened) = search_query(&track);
        assert!(shortened);
        assert!(query.len() <= 250);
        let (title, artist) = query
            .strip_prefix("track:")
            .unwrap()
            .split_once(" artist:")
            .unwrap();
        assert!(!title.is_empty() && !artist.is_empty());
        assert!(track.song.starts_with(title));
        assert!(track.artist.starts_with(artist));
        if track.artist.len() < 100 {
            assert_eq!(artist, track.artist);
        }
    }
}

#[tokio::test]
async fn long_search_checks_full_metadata_before_accepting_a_candidate() {
    let track = Track {
        song: "A".repeat(300),
        ..search_track()
    };
    let query = format!("track:{} artist:Test Artist", "A".repeat(225));
    let path = format!(
        "/v1/search?q={}&type=track&limit=10",
        urlencoding::encode(&query)
    );
    let (mut client, server) = mock_client(|_| vec![exchange("GET", &path,
        serde_json::json!({"tracks":{"items":[
            {"id":"wrong-title", "uri":"spotify:track:wrong-title", "name":"A".repeat(225), "artists":[{"name":"Test Artist"}]},
            {"id":"wrong-artist", "uri":"spotify:track:wrong-artist", "name":track.song, "artists":[{"name":"Someone Else"}]},
            {"id":"correct", "uri":"spotify:track:correct", "name":track.song, "artists":[{"name":"Test Artist"}]}
        ]}})
    )]).await;
    let (found, called) = client.search_track_with_cache_info(&track).await.unwrap();
    assert!(called);
    assert_eq!(found.unwrap().uri, "spotify:track:correct");
    assert!(client
        .track_cache
        .entries
        .contains_key(&track_search_cache_key(&track)));
    let (cached, called) = client.search_track_with_cache_info(&track).await.unwrap();
    assert!(!called);
    assert_eq!(cached.unwrap().uri, "spotify:track:correct");
    assert_eq!(requests(server).await.len(), 1);
}

#[test]
fn shortened_artist_queries_still_require_the_full_title_and_artist() {
    let track = Track {
        song: "Test".into(),
        artist: "Artist".repeat(50),
        ..search_track()
    };
    let mut candidate = serde_json::json!({"name":"Testimony", "artists":[{"name":track.artist}]});
    assert!(!matches_full_metadata(&candidate, &track));
    candidate["name"] = "Test".into();
    assert!(matches_full_metadata(&candidate, &track));
    candidate["artists"][0]["name"] = "Artist".into();
    assert!(!matches_full_metadata(&candidate, &track));

    let truncated = Track {
        song: "A".repeat(255),
        ..search_track()
    };
    let extended = serde_json::json!({"name":"A".repeat(300), "artists":[{"name":"Test Artist"}]});
    assert!(matches_full_metadata(&extended, &truncated));
}

#[tokio::test]
async fn long_search_does_not_add_a_similar_but_different_recording() {
    let track = Track {
        song: "A".repeat(300),
        ..search_track()
    };
    let query = format!("track:{} artist:Test Artist", "A".repeat(225));
    let path = format!(
        "/v1/search?q={}&type=track&limit=10",
        urlencoding::encode(&query)
    );
    let (mut client, server) = mock_client(|_| vec![exchange("GET", &path,
        serde_json::json!({"tracks":{"items":[
            {"id":"wrong", "uri":"spotify:track:wrong", "name":"A".repeat(225), "artists":[{"name":"Test Artist"}]}
        ]}})
    )]).await;
    let (found, called) = client.search_track_with_cache_info(&track).await.unwrap();
    assert!(called);
    assert!(found.is_none());
    assert_eq!(requests(server).await.len(), 1);
}

#[tokio::test]
async fn search_recovers_after_more_than_the_previous_three_attempts() {
    let (mut client, server) = mock_client(|_| {
        let mut replies: Vec<_> = (0..3).map(|_| search_exchange(502, Value::Null)).collect();
        replies.push(search_exchange(200, search_match()));
        replies
    })
    .await;
    let started = std::time::Instant::now();
    let (found, called) = client
        .search_track_with_cache_info(&search_track())
        .await
        .unwrap();
    assert!(called);
    assert_eq!(found.unwrap().uri, "spotify:track:matched");
    assert!(started.elapsed() >= std::time::Duration::from_secs(17));
    assert_eq!(requests(server).await.len(), 4);
}

#[tokio::test]
async fn search_recovers_from_502_and_caches_the_successful_match() {
    let (mut client, server) = mock_client(|_| vec![
        search_exchange(502, serde_json::json!({"error":{"message":"An unexpected error occurred. Please try again later."}})),
        search_exchange(200, search_match()),
    ]).await;
    let started = std::time::Instant::now();
    let (found, called) = client
        .search_track_with_cache_info(&search_track())
        .await
        .unwrap();
    assert!(called);
    assert_eq!(found.unwrap().uri, "spotify:track:matched");
    assert!(started.elapsed() >= std::time::Duration::from_secs(2));
    let (cached, called) = client
        .search_track_with_cache_info(&search_track())
        .await
        .unwrap();
    assert!(!called);
    assert_eq!(cached.unwrap().uri, "spotify:track:matched");
    assert_eq!(requests(server).await.len(), 2);
}

#[tokio::test]
async fn exhausted_search_retries_are_bounded_and_do_not_poison_the_cache() {
    let (mut client, server) = mock_client(|_| {
        let mut replies: Vec<_> = (0..5)
            .map(|_| {
                search_exchange(
                    502,
                    serde_json::json!({"error":{"message":"Temporary failure"}}),
                )
            })
            .collect();
        replies.push(search_exchange(200, search_match()));
        replies
    })
    .await;
    let error = client
        .search_track_with_cache_info(&search_track())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("HTTP 502"));
    assert!(client.track_cache.entries.is_empty());
    let (found, called) = client
        .search_track_with_cache_info(&search_track())
        .await
        .unwrap();
    assert!(called);
    assert_eq!(found.unwrap().uri, "spotify:track:matched");
    assert_eq!(requests(server).await.len(), 6);
}

#[tokio::test]
async fn search_honors_short_retry_after_and_stops_for_long_cooldowns() {
    for (delay, retries) in [("2", true), ("8128", false)] {
        let (mut client, server) = mock_client(|_| {
            let mut limited =
                search_exchange(429, serde_json::json!({"error":{"message":"Rate limited"}}));
            limited.headers.push(("Retry-After", delay));
            let mut replies = vec![limited];
            if retries {
                replies.push(search_exchange(200, search_match()));
            }
            replies
        })
        .await;
        let started = std::time::Instant::now();
        let result = client.search_track_with_cache_info(&search_track()).await;
        if retries {
            assert!(result.is_ok());
            assert!(started.elapsed() >= std::time::Duration::from_secs(2));
        } else {
            assert!(result.unwrap_err().to_string().contains("HTTP 429"));
            assert!(client.track_cache.entries.is_empty());
        }
        assert_eq!(requests(server).await.len(), if retries { 2 } else { 1 });
    }
}

#[tokio::test]
async fn search_does_not_retry_permanent_errors_or_cache_malformed_results() {
    for status in [200, 400, 401, 403] {
        let (mut client, server) = mock_client(|_| {
            vec![search_exchange(
                status,
                serde_json::json!({"error":{"message":"Invalid request"}}),
            )]
        })
        .await;
        assert!(client
            .search_track_with_cache_info(&search_track())
            .await
            .is_err());
        assert!(client.track_cache.entries.is_empty());
        assert_eq!(requests(server).await.len(), 1);
    }
}

#[tokio::test]
async fn search_still_caches_genuine_no_match_results() {
    let (mut client, server) = mock_client(|_| {
        vec![search_exchange(
            200,
            serde_json::json!({"tracks":{"items":[]}}),
        )]
    })
    .await;
    for expected_call in [true, false] {
        let (found, called) = client
            .search_track_with_cache_info(&search_track())
            .await
            .unwrap();
        assert!(found.is_none());
        assert_eq!(called, expected_call);
    }
    assert_eq!(requests(server).await.len(), 1);
}

#[tokio::test]
async fn archive_rejections_keep_the_error_reason_without_echoing_credentials() {
    let (mut client, server) = mock_client(|_| {
        vec![Exchange {
            method: "POST",
            path: "/v1/me/playlists".into(),
            status: 400,
            headers: vec![],
            reply: serde_json::json!({
                "error":{"status":400,"message":"Invalid description test-token\n"},
                "access_token":"other-secret-that-must-not-be-logged"
            }),
        }]
    })
    .await;
    let error = client
        .create_archive("Archive", "Description")
        .await
        .unwrap_err();
    assert!(error.is::<CreationRejected>());
    let message = error.to_string();
    assert!(message.contains("HTTP 400"));
    assert!(message.contains("Invalid description [REDACTED]"));
    assert!(!message.contains("test-token"));
    assert!(!message.contains("other-secret"));
    assert!(!message.contains('\n'));
    assert_eq!(requests(server).await.len(), 1);
}

#[tokio::test]
async fn server_and_timeout_responses_do_not_allow_repeating_a_creation() {
    for status in [408, 500, 502, 503] {
        let (mut client, server) = mock_client(|_| {
            vec![Exchange {
                method: "POST",
                path: "/v1/me/playlists".into(),
                status,
                headers: vec![],
                reply: serde_json::json!({"error":{"message":"Temporary failure"}}),
            }]
        })
        .await;
        let error = client
            .create_archive("Archive", "Description")
            .await
            .unwrap_err();
        assert!(!error.is::<CreationRejected>());
        assert_eq!(requests(server).await.len(), 1);
    }
}

#[tokio::test]
async fn identical_paginated_contents_do_not_write_or_change_the_date() {
    let contents = uris(&["a", "b", "a"]);
    let (mut client, server) = mock_client(|base| {
        vec![
            exchange(
                "GET",
                "/v1/playlists/existing/tracks?limit=100",
                track_page(&contents[..2], Some(format!("{base}/page2"))),
            ),
            exchange("GET", "/v1/page2", track_page(&contents[2..], None)),
        ]
    })
    .await;
    let show = seed_show(&mut client, &contents, true);
    let before = serde_json::to_value(&client.playlist_cache).unwrap();
    let result = client
        .create_or_update_show_playlist(&show)
        .await
        .unwrap()
        .unwrap();
    let PlaylistUpdate::Unchanged(playlist) = result else {
        panic!("Expected unchanged contents")
    };
    assert_eq!(
        playlist.description.as_deref(),
        Some("Last updated: 2020-01-01 00:00 UTC")
    );
    assert_eq!(
        serde_json::to_value(&client.playlist_cache).unwrap(),
        before
    );
    assert_eq!(requests(server).await, vec![Value::Null, Value::Null]);
}

#[tokio::test]
async fn additions_removals_reordering_and_duplicate_counts_trigger_updates() {
    for (current, desired) in [
        (uris(&["a"]), uris(&["a", "b"])),
        (uris(&["a", "b"]), uris(&["a"])),
        (uris(&["a", "b"]), uris(&["b", "a"])),
        (uris(&["a", "b", "a"]), uris(&["a", "b"])),
        (vec![], uris(&["a"])),
    ] {
        let (mut client, server) = mock_client(|_| {
            let mut plan = vec![exchange(
                "GET",
                "/v1/playlists/existing/tracks?limit=100",
                track_page(&current, None),
            )];
            if !current.is_empty() {
                plan.push(exchange(
                    "DELETE",
                    "/v1/playlists/existing/tracks",
                    serde_json::json!({}),
                ));
            }
            plan.push(exchange(
                "POST",
                "/v1/playlists/existing/tracks",
                serde_json::json!({}),
            ));
            plan.push(exchange(
                "PUT",
                "/v1/playlists/existing",
                serde_json::json!({}),
            ));
            plan
        })
        .await;
        let show = seed_show(&mut client, &desired, true);
        let result = client
            .create_or_update_show_playlist(&show)
            .await
            .unwrap()
            .unwrap();
        let PlaylistUpdate::Updated(playlist) = result else {
            panic!("Expected changed contents")
        };
        let bodies = requests(server).await;
        assert_eq!(
            bodies[bodies.len() - 2],
            serde_json::json!({"uris":desired})
        );
        assert_eq!(
            bodies.last().unwrap()["description"],
            playlist.description.clone().unwrap()
        );
        assert!(playlist
            .description
            .as_ref()
            .unwrap()
            .contains("Latest ID: 2 Last updated:"));
        assert!(!playlist
            .description
            .as_ref()
            .unwrap()
            .contains("2020-01-01"));
        assert_eq!(playlist.track_count, desired.len() as u32);
        assert_eq!(
            client.playlist_cache.playlists["existing"].description,
            playlist.description
        );
    }
}

#[tokio::test]
async fn compares_tracks_beyond_the_first_hundred_and_writes_in_batches() {
    let current: Vec<_> = (0..101).map(|i| format!("spotify:track:{i}")).collect();
    let mut desired = current.clone();
    desired[100] = "spotify:track:new".into();
    let (mut client, server) = mock_client(|base| {
        vec![
            exchange(
                "GET",
                "/v1/playlists/existing/tracks?limit=100",
                track_page(&current[..100], Some(format!("{base}/page2"))),
            ),
            exchange("GET", "/v1/page2", track_page(&current[100..], None)),
            exchange(
                "DELETE",
                "/v1/playlists/existing/tracks",
                serde_json::json!({}),
            ),
            exchange(
                "DELETE",
                "/v1/playlists/existing/tracks",
                serde_json::json!({}),
            ),
            exchange(
                "POST",
                "/v1/playlists/existing/tracks",
                serde_json::json!({}),
            ),
            exchange(
                "POST",
                "/v1/playlists/existing/tracks",
                serde_json::json!({}),
            ),
            exchange("PUT", "/v1/playlists/existing", serde_json::json!({})),
        ]
    })
    .await;
    let show = seed_show(&mut client, &desired, true);
    assert!(matches!(
        client.create_or_update_show_playlist(&show).await.unwrap(),
        Some(PlaylistUpdate::Updated(_))
    ));
    let bodies = requests(server).await;
    assert_eq!(bodies[4], serde_json::json!({"uris":desired[..100]}));
    assert_eq!(bodies[5], serde_json::json!({"uris":desired[100..]}));
}

#[tokio::test]
async fn incomplete_or_failed_playlist_reads_never_write() {
    for (status, reply) in [
        (500, serde_json::json!({"error":"unavailable"})),
        (200, serde_json::json!({"next":null})),
        (
            200,
            serde_json::json!({"items":[{"track":null}],"next":null}),
        ),
        (200, serde_json::json!({"items":[]})),
    ] {
        let (mut client, server) = mock_client(|base| {
            vec![
                exchange(
                    "GET",
                    "/v1/playlists/existing/tracks?limit=100",
                    track_page(&uris(&["a"]), Some(format!("{base}/page2"))),
                ),
                Exchange {
                    method: "GET",
                    path: "/v1/page2".into(),
                    status,
                    reply,
                    headers: vec![],
                },
            ]
        })
        .await;
        let show = seed_show(&mut client, &uris(&["a", "b"]), true);
        let before = serde_json::to_value(&client.playlist_cache).unwrap();
        assert!(client.create_or_update_show_playlist(&show).await.is_err());
        assert_eq!(
            serde_json::to_value(&client.playlist_cache).unwrap(),
            before
        );
        assert_eq!(requests(server).await, vec![Value::Null, Value::Null]);
    }
}

#[tokio::test]
async fn zero_matches_never_clear_or_create_a_playlist() {
    for existing in [true, false] {
        let mut client = super::tests::offline_client();
        let show = seed_show(&mut client, &[String::new()], existing);
        let before = serde_json::to_value(&client.playlist_cache).unwrap();
        let error = client
            .create_or_update_show_playlist(&show)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("No Spotify tracks matched"));
        assert_eq!(
            serde_json::to_value(&client.playlist_cache).unwrap(),
            before
        );
    }
}

#[tokio::test]
async fn new_playlists_still_get_created_with_the_matched_track_count() {
    let contents = uris(&["a", "b"]);
    let (mut client, server) = mock_client(|_| {
        vec![
            exchange(
                "POST",
                "/v1/me/playlists",
                serde_json::json!({"id":"new","name":"KALX - Test"}),
            ),
            exchange("POST", "/v1/playlists/new/tracks", serde_json::json!({})),
        ]
    })
    .await;
    let mut scraped = contents.clone();
    scraped.push(String::new()); // An unmatched source song does not inflate the count.
    let show = seed_show(&mut client, &scraped, false);
    let result = client
        .create_or_update_show_playlist(&show)
        .await
        .unwrap()
        .unwrap();
    let PlaylistUpdate::Created(playlist) = result else {
        panic!("Expected a new playlist")
    };
    assert_eq!(playlist.track_count, 2);
    let bodies = requests(server).await;
    assert_eq!(bodies[0]["name"], "KALX - Test");
    assert_eq!(bodies[1], serde_json::json!({"uris":contents}));
}

#[tokio::test]
async fn failed_recovery_inventory_is_cached_as_an_error_until_explicit_refresh() {
    let (mut client, server) = mock_client(|_| {
        vec![
            exchange(
                "GET",
                "/v1/me/playlists?limit=50&offset=0",
                serde_json::json!({"items": [], "offset": 0, "total": 1, "next": null}),
            ),
            exchange(
                "GET",
                "/v1/me/playlists?limit=50&offset=0",
                serde_json::json!({"items": [], "offset": 0, "total": 0, "next": null}),
            ),
        ]
    })
    .await;
    assert!(client
        .find_archive("Spinitron archive: KALX:1", false)
        .await
        .is_err());
    assert!(client
        .find_archive("Spinitron archive: KALX:2", false)
        .await
        .unwrap_err()
        .to_string()
        .contains("failed earlier"));
    assert!(client.archive_inventory.is_none());
    assert!(client
        .find_archive("Spinitron archive: KALX:1", true)
        .await
        .unwrap()
        .is_none());
    assert!(client.archive_inventory_error.is_none());
    assert_eq!(requests(server).await.len(), 2);
}

#[tokio::test]
async fn source_recording_beats_cached_album_match() {
    let old = search_track();
    let song = Track {
        isrc: Some("GBR8R2600203".into()),
        ..old.clone()
    };
    let (mut client, server) = mock_client(|_| {
        vec![exchange(
            "GET",
            "/v1/search?q=isrc%3AGBR8R2600203&type=track&limit=10",
            serde_json::json!({"tracks":{"items":[
                {"uri":"spotify:track:wrong","external_ids":{"isrc":"GBR8R2600294"}},
                {"uri":"spotify:track:right","id":"right","external_ids":{"isrc":"GBR8R2600203"}}
            ]}}),
        )]
    })
    .await;
    client.track_cache.entries.insert(
        track_search_cache_key(&old),
        CachedTrackEntry {
            track: None,
            expires_at: u64::MAX,
        },
    );
    for expected_call in [true, false] {
        let (matched, called) = client.search_track_with_cache_info(&song).await.unwrap();
        assert_eq!(matched.unwrap().id, "right");
        assert_eq!(called, expected_call);
    }
    assert_eq!(requests(server).await.len(), 1);
}

#[tokio::test]
async fn changed_ids_require_a_link_or_a_matching_recording_code() {
    const OLD: &str = "spotify:track:1FctCxuCttff0Du3Ewk0w7";
    const NEW: &str = "spotify:track:6Kr8cT7pc2YFYnYd2Zev8h";
    let (client, server) = mock_client(|_| {
        vec![
            exchange(
                "GET",
                "/v1/tracks/1FctCxuCttff0Du3Ewk0w7",
                serde_json::json!({"uri":OLD,"external_ids":{"isrc":"GBR8R2600294"}}),
            ),
            exchange(
                "GET",
                "/v1/tracks/1FctCxuCttff0Du3Ewk0w7",
                serde_json::json!({"uri":OLD,"external_ids":{"isrc":"GBR8R2600294"}}),
            ),
        ]
    })
    .await;
    let mut item = PlaylistTrack {
        uri: NEW.into(),
        isrc: Some("GBR8R2600203".into()),
        linked_from: None,
    };
    assert!(client
        .recording_matches(&item, OLD, Some("GBR8R2600203"))
        .await
        .unwrap());
    assert!(!client
        .recording_matches(&item, OLD, Some("GBR8R2600294"))
        .await
        .unwrap());
    // A historic draft without station metadata must verify the original ID.
    assert!(!client.recording_matches(&item, OLD, None).await.unwrap());
    item.isrc = Some("GBR8R2600294".into());
    assert!(client.recording_matches(&item, OLD, None).await.unwrap());
    item.isrc = None;
    item.linked_from = Some(OLD.into());
    assert!(client.recording_matches(&item, OLD, None).await.unwrap());
    assert_eq!(requests(server).await.len(), 2);
}

#[tokio::test]
async fn archive_checks_recording_codes_at_their_saved_positions() {
    let expected = "spotify:track:original";
    let available = "spotify:track:replacement";
    let entry: Entry = serde_json::from_value(serde_json::json!({
        "station":"KALX", "state":"filling", "desired_uris":[expected, expected],
        "source_isrcs":{"1":"GBR8R2600203","2":"GBR8R2600294"}, "listing":{}
    }))
    .unwrap();
    // Duplicates of the same URI can stand for two different source spins.
    // Only the first substitution has the right recording code.
    let item =
        serde_json::json!({"track":{"uri":available,"external_ids":{"isrc":"GBR8R2600203"}}});
    let (client, server) = mock_client(|_| {
        vec![exchange(
            "GET",
            "/v1/playlists/draft/tracks?limit=100",
            serde_json::json!({"items":[item,item],"next":null}),
        )]
    })
    .await;
    assert_eq!(
        client.comparable_uris("draft", &entry).await.unwrap(),
        [expected, available]
    );
    requests(server).await;
}
