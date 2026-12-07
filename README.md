# Spinitron Scraper

A Rust application that turns radio broadcasts from Spinitron and KEXP into Spotify playlists.

I made it because I love listening to KALX and wanted an easy way to pull music that i hear on the air into my Spotify library. I discovered that Spinitron powers their radio playlists feature, so I'm using that as the source of data to power this app.

The daily job checks the past seven days for completed broadcasts. Each broadcast gets its own Spotify playlist, preserving the original order and repeated tracks that Spotify can match. Once published, its tracks are never rewritten by the archive job. Broadcasts are identified by station and source broadcast ID, so title changes do not create replacements.

New playlists are named **"Station - Broadcast title - YYYY-MM-DD"**. Duplicate show names on the same date add a time such as **5:00pm**. The date and time come from the station's broadcast timestamp. The job waits until an episode has finished, plus a one-hour buffer, and fetches fresh track data before archiving it.

Spotify reads, including track searches, retry temporary server and connection
errors up to five attempts, waiting 2, 5, 10 and 20 seconds between attempts,
with a 30-second timeout per attempt. Short `Retry-After`
delays are honored; longer cooldowns stop the lookup. Failed searches remain
errors and are never cached as missing songs. Playlist creation and other writes
are never retried automatically after an uncertain response.

When a spin includes an International Standard Recording Code (ISRC), the scraper
searches for that code first. If Spotify returns no playable match for the code,
it falls back to title and artist. Each query requests up to ten candidates. Among exact artist/title
matches, the listed album wins, followed by the earliest album release date;
Spotify's order breaks remaining ties. An exact artist/album match can also
accept a title with an added suffix such as " - 2025 Remaster" when that label
also appears in the source album, respecting an explicitly listed edition.
Full version names are preserved, without a blacklist of remaster/live/remix
words. If no confident metadata match exists, Spotify's first playable result
remains the fallback.

This favors original releases when they are among the results, but Spotify has
no definitive original-mastering field: an album release date does not prove
which mastering Spotify serves. Some originals are unavailable or outside the
first ten results. Existing completed broadcast playlists are not rewritten.

Searches keep both title and artist within Spotify's 250-character query limit
(using a conservative UTF-8 byte budget). Long metadata uses a shortened query
and requires the complete original title and artist before accepting a match.
The search cache includes full artist, title, album, any source ISRC, and a matching-policy version,
so older first-result choices and different album editions cannot override this
ranking. New imports re-resolve old cached choices as needed.

When successful searches find no Spotify matches for a broadcast (for example,
live sets or interviews), the job logs a skip without creating an empty playlist
or failing the run. Skipped broadcasts remain eligible for later runs within the
scraping window if their source metadata changes. API errors still fail the run.

The full catalog lives in `data/catalog.json` and on the website. New playlists stay saved in the owner's Spotify library. Archive runs preserve completed broadcasts and never automatically remove library membership. Existing playlists remain in the catalog even if they were removed from the library previously.

Started with Claude Code, then built out with Codex.

## Browsing the catalog

The website uses compact playlist rows with three artist names. **Open in Spotify**
uses a `spotify:playlist:…` link to open the installed app; the playlist title
opens the web player. These links work in recent imports, archive pages and
filtered search results. Expand a row to see the twelve-song sample with album art. The recent view
has one section for each of the last seven calendar days, including days with no
imports. Each day initially shows ten rows; expand it to see the rest.

Titles include the broadcast date, for example **FREEFORM - 2026-09-01**.
When a station has multiple entries with the same title on that date, a time
such as **5:00pm** distinguishes them; the UTC offset appears only if the clock
time repeats. Legacy collections use a clearly labeled
**updated** date because their original broadcast dates are unknown. Records
with identical titles and timestamps also show a stable identifier. These
catalog labels are calculated across the full archive, so filtering and paging
do not change them. Broadcast labels share the Spotify naming policy; legacy
labels use update dates only on the website.

The full archive includes every catalog record, including empty playlists and
records without a known date, across static pages of 25 playlists. Search show
names, stations, artists and sampled songs, combine a search with a station
filter, and bookmark or share the resulting URL. Search uses the cached song
samples; it does not search every track on Spotify. Pagination and previews also
work without JavaScript; filtering requires it.

New broadcasts record their first successful import time as `imported_at`.
Import days use Pacific time (`America/Los_Angeles`, including daylight saving).
Legacy records retain their last recorded update date; the site labels them
"Updated" rather than assigning a new import date during regeneration.

Generate and preview the complete site without Spotify credentials:

```bash
cargo build --release --locked
python3 scripts/update_website.py
python3 -m http.server 8765 --bind 127.0.0.1 --directory docs
```

Open `http://127.0.0.1:8765/`. For a separate build target, pass
`--binary /path/to/spinitron-scraper` to `update_website.py`. The generator writes
`docs/index.html`, `docs/archive/*.html`, shared CSS/JavaScript and the search
data under `docs/assets/`, plus the original `docs/playlists.jsonl` export.

## macOS menu bar app

The [native companion app](companion/macos/README.md) browses the published
catalog from the menu bar and opens playlists directly in Spotify. It caches
the list locally, includes an explicit Refresh command, and defaults to KALX.
Use Settings to change the default station or include older collections.

## Filing playlists in Spotify

The daily GitHub job can move saved Spinitron playlists into the existing **KALX**
folder immediately after importing. It runs on GitHub, so the laptop and Spotify
app can stay closed. KALX, KPOO and KEXP broadcasts go into that folder.

This uses Spotify's undocumented web-player rootlist API. It selects only
completed catalog IDs that are saved at the library root and owned by `dustmason`.
Playlists inside any folder stay there. Older unsaved catalog records are never
restored. The script changes only folder membership; tracks, titles and library
membership stay unchanged. The personal account and existing folder ID are pinned
in `scripts/file_spotify_playlists.py`.

Configure the repository Actions secret **SPOTIFY_SP_DC** with the `sp_dc` cookie
from a signed-in personal Spotify web-player session (Chrome DevTools → Application
→ Cookies → `https://open.spotify.com`). Treat it as a login credential: never
commit it, put it in a command argument, or include it in logs. The script exchanges
it directly with Spotify for a fresh web token each run; it does not use the
scraper's public API client credentials. The cookie can expire or be revoked, and
Spotify can change this private protocol. A 401/403 requires checking the cookie
and the pinned public token-protocol parameters, not repeatedly retrying.

With `SPOTIFY_SP_DC` set securely in the environment:

```bash
# Preview without changing anything.
python3 scripts/file_spotify_playlists.py

# Move up to 50 verified playlists, one at a time, with readback after each move.
python3 scripts/file_spotify_playlists.py --apply
```

Each run writes a receipt under `verification/` with planned, completed and any
uncertain playlist IDs. The workflow preserves it as a recovery artifact. Writes
use the library revision to detect concurrent edits and are never automatically
retried. Rate limits stop the run and save a cooldown for the next run. A fresh
run reads actual folder membership, so an interrupted move is not blindly replayed.
Filing failures are reported separately and do not prevent the catalog or website
from being saved. Without the secret, the workflow reports that filing is not
configured and continues importing normally.

The local UI automation should be retired only after the deployed GitHub filing
step has succeeded with this personal session.

## Usage

### Basic Usage

```bash
# Build the application
cargo build --release

# Run with default config (scrapes yesterday's playlists)
cargo run

# Specify a different date
cargo run -- --date 2025-06-29

# Use a different config file
cargo run -- --config my-config.toml
```

### Spotify Integration

**Step 1: Get a Refresh Token**
```bash
# First, set your Spotify app credentials
export SPOTIFY_CLIENT_ID="your_client_id"
export SPOTIFY_CLIENT_SECRET="your_client_secret"

# Run the Python script to get a refresh token
python scripts/get_spotify_token.py
```

**Step 2: Use the App**
```bash
# Set all credentials (including the refresh token from step 1)
export SPOTIFY_CLIENT_ID="your_client_id"
export SPOTIFY_CLIENT_SECRET="your_client_secret"
export SPOTIFY_REFRESH_TOKEN="your_refresh_token"

# Archive individual completed broadcasts
cargo run -- --archive --date 2026-09-07

# Verify Spotify credentials without scraping or changing playlists
cargo run -- --check-spotify-auth
```

### Listing Playlists

```bash
# List the complete catalog as JSONL (no Spotify auth or API calls)
cargo run -- --list-catalog

# Save JSONL output to a file
cargo run -- --list-catalog > playlists.jsonl

# Example JSONL output:
# {"station":"KALX","name":"KALX - Show Name","url":"https://open.spotify.com/playlist/abc123","track_count":25}
# {"station":"KPOO","name":"KPOO - Another Show","url":"https://open.spotify.com/playlist/def456","track_count":42}
```

### Testing

```bash
# Run tests
cargo test
```

## Configuration

Edit `config.toml` to specify which stations to scrape and which shows to ignore:

```toml
[stations.KALX]
# Example: ignore FREEFORM shows and test shows
# ignores = ["FREEFORM", "Test Show \\d+"]

[stations.KPOO]
# Ignore those generic KPOO San Francisco shows
ignores = ["KPOO San Francisco .*"]

[stations.KEXP]
source = "kexp"
```

Stations default to `source = "spinitron"`. Their section name is the Spinitron
station slug. The `ignores` field accepts regular expressions against program
titles for either source.

KEXP uses its [Seattle schedule](https://api.kexp.org/v2/shows/?playlist_location=3)
and [play log](https://api.kexp.org/v2/plays/?playlist_location=3). The next
show's start confirms the previous show's end. Simultaneous logs with matching
program and host IDs form one broadcast keyed by the lowest show ID. The importer
keeps songs in airtime order, including repeats, and skips airbreaks. Spotify
matching uses artist, title and album because KEXP supplies MusicBrainz IDs
instead of ISRCs.

Each provider under `src/source/` supplies a daily schedule and a track lookup
through `Source` in `src/source.rs`. The archive checks its catalog before
fetching tracks. The website and companion apps discover stations from the
published catalog. Spotify folder filing has its own station allowlist in
`scripts/file_spotify_playlists.py`.

## Spotify Setup

1. **Create a Spotify App:**
   - Go to https://developer.spotify.com/dashboard
   - Click "Create App"
   - Fill in app name and description
   - Set the redirect URI to: `http://127.0.0.1:8888/callback`
   - Save and note your **Client ID** and **Client Secret**

2. **Get a Refresh Token:**
   - Set your client credentials as environment variables
   - Run the included Python script: `python scripts/get_spotify_token.py`
   - The script will open your browser and guide you through authorization
   - Copy the refresh token it provides

3. **Set Environment Variables:**
   ```bash
   export SPOTIFY_CLIENT_ID="your_client_id_here"
   export SPOTIFY_CLIENT_SECRET="your_client_secret_here"
   export SPOTIFY_REFRESH_TOKEN="your_refresh_token_here"
   ```

### Renewing an expired refresh token

Spotify refresh tokens expire **6 months after authorization**. This applies to
existing apps starting July 20, 2026. Daily access-token refreshes do not extend
that lifetime. See [Spotify's announcement](https://developer.spotify.com/blog/2026-06-18-refresh-token-expiration).

If the daily run reports `invalid_grant`, the refresh token is expired, revoked,
or otherwise invalid. To reconnect:

1. Set `SPOTIFY_CLIENT_ID` and `SPOTIFY_CLIENT_SECRET` for the existing Spotify app.
2. Verify that its registered redirect URI is `http://127.0.0.1:8888/callback`.
3. Run `python3 scripts/get_spotify_token.py` and authorize the app again.
4. Replace `SPOTIFY_REFRESH_TOKEN` under the repository's **Settings → Secrets
   and variables → Actions**, and in any local environment that uses the app.
5. Manually run **Daily Playlist Update** from the **Actions** tab with
   **auth_check_only** enabled to verify the credentials without updating playlists.
   Once that succeeds, run it again with the option disabled to update playlists
   and the website.

Re-running the workflow with the old token cannot renew it. Reauthorization is
required again when the new token reaches its six-month lifetime.

### Retrying individual playlists

To retry a failed update locally, pass each existing Spotify playlist ID explicitly:

```bash
cargo run -- --spotify --date 2026-09-07 --playlist-id YOUR_PLAYLIST_ID
```

Repeat `--playlist-id` for multiple playlists. The selected IDs must exist in the
account's Spinitron playlists, with only one selected ID per show name. This mode
syncs only those IDs and exits with an error if any selected show is missing,
empty, or fails to sync. The legacy `--spotify` mode scrapes fresh track lists
and compares the matched Spotify track IDs with the complete existing playlist,
in order. Identical contents leave the tracks, description, and “Last updated”
date untouched; the log reports `Unchanged`. Added, removed, or reordered tracks
trigger an update. Track searches and Spotify playlist reads finish before any
writes; a failed Spotify lookup/read or zero matches preserves the existing playlist.

The daily `--archive` mode continues to preserve each completed broadcast and
its original import date permanently.

## Spotify Playlist Organization

Spotify's Web API [does not expose playlist folders](https://developer.spotify.com/documentation/web-api/concepts/playlists#folders).
New broadcasts stay in Your Library. Use Spotify's desktop or web interface to
move generated playlists into a folder such as **KALX**; moving a playlist keeps
its ID, songs, and catalog link intact.

A separate local Codex automation can organize saved catalog playlists through
Spotify's interface after the daily import. It matches playlists against the
published catalog and skips ones already filed. Folder organization does not
run in GitHub Actions and needs the local Spotify session to be available.

Automatic library removal was retired after new archives became unavailable
following removal on September 17, 2026. The scraper no longer provides release
plans or an archive-removal verification command. The Python legacy-cleanup
scripts and old receipts are historical recovery tools, not part of daily runs.
Do not rerun an old cleanup plan to organize playlists.

### Catalog persistence

Broadcast playlists use `STATION - Show - YYYY-MM-DD`, using the broadcast's
local date. Repeated show names on the same station and date add a time, for
example `KALX - FREEFORM - 2026-09-09 5:00pm`. Times appear only when needed;
repeated daylight-saving hours also include the UTC offset. A broadcast ID is
the final fallback for otherwise identical names. Long show titles are shortened
before the date suffix, preserving the suffix and Unicode.

The website uses the same names. Each daily run also reconciles up to 40 existing
broadcast names, including older broadcasts when a later import introduces a
collision. It spaces rename reads and writes by two seconds and checkpoints
each verified name. Unchanged names make no requests. A lost rename response is
checked before another write, and unexpected manual name changes stop the pass.
Tracks, import dates, and saved status are preserved. Legacy rolling playlists
retain their names because their recorded update dates are not broadcast dates.

```bash
# Read-only name proposal; no Spotify authentication needed.
cargo run -- --plan-archive-names
# Apply one bounded pass using the configured Spotify account.
cargo run -- --sync-archive-names
```

Run a manual name pass separately from the archive workflow and library cleanup;
honor any active Spotify cooldown before starting it.

The catalog is durable state, **not a disposable cache**. Keep it in version
control and restore it if a checkout loses it. Missing or malformed catalogs
cause the archive to fail rather than silently creating duplicate playlists.

### Durable creation journal

Archive mode also requires the `spinitron-creation-journal` branch on `origin`.
Its `creation-journal.json` records the Spotify owner, broadcast, matched track
sequence, available source ISRCs by track position, and creation state.
On draft readback, a changed track ID can match through Spotify’s explicit
relink or an exact recording code at the same position. Older records without a
source code use the saved Spotify track’s ISRC when available. Track count,
order, and repeated plays are checked before the draft is marked ready. It contains no credentials. This branch is durable
state: do not delete, reset, merge or replace it with an Actions cache.

The workflow performs these phases in order:

1. Restore acknowledged creation records into the catalog, including IDs and
   completed broadcasts that a previous runner could not publish.
2. For a new broadcast, push a `creating` record **before** sending the creation
   request. Push the returned playlist ID as `filling` **before** adding tracks.
   After verifying tracks and building the preview, push `ready`.
3. Generate the full website and commit the catalog and generated website together.
   This final publication is independent of the earlier creation checkpoints.

Normal new broadcasts and explicit rejected creations do not scan Your Library.
Known IDs are inspected directly. Only uncertain creations and pending records
from before this journal existed use the library inventory. Recovery failures
remain visible, but do not prevent unrelated new broadcasts from being archived.
A failed inventory is remembered as an error for the rest of the process; it is
never treated as an empty library. A manual retry forces a fresh scan.

Journal pushes use ordinary fast-forward updates with unique commit IDs so two
writers starting from the same revision cannot both acknowledge the same claim.
Journal pushes wait at least 12 seconds after the preceding acknowledged push,
keeping archive traffic below [GitHub's recommended six pushes per minute](https://docs.github.com/en/repositories/creating-and-managing-repositories/repository-limits#activity).
The wait before the ID checkpoint happens before playlist creation, so returned
IDs can be pushed promptly. Allow roughly 36 seconds per new broadcast for the
three journal checkpoints, plus Spotify work; large recoveries take longer than
ordinary daily imports. Git errors retain a credential-safe failure category in
the final workflow error rather than losing the original cause.

A rejected or uncertain journal push stops further archive writes. Returned IDs
are also saved in the local catalog for the workflow's recovery artifact. On
restart, acknowledged journal state is restored before new work; conflicting IDs,
owners or track sequences stop the archive for reconciliation. Completed playlists
are never repopulated.

#### First deployment

After merging this version, run **Actions → Daily Playlist Update → Run workflow**
on **main** once with `initialize_creation_journal` checked and `auth_check_only`
unchecked. Later scheduled/manual runs leave initialization unchecked. The existing
`contents: write` workflow permission and checkout credentials are sufficient; no
new GitHub or Spotify secret is needed.

Initialization refuses an existing journal. A missing journal on an ordinary run
is an error, not permission to recreate it. If the branch is ever lost, restore
its history from a trusted backup rather than checking initialization again.
Pre-existing `prepared` records are marked as requiring reconciliation because
the old runner may have created a playlist without publishing its ID. They still
require a complete, unambiguous library check; this upgrade does not silently
clear them or authorize duplicate creation.

For manual operation, use a current checkout authenticated to the personal
GitHub account and run from the repository root. Archive mode now pushes creation
checkpoints to `origin` itself, even though publishing the website remains separate:

```bash
# First deployment only, if the journal branch has never existed:
cargo run -- --archive --initialize-creation-journal

# All subsequent runs:
cargo run -- --archive
python3 scripts/update_website.py
# Commit and push data/catalog.json and the generated docs changes.
```

Do not run a local archive concurrently with Actions or another local archive.
Actions runs are serialized by the `spinitron-catalog` concurrency group. Stop old
archive binaries/workflows before migrating; they do not write this journal.

Recovery artifacts preserve the catalog if a workflow cannot push its state.
Historical `released` and `release_attempted` entries remain readable and are
never automatically re-created, saved, or removed. Do not rebuild the catalog
from Your Library: older playlists outside the library would be lost.

An uncertain playlist-creation request is recovered only when exactly one owned
playlist has the broadcast's precise archive marker. If none or multiple are
found, reconcile the ID before continuing; the app does not repeat creation blindly.

After inspecting an unresolved creation, use **Actions → Daily Playlist Update →
Run workflow**, with `retry_creation` set to its exact catalog key, for example
`KALX:23071664`. Leave `auth_check_only` unchecked. The equivalent local command is:

```bash
cargo run -- --archive --retry-creation KALX:23071664
```

This is a one-run authorization for that broadcast only. It refreshes the complete
Spotify library inventory, adopts exactly one owned playlist with the archive
marker if found, or attempts creation once if no match is found. Incomplete or
failed inventory reads and multiple matches stop recovery. It uses the saved
track sequence, including broadcasts older than the scraping window. A completed
broadcast is left alone when the same recovery input is supplied again.

If Spotify returns fewer rows than its page boundaries promise, recovery reads
that range again in smaller pieces, down to individual positions if needed. All
previously seen rows must still appear in order, and a second complete scan must
agree. An unreadable position, a changed inventory, or a rate limit that outlasts
the retry window leaves the broadcast pending.

Spotify sometimes lists the same playlist ID more than once. The inventory
counts those rows for pagination but retains one playlist per ID, only when its
owner, name, and description agree. If any IDs repeat, a second complete scan
must return the same ordered entries and recovery metadata before the inventory
is used. Changed or incomplete scans still stop recovery, as do two different
playlist IDs carrying the same broadcast marker. This does not remove or change
playlists in Spotify.

The retry permission is not stored in the catalog or enabled for scheduled runs.
Another ambiguous creation failure remains `creating` and requires a new manual
decision. A library inventory cannot discover an unsaved playlist, so do not
authorize a retry if the original was removed from the library. The workflow
then files the recovered playlist, publishes the catalog, and saves recovery
state using its usual steps.

Explicit creation rejections (such as HTTP 400) leave the entry `prepared` so a
later run can retry after the cause is fixed. Timeouts and server errors remain
`creating` and require reconciliation. Spotify's structured error message is
included in failures. Archive descriptions use one line because Spotify rejects
line breaks; recovery recognizes both the one-line and older multiline markers.
Each run resumes saved drafts before scraping new broadcasts, including drafts
older than the seven-day scraping window. A draft is attempted only once per run.

The older `--spotify` and `--playlist-id` modes remain available for explicit
repairs of legacy rolling playlists. The daily workflow uses `--archive`.

## Caching

The app uses two caches:
- **HTML Cache**: `cache/` - Stores scraped HTML to avoid re-downloading
- **Spotify Track Cache**: `spotify_cache/track_cache.json` - Caches track search results with 14-day expiration

## Automation

### GitHub Actions 

The repository includes a GitHub Actions workflow for automated daily playlist updates:

**Setup:**
1. Fork this repository to your GitHub account
2. Go to Settings → Secrets and variables → Actions
3. Add the following repository secrets:
   - `SPOTIFY_CLIENT_ID` - Your Spotify app client ID
   - `SPOTIFY_CLIENT_SECRET` - Your Spotify app client secret  
   - `SPOTIFY_REFRESH_TOKEN` - Your refresh token (from `scripts/get_spotify_token.py`)

**Workflow:**
The **Daily Playlist Update** workflow (`.github/workflows/daily-playlist-update.yml`)
runs daily at 6 AM UTC, keeps new broadcasts saved in Spotify, commits the
broadcast catalog, and publishes the website. Partial failures are reported as
failures after recovery state has been persisted. Pull requests run offline Rust
and website tests without Spotify credentials.
