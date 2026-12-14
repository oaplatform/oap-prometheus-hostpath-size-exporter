//! The exporter: the scanners and the HTTP server with their results.

use std::io::ErrorKind;
use std::net::{Ipv4Addr, Ipv6Addr};
use std::path::Path;
use std::process::ExitCode;
use std::time::Duration;

use axum::Router;
use axum::http::{StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use tokio::net::TcpListener;
use tokio_util::sync::CancellationToken;
use tokio_util::task::TaskTracker;

use crate::config::{Config, Hostpath};
use crate::discovery::{self, Manager, Options};
use crate::log::{Level, Logger};
use crate::metrics::Metrics;
use crate::textfmt::duration;
use crate::{error, info, k8s, scanner, warn};

/// How long requests may still run after the exporter was asked to stop.
const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(5);

/// How long the check of the own pod may take.
const CHECK_TIMEOUT: Duration = Duration::from_secs(30);

fn new_logger(level: &str) -> Logger {
    let parsed = Level::parse(level);
    let logger = Logger::new(std::io::stderr(), parsed.unwrap_or(Level::Info));
    if parsed.is_none() {
        warn!(logger, "unknown --loglevel, defaulting to info", "loglevel" => level);
    }
    logger
}

/// Runs the exporter until it is cancelled.
pub async fn run(cancel: &CancellationToken, cfg: Config) -> ExitCode {
    let logger = new_logger(&cfg.log_level);
    let metrics = Metrics::default();

    let manager = if cfg.auto {
        match cancel
            .run_until_cancelled(new_manager(&cfg, &metrics, &logger))
            .await
        {
            Some(Ok(manager)) => Some(manager),
            Some(Err(e)) => {
                error!(logger, "cannot start auto mode", "error" => e);
                return ExitCode::FAILURE;
            }
            None => return ExitCode::SUCCESS,
        }
    } else {
        None
    };
    announce(&cfg, manager.as_ref(), &logger);

    // Before the first scan: without /metrics the exporter is useless.
    let addr = format!(":{}", cfg.metrics_port);
    let listener = match listen(cfg.metrics_port).await {
        Ok(listener) => listener,
        Err(e) => {
            error!(logger, "metrics server failed", "error" => format!("listen tcp {addr}: {e}"));
            return ExitCode::FAILURE;
        }
    };
    info!(logger, "metrics server listening", "addr" => addr, "path" => &cfg.metrics_path);

    let router = router(cfg.metrics_path, metrics.clone());
    let scanners = TaskTracker::new();
    for hostpath in cfg.hostpaths {
        scanners.spawn(scan(
            cancel.clone(),
            hostpath,
            metrics.clone(),
            logger.clone(),
        ));
    }
    scanners.close();
    let discover = async {
        if let Some(mut manager) = manager {
            manager.run(cancel).await;
        }
    };
    let stopping = async {
        cancel.cancelled().await;
        info!(logger, "received shutdown signal, shutting down");
    };
    tokio::join!(
        stopping,
        serve(cancel, listener, router, &logger),
        discover,
        scanners.wait(),
    );
    info!(logger, "shutdown complete");
    ExitCode::SUCCESS
}

/// Checks that this is a pod of a DaemonSet and returns the manager for its node.
async fn new_manager(cfg: &Config, metrics: &Metrics, logger: &Logger) -> Result<Manager, String> {
    let client = k8s::client()?;
    let (pod, namespace) =
        discovery::self_identity(&|name| std::env::var(name).unwrap_or_default())?;
    let check = discovery::check_daemon_set(&client, &pod, &namespace);
    let own = tokio::time::timeout(CHECK_TIMEOUT, check)
        .await
        .map_err(|_| {
            format!(
                "--auto: cannot get own pod {namespace}/{pod}: the Kubernetes API does not answer"
            )
        })??;
    Ok(Manager::new(Options {
        client,
        node: own.node,
        self_uid: own.uid,
        host_root: cfg.host_root.clone().into(),
        interval: cfg.auto_interval,
        refresh: cfg.auto_refresh,
        excludes: cfg.auto_excludes.clone(),
        metrics: metrics.clone(),
        logger: logger.clone(),
    }))
}

fn announce(cfg: &Config, manager: Option<&Manager>, logger: &Logger) {
    if let Some(manager) = manager {
        info!(logger, "starting hostpath-size-exporter in auto mode",
            "node" => manager.node(),
            "host_root" => &cfg.host_root,
            "auto_interval" => cfg.auto_interval,
            "auto_refresh" => cfg.auto_refresh,
            "auto_exclude" => cfg.auto_excludes.join(","),
            "metrics_path" => &cfg.metrics_path,
            "metrics_port" => cfg.metrics_port,
            "loglevel" => &cfg.log_level,
        );
        return;
    }
    if cfg.hostpaths.is_empty() {
        warn!(
            logger,
            "no --hostpath flags configured; exporter will serve an empty metric set"
        );
    }
    let hostpaths: Vec<String> = cfg
        .hostpaths
        .iter()
        .map(|h| format!("{}={}({})", h.name, h.path, duration(h.interval)))
        .collect();
    info!(logger, "starting hostpath-size-exporter",
        "hostpaths" => hostpaths.join(", "),
        "metrics_path" => &cfg.metrics_path,
        "metrics_port" => cfg.metrics_port,
        "loglevel" => &cfg.log_level,
    );
}

/// Keeps the metric of one --hostpath up to date. It is 0 until a scan has succeeded.
async fn scan(cancel: CancellationToken, hostpath: Hostpath, metrics: Metrics, logger: Logger) {
    let Hostpath {
        name,
        path,
        interval,
    } = hostpath;
    let set = |bytes| metrics.set(&[&name, &path, "", "", ""], bytes);
    set(0);
    scanner::run(cancel, &name, Path::new(&path), interval, &logger, set).await;
}

async fn listen(port: u16) -> std::io::Result<TcpListener> {
    // Where there is IPv6, this is for both.
    match TcpListener::bind((Ipv6Addr::UNSPECIFIED, port)).await {
        Err(e) if e.kind() != ErrorKind::AddrInUse => {
            TcpListener::bind((Ipv4Addr::UNSPECIFIED, port)).await
        }
        result => result,
    }
}

/// Answers requests for metrics_path (and what is under it, if it ends with a slash) with the metrics.
pub fn router(metrics_path: String, metrics: Metrics) -> Router {
    Router::new().fallback(move |uri: Uri| async move {
        let path = uri.path();
        if path == metrics_path || metrics_path.ends_with('/') && path.starts_with(&metrics_path) {
            metrics_response(&metrics)
        } else {
            (StatusCode::NOT_FOUND, "404 page not found\n").into_response()
        }
    })
}

fn metrics_response(metrics: &Metrics) -> Response {
    let content_type = "text/plain; version=0.0.4; charset=utf-8";
    ([(header::CONTENT_TYPE, content_type)], metrics.text()).into_response()
}

/// Serves until it is cancelled.
async fn serve(cancel: &CancellationToken, listener: TcpListener, router: Router, logger: &Logger) {
    let server = axum::serve(listener, router)
        .with_graceful_shutdown(cancel.clone().cancelled_owned())
        .into_future();
    let too_late = async {
        cancel.cancelled().await;
        tokio::time::sleep(SHUTDOWN_TIMEOUT).await;
    };
    tokio::select! {
        result = server => {
            if let Err(e) = result {
                error!(logger, "metrics server failed", "error" => e.to_string());
            }
        }
        () = too_late => {
            error!(logger, "error shutting down metrics server", "error" => "requests are still running");
        }
    }
}
