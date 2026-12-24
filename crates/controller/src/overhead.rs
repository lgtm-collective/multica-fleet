//! RuntimeClass pod overhead (`overhead.podFixed`).
//!
//! Kubernetes copies the overhead into `pod.spec.overhead` once, when the pod is created; a later
//! change of the RuntimeClass never reaches an existing pod (restarts of its containers, VM or node
//! keep the pod). The machine controller compares both ([`drift`]) and recreates an idle machine's
//! pod; the account quota reserves the real overhead ([`QuotaOverhead`]).

use std::collections::BTreeMap;

use k8s_openapi::api::node::v1::RuntimeClass;
use k8s_openapi::apimachinery::pkg::api::resource::Quantity;

/// Minimum per-machine quota headroom for the pod overhead: 1 core …
pub const MIN_QUOTA_CPU: f64 = 1.0;
/// … and 2 GiB (the Kata overhead plus what a VM really accounts above its memory limit).
pub const MIN_QUOTA_MEMORY: f64 = 2.0 * 1024.0 * 1024.0 * 1024.0;

pub type Resources = BTreeMap<String, Quantity>;

/// `overhead.podFixed` of a RuntimeClass (missing = empty).
pub fn pod_fixed(rc: &RuntimeClass) -> Resources {
    rc.overhead
        .as_ref()
        .and_then(|o| o.pod_fixed.clone())
        .unwrap_or_default()
}

/// A quantity in base units (cores, bytes); `0` and unparsable values count as 0.
fn value(q: Option<&Quantity>) -> f64 {
    q.and_then(|q| api::config::parse_quantity(&q.0))
        .unwrap_or(0.0)
}

fn parsable(q: Option<&Quantity>) -> bool {
    q.is_none_or(|q| q.0.trim() == "0" || api::config::parse_quantity(&q.0).is_some())
}

/// Both overheads are equal: compared as quantities (`2560Mi` = `2.5Gi`), a missing resource as 0.
/// A value we cannot parse is compared as text.
pub fn same(a: &Resources, b: &Resources) -> bool {
    a.keys().chain(b.keys()).all(|k| {
        let (x, y) = (a.get(k), b.get(k));
        if !parsable(x) || !parsable(y) {
            return x.map(|q| q.0.trim()) == y.map(|q| q.0.trim());
        }
        let (x, y) = (value(x), value(y));
        (x - y).abs() <= 1e-9 * x.abs().max(y.abs())
    })
}

/// `cpu=250m, memory=2560Mi` (`none` when empty).
pub fn format(r: &Resources) -> String {
    if r.is_empty() {
        return "none".into();
    }
    r.iter()
        .map(|(k, v)| format!("{k}={}", v.0))
        .collect::<Vec<_>>()
        .join(", ")
}

/// The pod's overhead differs from its RuntimeClass: `(pod, runtime class)` formatted.
/// `None` when they are equal or the RuntimeClass is unknown (missing or unreadable): never
/// recreate a pod on a guess.
pub fn drift(pod: &Resources, rc: Option<&RuntimeClass>) -> Option<(String, String)> {
    let want = pod_fixed(rc?);
    (!same(pod, &want)).then(|| (format(pod), format(&want)))
}

/// Per-machine pod overhead reserved in the account quota.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct QuotaOverhead {
    /// Cores.
    pub cpu: f64,
    /// Bytes.
    pub memory: f64,
}

impl Default for QuotaOverhead {
    fn default() -> Self {
        Self {
            cpu: MIN_QUOTA_CPU,
            memory: MIN_QUOTA_MEMORY,
        }
    }
}

impl QuotaOverhead {
    /// The largest overhead of the given RuntimeClasses, never less than the minimum (no quota
    /// shrinks); without any readable RuntimeClass the minimum.
    pub fn of<'a>(classes: impl IntoIterator<Item = &'a RuntimeClass>) -> Self {
        classes.into_iter().fold(Self::default(), |acc, rc| {
            let r = pod_fixed(rc);
            Self {
                cpu: acc.cpu.max(value(r.get("cpu"))),
                memory: acc.memory.max(value(r.get("memory"))),
            }
        })
    }
}

/// The RuntimeClass `name`; `None` when it is missing or cannot be read (logged).
pub async fn runtime_class(client: &kube::Client, name: &str) -> Option<RuntimeClass> {
    match kube::Api::<RuntimeClass>::all(client.clone())
        .get_opt(name)
        .await
    {
        Ok(Some(rc)) => Some(rc),
        Ok(None) => {
            tracing::warn!(runtime_class = %name, "RuntimeClass not found");
            None
        }
        Err(e) => {
            tracing::warn!(runtime_class = %name, error = %e, "RuntimeClass cannot be read");
            None
        }
    }
}

/// RuntimeClasses machines can use: the installation default, the Kata classes and every class a
/// `MachineProfile` in the system namespace names.
pub async fn machine_runtime_classes(ctx: &crate::Ctx) -> Vec<RuntimeClass> {
    let cfg = &ctx.config;
    let mut names: std::collections::BTreeSet<String> = cfg
        .machine_kata_runtime_classes
        .iter()
        .cloned()
        .chain([cfg.machine_runtime_class.clone()])
        .collect();
    match kube::Api::<api::MachineProfile>::namespaced(ctx.client.clone(), &cfg.system_namespace)
        .list(&Default::default())
        .await
    {
        Ok(l) => names.extend(
            l.items
                .iter()
                .map(|p| api::profile::runtime_class(&p.spec, cfg)),
        ),
        Err(e) => tracing::warn!(error = %e, "MachineProfiles cannot be listed"),
    }
    let mut classes = vec![];
    for n in names.iter().filter(|n| !n.is_empty()) {
        classes.extend(runtime_class(&ctx.client, n).await);
    }
    classes
}

#[cfg(test)]
mod tests {
    use super::*;
    use k8s_openapi::api::node::v1::Overhead;

    fn res(pairs: &[(&str, &str)]) -> Resources {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), Quantity(v.to_string())))
            .collect()
    }

    fn rc(pairs: &[(&str, &str)]) -> RuntimeClass {
        RuntimeClass {
            handler: "kata-qemu".into(),
            overhead: (!pairs.is_empty()).then(|| Overhead {
                pod_fixed: Some(res(pairs)),
            }),
            ..Default::default()
        }
    }

    #[test]
    fn same_overhead_in_other_notation() {
        assert!(same(
            &res(&[("memory", "2560Mi"), ("cpu", "1")]),
            &res(&[("memory", "2.5Gi"), ("cpu", "1000m")])
        ));
        assert!(same(&res(&[]), &res(&[])));
        // a missing resource counts as 0
        assert!(same(&res(&[("cpu", "0")]), &res(&[])));
        assert!(!same(
            &res(&[("memory", "1280Mi")]),
            &res(&[("memory", "2560Mi")])
        ));
        assert!(!same(&res(&[]), &res(&[("memory", "2560Mi")])));
        // unparsable values: compared as text
        assert!(same(&res(&[("memory", "1e3")]), &res(&[("memory", "1e3")])));
        assert!(!same(&res(&[("memory", "1e3")]), &res(&[("memory", "1k")])));
    }

    #[test]
    fn drift_needs_a_known_runtime_class() {
        let pod = res(&[("memory", "1280Mi"), ("cpu", "1")]);
        assert_eq!(drift(&pod, None), None);
        let new = rc(&[("memory", "2560Mi"), ("cpu", "1")]);
        assert_eq!(
            drift(&pod, Some(&new)),
            Some(("cpu=1, memory=1280Mi".into(), "cpu=1, memory=2560Mi".into()))
        );
        let same_value = rc(&[("memory", "1.25Gi"), ("cpu", "1000m")]);
        assert_eq!(drift(&pod, Some(&same_value)), None);
        // a RuntimeClass without overhead wants none
        assert_eq!(
            drift(&pod, Some(&rc(&[]))),
            Some(("cpu=1, memory=1280Mi".into(), "none".into()))
        );
        assert_eq!(drift(&res(&[]), Some(&rc(&[]))), None);
    }

    #[test]
    fn quota_overhead_is_the_largest_but_never_below_the_minimum() {
        let gi = 1024.0 * 1024.0 * 1024.0;
        assert_eq!(QuotaOverhead::of([]), QuotaOverhead::default());
        let small = rc(&[("memory", "1280Mi"), ("cpu", "250m")]);
        assert_eq!(QuotaOverhead::of([&small]), QuotaOverhead::default());
        let big = rc(&[("memory", "2560Mi"), ("cpu", "250m")]);
        let cpu = rc(&[("cpu", "1500m")]);
        assert_eq!(
            QuotaOverhead::of([&small, &big, &cpu]),
            QuotaOverhead {
                cpu: 1.5,
                memory: 2.5 * gi
            }
        );
    }
}
