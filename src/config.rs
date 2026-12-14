//! The command line of the exporter.

use std::collections::HashSet;
use std::time::Duration;

use crate::flags::{FlagError, Flags};
use crate::textfmt::{duration_nanos, parse_duration, quote};

/// A directory to monitor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Hostpath {
    /// The value of the label `name`.
    pub name: String,
    /// Absolute.
    pub path: String,
    /// How often it is scanned.
    pub interval: Duration,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Config {
    pub hostpaths: Vec<Hostpath>,
    pub metrics_path: String,
    pub metrics_port: u16,
    pub log_level: String,

    /// Find the volumes of the pods on the own node. Not together with hostpaths.
    pub auto: bool,
    /// Where the `/` of the host is mounted in the container.
    pub host_root: String,
    /// The scan interval of discovered paths.
    pub auto_interval: Duration,
    /// How often the pods of the node are listed.
    pub auto_refresh: Duration,
    /// Host paths that auto mode never scans, with everything under them.
    pub auto_excludes: Vec<String>,
}

fn flags() -> Flags {
    let mut f = Flags::default();
    f.list(
        "hostpath",
        "monitor a directory: name:path:interval (repeatable), e.g. app:/data/app:30s",
    );
    f.string(
        "metrics_path",
        "/metrics",
        "HTTP path to serve Prometheus metrics on",
    );
    f.int(
        "metrics_port",
        9090,
        "TCP port to serve Prometheus metrics on",
    );
    f.string("loglevel", "info", "log level: debug, info, warn, or error");
    f.bool(
        "auto",
        "auto-discover hostPath volumes and local PersistentVolumes of pods on this node (must run as a DaemonSet; \
         mutually exclusive with --hostpath)",
    );
    f.string(
        "host_root",
        "/host",
        "auto mode: where the host's / is mounted inside the container",
    );
    f.duration(
        "auto_interval",
        60,
        "auto mode: default scan interval for each discovered path (overridable by the oap/host-path-interval \
         annotation)",
    );
    f.duration(
        "auto_refresh",
        30,
        "auto mode: how often to re-list pods on the node",
    );
    f.list(
        "auto_exclude",
        "auto mode: host path or path prefix to never scan (repeatable), e.g. /",
    );
    f
}

pub fn help() -> String {
    format!(
        "hostpath-size-exporter exports the disk usage of hostPath directories as Prometheus metrics.

Usage:
  hostpath-size-exporter --hostpath=<name>:<path>:<interval> [--hostpath=...] [flags]
  hostpath-size-exporter --auto [flags]

Flags:
{}",
        flags().usage()
    )
}

/// Parses and validates the flags. `args` do not include the program name.
pub fn load(args: &[String]) -> Result<Config, FlagError> {
    let mut f = flags();
    // Arguments that are no flags were always ignored.
    f.parse(args)?;
    from_flags(&f).map_err(FlagError::Invalid)
}

fn from_flags(f: &Flags) -> Result<Config, String> {
    let positive = |name: &str| match f.get_duration(name) {
        n if n > 0 => Ok(Duration::from_nanos(n as u64)),
        n => Err(format!(
            "--{name} must be positive, got {}",
            duration_nanos(n)
        )),
    };

    let mut hostpaths = Vec::new();
    for raw in f.get_list("hostpath") {
        let hostpath = parse_hostpath(&raw).map_err(|e| {
            let raw = quote(&raw);
            format!("invalid value {raw} for flag -hostpath: invalid --hostpath {raw}: {e}")
        })?;
        hostpaths.push(hostpath);
    }

    let metrics_path = f.get_string("metrics_path");
    if metrics_path.is_empty() {
        return Err("--metrics_path must not be empty".into());
    }
    if !metrics_path.starts_with('/') {
        return Err(format!(
            "--metrics_path must start with /, got {}",
            quote(&metrics_path)
        ));
    }
    let metrics_port = match f.get_int("metrics_port") {
        n @ 1..=65535 => n as u16,
        n => {
            return Err(format!(
                "--metrics_port must be between 1 and 65535, got {n}"
            ));
        }
    };

    let auto = f.get_bool("auto");
    if auto && !hostpaths.is_empty() {
        return Err("--auto and --hostpath are mutually exclusive".into());
    }
    let auto_interval = positive("auto_interval")?;
    let auto_refresh = positive("auto_refresh")?;
    let absolute = |name: &str, path: &str| {
        if path.starts_with('/') {
            return Ok(());
        }
        Err(format!(
            "--{name} must be POSIX-style absolute (start with /), got {}",
            quote(path)
        ))
    };
    let host_root = f.get_string("host_root");
    absolute("host_root", &host_root)?;
    let auto_excludes = f.get_list("auto_exclude");
    for exclude in &auto_excludes {
        absolute("auto_exclude", exclude)?;
    }

    let mut names = HashSet::new();
    for hostpath in &hostpaths {
        if !names.insert(&hostpath.name) {
            return Err(format!(
                "duplicate --hostpath name {}",
                quote(&hostpath.name)
            ));
        }
    }

    Ok(Config {
        hostpaths,
        metrics_path,
        metrics_port,
        log_level: f.get_string("loglevel"),
        auto,
        host_root,
        auto_interval,
        auto_refresh,
        auto_excludes,
    })
}

/// Parses `name:path:interval`. The path cannot contain a colon.
fn parse_hostpath(raw: &str) -> Result<Hostpath, String> {
    let mut parts = raw.splitn(3, ':');
    let (Some(name), Some(path), Some(interval)) = (parts.next(), parts.next(), parts.next())
    else {
        return Err("want format name:path:interval".into());
    };
    if name.is_empty() {
        return Err("name must not be empty".into());
    }
    if path.is_empty() {
        return Err("path must not be empty".into());
    }
    if !path.starts_with('/') {
        return Err("path must be POSIX-style absolute (start with /)".into());
    }
    let nanos =
        parse_duration(interval).map_err(|e| format!("bad interval {}: {e}", quote(interval)))?;
    if nanos <= 0 {
        return Err("interval must be positive".into());
    }
    Ok(Hostpath {
        name: name.into(),
        path: path.into(),
        interval: Duration::from_nanos(nanos as u64),
    })
}
