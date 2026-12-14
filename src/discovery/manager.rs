//! Keeps the scanners of auto mode in line with the pods on the node.

use std::collections::{BTreeMap, HashSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use k8s_openapi::api::core::v1::Pod;
use kube::api::ListParams;
use kube::{Api, Client};
use tokio::time::MissedTickBehavior;
use tokio_util::sync::{CancellationToken, DropGuard};
use tokio_util::task::TaskTracker;

use super::{Desired, InvalidAnnotation, Owner, claims, discover, localpv};
use crate::k8s::request;
use crate::log::Logger;
use crate::metrics::Metrics;
use crate::textfmt::duration;
use crate::{error, info, scanner, warn};

pub struct Options {
    pub client: Client,
    pub node: String,
    /// The UID of the exporter's own pod, which is not scanned.
    pub self_uid: String,
    /// Where the `/` of the host is mounted.
    pub host_root: PathBuf,
    /// The scan interval of paths without an annotation.
    pub interval: Duration,
    /// How often the pods are listed.
    pub refresh: Duration,
    pub excludes: Vec<String>,
    pub metrics: Metrics,
    pub logger: Logger,
}

/// Lists the pods of the node again and again, and has exactly one scanner per host path, whose result is published for
/// every pod volume that uses the path. Dropping it stops the scanners.
pub struct Manager {
    options: Options,
    /// By host path.
    targets: BTreeMap<String, Target>,
    /// What the log already has a warning about.
    warned: HashSet<InvalidAnnotation>,
    scanners: TaskTracker,
}

struct Target {
    interval: Duration,
    series: Arc<Mutex<Series>>,
    /// Stops the scanner.
    _scanner: DropGuard,
}

/// The published series of a host path.
struct Series {
    path: String,
    metrics: Metrics,
    /// Empty when the path is not scanned any more, so that a scan that ends late publishes nothing.
    owners: Vec<Owner>,
    /// The result of the last scan.
    bytes: Option<u64>,
}

impl Series {
    fn publish(&self, owner: &Owner, bytes: u64) {
        let name = owner.name();
        self.metrics.set(&self.labels(&name, owner), bytes);
    }

    fn labels<'a>(&'a self, name: &'a str, owner: &'a Owner) -> [&'a str; 5] {
        [
            name,
            &self.path,
            &owner.namespace,
            &owner.pod,
            &owner.volume,
        ]
    }

    fn report(&mut self, bytes: u64) {
        self.bytes = Some(bytes);
        for owner in &self.owners {
            self.publish(owner, bytes);
        }
    }

    /// Removes the series of owners that are gone. New ones get the last result right away.
    fn set_owners(&mut self, owners: Vec<Owner>) {
        for owner in self.owners.iter().filter(|o| !owners.contains(o)) {
            let name = owner.name();
            self.metrics.remove(&self.labels(&name, owner));
        }
        if let Some(bytes) = self.bytes {
            for owner in owners.iter().filter(|o| !self.owners.contains(o)) {
                self.publish(owner, bytes);
            }
        }
        self.owners = owners;
    }
}

fn lock(series: &Mutex<Series>) -> MutexGuard<'_, Series> {
    series.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Manager {
    pub fn new(options: Options) -> Manager {
        Manager {
            options,
            targets: BTreeMap::new(),
            warned: HashSet::new(),
            scanners: TaskTracker::new(),
        }
    }

    pub fn node(&self) -> &str {
        &self.options.node
    }

    /// The host paths that are scanned, with their intervals.
    pub fn targets(&self) -> Vec<(&str, Duration)> {
        self.targets
            .iter()
            .map(|(path, target)| (path.as_str(), target.interval))
            .collect()
    }

    /// Reconciles now and then every refresh, until it is cancelled and all scanners have ended.
    pub async fn run(&mut self, cancel: &CancellationToken) {
        let mut ticker = tokio::time::interval(self.options.refresh);
        ticker.set_missed_tick_behavior(MissedTickBehavior::Skip);
        let refresh = async {
            loop {
                ticker.tick().await;
                self.reconcile().await;
            }
        };
        let _: Option<()> = cancel.run_until_cancelled(refresh).await;
        self.targets.clear();
        self.scanners.close();
        self.scanners.wait().await;
    }

    /// Starts, changes and stops scanners, so they match the pods on the node. If a request fails, nothing changes.
    /// After the last request there is no await, so it can be dropped at any time.
    pub async fn reconcile(&mut self) {
        let Options {
            client,
            node,
            self_uid,
            logger,
            ..
        } = &self.options;
        let api: Api<Pod> = Api::all(client.clone());
        let on_node = ListParams::default().fields(&format!("spec.nodeName={node}"));
        let pods = match request(api.list(&on_node)).await {
            Ok(list) => list.items,
            Err(e) => {
                error!(logger, "listing pods on node failed; keeping current targets", "node" => node, "error" => e.text);
                return;
            }
        };
        let local_pvs = match localpv::resolve(client, claims(&pods, self_uid), logger).await {
            Ok(local_pvs) => local_pvs,
            Err(e) => {
                error!(logger, "resolving local persistent volumes failed; keeping current targets",
                    "node" => node, "error" => e);
                return;
            }
        };
        let found = discover(
            &pods,
            self_uid,
            &self.options.excludes,
            &local_pvs,
            self.options.interval,
        );

        // Once, not on every refresh.
        for invalid in &found.invalid {
            if !self.warned.contains(invalid) {
                warn!(logger, "ignoring invalid annotation",
                    "object" => &invalid.object, "annotation" => invalid.key, "value" => &invalid.value,
                    "error" => &invalid.error);
            }
        }
        self.warned = found.invalid.into_iter().collect();

        self.targets.retain(|path, target| {
            let keep = found.paths.contains_key(path);
            if !keep {
                lock(&target.series).set_owners(Vec::new());
                info!(logger, "hostpath no longer declared, stopped scanning", "path" => path);
            }
            keep
        });
        for (path, desired) in found.paths {
            self.apply(path, desired);
        }
    }

    fn apply(&mut self, path: String, desired: Desired) {
        let Desired { owners, interval } = desired;
        let logger = &self.options.logger;
        let series = match self.targets.get(&path) {
            Some(target) => {
                lock(&target.series).set_owners(owners);
                if target.interval == interval {
                    return;
                }
                // Only the scanner is replaced, so the published series stay.
                info!(logger, "scan interval changed, restarting scanner",
                    "path" => &path, "old" => duration(target.interval), "new" => duration(interval));
                target.series.clone()
            }
            None => {
                let names: Vec<String> = owners.iter().map(Owner::name).collect();
                info!(logger, "discovered hostpath, started scanning",
                    "path" => &path, "owners" => format!("[{}]", names.join(" ")), "interval" => interval);
                Arc::new(Mutex::new(Series {
                    path: path.clone(),
                    metrics: self.options.metrics.clone(),
                    owners,
                    bytes: None,
                }))
            }
        };
        let scanner = self.start(path.clone(), interval, series.clone());
        self.targets.insert(
            path,
            Target {
                interval,
                series,
                _scanner: scanner,
            },
        );
    }

    /// Starts a scanner, which runs until the guard is dropped.
    fn start(&self, path: String, interval: Duration, series: Arc<Mutex<Series>>) -> DropGuard {
        let cancel = CancellationToken::new();
        let guard = cancel.clone().drop_guard();
        let logger = self.options.logger.clone();
        let mut scan_path = self.options.host_root.clone();
        // Pushing an empty path would add a slash.
        if path != "/" {
            scan_path.push(&path[1..]);
        }
        self.scanners.spawn(async move {
            let report = |bytes| lock(&series).report(bytes);
            scanner::run(cancel, &path, &scan_path, interval, &logger, report).await;
        });
        guard
    }
}
