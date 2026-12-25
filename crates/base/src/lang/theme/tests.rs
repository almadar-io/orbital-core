use crate::json_value::{from_json_str, from_json_value};
use super::*;
use std::sync::Arc;

fn preset(json: &str) -> ThemeDefinition {
    from_json_str(json).unwrap()
}

#[test]
fn theme_keys_follow_the_generated_css_selectors() {
    let both = preset(
        r##"{"name":"clay","tokens":{"colors":{"primary":"#000"}},"variants":{"dark":{}}}"##,
    );
    assert_eq!(theme_keys(&both), vec!["clay-light", "clay-dark"]);
    let light = preset(r##"{"name":"paper","tokens":{"colors":{"primary":"#fff"}}}"##);
    assert_eq!(theme_keys(&light), vec!["paper-light"]);
}

#[test]
fn a_dark_only_preset_has_no_light_key() {
    let dark = preset(r##"{"name":"game-rpg","tokens":{},"variants":{"dark":{}}}"##);
    assert_eq!(theme_keys(&dark), vec!["game-rpg-dark"]);
}

#[test]
fn control_a_non_dark_variant_adds_no_key() {
    let hc = preset(
        r##"{"name":"clay","tokens":{"colors":{"primary":"#000"}},"variants":{"high-contrast":{}}}"##,
    );
    assert_eq!(theme_keys(&hc), vec!["clay-light"]);
}

#[test]
fn preset_keys_are_sorted_across_presets() {
    let presets = ThemePresets::from_definitions(&[
        preset(r##"{"name":"zen","tokens":{"colors":{"a":"b"}}}"##),
        preset(r##"{"name":"aqua","tokens":{"colors":{"a":"b"}},"variants":{"dark":{}}}"##),
    ]);
    assert_eq!(
        presets.theme_keys(),
        vec!["aqua-dark", "aqua-light", "zen-light"]
    );
}
use crate::schema::types::{EntityRef, Orbital, TraitDefinition, TraitReference};

fn minimal_orbital(name: &str, theme: Option<ThemeRef>) -> Orbital {
    Orbital {
        spec: false,
        name: name.to_string(),
        id: None,
        uses: None,
        expects: None,
        theme,
        services: None,
        entity: EntityRef::Reference(format!("{name}Entity")),
        auxiliary_entities: None,
        traits: vec![TraitReference::Inline(Arc::new(minimal_trait_def(
            &format!("{name}Trait"),
        )))],
        pages: None,
        emits: None,
        listens: None,
        exposes: None,
        reference: None,
        config: None,
        domain_context: None,
        os_grants: None,
        design: None,
        types: None,
    }
}

fn minimal_trait_def(name: &str) -> TraitDefinition {
    // `TraitDefinition` has many fields; `Default` isn't derived, so tests
    // build through `serde_json` instead of hand-listing every field —
    // only `name` + `stateMachine` (states + transitions, both required)
    // are non-`Option`.
    from_json_value(&(serde_json::json!({
        "name": name,
        "stateMachine": {
            "states": [{ "name": "idle" }],
            "transitions": [],
        },
    })))
    .expect("minimal trait definition parses")
}

fn minimal_schema(app_theme: Option<ThemeRef>, orbitals: Vec<Orbital>) -> OrbitalSchema {
    OrbitalSchema {
        types: None,
        type_contract_version: None,
        resolved: None,
        store: None,
        theme_definitions: None,
        themes: None,
        site: None,
        public_dir: None,
        locales: None,
        format_locale: None,
        currency: None,
        sign_up: false,
        messages: None,
        lazy_pages: None,
        name: "TestApp".to_string(),
        version: None,
        description: None,
        theme: app_theme,
        config: None,
        orbitals,
        metadata: None,
        schema_version: None,
        ledger: None,
        dispatch_kernel: None,
        trace: None,
        egress: None,
        inbound: None,
        hosts: None,
        os_grants: None,
        deployment: None,
    }
}

fn presets() -> ThemePresets {
    ThemePresets::installed().clone()
}

#[test]
fn resolve_theme_precedence_orbital_over_app_over_default() {
    let presets = presets();

    // Neither declares a theme → the baseline default.
    let schema = minimal_schema(None, vec![minimal_orbital("A", None)]);
    let resolved = resolve_theme(&schema, Some("A"), &presets, None);
    assert_eq!(resolved.key, DEFAULT_THEME_KEY);

    // App declares one, orbital doesn't → app wins.
    let schema = minimal_schema(
        Some(ThemeRef::Reference("linear-clean-light".to_string())),
        vec![minimal_orbital("A", None)],
    );
    let resolved = resolve_theme(&schema, Some("A"), &presets, None);
    assert_eq!(resolved.key, "linear-clean-light");

    // Orbital declares its own → orbital wins over the app-level one.
    let schema = minimal_schema(
        Some(ThemeRef::Reference("linear-clean-light".to_string())),
        vec![minimal_orbital(
            "A",
            Some(ThemeRef::Reference("clay-light".to_string())),
        )],
    );
    let resolved = resolve_theme(&schema, Some("A"), &presets, None);
    assert_eq!(resolved.key, "clay-light");
    assert_eq!(resolved.base, "clay");
    assert_eq!(resolved.mode, ThemeMode::Light);
}

#[test]
fn resolve_theme_dark_merges_variant() {
    let presets = presets();
    let schema = minimal_schema(
        Some(ThemeRef::Reference("clay-dark".to_string())),
        vec![minimal_orbital("A", None)],
    );
    let resolved = resolve_theme(&schema, Some("A"), &presets, None);
    assert_eq!(resolved.key, "clay-dark");
    assert_eq!(resolved.mode, ThemeMode::Dark);

    let light = resolve_theme(
        &minimal_schema(
            Some(ThemeRef::Reference("clay-light".to_string())),
            vec![minimal_orbital("A", None)],
        ),
        Some("A"),
        &presets,
        None,
    );
    // Dark colors differ from light colors — the variant actually merged in,
    // not just a base-tokens passthrough with the key relabeled.
    assert_ne!(
        resolved
            .tokens
            .colors
            .as_ref()
            .and_then(|c| c.get("primary")),
        light.tokens.colors.as_ref().and_then(|c| c.get("primary")),
    );
    // A dark-only value (present in the fixture's `variants.dark`) surfaces.
    assert!(resolved
        .tokens
        .colors
        .as_ref()
        .unwrap()
        .contains_key("background"));

    // requested_mode overrides the declared key's own suffix.
    let forced_dark = resolve_theme(
        &minimal_schema(
            Some(ThemeRef::Reference("clay-light".to_string())),
            vec![minimal_orbital("A", None)],
        ),
        Some("A"),
        &presets,
        Some(ThemeMode::Dark),
    );
    assert_eq!(forced_dark.key, "clay-dark");
    assert_eq!(
        forced_dark
            .tokens
            .colors
            .as_ref()
            .and_then(|c| c.get("primary")),
        resolved
            .tokens
            .colors
            .as_ref()
            .and_then(|c| c.get("primary")),
    );
}

#[test]
fn resolve_theme_preset_key_lookup() {
    let presets = presets();
    let schema = minimal_schema(
        Some(ThemeRef::Reference("clay-light".to_string())),
        vec![minimal_orbital("A", None)],
    );
    let resolved = resolve_theme(&schema, Some("A"), &presets, None);
    // `clay.json`'s declared `tokens.colors.primary` — looked up through the
    // preset registry, not a literal passthrough of the reference string.
    assert_eq!(
        resolved
            .tokens
            .colors
            .as_ref()
            .and_then(|c| c.get("primary"))
            .cloned(),
        Some("#b97fd8".to_string())
    );
}

#[test]
fn installed_presets_cover_every_installed_file() {
    let files = crate::language_data::language_data_after_preflight()
        .themes
        .len();
    assert!(files > 0);
    assert_eq!(
        ThemePresets::installed().len(),
        files,
        "one preset per file, names unique"
    );
}

fn carried(schema: &OrbitalSchema) -> Vec<String> {
    schema
        .theme_definitions
        .iter()
        .flatten()
        .map(|d| d.name.to_string())
        .collect()
}

#[test]
fn carries_referenced_presets_and_the_default_once() {
    let mut schema = minimal_schema(
        Some(ThemeRef::Reference("clay-dark".to_string())),
        vec![
            minimal_orbital("A", Some(ThemeRef::Reference("clay-light".to_string()))),
            minimal_orbital("B", Some(ThemeRef::Reference("aqua".to_string()))),
        ],
    );
    carry_theme_definitions(&mut schema, &presets());
    assert_eq!(carried(&schema), vec!["aqua", "clay", DEFAULT_THEME_BASE]);
}

#[test]
fn carries_the_themes_a_program_switches_to() {
    let mut schema = minimal_schema(
        Some(ThemeRef::Reference("clay-light".to_string())),
        vec![minimal_orbital("A", None)],
    );
    schema.themes = Some(vec![key("aqua-dark"), key("clay-dark")]);
    carry_theme_definitions(&mut schema, &presets());
    assert_eq!(carried(&schema), vec!["aqua", "clay", DEFAULT_THEME_BASE]);
}

#[test]
fn control_switched_to_themes_never_become_the_resolved_theme() {
    let mut schema = minimal_schema(
        Some(ThemeRef::Reference("clay-light".to_string())),
        vec![minimal_orbital("A", None)],
    );
    schema.themes = Some(vec![key("aqua-dark")]);
    assert_eq!(
        resolve_theme(&schema, Some("A"), &presets(), None).base,
        "clay"
    );
}

#[test]
fn control_no_declared_theme_carries_only_the_default() {
    let mut schema = minimal_schema(None, vec![minimal_orbital("A", None)]);
    carry_theme_definitions(&mut schema, &presets());
    assert_eq!(carried(&schema), vec![DEFAULT_THEME_BASE]);
}

#[test]
fn edge_an_unknown_key_carries_nothing_for_it_and_resolves_as_before() {
    let mut schema = minimal_schema(
        Some(ThemeRef::Reference("zz-unknown-dark".to_string())),
        vec![minimal_orbital("A", None)],
    );
    let before = resolve_theme(&schema, Some("A"), &presets(), None);
    carry_theme_definitions(&mut schema, &presets());
    assert_eq!(carried(&schema), vec![DEFAULT_THEME_BASE]);
    let from_program = ThemePresets::from_definitions(schema.theme_definitions.iter().flatten());
    let after = resolve_theme(&schema, Some("A"), &from_program, None);
    assert_eq!(
        serde_json::to_value(&before).unwrap(),
        serde_json::to_value(&after).unwrap()
    );
}

#[test]
fn the_program_alone_resolves_like_the_installed_presets() {
    let mut schema = minimal_schema(
        Some(ThemeRef::Reference("clay-dark".to_string())),
        vec![
            minimal_orbital("A", None),
            minimal_orbital("B", Some(ThemeRef::Reference("aqua-light".to_string()))),
        ],
    );
    carry_theme_definitions(&mut schema, &presets());
    let from_program = ThemePresets::from_definitions(schema.theme_definitions.iter().flatten());
    for orbital in ["A", "B"] {
        let installed = resolve_theme(&schema, Some(orbital), &presets(), None);
        let carried = resolve_theme(&schema, Some(orbital), &from_program, None);
        assert_eq!(
            serde_json::to_value(&installed).unwrap(),
            serde_json::to_value(&carried).unwrap(),
            "{orbital}"
        );
    }
}

#[test]
fn resolved_theme_serde_round_trip() {
    let presets = presets();
    let schema = minimal_schema(
        Some(ThemeRef::Reference("clay-dark".to_string())),
        vec![minimal_orbital("A", None)],
    );
    let resolved = resolve_theme(&schema, Some("A"), &presets, None);
    let json = serde_json::to_value(&resolved).expect("serializes");
    let back: ResolvedTheme = from_json_value(&json).expect("deserializes");
    assert_eq!(serde_json::to_value(&back).unwrap(), json);
}

#[test]
fn a_program_paints_its_declared_themes_or_the_default_preset() {
    let preset = program_themes(&[]);
    assert_eq!(
        preset.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        vec![DEFAULT_THEME_BASE]
    );
    let declared = presets().get("clay").cloned().expect("the clay preset");
    let painted = program_themes(std::slice::from_ref(&declared));
    assert_eq!(
        painted.iter().map(|t| t.name.as_str()).collect::<Vec<_>>(),
        vec!["clay"],
        "a declared theme replaces the default"
    );
}

#[test]
fn a_resolved_program_paints_its_inline_theme_and_the_presets_it_carries_never_only_the_carried_default() {
    let program = |extra: serde_json::Value| -> OrbitalSchema {
        let mut json = serde_json::json!({
            "name": "App", "typeContractVersion": 1,
            "orbitals": [{"name": "Home", "entity": {"name": "Row", "fields": [{"name": "id", "type": "string"}]}, "traits": [], "pages": []}]
        });
        json.as_object_mut().unwrap().extend(extra.as_object().unwrap().clone());
        let mut schema: OrbitalSchema = from_json_value(&json).unwrap();
        carry_theme_definitions(&mut schema, &presets());
        schema
    };
    let names = |themes: Vec<ThemeDefinition>| themes.into_iter().map(|t| t.name).collect::<Vec<_>>();
    let inline = program(serde_json::json!({
        "theme": {"name": "taif", "tokens": {"colors": {"primary": "#2b4aa0"}}},
        "themes": ["clay-dark"]
    }));
    assert_eq!(names(painted_themes(&inline)), ["taif", "clay"], "the inline theme first, then the preset it switches to");
    let none = program(serde_json::json!({}));
    assert_eq!(names(painted_themes(&none)), [DEFAULT_THEME_BASE], "control: a program declaring none paints the carried default");
}

fn key(k: &str) -> ThemeRef {
    ThemeRef::Reference(k.to_string())
}

fn own_theme(name: &str, dark: bool) -> ThemeDefinition {
    let mut theme = serde_json::json!({ "name": name, "tokens": { "colors": { "primary": "#111111", "accent": "#222222" } } });
    if dark {
        theme["variants"] = serde_json::json!({ "dark": { "colors": { "primary": "#eeeeee" } } });
    }
    from_json_value(&theme).expect("an inline theme parses")
}

fn own_themes_schema() -> OrbitalSchema {
    let mut schema = minimal_schema(
        Some(ThemeRef::Inline(own_theme("brand", true))),
        vec![minimal_orbital("A", Some(key("clay-light")))],
    );
    schema.themes = Some(vec![key("aqua-dark"), ThemeRef::Inline(own_theme("brand-serif", false))]);
    schema
}

#[test]
fn a_themes_list_reads_a_theme_the_program_defines_beside_a_registry_key() {
    let themes: Vec<ThemeRef> = from_json_value(&(serde_json::json!([
        "aqua-dark",
        { "name": "brand-serif", "tokens": { "colors": { "primary": "#111111" } } }
    ])))
    .expect("a mixed themes list parses");
    assert_eq!(themes[0].as_reference(), Some("aqua-dark"));
    assert_eq!(themes[1].as_inline().map(|d| d.name.as_str()), Some("brand-serif"));
    assert_eq!(
        serde_json::to_value(&themes).unwrap()[0],
        serde_json::json!("aqua-dark"),
        "control: a key stays a bare string on the wire"
    );
}

#[test]
fn declared_keys_are_each_registry_key_as_written_and_each_mode_an_inline_theme_defines() {
    assert_eq!(
        declared_theme_keys(&own_themes_schema()),
        vec!["brand-light", "brand-dark", "clay-light", "aqua-dark", "brand-serif-light"]
    );
}

#[test]
fn control_an_inline_theme_without_a_dark_variant_declares_no_dark_key() {
    assert!(!declared_theme_keys(&own_themes_schema()).contains(&"brand-serif-dark".to_string()));
}

#[test]
fn carries_only_the_registry_themes_of_a_list_that_also_defines_its_own() {
    let mut schema = own_themes_schema();
    carry_theme_definitions(&mut schema, &presets());
    assert_eq!(carried(&schema), vec!["aqua", "clay", DEFAULT_THEME_BASE]);
}

#[test]
fn a_bound_key_of_a_theme_the_program_defines_resolves_to_that_themes_tokens() {
    let schema = own_themes_schema();
    let color = |key: &str, token: &str| {
        let resolved = resolve_declared_key([&schema], &presets(), key);
        assert_eq!(resolved.key, key);
        resolved.tokens.colors.as_ref().and_then(|c| c.get(token)).cloned()
    };
    assert_eq!(color("brand-serif-light", "primary"), Some("#111111".to_string()));
    assert_eq!(color("brand-dark", "primary"), Some("#eeeeee".to_string()));
    assert_eq!(color("brand-dark", "accent"), Some("#222222".to_string()), "the dark variant fills its gaps from the base");
}

#[test]
fn control_a_bound_key_no_inline_theme_defines_resolves_from_the_presets() {
    let schema = own_themes_schema();
    let resolved = resolve_declared_key([&schema], &presets(), "aqua-dark");
    assert_eq!((resolved.base.as_str(), resolved.mode), ("aqua", ThemeMode::Dark));
    assert_eq!(
        resolved.tokens.colors,
        resolve_preset_key(&presets(), "aqua-dark").tokens.colors
    );
}

/// A step binds only `@currentTheme`'s key (P-057: building the theme per step was 6% of server CPU), so the key
/// answered without building must be the key a built resolution carries, in every branch.
#[test]
fn the_theme_key_alone_is_the_key_a_built_theme_carries() {
    let presets = presets();
    let empty = ThemePresets::from_definitions(&[]);
    let inline = ThemeRef::Inline(preset(r##"{"name":"mine","tokens":{},"variants":{"dark":{}}}"##));
    let cases: Vec<(Option<ThemeRef>, Option<ThemeRef>)> = vec![
        (None, None),
        (Some(ThemeRef::Reference("clay-dark".into())), None),
        (Some(ThemeRef::Reference("linear-clean-light".into())), Some(ThemeRef::Reference("clay-light".into()))),
        (Some(ThemeRef::Reference("no-such-theme-dark".into())), None),
        (Some(ThemeRef::Reference(String::new())), None),
        (Some(inline), None),
    ];
    for (app, orbital) in cases {
        let schema = minimal_schema(app.clone(), vec![minimal_orbital("A", orbital.clone())]);
        for set in [&presets, &empty] {
            for mode in [None, Some(ThemeMode::Light), Some(ThemeMode::Dark)] {
                assert_eq!(
                    resolve_theme_key(&schema, Some("A"), set, mode),
                    resolve_theme(&schema, Some("A"), set, mode).key,
                    "app {app:?} orbital {orbital:?} mode {mode:?}"
                );
            }
            assert_eq!(resolve_theme_default_key(set, ThemeMode::Dark), resolve_theme_default(set, ThemeMode::Dark).key);
        }
        for key in ["clay-dark", "mine-dark", "absent-light", ""] {
            assert_eq!(
                resolve_declared_key_name([&schema], &presets, key),
                resolve_declared_key([&schema], &presets, key).key,
                "bound key {key}"
            );
        }
    }
}

#[test]
fn a_theme_sheet_is_read_from_the_generate_options_and_a_request_without_one_is_refused() {
    let declared = presets().get("clay").cloned().expect("the clay preset");
    let sheet = ThemeSheet::painted(std::slice::from_ref(&declared));
    let mut options = std::collections::BTreeMap::new();
    options.insert(THEME_SHEET_OPTION.to_string(), serde_json::to_value(&sheet).expect("serializes"));
    assert_eq!(
        serde_json::to_value(ThemeSheet::from_options(&options).expect("reads")).unwrap(),
        serde_json::to_value(&sheet).unwrap()
    );
    let refused = ThemeSheet::from_options(&std::collections::BTreeMap::new()).expect_err("no sheet is refused");
    assert!(refused.contains(THEME_SHEET_OPTION), "{refused}");
    options.insert(THEME_SHEET_OPTION.to_string(), serde_json::json!({ "css": 1 }));
    assert!(ThemeSheet::from_options(&options).is_err(), "control: a malformed sheet is refused");
}

#[test]
fn a_painted_sheet_of_no_declared_theme_is_the_default_preset_and_control_a_declared_one_is_itself() {
    let default = ThemeSheet::painted(&[]);
    assert_eq!(default.themes.len(), 1);
    assert_eq!(default.blocks.iter().map(|b| b.name.clone()).collect::<Vec<_>>(), default.themes);
    assert!(default.css.contains(&format!("[data-theme=\"{}-light\"]", default.themes[0])));
    let clay = presets().get("clay").cloned().expect("the clay preset");
    let declared = ThemeSheet::painted(std::slice::from_ref(&clay));
    assert_eq!(declared.themes, vec!["clay".to_string()]);
    assert_eq!(declared.blocks, vec![ThemeBlock { name: "clay".to_string(), css: generate_theme_css(&clay) }]);
}

#[test]
fn a_preset_with_an_axis_owned_key_in_typography_is_refused() {
    let base = r##"{"name":"clay","tokens":{"typography":{"hover-scale":"1.1"}}}"##;
    let err = ThemePresets::from_json(base).unwrap_err().to_string();
    assert!(err.contains("hover-scale") && err.contains("interaction") && err.contains("base"), "{err}");
    let variant = r##"{"name":"clay","tokens":{},"variants":{"dark":{"typography":{"transition-fast":"90ms"}}}}"##;
    let err = ThemePresets::from_json(variant).unwrap_err().to_string();
    assert!(err.contains("transition-fast") && err.contains("motion") && err.contains("dark"), "{err}");
}

#[test]
fn control_a_preset_with_the_values_on_their_axes_loads() {
    let ok = r##"{"name":"clay","tokens":{"typography":{"font-family":"x"},"interaction":{"hoverScale":"1.1"},"motion":{"durations":{"fast":"90ms"}}}}"##;
    assert!(ThemePresets::from_json(ok).is_ok());
}
