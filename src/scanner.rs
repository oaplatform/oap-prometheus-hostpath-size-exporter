//! Computes the sizes of directories, each on its own schedule.

use std::any::Any;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use tokio::time::MissedTickBehavior;
use tokio_util::sync::CancellationToken;

use crate::log::Logger;
use crate::{debug, error, info};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Usage {
    /// The sum of the apparent sizes of all regular files.
    pub bytes: u64,
    /// The number of regular files.
    pub files: u64,
}

/// Walks root and adds up its regular files. Symlinks are not followed, root included. Entries that cannot be read
/// (permissions, deleted meanwhile) are skipped; only a root that cannot be read is an error. Returns None if it was
/// cancelled.
pub fn scan_once(root: &Path, cancel: &CancellationToken) -> io::Result<Option<Usage>> {
    let failed = |action: &str, e: io::Error| {
        io::Error::new(e.kind(), format!("{action} {}: {e}", root.display()))
    };
    let mut usage = Usage::default();
    let metadata = fs::symlink_metadata(root).map_err(|e| failed("lstat", e))?;
    if metadata.is_file() {
        usage.bytes = metadata.len();
        usage.files = 1;
    }
    if !metadata.is_dir() {
        return Ok(Some(usage));
    }

    let mut entries = fs::read_dir(root).map_err(|e| failed("open", e))?;
    let mut is_root = true;
    let mut directories: Vec<PathBuf> = Vec::new();
    loop {
        for entry in entries {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let entry = match entry {
                Ok(entry) => entry,
                Err(e) if is_root => return Err(failed("readdir", e)),
                Err(_) => continue,
            };
            let Ok(file_type) = entry.file_type() else {
                continue;
            };
            if file_type.is_dir() {
                directories.push(entry.path());
            } else if file_type.is_file()
                && let Ok(metadata) = entry.metadata()
            {
                usage.bytes += metadata.len();
                usage.files += 1;
            }
        }
        is_root = false;
        entries = loop {
            if cancel.is_cancelled() {
                return Ok(None);
            }
            let Some(directory) = directories.pop() else {
                return Ok(Some(usage));
            };
            if let Ok(entries) = fs::read_dir(directory) {
                break entries;
            }
        };
    }
}

/// Scans path now and then every interval, and passes every result to report, until it is cancelled. A scan that fails
/// is only logged, so the last value stays. name is only for the log.
pub async fn run(
    cancel: CancellationToken,
    name: &str,
    path: &Path,
    interval: Duration,
    logger: &Logger,
    report: impl Fn(u64),
) {
    scan(&cancel, name, path, logger, &report).await;
    let mut ticker = tokio::time::interval(interval);
    ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
    ticker.reset();
    while cancel.run_until_cancelled(ticker.tick()).await.is_some() {
        scan(&cancel, name, path, logger, &report).await;
    }
}

async fn scan(
    cancel: &CancellationToken,
    name: &str,
    path: &Path,
    logger: &Logger,
    report: &impl Fn(u64),
) {
    let shown = path.display().to_string();
    debug!(logger, "scan start", "name" => name, "path" => &shown);
    let start = Instant::now();
    let walk = {
        let (path, cancel) = (path.to_path_buf(), cancel.clone());
        tokio::task::spawn_blocking(move || scan_once(&path, &cancel))
    };
    let usage = match walk.await {
        Ok(Ok(Some(usage))) => usage,
        Ok(Ok(None)) => return,
        Ok(Err(e)) => {
            error!(logger, "scan failed", "name" => name, "path" => &shown, "error" => e.to_string());
            return;
        }
        Err(e) => {
            // The runtime cancels it only when the process ends.
            if let Ok(panic) = e.try_into_panic() {
                error!(logger, "scan panicked", "name" => name, "path" => &shown, "panic" => panic_text(&*panic));
            }
            return;
        }
    };
    report(usage.bytes);
    info!(logger, "scan complete",
        "name" => name,
        "path" => &shown,
        "bytes" => usage.bytes,
        "files" => usage.files,
        "duration" => start.elapsed(),
    );
}

fn panic_text(panic: &(dyn Any + Send)) -> &str {
    if let Some(text) = panic.downcast_ref::<&str>() {
        text
    } else if let Some(text) = panic.downcast_ref::<String>() {
        text
    } else {
        "unknown"
    }
}
