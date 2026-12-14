//! Which pod the exporter is.

use k8s_openapi::api::core::v1::Pod;
use kube::{Api, Client};

use crate::k8s::request;

const NAMESPACE_FILE: &str = "/var/run/secrets/kubernetes.io/serviceaccount/namespace";
const HOSTNAME_FILE: &str = "/proc/sys/kernel/hostname";

/// The name and the namespace of the own pod: `$POD_NAME`, or the hostname (which is the same without hostNetwork), and
/// `$POD_NAMESPACE`, or the namespace of the service account.
pub fn self_identity(getenv: &dyn Fn(&str) -> String) -> Result<(String, String), String> {
    let find = |variable: &str, file: &str, what: &str| match getenv(variable) {
        value if !value.is_empty() => Ok(value),
        _ => match std::fs::read_to_string(file) {
            Ok(text) => Ok(text.trim().to_string()),
            Err(e) => Err(format!(
                "cannot determine own {what} (set {variable} via the downward API): {file}: {e}"
            )),
        },
    };
    Ok((
        find("POD_NAME", HOSTNAME_FILE, "pod name")?,
        find("POD_NAMESPACE", NAMESPACE_FILE, "namespace")?,
    ))
}

/// What auto mode needs to know about the own pod.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct OwnPod {
    pub node: String,
    pub uid: String,
}

/// Gets the own pod. It is an error if it is not controlled by a DaemonSet.
pub async fn check_daemon_set(
    client: &Client,
    name: &str,
    namespace: &str,
) -> Result<OwnPod, String> {
    let api: Api<Pod> = Api::namespaced(client.clone(), namespace);
    let pod = request(api.get(name))
        .await
        .map_err(|e| format!("--auto: cannot get own pod {namespace}/{name}: {}", e.text))?;

    let owners = pod.metadata.owner_references.unwrap_or_default();
    let Some(owner) = owners.iter().find(|o| o.controller == Some(true)) else {
        return Err(format!(
            "--auto requires running as a DaemonSet pod; pod {namespace}/{name} has no controller"
        ));
    };
    if owner.kind != "DaemonSet" {
        return Err(format!(
            "--auto requires running as a DaemonSet pod; pod {namespace}/{name} is owned by {}/{}",
            owner.kind, owner.name
        ));
    }
    match pod.spec.and_then(|s| s.node_name) {
        Some(node) if !node.is_empty() => Ok(OwnPod {
            node,
            uid: pod.metadata.uid.unwrap_or_default(),
        }),
        _ => Err(format!(
            "--auto: own pod {namespace}/{name} has no spec.nodeName"
        )),
    }
}
