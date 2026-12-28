use super::*;
use crate::effects::response::MountSeed;
use orbital_core_base::effect_row::EffectSite;
use crate::trait_owners::TraitOwners;
use serde::{Deserialize, Serialize};
use orbital_core_base::schema::types::PageAccess;
use std::borrow::Cow;
use std::collections::{BTreeMap, BTreeSet};

/// The circuit a client mounts for one page: which page the kernel resolved, what mounts, and the owning
/// orbital and linked entity of each trait the page binds (EXEC-ENDPOINT-3).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PageCircuit {
    pub route: Option<String>,
    pub page: Option<String>,
    /// The resolved page's declared path, whose `:params` the route fills; absent when no page resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub pattern: Option<String>,
    /// The resolved page's declared nav `@label`; absent when it declares none.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The orbital that declares the resolved page; absent when no page resolved.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub orbital: Option<String>,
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
    /// A client kernel that holds no signed-in identity yet while its host has not said whether it holds a credential
    /// (EXEC-IDENTITY-4): nothing mounts until it does.
    Pending,
}

/// Whether a client's host holds a credential the server can bind a viewer from: data the host passes through, never
/// a viewer (EXEC-IDENTITY-4).
#[cfg_attr(all(test, feature = "ts-export"), derive(ts_rs::TS), ts(rename_all = "camelCase"))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub enum HostCredential {
    /// The host is still restoring a stored sign-in.
    Restoring,
    Held,
    /// The host holds none: the viewer is anonymous.
    Absent,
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

pub(super) struct RoutePage {
    orbital: String,
    name: String,
    path: String,
    traits: Vec<String>,
    /// The traits the listed ones embed through `@trait.X`, transitively: with `traits`, everything the page binds.
    embeds: Vec<String>,
    label: Option<String>,
    is_initial: bool,
    is_not_found: bool,
    access: Option<PageAccess>,
}

impl RoutePage {
    /// Whether the page binds `trait_name`, listed or embedded.
    fn binds(&self, trait_name: &str) -> bool {
        self.traits.iter().chain(&self.embeds).any(|bound| bound == trait_name)
    }
}

/// The route pages of the program: the registered ones, then those of the lazy orbitals not loaded yet (pending). It
/// reads as the registered ones alone, so a pending page is never opened, listed, navigated to or mounted; only the
/// gate reads `all`.
#[derive(Clone)]
pub(super) struct RoutePages {
    all: Arc<[RoutePage]>,
    registered: usize,
}

impl std::ops::Deref for RoutePages {
    type Target = [RoutePage];

    fn deref(&self) -> &[RoutePage] {
        &self.all[..self.registered]
    }
}

/// The route page whose line decided a request at the door.
pub(crate) struct DecidingPage {
    pages: Arc<[RoutePage]>,
    at: usize,
}

impl DecidingPage {
    pub(crate) fn name(&self) -> &str {
        &self.pages[self.at].name
    }

    /// Whether the page states an `access:` line; a page that states none decided by its placement alone.
    pub(crate) fn states_access(&self) -> bool {
        self.pages[self.at].access.is_some()
    }
}

/// What the route pages binding a trait say to one viewer.
pub(crate) enum PageGate {
    Unbound,
    Admitted(DecidingPage),
    Barred(DecidingPage),
}

impl RuntimeKernel {
    /// The path of every route page the registered programs declare.
    pub(super) fn route_patterns(&self) -> Vec<String> {
        self.route_pages().iter().map(|p| p.path.clone()).collect()
    }

    /// The traits the registered route pages at `pattern` bind, listed or embedded.
    pub(super) fn route_binds(&self, pattern: &str) -> Vec<String> {
        self.route_pages().iter().filter(|page| page.path == pattern).flat_map(|page| page.traits.iter().chain(&page.embeds).cloned()).collect()
    }

    /// The orbital and name of the page a mount that names no page and no route opens: the `[initial]` route page, else the first.
    pub(super) fn initial_route_page(&self) -> Option<(String, String)> {
        let pages = self.route_pages();
        orbital_core_base::ir::types::initial_of(&pages, |p| p.is_initial).map(|p| (p.orbital.clone(), p.name.clone()))
    }

    /// The programs' route pages, built once per published program (a lazy orbital's load publishes a new one).
    fn route_pages(&self) -> RoutePages {
        Self::route_pages_of(&self.program())
    }

    fn route_pages_of(program: &super::program_snapshot::ProgramSnapshot) -> RoutePages {
        let built = program.route_pages.get_or_init(|| {
            let mut pages = Vec::new();
            program.each_inline_page_of(|orbital, page| {
                if page.is_route() {
                    let traits: Vec<String> = page.listed_traits().map(str::to_string).collect();
                    pages.push(RoutePage {
                        orbital: orbital.to_string(),
                        name: page.name.clone(),
                        path: page.path.clone(),
                        embeds: program.trait_refs_from(&traits),
                        traits,
                        label: page.label.clone(),
                        is_initial: page.is_initial == Some(true),
                        is_not_found: page.is_not_found == Some(true),
                        access: page.access,
                    });
                }
            });
            let registered = pages.len();
            pages.extend(super::lazy::pending_route_pages(program).map(|(orbital, page)| RoutePage {
                orbital: orbital.to_string(),
                name: page.name.clone(),
                path: page.path.clone(),
                embeds: program.trait_refs_from(&page.places),
                traits: page.places.clone(),
                label: None,
                is_initial: false,
                is_not_found: false,
                access: page.access,
            }));
            RoutePages { all: pages.into(), registered }
        });
        built.clone()
    }

    /// Each route page's name and the traits it places: those it lists and those they embed through `@trait.X`.
    #[cfg(test)]
    pub(super) fn placed_by_route_page(&self) -> Vec<(String, Vec<String>)> {
        Self::placed_by_route_page_of(&self.program())
    }

    pub(super) fn placed_by_route_page_of(program: &super::program_snapshot::ProgramSnapshot) -> Vec<(String, Vec<String>)> {
        Self::route_pages_of(program)
            .iter()
            .map(|page| {
                let mut placed = page.traits.clone();
                placed.extend(page.embeds.iter().cloned());
                (page.name.clone(), placed)
            })
            .collect()
    }

    /// Every trait reachable from `roots` through `@trait.X` (EXEC-EVAL-9), transitively, in first-met order;
    /// a root appears only when some trait in the walk references it.
    pub(super) fn trait_refs_from(&self, roots: &[String]) -> Vec<String> {
        self.program().trait_refs_from(roots)
    }

    /// The route page `route` opens (EXEC-ENDPOINT-3): the most specific match, else for an undeclared "/" the opening page.
    fn route_page<'p>(&self, pages: &'p [RoutePage], route: &str) -> Option<&'p RoutePage> {
        orbital_core_base::route::best_path_match(route, pages.iter().map(|p| p.path.as_str()))
            .and_then(|best| pages.iter().find(|p| p.path == best))
            .or_else(|| self.root_opening_page(pages, route))
    }

    /// The page `route` opens (EXEC-ENDPOINT-3), and whether it is the declared `[notFound]` page standing in for an
    /// address no page, loaded or pending, matches. The one rule of what an address opens.
    fn page_opened_by<'p>(&self, pages: &'p [RoutePage], route: &str) -> (Option<&'p RoutePage>, bool) {
        match self.route_page(pages, route) {
            Some(page) => (Some(page), false),
            None if self.pending_route_matches(route) => (None, true),
            None => (pages.iter().find(|p| p.is_not_found), true),
        }
    }

    /// The `[initial]` page, else the first, when `route` is "/" and no page, loaded or pending, declares it.
    fn root_opening_page<'p>(&self, pages: &'p [RoutePage], route: &str) -> Option<&'p RoutePage> {
        use orbital_core_base::route::path_matches_pattern;
        let undeclared = path_matches_pattern(route, "/")
            && !pages.iter().any(|p| path_matches_pattern(route, &p.path))
            && !self.pending_route_matches(route);
        if !undeclared {
            return None;
        }
        orbital_core_base::ir::types::initial_of(pages, |p| p.is_initial)
    }

    /// The address `route` opens: the opening page's path (declared query names dropped, the route's own query and
    /// fragment kept) when "/" was answered by it and that path has no `:param`; else `route` unchanged.
    pub(crate) fn route_address<'r>(&self, route: &'r str) -> Cow<'r, str> {
        let pages = self.route_pages();
        let Some(opening) = self.root_opening_page(&pages, route) else { return Cow::Borrowed(route) };
        let path = opening.path.split(['?', '#']).next().unwrap_or("");
        if path.split('/').any(|segment| segment.starts_with(':')) {
            return Cow::Borrowed(route);
        }
        let suffix = route.find(['?', '#']).map_or("", |at| &route[at..]);
        Cow::Owned([path, suffix].concat())
    }

    /// The route pattern `route` resolves to. Every route lookup by pattern (what mounts, the route's params) reads it.
    pub(super) fn resolved_route_pattern(&self, route: &str) -> Option<String> {
        self.page_opened_by(&self.route_pages(), route).0.map(|page| page.path.clone())
    }

    /// The INIT payload a page mount of `route` carries: the route params of the page it resolves to (EXEC-ENDPOINT-3),
    /// as a client's `page_mount_payload`; `null` when the page has none or no page matches. A mount that names no
    /// route opens the page on its own path: the path gives no values, its parameter names are never values.
    pub fn route_mount_payload(&self, route: &str) -> Value {
        let route = self.route_address(route);
        self.resolved_route_pattern(&route)
            .filter(|pattern| *pattern != route)
            .and_then(|pattern| orbital_core_base::route::route_params(&pattern, &route))
            .filter(|params| !params.is_empty())
            .map_or(Value::Null, Value::object)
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
        let traits = self.program().trait_definitions.clone();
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
        let defs = self.program().entity_definitions.clone();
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
    /// The path of `orbital`'s first page, by the rule that picks the program's: its `[initial]` route page, else its
    /// first route page; `None` when it has none.
    pub fn first_page_of_orbital(&self, orbital: &str) -> Option<String> {
        let all = self.kernel().route_pages();
        let pages: Vec<&RoutePage> = all.iter().filter(|p| p.orbital == orbital).collect();
        orbital_core_base::ir::types::initial_of(&pages, |p| p.is_initial).map(|p| p.path.clone())
    }

    /// Which page a client shows and what mounts for it: the named page, else the most specific page a route matches,
    /// else the `[initial]` page, else the first route page in declaration order; an undeclared "/" opens that same page
    /// and any other unmatched route resolves to the `[notFound]` page. A route's lazy parts are loaded first (EXEC-LOAD-2).
    pub fn page_circuit(
        &self,
        page: Option<&str>,
        route: Option<&str>,
    ) -> Result<PageCircuit, String> {
        if let (None, Some(route)) = (page, route) {
            self.load_route(route).map_err(|error| error.to_string())?;
        }
        let pages = self.kernel().route_pages();
        let address = match (page, route) {
            (None, Some(route)) => Some(self.kernel().route_address(route)),
            _ => route.map(Cow::Borrowed),
        };
        let route = address.as_deref();
        let mut not_found = false;
        let resolved = match (page, route) {
            (Some(name), _) => Some(
                pages
                    .iter()
                    .find(|p| p.name == name)
                    .ok_or_else(|| format!("unknown page: {name}"))?,
            ),
            (None, Some(route)) => {
                let (page, missed) = self.kernel().page_opened_by(&pages, route);
                not_found = missed;
                page
            }
            (None, None) => orbital_core_base::ir::types::initial_of(&pages, |p| p.is_initial),
        };
        let Some(resolved) = resolved else {
            return Ok(PageCircuit {
                route: route.map(str::to_string),
                page: None,
                pattern: None,
                label: None,
                orbital: None,
                not_found,
                mounts: Vec::new(),
                embedded: Vec::new(),
                embedded_by: Vec::new(),
                orbital_by_trait: BTreeMap::new(),
                linked_entity_by_trait: BTreeMap::new(),
                traits: Vec::new(),
                entities: Vec::new(),
                ancestors: self.kernel().route_ancestors(route, &pages),
                access: PageAccessVerdict::Admitted { viewer: None },
            });
        };
        let owners = TraitOwners::from_kernel(self.kernel());
        let embedded_by = resolved.embeds.clone();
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
            .filter_map(|t| self.kernel().linked_entity_of(t).map(|e| ((*t).clone(), e)))
            .collect();
        let traits: Vec<String> = bound.iter().map(|t| (*t).clone()).collect();
        let entities = self.kernel().entities_of(&traits);
        let access = self.page_access(resolved, route);
        let mounts = if matches!(access, PageAccessVerdict::Denied { .. }) { Vec::new() } else { self.mounts_of_pattern(&resolved.path) };
        Ok(PageCircuit {
            route: Some(route.map_or_else(|| resolved.path.clone(), str::to_string)),
            page: Some(resolved.name.clone()),
            pattern: Some(resolved.path.clone()),
            label: resolved.label.clone(),
            orbital: Some(resolved.orbital.clone()),
            not_found,
            mounts,
            embedded,
            embedded_by,
            orbital_by_trait,
            linked_entity_by_trait,
            traits,
            entities,
            ancestors: self.kernel().route_ancestors(route, &pages),
            access,
        })
    }

    /// What the route pages that bind `trait_name` say to this session's viewer, registered pages in their declared
    /// order, then pending ones: the first page the viewer may open, else the first that denies them, else that no route
    /// page binds the trait (such a trait is not a page's to gate). A viewer barred from a trait may not send it a client
    /// event. One walk of the pages built once; nothing is loaded or collected.
    pub(crate) fn page_gate(&self, trait_name: &str) -> PageGate {
        let pages = self.kernel().route_pages().all;
        let mut barred = None;
        for (at, page) in pages.iter().enumerate().filter(|(_, page)| page.binds(trait_name)) {
            if !matches!(self.page_access(page, None), PageAccessVerdict::Denied { .. }) {
                return PageGate::Admitted(DecidingPage { pages, at });
            }
            barred.get_or_insert(at);
        }
        barred.map_or(PageGate::Unbound, |at| PageGate::Barred(DecidingPage { pages, at }))
    }

    /// The one route page a mount of `seeds` opened for this session's viewer, among the pages that bind every seed
    /// and admit the viewer: the one whose path is exactly `route`, else the only one there is (no route, or one that
    /// is no such page's exact path, as a parameterised page's never is). Several with no exact path among them name
    /// none, and so does a mount of no seeds.
    pub(crate) fn mounted_page<'s>(&self, route: Option<&str>, seeds: impl Iterator<Item = &'s str> + Clone) -> Option<DecidingPage> {
        seeds.clone().next()?;
        let pages = self.kernel().route_pages();
        let mut opens = pages
            .iter()
            .enumerate()
            .filter(|(_, page)| seeds.clone().all(|seed| page.binds(seed)) && !matches!(self.page_access(page, None), PageAccessVerdict::Denied { .. }))
            .map(|(at, _)| at);
        let first = opens.next()?;
        let address = route.map(|route| self.kernel().route_address(route));
        let at = match (opens.next(), address.as_deref()) {
            (None, _) => first,
            (Some(second), Some(route)) => [first, second].into_iter().chain(opens).find(|at| pages[*at].path == route)?,
            (Some(_), None) => return None,
        };
        Some(DecidingPage { pages: pages.all, at })
    }

    /// Every trait a route page this session's viewer may open binds, its own and the ones it embeds (EXEC-ENDPOINT-3):
    /// what a client may start (G-ORBITAL-CORE-351).
    pub(crate) fn viewer_mountable_traits(&self) -> BTreeSet<String> {
        let mut mountable = BTreeSet::new();
        for page in self.kernel().route_pages().iter() {
            if matches!(self.page_access(page, None), PageAccessVerdict::Denied { .. }) {
                continue;
            }
            mountable.extend(page.embeds.iter().cloned());
            mountable.extend(page.traits.iter().cloned());
        }
        mountable
    }

    fn page_access(&self, page: &RoutePage, route: Option<&str>) -> PageAccessVerdict {
        let viewer = self.session_identity().map(|subject| subject.to_string());
        if page.access == Some(PageAccess::Public) {
            return PageAccessVerdict::Admitted { viewer };
        }
        let client = self.kernel().effect_executor.environment().is_client();
        let credential = if client { *self.kernel().settings.host_credential.read() } else { None };
        // A stored sign-in still restoring holds every page that is not public, a kept identity's too: it is no credential.
        if credential == Some(HostCredential::Restoring) {
            return PageAccessVerdict::Pending;
        }
        if viewer.is_some() {
            return PageAccessVerdict::Admitted { viewer };
        }
        let gated = PageAccess::requires_viewer(page.access);
        if client {
            match credential {
                Some(HostCredential::Held) => return PageAccessVerdict::Admitted { viewer: None },
                None if gated => return PageAccessVerdict::Pending,
                Some(HostCredential::Restoring | HostCredential::Absent) | None => {}
            }
        }
        if !gated {
            return PageAccessVerdict::Admitted { viewer };
        }
        let sign_in = self.program().schemas.values().find_map(|schema| schema.site.as_ref()?.sign_in.clone());
        PageAccessVerdict::Denied { sign_in, return_to: route.map_or_else(|| page.path.clone(), str::to_string) }
    }
}
