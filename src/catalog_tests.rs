use super::*;
use std::cell::{Cell, RefCell};
use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;

#[derive(Default)]
struct FakeSpotify {
    playlists: RefCell<BTreeMap<String, (RemotePlaylist, Vec<String>)>>,
    library: RefCell<HashSet<String>>,
    creates: usize,
    fills: Cell<usize>,
    renames: Cell<usize>,
    uncertain_rename: Cell<bool>,
    fail_fill: Cell<bool>,
    readback_override: Option<Vec<String>>,
    uncertain_create: bool,
    reject_create: bool,
    no_matches: bool,
    fail_resolve: bool,
    fail_inventory: bool,
    fresh_inventories: usize,
    inventories: usize,
    journal_path: Option<PathBuf>,
}

impl ArchiveSpotify for FakeSpotify {
    fn owner_id(&self) -> &str {
        "owner"
    }
    async fn resolve(&mut self, tracks: &[Track]) -> Result<ResolvedTracks> {
        if self.fail_resolve {
            bail!("Spotify search failed (HTTP 503)");
        }
        if self.no_matches {
            return Ok(ResolvedTracks::default());
        }
        Ok(ResolvedTracks {
            source_isrcs: BTreeMap::new(),
            uris: tracks
                .iter()
                .map(|t| format!("spotify:track:{}", t.song))
                .collect(),
        })
    }
    async fn find_archive(
        &mut self,
        marker: &str,
        refresh: bool,
    ) -> Result<Option<RemotePlaylist>> {
        self.inventories += 1;
        if refresh {
            self.fresh_inventories += 1;
        }
        if self.fail_inventory {
            bail!("Inventory unavailable");
        }
        let playlists = self.playlists.borrow();
        let matches: Vec<_> = playlists
            .values()
            .filter(|(p, _)| p.matches_marker(marker))
            .collect();
        if matches.len() > 1 {
            bail!("Multiple archive markers");
        }
        Ok(matches.first().map(|(p, _)| p.clone()))
    }
    async fn create_archive(&mut self, name: &str, description: &str) -> Result<RemotePlaylist> {
        if let Some(path) = &self.journal_path {
            let journal: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            let key = description
                .split(" | ")
                .next()
                .unwrap()
                .strip_prefix("Spinitron archive: ")
                .unwrap();
            assert_eq!(journal["records"][key]["entry"]["state"], "creating");
            assert!(journal["records"][key]["entry"]
                .get("playlist_id")
                .is_none());
        }
        self.creates += 1;
        if description.contains(['\n', '\r']) {
            return Err(CreationRejected(
                "Spotify rejects multiline descriptions (HTTP 400)".into(),
            )
            .into());
        }
        if self.reject_create {
            self.reject_create = false;
            return Err(
                CreationRejected("Spotify rejected the description (HTTP 400)".into()).into(),
            );
        }
        let p = RemotePlaylist {
            id: format!("p{}", self.creates),
            owner_id: "owner".into(),
            name: name.into(),
            description: description.into(),
        };
        self.playlists
            .borrow_mut()
            .insert(p.id.clone(), (p.clone(), Vec::new()));
        self.library.borrow_mut().insert(p.id.clone());
        if self.uncertain_create {
            self.uncertain_create = false;
            bail!("Connection lost after creation");
        }
        Ok(p)
    }
    async fn replace_draft(&self, id: &str, uris: &[String]) -> Result<()> {
        if let Some(path) = &self.journal_path {
            let journal: Value = serde_json::from_slice(&fs::read(path).unwrap()).unwrap();
            assert!(journal["records"]
                .as_object()
                .unwrap()
                .values()
                .any(|r| r["entry"]["state"] == "filling" && r["entry"]["playlist_id"] == id));
        }
        self.fills.set(self.fills.get() + 1);
        self.playlists.borrow_mut().get_mut(id).unwrap().1 = uris.to_vec();
        if self.fail_fill.replace(false) {
            self.playlists
                .borrow_mut()
                .get_mut(id)
                .unwrap()
                .1
                .truncate(1);
            bail!("Second batch failed");
        }
        Ok(())
    }
    async fn inspect(&self, id: &str) -> Result<RemotePlaylist> {
        Ok(self.playlists.borrow()[id].0.clone())
    }
    async fn rename_archive(&self, id: &str, name: &str) -> Result<()> {
        self.renames.set(self.renames.get() + 1);
        self.playlists.borrow_mut().get_mut(id).unwrap().0.name = name.into();
        if self.uncertain_rename.replace(false) {
            bail!("Lost rename response");
        }
        Ok(())
    }
    async fn comparable_uris(&self, id: &str, _entry: &Entry) -> Result<Vec<String>> {
        self.track_uris(id).await
    }
    async fn preview(&self, _: &str) -> Result<Value> {
        Ok(serde_json::json!([]))
    }
}

impl FakeSpotify {
    async fn track_uris(&self, id: &str) -> Result<Vec<String>> {
        if let Some(uris) = &self.readback_override {
            return Ok(uris.clone());
        }
        Ok(self.playlists.borrow()[id].1.clone())
    }
}

struct Fixture {
    root: PathBuf,
    catalog: Catalog,
}
impl Fixture {
    fn new() -> Self {
        let root =
            std::env::temp_dir().join(format!("spinitron-catalog-test-{}", uuid::Uuid::new_v4()));
        fs::create_dir(&root).unwrap();
        let mut fixture = Self {
            root,
            catalog: Catalog {
                version: 1,
                journal: None,
                entries: BTreeMap::new(),
            },
        };
        fixture.catalog.save(&fixture.path()).unwrap();
        fixture.reload();
        fixture
    }
    fn reload(&mut self) {
        self.catalog = Catalog::load(&self.path()).unwrap();
        self.catalog
            .attach_journal(
                &self.path(),
                CreationJournal::for_test(&self.root.join("journal.json"), "owner"),
            )
            .unwrap();
    }
    fn path(&self) -> PathBuf {
        self.root.join("catalog.json")
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn show(id: u64) -> Show {
    Show {
        id,
        additional_ids: Vec::new(),
        title: "Don't Stop — 音楽".into(),
        url: format!("https://spinitron.com/KALX/pl/{id}"),
        start_time: "2026-01-01T12:00:00-0800".into(),
        end_time: "2026-01-01T14:00:00-0800".into(),
    }
}
fn tracks() -> Vec<Track> {
    ["first", "second", "first"]
        .into_iter()
        .map(|song| Track {
            artist: "Artist".into(),
            song: song.into(),
            album: String::new(),
            isrc: None,
            label: None,
            time: None,
        })
        .collect()
}

#[tokio::test]
async fn names_only_add_times_for_collisions_and_rename_earlier_broadcasts_once() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    let mut first = show(1);
    first.title = "FREEFORM".into();
    first.start_time = "2026-01-01T00:00:00-0800".into();
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &first, &tracks())
        .await
        .unwrap();
    assert_eq!(
        spotify.inspect("p1").await.unwrap().name,
        "KALX - FREEFORM - 2026-01-01"
    );
    let before = f.catalog.entries["KALX:1"].clone();
    // Unsaved and saved copies retain their membership across name changes.
    spotify.library.borrow_mut().remove("p1");
    let mut second = first.clone();
    second.id = 2;
    second.start_time = "2026-01-01T17:00:00-0800".into();
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &second, &tracks())
        .await
        .unwrap();
    assert_eq!(
        spotify.inspect("p2").await.unwrap().name,
        "KALX - FREEFORM - 2026-01-01 5:00pm"
    );
    let pause = std::time::Duration::ZERO;
    assert_eq!(
        f.catalog
            .sync_archive_names(&f.path(), &spotify, 40, pause)
            .await
            .unwrap(),
        1
    );
    assert_eq!(
        spotify.inspect("p1").await.unwrap().name,
        "KALX - FREEFORM - 2026-01-01 12:00am"
    );
    assert_eq!(
        f.catalog
            .sync_archive_names(&f.path(), &spotify, 40, pause)
            .await
            .unwrap(),
        0
    );
    let mut after = f.catalog.entries["KALX:1"].clone();
    after.listing["name"] = before.listing["name"].clone();
    assert_eq!(
        serde_json::to_value(after).unwrap(),
        serde_json::to_value(before).unwrap()
    );
    assert_eq!(
        spotify.track_uris("p1").await.unwrap(),
        spotify.track_uris("p2").await.unwrap()
    );
    assert!(!spotify.library.borrow().contains("p1"));
    assert!(spotify.library.borrow().contains("p2"));
    assert_eq!(
        (spotify.creates, spotify.fills.get(), spotify.renames.get()),
        (2, 2, 1)
    );
    assert_eq!(
        f.catalog.listings().unwrap()[0]["display_name"],
        "KALX - FREEFORM - 2026-01-01 12:00am"
    );
}

#[tokio::test]
async fn names_preserve_suffix_and_unicode_and_disambiguate_dst_and_truncation() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    let title = "音楽".repeat(100);
    for (id, start, ending) in [
        (1, "2025-11-02T01:00:00-0700", "A"),
        (2, "2025-11-02T01:00:00-0800", "B"),
        (3, "2025-11-02T01:00:00-0800", "C"),
        (4, "2025-11-03T12:00:00-0800", "D"),
    ] {
        let mut broadcast = show(id);
        broadcast.title = format!("{title}{ending}");
        broadcast.start_time = start.into();
        f.catalog
            .archive(&f.path(), &mut spotify, "KALX", &broadcast, &tracks())
            .await
            .unwrap();
    }
    let names = f.catalog.archive_names().unwrap();
    assert!(names["KALX:1"].ends_with(" - 2025-11-02 1:00am -0700"));
    assert!(names["KALX:2"].ends_with(" - 2025-11-02 1:00am -0800 [KALX:2]"));
    assert!(names["KALX:3"].ends_with(" - 2025-11-02 1:00am -0800 [KALX:3]"));
    assert!(names["KALX:4"].ends_with(" - 2025-11-03"));
    assert!(names
        .values()
        .all(|n| n.chars().count() <= 100 && n.contains("音楽")));
    assert_eq!(names.values().collect::<HashSet<_>>().len(), 4);
}

#[tokio::test]
async fn name_migration_is_bounded_reconciles_lost_response_and_preserves_custom_names() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    for id in [1, 2] {
        f.catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(id), &tracks())
            .await
            .unwrap();
        let old = format!("KALX - 2026-01-01 12:00 - Old title {id}");
        f.catalog
            .entries
            .get_mut(&format!("KALX:{id}"))
            .unwrap()
            .listing["name"] = old.clone().into();
        spotify
            .playlists
            .borrow_mut()
            .get_mut(&format!("p{id}"))
            .unwrap()
            .0
            .name = old;
    }
    f.catalog.save(&f.path()).unwrap();
    spotify.uncertain_rename.set(true);
    let pause = std::time::Duration::ZERO;
    assert!(f
        .catalog
        .sync_archive_names(&f.path(), &spotify, 1, pause)
        .await
        .is_err());
    f.reload();
    assert_eq!(
        f.catalog
            .sync_archive_names(&f.path(), &spotify, 1, pause)
            .await
            .unwrap(),
        1
    );
    assert_eq!(spotify.renames.get(), 1); // Lost response is recovered without another PUT.
    spotify.playlists.borrow_mut().get_mut("p2").unwrap().0.name = "My custom title".into();
    assert!(f
        .catalog
        .sync_archive_names(&f.path(), &spotify, 40, pause)
        .await
        .unwrap_err()
        .to_string()
        .contains("outside the catalog"));
    assert_eq!(spotify.renames.get(), 1);
    spotify
        .playlists
        .borrow_mut()
        .get_mut("p2")
        .unwrap()
        .0
        .owner_id = "someone-else".into();
    assert!(f
        .catalog
        .sync_archive_names(&f.path(), &spotify, 40, pause)
        .await
        .unwrap_err()
        .to_string()
        .contains("owner"));
}

#[tokio::test]
async fn broadcasts_are_distinct_immutable_and_preserve_repeated_tracks() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    for id in [1, 2] {
        f.catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(id), &tracks())
            .await
            .unwrap();
    }
    let imported_at = f.catalog.entries["KALX:1"].listing["imported_at"].clone();
    assert!(DateTime::parse_from_rfc3339(imported_at.as_str().unwrap()).is_ok());
    let mut renamed = show(1);
    renamed.title = "Changed episode title".into();
    assert!(!f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &renamed, &[])
        .await
        .unwrap());
    assert_eq!(spotify.creates, 2);
    assert_eq!(
        f.catalog.entries["KALX:1"].listing["imported_at"],
        imported_at
    );
    assert_eq!(spotify.fills.get(), 2);
    assert_eq!(
        spotify.track_uris("p1").await.unwrap(),
        vec![
            "spotify:track:first",
            "spotify:track:second",
            "spotify:track:first"
        ]
    );
    assert!(f.catalog.entries["KALX:1"].listing["name"]
        .as_str()
        .unwrap()
        .contains("音楽"));
}

#[tokio::test]
async fn archives_stay_saved_and_historical_removal_states_remain_readable() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    for id in 1..=3 {
        f.catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(id), &tracks())
            .await
            .unwrap();
    }
    assert_eq!(spotify.library.borrow().len(), 3);
    f.catalog.entries.get_mut("KALX:2").unwrap().state = State::Released;
    f.catalog.entries.get_mut("KALX:3").unwrap().state = State::ReleaseAttempted;
    spotify.library.borrow_mut().remove("p2");
    f.catalog.save(&f.path()).unwrap();
    f.reload();
    for id in 1..=3 {
        assert!(!f
            .catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(id), &tracks())
            .await
            .unwrap());
    }
    assert_eq!(spotify.creates, 3);
    assert_eq!(spotify.fills.get(), 3);
    assert!(spotify.library.borrow().contains("p1"));
    assert!(!spotify.library.borrow().contains("p2"));
    assert!(spotify.library.borrow().contains("p3"));
    assert_eq!(f.catalog.listings().unwrap().len(), 3);
}

#[tokio::test]
async fn mismatched_draft_reports_position_and_counts_without_publishing() {
    for (actual, detail) in [
        (vec!["first", "wrong", "first"], "expected 3 tracks, got 3; first mismatch at position 2 (expected spotify:track:second, got spotify:track:wrong)"),
        (vec!["first", "second"], "expected 3 tracks, got 2; first mismatch at position 3 (expected spotify:track:first, got <end>)"),
        (vec!["first", "second", "first", "extra"], "expected 3 tracks, got 4; first mismatch at position 4 (expected <end>, got spotify:track:extra)"),
    ] {
        let mut f = Fixture::new();
        let mut spotify = FakeSpotify {
            readback_override: Some(actual.iter().map(|id| format!("spotify:track:{id}")).collect()),
            ..Default::default()
        };
        let error = f.catalog.archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
            .await.unwrap_err();
        assert!(error.to_string().contains(detail), "{error}");
        assert_eq!(Catalog::load(&f.path()).unwrap().entries["KALX:1"].state, State::Filling);
        assert!(f.catalog.listings().unwrap().is_empty());
        assert_eq!(spotify.creates, 1);
        assert_eq!(spotify.fills.get(), 1);
    }
}

#[tokio::test]
async fn partial_draft_recovers_without_creating_another_playlist() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    spotify.fail_fill.set(true);
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    assert!(f.catalog.listings().unwrap().is_empty());
    f.reload();
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap();
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.track_uris("p1").await.unwrap().len(), 3);
}

#[tokio::test]
async fn uncertain_creation_is_adopted_by_exact_marker() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        uncertain_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    f.reload();
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap();
    assert_eq!(spotify.creates, 1);
}

#[tokio::test]
async fn rejected_creation_is_persisted_as_prepared_and_can_be_retried() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        reject_create: true,
        ..Default::default()
    };
    let error = f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap_err();
    assert!(error.is::<CreationRejected>());
    f.reload();
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Prepared);
    assert!(f.catalog.entries["KALX:1"].playlist_id.is_none());
    assert!(spotify.playlists.borrow().is_empty());
    let resumed = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap();
    assert_eq!(resumed.len(), 1);
    assert_eq!(resumed[0].0, "KALX:1");
    assert!(resumed.into_iter().next().unwrap().1.unwrap());
    assert_eq!(spotify.creates, 2);
    assert_eq!(spotify.playlists.borrow().len(), 1);
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Ready);
    assert_eq!(spotify.track_uris("p2").await.unwrap().len(), 3);
    assert!(f
        .catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn lost_creation_response_without_recovery_match_does_not_repeat_post() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        uncertain_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    spotify.playlists.borrow_mut().clear();
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    assert_eq!(spotify.creates, 1);
}

#[tokio::test]
async fn manual_recovery_retries_only_the_named_missing_creation_and_preserves_tracks() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    for id in [1, 2] {
        spotify.uncertain_create = true;
        assert!(f
            .catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(id), &tracks())
            .await
            .is_err());
    }
    spotify.playlists.borrow_mut().clear();
    f.reload();
    let desired = f.catalog.entries["KALX:1"].desired_uris.clone();
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, Some("KALX:1"))
        .await
        .unwrap();
    assert!(results[0].1.as_ref().is_ok_and(|created| *created));
    assert!(results[1].1.is_err());
    assert_eq!(spotify.creates, 3);
    assert_eq!(spotify.fresh_inventories, 1);
    assert_eq!(spotify.track_uris("p3").await.unwrap(), desired);
    let saved = Catalog::load(&f.path()).unwrap();
    assert_eq!(saved.entries["KALX:1"].state, State::Ready);
    assert_eq!(saved.entries["KALX:2"].state, State::Creating);
    assert_eq!(saved.entries["KALX:1"].desired_uris, desired);

    // The same input is harmless after success and never authorizes key 2.
    for input in [Some("KALX:1"), None] {
        let results = f
            .catalog
            .resume_pending(&f.path(), &mut spotify, input)
            .await
            .unwrap();
        assert_eq!(results.len(), 1);
        assert!(results[0].1.is_err());
    }
    assert_eq!(spotify.creates, 3);
    assert_eq!(spotify.fresh_inventories, 1);
}

#[tokio::test]
async fn manual_recovery_adopts_an_existing_marker_without_another_creation() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        uncertain_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, Some("KALX:1"))
        .await
        .unwrap();
    assert!(results[0].1.as_ref().is_ok_and(|created| *created));
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.fresh_inventories, 1);
    assert_eq!(spotify.track_uris("p1").await.unwrap().len(), 3);
}

#[tokio::test]
async fn manual_recovery_stops_on_failed_ambiguous_or_wrong_owner_inventory() {
    for scenario in ["failed", "duplicate", "owner"] {
        let mut f = Fixture::new();
        let mut spotify = FakeSpotify {
            uncertain_create: true,
            ..Default::default()
        };
        assert!(f
            .catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
            .await
            .is_err());
        if scenario == "failed" {
            spotify.fail_inventory = true;
        }
        if scenario == "duplicate" {
            let mut duplicate = spotify.playlists.borrow()["p1"].clone();
            duplicate.0.id = "duplicate".into();
            spotify
                .playlists
                .borrow_mut()
                .insert("duplicate".into(), duplicate);
        }
        if scenario == "owner" {
            spotify
                .playlists
                .borrow_mut()
                .get_mut("p1")
                .unwrap()
                .0
                .owner_id = "someone-else".into();
        }
        let before = fs::read(f.path()).unwrap();
        let results = f
            .catalog
            .resume_pending(&f.path(), &mut spotify, Some("KALX:1"))
            .await
            .unwrap();
        assert!(results[0].1.is_err());
        assert_eq!(spotify.creates, 1);
        assert_eq!(spotify.fills.get(), 0);
        assert_eq!(fs::read(f.path()).unwrap(), before);
    }
}

#[tokio::test]
async fn manual_recovery_permission_does_not_survive_another_lost_response() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        uncertain_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    spotify.playlists.borrow_mut().clear();
    spotify.uncertain_create = true;
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, Some("KALX:1"))
        .await
        .unwrap();
    assert!(results[0].1.is_err());
    assert_eq!(spotify.creates, 2);
    spotify.playlists.borrow_mut().clear();
    f.reload();
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Creating);
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap();
    assert!(results[0].1.is_err());
    assert_eq!(spotify.creates, 2);
}

#[tokio::test]
async fn manual_recovery_can_resume_population_after_a_partial_fill() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        uncertain_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    spotify.playlists.borrow_mut().clear();
    spotify.fail_fill.set(true);
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, Some("KALX:1"))
        .await
        .unwrap();
    assert!(results[0].1.is_err());
    f.reload();
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Filling);
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, Some("KALX:1"))
        .await
        .unwrap();
    assert!(results[0].1.as_ref().is_ok_and(|created| *created));
    assert_eq!(spotify.creates, 2);
    assert_eq!(spotify.fresh_inventories, 1);
    assert_eq!(spotify.track_uris("p2").await.unwrap().len(), 3);
}

#[tokio::test]
async fn manual_recovery_validates_the_target_before_any_pending_work() {
    for scenario in ["unknown", "owner", "key", "empty", "id"] {
        let mut f = Fixture::new();
        let mut spotify = FakeSpotify {
            uncertain_create: true,
            ..Default::default()
        };
        assert!(f
            .catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
            .await
            .is_err());
        let entry = f.catalog.entries.get_mut("KALX:1").unwrap();
        match scenario {
            "owner" => entry.owner_id = Some("someone-else".into()),
            "key" => entry.broadcast.as_mut().unwrap().id = 9,
            "empty" => entry.desired_uris.clear(),
            "id" => entry.playlist_id = Some("p1".into()),
            _ => (),
        }
        let key = if scenario == "unknown" {
            "KALX:9"
        } else {
            "KALX:1"
        };
        assert!(f
            .catalog
            .resume_pending(&f.path(), &mut spotify, Some(key))
            .await
            .is_err());
        assert_eq!(spotify.creates, 1);
        assert_eq!(spotify.fresh_inventories, 0);
        assert_eq!(spotify.fills.get(), 0);
    }
}

#[tokio::test]
async fn unmatched_broadcast_is_skipped_and_can_be_revisited() {
    let mut f = Fixture::new();
    let before = fs::read(f.path()).unwrap();
    let mut spotify = FakeSpotify {
        no_matches: true,
        ..Default::default()
    };
    // Live sets and interviews may produce valid searches with no matches.
    assert!(!f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap());
    assert_eq!(spotify.creates, 0);
    assert!(spotify.library.borrow().is_empty());
    assert!(f.catalog.entries.is_empty());
    assert_eq!(fs::read(f.path()).unwrap(), before);

    // Keep it eligible for a later run if the source metadata is corrected.
    spotify.no_matches = false;
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap());
    assert_eq!(spotify.creates, 1);
    assert!(f.catalog.finished("KALX:1"));
}

#[tokio::test]
async fn search_errors_still_fail_archive_without_creating_playlist() {
    let mut f = Fixture::new();
    let before = fs::read(f.path()).unwrap();
    let mut spotify = FakeSpotify {
        fail_resolve: true,
        ..Default::default()
    };
    let error = f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap_err();
    assert!(error.to_string().contains("HTTP 503"));
    assert_eq!(spotify.creates, 0);
    assert!(spotify.library.borrow().is_empty());
    assert!(f.catalog.entries.is_empty());
    assert_eq!(fs::read(f.path()).unwrap(), before);
}

#[tokio::test]
async fn empty_or_unfinished_broadcast_does_not_create_a_playlist() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    assert!(!f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &[])
        .await
        .unwrap());
    let mut current = show(2);
    current.end_time = (Utc::now() + chrono::Duration::hours(1)).to_rfc3339();
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &current, &tracks())
        .await
        .is_err());
    assert_eq!(spotify.creates, 0);
    assert!(f.catalog.entries.is_empty());
}

#[tokio::test]
async fn legacy_playlists_remain_listed_and_are_never_automatically_removed() {
    let mut f = Fixture::new();
    f.catalog.entries.insert("legacy:existing".into(),Entry { station:"KALX".into(),broadcast:None,state:State::Legacy,owner_id:None,playlist_id:Some("existing".into()),desired_uris:Vec::new(),source_isrcs:BTreeMap::new(),listing:serde_json::json!({"name":"Old archive","url":"https://open.spotify.com/playlist/existing","track_count":17}),release_attempt:None });
    assert_eq!(f.catalog.listings().unwrap().len(), 1);
    assert!(f.catalog.archive_names().unwrap().is_empty());
    assert_eq!(
        f.catalog
            .sync_archive_names(
                &f.path(),
                &FakeSpotify::default(),
                40,
                std::time::Duration::ZERO
            )
            .await
            .unwrap(),
        0
    );
}

#[test]
fn missing_or_corrupt_catalog_fails_closed() {
    let f = Fixture::new();
    fs::write(f.path(), "{bad json").unwrap();
    assert!(Catalog::load(&f.path()).is_err());
    fs::remove_file(f.path()).unwrap();
    assert!(Catalog::load(&f.path()).is_err());
}

#[test]
fn spinitron_compact_offsets_and_rfc3339_offsets_are_equivalent() {
    assert_eq!(
        broadcast_time("2026-09-08T14:00:00-0700").unwrap(),
        broadcast_time("2026-09-08T14:00:00-07:00").unwrap()
    );
    assert!(broadcast_time("not a time").is_err());
}

#[test]
fn descriptions_are_one_line_bounded_and_keep_the_exact_marker() {
    let mut broadcast = show(1);
    broadcast.url = format!(
        "https://spinitron.com/KALX/pl/1/{}\nextra\ttext",
        "音".repeat(400)
    );
    let description = archive_description("Spinitron archive: KALX:1", &broadcast);
    assert!(description.starts_with("Spinitron archive: KALX:1 | Broadcast: "));
    assert!(!description.chars().any(char::is_control));
    assert_eq!(description.chars().count(), 300);
}

#[test]
fn recovery_markers_accept_both_formats_but_not_prefix_collisions() {
    for description in [
        "Spinitron archive: KALX:1 | Broadcast: 2026-01-01 | https://spinitron.com/KALX/pl/1",
        "Spinitron archive: KALX:1\nBroadcast: 2026-01-01\nhttps://spinitron.com/KALX/pl/1",
        "Spinitron archive: KALX:1",
    ] {
        let playlist = RemotePlaylist {
            id: "p".into(),
            owner_id: "owner".into(),
            name: "Broadcast".into(),
            description: description.into(),
        };
        assert!(playlist.matches_marker("Spinitron archive: KALX:1"));
        assert!(!playlist.matches_marker("Spinitron archive: KALX:10"));
        assert!(!playlist.matches_marker("Spinitron archive: KPOO:1"));
    }
    for description in [
        "Spinitron archive: KALX:10 | Broadcast: date",
        "Spinitron archive: KALX:1 extra",
        "Spinitron archive: KALX:1|invalid separator",
    ] {
        let playlist = RemotePlaylist {
            id: "p".into(),
            owner_id: "owner".into(),
            name: "Broadcast".into(),
            description: description.into(),
        };
        assert!(!playlist.matches_marker("Spinitron archive: KALX:1"));
    }
}

#[tokio::test]
async fn new_broadcasts_checkpoint_intent_and_id_without_any_library_scan() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        fail_inventory: true,
        journal_path: Some(f.root.join("journal.json")),
        ..Default::default()
    };
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap();
    assert_eq!(spotify.inventories, 0);
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.fills.get(), 1);
    // The runner/catalog can disappear after success. Its acknowledged Ready
    // record restores the completed broadcast without touching Spotify again.
    fs::write(f.path(), r#"{"version":1,"entries":{}}"#).unwrap();
    f.reload();
    assert!(!f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap());
    assert_eq!(spotify.inventories, 0);
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.fills.get(), 1);
}

#[tokio::test]
async fn unacknowledged_intent_prevents_post_and_stops_other_creations() {
    let mut f = Fixture::new();
    f.catalog.journal.as_mut().unwrap().fail_after(0);
    let mut spotify = FakeSpotify::default();
    for id in [1, 2] {
        assert!(f
            .catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(id), &tracks())
            .await
            .is_err());
    }
    assert_eq!(spotify.creates, 0);
    assert_eq!(spotify.inventories, 0);
    assert_eq!(spotify.fills.get(), 0);
}

#[tokio::test]
async fn unacknowledged_id_stops_filling_but_preserves_id_for_recovery() {
    let mut f = Fixture::new();
    f.catalog.journal.as_mut().unwrap().fail_after(1);
    let mut spotify = FakeSpotify {
        fail_inventory: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.fills.get(), 0);
    assert_eq!(
        Catalog::load(&f.path()).unwrap().entries["KALX:1"]
            .playlist_id
            .as_deref(),
        Some("p1")
    );
    f.reload();
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap();
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.fills.get(), 1);
    assert_eq!(spotify.inventories, 0);
}

#[tokio::test]
async fn acknowledged_id_recovers_after_runner_loss_without_inventory() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        fail_inventory: true,
        ..Default::default()
    };
    spotify.fail_fill.set(true);
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    fs::write(f.path(), r#"{"version":1,"entries":{}}"#).unwrap();
    f.reload();
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Filling);
    f.catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(spotify.creates, 1);
    assert_eq!(spotify.inventories, 0);
    assert_eq!(spotify.track_uris("p1").await.unwrap().len(), 3);
}

#[tokio::test]
async fn lost_response_and_lost_runner_only_scan_for_the_uncertain_broadcast() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        uncertain_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    fs::write(f.path(), r#"{"version":1,"entries":{}}"#).unwrap();
    f.reload();
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Creating);
    spotify.fail_inventory = true;
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap();
    assert!(results[0].1.is_err());
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(2), &tracks())
        .await
        .unwrap();
    assert_eq!(spotify.creates, 2);
    assert_eq!(spotify.inventories, 1);
    spotify.fail_inventory = false;
    f.reload();
    f.catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(spotify.creates, 2);
    assert_eq!(spotify.inventories, 2);
}

#[tokio::test]
async fn acknowledged_rejection_restores_prepared_state_and_retries_without_a_scan() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        reject_create: true,
        fail_inventory: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    // Simulate losing the local reset after the journal acknowledged rejection.
    f.catalog.entries.get_mut("KALX:1").unwrap().state = State::Creating;
    f.catalog.save(&f.path()).unwrap();
    f.reload();
    assert_eq!(f.catalog.entries["KALX:1"].state, State::Prepared);
    f.catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(spotify.creates, 2);
    assert_eq!(spotify.inventories, 0);
}

#[tokio::test]
async fn old_prepared_records_require_reconciliation_but_do_not_block_new_broadcasts() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify {
        reject_create: true,
        ..Default::default()
    };
    assert!(f
        .catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    // Reconstruct a pre-journal deployment containing a Prepared record.
    fs::remove_file(f.root.join("journal.json")).unwrap();
    f.reload();
    spotify.fail_inventory = true;
    let results = f
        .catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap();
    assert!(results[0].1.is_err());
    assert_eq!(spotify.creates, 1);
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(2), &tracks())
        .await
        .unwrap();
    assert_eq!(spotify.creates, 2);
    assert_eq!(spotify.inventories, 1);
    // A later complete inventory can reconcile and create the old record.
    spotify.fail_inventory = false;
    f.reload();
    f.catalog
        .resume_pending(&f.path(), &mut spotify, None)
        .await
        .unwrap()
        .pop()
        .unwrap()
        .1
        .unwrap();
    assert_eq!(spotify.creates, 3);
    assert_eq!(spotify.inventories, 2);
}

#[tokio::test]
async fn journal_restore_rejects_conflicting_ids_and_does_not_overwrite_catalog() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    f.catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .unwrap();
    f.catalog.entries.get_mut("KALX:1").unwrap().playlist_id = Some("different".into());
    f.catalog.save(&f.path()).unwrap();
    let before = fs::read(f.path()).unwrap();
    let mut catalog = Catalog::load(&f.path()).unwrap();
    assert!(catalog
        .attach_journal(
            &f.path(),
            CreationJournal::for_test(&f.root.join("journal.json"), "owner")
        )
        .is_err());
    assert_eq!(fs::read(f.path()).unwrap(), before);
}

#[tokio::test]
async fn lost_push_acknowledgements_recover_from_remote_without_repeating_creation() {
    for successful_checkpoints in 0..=2 {
        let mut f = Fixture::new();
        f.catalog
            .journal
            .as_mut()
            .unwrap()
            .lose_ack_after(successful_checkpoints);
        let mut spotify = FakeSpotify {
            fail_inventory: true,
            ..Default::default()
        };
        assert!(f
            .catalog
            .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
            .await
            .is_err());
        assert!(f.catalog.check_journal_health().is_err());
        assert_eq!(spotify.creates, usize::from(successful_checkpoints > 0));
        assert_eq!(spotify.fills.get(), usize::from(successful_checkpoints > 1));
        // Even the local fallback disappears; only the remote record remains.
        fs::write(f.path(), r#"{"version":1,"entries":{}}"#).unwrap();
        f.reload();
        let results = f
            .catalog
            .resume_pending(&f.path(), &mut spotify, None)
            .await
            .unwrap();
        match successful_checkpoints {
            0 => {
                assert!(results[0].1.is_err());
                assert_eq!(spotify.creates, 0);
                assert_eq!(spotify.inventories, 1);
            }
            1 => {
                assert!(results[0].1.is_ok());
                assert_eq!(spotify.creates, 1);
                assert_eq!(spotify.fills.get(), 1);
                assert_eq!(spotify.inventories, 0);
            }
            2 => {
                assert!(results.is_empty());
                assert_eq!(spotify.creates, 1);
                assert_eq!(spotify.fills.get(), 1);
                assert_eq!(spotify.inventories, 0);
            }
            _ => unreachable!(),
        }
    }
}

#[tokio::test]
async fn archiving_without_attaching_journal_stops_before_spotify_requests() {
    let f = Fixture::new();
    let mut catalog = Catalog::load(&f.path()).unwrap();
    let mut spotify = FakeSpotify::default();
    assert!(catalog
        .archive(&f.path(), &mut spotify, "KALX", &show(1), &tracks())
        .await
        .is_err());
    assert_eq!(spotify.creates, 0);
    assert_eq!(spotify.inventories, 0);
    assert_eq!(spotify.fills.get(), 0);
}

#[tokio::test]
async fn equal_source_ids_are_independent_across_stations() {
    let mut f = Fixture::new();
    let mut spotify = FakeSpotify::default();
    let mut kexp = show(68488);
    kexp.url = "https://api.kexp.org/v2/shows/68488/".into();
    kexp.additional_ids = vec![68489, 68490];
    for (station, broadcast) in [("KALX", &show(68488)), ("KEXP", &kexp)] {
        assert!(f
            .catalog
            .archive(&f.path(), &mut spotify, station, broadcast, &tracks())
            .await
            .unwrap());
    }
    f.reload();
    let entry = &f.catalog.entries["KEXP:68488"];
    assert_eq!(entry.listing["source_url"], kexp.url);
    assert_eq!(
        entry.broadcast.as_ref().unwrap().additional_ids,
        [68489, 68490]
    );
    assert_eq!(entry.listing["track_count"], 3);
    assert_ne!(
        entry.playlist_id,
        f.catalog.entries["KALX:68488"].playlist_id
    );
    assert!(!f
        .catalog
        .archive(&f.path(), &mut spotify, "KEXP", &kexp, &tracks())
        .await
        .unwrap());
    assert_eq!(spotify.creates, 2);
}
