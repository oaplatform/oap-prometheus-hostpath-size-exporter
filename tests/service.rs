//! The log, the metrics and the HTTP server, and the exporter as a process.

mod common;

use std::net::{Ipv6Addr, TcpListener};
use std::process::Command;
use std::time::Duration;

use axum::body::Body;
use common::{Buffer, golden_text, wait_for, write_file};
use hostpath_size_exporter::config::Hostpath;
use hostpath_size_exporter::log::{Level, Logger};
use hostpath_size_exporter::metrics::Metrics;
use hostpath_size_exporter::service::{router, scan};
use hostpath_size_exporter::{debug, error, info};
use http::{Request, StatusCode};
use http_body_util::BodyExt;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// The metrics are those of the Go version, which only writes large numbers as 1.5e+09.
#[test]
fn metrics_text() {
    let metrics = Metrics::default();
    assert_eq!(metrics.text(), "");
    for (name, path, bytes) in [
        ("rl", "/d/rootlink", 0),
        ("big", "/d/big", 1_500_000_000),
        ("none", "/d/none", 0),
        ("app", "/d/app", 35),
        ("empty", "/d/empty", 0),
    ] {
        metrics.set(&[name, path, "", "", ""], bytes);
    }
    let expected = golden_text("metrics.txt").replace("1.5e+09", "1500000000");
    assert_eq!(metrics.text(), expected);

    metrics.remove(&["app", "/d/app", "", "", ""]);
    metrics.remove(&["app", "/not/there", "", "", ""]);
    assert!(!metrics.text().contains("app"));
}

/// Writes records of the Go version again.
#[test]
fn log_lines() {
    let out = Buffer::default();
    let logger = Logger::new(out.clone(), Level::Debug);
    info!(logger, "starting hostpath-size-exporter",
        "hostpaths" => "app=/d/app(30s), big=/d/big(5m0s), empty=/d/empty(1h0m0s), rl=/d/rootlink(1h0m0s), \
                        none=/d/none(1h0m0s)",
        "metrics_path" => "/metrics", "metrics_port" => 9090_u16, "loglevel" => "debug");
    info!(logger, "metrics server listening", "addr" => ":9090", "path" => "/metrics");
    debug!(logger, "scan start", "name" => "big", "path" => "/d/big");
    info!(logger, "scan complete",
        "name" => "big", "path" => "/d/big", "bytes" => 1_500_000_000_u64, "files" => 1_u64,
        "duration" => Duration::from_nanos(894_490));
    info!(logger, "scan complete",
        "name" => "app", "path" => "/d/app", "bytes" => 35_u64, "files" => 3_u64,
        "duration" => Duration::from_nanos(21_125_655));
    error!(logger, "scan failed",
        "name" => "none", "path" => "/d/none", "error" => "lstat /d/none: no such file or directory");

    let golden = golden_text("logs.txt");
    let golden: Vec<&str> = golden.lines().collect();
    let text = out.text();
    assert_eq!(text.lines().count(), 6);
    for line in text.lines() {
        let (time, rest) = line.split_once(' ').unwrap();
        assert!(golden.contains(&rest), "{rest}");
        // time=2026-01-02T03:04:05.678Z
        assert_eq!(time.len(), "time=".len() + 24, "{time}");
        assert!(time.starts_with("time=2") && time.ends_with('Z'), "{time}");
    }
}

#[test]
fn log_level() {
    let out = Buffer::default();
    let logger = Logger::new(out.clone(), Level::parse("WARNING").unwrap());
    info!(logger, "not shown");
    error!(logger, "shown");
    assert!(out.text().ends_with(" level=ERROR msg=shown\n"));
    assert_eq!(out.text().lines().count(), 1);
    assert_eq!(Level::parse(""), Some(Level::Info));
    assert_eq!(Level::parse("loud"), None);
}

#[tokio::test]
async fn http() {
    let metrics = Metrics::default();
    metrics.set(&["app", "/data", "", "", ""], 42);
    let get = async |metrics_path: &str, path: &str| {
        let request = Request::get(path).body(Body::empty()).unwrap();
        let response = router(metrics_path.into(), metrics.clone())
            .oneshot(request)
            .await
            .unwrap();
        let content_type = response.headers()["content-type"]
            .to_str()
            .unwrap()
            .to_string();
        let status = response.status();
        let body = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            content_type,
            String::from_utf8(body.to_vec()).unwrap(),
        )
    };
    let (status, content_type, body) = get("/metrics", "/metrics?x=1").await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "text/plain; version=0.0.4; charset=utf-8");
    assert_eq!(body, metrics.text());
    for path in ["/", "/metrics/", "/other"] {
        assert_eq!(get("/metrics", path).await.0, StatusCode::NOT_FOUND);
    }
    assert_eq!(get("/", "/anything").await.0, StatusCode::OK);
    // Not a pattern for the router.
    assert_eq!(get("/{x}", "/a").await.0, StatusCode::NOT_FOUND);
}

/// A directory that was never scanned has no series, rather than a misleading 0.
#[tokio::test]
async fn no_series_before_the_first_successful_scan() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("data");
    let hostpath = Hostpath {
        name: "app".into(),
        path: path.to_str().unwrap().into(),
        interval: Duration::from_millis(20),
    };
    let (cancel, metrics, log) = (
        CancellationToken::new(),
        Metrics::default(),
        Buffer::default(),
    );
    let logger = Logger::new(log.clone(), Level::Info);
    let task = tokio::spawn(scan(cancel.clone(), hostpath, metrics.clone(), logger));
    wait_for("the failed scan", || log.text().contains("scan failed")).await;
    assert_eq!(metrics.text(), "");

    // An empty directory is 0.
    write_file(dir.path(), "data", "a.bin", 0);
    wait_for("the first result", || metrics.text().contains("} 0\n")).await;
    cancel.cancel();
    task.await.unwrap();
}

fn exporter() -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_hostpath-size-exporter"));
    command.env_remove("KUBERNETES_SERVICE_HOST");
    command
}

#[test]
fn exit_codes() {
    let run = |args: &[&str]| {
        let output = exporter().args(args).output().unwrap();
        (
            output.status.code(),
            String::from_utf8(output.stdout).unwrap(),
            String::from_utf8(output.stderr).unwrap(),
        )
    };
    let (code, stdout, stderr) = run(&["--help"]);
    assert_eq!((code, stderr.as_str()), (Some(0), ""));
    assert!(stdout.contains("--hostpath"), "{stdout}");

    let (code, _, stderr) = run(&["--nope"]);
    assert_eq!(code, Some(2));
    assert!(
        stderr.starts_with("hostpath-size-exporter: flag provided but not defined: -nope\n"),
        "{stderr}"
    );

    // Not in a cluster.
    let (code, _, stderr) = run(&["--auto"]);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains("--auto requires running inside a Kubernetes cluster"),
        "{stderr}"
    );

    // Without /metrics it is useless.
    let taken = TcpListener::bind((Ipv6Addr::UNSPECIFIED, 0))
        .or_else(|_| TcpListener::bind("0.0.0.0:0"))
        .unwrap();
    let port = taken.local_addr().unwrap().port().to_string();
    let (code, _, stderr) = run(&["--metrics_port", &port]);
    assert_eq!(code, Some(1));
    assert!(
        stderr.contains("level=ERROR msg=\"metrics server failed\""),
        "{stderr}"
    );
}
