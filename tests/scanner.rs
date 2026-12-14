mod common;

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use common::{Buffer, wait_for, write_file};
use hostpath_size_exporter::log::{Level, Logger};
use hostpath_size_exporter::scanner::{Usage, run, scan_once};
use tokio_util::sync::CancellationToken;

fn scan(path: &Path) -> std::io::Result<Option<Usage>> {
    scan_once(path, &CancellationToken::new())
}

#[test]
fn adds_up_all_files() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "", "a.bin", 10);
    write_file(dir.path(), "", "b.bin", 20);
    write_file(dir.path(), "sub/deep", "c.bin", 5);
    std::fs::create_dir(dir.path().join("empty")).unwrap();
    assert_eq!(
        scan(dir.path()).unwrap(),
        Some(Usage {
            bytes: 35,
            files: 3
        })
    );
    // A file instead of a directory.
    assert_eq!(
        scan(&dir.path().join("b.bin")).unwrap(),
        Some(Usage {
            bytes: 20,
            files: 1
        })
    );
}

#[test]
fn missing_root_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("does-not-exist");
    let error = scan(&path).unwrap_err();
    assert_eq!(error.kind(), std::io::ErrorKind::NotFound);
    assert!(
        error
            .to_string()
            .starts_with(&format!("lstat {}: ", path.display())),
        "{error}"
    );
}

#[test]
fn cancelled_scan_has_no_result() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "", "a.bin", 10);
    let cancel = CancellationToken::new();
    cancel.cancel();
    assert_eq!(scan_once(dir.path(), &cancel).unwrap(), None);
}

#[cfg(unix)]
#[test]
fn symlinks_are_not_followed() {
    use std::os::unix::fs::symlink;

    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "data", "a.bin", 10);
    write_file(dir.path(), "other", "b.bin", 20);
    let data = dir.path().join("data");
    symlink(dir.path().join("other"), data.join("directory")).unwrap();
    symlink(dir.path().join("other/b.bin"), data.join("file")).unwrap();
    symlink(&data, data.join("loop")).unwrap();
    symlink("/does/not/exist", data.join("broken")).unwrap();
    assert_eq!(
        scan(&data).unwrap(),
        Some(Usage {
            bytes: 10,
            files: 1
        })
    );
    // Nor is the root.
    let root = dir.path().join("root");
    symlink(&data, &root).unwrap();
    assert_eq!(scan(&root).unwrap(), Some(Usage::default()));
}

#[tokio::test]
async fn reports_immediately_and_on_every_tick() {
    let dir = tempfile::tempdir().unwrap();
    write_file(dir.path(), "data", "a.bin", 10);
    let path = dir.path().join("data");
    let got = Arc::new(AtomicU64::new(u64::MAX));
    let cancel = CancellationToken::new();
    let log = Buffer::default();
    let task = tokio::spawn({
        let (cancel, path, got) = (cancel.clone(), path.clone(), got.clone());
        let logger = Logger::new(log.clone(), Level::Info);
        async move {
            let report = |bytes| got.store(bytes, Ordering::SeqCst);
            run(
                cancel,
                "test",
                &path,
                Duration::from_millis(20),
                &logger,
                report,
            )
            .await;
        }
    });
    wait_for("the first scan", || got.load(Ordering::SeqCst) == 10).await;
    write_file(dir.path(), "data", "b.bin", 15);
    wait_for("the next scan", || got.load(Ordering::SeqCst) == 25).await;

    // A scan that fails reports nothing and is tried again.
    let moved = dir.path().join("moved");
    while std::fs::rename(&path, &moved).is_err() {
        // On Windows not while it is being scanned.
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    wait_for("the failed scan", || {
        log.text().contains("level=ERROR msg=\"scan failed\"")
    })
    .await;
    assert_eq!(got.load(Ordering::SeqCst), 25);
    write_file(&moved, "", "c.bin", 1);
    std::fs::rename(&moved, &path).unwrap();
    wait_for("the scan after it", || got.load(Ordering::SeqCst) == 26).await;

    cancel.cancel();
    tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .expect("run ends when it is cancelled")
        .unwrap();
}
