//! `@currentTheme` resolution — the render-resolved theme key + merged tokens
//! for a schema/orbital pair.
//!
//! Mirrors the JS runtime's precedence exactly (`packages/almadar-runtime/src/
//! OrbitalServerRuntime.ts` `themeDataKey`/`sigilTheme`, `docs/Almadar_LOLO.md`
//! §3): orbital `theme` → app-level `OrbitalSchema.theme` → the baseline
//! default (`minimalist-light`). A declared theme is either an inline
//! `ThemeDefinition` or a preset key string (`"<base>-<light|dark>"`, the
//! `data-theme` value) resolved against [`ThemePresets`].
//!
//! The kernel has no filesystem access at runtime, so a program carries the
//! presets it references (`themeDefinitions`, written by `orb` from the
//! installed `@almadar/core` — [`carry_theme_definitions`]); the compiler reads
//! the installed set ([`ThemePresets::installed`]).
use crate::json_value::from_json_str;
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use crate::schema::types::{OrbitalSchema, ThemeDefinition, ThemeRef, ThemeTokens, ThemeVariant};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;

/// Resolved color mode. Mirrors `@almadar/ui`'s `ThemeMode` (`'light' | 'dark'`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ThemeMode {
    #[default]
    Light,
    Dark,
}

impl ThemeMode {
    pub fn as_str(self) -> &'static str {
        match self {
            ThemeMode::Light => "light",
            ThemeMode::Dark => "dark",
        }
    }
}

/// The baseline theme `@currentTheme` falls back to when neither the orbital
/// nor the app declares a `theme`. Mirrors the JS runtime's `DEFAULT_THEME_KEY`
/// and the compiler's `resolve.rs::DEFAULT_THEME_KEY`.
pub const DEFAULT_THEME_BASE: &str = "minimalist";
pub const DEFAULT_THEME_KEY: &str = "minimalist-light";

/// A schema/orbital pair's resolved `@currentTheme`: the `data-theme` key,
/// its base/mode split, and the base tokens with the dark variant merged in
/// when `mode` is [`ThemeMode::Dark`].
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ResolvedTheme {
    /// `"<base>-<light|dark>"` — the `data-theme` selector value.
    pub key: String,
    pub base: String,
    pub mode: ThemeMode,
    /// Base tokens with `variants.dark` merged in per axis when `mode` is Dark.
    pub tokens: ThemeTokens,
}

/// Errors from parsing a theme preset document.
#[derive(Debug, thiserror::Error)]
pub enum ThemeError {
    #[error("failed to parse theme preset JSON: {0}")]
    Parse(#[from] serde_json::Error),
    #[error("theme `{theme}` declares `{key}` in {place} typography; it belongs to the typed `{axis}` axis")]
    TypographyKeyOnAxis {
        theme: String,
        key: &'static str,
        place: String,
        axis: &'static str,
    },
}

fn check_typography(theme: &str, place: &str, typography: Option<&crate::schema::ThemeMap>) -> Result<(), ThemeError> {
    match crate::schema::types::axis_owned_typography_key(typography) {
        Some(var) => Err(ThemeError::TypographyKeyOnAxis {
            theme: theme.to_string(),
            key: var.name,
            place: place.to_string(),
            axis: var.group.axis(),
        }),
        None => Ok(()),
    }
}

/// Refuses a preset whose base tokens or variants carry, in `typography`, a key a typed axis owns.
fn check_axis_keys(def: &ThemeDefinition) -> Result<(), ThemeError> {
    check_typography(&def.name, "base", def.tokens.typography.as_ref())?;
    for (name, variant) in def.variants.iter().flatten() {
        check_typography(&def.name, &format!("variant `{name}`"), variant.typography.as_ref())?;
    }
    Ok(())
}

/// A registry of theme presets keyed by base name (`"clay"`, not
/// `"clay-light"`) — the shape of `packages/almadar-core/themes/<name>.json`,
/// one `ThemeDefinition` per file.
#[derive(Debug, Clone, Default)]
pub struct ThemePresets {
    definitions: HashMap<String, ThemeDefinition>,
}

impl ThemePresets {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse a single preset document (one `ThemeDefinition`, e.g. the
    /// contents of `clay.json`) into a registry containing just that theme,
    /// keyed by its declared `name`. No filesystem access — the kernel reads
    /// no directory at runtime; callers hand it a JSON string (baked in via
    /// `include_str!`, see [`Self::baked`]).
    pub fn from_json(json: &str) -> Result<Self, ThemeError> {
        let def: ThemeDefinition = from_json_str(json)?;
        check_axis_keys(&def)?;
        let mut definitions = HashMap::new();
        definitions.insert(def.name.to_string(), def);
        Ok(Self { definitions })
    }

    /// Merge another registry's presets into this one (later insert wins on
    /// a name collision).
    pub fn merge(&mut self, other: Self) {
        self.definitions.extend(other.definitions);
    }

    pub fn get(&self, base: &str) -> Option<&ThemeDefinition> {
        self.definitions.get(base)
    }

    pub fn len(&self) -> usize {
        self.definitions.len()
    }

    pub fn is_empty(&self) -> bool {
        self.definitions.is_empty()
    }

    /// Every definition, ordered by name.
    pub fn definitions(&self) -> Vec<&ThemeDefinition> {
        let mut all: Vec<&ThemeDefinition> = self.definitions.values().collect();
        all.sort_by(|a, b| a.name.cmp(&b.name));
        all
    }

    /// Every `[data-theme]` key the presets define ([`theme_keys`]), sorted.
    pub fn theme_keys(&self) -> Vec<String> {
        let mut keys: Vec<String> = self.definitions.values().flat_map(theme_keys).collect();
        keys.sort();
        keys
    }

    /// A registry of the given definitions, keyed by name.
    pub fn from_definitions<'a>(
        definitions: impl IntoIterator<Item = &'a ThemeDefinition>,
    ) -> Self {
        Self {
            definitions: definitions
                .into_iter()
                .map(|d| (d.name.to_string(), d.clone()))
                .collect(),
        }
    }

    /// The presets of the installed `@almadar/core` (`orbLanguage.themes`),
    /// parsed once. Hosts that compile programs read these; a kernel reads the
    /// definitions each program carries ([`carry_theme_definitions`]).
    pub fn installed() -> &'static Self {
        static PRESETS: crate::sync::OnceLock<ThemePresets> = crate::sync::OnceLock::new();
        PRESETS.get_or_init(|| {
            let mut presets = Self::new();
            for json in &crate::language_data::language_data_after_preflight().themes {
                let parsed = Self::from_json(json).unwrap_or_else(|e| {
                    panic!("installed @almadar/core theme preset failed to parse: {e}")
                });
                presets.merge(parsed);
            }
            presets
        })
    }
}

/// The `[data-theme]` keys a preset defines, as `pattern-sync themes` writes
/// its CSS: `<name>-light` when its base tokens declare anything, `<name>-dark`
/// when it declares a `dark` variant (the `game-*` presets are dark-only).
pub fn theme_keys(definition: &ThemeDefinition) -> Vec<String> {
    let mut keys = Vec::new();
    let declares_tokens = serde_json::to_value(&definition.tokens)
        .ok()
        .and_then(|v| v.as_object().map(|o| !o.is_empty()))
        .unwrap_or(false);
    if declares_tokens {
        keys.push(format!("{}-light", definition.name));
    }
    if definition
        .variants
        .as_ref()
        .is_some_and(|v| v.contains_key("dark"))
    {
        keys.push(format!("{}-dark", definition.name));
    }
    keys
}

/// Every theme a program declares, in order: the app's `theme`, each orbital's
/// `theme`, then the app's `themes`.
pub fn declared_themes(schema: &OrbitalSchema) -> impl Iterator<Item = &ThemeRef> {
    schema
        .theme
        .iter()
        .chain(schema.orbitals.iter().filter_map(|o| o.theme.as_ref()))
        .chain(schema.themes.iter().flatten())
}

/// Every theme a program declares, deduped by name in [`declared_themes`] order (its app theme, each orbital's, then
/// the ones it switches to): an inline theme as written, a preset key as that preset's definition in `presets`.
pub fn program_theme_definitions(schema: &OrbitalSchema, presets: &ThemePresets) -> Vec<ThemeDefinition> {
    let mut themes: Vec<ThemeDefinition> = Vec::new();
    for theme_ref in declared_themes(schema) {
        let definition = match theme_ref {
            ThemeRef::Inline(theme) => Some(theme),
            ThemeRef::Reference(key) if key.is_empty() => None,
            ThemeRef::Reference(key) => presets.get(&split_theme_key(key).0),
        };
        if let Some(theme) = definition {
            if !themes.iter().any(|t| t.name == theme.name) {
                themes.push(theme.clone());
            }
        }
    }
    themes
}

/// The themes a resolved program paints on a host with no installed presets: [`program_theme_definitions`] over the
/// presets it carries (`themeDefinitions`), or the default preset it carries when it declares none ([`program_themes`]).
pub fn painted_themes(schema: &OrbitalSchema) -> Vec<ThemeDefinition> {
    let carried = schema.theme_definitions.as_deref().unwrap_or_default();
    let declared = program_theme_definitions(schema, &ThemePresets::from_definitions(carried));
    if declared.is_empty() {
        return carried
            .iter()
            .find(|t| t.name == DEFAULT_THEME_BASE)
            .cloned()
            .map_or_else(|| program_themes(&[]), |t| vec![t]);
    }
    declared
}

/// The `[data-theme]` keys a program ships a stylesheet for, which are the keys
/// `theme/set` may bind: a registry key as written, and each mode a theme the
/// program defines inline has ([`theme_keys`]).
pub fn declared_theme_keys(schema: &OrbitalSchema) -> Vec<String> {
    declared_themes(schema)
        .flat_map(|theme| match theme {
            ThemeRef::Reference(key) if key.is_empty() => Vec::new(),
            ThemeRef::Reference(key) => vec![key.clone()],
            ThemeRef::Inline(definition) => theme_keys(definition),
        })
        .collect()
}

/// Which theme a resolution picked: its key, base and mode, and the definition its tokens come from (`None` for an
/// unknown preset, which has no tokens). Deciding is cheap; building merges the tokens, so a caller that needs only
/// the key never builds them.
struct ThemeChoice<'a> {
    key: String,
    base: std::borrow::Cow<'a, str>,
    mode: ThemeMode,
    definition: Option<&'a ThemeDefinition>,
}

impl<'a> ThemeChoice<'a> {
    fn of(definition: &'a ThemeDefinition, mode: ThemeMode) -> Self {
        ThemeChoice { key: format!("{}-{}", definition.name, mode.as_str()), base: definition.name.as_str().into(), mode, definition: Some(definition) }
    }

    fn build(self) -> ResolvedTheme {
        let tokens = match self.definition {
            Some(def) => {
                let variant = if self.mode == ThemeMode::Dark { def.variants.as_ref().and_then(|v| v.get("dark")) } else { None };
                merge_theme_tokens(&def.tokens, variant)
            }
            None => empty_tokens(),
        };
        ResolvedTheme { key: self.key, base: self.base.into_owned(), mode: self.mode, tokens }
    }
}

/// Resolve a bound `key`: the theme one of `schemas` defines inline under that
/// base, else the preset.
pub fn resolve_declared_key<'a>(
    schemas: impl IntoIterator<Item = &'a OrbitalSchema>,
    presets: &'a ThemePresets,
    key: &str,
) -> ResolvedTheme {
    choose_declared_key(schemas, presets, key).build()
}

/// The key [`resolve_declared_key`] answers, without building the theme.
pub fn resolve_declared_key_name<'a>(
    schemas: impl IntoIterator<Item = &'a OrbitalSchema>,
    presets: &'a ThemePresets,
    key: &str,
) -> String {
    choose_declared_key(schemas, presets, key).key
}

fn choose_declared_key<'a>(
    schemas: impl IntoIterator<Item = &'a OrbitalSchema>,
    presets: &'a ThemePresets,
    key: &str,
) -> ThemeChoice<'a> {
    let (base, mode) = split_theme_key(key);
    let own = schemas
        .into_iter()
        .flat_map(declared_themes)
        .find_map(|theme| theme.as_inline().filter(|definition| definition.name == base));
    match own {
        Some(definition) => ThemeChoice::of(definition, mode),
        None => choose_theme_ref_key(presets, key),
    }
}

/// Writes into `schema.themeDefinitions` the presets the program references
/// (app and orbital `theme` keys, the app's `themes`) plus the runtime default, from `presets`, so
/// a kernel resolves `@currentTheme` from the program alone. An inline theme
/// needs no entry; an unknown key carries nothing (it resolves as before).
pub fn carry_theme_definitions(schema: &mut OrbitalSchema, presets: &ThemePresets) {
    let mut bases: Vec<String> = declared_themes(schema)
        .filter_map(|t| match t {
            ThemeRef::Reference(key) if !key.is_empty() => Some(split_theme_key(key).0),
            _ => None,
        })
        .chain(std::iter::once(DEFAULT_THEME_BASE.to_string()))
        .collect();
    bases.sort();
    bases.dedup();
    let carried: Vec<ThemeDefinition> = bases
        .iter()
        .filter_map(|base| presets.get(base).cloned())
        .collect();
    schema.theme_definitions = (!carried.is_empty()).then_some(carried);
}

/// Resolve `@currentTheme` for `orbital` (by name) inside `schema`, applying
/// the exact JS precedence: orbital `theme` → app-level `OrbitalSchema.theme`
/// → the baseline default. `requested_mode`, when given, overrides the mode
/// encoded in the winning theme's key/name (e.g. a kernel-tracked dark-mode
/// toggle independent of what the author declared); when `None`, the mode is
/// derived from the winning reference itself (a `"<base>-dark"` preset key,
/// defaulting to light otherwise).
pub fn resolve_theme(
    schema: &OrbitalSchema,
    orbital: Option<&str>,
    presets: &ThemePresets,
    requested_mode: Option<ThemeMode>,
) -> ResolvedTheme {
    choose_theme(schema, orbital, presets, requested_mode).build()
}

/// The key [`resolve_theme`] answers (`@currentTheme`), without building the theme's tokens.
pub fn resolve_theme_key(
    schema: &OrbitalSchema,
    orbital: Option<&str>,
    presets: &ThemePresets,
    requested_mode: Option<ThemeMode>,
) -> String {
    choose_theme(schema, orbital, presets, requested_mode).key
}

/// The theme `orbital` declares: its own, else its program's.
pub fn declared_theme<'a>(schema: &'a OrbitalSchema, orbital: Option<&str>) -> Option<&'a ThemeRef> {
    orbital
        .and_then(|name| schema.orbitals.iter().find(|o| o.name == name))
        .and_then(|o| o.theme.as_ref())
        .or(schema.theme.as_ref())
}

fn choose_theme<'a>(
    schema: &'a OrbitalSchema,
    orbital: Option<&str>,
    presets: &'a ThemePresets,
    requested_mode: Option<ThemeMode>,
) -> ThemeChoice<'a> {
    match declared_theme(schema, orbital) {
        Some(theme_ref) => choose_theme_ref(theme_ref, presets, requested_mode),
        None => choose_theme_default(presets, requested_mode.unwrap_or_default()),
    }
}

fn choose_theme_ref<'a>(
    theme_ref: &'a ThemeRef,
    presets: &'a ThemePresets,
    requested_mode: Option<ThemeMode>,
) -> ThemeChoice<'a> {
    match theme_ref {
        ThemeRef::Inline(def) => ThemeChoice::of(def, requested_mode.unwrap_or_default()),
        ThemeRef::Reference(key) if key.is_empty() => choose_theme_default(presets, requested_mode.unwrap_or_default()),
        ThemeRef::Reference(key) => choose_preset(presets, key, requested_mode),
    }
}

fn choose_preset<'a>(presets: &'a ThemePresets, key: &str, requested_mode: Option<ThemeMode>) -> ThemeChoice<'a> {
    let (base, key_mode) = split_theme_key(key);
    let mode = requested_mode.unwrap_or(key_mode);
    match presets.get(&base) {
        Some(def) => ThemeChoice::of(def, mode),
        None => ThemeChoice { key: format!("{base}-{}", mode.as_str()), base: base.into(), mode, definition: None },
    }
}

fn choose_theme_ref_key<'a>(presets: &'a ThemePresets, key: &str) -> ThemeChoice<'a> {
    if key.is_empty() {
        return choose_theme_default(presets, ThemeMode::default());
    }
    choose_preset(presets, key, None)
}

/// Resolve a preset key (`"<base>-<light|dark>"`) against `presets`.
pub fn resolve_preset_key(presets: &ThemePresets, key: &str) -> ResolvedTheme {
    choose_theme_ref_key(presets, key).build()
}

pub fn resolve_theme_default(presets: &ThemePresets, mode: ThemeMode) -> ResolvedTheme {
    choose_theme_default(presets, mode).build()
}

/// The key [`resolve_theme_default`] answers, without building the theme.
pub fn resolve_theme_default_key(presets: &ThemePresets, mode: ThemeMode) -> String {
    choose_theme_default(presets, mode).key
}

fn choose_theme_default(presets: &ThemePresets, mode: ThemeMode) -> ThemeChoice<'_> {
    match presets.get(DEFAULT_THEME_BASE) {
        Some(def) => ThemeChoice::of(def, mode),
        None => ThemeChoice { key: DEFAULT_THEME_KEY.to_string(), base: DEFAULT_THEME_BASE.into(), mode, definition: None },
    }
}

/// Split a full `data-theme` key (`"clay-dark"`) into its base (`"clay"`) and
/// mode. A key carrying neither suffix is treated as an already-bare base
/// name, defaulting to light (permissive — the author-facing contract is the
/// full `<base>-<light|dark>` key, but a bare base should still resolve).
fn split_theme_key(key: &str) -> (String, ThemeMode) {
    if let Some(base) = key.strip_suffix("-dark") {
        (base.to_string(), ThemeMode::Dark)
    } else if let Some(base) = key.strip_suffix("-light") {
        (base.to_string(), ThemeMode::Light)
    } else {
        (key.to_string(), ThemeMode::Light)
    }
}

/// Merge `variant` ("dark") onto `base` tokens per axis: prefer the variant's
/// axis wholesale when present, else fall back to the base axis — the same
/// rule `@almadar/ui`'s `themeTokensToCssVars` applies (`packages/almadar-ui/
/// lib/themeTokens.ts`). `colors` (the legacy free-form map) gets the one
/// deeper merge that function also does: when the variant supplies *some*
/// colors but not all, base colors fill the gaps rather than disappearing.
fn merge_theme_tokens(base: &ThemeTokens, variant: Option<&ThemeVariant>) -> ThemeTokens {
    let Some(variant) = variant else {
        return base.clone();
    };
    ThemeTokens {
        color: variant.color.clone().or_else(|| base.color.clone()),
        colors: merge_colors_map(base.colors.as_ref(), variant.colors.as_ref()),
        radii: variant.radii.clone().or_else(|| base.radii.clone()),
        spacing: variant.spacing.clone().or_else(|| base.spacing.clone()),
        typography: variant
            .typography
            .clone()
            .or_else(|| base.typography.clone()),
        shadows: variant.shadows.clone().or_else(|| base.shadows.clone()),
        density: variant.density.clone().or_else(|| base.density.clone()),
        type_scale: variant
            .type_scale
            .clone()
            .or_else(|| base.type_scale.clone()),
        motion: variant.motion.clone().or_else(|| base.motion.clone()),
        interaction: variant.interaction.clone().or_else(|| base.interaction.clone()),
        iconography: variant
            .iconography
            .clone()
            .or_else(|| base.iconography.clone()),
        elevation: variant.elevation.clone().or_else(|| base.elevation.clone()),
        geometry: variant.geometry.clone().or_else(|| base.geometry.clone()),
        illustration: variant
            .illustration
            .clone()
            .or_else(|| base.illustration.clone()),
        surface: variant.surface.clone().or_else(|| base.surface.clone()),
        diagram: variant.diagram.clone().or_else(|| base.diagram.clone()),
        scene: variant.scene.clone().or_else(|| base.scene.clone()),
    }
}

fn merge_colors_map(
    base: Option<&crate::schema::types::ThemeMap>,
    variant: Option<&crate::schema::types::ThemeMap>,
) -> Option<crate::schema::types::ThemeMap> {
    match variant {
        Some(v) => {
            let mut merged = v.clone();
            if let Some(b) = base {
                for (k, val) in b {
                    merged.entry(k.clone()).or_insert_with(|| val.clone());
                }
            }
            Some(merged)
        }
        None => base.cloned(),
    }
}

fn empty_tokens() -> ThemeTokens {
    ThemeTokens {
        color: None,
        colors: None,
        radii: None,
        spacing: None,
        typography: None,
        shadows: None,
        density: None,
        type_scale: None,
        motion: None,
        interaction: None,
        iconography: None,
        elevation: None,
        geometry: None,
        illustration: None,
        diagram: None,
        scene: None,
        surface: None,
    }
}

pub mod stylesheet;
pub use stylesheet::{ThemeBlock, ThemeSheet, THEME_SHEET_CSS_FILE, THEME_SHEET_FILES_FILE, THEME_SHEET_OPTION, client_themes, generate_theme_css, program_themes, program_themes_css, theme_font_files, theme_font_imports, ClientTheme};

mod css;
pub use css::CssVars;

mod css_axes;

#[cfg(test)]
mod tests;
