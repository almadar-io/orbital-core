//! Theme Code Generation
//!
//! Generates CSS custom properties from theme definitions.
//!
//! # Theme Architecture
//!
//! Hosts share a unified theming system with a single data attribute:
//!   data-theme="themename-light" | data-theme="themename-dark"
//!
//! Generated themes define both light and dark modes:
//! - Light mode: `[data-theme="name-light"]`
//! - Dark mode: `[data-theme="name-dark"]`

#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

mod config;
mod css;
mod defaults;
mod emitters;
mod sheet;
mod tokens;

pub use config::{client_themes, ClientTheme};
pub use sheet::{ThemeBlock, ThemeSheet, THEME_SHEET_CSS_FILE, THEME_SHEET_FILES_FILE, THEME_SHEET_OPTION};
pub use css::{generate_theme_css, program_themes, program_themes_css, theme_font_files, theme_font_imports};

#[cfg(test)]
mod tests {
    use super::tokens::emit_skin_axes;
    use super::*;
    use crate::json_value::from_json_value;
    use crate::schema::{
        AxisVarGroup, AXIS_OWNED_VARS, DensityTokens, ElevationTokens, GeometryTokens, IconFamily, IconographyTokens,
        MotionDurationKey, MotionDurationPalette, MotionEasingKey, MotionIntent, MotionIntentMap,
        MotionTokens, SpacingScale, ThemeDefinition, ThemeTokens, ThemeVariant, TypeIntent,
        TypeIntentMap, TypeScale, TypeScaleEntry, TypeScaleTokens, TypeSizeKey, TypeSlot,
        TypeWeight,
    };

    fn create_test_theme() -> ThemeDefinition {
        let mut colors = crate::schema::ThemeMap::default();
        colors.insert("primary".to_string(), "#0ea5e9".to_string());
        colors.insert("background".to_string(), "#ffffff".to_string());

        let mut radii = crate::schema::ThemeMap::default();
        radii.insert("md".to_string(), "8px".to_string());

        let mut dark_colors = crate::schema::ThemeMap::default();
        dark_colors.insert("background".to_string(), "#0c4a6e".to_string());

        let mut variants = crate::collections::IndexMap::default();
        variants.insert(
            "dark".to_string(),
            ThemeVariant {
                color: None,
                colors: Some(dark_colors),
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
            },
        );

        ThemeDefinition {
            name: crate::schema::NonEmptyText::new("ocean".to_string()).unwrap(),
            display_name: None,
            tokens: ThemeTokens {
                color: None,
                colors: Some(colors),
                radii: Some(radii),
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
            },
            variants: Some(variants),
        }
    }

    #[test]
    fn test_generate_theme_css() {
        let theme = create_test_theme();
        let css = generate_theme_css(&theme);

        assert!(css.contains("Theme: ocean"));
        // New format uses data-theme="name-light" and data-theme="name-dark"
        assert!(css.contains("[data-theme=\"ocean-light\"]"));
        assert!(css.contains("[data-theme=\"ocean-dark\"]"));
        assert!(css.contains("--color-primary: #0ea5e9"));
        assert!(css.contains("--radius-md: 8px"));
        // Should include all default color tokens
        assert!(css.contains("--color-foreground:"));
        assert!(css.contains("--color-muted:"));
        assert!(css.contains("--color-border:"));
    }

    /// Skin-axis emission parity anchor.
    ///
    /// This fixture mirrors `packages/almadar-ui/test/themeTokens.skin-axes.test.ts`
    /// "combined-axis fixture (round-trip parity anchor)". The Rust output and
    /// the JS runtime mirror's output MUST produce the same CSS-variable set
    /// for the same input. If this Rust test passes AND the TS test passes,
    /// the byte-identical contract documented in
    /// `packages/almadar-ui/context/themeTokens.ts:11` holds.
    #[test]
    fn test_emit_skin_axes_parity() {
        let mut spacing = SpacingScale {
            space0: None,
            space1: None,
            space2: None,
            space3: Some("12px".to_string()),
            space4: None,
            space5: None,
            space6: Some("24px".to_string()),
            space7: None,
            space8: None,
            space9: None,
            space10: None,
            space11: None,
            space12: None,
        };
        let density = DensityTokens {
            spacing: Some(spacing.clone()),
            button_height_sm: None,
            button_height_md: Some("36px".to_string()),
            button_height_lg: None,
            input_height_sm: None,
            input_height_md: None,
            input_height_lg: None,
            row_height_compact: None,
            row_height_normal: None,
            row_height_spacious: None,
            card_padding_sm: None,
            card_padding_md: None,
            card_padding_lg: None,
            dialog_padding: None,
            section_gap: None,
        };
        // keep spacing referenced
        let _ = &mut spacing;

        let scale = TypeScale {
            xs: None,
            sm: None,
            base: Some(TypeScaleEntry {
                size: "16px".to_string(),
                line_height: "24px".to_string(),
            }),
            lg: None,
            xl: None,
            two_xl: None,
            three_xl: None,
            four_xl: None,
            display_1: None,
            display_2: None,
        };
        let intents = TypeIntentMap {
            heading_major: None,
            heading_minor: None,
            body_emphasis: None,
            body_default: Some(TypeIntent {
                slot: TypeSlot::Body,
                size: TypeSizeKey::Base,
                weight: TypeWeight::Normal,
            }),
            body_quiet: None,
            caption: None,
            numeric: None,
        };
        let type_scale = TypeScaleTokens {
            display_family: None,
            body_family: Some("\"Inter\", sans-serif".to_string()),
            mono_family: None,
            scale: Some(scale),
            intents: Some(intents),
            ..Default::default()
        };

        let durations = MotionDurationPalette {
            instant: None,
            fast: None,
            normal: Some("200ms".to_string()),
            slow: None,
            dramatic: None,
        };
        let motion_intents = MotionIntentMap {
            enter: None,
            exit: None,
            hover: Some(MotionIntent {
                duration: MotionDurationKey::Fast,
                easing: MotionEasingKey::Standard,
            }),
            press: None,
            expand: None,
            transition: None,
        };
        let motion = MotionTokens {
            durations: Some(durations),
            easings: None,
            intents: Some(motion_intents),
            shapes: None,
            entry: None,
            busy_delay: None,
            awaiting_skeleton: None,
        };

        let iconography = IconographyTokens {
            family: Some(IconFamily::Lucide),
            stroke_width: None,
            default_size: None,
        };

        let elevation = ElevationTokens {
            card_elevation: Some("var(--shadow-sm)".to_string()),
            popover_elevation: None,
            dialog_elevation: None,
            toast_elevation: None,
            ..Default::default()
        };

        let geometry = GeometryTokens {
            radius_container: Some("8px".to_string()),
            radius_interactive: None,
            radius_pill: None,
            border_hairline: Some("1px".to_string()),
            border_standard: None,
            border_heavy: None,
            ..Default::default()
        };

        let tokens = ThemeTokens {
            color: None,
            colors: None,
            radii: None,
            spacing: None,
            typography: None,
            shadows: None,
            density: Some(density),
            type_scale: Some(type_scale),
            motion: Some(motion),
            interaction: None,
            iconography: Some(iconography),
            elevation: Some(elevation),
            geometry: Some(geometry),
            illustration: None,
            diagram: None,
            scene: None,
            surface: None,
        };

        // Use emit_skin_axes directly so we're not coupled to color/shadow defaults.
        let out = emit_skin_axes(&tokens, "");

        // Same expected set as packages/almadar-ui/test/themeTokens.skin-axes.test.ts.
        let expected_lines: &[&str] = &[
            "--space-3: 12px;",
            "--space-6: 24px;",
            "--button-height-md: 36px;",
            "--font-family-body: \"Inter\", sans-serif;",
            "--text-base: 16px;",
            "--leading-base: 24px;",
            "--intent-body-default-size: var(--text-base);",
            "--intent-body-default-weight: var(--font-weight-normal);",
            "--intent-body-default-leading: var(--leading-base);",
            "--duration-normal: 200ms;",
            "--intent-hover-duration: var(--duration-fast);",
            "--intent-hover-easing: var(--easing-standard);",
            "--icon-family: lucide;",
            "--elevation-card: var(--shadow-sm);",
            "--radius-container: 8px;",
            "--border-hairline: 1px;",
        ];
        for line in expected_lines {
            assert!(
                out.contains(line),
                "Rust skin-axis output missing expected line `{}`. Full output:\n{}",
                line,
                out
            );
        }
    }

    fn range_fixture() -> ThemeTokens {
        let json = serde_json::json!({
            "typeScale": {
                "displayFamily": "\"Limelight\", serif",
                "fontImport": "https://fonts.googleapis.com/css2?family=Limelight&display=swap",
                "displayFile": "https://fonts.test/Limelight-Regular.ttf",
                "bodyFile": "https://fonts.test/JosefinSans.ttf",
                "headingWeight": "400",
                "headingTransform": "uppercase",
                "headingTracking": "0.2em",
                "headingStyle": "italic",
                "headingShadow": "0 0 6px currentColor"
            },
            "geometry": {
                "cornerShape": "bevel",
                "cornerShapePill": "round",
                "cornerShapeInteractive": "round",
                "borderStyle": "double",
                "borderStyleInteractive": "outset"
            },
            "elevation": {
                "interactiveElevation": "2px 2px 0 #000",
                "pressedElevation": "inset 2px 2px 0 #000"
            },
            "surface": {
                "backdrop": "blur(18px) saturate(1.6)",
                "cardImage": "linear-gradient(#fff6, #fff0)",
                "pageImage": "radial-gradient(#0002 1px, transparent 1px)",
                "pageImageSize": "8px 8px"
            }
        });
        from_json_value(&json).expect("range fixture deserializes")
    }

    /// The served stylesheet and the runtime var map (`css_axes`) say the same thing: every skin
    /// var the stylesheet writes for an installed preset is in the runtime map with the same value, and the reverse.
    #[test]
    fn every_installed_preset_writes_the_same_skin_vars_as_the_runtime_map() {
        let mut drift = Vec::new();
        for def in crate::theme::ThemePresets::installed().definitions() {
            let css = emit_skin_axes(&def.tokens, "");
            let written: std::collections::BTreeMap<String, String> = css
                .lines()
                .filter_map(|l| l.trim().strip_suffix(';'))
                .filter_map(|l| l.split_once(": "))
                .filter(|(k, _)| k.starts_with("--"))
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect();
            let mut vars = crate::theme::CssVars::default();
            let tk = &def.tokens;
            crate::theme::css_axes::density(tk.density.as_ref(), &mut vars);
            crate::theme::css_axes::type_scale(tk.type_scale.as_ref(), &mut vars);
            crate::theme::css_axes::motion(tk.motion.as_ref(), &mut vars);
            crate::theme::css_axes::iconography(tk.iconography.as_ref(), &mut vars);
            crate::theme::css_axes::elevation(tk.elevation.as_ref(), &mut vars);
            crate::theme::css_axes::geometry(tk.geometry.as_ref(), &mut vars);
            crate::theme::css_axes::surface(tk.surface.as_ref(), &mut vars);
            crate::theme::css_axes::diagram(tk.diagram.as_ref(), &mut vars);
            crate::theme::css_axes::scene(tk.scene.as_ref(), &mut vars);
            let runtime: std::collections::BTreeMap<String, String> = vars.into_iter().collect();
            for (k, v) in &written {
                if runtime.get(k) != Some(v) {
                    drift.push(format!(
                        "{}: stylesheet {k}={v} runtime {:?}",
                        def.name,
                        runtime.get(k)
                    ));
                }
            }
            for (k, v) in &runtime {
                if !written.contains_key(k) {
                    drift.push(format!("{}: runtime only {k}={v}", def.name));
                }
            }
        }
        assert!(
            drift.is_empty(),
            "{} drifts (never truncated):\n{}",
            drift.len(),
            drift.join("\n")
        );
    }

    /// Twin of `packages/almadar-ui/test/themeTokens.range-axes.test.ts`.
    #[test]
    fn range_axes_emit_the_same_vars_as_the_runtime_mirror() {
        let css = emit_skin_axes(&range_fixture(), "");
        for line in [
            "--font-family-display: \"Limelight\", serif;",
            "--font-file-display: https://fonts.test/Limelight-Regular.ttf;",
            "--font-file-body: https://fonts.test/JosefinSans.ttf;",
            "--heading-weight: 400;",
            "--heading-transform: uppercase;",
            "--heading-tracking: 0.2em;",
            "--heading-style: italic;",
            "--heading-shadow: 0 0 6px currentColor;",
            "--corner-shape: bevel;",
            "--corner-shape-pill: round;",
            "--corner-shape-interactive: round;",
            "--border-style: double;",
            "--border-style-interactive: outset;",
            "--elevation-interactive: 2px 2px 0 #000;",
            "--elevation-pressed: inset 2px 2px 0 #000;",
            "--surface-backdrop: blur(18px) saturate(1.6);",
            "--surface-card-image: linear-gradient(#fff6, #fff0);",
            "--surface-page-image: radial-gradient(#0002 1px, transparent 1px);",
            "--surface-page-image-size: 8px 8px;",
        ] {
            assert!(css.contains(line), "missing `{line}` in:\n{css}");
        }
        assert!(!css.contains("fontImport") && !css.contains("--font-import"));
        assert!(
            !css.contains("--font-file-mono"),
            "control: no mono file, no var"
        );
    }

    #[test]
    fn range_axes_control_theme_without_them_emits_none() {
        let css = emit_skin_axes(&create_test_theme().tokens, "");
        for needle in [
            "--heading-",
            "--corner-shape",
            "--border-style",
            "--surface-",
            "--elevation-interactive",
        ] {
            assert!(!css.contains(needle), "unexpected `{needle}`");
        }
    }

    #[test]
    fn range_axes_font_imports_are_collected_deduplicated_and_kept_out_of_theme_css() {
        let mut theme = create_test_theme();
        theme.tokens = range_fixture();
        let dark = theme.variants.as_mut().unwrap().get_mut("dark").unwrap();
        dark.type_scale = theme.tokens.type_scale.clone();
        let url = "https://fonts.googleapis.com/css2?family=Limelight&display=swap";
        assert_eq!(
            theme_font_imports(std::slice::from_ref(&theme)),
            vec![url.to_string()]
        );
        assert!(!generate_theme_css(&theme).contains("@import"));
        assert!(theme_font_imports(&[create_test_theme()]).is_empty());
    }

    #[test]
    fn range_axes_font_files_are_collected_across_variants_deduplicated_and_sorted() {
        let mut theme = create_test_theme();
        theme.tokens = range_fixture();
        let dark = theme.variants.as_mut().unwrap().get_mut("dark").unwrap();
        let mut dark_scale = theme.tokens.type_scale.clone().unwrap();
        dark_scale.mono_file = Some("https://fonts.test/Mono.ttf".into());
        dark.type_scale = Some(dark_scale);
        assert_eq!(
            theme_font_files(std::slice::from_ref(&theme)),
            [
                "https://fonts.test/JosefinSans.ttf",
                "https://fonts.test/Limelight-Regular.ttf",
                "https://fonts.test/Mono.ttf",
            ]
        );
        assert!(theme_font_files(&[create_test_theme()]).is_empty(), "control: a theme naming no file bundles none");
    }

    #[test]
    fn range_axes_dark_variant_surface_replaces_base() {
        let base = range_fixture();
        let mut dark = create_test_theme()
            .variants
            .unwrap()
            .remove("dark")
            .unwrap();
        dark.surface = from_json_value(&(serde_json::json!({ "backdrop": "blur(4px)" }))).unwrap();
        let css = tokens::emit_skin_axes_dark(&base, Some(&dark), "");
        assert!(css.contains("--surface-backdrop: blur(4px);"));
        assert!(!css.contains("--surface-page-image"));
    }

    fn diagram_fixture() -> ThemeTokens {
        from_json_value(&(serde_json::json!({
            "diagram": {
                "strokeThin": "1px", "strokeNormal": "2px", "strokeBold": "4px",
                "lineCap": "square", "lineJoin": "miter", "dash": "8 4", "dot": "1 4",
                "fillStyle": "outline", "fillOpacity": "0.25", "roughness": "1.5", "glow": "6",
                "shadow": "2px 2px 0 #000", "marker": "open", "labelFont": "mono",
                "labelSize": "sm", "labelWeight": "600", "labelCase": "uppercase", "corner": "0px"
            },
            "scene": {
                "materialRoughness": "0.8", "materialMetalness": "0.1", "materialFlat": "1",
                "materialOutline": "2", "lightAmbient": "0.6", "lightKey": "1.2",
                "lightKeyColor": "#fff4e0", "fog": "0.2"
            },
            "surface": { "diagram": "var(--color-card)" }
        })))
        .unwrap()
    }

    #[test]
    fn diagram_axes_emit_the_same_vars_as_the_runtime_mirror() {
        let css = emit_skin_axes(&diagram_fixture(), "");
        for line in [
            "--diagram-stroke-thin: 1px;",
            "--diagram-stroke-normal: 2px;",
            "--diagram-stroke-bold: 4px;",
            "--diagram-line-cap: square;",
            "--diagram-line-join: miter;",
            "--diagram-dash: 8 4;",
            "--diagram-dot: 1 4;",
            "--diagram-fill-style: outline;",
            "--diagram-fill-opacity: 0.25;",
            "--diagram-roughness: 1.5;",
            "--diagram-glow: 6;",
            "--diagram-shadow: 2px 2px 0 #000;",
            "--diagram-marker: open;",
            "--diagram-label-font: mono;",
            "--diagram-label-size: sm;",
            "--diagram-label-weight: 600;",
            "--diagram-label-case: uppercase;",
            "--diagram-corner: 0px;",
            "--material-roughness: 0.8;",
            "--material-metalness: 0.1;",
            "--material-flat: 1;",
            "--material-outline: 2;",
            "--light-ambient: 0.6;",
            "--light-key: 1.2;",
            "--light-key-color: #fff4e0;",
            "--scene-fog: 0.2;",
            "--surface-diagram: var(--color-card);",
        ] {
            assert!(css.contains(line), "missing `{line}` in:\n{css}");
        }
    }

    #[test]
    fn diagram_axes_control_theme_without_them_emits_none() {
        let css = emit_skin_axes(&create_test_theme().tokens, "");
        for needle in [
            "--diagram-",
            "--material-",
            "--light-",
            "--scene-fog",
            "--surface-diagram",
        ] {
            assert!(!css.contains(needle), "unexpected `{needle}`");
        }
    }

    #[test]
    fn diagram_axes_partial_axis_emits_only_its_keys() {
        let tokens: ThemeTokens =
            from_json_value(&(serde_json::json!({ "diagram": { "glow": "8" } }))).unwrap();
        let css = emit_skin_axes(&tokens, "");
        assert!(css.contains("--diagram-glow: 8;"));
        assert!(!css.contains("--diagram-stroke"));
    }

    #[test]
    fn diagram_axes_dark_variant_replaces_the_whole_axis() {
        let base = diagram_fixture();
        let mut dark = create_test_theme()
            .variants
            .unwrap()
            .remove("dark")
            .unwrap();
        dark.diagram = from_json_value(&(serde_json::json!({ "glow": "10" }))).unwrap();
        dark.scene = from_json_value(&(serde_json::json!({ "lightAmbient": "0.3" }))).unwrap();
        let css = tokens::emit_skin_axes_dark(&base, Some(&dark), "");
        assert!(css.contains("--diagram-glow: 10;"));
        assert!(!css.contains("--diagram-stroke-normal"));
        assert!(css.contains("--light-ambient: 0.3;"));
        assert!(!css.contains("--material-roughness"));
        assert!(css.contains("--surface-diagram: var(--color-card);"));
    }

    #[test]
    fn diagram_axes_reject_an_unknown_line_cap() {
        let bad: Result<ThemeTokens, _> =
            from_json_value(&(serde_json::json!({ "diagram": { "lineCap": "wavy" } })));
        assert!(bad.is_err());
    }

    #[test]
    fn a_default_theme_key_sets_the_default_and_its_mode() {
        let mut theme = create_test_theme();
        theme.display_name = Some("Ocean's \"Deep\"".to_string());
        let (themes, default, mode) =
            client_themes(std::slice::from_ref(&theme), Some("ocean-dark"));
        assert_eq!(default.as_deref(), Some("ocean"));
        assert_eq!(mode, "dark");
        assert_eq!(themes[0].display_name, "Ocean's \"Deep\"");
    }

    #[test]
    fn without_a_default_key_the_first_theme_is_the_default_in_light_mode() {
        let (themes, default, mode) = client_themes(&[create_test_theme()], None);
        assert_eq!((default.as_deref(), mode), (Some("ocean"), "light"));
        assert_eq!(themes[0].display_name, "Ocean");
    }

    #[test]
    fn a_dark_only_preset_reports_no_light_mode_and_no_themes_mean_no_default() {
        let mut theme = create_test_theme();
        theme.tokens = from_json_value(&(serde_json::json!({}))).unwrap();
        let (themes, _, _) = client_themes(&[theme], Some("ocean-dark"));
        assert!(!themes[0].has_light_mode && themes[0].has_dark_mode);
        assert_eq!(client_themes(&[], None).1, None);
    }

    /// Twin of the `motion shapes` case in `themeTokens.range-axes.test.ts`.
    #[test]
    fn motion_shapes_emit_the_surface_transform_endpoints() {
        let tokens: ThemeTokens = from_json_value(&(serde_json::json!({
            "motion": { "shapes": { "modalEnter": "scale(0.9)", "pageEnter": "none", "toastEnter": "translateX(24px)" } }
        })))
        .unwrap();
        let css = emit_skin_axes(&tokens, "");
        assert!(css.contains("--motion-modal-enter-from-transform: scale(0.9);"));
        assert!(css.contains("--motion-toast-enter-from-transform: translateX(24px);"));
        assert!(css.contains("--motion-page-enter-from-transform: none;"));
        assert!(
            !css.contains("--motion-popover"),
            "control: unset shapes emit nothing"
        );
    }
    // G-ORBITAL-CORE-304: every declared token reaches the served stylesheet, `spacing` included.
    #[test]
    fn a_themes_spacing_tokens_reach_the_served_stylesheet_in_both_modes() {
        let mut theme = create_test_theme();
        theme.tokens.spacing = Some(crate::schema::ThemeMap::from_iter([("1".to_string(), "2px".to_string())]));
        let css = generate_theme_css(&theme);
        assert_eq!(css.matches("--space-1: 2px;").count(), 2, "light and dark: {css}");
    }

    #[test]
    fn a_dark_variant_spacing_replaces_the_base_spacing_in_dark_mode_only() {
        let mut theme = create_test_theme();
        theme.tokens.spacing = Some(crate::schema::ThemeMap::from_iter([("1".to_string(), "2px".to_string())]));
        theme.variants.as_mut().unwrap().get_mut("dark").unwrap().spacing = Some(crate::schema::ThemeMap::from_iter([("1".to_string(), "3px".to_string())]));
        let css = generate_theme_css(&theme);
        let (light, dark) = css.split_once("DARK MODE").unwrap();
        assert!(light.contains("--space-1: 2px;") && !light.contains("--space-1: 3px;"), "{light}");
        assert!(dark.contains("--space-1: 3px;") && !dark.contains("--space-1: 2px;"), "{dark}");
    }

    #[test]
    fn control_a_theme_declaring_no_spacing_emits_no_space_variable() {
        assert!(!generate_theme_css(&create_test_theme()).contains("--space-"));
    }

    fn typography_of(pairs: &[(&str, &str)]) -> crate::schema::ThemeMap {
        crate::schema::ThemeMap::from_iter(pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())))
    }

    #[test]
    fn a_themes_motion_and_interaction_axes_replace_the_defaults_and_add_their_own() {
        let mut theme = create_test_theme();
        theme.tokens.motion = Some(
            crate::json_value::from_json_value(&serde_json::json!({ "durations": { "fast": "140ms" } })).unwrap(),
        );
        theme.tokens.interaction = Some(
            crate::json_value::from_json_value(&serde_json::json!({
                "hoverTranslateY": "0",
                "activeScale": "0.94",
                "focusRingWidth": "3px",
                "focusRingColor": "#2e27a6",
                "iconColor": "#112233"
            }))
            .unwrap(),
        );
        theme.variants.as_mut().unwrap().get_mut("dark").unwrap().interaction = Some(
            crate::json_value::from_json_value(&serde_json::json!({ "focusRingColor": "#ffe45c" })).unwrap(),
        );
        let css = generate_theme_css(&theme);
        let (light, dark) = css.split_once("DARK MODE").unwrap();
        for line in [
            "--transition-fast: 140ms;",
            "--hover-translate-y: 0;",
            "--active-scale: 0.94;",
            "--focus-ring-width: 3px;",
            "--focus-ring-color: #2e27a6;",
            "--icon-color: #112233;",
            "--transition-slow: 300ms;",
            "--hover-scale: 1.02;",
        ] {
            assert!(light.contains(line), "{line}\n{light}");
        }
        assert!(!light.contains("--transition-fast: 100ms;") && !light.contains("--hover-translate-y: -2px;"), "{light}");
        assert!(dark.contains("--focus-ring-color: #ffe45c;") && !dark.contains("#2e27a6"), "{dark}");
        assert!(dark.contains("--hover-translate-y: -2px;") && dark.contains("--icon-color: currentColor;"), "{dark}");
        assert!(dark.contains("--transition-fast: 140ms;"), "{dark}");
    }

    #[test]
    fn control_a_typography_key_a_typed_axis_owns_is_not_served() {
        let mut theme = create_test_theme();
        theme.tokens.typography = Some(typography_of(&[("transition-fast", "140ms"), ("hover-scale", "1.57")]));
        let css = generate_theme_css(&theme);
        assert!(css.contains("--transition-fast: 100ms;") && css.contains("--hover-scale: 1.02;"), "{css}");
        assert!(!css.contains("140ms") && !css.contains("1.57"), "{css}");
    }

    #[test]
    fn control_a_theme_declaring_no_typography_keeps_every_default_and_adds_no_focus_ring_color() {
        let css = generate_theme_css(&create_test_theme());
        assert!(css.contains("--transition-fast: 100ms;") && css.contains("--hover-translate-y: -2px;"));
        assert!(!css.contains("--focus-ring-color"));
    }

    fn group_block(css: &str, group: AxisVarGroup) -> &str {
        let header = match group {
            AxisVarGroup::Transition => "/* Transitions */",
            AxisVarGroup::Transform => "/* Transforms */",
            AxisVarGroup::Focus => "/* Focus */",
            AxisVarGroup::Icon => "/* Icon */",
        };
        let (_, rest) = css.split_once(header).unwrap();
        rest.split_once("\n\n").unwrap().0
    }

    #[test]
    fn every_axis_owned_var_is_emitted_in_its_group() {
        let motion: MotionTokens = from_json_value(&serde_json::json!({
            "durations": { "fast": "11ms", "normal": "12ms", "slow": "13ms" },
            "easings": { "standard": "linear" }
        }))
        .unwrap();
        let interaction: crate::schema::InteractionTokens = from_json_value(&serde_json::json!({
            "hoverScale": "1.11",
            "hoverTranslateX": "14px",
            "hoverTranslateY": "15px",
            "activeScale": "0.91",
            "activeTranslateY": "16px",
            "focusRingWidth": "17px",
            "focusRingOffset": "18px",
            "focusRingColor": "#010203",
            "iconColor": "#040506"
        }))
        .unwrap();
        let mut theme = create_test_theme();
        theme.tokens.motion = Some(motion.clone());
        theme.tokens.interaction = Some(interaction.clone());
        let css = generate_theme_css(&theme);
        for var in AXIS_OWNED_VARS {
            let value = (var.value)(Some(&motion), Some(&interaction)).unwrap();
            let line = format!("--{}: {};", var.name, value);
            assert!(group_block(&css, var.group).contains(&line), "{line}\n{css}");
        }
        assert!(group_block(&css, AxisVarGroup::Icon).contains("--icon-stroke-width: 2;"), "{css}");
    }

    #[test]
    fn control_an_undeclared_axis_emits_the_defaults() {
        let css = generate_theme_css(&create_test_theme());
        let defaults = super::defaults::get_default_tokens();
        for var in AXIS_OWNED_VARS {
            let block = group_block(&css, var.group);
            match defaults.get(var.name) {
                Some(value) => assert!(block.contains(&format!("--{}: {};", var.name, value)), "{}\n{css}", var.name),
                None => assert!(!block.contains(&format!("--{}:", var.name)), "{}\n{css}", var.name),
            }
        }
    }
}
