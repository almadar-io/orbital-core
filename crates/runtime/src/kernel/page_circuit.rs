use super::*;
use crate::effects::response::MountSeed;
use orbital_core_base::effect_row::EffectSite;
use crate::trait_owners::TraitOwners;
use serde::{Deserialize, Serialize};
use orbital_core_base::schema::types::PageAccess;
use std::collections::{BTreeMap, BTreeSet};

/// The circuit a client mounts for one page: which page the kernel resolved, what mounts, and the owning
/// orbital and linked entity of each trait the page binds (EXEC-ENDPOINT-3).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCircuit {
    pub route: Option<String>,
    pub page: Option<String>,
    /// The resolved page's declared nav `@label`; absent when it declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    pub not_found: bool,
    pub mounts: Vec<MountSeed>,
    pub embedded: Vec<String>,
    pub embedded_by: Vec<String>,
    pub orbital_by_trait: BTreeMap<String, String>,
    pub linked_entity_by_trait: BTreeMap<String, String>,
    /// The traits the page binds: its own, then the ones it embeds.
    pub traits: Vec<String>,
    /// The entities the page needs: each bound trait's linked entity and every entity reached through declared
    /// relation fields of those, transitively, sorted (EXEC-SEED-7).
    pub entities: Vec<String>,
    /// The declared route pages whose pattern matches a strict prefix of the route, shallowest first (the nav-stack cold-load seed).
    pub ancestors: Vec<PageAncestor>,
    /// Whether this session's viewer may open the page (EXEC-ENDPOINT-3): a denied page mounts nothing.
    pub access: PageAccessVerdict,
}

/// The kernel's answer to whether the asking session may open a page.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields, tag = "verdict", rename_all = "camelCase", rename_all_fields = "camelCase"))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "verdict", rename_all = "camelCase", rename_all_fields = "camelCase")]
pub enum PageAccessVerdict {
    Admitted {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        viewer: Option<String>,
    },
    Denied {
        #[serde(default, skip_serializing_if = "Option::is_none")]
        sign_in: Option<String>,
        return_to: String,
    },
    /// A browser kernel that holds no signed-in identity yet: only the server can answer (EXEC-IDENTITY-4).
    Pending,
}

/// One ancestor of a route: the concrete prefix and the page declared for it.
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageAncestor {
    pub path: String,
    pub page: String,
    /// The ancestor page's declared nav `@label`; absent when it declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
}

struct RoutePage {
    name: String,
    path: String,
    traits: Vec<String>,
    label: Option<String>,
    is_initial: bool,
    is_not_found: bool,
    access: Option<PageAccess>,
}

impl RuntimeKernel {
    /// The path of every route page the registered programs declare.
    pub(super) fn route_patterns(&self) -> Vec<String> {
        self.route_pages().into_iter().map(|p| p.path).collect()
    }

    fn route_pages(&self) -> Vec<RoutePage> {
        let mut pages = Vec::new();
        self.each_inline_page(|page| {
            if page.is_route() {
                pages.push(RoutePage {
                    name: page.name.clone(),
                    path: page.path.clone(),
                    traits: page
                        .traits
                        .iter()
                        .flatten()
                        .filter_map(|t| t.trait_name())
                        .map(str::to_string)
                        .collect(),
                    label: page.label.clone(),
                    is_initial: page.is_initial == Some(true),
                    is_not_found: page.is_not_found == Some(true),
                    access: page.access,
                });
            }
        });
        pages
    }

    /// Every trait reachable from `roots` through `@trait.X` (EXEC-EVAL-9), transitively, in first-met order;
    /// a root appears only when some trait in the walk references it.
    pub(super) fn trait_refs_from(&self, roots: &[String]) -> Vec<String> {
        let refs = self.registry.embedded_trait_refs.read();
        let mut walked: Vec<String> = roots.to_vec();
        let mut seen: std::collections::HashSet<String> = walked.iter().cloned().collect();
        let mut referenced: Vec<String> = Vec::new();
        let mut named: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut at = 0;
        while at < walked.len() {
            if let Some(children) = refs.get(walked[at].as_str()).map(Arc::clone) {
                for child in children.iter() {
                    if named.insert(child.clone()) {
                        referenced.push(child.clone());
                    }
                    if seen.insert(child.clone()) {
                        walked.push(child.clone());
                    }
                }
            }
            at += 1;
        }
        referenced
    }

    /// The route pattern `route` resolves to: the most specific one among the registered route pages (EXEC-ENDPOINT-3). Every
    /// route lookup (the page circuit, what mounts, the route's params, which lazy orbital loads) reads it.
    pub(super) fn resolved_route_pattern(&self, route: &str) -> Option<String> {
        orbital_core_base::route::best_path_match(route, self.route_patterns().iter().map(String::as_str)).map(str::to_string)
    }

    /// The INIT payload a page mount of `route` carries: the route params of the page it resolves to (EXEC-ENDPOINT-3),
    /// as a client's `page_mount_payload`; `null` when the page has none or no page matches. A mount that names no
    /// route opens the page on its own path: the path gives no values, its parameter names are never values.
    pub fn route_mount_payload(&self, route: &str) -> Value {
        self.resolved_route_pattern(route)
            .filter(|pattern| pattern != route)
            .and_then(|pattern| orbital_core_base::route::route_params(&pattern, route))
            .filter(|params| !params.is_empty())
            .map_or(Value::Null, Value::object)
    }

    pub fn page_circuit(
        &self,
        page: Option<&str>,
        route: Option<&str>,
    ) -> Result<PageCircuit, String> {
        self.turn_here().page_circuit(page, route)
    }

    fn page_access(&self, page: &RoutePage, route: Option<&str>) -> PageAccessVerdict {
        self.turn_here().page_access(page, route)
    }

    fn route_ancestors(&self, route: Option<&str>, pages: &[RoutePage]) -> Vec<PageAncestor> {
        let Some(route) = route else { return Vec::new() };
        let patterns: Vec<&str> = pages.iter().map(|p| p.path.as_str()).collect();
        orbital_core_base::route::ancestor_matches(route, &patterns)
            .into_iter()
            .filter_map(|(path, pattern)| {
                pages.iter().find(|p| p.path == pattern).map(|p| PageAncestor { path, page: p.name.clone(), label: p.label.clone() })
            })
            .collect()
    }

    /// The declared entities `trait_name`'s transitions fetch by name, compound effects included.
    fn fetched_entities_of(&self, trait_name: &str, defs: &crate::kernel::relations::EntityDefinitions) -> Vec<String> {
        let traits = self.registry.trait_definitions.read();
        let Some(definition) = traits.get(trait_name) else { return Vec::new() };
        let mut uses = Vec::new();
        for effect in definition.state_machine.transitions.iter().flat_map(|t| t.effects.iter().flatten()) {
            effect.collect_effect_uses(EffectSite::Transition, &mut uses);
        }
        uses.into_iter()
            .filter(|used| used.kind == "fetch" && used.resolved)
            .filter_map(|used| used.resource)
            .filter(|entity| defs.contains_key(entity))
            .collect()
    }

    /// The entities `traits` need: each one's linked entity, each entity they fetch by name, and every entity reached
    /// through the declared relation fields of those, transitively (a cycle ends where it closes), sorted.
    pub(super) fn entities_of(&self, traits: &[String]) -> Vec<String> {
        let defs = self.registry.entity_definitions.read();
        let mut pending: Vec<String> = traits.iter().filter_map(|t| self.linked_entity_of(t)).collect();
        pending.extend(traits.iter().flat_map(|t| self.fetched_entities_of(t, &defs)));
        let mut reached: BTreeSet<String> = BTreeSet::new();
        while let Some(entity) = pending.pop() {
            if !reached.insert(entity.clone()) {
                continue;
            }
            pending.extend(crate::relations::relation_target_entities(&defs, &entity));
        }
        reached.into_iter().collect()
    }
}

impl crate::kernel::Turn<'_> {
    /// Which page a client shows and what mounts for it: the named page, else the most specific page a route matches,
    /// else the `[initial]` page, else the first route page in declaration order; an unmatched route resolves to the `[notFound]` page.
    pub fn page_circuit(
        &self,
        page: Option<&str>,
        route: Option<&str>,
    ) -> Result<PageCircuit, String> {
        let pages = self.route_pages();
        let mut not_found = false;
        let resolved = match (page, route) {
            (Some(name), _) => Some(
                pages
                    .iter()
                    .find(|p| p.name == name)
                    .ok_or_else(|| format!("unknown page: {name}"))?,
            ),
            (None, Some(route)) => orbital_core_base::route::best_path_match(route, pages.iter().map(|p| p.path.as_str()))
                .and_then(|best| pages.iter().find(|p| p.path == best))
                .or_else(|| {
                    not_found = true;
                    pages.iter().find(|p| p.is_not_found)
                }),
            (None, None) => pages
                .iter()
                .find(|p| p.is_initial)
                .or_else(|| pages.first()),
        };
        let Some(resolved) = resolved else {
            return Ok(PageCircuit {
                route: route.map(str::to_string),
                page: None,
                label: None,
                not_found,
                mounts: Vec::new(),
                embedded: Vec::new(),
                embedded_by: Vec::new(),
                orbital_by_trait: BTreeMap::new(),
                linked_entity_by_trait: BTreeMap::new(),
                traits: Vec::new(),
                entities: Vec::new(),
                ancestors: self.route_ancestors(route, &pages),
                access: PageAccessVerdict::Admitted { viewer: None },
            });
        };
        let owners = TraitOwners::from_kernel(self.kernel());
        let embedded_by = self.trait_refs_from(&resolved.traits);
        let embedded: Vec<String> = embedded_by
            .iter()
            .filter(|t| !resolved.traits.contains(t))
            .cloned()
            .collect();
        let bound: Vec<&String> = resolved.traits.iter().chain(&embedded).collect();
        let orbital_by_trait = bound
            .iter()
            .map(|t| {
                owners
                    .owning_orbital(t)
                    .map(|o| ((*t).clone(), o.to_string()))
            })
            .collect::<Result<BTreeMap<_, _>, String>>()?;
        let linked_entity_by_trait = bound
            .iter()
            .filter_map(|t| self.linked_entity_of(t).map(|e| ((*t).clone(), e)))
            .collect();
        let traits: Vec<String> = bound.iter().map(|t| (*t).clone()).collect();
        let entities = self.entities_of(&traits);
        let access = self.page_access(resolved, route);
        let mounts = if matches!(access, PageAccessVerdict::Denied { .. }) { Vec::new() } else { self.mounts_of_pattern(&resolved.path) };
        Ok(PageCircuit {
            route: Some(route.map_or_else(|| resolved.path.clone(), str::to_string)),
            page: Some(resolved.name.clone()),
            label: resolved.label.clone(),
            not_found,
            mounts,
            embedded,
            embedded_by,
            orbital_by_trait,
            linked_entity_by_trait,
            traits,
            entities,
            ancestors: self.route_ancestors(route, &pages),
            access,
        })
    }

    fn page_access(&self, page: &RoutePage, route: Option<&str>) -> PageAccessVerdict {
        let viewer = self.session_identity().map(|subject| subject.to_string());
        if page.access != Some(PageAccess::Authenticated) || viewer.is_some() {
            return PageAccessVerdict::Admitted { viewer };
        }
        if self.effect_executor.environment().is_client() {
            return PageAccessVerdict::Pending;
        }
        let sign_in = self.registry.schemas.read().values().find_map(|schema| schema.site.as_ref()?.sign_in.clone());
        PageAccessVerdict::Denied { sign_in, return_to: route.map_or_else(|| page.path.clone(), str::to_string) }
    }
}
