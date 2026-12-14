//! The Prometheus metrics of the exporter.

use prometheus::{GaugeVec, Opts, Registry, TextEncoder};

/// The labels of hostpath_usage_bytes, in the order of the values in [`Metrics::set`].
const LABELS: &[&str] = &["name", "path", "namespace", "pod", "volume"];

/// The registry has only hostpath_usage_bytes, so /metrics stays small. Clones share the values.
#[derive(Clone, Debug)]
pub struct Metrics {
    registry: Registry,
    usage: GaugeVec,
}

impl Default for Metrics {
    fn default() -> Metrics {
        Metrics::new().expect("the metric has a valid name and labels")
    }
}

impl Metrics {
    fn new() -> prometheus::Result<Metrics> {
        let usage = GaugeVec::new(
            Opts::new(
                "hostpath_usage_bytes",
                "Apparent size in bytes (sum of regular file sizes) of the hostpath directory.",
            ),
            LABELS,
        )?;
        let registry = Registry::new();
        registry.register(Box::new(usage.clone()))?;
        Ok(Metrics { registry, usage })
    }

    /// Publishes the size for `[name, path, namespace, pod, volume]`.
    pub fn set(&self, labels: &[&str; 5], bytes: u64) {
        self.usage.with_label_values(labels).set(bytes as f64);
    }

    pub fn remove(&self, labels: &[&str; 5]) {
        // The only error is that there is no such series, because the directory was never scanned.
        let _ = self.usage.remove_label_values(labels);
    }

    /// All metrics in the Prometheus text format.
    pub fn text(&self) -> String {
        TextEncoder::new()
            .encode_to_string(&self.registry.gather())
            .unwrap_or_default()
    }
}
