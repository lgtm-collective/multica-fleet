//! Read-only views of admin-defined `PiSharedProvider` resources (system namespace). The portal never
//! writes them and never exposes their keys: users see the providers their OIDC groups allow, with
//! the model catalog, so they can pick a shared provider on the Agents page without a personal
//! subscription.

use api::PiSharedProvider;
use api::pi_shared_provider;
use kube::api::ListParams;
use kube::{Api, ResourceExt};

use crate::AppState;

/// One configured model of a shared provider.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct SharedModel {
    pub id: String,
    pub name: String,
}

/// A shared provider as the pages show it (never its API key or Secret reference).
#[derive(Clone, Debug, PartialEq)]
pub struct SharedProviderView {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub groups: Vec<String>,
    pub models: Vec<SharedModel>,
    /// The viewer's groups allow it and the resource is valid.
    pub available: bool,
    pub valid: Result<(), String>,
}

pub fn view(p: &PiSharedProvider, groups: &[String]) -> SharedProviderView {
    let name = p.name_any();
    let valid = pi_shared_provider::validate(&p.spec);
    let available = pi_shared_provider::allowed(&p.spec, groups) && valid.is_ok();
    let display_name = if p.spec.display_name.trim().is_empty() {
        name.clone()
    } else {
        p.spec.display_name.trim().to_string()
    };
    SharedProviderView {
        display_name,
        description: p.spec.description.clone(),
        groups: p.spec.groups.clone(),
        models: p
            .spec
            .models
            .iter()
            .map(|m| SharedModel {
                id: m.id.trim().to_string(),
                name: if m.name.trim().is_empty() {
                    m.id.trim().to_string()
                } else {
                    m.name.trim().to_string()
                },
            })
            .collect(),
        available,
        valid,
        name,
    }
}

/// Providers to show: users only the valid ones their groups allow; admins all with their status.
pub fn system_views(
    all: &[PiSharedProvider],
    groups: &[String],
    admin: bool,
) -> Vec<SharedProviderView> {
    let mut views: Vec<_> = all
        .iter()
        .map(|p| view(p, groups))
        .filter(|v| admin || v.available)
        .collect();
    views.sort_by(|a, b| a.name.cmp(&b.name));
    views
}

/// All `PiSharedProvider` resources in the system namespace (sorted).
pub async fn all(st: &AppState) -> Result<Vec<PiSharedProvider>, crate::AppError> {
    let mut items =
        Api::<PiSharedProvider>::namespaced(st.0.kube.clone(), &st.0.config.system_namespace)
            .list(&ListParams::default())
            .await
            .map_err(crate::AppError::kube)?
            .items;
    items.sort_by_key(|p| p.name_any());
    Ok(items)
}

/// Find an allowed, valid provider by resource name.
pub fn find_allowed<'a>(
    all: &'a [PiSharedProvider],
    name: &str,
    groups: &[String],
) -> Option<&'a PiSharedProvider> {
    all.iter().find(|p| {
        p.name_any() == name
            && pi_shared_provider::allowed(&p.spec, groups)
            && pi_shared_provider::validate(&p.spec).is_ok()
    })
}
