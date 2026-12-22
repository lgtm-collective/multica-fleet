//! Machine image prefetch (Admin page, HOME-25/28): pulls machine images onto every node ahead of
//! time, so the next machine start or update does not wait for a multi-GB pull.
//!
//! One DaemonSet per image, `machine-image-prefetch-<hash>` in the system namespace
//! (`FLEET_SYSTEM_NAMESPACE`): a single container
//! (`imagePullPolicy: Always`, `sleep infinity`) keeps the pod, and with it the image, on every node,
//! so the kubelet's image GC keeps it. A new click changes a pod-template annotation: the pods are
//! replaced and pull the current digest of moving tags (e.g. `:main`) again. Prefetching one image
//! or all of them is the same call with a different image list; an all-image refresh also removes
//! prefetches of images no longer in use, and "Remove" deletes the DaemonSets.
//!
//! Kata: the image is pulled by the node's containerd, which Kata's runtime classes share (unless a
//! confidential guest-pull setup is used, where nothing can be prefetched on the host).

use std::collections::BTreeMap;

use k8s_openapi::api::apps::v1::{
    DaemonSet, DaemonSetSpec, DaemonSetUpdateStrategy, RollingUpdateDaemonSet,
};
use k8s_openapi::api::core::v1::{
    Capabilities, Container, PodSecurityContext, PodSpec, PodTemplateSpec, ResourceRequirements,
    SecurityContext, Toleration,
};
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;
use k8s_openapi::apimachinery::pkg::apis::meta::v1::LabelSelector;
use k8s_openapi::apimachinery::pkg::util::intstr::IntOrString;
use kube::Api;
use kube::api::{DeleteParams, ListParams, ObjectMeta, Patch, PatchParams};

pub const NAME: &str = "machine-image-prefetch";
const STAMP: &str = "fleet.multica-community.github.io/prefetch-at";

/// DaemonSet name for one image (stable, DNS-safe: FNV-1a hash of the reference).
pub fn name_for(image: &str) -> String {
    let mut h: u64 = 0xcbf29ce484222325;
    for b in image.bytes() {
        h ^= b as u64;
        h = h.wrapping_mul(0x100000001b3);
    }
    format!("{NAME}-{:08x}", h as u32)
}

/// The DaemonSet for one image in `system_namespace`; `stamp` forces new pods.
pub fn daemonset(image: &str, stamp: &str, system_namespace: &str) -> DaemonSet {
    let name = name_for(image);
    let labels = BTreeMap::from([
        ("app.kubernetes.io/name".to_string(), NAME.to_string()),
        (
            "app.kubernetes.io/managed-by".to_string(),
            crate::account::MANAGER.to_string(),
        ),
        (
            "fleet.multica-community.github.io/prefetch".to_string(),
            name.clone(),
        ),
    ]);
    let tiny = ResourceRequirements {
        requests: Some(BTreeMap::from([
            ("cpu".into(), Quantity("1m".into())),
            ("memory".into(), Quantity("8Mi".into())),
        ])),
        limits: Some(BTreeMap::from([("memory".into(), Quantity("64Mi".into()))])),
        ..Default::default()
    };
    let locked = SecurityContext {
        allow_privilege_escalation: Some(false),
        read_only_root_filesystem: Some(true),
        capabilities: Some(Capabilities {
            drop: Some(vec!["ALL".into()]),
            ..Default::default()
        }),
        ..Default::default()
    };
    let hold = Container {
        name: "hold".into(),
        image: Some(image.to_string()),
        image_pull_policy: Some("Always".into()),
        command: Some(vec!["sleep".into(), "infinity".into()]),
        resources: Some(tiny),
        security_context: Some(locked),
        ..Default::default()
    };
    DaemonSet {
        metadata: ObjectMeta {
            name: Some(name),
            namespace: Some(system_namespace.into()),
            labels: Some(labels.clone()),
            ..Default::default()
        },
        spec: Some(DaemonSetSpec {
            selector: LabelSelector {
                match_labels: Some(labels.clone()),
                ..Default::default()
            },
            update_strategy: Some(DaemonSetUpdateStrategy {
                type_: Some("RollingUpdate".into()),
                rolling_update: Some(RollingUpdateDaemonSet {
                    max_unavailable: Some(IntOrString::String("100%".into())),
                    ..Default::default()
                }),
            }),
            template: PodTemplateSpec {
                metadata: Some(ObjectMeta {
                    labels: Some(labels),
                    annotations: Some(BTreeMap::from([(STAMP.into(), stamp.into())])),
                    ..Default::default()
                }),
                spec: Some(PodSpec {
                    containers: vec![hold],
                    automount_service_account_token: Some(false),
                    enable_service_links: Some(false),
                    termination_grace_period_seconds: Some(1),
                    priority_class_name: None,
                    security_context: Some(PodSecurityContext {
                        run_as_non_root: Some(true),
                        run_as_user: Some(65534),
                        run_as_group: Some(65534),
                        ..Default::default()
                    }),
                    node_selector: Some(BTreeMap::from([(
                        "kubernetes.io/os".into(),
                        "linux".into(),
                    )])),
                    // every node a machine may land on, tainted or not
                    tolerations: Some(vec![Toleration {
                        operator: Some("Exists".into()),
                        ..Default::default()
                    }]),
                    ..Default::default()
                }),
            },
            ..Default::default()
        }),
        ..Default::default()
    }
}

/// Prefetch state of one image.
pub struct ImageStatus {
    pub image: String,
    /// `None`: not running. Otherwise (nodes wanted, nodes with the current pull ready).
    pub nodes: Option<(i32, i32)>,
    pub started: String,
}

impl ImageStatus {
    pub fn done(&self) -> bool {
        matches!(self.nodes, Some((want, ready)) if want > 0 && ready >= want)
    }
}

/// What the Admin page shows about the prefetch.
pub struct Status {
    pub images: Vec<ImageStatus>,
}

impl Status {
    pub fn any_running(&self) -> bool {
        self.images.iter().any(|i| i.nodes.is_some())
    }
}

fn api(kube: &kube::Client, system_namespace: &str) -> Api<DaemonSet> {
    Api::namespaced(kube.clone(), system_namespace)
}

/// Current state per image (a missing DaemonSet or an API error = not running).
pub async fn status(kube: &kube::Client, system_namespace: &str, images: Vec<String>) -> Status {
    let list = match api(kube, system_namespace)
        .list(&ListParams::default().labels(&format!("app.kubernetes.io/name={NAME}")))
        .await
    {
        Ok(l) => l.items,
        Err(e) => {
            tracing::warn!(error = %e, "prefetch: listing DaemonSets failed");
            vec![]
        }
    };
    let images = images
        .into_iter()
        .map(|image| {
            let want = name_for(&image);
            let ds = list
                .iter()
                .find(|d| d.metadata.name.as_deref() == Some(&want));
            // pods of an older template do not count: they hold the previous pull
            let nodes = ds.map(|d| {
                d.status
                    .as_ref()
                    .map(|s| {
                        (
                            s.desired_number_scheduled,
                            s.updated_number_scheduled.unwrap_or(0).min(s.number_ready),
                        )
                    })
                    .unwrap_or((0, 0))
            });
            let started = ds
                .and_then(|d| d.spec.as_ref())
                .and_then(|s| s.template.metadata.as_ref())
                .and_then(|m| m.annotations.as_ref())
                .and_then(|a| a.get(STAMP).cloned())
                .unwrap_or_default();
            ImageStatus {
                image,
                nodes,
                started,
            }
        })
        .collect();
    Status { images }
}

/// (Re)starts the prefetch of these images. `prune_stale` deletes per-image DaemonSets that are
/// no longer in `images` (an all-image refresh); a single-image start keeps the others.
pub async fn start(
    kube: &kube::Client,
    system_namespace: &str,
    images: &[String],
    stamp: &str,
    prune_stale: bool,
) -> Result<(), kube::Error> {
    let wanted: std::collections::BTreeSet<String> = images.iter().map(|i| name_for(i)).collect();
    for image in images {
        api(kube, system_namespace)
            .patch(
                &name_for(image),
                &PatchParams::apply(crate::account::MANAGER).force(),
                &Patch::Apply(&daemonset(image, stamp, system_namespace)),
            )
            .await?;
    }
    if prune_stale {
        let list = api(kube, system_namespace)
            .list(&ListParams::default().labels(&format!("app.kubernetes.io/name={NAME}")))
            .await?;
        for d in list.items {
            if let Some(n) = d.metadata.name
                && !wanted.contains(&n)
            {
                delete(kube, system_namespace, &n).await?;
            }
        }
    }
    Ok(())
}

async fn delete(
    kube: &kube::Client,
    system_namespace: &str,
    name: &str,
) -> Result<(), kube::Error> {
    match api(kube, system_namespace)
        .delete(name, &DeleteParams::background())
        .await
    {
        Ok(_) => Ok(()),
        Err(kube::Error::Api(e)) if e.code == 404 => Ok(()),
        Err(e) => Err(e),
    }
}

/// Removes the prefetch of one image, or of all images no longer in use.
pub async fn stop(
    kube: &kube::Client,
    system_namespace: &str,
    image: Option<&str>,
) -> Result<(), kube::Error> {
    if let Some(image) = image {
        return delete(kube, system_namespace, &name_for(image)).await;
    }
    let list = api(kube, system_namespace)
        .list(&ListParams::default().labels(&format!("app.kubernetes.io/name={NAME}")))
        .await?;
    for d in list.items {
        if let Some(n) = d.metadata.name {
            delete(kube, system_namespace, &n).await?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn one_daemonset_per_image_that_holds_it() {
        let ds = daemonset("b:main", "t1", "agents-system");
        let pod = ds.spec.as_ref().unwrap().template.spec.as_ref().unwrap();
        assert!(pod.init_containers.is_none());
        assert_eq!(pod.containers.len(), 1);
        assert_eq!(pod.containers[0].image.as_deref(), Some("b:main"));
        assert_eq!(
            pod.containers[0].image_pull_policy.as_deref(),
            Some("Always")
        );
        assert_eq!(
            pod.tolerations.as_ref().unwrap()[0].operator.as_deref(),
            Some("Exists")
        );
        assert_eq!(pod.automount_service_account_token, Some(false));
        let ann = ds
            .spec
            .as_ref()
            .unwrap()
            .template
            .metadata
            .as_ref()
            .unwrap()
            .annotations
            .as_ref()
            .unwrap();
        assert_eq!(ann[STAMP], "t1");
        assert_eq!(ds.metadata.namespace.as_deref(), Some("agents-system"));
        assert_eq!(ds.metadata.name, Some(name_for("b:main")));
        assert_ne!(name_for("b:main"), name_for("a:1"));
        assert_eq!(name_for("b:main"), name_for("b:main"));
    }
}
