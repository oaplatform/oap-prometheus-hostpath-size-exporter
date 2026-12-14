//! The annotations that tune auto mode for a pod or a PersistentVolume.

use std::collections::BTreeMap;
use std::time::Duration;

use crate::flags::parse_bool;
use crate::textfmt::{parse_duration, quote};

/// The scan interval for the paths of the pod or PV, instead of --auto_interval.
pub const INTERVAL: &str = "oap/host-path-interval";
/// The same as [`INTERVAL`], which wins when both are set.
pub const REFRESH: &str = "oap/host-path-refresh";
/// `true` excludes the volumes of the pod, or every volume that uses the PV.
pub const EXCLUDE: &str = "oap/host-path-exclude";

/// An annotation that was ignored.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct InvalidAnnotation {
    /// `pod <namespace>/<name>` or `persistentvolume <name>`.
    pub object: String,
    pub key: &'static str,
    pub value: String,
    pub error: String,
}

/// The annotations of one object.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Settings {
    pub interval: Option<Duration>,
    pub exclude: Option<bool>,
}

impl Settings {
    /// Annotations that are not valid are added to invalid.
    pub fn parse(
        object: &str,
        annotations: &BTreeMap<String, String>,
        invalid: &mut Vec<InvalidAnnotation>,
    ) -> Settings {
        let mut ignore = |key, value: &str, error| {
            invalid.push(InvalidAnnotation {
                object: object.into(),
                key,
                value: value.into(),
                error,
            });
        };
        let mut settings = Settings::default();
        for key in [INTERVAL, REFRESH] {
            let Some(value) = annotations.get(key) else {
                continue;
            };
            match parse_duration(value) {
                Ok(nanos) if nanos > 0 => {
                    settings.interval = Some(Duration::from_nanos(nanos as u64));
                    break;
                }
                Ok(_) => ignore(key, value, "must be positive".into()),
                Err(e) => ignore(key, value, e),
            }
        }
        if let Some(value) = annotations.get(EXCLUDE) {
            settings.exclude = parse_bool(value);
            if settings.exclude.is_none() {
                let error = format!(
                    "strconv.ParseBool: parsing {}: invalid syntax",
                    quote(value)
                );
                ignore(EXCLUDE, value, error);
            }
        }
        settings
    }

    /// Takes what is not set from fallback.
    pub fn or(self, fallback: Settings) -> Settings {
        Settings {
            interval: self.interval.or(fallback.interval),
            exclude: self.exclude.or(fallback.exclude),
        }
    }
}
