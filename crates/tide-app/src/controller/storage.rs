//! Where saved audio goes, downloads, and download mode.

use super::*;
use crate::volumes::{check_writable, recommended_folder, writable_volumes};
use std::path::Path;
use tide_cache::{Location, free_bytes};

/// A drive or folder TIDE may keep audio on, in the listener's order.
#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct StorageLocation {
    /// The chosen folder; empty for this computer's own cache.
    pub path: String,
    pub limit_gb: f64,
    pub enabled: bool,
}

impl StorageLocation {
    pub fn internal(limit_gb: f64) -> Self {
        Self {
            path: String::new(),
            limit_gb,
            enabled: true,
        }
    }

    fn is_internal(&self) -> bool {
        self.path.is_empty()
    }

    fn name(&self) -> String {
        if self.is_internal() {
            return if cfg!(target_os = "macos") {
                "This Mac".into()
            } else {
                "This computer".into()
            };
        }
        let path = Path::new(&self.path);
        let folder = path
            .file_name()
            .map_or_else(|| self.path.clone(), |n| n.to_string_lossy().into_owned());
        let Some(volume) = path
            .strip_prefix("/Volumes")
            .ok()
            .and_then(|under| under.components().next())
        else {
            return folder;
        };
        let volume = volume.as_os_str().to_string_lossy().into_owned();
        if folder == volume || path == recommended_folder(&Path::new("/Volumes").join(&volume)) {
            volume
        } else {
            format!("{volume} · {folder}")
        }
    }

    fn location(&self) -> Option<Location> {
        let (root, dir) = if self.is_internal() {
            (
                dirs::cache_dir()?,
                tide_cache::default_audio_cache_dir().ok()?,
            )
        } else {
            let root = PathBuf::from(&self.path);
            let dir = audio_dir(&root);
            (root, dir)
        };
        Some(Location {
            root,
            dir,
            max_bytes: gb_to_bytes(self.limit_gb),
            enabled: self.enabled,
        })
    }
}

/// Where the files go inside a chosen folder. A folder of its own, because
/// unfinished downloads in it are deleted at launch.
fn audio_dir(root: &Path) -> PathBuf {
    if root.file_name().is_some_and(|n| n == "tidal-rust") {
        root.join("audio")
    } else {
        root.join("tidal-rust").join("audio")
    }
}

/// An earlier build used "TIDE Audio": move what is there.
fn adopt_old_folder(root: &Path) {
    let (old, new) = (root.join("TIDE Audio"), audio_dir(root));
    let Ok(entries) = std::fs::read_dir(&old) else {
        return;
    };
    if let Err(e) = std::fs::create_dir_all(&new) {
        tracing::warn!("could not create {}: {e}", new.display());
        return;
    }
    for entry in entries.flatten() {
        let dest = new.join(entry.file_name());
        if !dest.exists()
            && let Err(e) = std::fs::rename(entry.path(), dest)
        {
            tracing::warn!("could not move {}: {e}", entry.path().display());
        }
    }
    // Only goes when everything left.
    let _ = std::fs::remove_dir(old);
}

/// The limit a newly added location starts with: never less than what is
/// already in it, or adding it back would delete music.
fn initial_limit_gb(used_bytes: u64) -> f64 {
    (used_bytes as f64 / (1u64 << 30) as f64).ceil().max(100.0)
}

/// Tracks remembered on drives that are away. A copy in another quality
/// elsewhere does not count against that: the drive will bring this one back.
fn remembered_away(meta: &MetadataCache, locations: &[Location]) -> HashSet<String> {
    let away: Vec<String> = locations
        .iter()
        .filter(|l| !l.connected())
        .map(|l| l.dir.to_string_lossy().into_owned())
        .collect();
    meta.tracks_saved_in(&away)
}

/// Whether the tracks on screen are all of an album's. Download mode hides the
/// ones not saved, so downloading must ask for the full list.
pub(super) fn page_has_all_tracks(action: &str, downloaded_only: bool) -> bool {
    !(downloaded_only && action == "download")
}

/// Hand the listener's locations to the cache.
pub(super) fn apply(audio: &AudioCache, storage: &[StorageLocation], key_ready: bool) {
    // Without the key nothing saved could be opened again: save nothing.
    for location in storage.iter().filter(|l| !l.is_internal()) {
        adopt_old_folder(Path::new(&location.path));
    }
    let locations = if key_ready {
        storage
            .iter()
            .filter_map(StorageLocation::location)
            .collect()
    } else {
        Vec::new()
    };
    audio.set_locations(locations);
}

/// Encrypt what earlier versions saved in the clear, off the UI thread.
pub(super) fn adopt_plain_audio() {
    std::thread::spawn(|| {
        let (Ok(old), Ok(new)) = (
            tide_cache::plain_audio_cache_dir(),
            tide_cache::default_audio_cache_dir(),
        ) else {
            return;
        };
        let adopted = AudioCache::adopt_plain_files(&old, &new);
        if adopted > 0 {
            tracing::info!(adopted, "encrypted previously saved audio");
        }
    });
}

fn gb(bytes: u64) -> String {
    format!("{:.1} GB", bytes as f64 / (1024.0 * 1024.0 * 1024.0))
}

/// Fill order of each location: 1, 2, … for those switched on, 0 for the rest.
fn priorities(enabled: &[bool]) -> Vec<i32> {
    let mut next = 0;
    enabled
        .iter()
        .map(|&on| {
            if on {
                next += 1;
                next
            } else {
                0
            }
        })
        .collect()
}

/// What may be fetched without being asked for: not what is waiting on a drive
/// that is away, so one location is never refilled with another's music.
pub(super) fn background_candidates(
    tracks: Vec<TrackItem>,
    away: &HashSet<String>,
) -> Vec<TrackItem> {
    tracks
        .into_iter()
        .filter(|t| !away.contains(&t.id))
        .collect()
}

/// What download mode lets through.
pub(super) struct Saved {
    tracks: HashSet<String>,
    by_card: HashMap<String, Vec<String>>,
}

impl Saved {
    fn new(meta: &MetadataCache, tracks: HashSet<String>) -> Self {
        let mut by_card: HashMap<String, Vec<String>> = HashMap::new();
        for (source, id) in meta.download_sources() {
            if !source.is_empty() && tracks.contains(&id) {
                by_card.entry(source).or_default().push(id);
            }
        }
        let mut ids: Vec<_> = tracks.iter().collect();
        ids.sort();
        for track in ids.into_iter().filter_map(|id| meta.get_track(id).ok()?) {
            for (kind, id) in [("album", track.album_id), ("artist", track.artist_id)] {
                if let Some(id) = id {
                    let members = by_card.entry(pin_key(kind, &id)).or_default();
                    if !members.contains(&track.id) {
                        members.push(track.id.clone());
                    }
                }
            }
        }
        Self { tracks, by_card }
    }

    pub(super) fn card_tracks(&self, meta: &MetadataCache, card: &Card) -> Vec<TrackItem> {
        self.by_card
            .get(&pin_key(&card.kind, &card.id))
            .into_iter()
            .flatten()
            .filter_map(|id| meta.get_track(id).ok()?)
            .collect()
    }

    fn card(&self, card: &Card) -> bool {
        match card.kind.as_str() {
            "track" => self.tracks.contains(&card.id),
            "album" | "artist" | "playlist" | "mix" => {
                self.by_card.contains_key(&pin_key(&card.kind, &card.id))
            }
            "video" => false,
            _ => true,
        }
    }

    pub(super) fn cards(&self, cards: &[Card]) -> Vec<Card> {
        cards.iter().filter(|c| self.card(c)).cloned().collect()
    }

    pub(super) fn retain_tracks(&self, tracks: &mut Vec<TrackItem>) {
        tracks.retain(|t| self.tracks.contains(&t.id));
    }

    pub(super) fn sections(&self, sections: Vec<Section>) -> Vec<Section> {
        sections
            .into_iter()
            .filter_map(|mut section| {
                self.retain_tracks(&mut section.tracks);
                section.cards.retain(|c| self.card(c));
                (!section.tracks.is_empty() || !section.cards.is_empty()).then_some(section)
            })
            .collect()
    }
}

impl Ctx {
    pub(super) fn downloaded_only(&self) -> bool {
        self.settings.read().unwrap().downloaded_only
    }

    /// Remember what every connected location holds now.
    pub(super) fn rescan(&self) {
        for (dir, files) in self.audio.scan() {
            if let Err(e) = self
                .meta
                .replace_saved_files(&dir.to_string_lossy(), &files)
            {
                tracing::warn!("could not record what {} holds: {e}", dir.display());
            }
        }
    }

    /// Tracks kept on a drive that is away: they will be back.
    pub(super) fn away_tracks(&self) -> HashSet<String> {
        remembered_away(&self.meta, &self.audio.locations())
    }

    /// A track was really played: if it only went to the temporary folder,
    /// keep it in the first location available.
    pub(super) fn keep_played(&self, track_id: &str) {
        match self.audio.promote(track_id) {
            Ok(true) => self.trim_audio_cache(&[track_id.to_string()]),
            Ok(false) => {}
            Err(e) => tracing::warn!(track_id, "could not keep the played track: {e}"),
        }
    }

    /// Download the next track still missing. `false` when there is nothing
    /// that can be done now.
    async fn download_next(&self, failed: &HashSet<String>) -> Option<(String, bool)> {
        // Run here too: a download finishing in the background says nothing.
        tokio::task::block_in_place(|| self.rescan());
        self.api()?;
        // Nowhere to keep it: wait for the drive rather than fill another one.
        self.audio.save_location()?;
        let saved = self.audio.saved_tracks();
        let away = self.away_tracks();
        let id = self
            .meta
            .downloads()
            .into_iter()
            .find(|id| !saved.contains(id) && !away.contains(id) && !failed.contains(id))?;
        let ok = match self.resolve_audio_for(&id, AudioRequest::Download).await {
            // A temporary copy made while no drive was there is not a download:
            // try again once it has been swept.
            Ok(_) => self.audio.saved_tracks().contains(&id),
            Err(e) => {
                tracing::warn!(track_id = %id, "download failed: {e}");
                false
            }
        };
        Some((id, ok))
    }
}

impl Ui {
    /// Fetch downloads one at a time, for as long as the app runs.
    pub fn start_downloads(self: &Rc<Self>) {
        self.spawn(|ctx| async move {
            // A failure is retried after the next pause, not in a tight loop.
            let mut failed = HashSet::new();
            loop {
                match ctx.download_next(&failed).await {
                    Some((id, ok)) => {
                        if !ok {
                            failed.insert(id);
                        }
                    }
                    None => {
                        let _ = tokio::time::timeout(
                            Duration::from_secs(30),
                            ctx.download_wake.notified(),
                        )
                        .await;
                        failed.clear();
                    }
                }
            }
        });
    }

    /// Something was saved, removed or plugged in.
    fn storage_changed(self: &Rc<Self>) {
        let app = self.app();
        if self.ctx.downloaded_only() {
            self.present_sidebar();
        }
        if app.get_view() == "settings" {
            self.present_storage();
        } else if self.ctx.downloaded_only() {
            match self.current_page() {
                Some(Page::Tracks) => self.update_tracks(Vec::new(), "Tracks"),
                _ if app.get_view() == "grid" => self.present_grid(),
                Some(Page::Detail(card)) => {
                    if let Some(saved) = self.saved() {
                        self.update_tracks(saved.card_tracks(&self.ctx.meta, &card), &card.title);
                    }
                    let artist = match card.kind.as_str() {
                        "artist" => card.id,
                        "album" => app.get_page_artist().id.to_string(),
                        _ => return,
                    };
                    if let Some(cards) = self.cached_list(&format!("artist-albums:{artist}")) {
                        self.present_artist_releases(false, cards);
                    }
                    if card.kind == "artist"
                        && let Some(cards) = self.cached_list(&format!("artist-singles:{artist}"))
                    {
                        self.present_artist_releases(true, cards);
                    }
                    if let Some(cards) = self.cached_list(&format!("artist-similar:{artist}")) {
                        self.present_related_artists(cards);
                    }
                }
                Some(Page::Search(query)) => {
                    let key = query.to_lowercase();
                    for shelf in [
                        Shelf::SearchAlbums,
                        Shelf::SearchPlaylists,
                        Shelf::SearchVideos,
                    ] {
                        if let Some(cards) = self.cached_list(&format!("{}:{key}", shelf.key())) {
                            self.present_shelf(shelf, cards);
                        }
                    }
                    if let Some(cards) = self.cached_list(&format!("search-catalog:{key}")) {
                        self.present_search_catalog(cards);
                    }
                    if let Some(mut tracks) =
                        self.cached_list::<TrackItem>(&format!("search:{key}"))
                    {
                        self.prioritize_search_results(&mut tracks);
                        self.update_tracks(tracks, "Search");
                    }
                }
                Some(Page::Later) if app.get_view() == "tracks" => {
                    self.apply_filter(&app.get_filter_text())
                }
                Some(Page::Later) => {
                    let items = self.state.borrow().later.clone();
                    self.present_later(items);
                }
                Some(Page::ArtistTracks(card)) => {
                    if let Some(tracks) = self.cached_list(&format!("tracks:artist:{}", card.id)) {
                        self.update_tracks(tracks, "Top Tracks");
                    }
                }
                _ => {
                    let source = self.state.borrow().sections_source.clone();
                    if let Some((generation, key)) = source
                        && self.state.borrow().page_gen == generation
                        && let Some(sections) = self.cached_list(&key)
                    {
                        self.show_sections(&key, generation, sections);
                    }
                }
            }
        }
    }

    fn cached_list<T: serde::de::DeserializeOwned>(&self, key: &str) -> Option<Vec<T>> {
        serde_json::from_str(&self.ctx.meta.get_json(key)?).ok()
    }

    pub(super) fn download_tracks(
        self: &Rc<Self>,
        tracks: &[TrackItem],
        card: Option<&str>,
        title: &str,
    ) {
        if let Err(e) = self.ctx.meta.add_downloads(tracks, card) {
            tracing::warn!("could not record the download: {e}");
            return;
        }
        let text = if self.ctx.audio.save_location().is_some() {
            format!("Downloading “{title}”")
        } else {
            format!("“{title}” will download when a storage location is available")
        };
        crate::alerts::notice(&self.app(), &text);
        self.ctx.download_wake.notify_one();
        self.storage_changed();
    }

    /// Delete these downloads, except what is playing.
    pub(super) fn remove_downloads(
        self: &Rc<Self>,
        tracks: &[TrackItem],
        card: Option<&str>,
        title: &str,
    ) {
        let ids: Vec<String> = tracks.iter().map(|t| t.id.clone()).collect();
        let ids = match self.ctx.meta.remove_downloads(&ids, card) {
            Ok(ids) => ids,
            Err(e) => {
                tracing::warn!("could not remove the download: {e}");
                return;
            }
        };
        let playing = self.ctx.player.current_id();
        for id in ids.iter().filter(|id| playing.as_ref() != Some(id)) {
            self.ctx.audio.remove(id);
        }
        self.ctx.rescan();
        crate::alerts::notice(&self.app(), &format!("Removed “{title}” from downloads"));
        self.storage_changed();
    }

    /// A drive was plugged in or pulled out: redraw what depends on it.
    pub(super) fn watch_drives(self: &Rc<Self>) {
        let connected: Vec<bool> = self
            .ctx
            .audio
            .locations()
            .iter()
            .map(Location::connected)
            .collect();
        let changed = {
            let mut st = self.state.borrow_mut();
            let changed = !st.drives.is_empty() && st.drives != connected;
            st.drives = connected;
            changed
        };
        if !changed {
            if self.ctx.audio.take_saved_change() {
                self.storage_changed();
            }
            return;
        }
        // A returning drive's music merges back into the list.
        let storage = self.ctx.settings.read().unwrap().storage.clone();
        apply(&self.ctx.audio, &storage, self.ctx.key_ready);
        self.ctx.rescan();
        self.ctx.download_wake.notify_one();
        self.storage_changed();
    }

    /// What may be shown, when download mode is on.
    pub(super) fn saved(&self) -> Option<Saved> {
        if !self.ctx.downloaded_only() {
            return None;
        }
        Some(Saved::new(&self.ctx.meta, self.ctx.audio.saved_tracks()))
    }

    /// Every saved track: downloads in the order asked for, then the rest.
    fn saved_tracks(&self, mut saved: HashSet<String>) -> Vec<TrackItem> {
        let mut ids: Vec<String> = self
            .ctx
            .meta
            .downloads()
            .into_iter()
            .filter(|id| saved.remove(id))
            .collect();
        let mut rest: Vec<String> = saved.into_iter().collect();
        rest.sort();
        ids.append(&mut rest);
        ids.iter()
            .filter_map(|id| self.ctx.meta.get_track(id).ok()?)
            .collect()
    }

    /// The rows a track table may show. In download mode the Tracks page lists
    /// everything saved, and other tables only what is saved of theirs.
    pub(super) fn visible_tracks(&self, mut tracks: Vec<TrackItem>) -> Vec<TrackItem> {
        if !self.ctx.downloaded_only() {
            return tracks;
        }
        let saved = self.ctx.audio.saved_tracks();
        let on_tracks_page = {
            let st = self.state.borrow();
            matches!(st.history.get(st.hist_pos), Some(Page::Tracks))
        };
        if on_tracks_page {
            return filter_tracks(&self.saved_tracks(saved), &self.app().get_filter_text());
        }
        tracks.retain(|t| saved.contains(&t.id));
        tracks
    }

    pub(super) fn set_downloaded_only(self: &Rc<Self>, on: bool) {
        self.update_settings(|s| s.downloaded_only = on);
        self.present_sidebar();
        if on {
            self.navigate_key("tracks");
            return;
        }
        if let Some(page) = self.current_page() {
            self.show(page, false);
        }
    }

    /// The storage list in Settings.
    pub(super) fn present_storage(&self) {
        let app = self.app();
        let storage = self.ctx.settings.read().unwrap().storage.clone();
        let target = self.ctx.audio.save_location().map(|l| l.dir);
        let order = priorities(&storage.iter().map(|s| s.enabled).collect::<Vec<_>>());
        let rows: Vec<crate::StorageRow> = storage
            .iter()
            .zip(order)
            .filter_map(|(s, priority)| {
                let location = s.location()?;
                let connected = location.connected();
                let mut detail = if connected {
                    let free = free_bytes(&location.root)
                        .map_or(String::new(), |b| format!(" · {} free", gb(b)));
                    format!("{} saved{free}", gb(location.used()))
                } else {
                    let remembered = self
                        .ctx
                        .meta
                        .tracks_saved_in(&[location.dir.to_string_lossy().into_owned()])
                        .len();
                    format!("Not connected · {remembered} tracks remembered")
                };
                if target.as_ref() == Some(&location.dir) {
                    detail.push_str(" · new music goes here");
                }
                Some(crate::StorageRow {
                    priority,
                    name: s.name().into(),
                    detail: detail.into(),
                    limit: format!("{}", s.limit_gb).into(),
                    enabled: s.enabled,
                    connected,
                    removable: !s.is_internal(),
                })
            })
            .collect();
        app.set_storage(ModelRc::new(VecModel::from(rows)));
        let downloads = self.ctx.meta.download_ids();
        let saved = self.ctx.audio.saved_tracks();
        let waiting = downloads.iter().filter(|id| !saved.contains(*id)).count();
        let status = if !self.ctx.key_ready {
            "The Keychain did not open, so nothing is being saved. Restart TIDE to try again."
                .to_string()
        } else if target.is_none() {
            "No location is switched on and connected: music streams and nothing is kept."
                .to_string()
        } else {
            let mut text = format!("{} saved · {} downloaded", saved.len(), downloads.len());
            if waiting > 0 {
                text.push_str(&format!(" · {waiting} waiting"));
            }
            text
        };
        app.set_cache_info(status.into());
    }

    fn change_storage(self: &Rc<Self>, change: impl FnOnce(&mut Vec<StorageLocation>)) {
        self.update_settings(|s| change(&mut s.storage));
        let storage = self.ctx.settings.read().unwrap().storage.clone();
        apply(&self.ctx.audio, &storage, self.ctx.key_ready);
        self.ctx.trim_audio_cache(&[]);
        self.ctx.rescan();
        self.present_storage();
        self.ctx.download_wake.notify_one();
    }

    pub(super) fn storage_move(self: &Rc<Self>, from: i32, to: i32) {
        self.change_storage(|list| {
            let (Ok(from), Ok(to)) = (usize::try_from(from), usize::try_from(to.max(0))) else {
                return;
            };
            if from < list.len() {
                let item = list.remove(from);
                list.insert(to.min(list.len()), item);
            }
        });
    }

    pub(super) fn storage_toggle(self: &Rc<Self>, index: i32, on: bool) {
        self.change_storage(|list| {
            if let Some(item) = list.get_mut(index as usize) {
                item.enabled = on;
            }
        });
    }

    pub(super) fn storage_limit(self: &Rc<Self>, index: i32, text: &str) {
        let parsed = text
            .trim()
            .trim_end_matches(|c: char| c.is_alphabetic() || c == ' ')
            .replace(',', ".")
            .parse::<f64>();
        let Ok(limit) = parsed.map(|gb| (gb.clamp(0.5, 4000.0) * 10.0).round() / 10.0) else {
            self.present_storage();
            return;
        };
        self.change_storage(|list| {
            if let Some(item) = list.get_mut(index as usize) {
                item.limit_gb = limit;
            }
        });
    }

    /// Forget a location. Its files stay on the drive.
    pub(super) fn storage_remove(self: &Rc<Self>, index: i32) {
        let forgotten = self
            .ctx
            .settings
            .read()
            .unwrap()
            .storage
            .get(index as usize)
            .filter(|l| !l.is_internal())
            .and_then(StorageLocation::location);
        if let Some(location) = forgotten {
            self.ctx
                .meta
                .forget_saved_files(&location.dir.to_string_lossy());
        }
        self.change_storage(|list| {
            let index = index as usize;
            if list.get(index).is_some_and(|l| !l.is_internal()) {
                list.remove(index);
            }
        });
    }

    pub(super) fn storage_open(&self, index: i32) {
        let dir = self
            .ctx
            .settings
            .read()
            .unwrap()
            .storage
            .get(index as usize)
            .and_then(StorageLocation::location)
            .filter(Location::connected)
            .map(|l| l.dir);
        let Some(dir) = dir else { return };
        let _ = std::fs::create_dir_all(&dir);
        if let Err(e) = open::that_detached(&dir) {
            tracing::warn!("could not open {}: {e}", dir.display());
        }
    }

    /// Ask for the drive first, where drives can be listed.
    pub(super) fn storage_add(self: &Rc<Self>) {
        let volumes = writable_volumes();
        if volumes.is_empty() {
            self.pick_folder(None);
            return;
        }
        let rows: Vec<crate::VolumeRow> = volumes
            .iter()
            .map(|v| crate::VolumeRow {
                name: v.name.as_str().into(),
                detail: format!("{} free", gb(v.free)).into(),
                path: v.path.to_string_lossy().as_ref().into(),
                recommended: recommended_folder(&v.path)
                    .join("audio")
                    .to_string_lossy()
                    .as_ref()
                    .into(),
            })
            .collect();
        let app = self.app();
        app.set_add_volumes(ModelRc::new(VecModel::from(rows)));
        app.set_add_volume(-1);
        app.set_add_storage_open(true);
    }

    pub(super) fn storage_use_recommended(self: &Rc<Self>, volume: &str) {
        self.app().set_add_storage_open(false);
        self.add_location(&recommended_folder(Path::new(volume)));
    }

    /// The folder picker, starting on `volume` when one was chosen.
    pub(super) fn storage_choose_folder(self: &Rc<Self>, volume: &str) {
        self.app().set_add_storage_open(false);
        self.pick_folder((!volume.is_empty()).then(|| PathBuf::from(volume)));
    }

    fn pick_folder(self: &Rc<Self>, start: Option<PathBuf>) {
        let ui = self.clone();
        let _ = slint::spawn_local(async move {
            let mut dialog =
                rfd::AsyncFileDialog::new().set_title("Choose a folder for TIDE's music");
            if let Some(start) = start {
                dialog = dialog.set_directory(start);
            }
            if let Some(folder) = dialog.pick_folder().await {
                ui.add_location(folder.path());
            }
        });
    }

    fn add_location(self: &Rc<Self>, folder: &Path) {
        if let Err(e) = check_writable(&audio_dir(folder)) {
            tracing::warn!("cannot write to {}: {e}", folder.display());
            crate::alerts::notice(
                &self.app(),
                &format!("TIDE can’t write to {}", folder.display()),
            );
            return;
        }
        let used = Location {
            root: folder.to_path_buf(),
            dir: audio_dir(folder),
            max_bytes: 0,
            enabled: true,
        }
        .used();
        let path = folder.to_string_lossy().into_owned();
        self.change_storage(|list| {
            if !list.iter().any(|l| l.path == path) {
                // A newly added drive is what the listener wants used.
                list.insert(
                    0,
                    StorageLocation {
                        limit_gb: initial_limit_gb(used),
                        path,
                        enabled: true,
                    },
                );
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn locations_keep_the_listeners_folder_and_name() {
        let drive = StorageLocation {
            path: "/Volumes/Atlas".into(),
            limit_gb: 100.0,
            enabled: true,
        };
        assert_eq!(drive.name(), "Atlas");
        let location = drive.location().unwrap();
        assert_eq!(location.dir, Path::new("/Volumes/Atlas/tidal-rust/audio"));
        assert_eq!(location.max_bytes, gb_to_bytes(100.0));
    }

    #[test]
    fn a_new_location_is_never_limited_below_what_it_holds() {
        assert_eq!(initial_limit_gb(0), 100.0);
        assert_eq!(initial_limit_gb(250 * (1 << 30) + 1), 251.0);
    }

    #[test]
    fn another_quality_elsewhere_does_not_make_an_away_track_fetchable() {
        let meta = MetadataCache::in_memory().unwrap();
        let gone = std::env::temp_dir().join("tide_no_such_drive");
        let file = tide_cache::SavedFile {
            track: "1".into(),
            quality: "MAX".into(),
            bytes: 1,
        };
        meta.replace_saved_files(&gone.to_string_lossy(), &[file])
            .unwrap();
        let location = Location {
            root: gone.clone(),
            dir: gone,
            max_bytes: 1,
            enabled: true,
        };
        assert_eq!(
            remembered_away(&meta, &[location]),
            ["1".to_string()].into()
        );
    }

    #[test]
    fn downloading_an_album_in_download_mode_takes_every_track() {
        assert!(!page_has_all_tracks("download", true));
        assert!(page_has_all_tracks("download", false));
        assert!(page_has_all_tracks("play", true));
    }

    #[test]
    fn a_late_old_folder_still_moves_beside_newer_music() {
        let root = std::env::temp_dir().join(format!("tide_late_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("TIDE Audio")).unwrap();
        std::fs::create_dir_all(audio_dir(&root)).unwrap();
        std::fs::write(root.join("TIDE Audio/7_MAX.audio"), b"x").unwrap();

        adopt_old_folder(&root);

        assert!(audio_dir(&root).join("7_MAX.audio").is_file());
        assert!(!root.join("TIDE Audio").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn a_drive_is_named_after_itself_not_its_cache_folder() {
        let at = |path: &str| {
            StorageLocation {
                path: path.into(),
                limit_gb: 1.0,
                enabled: true,
            }
            .name()
        };
        assert_eq!(at("/Volumes/Atlas/.cache/tidal-rust"), "Atlas");
        assert_eq!(at("/Volumes/Atlas/Music"), "Atlas · Music");
        assert_eq!(at("/Users/me/Music"), "Music");
    }

    #[test]
    fn a_tidal_rust_folder_is_not_nested_again() {
        assert_eq!(
            audio_dir(Path::new("/Volumes/Atlas/.cache/tidal-rust")),
            Path::new("/Volumes/Atlas/.cache/tidal-rust/audio")
        );
    }

    #[test]
    fn music_in_the_old_folder_moves_to_the_new_one() {
        let root = std::env::temp_dir().join(format!("tide_rename_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        std::fs::create_dir_all(root.join("TIDE Audio")).unwrap();
        std::fs::write(root.join("TIDE Audio/7_MAX.audio"), b"x").unwrap();

        adopt_old_folder(&root);

        assert!(audio_dir(&root).join("7_MAX.audio").is_file());
        assert!(!root.join("TIDE Audio").exists());
        let _ = std::fs::remove_dir_all(root);
    }

    #[test]
    fn background_fills_skip_what_is_on_an_away_drive() {
        let track = |id: &str| TrackItem {
            id: id.into(),
            ..Default::default()
        };
        let left = background_candidates(vec![track("1"), track("2")], &["1".to_string()].into());
        let ids: Vec<&str> = left.iter().map(|t| t.id.as_str()).collect();
        assert_eq!(ids, ["2"]);
    }

    #[test]
    fn numbers_count_switched_on_locations() {
        assert_eq!(priorities(&[true, false, true]), [1, 0, 2]);
    }

    #[tokio::test]
    async fn saved_changes_refresh_the_open_list_and_search_without_navigation() {
        i_slint_backend_testing::init_no_event_loop();
        let root = std::env::temp_dir().join(format!("tide_list_{}", std::process::id()));
        std::fs::create_dir(&root).unwrap();
        let ctx = Ctx::with_caches(
            TidalService::new().unwrap(),
            Settings {
                downloaded_only: true,
                ..Default::default()
            },
            MetadataCache::in_memory().unwrap(),
            AudioCache::with_dir(root.join("audio"), 1_000_000).unwrap(),
            ImageCache::with_dir(root.join("art")).unwrap(),
            true,
        )
        .unwrap();
        let ui = Ui::install(&MainWindow::new().unwrap(), ctx.clone());
        let app = ui.app();
        let track = TrackItem {
            id: "42".into(),
            title: "Example".into(),
            album_id: Some("a".into()),
            artist_id: Some("s".into()),
            ..Default::default()
        };
        ctx.meta
            .add_downloads(std::slice::from_ref(&track), Some("playlist:p"))
            .unwrap();
        ui.show(Page::Tracks, true);
        app.set_filter_text("Example".into());
        ui.sort_tracks(TrackSortColumn::Title);
        assert_eq!(app.get_tracks().row_count(), 0);
        let stream = root.join("audio.stream");
        std::fs::create_dir(&stream).unwrap();
        tide_vault::write(&stream.join("42_MAX.audio"), b"fixture").unwrap();
        assert!(ctx.audio.promote("42").unwrap());
        ui.watch_drives();
        assert_eq!(app.get_tracks().row_count(), 1);
        assert_eq!(app.get_filter_text(), "Example");
        assert_eq!(app.get_track_sort_column(), TrackSortColumn::Title);

        let releases = vec![
            Card {
                kind: "album".into(),
                id: "a".into(),
                ..Default::default()
            },
            Card {
                kind: "album".into(),
                id: "b".into(),
                ..Default::default()
            },
        ];
        ctx.meta
            .put_json(
                "artist-albums:s",
                &serde_json::to_string(&releases).unwrap(),
            )
            .unwrap();
        ui.show(
            Page::Detail(Card {
                kind: "artist".into(),
                id: "s".into(),
                ..Default::default()
            }),
            true,
        );
        assert_eq!(app.get_artist_albums().row_count(), 1);
        assert_eq!(app.get_artist_albums().row_data(0).unwrap().id, "a");
        let playlist = Card {
            kind: "playlist".into(),
            id: "p".into(),
            ..Default::default()
        };
        let cards = serde_json::to_string(&[playlist]).unwrap();
        ctx.meta
            .put_json("search-playlists:example", &cards)
            .unwrap();
        ctx.meta.put_json("search-catalog:example", &cards).unwrap();
        ui.show(Page::Search("Example".into()), true);
        assert_eq!(app.get_search_playlists().row_count(), 1);
        assert_eq!(app.get_search_cards().row_count(), 1);
        app.set_search_tab(2);
        app.set_scroll_y(-50.);
        let revision = app.get_page_revision();
        ui.remove_downloads(&[], Some("playlist:p"), "Playlist");
        assert_eq!(app.get_search_playlists().row_count(), 0);
        assert_eq!(app.get_search_cards().row_count(), 0);
        assert_eq!(app.get_search_tab(), 2);
        assert_eq!(app.get_page_revision(), revision);
        assert_eq!(app.get_scroll_y(), -50.);
        assert_eq!(
            ctx.resolve_audio("42").await.unwrap_err(),
            "This track is no longer available locally"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn download_mode_shows_only_what_is_saved() {
        let meta = MetadataCache::in_memory().unwrap();
        let tracks = [
            TrackItem {
                id: "1".into(),
                album_id: Some("a".into()),
                ..Default::default()
            },
            TrackItem {
                id: "2".into(),
                album_id: Some("b".into()),
                ..Default::default()
            },
        ];
        meta.add_downloads(&tracks, Some("playlist:p")).unwrap();
        meta.add_downloads(&tracks[1..], Some("playlist:q"))
            .unwrap();
        let saved = Saved::new(&meta, ["1".to_string()].into());
        let card = |kind: &str, id: &str| Card {
            kind: kind.into(),
            id: id.into(),
            ..Default::default()
        };
        let playlist = card("playlist", "p");
        let queue = saved.card_tracks(&meta, &playlist);
        assert_eq!(queue.len(), 1);
        assert_eq!(queue[0].id, "1");
        assert!(!Saved::new(&meta, HashSet::new()).card(&playlist));
        let shown = saved.cards(&[
            card("album", "a"),
            card("album", "b"),
            card("playlist", "p"),
            card("playlist", "q"),
            card("video", "v"),
            card("folder", "f"),
        ]);
        let ids: Vec<&str> = shown.iter().map(|c| c.id.as_str()).collect();
        assert_eq!(ids, ["a", "p", "f"]);
    }
}
