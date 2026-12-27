//! Page definitions, page metadata and the domain and design hints.

use super::*;

// =============================================================================
// Page Definition
// =============================================================================

/// Page (route) definition
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageDefinition {
    /// Page name
    pub name: String,

    /// V4 dual-carry node id — optional until the Phase-7 flip.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub id: Option<String>,

    /// Route path. A protocol page has an empty path; its `address` carries where it is reached.
    pub path: String,

    /// Endpoint protocol (`http`, `stdio`, `boot`); absent = a route.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub protocol: Option<NonEmptyText>,

    /// The protocol's address record (`page http { host: …, port: … }`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<SExpression>,

    /// Each `@config.<knob>` the address read before resolution folded it to a value: the address publishes those knobs,
    /// as a trait config field's `forwardedFrom` does (ORB_O_CONFIG_DEAD_KNOB).
    #[serde(rename = "addressForwardedFrom", default, skip_serializing_if = "Vec::is_empty")]
    pub address_forwarded_from: Vec<String>,

    /// View type
    #[serde(rename = "viewType", skip_serializing_if = "Option::is_none")]
    pub view_type: Option<String>,

    /// Primary entity for this page
    #[serde(rename = "primaryEntity", skip_serializing_if = "Option::is_none")]
    pub primary_entity: Option<String>,

    /// Whether this is the initial page
    #[serde(rename = "isInitial", skip_serializing_if = "Option::is_none")]
    pub is_initial: Option<bool>,

    /// Whether this is the page shown for a path no page matches (`[notFound]`)
    #[serde(rename = "isNotFound", default, skip_serializing_if = "Option::is_none")]
    pub is_not_found: Option<bool>,

    /// Traits active on this page
    #[serde(skip_serializing_if = "Option::is_none")]
    pub traits: Option<Vec<TraitReference>>,

    /// Page sections
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sections: Option<Vec<SectionDefinition>>,

    /// Nav icon name — `@icon "..."` annotation on the page declaration.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,

    /// Nav label — `@label "..."` annotation. Only a page that declares one is
    /// a `@pages` nav entry.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,

    /// Roles the nav entry shows for — `@roles "a, b"` annotation. Absent = everyone.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_non_empty_list_opt")]
    pub roles: Option<Vec<NonEmptyText>>,

    /// `access:` page modifier. Absent = the app's authored behavior, no gate.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<PageAccess>,

    /// `indexing:` page modifier — a search directive, never access control.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexing: Option<PageIndexing>,

    /// `title:` page modifier — the document title.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<PageMeta>,

    /// `description:` page modifier — the document meta description.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<PageMeta>,
    /// The upstream page this one was imported from (its id, kept through
    /// nested imports). Imports of one upstream page in different locales are
    /// language alternates of each other. Set by inlining, never authored.
    #[serde(
        rename = "sourcePage",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub source_page: Option<NonEmptyText>,
    /// `translationOf:` page modifier — pages sharing it in different locales
    /// are language alternates (takes precedence over `sourcePage`).
    #[serde(
        rename = "translationOf",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub translation_of: Option<NonEmptyText>,
    /// `image:` page modifier — the page's share image in a link preview (a path under the app's origin or an absolute URL).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<NonEmptyText>,
    /// The head the compiler resolved for this route (`routes.json`); absent until a build stamps it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head: Option<PageHead>,
}

/// One entry of an `http` address's `logLevels`: the level a log namespace fires from.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LogLevelEntry {
    pub name: String,
    pub level: crate::ir::effects::OirLogLevel,
}

/// Why `value` is not the record list an address field of type `ty` declares; `None` for every other type.
pub fn address_value_problem(ty: &str, value: &SExpression) -> Option<String> {
    if ty != "[LogLevelEntry]" {
        return None;
    }
    serde_json::to_value(value)
        .and_then(|json| crate::json_value::from_json_value::<Vec<LogLevelEntry>>(&json))
        .err()
        .map(|e| e.to_string())
}

/// One `@pages` nav entry: a root route page that declares its nav `@label`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavEntry {
    pub href: String,
    pub label: String,
    pub icon: Option<String>,
    pub roles: Option<Vec<String>>,
}

/// `@pages` of the pages given, in their order: each inline route page that declares a nav `@label` and has no
/// `:param` in its path, once per path (the first wins). A page reference is no entry: it is resolved before here.
pub fn nav_entries<'a>(pages: impl IntoIterator<Item = &'a PageRef>) -> Vec<NavEntry> {
    let mut seen = std::collections::HashSet::new();
    let mut entries = Vec::new();
    for page in pages.into_iter().filter_map(PageRef::as_inline).filter(|page| page.is_route()) {
        let Some(label) = &page.label else { continue };
        if page.path.contains(':') || !seen.insert(page.path.clone()) {
            continue;
        }
        entries.push(NavEntry {
            href: page.path.clone(),
            label: label.clone(),
            icon: page.icon.clone(),
            roles: page.roles.as_ref().map(|roles| roles.iter().map(ToString::to_string).collect()),
        });
    }
    entries
}

#[cfg(test)]
mod nav_entry_tests {
    use super::*;
    use crate::json_value::from_json_value;

    fn pages(json: serde_json::Value) -> Vec<PageRef> {
        from_json_value(&json).unwrap()
    }

    fn page(json: serde_json::Value) -> PageDefinition {
        from_json_value(&json).unwrap()
    }

    #[test]
    fn a_page_an_endpoint_protocol_serves_serves_on_the_server_and_lists_its_traits() {
        let served = page(serde_json::json!({ "name": "Boot", "path": "", "protocol": "boot", "traits": [{ "ref": "Seed" }] }));
        assert!(served.serves_on_server());
        assert_eq!(served.listed_traits().collect::<Vec<_>>(), vec!["Seed"]);
    }

    #[test]
    fn control_a_route_page_does_not_serve_on_the_server_and_lists_nothing() {
        let route = page(serde_json::json!({ "name": "Home", "path": "/" }));
        assert!(!route.serves_on_server());
        assert_eq!(route.listed_traits().count(), 0);
    }

    #[test]
    fn g_orb_282_nav_entries_are_the_labelled_root_route_pages_once_per_path_in_order() {
        let listed = pages(serde_json::json!([
            { "name": "Home", "path": "/", "label": "Home", "icon": "home" },
            { "name": "Team", "path": "/team", "label": "Team", "roles": ["admin"] },
            { "name": "TeamAgain", "path": "/team", "label": "Team twice" },
            { "name": "Detail", "path": "/team/:id", "label": "Member" },
            { "name": "Hidden", "path": "/hidden" },
            "Other.pages.Linked"
        ]));
        let entries = nav_entries(&listed);
        assert_eq!(
            entries,
            vec![
                NavEntry { href: "/".into(), label: "Home".into(), icon: Some("home".into()), roles: None },
                NavEntry { href: "/team".into(), label: "Team".into(), icon: None, roles: Some(vec!["admin".into()]) },
            ],
            "a second page on one path, a :param page, an unlabelled page and a page reference are no entries"
        );
    }

    #[test]
    fn g_orb_282_a_page_of_another_protocol_is_no_nav_entry() {
        let listed = pages(serde_json::json!([
            { "name": "Boot", "path": "/boot", "protocol": "boot", "label": "Boot" },
            { "name": "Home", "path": "/", "label": "Home" }
        ]));
        let hrefs: Vec<String> = nav_entries(&listed).into_iter().map(|entry| entry.href).collect();
        assert_eq!(hrefs, vec!["/".to_string()], "control: the route page beside it is listed");
    }
}

impl PageDefinition {
    pub fn is_route(&self) -> bool {
        self.protocol.is_none()
    }

    pub fn protocol_name(&self) -> &str {
        self.protocol.as_deref().unwrap_or(crate::protocols::ROUTE)
    }

    /// Whether an endpoint protocol serves this page from a side other than the client.
    pub fn serves_on_server(&self) -> bool {
        Self::protocol_serves_on_server(self.protocol_name())
    }

    /// [`Self::serves_on_server`] for a page known only by its protocol name.
    pub fn protocol_serves_on_server(protocol: &str) -> bool {
        use crate::protocols::{protocol_after_preflight, ProtocolSide};
        protocol_after_preflight(protocol).is_some_and(|spec| spec.side != ProtocolSide::Client)
    }

    /// The names of the traits this page lists.
    pub fn listed_traits(&self) -> impl Iterator<Item = &str> {
        self.traits.iter().flatten().filter_map(TraitReference::trait_name)
    }
}

/// Who may open a page: `public` admits anonymous viewers; `authenticated`
/// mounts the page circuit only for a resolved signed-in viewer.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageAccess {
    Public,
    Authenticated,
}

impl PageAccess {
    /// Whether a page with this modifier refuses the anonymous viewer: only `authenticated` does, an absent one admits.
    pub fn requires_viewer(access: Option<Self>) -> bool {
        access == Some(Self::Authenticated)
    }
}

/// Search-engine directive for a page's document.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum PageIndexing {
    Index,
    Noindex,
}

impl PageIndexing {
    /// Whether a page's document tells search engines to leave it out: it declares `noindex`, or it refuses the
    /// anonymous viewer.
    pub fn excludes(access: Option<PageAccess>, indexing: Option<Self>) -> bool {
        PageAccess::requires_viewer(access) || indexing == Some(Self::Noindex)
    }
}

/// A page metadata value: a literal, or `(i18n/t "key")` resolved against the
/// route's locale. Nothing else may bind (no entity/config/viewer frame).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum PageMeta {
    Literal(String),
    Message(PageMessage),
}

/// `["i18n/t", "<key>"]`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct PageMessage(pub I18nHead, pub NonEmptyText);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum I18nHead {
    #[serde(rename = "i18n/t")]
    T,
}

impl PageMeta {
    pub fn message(key: NonEmptyText) -> Self {
        PageMeta::Message(PageMessage(I18nHead::T, key))
    }

    /// The literal text, or the message resolved through `lookup`.
    pub fn resolve<'a>(&'a self, lookup: impl Fn(&str) -> Option<&'a str>) -> Option<&'a str> {
        match self {
            PageMeta::Literal(s) => Some(s),
            PageMeta::Message(PageMessage(_, key)) => lookup(key.as_str()),
        }
    }
}

/// The page modifiers a `pages {}` remap entry may declare for one imported page.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct PageModifiers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<PageAccess>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub indexing: Option<PageIndexing>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<PageMeta>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<PageMeta>,
    #[serde(
        rename = "translationOf",
        default,
        skip_serializing_if = "Option::is_none"
    )]
    pub translation_of: Option<NonEmptyText>,
    /// The page's nav entry label (a `pages {}` remap entry's `label:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub label: Option<String>,
    /// The page's nav entry icon (a `pages {}` remap entry's `icon:`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// The roles the page's nav entry shows for (a `pages {}` remap entry's `roles:`).
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_non_empty_list_opt")]
    pub roles: Option<Vec<NonEmptyText>>,
    /// `image:` — the page's share image, declared on a `pages {}` remap entry.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<NonEmptyText>,
}

/// The sign-in route every host provides itself (the compiled shell's login form, the
/// runtime host's sign-in surface). `signIn:` may name it without a page, and no page
/// may be declared on it.
pub const HOST_SIGN_IN_ROUTE: &str = "/login";

/// Whether `path` is [`HOST_SIGN_IN_ROUTE`], ignoring its query, fragment and a trailing slash.
pub fn is_host_sign_in_route(path: &str) -> bool {
    let end = path.find(['?', '#']).unwrap_or(path.len());
    path[..end].trim_end_matches('/') == HOST_SIGN_IN_ROUTE
}

#[cfg(test)]
mod tests {
    use super::{address_value_problem, is_host_sign_in_route, SExpression};
    use crate::json_value::from_json_value;

    #[test]
    fn a_log_level_list_takes_debug_and_control_loud_is_refused_by_name() {
        let list = |level: &str| -> SExpression {
            from_json_value(&serde_json::json!([{ "name": "almadar:trace:delivery", "level": level }])).unwrap()
        };
        assert_eq!(address_value_problem("[LogLevelEntry]", &list("debug")), None);
        let problem = address_value_problem("[LogLevelEntry]", &list("loud")).expect("loud is no level");
        assert!(problem.contains("loud"), "{problem}");
    }

    #[test]
    fn the_sign_in_route_is_recognized_with_a_query_and_control_another_path_is_not() {
        assert!(is_host_sign_in_route("/login?returnTo=%2Fvault"));
        assert!(is_host_sign_in_route("/login/#x"));
        assert!(!is_host_sign_in_route("/logins?returnTo=%2Flogin"));
    }
}

/// One language version of a page: its locale and route.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS))]
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct LocaleAlternate {
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub locale: NonEmptyText,
    #[cfg_attr(feature = "ts-export", ts(type = "string"))]
    pub path: NonEmptyText,
}

/// The document head the compiler resolved for one route: its title and description in the route's locale and its
/// indexable translations. Stamped on the page so every client applies it as written in `routes.json`.
#[cfg_attr(feature = "ts-export", derive(ts_rs::TS), ts(optional_fields))]
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PageHead {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub alternates: Vec<LocaleAlternate>,
    /// The share image as an absolute URL: the page's own `image:`, else the app's.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "ts-export", ts(as = "Option<String>"))]
    pub image: Option<NonEmptyText>,
}

/// App-level site modifiers from the `app … [ … ]` bracket.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SiteMeta {
    /// Canonical production origin, e.g. `https://orb.almadar.io`.
    #[serde(default, skip_serializing_if = "Option::is_none", deserialize_with = "deserialize_absolute_url_opt")]
    pub origin: Option<String>,
    /// Site icon path served from the public folder.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub icon: Option<NonEmptyText>,
    /// Site name (og:site_name).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<NonEmptyText>,
    /// `image:` — the share image of a page that declares none (og:image), a path under the origin or an absolute URL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub image: Option<NonEmptyText>,
    /// Route an `access: authenticated` page sends a non-admitted viewer to.
    #[serde(rename = "signIn", default, skip_serializing_if = "Option::is_none")]
    pub sign_in: Option<String>,
    /// Route paths a viewer reaches from outside the app (a URL the CLI, an email or another app opens), so no
    /// link inside the app has to lead to them.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub entries: Vec<String>,
}

impl SiteMeta {
    pub fn is_empty(&self) -> bool {
        *self == SiteMeta::default()
    }
}

/// Section definition within a page
/// DEPRECATED: Use render-ui effects instead
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SectionDefinition {
    /// Section slot
    #[serde(skip_serializing_if = "Option::is_none")]
    pub slot: Option<String>,

    /// Pattern type
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pattern: Option<PatternDefinition>,

    /// Props
    #[serde(skip_serializing_if = "Option::is_none")]
    pub props: Option<crate::schema::sexpr::SObject>,
}

/// Pattern definition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PatternDefinition {
    #[serde(rename = "type")]
    pub pattern_type: String,
}

// =============================================================================
// Domain & Design
// =============================================================================

/// Domain context metadata
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DomainContext {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub category: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub vocabulary: Option<crate::collections::IndexMap<String, String>>,
    #[serde(rename = "requestFragment", skip_serializing_if = "Option::is_none")]
    pub request_fragment: Option<String>,
}

/// Design hints
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DesignHints {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub style: Option<String>,
    #[serde(rename = "uxHints", skip_serializing_if = "Option::is_none")]
    pub ux_hints: Option<crate::collections::IndexMap<String, String>>,
}
