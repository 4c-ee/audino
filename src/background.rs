use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;

use crate::metadata::{CachedMetadata, TrackMetadata, extract_metadata};

/// Metadata extracted from a directory in the background.
pub struct QueueScanResult {
    pub items: Vec<(PathBuf, TrackMetadata)>,
}

/// Start the worker used to scan directories and extract metadata without
/// blocking terminal input handling.
pub fn spawn_queue_scanner(
    cached_metadata: HashMap<PathBuf, CachedMetadata>,
) -> (Sender<PathBuf>, Receiver<QueueScanResult>) {
    let (request_tx, request_rx) = mpsc::channel::<PathBuf>();
    let (result_tx, result_rx) = mpsc::channel::<QueueScanResult>();

    thread::Builder::new()
        .name("audino-queue-scanner".to_string())
        .spawn(move || {
            while let Ok(directory) = request_rx.recv() {
                let items = scan_directory(&directory, &cached_metadata);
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
) -> Vec<(PathBuf, TrackMetadata)> {
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };

    let mut metadata_items = Vec::new();
    for path in entries
        .filter_map(|entry| entry.ok())
        .map(|entry| entry.path())
        .filter(|path| path.is_file() && is_audio_file(path))
    {
        let metadata = cached_metadata
            .get(&path)
            .filter(|cached| cached.matches(&path))
            .map(|cached| cached.metadata())
            .or_else(|| match extract_metadata(&path) {
                Ok(metadata) => Some(metadata),
                Err(error) => {
                    crate::log!("Queue scanner: failed to read {:?}: {:?}", path, error);
                    None
                }
            });

        if let Some(metadata) = metadata {
            metadata_items.push((path, metadata));
        }
    }

    // Sort by track number and then filename, using lower-case keys that are
    // computed once rather than for every comparison.
    let mut order: Vec<(u32, String, usize)> = metadata_items
        .iter()
        .enumerate()
        .map(|(index, (path, metadata))| {
            let track = metadata
                .track_number
                .as_deref()
                .and_then(|number| number.split('/').next())
                .and_then(|number| number.parse::<u32>().ok())
                .unwrap_or(u32::MAX);
            (
                track,
                path.file_name()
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

pub fn is_audio_file(path: &Path) -> bool {
    path.extension().is_some_and(|extension| {
        matches!(
            extension.to_string_lossy().to_lowercase().as_str(),
            "mp3" | "flac" | "ogg" | "m4a" | "opus" | "wav"
        )
    })
}
