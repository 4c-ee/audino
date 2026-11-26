use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::time::Duration;
use crate::background::{
    QueueScanResult, TrackAssetRequest, TrackAssetResult, is_audio_file, pre_resize_for_art,
    spawn_queue_scanner, spawn_track_asset_loader,
};
use crate::player::Player;
use crate::metadata::MetadataProvider;
use crate::lyrics::LyricLine;
use ratatui_image::picker::Picker;
use ratatui_image::protocol::Protocol;
use ratatui::widgets::ListState;
use souvlaki::{
    MediaControlEvent, MediaControls, MediaMetadata, MediaPlayback, MediaPosition, PlatformConfig,
};
use rand::seq::SliceRandom;
use std::path::Path;

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum Focus {
    Tree,
    Queue,
    QueueControls,
    Player,
}

#[derive(Debug, PartialEq, Clone, Copy)]
pub enum SortMethod {
    Track,
    Artist,
    Album,
    Title,
    Added,
    Shuffle,
}

use crate::metadata::TrackMetadata;

/// Number of controls in the QueueControls panel (Shuffle, Clear, Sort).
const CONTROL_COUNT: usize = 3;

/// Lowercase sort keys for a queue item, computed once per sort
/// (Schwartzian transform) instead of per comparison.
struct SortKey {
    track: String,
    artist: String,
    album: String,
    title: String,
}

impl SortKey {
    fn from_item(item: &QueueItem) -> Self {
        Self {
            track: item.meta.track_number.as_deref().unwrap_or("").to_lowercase(),
            artist: item.meta.artist.as_deref().unwrap_or("").to_lowercase(),
            album: item.meta.album.as_deref().unwrap_or("").to_lowercase(),
            title: item.meta.title.as_deref().unwrap_or("").to_lowercase(),
        }
    }
}

#[derive(Debug, Clone)]
pub struct QueueItem {
    pub path: PathBuf,
    pub id: usize,
    pub meta: Arc<TrackMetadata>,
}

impl QueueItem {
    pub fn new(path: PathBuf, id: usize, meta: Arc<TrackMetadata>) -> Self {
        Self { path, id, meta }
    }
}

#[derive(Clone)]
pub struct CachedFolderEntry {
    pub is_dir: bool,
    pub name: String,
}

#[derive(Clone)]
pub struct CachedQueueEntry {
    pub track_str: String,
    pub artist: String,
    pub album: String,
    pub title: String,
}

pub struct App {
    pub player: Player,
    pub metadata: MetadataProvider,
    pub picker: Picker,
    pub current_album_art: Option<Arc<image::DynamicImage>>,
    pub current_protocol: Option<Protocol>,
    pub last_art_area: Option<(u16, u16)>,
    pub lyrics: Vec<LyricLine>,
    pub lyrics_path: Option<PathBuf>,
    pub running: bool,
    pub library_path: PathBuf,
    pub queue: Vec<QueueItem>,
    pub next_id: usize,
    pub sort_method: SortMethod,
    pub current_index: Option<usize>,
    pub folder_items: Vec<PathBuf>,
    pub selected_folder_index: usize,
    pub folder_tree_state: ListState,
    pub focus: Focus,
    pub selected_queue_index: usize,
    pub is_moving_track: bool,
    pub selected_control_index: usize,
    pub queue_state: ListState,
    pub show_hidden: bool,
    pub is_searching: bool,
    pub search_query: String,
    pub placeholder_img: Arc<image::DynamicImage>,
    pub controls: Option<MediaControls>,
    pub mpris_rx: Receiver<MediaControlEvent>,
    pub folder_items_dirty: bool,
    pub queue_items_dirty: bool,
    pub folder_items_cache: Option<Vec<CachedFolderEntry>>,
    pub folder_items_cache_area: Option<(u16, u16)>,
    pub queue_items_cache: Option<Vec<CachedQueueEntry>>,
    pub queue_items_cache_area: Option<(u16, u16)>,
    tick_render_cache: TickRenderCache,
    pub last_mpris_playback: Option<MediaPlayback>,
    pub last_mpris_metadata_path: Option<PathBuf>,
    pub mpris_metadata_pending: bool,
    pub last_mpris_position_ms: u128,
    pub last_mpris_volume: Option<f64>,
    folder_selections: HashMap<PathBuf, PathBuf>,
    queue_scan_tx: Sender<PathBuf>,
    queue_scan_rx: Receiver<QueueScanResult>,
    play_pending_queue_add: bool,
    track_asset_tx: Sender<TrackAssetRequest>,
    track_asset_rx: Receiver<TrackAssetResult>,
}

pub struct TickRenderCache {
    pub position: f64,
    pub duration: f64,
    pub volume: f64,
    pub muted: bool,
}

impl App {
    pub fn new(library_path: PathBuf, mpv_options: &[String]) -> Self {
        let picker = Picker::from_query_stdio().unwrap_or_else(|_| Picker::halfblocks());

        let placeholder_bytes = include_bytes!("../placeholder.png");
        let placeholder_full = image::load_from_memory(placeholder_bytes)
            .expect("Failed to load embedded placeholder.png");
        let placeholder_img = Arc::new(pre_resize_for_art(&placeholder_full));

        let metadata = MetadataProvider::new();
        let cached_metadata = metadata.cached_metadata_snapshot();
        let art_cache_dir = metadata.art_cache_dir();
        let (queue_scan_tx, queue_scan_rx) =
            spawn_queue_scanner(cached_metadata, art_cache_dir);
        let (track_asset_tx, track_asset_rx) = spawn_track_asset_loader();

        let (mpris_tx, mpris_rx) = mpsc::channel();
        let config_mpris = PlatformConfig {
            dbus_name: "audino",
            display_name: "audino",
            hwnd: None,
        };

        let mut controls = MediaControls::new(config_mpris).ok();
        if let Some(ref mut c) = controls {
            c.attach(move |event| {
                mpris_tx.send(event).ok();
            })
            .ok();
        }

        let mut app = Self {
            player: Player::new(mpv_options),
            metadata,
            picker,
            current_album_art: None,
            current_protocol: None,
            last_art_area: None,
            lyrics: Vec::new(),
            lyrics_path: None,
            running: true,
            library_path: library_path.clone(),
            queue: Vec::new(),
            next_id: 0,
            sort_method: SortMethod::Added,
            current_index: None,
            folder_items: Vec::new(),
            selected_folder_index: 0,
            folder_tree_state: ListState::default(),
            focus: Focus::Tree,
            selected_queue_index: 0,
            is_moving_track: false,
            selected_control_index: 0,
            queue_state: ListState::default(),
            show_hidden: false,
            is_searching: false,
            search_query: String::new(),
            placeholder_img,
            controls,
            mpris_rx,
            folder_items_dirty: true,
            queue_items_dirty: true,
            folder_items_cache: None,
            folder_items_cache_area: None,
            queue_items_cache: None,
            queue_items_cache_area: None,
            tick_render_cache: TickRenderCache {
                position: 0.0,
                duration: 0.0,
                volume: 100.0,
                muted: false,
            },
            last_mpris_playback: None,
            last_mpris_metadata_path: None,
            mpris_metadata_pending: false,
            last_mpris_position_ms: 0,
            last_mpris_volume: None,
            folder_selections: HashMap::new(),
            queue_scan_tx,
            queue_scan_rx,
            play_pending_queue_add: false,
            track_asset_tx,
            track_asset_rx,
        };
        app.update_folder_items();
        app.select_folder_index(0);
        app.queue_state.select(Some(0));
        app
    }

    /// Add a file immediately or schedule a directory scan on the background
    /// worker. Returns true when the item was queued synchronously.
    pub fn add_to_queue(&mut self, path: PathBuf) -> bool {
        if path.is_file() {
            if let Ok(meta) = self.metadata.get_metadata(&path) {
                self.queue.push(QueueItem::new(path, self.next_id, meta));
                self.next_id += 1;
                self.queue_items_dirty = true;
                return true;
            }
        } else if path.is_dir() {
            if self.queue_scan_tx.send(path).is_err() {
                crate::log!("Queue scanner: worker is no longer running");
            }
        }
        false
    }

    pub fn update_folder_items(&mut self) {
        self.folder_items = std::fs::read_dir(&self.library_path)
            .map(|rd| {
                rd.filter_map(|e| e.ok())
                    .map(|e| {
                        let p = e.path();
                        if !self.show_hidden {
                            if let Some(name) = p.file_name().and_then(|n| n.to_str()) {
                                if name.starts_with('.') {
                                    return None;
                                }
                            }
                        }
                        if p.is_dir() || is_audio_file(&p) {
                            Some(p)
                        } else {
                            None
                        }
                    })
                    .flatten()
                    .collect()
            })
            .unwrap_or_default();
        // Schwartzian transform: lowercase each path once, then sort indices.
        let mut order: Vec<(String, usize)> = self
            .folder_items
            .iter()
            .enumerate()
            .map(|(i, p)| (p.to_string_lossy().to_lowercase(), i))
            .collect();
        order.sort();
        let mut reordered = Vec::with_capacity(self.folder_items.len());
        for (_, i) in order {
            reordered.push(self.folder_items[i].clone());
        }
        self.folder_items = reordered;
        self.folder_items_dirty = true;
    }

    pub fn play_index(&mut self, index: usize) {
        crate::log!("App: Attempting to play index {}", index);
        if let Some(item) = self.queue.get(index) {
            let path = item.path.clone();
            if let Err(_e) = self.player.play(&path.to_string_lossy()) {
                crate::log!("App: Error playing file: {:?}", _e);
            } else {
                self.current_index = Some(index);
                self.load_track_assets(&path);
                self.last_mpris_playback = None;
                self.last_mpris_metadata_path = None;
                self.mpris_metadata_pending = false;
                self.update_mpris_metadata(&path);
            }
        } else {
            crate::log!("App: Index not found in queue");
        }
    }

    pub fn toggle_pause(&mut self) {
        if self.current_index.is_some() {
            let paused = self.player.get_paused().unwrap_or(false);
            self.player.pause(!paused).ok();
        }
    }

    pub fn toggle_mute(&mut self) {
        let muted = self.player.get_muted().unwrap_or(false);
        self.player.set_muted(!muted).ok();
    }

    pub fn restart_track(&mut self) {
        if self.current_index.is_some() && !self.player.is_empty() {
            self.player.seek(0.0).ok();
        }
    }

    pub fn tick(&mut self) {
        self.poll_queue_scanner();
        self.poll_track_assets();

        if self.player.is_empty() {
            if let Some(current) = self.current_index {
                let next = current + 1;
                if next < self.queue.len() {
                    crate::log!("App: Auto-playing next track");
                    self.play_index(next);
                } else {
                    self.current_index = None;
                    self.clear_track_assets();
                }
            }
        }
        let pos = self.player.get_position().unwrap_or(0.0);
        let dur = self.player.get_duration().unwrap_or(0.0);
        let vol = self.player.get_volume().unwrap_or(100.0);
        let muted = self.player.get_muted().unwrap_or(false);
        self.tick_render_cache.position = pos;
        self.tick_render_cache.duration = dur;
        self.tick_render_cache.volume = vol;
        self.tick_render_cache.muted = muted;
        self.update_mpris_playback();
        self.update_mpris_volume(vol);

        if self.mpris_metadata_pending {
            if let Some(idx) = self.current_index {
                if let Some(item) = &self.queue.get(idx) {
                    let path = item.path.clone();
                    if self.player.get_duration().ok().is_some() {
                        self.update_mpris_metadata(&path);
                    }
                }
            }
        }
    }

    fn clear_track_assets(&mut self) {
        self.current_album_art = None;
        self.current_protocol = None;
        self.last_art_area = None;
        self.lyrics_path = None;
        self.lyrics.clear();
    }

    fn load_track_assets(&mut self, path: &Path) {
        // Clear the previous track's assets immediately. Decoding, resizing,
        // and lyric parsing are performed by the background asset worker.
        self.clear_track_assets();

        let request = TrackAssetRequest {
            path: path.to_path_buf(),
            art_cache_path: self.metadata.album_art_path(path),
            album_art_checked: self.metadata.album_art_is_checked(path),
        };
        if self.track_asset_tx.send(request).is_err() {
            crate::log!("Track assets: worker is no longer running");
        }
    }

    pub fn play_selected_tree(&mut self) {
        if let Some(path) = self.folder_items.get(self.selected_folder_index).cloned() {
            let old_len = self.queue.len();
            let is_directory = path.is_dir();
            let added_immediately = self.add_to_queue(path);
            if self.current_index.is_none() {
                if added_immediately && self.queue.len() > old_len {
                    self.play_index(old_len);
                } else if is_directory {
                    // Directory metadata is extracted in the background. Start
                    // playback once the first completed scan reaches the queue.
                    self.play_pending_queue_add = true;
                }
            }
        }
    }

    fn poll_queue_scanner(&mut self) {
        while let Ok(result) = self.queue_scan_rx.try_recv() {
            let first_new_index = self.queue.len();
            for item in result.items {
                self.metadata
                    .store_metadata(&item.path, &item.metadata, item.album_art);
                let metadata = Arc::new(item.metadata);
                self.queue
                    .push(QueueItem::new(item.path, self.next_id, metadata));
                self.next_id += 1;
            }
            self.queue_items_dirty = true;

            if self.play_pending_queue_add {
                self.play_pending_queue_add = false;
                if self.current_index.is_none() && first_new_index < self.queue.len() {
                    self.play_index(first_new_index);
                }
            }
        }
    }

    fn poll_track_assets(&mut self) {
        while let Ok(result) = self.track_asset_rx.try_recv() {
            let Some(current_path) = self
                .current_index
                .and_then(|index| self.queue.get(index))
                .map(|item| item.path.clone())
            else {
                continue;
            };
            if current_path != result.path {
                // A newer track replaced this request while it was loading.
                continue;
            }

            if result.album_art_checked {
                self.metadata
                    .store_album_art(&result.path, result.album_art_data.as_deref());
            }
            self.current_album_art = result.album_art;
            self.lyrics_path = result.lyrics_path;
            self.lyrics = result.lyrics;
            self.current_protocol = None;
            self.last_art_area = None;
            self.update_mpris_metadata(&current_path);
        }
    }

    fn remember_folder_selection(&mut self) {
        if let Some(path) = self.folder_items.get(self.selected_folder_index) {
            self.folder_selections
                .insert(self.library_path.clone(), path.clone());
        }
    }

    pub(crate) fn select_folder_index(&mut self, index: usize) {
        self.selected_folder_index = index;
        self.folder_tree_state.select(Some(index));
        self.remember_folder_selection();
    }

    pub fn folder_breadcrumb(&self) -> String {
        let home = std::env::var_os("HOME").map(PathBuf::from);
        breadcrumb_for(&self.library_path, home.as_deref())
    }

    pub fn move_up(&mut self) {
        match self.focus {
            Focus::Tree => {
                if self.selected_folder_index > 0 {
                    self.select_folder_index(self.selected_folder_index - 1);
                }
            }
            Focus::Queue => {
                if self.selected_queue_index > 0 {
                    if self.is_moving_track {
                        self.queue.swap(self.selected_queue_index, self.selected_queue_index - 1);
                        if Some(self.selected_queue_index) == self.current_index {
                            self.current_index = Some(self.selected_queue_index - 1);
                        } else if Some(self.selected_queue_index - 1) == self.current_index {
                            self.current_index = Some(self.selected_queue_index);
                        }
                        self.queue_items_dirty = true;
                    }
                    self.selected_queue_index -= 1;
                    self.queue_state.select(Some(self.selected_queue_index));
                }
            }
            Focus::QueueControls => {
                if self.selected_control_index > 0 {
                    self.selected_control_index -= 1;
                }
            }
            _ => {}
        }
    }

    pub fn move_down(&mut self) {
        match self.focus {
            Focus::Tree => {
                if self.selected_folder_index < self.folder_items.len().saturating_sub(1) {
                    self.select_folder_index(self.selected_folder_index + 1);
                }
            }
            Focus::Queue => {
                if self.selected_queue_index < self.queue.len().saturating_sub(1) {
                    if self.is_moving_track {
                        self.queue.swap(self.selected_queue_index, self.selected_queue_index + 1);
                        if Some(self.selected_queue_index) == self.current_index {
                            self.current_index = Some(self.selected_queue_index + 1);
                        } else if Some(self.selected_queue_index + 1) == self.current_index {
                            self.current_index = Some(self.selected_queue_index);
                        }
                        self.queue_items_dirty = true;
                    }
                    self.selected_queue_index += 1;
                    self.queue_state.select(Some(self.selected_queue_index));
                }
            }
            Focus::QueueControls => {
                if self.selected_control_index < CONTROL_COUNT - 1 {
                    self.selected_control_index += 1;
                }
            }
            _ => {}
        }
    }

    pub fn remove_selected_queue_track(&mut self) {
        if !self.queue.is_empty() && self.selected_queue_index < self.queue.len() {
            self.queue.remove(self.selected_queue_index);

            if let Some(curr) = self.current_index {
                if curr == self.selected_queue_index {
                    // Stop playback so the UI and the player stay consistent.
                    self.player.stop().ok();
                    self.current_index = None;
                    self.clear_track_assets();
                } else if curr > self.selected_queue_index {
                    self.current_index = Some(curr - 1);
                }
            }

            if self.selected_queue_index >= self.queue.len() && !self.queue.is_empty() {
                self.selected_queue_index = self.queue.len() - 1;
            }
            self.queue_state.select(Some(self.selected_queue_index));
            self.queue_items_dirty = true;
        }
    }

    pub fn activate_shuffle(&mut self) {
        self.sort_method = SortMethod::Shuffle;
        self.shuffle_future();
    }

    fn shuffle_future(&mut self) {
        if self.queue.is_empty() {
            return;
        }
        let mut rng = rand::rng();
        let split = self.current_index.map(|i| i + 1).unwrap_or(0);
        self.queue[split..].shuffle(&mut rng);
        self.queue_items_dirty = true;
    }

    pub fn clear_queue(&mut self) {
        if let Some(curr) = self.current_index {
            if let Some(item) = self.queue.get(curr).cloned() {
                self.queue = vec![item];
                self.current_index = Some(0);
                self.selected_queue_index = 0;
            }
        } else {
            self.queue.clear();
            self.current_index = None;
            self.selected_queue_index = 0;
        }
        self.queue_state.select(Some(self.selected_queue_index));
        self.queue_items_dirty = true;
    }

    pub fn cycle_sort_method(&mut self) {
        self.sort_method = match self.sort_method {
            SortMethod::Added  => SortMethod::Track,
            SortMethod::Track  => SortMethod::Artist,
            SortMethod::Artist => SortMethod::Album,
            SortMethod::Album  => SortMethod::Title,
            SortMethod::Title  => SortMethod::Shuffle,
            SortMethod::Shuffle => SortMethod::Added,
        };
        self.apply_sort();
    }

    pub fn apply_sort(&mut self) {
        let current_id = self.current_index.and_then(|i| self.queue.get(i).map(|it| it.id));

        match self.sort_method {
            SortMethod::Shuffle => self.shuffle_future(),
            _ => {
                let split = self.current_index.map(|i| i + 1).unwrap_or(0);
                // Schwartzian transform: compute each item's lowercase keys once,
                // sort the index list, then reorder the queue.
                let mut order: Vec<(usize, SortKey)> = (split..self.queue.len())
                    .map(|i| (i, SortKey::from_item(&self.queue[i])))
                    .collect();
                order.sort_by(|a, b| match self.sort_method {
                    SortMethod::Added => a.0.cmp(&b.0),
                    SortMethod::Track => a.1.track.cmp(&b.1.track)
                        .then(a.1.artist.cmp(&b.1.artist))
                        .then(a.1.album.cmp(&b.1.album)),
                    SortMethod::Artist => a.1.artist.cmp(&b.1.artist)
                        .then(a.1.album.cmp(&b.1.album))
                        .then(a.1.title.cmp(&b.1.title)),
                    SortMethod::Album => a.1.album.cmp(&b.1.album)
                        .then(a.1.artist.cmp(&b.1.artist))
                        .then(a.1.title.cmp(&b.1.title)),
                    SortMethod::Title => a.1.title.cmp(&b.1.title)
                        .then(a.1.artist.cmp(&b.1.artist))
                        .then(a.1.album.cmp(&b.1.album)),
                    SortMethod::Shuffle => unreachable!(),
                });

                let mut reordered = Vec::with_capacity(self.queue.len());
                reordered.extend(self.queue[..split].iter().cloned());
                for (i, _) in order {
                    reordered.push(self.queue[i].clone());
                }
                self.queue = reordered;
            }
        }

        if let Some(id) = current_id {
            self.current_index = self.queue.iter().position(|it| it.id == id);
        }
        self.queue_items_dirty = true;
    }
    pub fn execute_selected_control(&mut self) {
        match self.selected_control_index {
            0 => self.activate_shuffle(),
            1 => self.clear_queue(),
            2 => self.cycle_sort_method(),
            _ => {}
        }
    }

    pub fn enter_directory(&mut self) {
        if let Some(path) = self.folder_items.get(self.selected_folder_index).cloned() {
            if path.is_dir() {
                self.remember_folder_selection();
                self.library_path = path;
                self.update_folder_items();

                let remembered = self.folder_selections.get(&self.library_path).cloned();
                let index = remembered
                    .and_then(|selected| self.folder_items.iter().position(|item| item == &selected))
                    .unwrap_or(0);
                self.select_folder_index(index);
            }
        }
    }

    pub fn go_back(&mut self) {
        self.remember_folder_selection();
        let old_path = self.library_path.clone();
        // At the filesystem root there is no parent; fall back to the home dir
        // so the key still does something useful.
        let parent = match self.library_path.parent() {
            Some(p) if p != Path::new("") => Some(p.to_path_buf()),
            _ => std::env::var("HOME").ok().map(PathBuf::from),
        };
        if let Some(parent) = parent {
            self.library_path = parent;
            self.update_folder_items();

            let remembered = self
                .folder_selections
                .get(&self.library_path)
                .cloned()
                .unwrap_or(old_path);
            let index = self
                .folder_items
                .iter()
                .position(|item| item == &remembered)
                .unwrap_or(0);
            self.select_folder_index(index);
        }
    }

    pub fn quit(&mut self) {
        self.running = false;
    }

    pub fn next_focus(&mut self) {
        if self.is_moving_track {
            self.is_moving_track = false;
        }
        self.focus = match self.focus {
            Focus::Tree => Focus::Queue,
            Focus::Queue => Focus::QueueControls,
            Focus::QueueControls => Focus::Player,
            Focus::Player => Focus::Tree,
        };
    }

    pub fn search(&mut self) {
        if self.search_query.is_empty() {
            return;
        }

        let query = self.search_query.to_lowercase();
        if let Some(index) = self.folder_items.iter().position(|p| {
            p.file_name()
                .unwrap_or_default()
                .to_string_lossy()
                .to_lowercase()
                .contains(&query)
        }) {
            self.select_folder_index(index);
        }
    }

    pub fn update_mpris_metadata(&mut self, path: &Path) {
        if let Some(ref mut controls) = self.controls {
            let meta = self.metadata.get_metadata(path).ok();
            let duration = self.player.get_duration().ok().map(Duration::from_secs_f64);

            let mut art_url = None;
            // Artwork is extracted by the background worker. Only use the
            // cache here after that worker has confirmed it was checked, so
            // this path never reads the audio file on the UI thread.
            if self.metadata.album_art_is_checked(path)
                && let Ok(Some(art_path)) = self.metadata.get_or_extract_album_art(path)
                && let Some(path_str) = art_path.to_str()
            {
                art_url = Some(format!("file://{}", path_str));
            }

            let mpris_meta = MediaMetadata {
                title: meta.as_ref().and_then(|m| m.title.as_deref()),
                artist: meta.as_ref().and_then(|m| m.artist.as_deref()),
                album: meta.as_ref().and_then(|m| m.album.as_deref()),
                duration,
                cover_url: art_url.as_deref(),
                ..Default::default()
            };
            controls.set_metadata(mpris_meta).ok();
            self.last_mpris_metadata_path = Some(path.to_path_buf());
            self.mpris_metadata_pending = duration.is_none();
        }
    }

    /// Keep the MPRIS Volume property (0.0-1.0) in sync with the mpv volume (0-200).
    pub fn update_mpris_volume(&mut self, vol: f64) {
        if let Some(ref mut controls) = self.controls {
            if self.last_mpris_volume != Some(vol) {
                controls.set_volume((vol / 100.0).min(1.0)).ok();
                self.last_mpris_volume = Some(vol);
            }
        }
    }

    pub fn update_mpris_playback(&mut self) {
        if let Some(ref mut controls) = self.controls {
            let position = self
                .player
                .get_position()
                .ok()
                .map(|p| MediaPosition(Duration::from_secs_f64(p)));

            let status = if self.player.is_empty() {
                MediaPlayback::Stopped
            } else if self.player.get_paused().unwrap_or(false) {
                MediaPlayback::Paused { progress: position }
            } else {
                MediaPlayback::Playing { progress: position }
            };

            let variant_changed = match (&self.last_mpris_playback, &status) {
                (Some(MediaPlayback::Stopped), MediaPlayback::Stopped) => false,
                (Some(MediaPlayback::Paused { .. }), MediaPlayback::Paused { .. }) => false,
                (Some(MediaPlayback::Playing { .. }), MediaPlayback::Playing { .. }) => false,
                _ => true,
            };

            if variant_changed {
                controls.set_playback(status.clone()).ok();
                self.last_mpris_playback = Some(status);
                self.last_mpris_position_ms = 0;
            } else {
                let now_ms = std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .map(|d| d.as_millis())
                    .unwrap_or(0);
                if now_ms.saturating_sub(self.last_mpris_position_ms) >= 500 {
                    controls.set_playback(status).ok();
                    self.last_mpris_position_ms = now_ms;
                }
            }
        }
    }

    pub fn handle_mpris_events(&mut self) {
        while let Ok(event) = self.mpris_rx.try_recv() {
            match event {
                MediaControlEvent::Play => {
                    self.player.pause(false).ok();
                }
                MediaControlEvent::Pause => {
                    self.player.pause(true).ok();
                }
                MediaControlEvent::Toggle => {
                    let paused = self.player.get_paused().unwrap_or(false);
                    self.player.pause(!paused).ok();
                }
                MediaControlEvent::Next => {
                    if let Some(current) = self.current_index {
                        if current + 1 < self.queue.len() {
                            self.play_index(current + 1);
                        }
                    }
                }
                MediaControlEvent::Previous => {
                    // Standard convention: if more than a few seconds in,
                    // restart the current track instead of jumping back.
                    if self.player.get_position().unwrap_or(0.0) > 3.0 {
                        self.player.seek(0.0).ok();
                    } else if let Some(current) = self.current_index {
                        if current > 0 {
                            self.play_index(current - 1);
                        }
                    }
                }
                MediaControlEvent::Stop => {
                    self.player.pause(true).ok();
                }
                MediaControlEvent::SetVolume(v) => {
                    // MPRIS volume is 0.0-1.0; mpv volume is 0-200.
                    self.player.set_volume((v * 100.0).clamp(0.0, 200.0)).ok();
                }
                MediaControlEvent::Seek(direction) => {
                    let offset = match direction {
                        souvlaki::SeekDirection::Forward => 5.0,
                        souvlaki::SeekDirection::Backward => -5.0,
                    };
                    self.player.seek(offset).ok();
                }
                MediaControlEvent::SeekBy(direction, duration) => {
                    let secs = duration.as_secs_f64();
                    let offset = match direction {
                        souvlaki::SeekDirection::Forward => secs,
                        souvlaki::SeekDirection::Backward => -secs,
                    };
                    self.player.seek(offset).ok();
                }
                _ => {}
            }
        }
    }

    pub fn cached_player_state(&self) -> (f64, f64, f64, bool) {
        (
            self.tick_render_cache.position,
            self.tick_render_cache.duration,
            self.tick_render_cache.volume,
            self.tick_render_cache.muted,
        )
    }
}

fn breadcrumb_for(path: &Path, home: Option<&Path>) -> String {
    if let Some(home) = home {
        if path == home {
            return "~".to_string();
        }
        if let Ok(relative) = path.strip_prefix(home) {
            return format!("~/{}", relative.display());
        }
    }
    path.display().to_string()
}

#[cfg(test)]
mod tests {
    use super::breadcrumb_for;
    use std::path::Path;

    #[test]
    fn breadcrumb_uses_home_prefix() {
        assert_eq!(
            breadcrumb_for(Path::new("/home/user/Music/Artist"), Some(Path::new("/home/user"))),
            "~/Music/Artist"
        );
    }

    #[test]
    fn breadcrumb_handles_home_and_external_paths() {
        assert_eq!(
            breadcrumb_for(Path::new("/home/user"), Some(Path::new("/home/user"))),
            "~"
        );
        assert_eq!(
            breadcrumb_for(Path::new("/srv/music"), Some(Path::new("/home/user"))),
            "/srv/music"
        );
    }
}
