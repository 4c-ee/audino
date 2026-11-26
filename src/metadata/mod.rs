pub mod lofty;

use std::path::{Path, PathBuf};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::sync::Arc;
use anyhow::Result;
pub use lofty::{
    TrackMetadata, extract_album_art, extract_metadata_and_art,
};

/// A cached track's metadata along with the file state it was extracted from.
/// If the file's mtime or size no longer match, the entry (and any extracted
/// album art) is considered stale and re-extracted.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct CachedTrack {
    meta: TrackMetadata,
    mtime_secs: u64,
    size: u64,
}

#[derive(Debug, Default, Serialize, Deserialize)]
struct MetadataCache {
    tracks: HashMap<PathBuf, CachedTrack>,
}

/// A read-only snapshot of cached metadata that can be shared with a
/// background worker.
#[derive(Clone)]
pub struct CachedMetadata {
    metadata: TrackMetadata,
    mtime_secs: u64,
    size: u64,
}

impl CachedMetadata {
    pub fn metadata(&self) -> TrackMetadata {
        self.metadata.clone()
    }

    pub fn matches(&self, path: &Path) -> bool {
        file_mtime_size(path) == Some((self.mtime_secs, self.size))
    }
}

use serde::{Serialize, Deserialize};

pub struct MetadataProvider {
    cache_path: PathBuf,
    art_cache_dir: PathBuf,
    cache: MetadataCache,
    dirty: bool,
    unsaved_changes: usize,
    last_save: std::time::Instant,
    /// Audio files whose embedded artwork has already been checked in this
    /// session. This prevents a second file read when a track has no art.
    art_checked: HashSet<PathBuf>,
}

/// State of a track's embedded artwork after a metadata scan.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AlbumArtCacheState {
    /// The audio file was not read during this scan.
    NotChecked,
    /// The audio file was read and has no embedded artwork.
    CheckedWithoutArt,
    /// The embedded artwork was written to the artwork cache.
    Cached,
}

const SAVE_INTERVAL_MS: u64 = 5000;
const MIN_CHANGES_BEFORE_SAVE: usize = 10;

fn file_mtime_size(path: &Path) -> Option<(u64, u64)> {
    let m = fs::metadata(path).ok()?;
    let mtime_secs = m
        .modified()
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs())
        .unwrap_or(0);
    Some((mtime_secs, m.len()))
}

impl MetadataProvider {
    pub fn new() -> Self {
        let home = std::env::var("HOME").unwrap_or_else(|_| ".".to_string());
        let cache_dir = PathBuf::from(home).join(".cache").join("audino");
        if !cache_dir.exists() {
            fs::create_dir_all(&cache_dir).ok();
        }
        let cache_path = cache_dir.join("metadata.bin");
        let art_cache_dir = cache_dir.join("art");
        if !art_cache_dir.exists() {
            fs::create_dir_all(&art_cache_dir).ok();
        }

        let cache = load_cache(&cache_path);

        Self {
            cache_path,
            art_cache_dir,
            cache,
            dirty: false,
            unsaved_changes: 0,
            last_save: std::time::Instant::now(),
            art_checked: HashSet::new(),
        }
    }

    fn should_save(&self) -> bool {
        if !self.dirty {
            return false;
        }
        let time_elapsed = self.last_save.elapsed().as_millis() as u64;
        self.unsaved_changes >= MIN_CHANGES_BEFORE_SAVE || time_elapsed >= SAVE_INTERVAL_MS
    }

    pub fn flush(&mut self) -> Result<()> {
        if self.dirty {
            self.save_cache()?;
        }
        Ok(())
    }

    /// Drop any cached state (metadata + extracted art) for `path` because the
    /// file changed (or was deleted) since it was cached.
    fn invalidate(&mut self, path: &Path) {
        self.cache.tracks.remove(path);
        self.art_checked.remove(path);
        let art_path = self.album_art_path(path);
        if art_path.exists() {
            fs::remove_file(&art_path).ok();
        }
        self.dirty = true;
        self.unsaved_changes += 1;
    }

    /// Return the currently cached metadata so background workers can avoid
    /// reading files that have not changed since the last scan.
    pub fn cached_metadata_snapshot(&self) -> HashMap<PathBuf, CachedMetadata> {
        self.cache
            .tracks
            .iter()
            .map(|(path, entry)| {
                (
                    path.clone(),
                    CachedMetadata {
                        metadata: entry.meta.clone(),
                        mtime_secs: entry.mtime_secs,
                        size: entry.size,
                    },
                )
            })
            .collect()
    }

    pub fn get_metadata(&mut self, path: &Path) -> Result<Arc<TrackMetadata>> {
        if let Some(entry) = self.cache.tracks.get(path) {
            match file_mtime_size(path) {
                Some(st) if st == (entry.mtime_secs, entry.size) => {
                    return Ok(Arc::new(entry.meta.clone()));
                }
                _ => {
                    // File changed or vanished: discard stale metadata and art.
                    self.invalidate(path);
                }
            }
        }

        let (metadata, album_art) = extract_metadata_and_art(path)?;
        let meta = Arc::new(metadata);
        let art_state = if let Some(data) = album_art {
            let art_path = self.album_art_path(path);
            fs::remove_file(&art_path).ok();
            if fs::write(&art_path, data).is_ok() {
                AlbumArtCacheState::Cached
            } else {
                fs::remove_file(art_path).ok();
                AlbumArtCacheState::NotChecked
            }
        } else {
            AlbumArtCacheState::CheckedWithoutArt
        };
        self.store_extracted_metadata(path, &meta, art_state);
        if self.should_save() {
            self.save_cache()?;
        }
        Ok(meta)
    }

    /// Store metadata that was extracted on a background worker. This keeps
    /// the metadata cache warm without re-reading the audio file on the UI
    /// thread.
    pub fn store_metadata(
        &mut self,
        path: &Path,
        metadata: &TrackMetadata,
        album_art: AlbumArtCacheState,
    ) {
        self.store_extracted_metadata(path, metadata, album_art);
    }

    fn store_extracted_metadata(
        &mut self,
        path: &Path,
        metadata: &TrackMetadata,
        album_art: AlbumArtCacheState,
    ) {
        let (mtime_secs, size) = file_mtime_size(path).unwrap_or((0, 0));
        if let Some(existing) = self.cache.tracks.get(path)
            && (existing.mtime_secs, existing.size) != (mtime_secs, size)
        {
            // The background worker found a newer file state. Remove any
            // artwork extracted from the previous version as well.
            self.invalidate(path);
        }
        self.cache.tracks.insert(
            path.to_path_buf(),
            CachedTrack {
                meta: metadata.clone(),
                mtime_secs,
                size,
            },
        );

        match album_art {
            AlbumArtCacheState::Cached => {
                if self.album_art_path(path).exists() {
                    self.art_checked.insert(path.to_path_buf());
                } else {
                    self.art_checked.remove(path);
                }
            }
            AlbumArtCacheState::CheckedWithoutArt => {
                fs::remove_file(self.album_art_path(path)).ok();
                self.art_checked.insert(path.to_path_buf());
            }
            AlbumArtCacheState::NotChecked => {
                self.art_checked.remove(path);
            }
        }
        self.dirty = true;
        self.unsaved_changes += 1;
    }

    /// Store artwork extracted by the background asset worker and remember
    /// that the source file's embedded artwork has been checked.
    pub fn store_album_art(&mut self, path: &Path, album_art: Option<&[u8]>) {
        match album_art {
            Some(data) => {
                let art_path = self.album_art_path(path);
                fs::remove_file(&art_path).ok();
                if fs::write(art_path, data).is_ok() {
                    self.art_checked.insert(path.to_path_buf());
                } else {
                    self.art_checked.remove(path);
                }
            }
            None => {
                self.art_checked.insert(path.to_path_buf());
            }
        }
    }

    fn save_cache(&mut self) -> Result<()> {
        let bytes = bincode::serialize(&self.cache)?;
        let tmp = self.cache_path.with_extension("bin.tmp");
        fs::write(&tmp, &bytes)?;
        fs::rename(&tmp, &self.cache_path)?;
        self.dirty = false;
        self.unsaved_changes = 0;
        self.last_save = std::time::Instant::now();
        Ok(())
    }

    pub fn art_cache_dir(&self) -> PathBuf {
        self.art_cache_dir.clone()
    }

    pub fn album_art_path(&self, audio_path: &Path) -> PathBuf {
        album_art_cache_path(&self.art_cache_dir, audio_path)
    }

    pub fn album_art_is_checked(&self, audio_path: &Path) -> bool {
        self.art_checked.contains(audio_path)
    }

    pub fn get_or_extract_album_art(&mut self, audio_path: &Path) -> Result<Option<PathBuf>> {
        let art_path = self.album_art_path(audio_path);
        if art_path.exists() {
            // Drop cached art if the source file changed since it was cached.
            if let Some(entry) = self.cache.tracks.get(audio_path) {
                if let Some(st) = file_mtime_size(audio_path) {
                    if st != (entry.mtime_secs, entry.size) {
                        fs::remove_file(&art_path).ok();
                    }
                }
            }
            if art_path.exists() {
                return Ok(Some(art_path));
            }
        }

        if self.art_checked.contains(audio_path) {
            return Ok(None);
        }

        if let Some(data) = extract_album_art(audio_path)? {
            fs::write(&art_path, &data)?;
            self.art_checked.insert(audio_path.to_path_buf());
            return Ok(Some(art_path));
        }

        self.art_checked.insert(audio_path.to_path_buf());
        Ok(None)
    }
}

pub fn album_art_cache_path(art_cache_dir: &Path, audio_path: &Path) -> PathBuf {
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    use std::hash::{Hash, Hasher};
    audio_path.hash(&mut hasher);
    let hash = hasher.finish();
    art_cache_dir.join(format!("{:x}.img", hash))
}

fn load_cache(path: &Path) -> MetadataCache {
    fs::read(path)
        .ok()
        .and_then(|bytes| bincode::deserialize::<MetadataCache>(&bytes).ok())
        .unwrap_or_default()
}
