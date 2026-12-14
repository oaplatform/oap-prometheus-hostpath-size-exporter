//! The part of the Kubernetes API that the exporter uses, in memory.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex, MutexGuard};

use http::{Request, Response, StatusCode};
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim, Pod};
use kube::client::Body;
use kube::{Client, ResourceExt};
use serde::Serialize;
use serde_json::{Value, json};

#[derive(Default)]
pub struct Cluster {
    /// By `<namespace>/<name>`.
    pub pods: BTreeMap<String, Pod>,
    /// By `<namespace>/<name>`.
    pub claims: BTreeMap<String, PersistentVolumeClaim>,
    pub volumes: BTreeMap<String, PersistentVolume>,
    /// The answer to all requests for paths that start with this.
    pub fail: Option<(&'static str, StatusCode)>,
}

#[derive(Clone, Default)]
pub struct FakeKube(Arc<Mutex<Cluster>>);

fn status(code: StatusCode, message: &str) -> (StatusCode, Value) {
    let reason = code.canonical_reason().unwrap_or_default().replace(' ', "");
    let body = json!({
        "kind": "Status", "apiVersion": "v1", "metadata": {}, "status": "Failure", "message": message,
        "reason": reason, "code": code.as_u16(),
    });
    (code, body)
}

fn object(object: Option<&impl Serialize>, name: &str) -> (StatusCode, Value) {
    match object {
        Some(object) => (StatusCode::OK, serde_json::to_value(object).unwrap()),
        None => status(StatusCode::NOT_FOUND, &format!("{name:?} not found")),
    }
}

impl FakeKube {
    pub fn new(pods: impl IntoIterator<Item = Pod>) -> FakeKube {
        let fake = FakeKube::default();
        for pod in pods {
            fake.put(pod);
        }
        fake
    }

    pub fn lock(&self) -> MutexGuard<'_, Cluster> {
        self.0.lock().unwrap()
    }

    pub fn put(&self, pod: Pod) {
        let key = format!("{}/{}", pod.namespace().unwrap(), pod.name_any());
        self.lock().pods.insert(key, pod);
    }

    pub fn remove(&self, key: &str) {
        self.lock().pods.remove(key).unwrap();
    }

    pub fn client(&self) -> Client {
        let fake = self.clone();
        let service = tower::service_fn(move |request: Request<Body>| {
            let (code, body) = fake.answer(request.uri());
            let response = Response::builder()
                .status(code)
                .body(Body::from(body.to_string().into_bytes()))
                .unwrap();
            std::future::ready(Ok::<_, kube::Error>(response))
        });
        Client::new(service, "default")
    }

    fn answer(&self, uri: &http::Uri) -> (StatusCode, Value) {
        let cluster = self.lock();
        let path = uri.path();
        if let Some((_, code)) = cluster.fail.filter(|(prefix, _)| path.starts_with(prefix)) {
            return status(code, "made to fail");
        }
        let path: Vec<&str> = path.trim_start_matches("/api/v1/").split('/').collect();
        match path.as_slice() {
            // All pods, or those of the node in the field selector.
            ["pods"] => {
                let query = uri.query().unwrap_or_default();
                let node = query
                    .split('&')
                    .find_map(|q| q.strip_prefix("fieldSelector=spec.nodeName%3D"));
                let on_node = |pod: &&Pod| {
                    node.is_none() || pod.spec.as_ref().unwrap().node_name.as_deref() == node
                };
                let pods: Vec<&Pod> = cluster.pods.values().filter(on_node).collect();
                let body =
                    json!({"kind": "PodList", "apiVersion": "v1", "metadata": {}, "items": pods});
                (StatusCode::OK, body)
            }
            ["namespaces", namespace, "pods", name] => {
                object(cluster.pods.get(&format!("{namespace}/{name}")), name)
            }
            ["namespaces", namespace, "persistentvolumeclaims", name] => {
                object(cluster.claims.get(&format!("{namespace}/{name}")), name)
            }
            ["persistentvolumes", name] => object(cluster.volumes.get(*name), name),
            _ => status(StatusCode::METHOD_NOT_ALLOWED, "not part of the fake"),
        }
    }
}
