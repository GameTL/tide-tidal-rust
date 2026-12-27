# Storage priority and merged saved list: Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** Remember what is on each storage location (even while it is away), merge it into one list, never refill a secondary location with the primary's music, and make adding a drive volume-first.

**Architecture:** A SQLite catalog records the files on each location. A connected location is rescanned and its rows replaced; a missing one keeps its rows. Background downloads consult the catalog, while real plays may save to whichever location is first available.

**Tech Stack:** Rust, rusqlite, Slint. No new dependencies.

**Spec:** the request of 2026-12-25, restated under Global Constraints. Builds on branch `feat/storage-locations-downloads`.

## Global Constraints

- A location that is gone is expected to come back. Its contents are remembered, not re-created elsewhere.
- A secondary location is not pre-filled with the primary's music. A track gets there when it is played (or newly downloaded by hand).
- When space runs out, the lowest play score goes first (`play_scores`: recent and frequent plays, 30-day half-life).
- Each switched-on location shows its fill order: 1, 2, …
- Adding a folder asks for the volume first. On a volume other than this Mac, recommend `<volume>/.cache/tidal-rust`, so files land in `/Volumes/Atlas/.cache/tidal-rust/TIDE Audio`.
- Downloads are never evicted. Saved audio stays encrypted.
- Build with `-j 2`, run targeted tests only, never focus a TIDE window. Commit only when asked.

## Pipeline

```
start / drive returns / save / delete
        │
        ▼
 scan connected locations ──► catalog (location, track, quality, bytes)
                                │        away locations keep their rows
                                ▼
          merged list = one entry per track, played from the highest priority copy
                                │
     ┌──────────────────────────┼───────────────────────────┐
     ▼                          ▼                           ▼
 screen list            background fills              a real play
 (connected only)       skip tracks known on          saves to the first
                        an away location              available location
                                                            │
                                                            ▼
                                             evict lowest play score first
```

## Review Focus

- Primary unplugged for a week: "Keep most played offline" must copy none of its tracks to the secondary (Task 2).
- The same track on both locations after the drive returns: listed once, played from priority 1 (Task 1).
- Files deleted from the card on another computer: its rows are replaced on return, not merged with old ones (Task 1).
- A different card mounted under the same name: rows are replaced, and files sealed with another key are not listed (Task 1).
- A read-only volume or folder chosen: refused when adding, with a message (Task 4).

---

### Task 1: Catalog and merged list

**Files:** Modify `crates/tide-cache/src/lib.rs`, `crates/tide-app/src/controller.rs`, `crates/tide-app/src/controller/storage.rs`

**Interfaces — Produces:**
- `pub struct SavedFile { pub track: String, pub quality: String, pub bytes: u64 }`
- `AudioCache::scan(&self) -> Vec<(PathBuf, Vec<SavedFile>)>`: connected locations only, readable files only, temporary folder excluded
- `MetadataCache::replace_saved_files(&self, dir: &str, files: &[SavedFile]) -> Result<(), CacheError>`
- `MetadataCache::tracks_saved_in(&self, dirs: &[String]) -> HashSet<String>`
- `MetadataCache::forget_saved_files(&self, dir: &str)`
- `Ctx::rescan(&self)` and `Ctx::away_tracks(&self) -> HashSet<String>` (in an away location and in no connected one)

- [ ] Write failing tests in `tide-cache`:
  - `rescan_replaces_a_locations_rows`: replace `dir` with [1, 2], then [2]; `tracks_saved_in(&[dir]) == {2}`
  - `an_away_location_keeps_its_rows`: replace A=[1], B=[2]; replace only B=[]; `tracks_saved_in(&[A]) == {1}`
  - `scan_skips_foreign_and_away`: a file with a flipped key id and a removed location are both absent; a track in two locations appears under each, and `saved_tracks()` holds it once
- [ ] Run `cargo test -p tide-cache -j 2`. Expected: compile failure on the missing items.
- [ ] Add table `saved_files(location TEXT, track_id TEXT, quality TEXT, bytes INTEGER, PRIMARY KEY(location, track_id, quality))` and the methods above. `replace_saved_files` is delete then insert in one transaction.
- [ ] Call `rescan` at startup, in `watch_drives` on any change, after a finished download, eviction, removal and Clear. `storage_remove` calls `forget_saved_files`.
- [ ] In `watch_drives`, redraw the page on screen after the rescan so a returning drive's music merges back in.
- [ ] Settings row detail for an away location: `Not connected · N tracks remembered`.
- [ ] Run `cargo test -p tide-cache -j 2` and `cargo test -p tide-app -j 2 --bin TIDE`. Expected: PASS.

### Task 2: Fill rules

**Files:** Modify `crates/tide-cache/src/lib.rs`, `crates/tide-app/src/controller.rs`, `crates/tide-app/src/controller/storage.rs`

**Interfaces — Consumes:** `Ctx::away_tracks`. **Produces:**
- `fn background_candidates(tracks: Vec<TrackItem>, away: &HashSet<String>) -> Vec<TrackItem>`
- `AudioCache::promote(&self, track_id: &str) -> std::io::Result<bool>`: copy a finished temporary file to `save_location()`; `false` when there is nothing to copy or nowhere to put it

- [ ] Write failing tests:
  - `background_fills_skip_what_is_on_an_away_drive`: tracks [1, 2], away {1} gives [2]
  - `promote_copies_a_played_temporary_file`: with a temp file and a connected location returns `true` and `get_cached` points into the location; with no location returns `false`
- [ ] Run them. Expected: compile failure.
- [ ] Apply `background_candidates` in `missing_most_played`. Make `download_next` skip `away_tracks()`, and remove `downloads.stored_in` with `set_download_stored`, which the catalog replaces.
- [ ] In `resolve_audio_for(for_playback = false)`, a track in `away_tracks()` is written to the temporary folder, so a gapless prefetch does not count as a play.
- [ ] After both `record_play` calls in `controller.rs`, call `promote`, then `trim_audio_cache`. If the prefetch is still downloading at that moment, promote when it finishes.
- [ ] Run the targeted tests. Expected: PASS.

### Task 3: Priority numbers

**Files:** Modify `crates/tide-app/ui/common.slint`, `ui/settings.slint`, `src/controller/storage.rs`

**Interfaces — Produces:** `StorageRow.priority: int` (0 = switched off); `fn priorities(enabled: &[bool]) -> Vec<i32>`

- [ ] Write failing test `numbers_count_switched_on_locations`: `priorities(&[true, false, true]) == [1, 0, 2]`
- [ ] Implement it; show the number between the drag handle and the name, `–` for 0. An away location keeps its number.
- [ ] Run `cargo test -p tide-app -j 2 --bin TIDE`. Expected: PASS.

### Task 4: Volume-first add

**Files:** Create `crates/tide-app/src/volumes.rs`, `crates/tide-app/ui/add-storage.slint`; modify `ui/app.slint`, `ui/common.slint`, `ui/settings.slint`, `src/controller/storage.rs`

**Interfaces — Produces:**
- `pub struct Volume { pub name: String, pub path: PathBuf, pub free: u64 }`
- `pub fn writable_volumes() -> Vec<Volume>`: entries of `/Volumes`, without the startup disk link, read-only mounts and hidden entries
- `pub fn recommended_folder(volume: &Path) -> PathBuf`: `volume.join(".cache/tidal-rust")`
- `pub fn check_writable(folder: &Path) -> std::io::Result<()>`: create the folder, write and delete a probe file

- [ ] Write failing tests:
  - `recommended_folder_on_atlas`: the location's `dir` is `/Volumes/Atlas/.cache/tidal-rust/TIDE Audio`
  - `a_read_only_folder_is_refused`: a temp folder with mode `0o500` makes `check_writable` return an error
- [ ] Run them. Expected: compile failure.
- [ ] Implement `volumes.rs`.
- [ ] Dialog, step 1: volumes with free space. Step 2: `Use recommended folder` (full path shown, preselected), `Choose another folder…` (picker starting on that volume), `Cancel`. On Windows and Linux, Add folder keeps opening the picker.
- [ ] Refuse a folder that fails `check_writable` with the notice `TIDE can't write to <path>`. A new location is added at priority 1, as now.
- [ ] Render the dialog and the numbered rows offscreen (as in `tests/now_playing_render.rs`) and look at them.

### Task 5: Ship

- [ ] Update `CHANGELOG.md`, bump the patch version, `cargo update --workspace --offline`.
- [ ] `CARGO_BUILD_JOBS=2 sh scripts/bundle-macos.sh release --install -r`
