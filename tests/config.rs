mod common;

use std::time::Duration;

use common::{golden_text, strings};
use hostpath_size_exporter::config::{Config, Hostpath, help, load};
use hostpath_size_exporter::flags::FlagError;
use serde::Deserialize;

fn parse(args: &[&str]) -> Config {
    load(&strings(args)).unwrap_or_else(|e| panic!("{args:?}: {e}"))
}

#[test]
fn hostpaths() {
    let cfg = parse(&[
        "--hostpath",
        "app:/data/app:30s",
        "--hostpath=cache:/var/lib/cache:5m",
        "--metrics_path",
        "/custom",
        "--metrics_port",
        "8080",
        "--loglevel",
        "debug",
    ]);
    let hostpath = |name: &str, path: &str, seconds| Hostpath {
        name: name.into(),
        path: path.into(),
        interval: Duration::from_secs(seconds),
    };
    assert_eq!(
        cfg.hostpaths,
        [
            hostpath("app", "/data/app", 30),
            hostpath("cache", "/var/lib/cache", 300)
        ]
    );
    assert_eq!(cfg.metrics_path, "/custom");
    assert_eq!(cfg.metrics_port, 8080);
    assert_eq!(cfg.log_level, "debug");
}

#[test]
fn defaults() {
    let cfg = parse(&[]);
    let expected = Config {
        hostpaths: Vec::new(),
        metrics_path: "/metrics".into(),
        metrics_port: 9090,
        log_level: "info".into(),
        auto: false,
        host_root: "/host".into(),
        auto_interval: Duration::from_secs(60),
        auto_refresh: Duration::from_secs(30),
        auto_excludes: Vec::new(),
    };
    assert_eq!(cfg, expected);
    let auto = Config {
        auto: true,
        ..expected
    };
    assert_eq!(parse(&["--auto"]), auto);
}

#[test]
fn auto_flags() {
    let cfg = parse(&[
        "--auto",
        "--host_root",
        "/rootfs",
        "--auto_interval",
        "5m",
        "--auto_refresh",
        "10s",
        "--auto_exclude",
        "/",
        "--auto_exclude",
        "/var/log",
    ]);
    assert!(cfg.auto);
    assert_eq!(cfg.host_root, "/rootfs");
    assert_eq!(cfg.auto_interval, Duration::from_secs(300));
    assert_eq!(cfg.auto_refresh, Duration::from_secs(10));
    assert_eq!(cfg.auto_excludes, ["/", "/var/log"]);
}

/// Every invalid command line has the same error as in the Go version.
#[test]
fn errors() {
    #[derive(Deserialize)]
    struct Case {
        args: Vec<String>,
        error: String,
    }
    let cases: Vec<Case> = serde_json::from_str(&golden_text("config_errors.json")).unwrap();
    assert!(!cases.is_empty());
    for Case { args, error } in cases {
        assert_eq!(load(&args), Err(FlagError::Invalid(error)), "{args:?}");
    }
}

#[test]
fn metrics_path_must_be_absolute() {
    let error = "--metrics_path must start with /, got \"metrics\"".to_string();
    assert_eq!(
        load(&strings(&["--metrics_path=metrics"])),
        Err(FlagError::Invalid(error))
    );
}

#[test]
fn help_has_every_flag() {
    assert_eq!(load(&strings(&["--help"])), Err(FlagError::Help));
    let help = help();
    for flag in [
        "--auto ",
        "--auto_exclude string",
        "--auto_interval duration",
        "--auto_refresh duration",
        "--host_root string",
        "--hostpath string",
        "--loglevel string",
        "--metrics_path string",
        "--metrics_port int",
    ] {
        assert!(help.contains(flag), "{flag} is not in\n{help}");
    }
}
