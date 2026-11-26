use std::collections::HashMap;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::Arc;
use std::thread;

use crate::lyrics::{self, LyricLine};
use crate::metadata::{
    AlbumArtCacheState, CachedMetadata, TrackMetadata, album_art_cache_path, extract_album_art,
    extract_metadata_and_art,
};

/// Metadata extracted from a directory in the background.
pub struct QueueScanResult {
    pub items: Vec<QueueScanItem>,
}

#[derive(Clone)]
pub struct QueueScanItem {
    pub path: PathBuf,
    pub metadata: TrackMetadata,
    pub album_art: AlbumArtCacheState,
}

/// Start the worker used to scan directories and extract metadata without
/// blocking terminal input handling.
pub fn spawn_queue_scanner(
    cached_metadata: HashMap<PathBuf, CachedMetadata>,
    art_cache_dir: PathBuf,
) -> (Sender<PathBuf>, Receiver<QueueScanResult>) {
    let (request_tx, request_rx) = mpsc::channel::<PathBuf>();
    let (result_tx, result_rx) = mpsc::channel::<QueueScanResult>();

    thread::Builder::new()
        .name("audino-queue-scanner".to_string())
        .spawn(move || {
            while let Ok(directory) = request_rx.recv() {
                let items = scan_directory(&directory, &cached_metadata, &art_cache_dir);
                if result_tx.send(QueueScanResult { items }).is_err() {
                    break;
                }
            }
        })
        .expect("failed to start queue scanner thread");

    (request_tx, result_rx)
}

fn scan_directory(
    directory: &Path,
    cached_metadata: &HashMap<PathBuf, CachedMetadata>,
    art_cache_dir: &Path,
) -> Vec<QueueScanItem> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut metadata_items = Vec::new();
    for path in entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_audio_file(path))
    {
        let (metadata, album_art) = if let Some(cached) = cached_metadata
            .get(&path)
            .filter(|cached| cached.matches(&path))
        {
            (cached.metadata(), AlbumArtCacheState::NotChecked)
        } else {
            match extract_metadata_and_art(&path) {
                Ok((metadata, Some(album_art))) => {
                    let art_path = album_art_cache_path(art_cache_dir, &path);
                    std::fs::remove_file(&art_path).ok();
                    let state = if std::fs::write(&art_path, album_art).is_ok() {
                        AlbumArtCacheState::Cached
                    } else {
                        std::fs::remove_file(art_path).ok();
                        AlbumArtCacheState::NotChecked
                    };
                    (metadata, state)
                }
                Ok((metadata, None)) => (metadata, AlbumArtCacheState::CheckedWithoutArt),
                Err(_error) => {
                    crate::log!("Queue scanner: failed to read {:?}: {:?}", path, _error);
                    continue;
                }
            }
        };

        metadata_items.push(QueueScanItem {
            path,
            metadata,
            album_art,
        });
    }

    // Sort by track number and then filename, using lower-case keys that are
    // computed once rather than for every comparison.
    let mut order: Vec<(u32, String, usize)> = metadata_items
        .iter()
        .enumerate()
        .map(|(index, item)| {
            let track = item
                .metadata
                .track_number
                .as_deref()
                .and_then(|number| number.split('/').next())
                .and_then(|number| number.parse::<u32>().ok())
                .unwrap_or(u32::MAX);
            (
                track,
                item.path
                    .file_name()
                    .unwrap_or_default()
                    .to_string_lossy()
                    .to_lowercase(),
                index,
            )
        })
        .collect();
    order.sort();

    order
        .into_iter()
        .map(|(_, _, index)| metadata_items[index].clone())
        .collect()
}

/// Work requested for the currently playing track.
pub struct TrackAssetRequest {
    pub path: PathBuf,
    pub art_cache_path: PathBuf,
    pub album_art_checked: bool,
}

/// Assets loaded and decoded on the background worker.
pub struct TrackAssetResult {
    pub path: PathBuf,
    pub album_art: Option<Arc<image::DynamicImage>>,
    pub album_art_data: Option<Vec<u8>>,
    pub album_art_checked: bool,
    pub lyrics_path: Option<PathBuf>,
    pub lyrics: Vec<LyricLine>,
}

/// Start the worker that extracts, decodes, and resizes track artwork and
/// parses lyrics away from the UI thread.
pub fn spawn_track_asset_loader() -> (
    Sender<TrackAssetRequest>,
    Receiver<TrackAssetResult>,
) {
    let (request_tx, request_rx) = mpsc::channel::<TrackAssetRequest>();
    let (result_tx, result_rx) = mpsc::channel::<TrackAssetResult>();

    thread::Builder::new()
        .name("audino-track-assets".to_string())
        .spawn(move || {
            while let Ok(request) = request_rx.recv() {
                let result = load_track_assets(request);
                if result_tx.send(result).is_err() {
                    break;
                }
            }
        })
        .expect("failed to start track asset loader thread");

    (request_tx, result_rx)
}

fn load_track_assets(request: TrackAssetRequest) -> TrackAssetResult {
    let mut album_art_data = None;
    let mut album_art_checked = request.album_art_checked;
    let mut decoded = decode_image_path(&request.art_cache_path);
    if decoded.is_some() {
        album_art_checked = true;
    }

    // If there is no usable cached image, read embedded artwork from the
    // audio file unless a previous metadata pass already established that the
    // file has no artwork.
    if decoded.is_none() && (!request.album_art_checked || request.art_cache_path.exists()) {
        match extract_album_art(&request.path) {
            Ok(Some(data)) => {
                decoded = decode_image_bytes(&data);
                album_art_checked = true;
                if std::fs::write(&request.art_cache_path, &data).is_err() {
                    // Let the UI thread retry the cache write if needed.
                    album_art_data = Some(data);
                }
            }
            Ok(None) => {
                album_art_checked = true;
            }
            Err(_error) => {
                crate::log!(
                    "Track assets: failed to read artwork from {:?}: {:?}",
                    request.path,
                    _error
                );
            }
        }
    }

    if decoded.is_none() {
        decoded = find_cover_image(&request.path)
            .as_deref()
            .and_then(decode_image_path);
    }

    let album_art = decoded.as_ref().map(|image| Arc::new(pre_resize_for_art(image)));
    let (lyrics_path, parsed_lyrics) = match lyrics::find_lrc_file(&request.path) {
        Some(path) => {
            let parsed = lyrics::parse_lrc(&path);
            (Some(path), parsed)
        }
        None => (None, Vec::new()),
    };

    TrackAssetResult {
        path: request.path,
        album_art,
        album_art_data,
        album_art_checked,
        lyrics_path,
        lyrics: parsed_lyrics,
    }
}

fn decode_image_path(path: &Path) -> Option<image::DynamicImage> {
    let reader = image::ImageReader::open(path).ok()?;
    let reader = reader.with_guessed_format().ok()?;
    reader.decode().ok()
}

fn decode_image_bytes(data: &[u8]) -> Option<image::DynamicImage> {
    let reader = image::ImageReader::new(Cursor::new(data));
    let reader = reader.with_guessed_format().ok()?;
    reader.decode().ok()
}

fn find_cover_image(audio_path: &Path) -> Option<PathBuf> {
    let parent = audio_path.parent()?;
    let entries = std::fs::read_dir(parent).ok()?;
    for entry in entries.filter_map(|entry| entry.ok()) {
        let name = entry.file_name().to_string_lossy().to_lowercase();
        if let Some(extension) = name.strip_prefix("cover.") {
            if matches!(extension, "png" | "jpg" | "jpeg" | "webp") {
                return Some(entry.path());
            }
        }
    }
    None
}

pub const ART_MAX_DIM: u32 = 1024;

pub fn pre_resize_for_art(image: &image::DynamicImage) -> image::DynamicImage {
    if image.width() <= ART_MAX_DIM && image.height() <= ART_MAX_DIM {
        return image.clone();
    }
    let scale = (ART_MAX_DIM as f64 / image.width() as f64)
        .min(ART_MAX_DIM as f64 / image.height() as f64);
    let width = ((image.width() as f64) * scale).round().max(1.0) as u32;
    let height = ((image.height() as f64) * scale).round().max(1.0) as u32;
    image.resize(width, height, image::imageops::FilterType::Triangle)
}

pub fn is_audio_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        matches!(
            extension.to_string_lossy().to_lowercase().as_str(),
            "mp3" | "flac" | "ogg" | "m4a" | "opus" | "wav"
        )
    })
}
