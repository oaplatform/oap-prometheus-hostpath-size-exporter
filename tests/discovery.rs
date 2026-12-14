//! Auto mode, with the Kubernetes API in memory.

mod common;

use std::collections::BTreeMap;
use std::path::Path;
use std::time::Duration;

use common::kube::FakeKube;
use common::{Buffer, wait_for, write_file};
use hostpath_size_exporter::discovery::{
    ClaimKey, Desired, EXCLUDE, INTERVAL, InvalidAnnotation, LocalPv, Manager, Options, OwnPod,
    Owner, REFRESH, Settings, check_daemon_set, claims, clean, discover, excluded, self_identity,
};
use hostpath_size_exporter::log::{Level, Logger};
use hostpath_size_exporter::metrics::Metrics;
use http::StatusCode;
use k8s_openapi::api::core::v1::{PersistentVolume, PersistentVolumeClaim, Pod};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

const SECOND: Duration = Duration::from_secs(1);
const MINUTE: Duration = Duration::from_secs(60);
const HOUR: Duration = Duration::from_secs(3600);

fn host_vol(name: &str, path: &str) -> Value {
    json!({"name": name, "hostPath": {"path": path}})
}

fn typed_vol(name: &str, path: &str, kind: &str) -> Value {
    json!({"name": name, "hostPath": {"path": path, "type": kind}})
}

fn pvc_vol(name: &str, claim: &str) -> Value {
    json!({"name": name, "persistentVolumeClaim": {"claimName": claim}})
}

fn ephemeral_vol(name: &str) -> Value {
    json!({"name": name, "ephemeral": {}})
}

/// A pod on node-1 with the UID `<namespace>/<name>`.
fn pod(namespace: &str, name: &str, phase: &str, volumes: Vec<Value>) -> Pod {
    serde_json::from_value(json!({
        "metadata": {"namespace": namespace, "name": name, "uid": format!("{namespace}/{name}")},
        "spec": {"nodeName": "node-1", "containers": [], "volumes": volumes},
        "status": {"phase": phase},
    }))
    .unwrap()
}

fn annotations(pairs: &[(&str, &str)]) -> BTreeMap<String, String> {
    pairs
        .iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

fn annotated(mut pod: Pod, pairs: &[(&str, &str)]) -> Pod {
    pod.metadata.annotations = Some(annotations(pairs));
    pod
}

fn owner(namespace: &str, pod: &str, volume: &str) -> Owner {
    Owner {
        namespace: namespace.into(),
        pod: pod.into(),
        volume: volume.into(),
    }
}

fn claim(namespace: &str, name: &str) -> ClaimKey {
    ClaimKey {
        namespace: namespace.into(),
        name: name.into(),
    }
}

#[test]
fn settings() {
    let parsed = |interval, exclude| Settings { interval, exclude };
    type Case<'a> = (&'a [(&'a str, &'a str)], Settings, &'a [&'a str]);
    let cases: &[Case] = &[
        (&[], parsed(None, None), &[]),
        (&[(INTERVAL, "30s")], parsed(Some(30 * SECOND), None), &[]),
        (&[(REFRESH, "5m")], parsed(Some(5 * MINUTE), None), &[]),
        (
            &[(INTERVAL, "30s"), (REFRESH, "5m")],
            parsed(Some(30 * SECOND), None),
            &[],
        ),
        (
            &[(INTERVAL, "soon"), (REFRESH, "5m")],
            parsed(Some(5 * MINUTE), None),
            &["time: invalid duration \"soon\""],
        ),
        (
            &[(INTERVAL, "0s")],
            parsed(None, None),
            &["must be positive"],
        ),
        (&[(EXCLUDE, "true")], parsed(None, Some(true)), &[]),
        (&[(EXCLUDE, "false")], parsed(None, Some(false)), &[]),
        (
            &[(EXCLUDE, "maybe")],
            parsed(None, None),
            &["strconv.ParseBool: parsing \"maybe\": invalid syntax"],
        ),
    ];
    for (pairs, expected, errors) in cases {
        let mut invalid = Vec::new();
        let got = Settings::parse("pod a/b", &annotations(pairs), &mut invalid);
        assert_eq!(got, *expected, "{pairs:?}");
        let got: Vec<&str> = invalid.iter().map(|i| i.error.as_str()).collect();
        assert_eq!(got, *errors, "{pairs:?}");
    }
}

#[test]
fn settings_with_fallback() {
    let settings = |interval, exclude| Settings { interval, exclude };
    let pod = settings(Some(HOUR), Some(true));
    assert_eq!(
        settings(Some(MINUTE), None).or(pod),
        settings(Some(MINUTE), Some(true))
    );
    assert_eq!(
        settings(None, Some(false)).or(pod),
        settings(Some(HOUR), Some(false))
    );
}

#[test]
fn used_claims() {
    let pods = [
        pod(
            "monitoring",
            "exporter",
            "Running",
            vec![pvc_vol("x", "self-claim")],
        ),
        pod(
            "b",
            "app",
            "Running",
            vec![
                pvc_vol("data", "data"),
                ephemeral_vol("scratch"),
                host_vol("h", "/h"),
            ],
        ),
        pod(
            "a",
            "app",
            "Pending",
            vec![pvc_vol("data", "shared"), pvc_vol("data2", "shared")],
        ),
        pod("a", "done", "Failed", vec![pvc_vol("data", "old")]),
    ];
    let got: Vec<ClaimKey> = claims(&pods, "monitoring/exporter").into_iter().collect();
    assert_eq!(
        got,
        [
            claim("a", "shared"),
            claim("b", "app-scratch"),
            claim("b", "data")
        ]
    );
}

#[test]
fn discover_host_paths() {
    let pods = [
        pod(
            "monitoring",
            "exporter",
            "Running",
            vec![host_vol("host", "/")],
        ),
        pod(
            "b",
            "app",
            "Running",
            vec![
                typed_vol("data", "/var/lib/app/", "Directory"),
                typed_vol("sock", "/run/containerd.sock", "Socket"),
                typed_vol("conf", "/etc/app.conf", "File"),
                json!({"name": "tmp", "emptyDir": {}}),
            ],
        ),
        pod(
            "a",
            "app2",
            "Pending",
            vec![host_vol("shared", "/var/lib/app")],
        ),
        pod(
            "a",
            "done",
            "Succeeded",
            vec![host_vol("old", "/var/lib/old")],
        ),
        pod(
            "c",
            "logs",
            "Running",
            vec![
                host_vol("logs", "/var/log"),
                host_vol("nested", "/var/log/pods"),
                host_vol("root", "/"),
            ],
        ),
    ];
    let excludes = ["/var/log".to_string(), "/".to_string()];
    let found = discover(
        &pods,
        "monitoring/exporter",
        &excludes,
        &BTreeMap::new(),
        MINUTE,
    );
    let expected = Desired {
        owners: vec![owner("a", "app2", "shared"), owner("b", "app", "data")],
        interval: MINUTE,
    };
    assert_eq!(
        found.paths,
        BTreeMap::from([("/var/lib/app".into(), expected)])
    );
    assert_eq!(found.invalid, []);
}

#[test]
fn discover_local_pvs_and_annotations() {
    let pods = [
        annotated(
            pod(
                "a",
                "web",
                "Running",
                vec![
                    pvc_vol("data", "data-web"),
                    host_vol("cache", "/mnt/disk1/"),
                ],
            ),
            &[(INTERVAL, "10s")],
        ),
        annotated(
            pod("d", "slow", "Running", vec![host_vol("h", "/mnt/disk1")]),
            &[(INTERVAL, "1h")],
        ),
        annotated(
            pod("a", "job", "Running", vec![ephemeral_vol("scratch")]),
            &[(INTERVAL, "1s")],
        ),
        pod("b", "api", "Running", vec![pvc_vol("data", "api-data")]),
        annotated(
            pod(
                "b",
                "skip",
                "Running",
                vec![host_vol("h", "/mnt/disk1"), pvc_vol("local", "skip-local")],
            ),
            &[(EXCLUDE, "true")],
        ),
        pod("c", "unresolved", "Running", vec![pvc_vol("x", "nope")]),
        annotated(
            pod("c", "bad", "Running", vec![host_vol("h", "/mnt/disk5")]),
            &[(INTERVAL, "fast")],
        ),
        pod("c", "excl", "Running", vec![pvc_vol("logs", "logs")]),
    ];
    let pv = |name: &str, path: &str, pairs: &[(&str, &str)]| LocalPv {
        name: name.into(),
        path: path.into(),
        annotations: annotations(pairs),
    };
    let local_pvs = BTreeMap::from([
        (claim("a", "data-web"), pv("pv1", "/mnt/disk1", &[])),
        (
            claim("a", "job-scratch"),
            pv("pv2", "/mnt/disk2", &[(INTERVAL, "5m")]),
        ),
        (
            claim("b", "api-data"),
            pv("pv3", "/mnt/disk3", &[(EXCLUDE, "true")]),
        ),
        (
            claim("b", "skip-local"),
            pv("pv4", "/mnt/disk4", &[(EXCLUDE, "false")]),
        ),
        (claim("c", "logs"), pv("pv6", "/var/log/x", &[])),
    ]);
    let found = discover(&pods, "", &["/var/log".into()], &local_pvs, MINUTE);

    let desired = |owners: &[Owner], interval| Desired {
        owners: owners.to_vec(),
        interval,
    };
    let expected = BTreeMap::from([
        // Owners of both kinds, and the smallest interval. b/skip/h is excluded by its pod.
        (
            "/mnt/disk1".into(),
            desired(
                &[
                    owner("a", "web", "cache"),
                    owner("a", "web", "data"),
                    owner("d", "slow", "h"),
                ],
                10 * SECOND,
            ),
        ),
        // The PV wins over the pod, with the interval…
        (
            "/mnt/disk2".into(),
            desired(&[owner("a", "job", "scratch")], 5 * MINUTE),
        ),
        // … and with exclude=false.
        (
            "/mnt/disk4".into(),
            desired(&[owner("b", "skip", "local")], MINUTE),
        ),
        // An invalid annotation is ignored.
        (
            "/mnt/disk5".into(),
            desired(&[owner("c", "bad", "h")], MINUTE),
        ),
    ]);
    assert_eq!(found.paths, expected);
    assert_eq!(
        found.invalid,
        [InvalidAnnotation {
            object: "pod c/bad".into(),
            key: INTERVAL,
            value: "fast".into(),
            error: "time: invalid duration \"fast\"".into(),
        }]
    );
}

#[test]
fn excluded_paths() {
    let cases: &[(&str, &[&str], bool)] = &[
        ("/var/log", &["/var/log"], true),
        ("/var/log/pods", &["/var/log/"], true),
        ("/var/logs", &["/var/log"], false),
        ("/", &["/"], true),
        ("/data", &["/"], false),
        ("/data", &[], false),
        ("/data", &["/other", "/data"], true),
    ];
    for (path, excludes, expected) in cases {
        assert_eq!(
            excluded(path, &common::strings(excludes)),
            *expected,
            "{path} {excludes:?}"
        );
    }
}

#[test]
fn clean_paths() {
    for (path, expected) in [
        ("/", "/"),
        ("//", "/"),
        ("/a/b/", "/a/b"),
        ("/a//b/./c", "/a/b/c"),
        ("/a/../b", "/b"),
        ("/../../a", "/a"),
    ] {
        assert_eq!(clean(path), expected, "{path}");
    }
}

#[test]
fn identity_from_environment() {
    let env = |name: &str| match name {
        "POD_NAME" => "exporter-x".to_string(),
        "POD_NAMESPACE" => "monitoring".to_string(),
        _ => String::new(),
    };
    assert_eq!(
        self_identity(&env),
        Ok(("exporter-x".into(), "monitoring".into()))
    );
    // There is no service account here.
    let error = self_identity(&|name| match name {
        "POD_NAME" => "exporter-x".into(),
        _ => String::new(),
    })
    .unwrap_err();
    assert!(
        error.starts_with("cannot determine own namespace (set POD_NAMESPACE"),
        "{error}"
    );
}

#[tokio::test]
async fn daemon_set_is_required() {
    let owned = |name: &str, kind: &str| {
        let mut pod = pod("monitoring", name, "Running", vec![]);
        if !kind.is_empty() {
            pod.metadata.owner_references = serde_json::from_value(json!([
                {"apiVersion": "apps/v1", "kind": kind, "name": "owner", "uid": "1", "controller": true}
            ]))
            .unwrap();
        }
        pod
    };
    let mut pending = owned("pending-pod", "DaemonSet");
    pending.spec.as_mut().unwrap().node_name = None;
    let fake = FakeKube::new([
        owned("ds-pod", "DaemonSet"),
        owned("rs-pod", "ReplicaSet"),
        owned("bare-pod", ""),
        pending,
    ]);
    let client = fake.client();
    assert_eq!(
        check_daemon_set(&client, "ds-pod", "monitoring").await,
        Ok(OwnPod {
            node: "node-1".into(),
            uid: "monitoring/ds-pod".into()
        })
    );
    for (pod, expected) in [
        ("rs-pod", "is owned by ReplicaSet/owner"),
        ("bare-pod", "has no controller"),
        ("missing-pod", "cannot get own pod monitoring/missing-pod"),
        ("pending-pod", "has no spec.nodeName"),
    ] {
        let error = check_daemon_set(&client, pod, "monitoring")
            .await
            .unwrap_err();
        assert!(error.contains(expected), "{pod}: {error}");
    }
}

struct Auto {
    manager: Manager,
    metrics: Metrics,
    log: Buffer,
}

impl Auto {
    fn new(fake: &FakeKube, host_root: &Path) -> Auto {
        let metrics = Metrics::default();
        let log = Buffer::default();
        let manager = Manager::new(Options {
            client: fake.client(),
            node: "node-1".into(),
            self_uid: "monitoring/exporter".into(),
            host_root: host_root.into(),
            interval: HOUR,
            refresh: HOUR,
            excludes: Vec::new(),
            metrics: metrics.clone(),
            logger: Logger::new(log.clone(), Level::Debug),
        });
        Auto {
            manager,
            metrics,
            log,
        }
    }

    /// Waits until exactly these series are published: path, owner and bytes.
    async fn wait_series(&self, expected: &[(&str, Owner, u64)]) {
        let mut expected: Vec<String> = expected
            .iter()
            .map(|(path, o, bytes)| {
                format!(
                    "hostpath_usage_bytes{{name=\"{}\",namespace=\"{}\",path=\"{path}\",pod=\"{}\",volume=\"{}\"}} \
                     {bytes}",
                    o.name(),
                    o.namespace,
                    o.pod,
                    o.volume
                )
            })
            .collect();
        expected.sort();
        wait_for(&format!("{expected:#?}\n{}", self.log.text()), || {
            let text = self.metrics.text();
            let mut series: Vec<&str> = text.lines().filter(|l| !l.starts_with('#')).collect();
            series.sort();
            series == expected
        })
        .await;
    }

    fn logged(&self, text: &str) -> usize {
        self.log.text().matches(text).count()
    }
}

#[tokio::test]
async fn series_follow_the_pods() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "/data/app", "f.bin", 42);
    let app = |name: &str| pod("ns", name, "Running", vec![host_vol("data", "/data/app")]);
    let mut other = app("other-node");
    other.spec.as_mut().unwrap().node_name = Some("node-2".into());
    let fake = FakeKube::new([app("app-1"), other]);
    let mut auto = Auto::new(&fake, root.path());
    let series = |pod| ("/data/app", owner("ns", pod, "data"), 42);

    // Only the pod on this node.
    auto.manager.reconcile().await;
    auto.wait_series(&[series("app-1")]).await;

    // Another pod with the same path: the last result right away, and no other scan.
    fake.put(app("app-2"));
    auto.manager.reconcile().await;
    auto.wait_series(&[series("app-1"), series("app-2")]).await;
    assert_eq!(auto.manager.targets(), [("/data/app", HOUR)]);
    assert_eq!(auto.logged("scan start"), 1);

    fake.remove("ns/app-1");
    auto.manager.reconcile().await;
    auto.wait_series(&[series("app-2")]).await;

    // If the pods cannot be listed, everything stays.
    fake.lock().fail = Some(("/api/v1/pods", StatusCode::INTERNAL_SERVER_ERROR));
    auto.manager.reconcile().await;
    auto.wait_series(&[series("app-2")]).await;
    assert_eq!(auto.logged("listing pods on node failed"), 1);
    fake.lock().fail = None;

    fake.remove("ns/app-2");
    auto.manager.reconcile().await;
    auto.wait_series(&[]).await;
    assert_eq!(auto.manager.targets(), []);
}

#[tokio::test]
async fn local_pvs() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "/mnt/disk1", "f.bin", 7);
    write_file(root.path(), "/mnt/other", "f.bin", 3);
    let db = pod(
        "ns",
        "db",
        "Running",
        vec![
            pvc_vol("data", "data-db"),
            pvc_vol("nfs", "nfs-claim"),
            pvc_vol("raw", "raw-claim"),
            pvc_vol("gone", "missing"),
            pvc_vol("pending", "unbound"),
            pvc_vol("lost", "lost-claim"),
        ],
    );
    let fake = FakeKube::new([db]);
    for (name, volume) in [
        ("data-db", Some("pv-local")),
        ("nfs-claim", Some("pv-nfs")),
        ("raw-claim", Some("pv-block")),
        ("unbound", None),
        ("lost-claim", Some("pv-deleted")),
    ] {
        let claim: PersistentVolumeClaim = serde_json::from_value(json!({
            "metadata": {"namespace": "ns", "name": name}, "spec": {"volumeName": volume},
        }))
        .unwrap();
        fake.lock().claims.insert(format!("ns/{name}"), claim);
    }
    for (name, spec) in [
        (
            "pv-local",
            json!({"local": {"path": "/mnt/disk1"}, "volumeMode": "Filesystem"}),
        ),
        (
            "pv-nfs",
            json!({"nfs": {"server": "nfs", "path": "/export"}, "volumeMode": "Filesystem"}),
        ),
        (
            "pv-block",
            json!({"local": {"path": "/mnt/raw"}, "volumeMode": "Block"}),
        ),
    ] {
        let pv: PersistentVolume =
            serde_json::from_value(json!({"metadata": {"name": name}, "spec": spec})).unwrap();
        fake.lock().volumes.insert(name.into(), pv);
    }
    let mut auto = Auto::new(&fake, root.path());

    // Only the local PV with a file system.
    let data = ("/mnt/disk1", owner("ns", "db", "data"), 7);
    auto.manager.reconcile().await;
    auto.wait_series(std::slice::from_ref(&data)).await;
    assert_eq!(auto.manager.targets(), [("/mnt/disk1", HOUR)]);

    // If a PV cannot be read, everything stays, and the new pod has to wait.
    fake.put(pod(
        "ns",
        "other",
        "Running",
        vec![host_vol("h", "/mnt/other")],
    ));
    fake.lock().fail = Some((
        "/api/v1/persistentvolumes",
        StatusCode::INTERNAL_SERVER_ERROR,
    ));
    auto.manager.reconcile().await;
    assert_eq!(auto.manager.targets(), [("/mnt/disk1", HOUR)]);
    auto.wait_series(&[data]).await;
    assert_eq!(
        auto.logged("resolving local persistent volumes failed; keeping current targets"),
        1
    );

    // If that is not allowed, there are only hostPath volumes.
    fake.lock().fail = Some(("/api/v1/persistentvolumes", StatusCode::FORBIDDEN));
    auto.manager.reconcile().await;
    auto.wait_series(&[("/mnt/other", owner("ns", "other", "h"), 3)])
        .await;
    assert_eq!(auto.manager.targets(), [("/mnt/other", HOUR)]);
    assert_eq!(auto.logged("(check RBAC)"), 1);
}

#[tokio::test]
async fn interval_changes() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "/data", "f.bin", 5);
    let app = || pod("ns", "app", "Running", vec![host_vol("data", "/data")]);
    let fake = FakeKube::new([annotated(app(), &[(INTERVAL, "30m")])]);
    let mut auto = Auto::new(&fake, root.path());
    let series = |bytes| [("/data", owner("ns", "app", "data"), bytes)];

    auto.manager.reconcile().await;
    auto.wait_series(&series(5)).await;
    assert_eq!(auto.manager.targets(), [("/data", 30 * MINUTE)]);

    // The new scanner starts with a scan. Until it ends, the old value stays.
    write_file(root.path(), "/data", "f.bin", 9);
    fake.put(annotated(app(), &[(INTERVAL, "45m")]));
    auto.manager.reconcile().await;
    assert!(auto.metrics.text().contains("hostpath_usage_bytes{"));
    assert_eq!(auto.manager.targets(), [("/data", 45 * MINUTE)]);
    auto.wait_series(&series(9)).await;

    fake.put(app());
    auto.manager.reconcile().await;
    assert_eq!(auto.manager.targets(), [("/data", HOUR)]);
    assert_eq!(auto.logged("scan interval changed, restarting scanner"), 2);
}

#[tokio::test]
async fn invalid_annotation_is_logged_once() {
    let root = tempfile::tempdir().unwrap();
    let app = |value| {
        let app = pod("ns", "app", "Running", vec![host_vol("data", "/data")]);
        annotated(app, &[(EXCLUDE, value)])
    };
    let fake = FakeKube::new([app("maybe")]);
    let mut auto = Auto::new(&fake, root.path());
    auto.manager.reconcile().await;
    auto.manager.reconcile().await;
    assert_eq!(auto.logged("ignoring invalid annotation"), 1);
    fake.put(app("perhaps"));
    auto.manager.reconcile().await;
    assert_eq!(auto.logged("ignoring invalid annotation"), 2);
}

#[tokio::test]
async fn run_ends_with_its_scanners() {
    let root = tempfile::tempdir().unwrap();
    write_file(root.path(), "/data", "f.bin", 5);
    let app = pod("ns", "app", "Running", vec![host_vol("data", "/data")]);
    let auto = Auto::new(&FakeKube::new([app]), root.path());
    let cancel = CancellationToken::new();
    let Auto {
        mut manager,
        metrics,
        ..
    } = auto;
    let stop = async {
        wait_for("the first scan", || metrics.text().contains("} 5\n")).await;
        cancel.cancel();
    };
    let run = async { tokio::join!(manager.run(&cancel), stop) };
    tokio::time::timeout(10 * SECOND, run)
        .await
        .expect("run ends when it is cancelled");
}
