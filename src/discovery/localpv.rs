//! Finds the local PersistentVolumes behind claims.

use std::collections::{BTreeMap, BTreeSet};

use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim};
use kube::{Api, Client};

use super::{ClaimKey, LocalPv};
use crate::k8s::{RequestError, request};
use crate::log::Logger;
use crate::{debug, error};

/// The local PVs with a file system that claims are bound to. Objects that do not exist, and claims that are not bound
/// or not to a local PV, are left out. So is everything that the role does not allow to get, with an error in the log,
/// so hostPath volumes are found without it. Any other failed request is an error.
pub async fn resolve(
    client: &Client,
    claims: BTreeSet<ClaimKey>,
    logger: &Logger,
) -> Result<BTreeMap<ClaimKey, LocalPv>, String> {
    let mut forbidden = None;
    let mut check = |e: RequestError, kind: &str, name: &str| {
        if e.not_found {
            debug!(logger, &format!("{kind} not found, skipping"), "name" => name);
        } else if e.forbidden {
            forbidden = Some(e.text);
        } else {
            return Err(format!("getting {kind} {name}: {}", e.text));
        }
        Ok(())
    };

    let mut result = BTreeMap::new();
    for key in claims {
        let api: Api<PersistentVolumeClaim> = Api::namespaced(client.clone(), &key.namespace);
        let claim = match request(api.get(&key.name)).await {
            Ok(claim) => claim,
            Err(e) => {
                let name = format!("{}/{}", key.namespace, key.name);
                check(e, "persistentvolumeclaim", &name)?;
                continue;
            }
        };
        let name = match claim.spec.and_then(|s| s.volume_name) {
            Some(name) if !name.is_empty() => name,
            _ => continue,
        };
        let api: Api<PersistentVolume> = Api::all(client.clone());
        let pv = match request(api.get(&name)).await {
            Ok(pv) => pv,
            Err(e) => {
                check(e, "persistentvolume", &name)?;
                continue;
            }
        };
        let Some(spec) = pv.spec else { continue };
        let Some(local) = spec.local.filter(|l| !l.path.is_empty()) else {
            continue;
        };
        if spec.volume_mode.as_deref() == Some("Block") {
            continue;
        }
        let pv = LocalPv {
            name,
            path: local.path,
            annotations: pv.metadata.annotations.unwrap_or_default(),
        };
        result.insert(key, pv);
    }

    if let Some(e) = forbidden {
        error!(
            logger,
            "not allowed to get persistentvolumeclaims/persistentvolumes; local PVs are not discovered (check RBAC)",
            "error" => e,
        );
    }
    Ok(result)
}
