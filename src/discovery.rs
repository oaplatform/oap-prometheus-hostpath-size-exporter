//! Auto mode: finds the host paths that the pods on the own node use (hostPath volumes and local PersistentVolumes),
//! applies the `oap/host-path-*` annotations, and keeps one scanner per path. The functions here are pure; the
//! submodules talk to the Kubernetes API.

mod annotations;
mod identity;
mod localpv;
mod manager;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::time::Duration;

use k8s_openapi::api::core::v1::{Pod, Volume};

pub use annotations::{EXCLUDE, INTERVAL, InvalidAnnotation, REFRESH, Settings};
pub use identity::{OwnPod, check_daemon_set, self_identity};
pub use manager::{Manager, Options};

/// A pod volume that uses a host path.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Owner {
    pub namespace: String,
    pub pod: String,
    pub volume: String,
}

impl Owner {
    /// The value of the label `name`.
    pub fn name(&self) -> String {
        format!("{}/{}/{}", self.namespace, self.pod, self.volume)
    }
}

/// A PersistentVolumeClaim.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct ClaimKey {
    pub namespace: String,
    pub name: String,
}

/// The local PersistentVolume that a claim is bound to.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct LocalPv {
    pub name: String,
    pub path: String,
    pub annotations: BTreeMap<String, String>,
}

/// How a host path has to be scanned.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Desired {
    /// Sorted.
    pub owners: Vec<Owner>,
    /// The smallest one of all owners.
    pub interval: Duration,
}

#[derive(Debug, Default, PartialEq, Eq)]
pub struct Discovery {
    /// By host path.
    pub paths: BTreeMap<String, Desired>,
    /// These were ignored.
    pub invalid: Vec<InvalidAnnotation>,
}

/// Whether the pod does not count: it is the exporter itself or has finished.
fn skip_pod(pod: &Pod, self_uid: &str) -> bool {
    let phase = pod.status.as_ref().and_then(|s| s.phase.as_deref());
    pod.metadata.uid.as_deref() == Some(self_uid) || matches!(phase, Some("Succeeded" | "Failed"))
}

fn namespace(pod: &Pod) -> &str {
    pod.metadata.namespace.as_deref().unwrap_or_default()
}

fn pod_name(pod: &Pod) -> &str {
    pod.metadata.name.as_deref().unwrap_or_default()
}

fn volumes(pod: &Pod) -> &[Volume] {
    pod.spec
        .as_ref()
        .and_then(|s| s.volumes.as_deref())
        .unwrap_or_default()
}

/// The claim of a volume: the one it names, or the one that is generated for a generic ephemeral volume.
fn claim(pod: &Pod, volume: &Volume) -> Option<ClaimKey> {
    let name = match &volume.persistent_volume_claim {
        Some(claim) if !claim.claim_name.is_empty() => claim.claim_name.clone(),
        _ if volume.ephemeral.is_some() => format!("{}-{}", pod_name(pod), volume.name),
        _ => return None,
    };
    Some(ClaimKey {
        namespace: namespace(pod).into(),
        name,
    })
}

/// All claims that the pods use.
pub fn claims(pods: &[Pod], self_uid: &str) -> BTreeSet<ClaimKey> {
    pods.iter()
        .filter(|pod| !skip_pod(pod, self_uid))
        .flat_map(|pod| volumes(pod).iter().filter_map(|v| claim(pod, v)))
        .collect()
}

/// All host paths that the pods use: those of hostPath volumes, and of claims that are bound to one of local_pvs. Left
/// out are the exporter's own pod, finished pods, hostPath types that are no directory, and excluded paths and volumes.
pub fn discover(
    pods: &[Pod],
    self_uid: &str,
    excludes: &[String],
    local_pvs: &BTreeMap<ClaimKey, LocalPv>,
    default_interval: Duration,
) -> Discovery {
    let mut found = Discovery::default();
    let mut pv_settings: HashMap<&str, Settings> = HashMap::new();
    for pod in pods.iter().filter(|pod| !skip_pod(pod, self_uid)) {
        let object = format!("pod {}/{}", namespace(pod), pod_name(pod));
        let pod_settings = match &pod.metadata.annotations {
            Some(annotations) => Settings::parse(&object, annotations, &mut found.invalid),
            None => Settings::default(),
        };
        for volume in volumes(pod) {
            let (path, settings) = if let Some(host_path) = &volume.host_path {
                let not_a_directory = matches!(
                    host_path.type_.as_deref(),
                    Some("File" | "FileOrCreate" | "Socket" | "CharDevice" | "BlockDevice")
                );
                if not_a_directory {
                    continue;
                }
                (&host_path.path, pod_settings)
            } else {
                let Some(pv) = claim(pod, volume).and_then(|claim| local_pvs.get(&claim)) else {
                    continue;
                };
                let settings = pv_settings.entry(&pv.name).or_insert_with(|| {
                    let object = format!("persistentvolume {}", pv.name);
                    Settings::parse(&object, &pv.annotations, &mut found.invalid)
                });
                (&pv.path, settings.or(pod_settings))
            };
            if settings.exclude == Some(true) || !path.starts_with('/') {
                continue;
            }
            let path = clean(path);
            if excluded(&path, excludes) {
                continue;
            }
            let interval = settings.interval.unwrap_or(default_interval);
            let desired = found.paths.entry(path).or_insert_with(|| Desired {
                owners: Vec::new(),
                interval,
            });
            desired.interval = desired.interval.min(interval);
            desired.owners.push(Owner {
                namespace: namespace(pod).into(),
                pod: pod_name(pod).into(),
                volume: volume.name.clone(),
            });
        }
    }
    for desired in found.paths.values_mut() {
        desired.owners.sort();
    }
    found
}

/// The shortest form of an absolute path: without `.`, `..`, and slashes that are not needed.
pub fn clean(path: &str) -> String {
    let mut parts = Vec::new();
    for part in path.split('/') {
        match part {
            "" | "." => {}
            ".." => {
                parts.pop();
            }
            _ => parts.push(part),
        }
    }
    format!("/{}", parts.join("/"))
}

/// Whether a clean path is one of excludes or under one. `/` excludes only itself.
pub fn excluded(path: &str, excludes: &[String]) -> bool {
    excludes.iter().any(|exclude| {
        let exclude = clean(exclude);
        match path.strip_prefix(&exclude) {
            Some("") => true,
            Some(rest) => exclude != "/" && rest.starts_with('/'),
            None => false,
        }
    })
}
