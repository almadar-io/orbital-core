#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::defaults::{get_default_colors_dark, get_default_colors_light, get_default_radii};
use super::emitters::{emit_axes, SkinAxes};
use crate::schema::{InteractionTokens, MotionTokens, ThemeMap, ThemeTokens, ThemeVariant};
use std::collections::BTreeMap;

/// The base tokens' skin axes as stylesheet lines.
pub(crate) fn emit_skin_axes(tokens: &ThemeTokens, indent: &str) -> String {
    emit_axes(
        SkinAxes {
            density: tokens.density.as_ref(),
            type_scale: tokens.type_scale.as_ref(),
            motion: tokens.motion.as_ref(),
            iconography: tokens.iconography.as_ref(),
            elevation: tokens.elevation.as_ref(),
            geometry: tokens.geometry.as_ref(),
            surface: tokens.surface.as_ref(),
            diagram: tokens.diagram.as_ref(),
            scene: tokens.scene.as_ref(),
        },
        indent,
    )
}

/// Each axis from the dark variant when it declares one, else from the base: pick the right Option for each axis: prefer dark_variant.<axis> if Some, else base_tokens.<axis>.
/// Matches the same category-level cascade used for colors / shadows in this file.
pub(crate) fn emit_skin_axes_dark(
    base_tokens: &ThemeTokens,
    dark_variant: Option<&ThemeVariant>,
    indent: &str,
) -> String {
    let dark = dark_variant;
    emit_axes(
        SkinAxes {
            density: dark
                .and_then(|v| v.density.as_ref())
                .or(base_tokens.density.as_ref()),
            type_scale: dark
                .and_then(|v| v.type_scale.as_ref())
                .or(base_tokens.type_scale.as_ref()),
            motion: dark
                .and_then(|v| v.motion.as_ref())
                .or(base_tokens.motion.as_ref()),
            iconography: dark
                .and_then(|v| v.iconography.as_ref())
                .or(base_tokens.iconography.as_ref()),
            elevation: dark
                .and_then(|v| v.elevation.as_ref())
                .or(base_tokens.elevation.as_ref()),
            geometry: dark
                .and_then(|v| v.geometry.as_ref())
                .or(base_tokens.geometry.as_ref()),
            surface: dark
                .and_then(|v| v.surface.as_ref())
                .or(base_tokens.surface.as_ref()),
            diagram: dark
                .and_then(|v| v.diagram.as_ref())
                .or(base_tokens.diagram.as_ref()),
            scene: dark
                .and_then(|v| v.scene.as_ref())
                .or(base_tokens.scene.as_ref()),
        },
        indent,
    )
}

/// A theme's `spacing` tokens as `--space-<key>` lines.
fn emit_spacing(spacing: Option<&crate::collections::IndexMap<String, String>>, indent: &str) -> String {
    let mut css = format!("{indent}/* Spacing */\n");
    for (key, value) in spacing.into_iter().flatten() {
        css.push_str(&format!("{indent}--space-{key}: {value};\n"));
    }
    css.push('\n');
    css
}

/// Where one stylesheet block reads its transition, interaction and icon values: the typed `motion` and
/// `interaction` axes, and `typography` for the keys no axis owns.
struct GroupSource<'a> {
    typography: Option<&'a ThemeMap>,
    motion: Option<&'a MotionTokens>,
    interaction: Option<&'a InteractionTokens>,
}

impl<'a> GroupSource<'a> {
    fn value(&self, key: &str) -> Option<&'a str> {
        let motion = self.motion;
        let interaction = self.interaction;
        match key {
            "transition-fast" => motion?.durations.as_ref()?.fast.as_deref(),
            "transition-normal" => motion?.durations.as_ref()?.normal.as_deref(),
            "transition-slow" => motion?.durations.as_ref()?.slow.as_deref(),
            "transition-timing" => motion?.easings.as_ref()?.standard.as_deref(),
            "hover-scale" => interaction?.hover_scale.as_deref(),
            "hover-translate-x" => interaction?.hover_translate_x.as_deref(),
            "hover-translate-y" => interaction?.hover_translate_y.as_deref(),
            "active-scale" => interaction?.active_scale.as_deref(),
            "active-translate-y" => interaction?.active_translate_y.as_deref(),
            "focus-ring-width" => interaction?.focus_ring_width.as_deref(),
            "focus-ring-offset" => interaction?.focus_ring_offset.as_deref(),
            "focus-ring-color" => interaction?.focus_ring_color.as_deref(),
            "icon-color" => interaction?.icon_color.as_deref(),
            _ => self.typography?.get(key).map(|v| v.as_str()),
        }
    }
}

/// One default group (`transition-`, `hover-`/`active-`, `focus-`, `icon-`): each default, replaced by the
/// declared value of that name, then `focus-ring-color`, which has no default, when declared.
fn emit_group(
    source: &GroupSource<'_>,
    defaults: &BTreeMap<&str, &str>,
    prefixes: &[&str],
    indent: &str,
) -> String {
    let in_group = |key: &str| prefixes.iter().any(|p| key.starts_with(p));
    let mut css = String::new();
    for (key, default_value) in defaults {
        if in_group(key) {
            let value = source.value(key).unwrap_or(default_value);
            css.push_str(&format!("{}--{}: {};\n", indent, key, value));
        }
    }
    if in_group("focus-ring-color") {
        if let Some(value) = source.value("focus-ring-color") {
            css.push_str(&format!("{}--focus-ring-color: {};\n", indent, value));
        }
    }
    css
}

/// Generate CSS custom properties from theme tokens with defaults for missing values
pub(crate) fn generate_tokens_css(
    tokens: &ThemeTokens,
    indent: &str,
    defaults: &BTreeMap<&str, &str>,
    _is_dark: bool,
) -> String {
    let mut css = String::new();
    let source = GroupSource {
        typography: tokens.typography.as_ref(),
        motion: tokens.motion.as_ref(),
        interaction: tokens.interaction.as_ref(),
    };

    // Colors - merge schema tokens with required defaults
    css.push_str(&format!("{}/* Colors */\n", indent));

    let default_colors = get_default_colors_light();
    let colors = tokens.colors.as_ref();

    for (key, default_value) in &default_colors {
        let value = colors
            .and_then(|c| c.get(*key))
            .map(|v| v.as_str())
            .unwrap_or(default_value);
        css.push_str(&format!("{}--color-{}: {};\n", indent, key, value));
    }

    // Also include any custom colors from schema not in defaults
    if let Some(schema_colors) = colors {
        for (key, value) in schema_colors {
            if !default_colors.contains_key(key.as_str()) {
                css.push_str(&format!("{}--color-{}: {};\n", indent, key, value));
            }
        }
    }
    css.push('\n');

    // Border Radius
    css.push_str(&format!("{}/* Border Radius */\n", indent));
    let default_radii = get_default_radii();
    let radii = tokens.radii.as_ref();

    for (key, default_value) in &default_radii {
        let value = radii
            .and_then(|r| r.get(*key))
            .map(|v| v.as_str())
            .unwrap_or(default_value);
        css.push_str(&format!("{}--radius-{}: {};\n", indent, key, value));
    }
    if let Some(schema_radii) = radii {
        for (key, value) in schema_radii {
            if !default_radii.contains_key(key.as_str()) {
                css.push_str(&format!("{}--radius-{}: {};\n", indent, key, value));
            }
        }
    }
    css.push('\n');

    css.push_str(&emit_spacing(tokens.spacing.as_ref(), indent));

    // Border width
    css.push_str(&format!("{}/* Border Width */\n", indent));
    for (key, default_value) in defaults {
        if key.starts_with("border-width") {
            css.push_str(&format!("{}--{}: {};\n", indent, key, default_value));
        }
    }
    css.push('\n');

    // Typography
    css.push_str(&format!("{}/* Typography */\n", indent));
    for (key, default_value) in defaults {
        if key.starts_with("font-") || key.starts_with("letter-") || key.starts_with("line-") {
            let value = tokens
                .typography
                .as_ref()
                .and_then(|t| t.get(*key))
                .map(|v| v.as_str())
                .unwrap_or(default_value);
            css.push_str(&format!("{}--{}: {};\n", indent, key, value));
        }
    }
    css.push('\n');

    // Shadows
    css.push_str(&format!("{}/* Shadows */\n", indent));
    for (key, default_value) in defaults {
        if key.starts_with("shadow-") {
            // Check if schema provides this shadow (without "shadow-" prefix in schema)
            let schema_key = key.strip_prefix("shadow-").unwrap_or(key);
            let value = tokens
                .shadows
                .as_ref()
                .and_then(|s| s.get(schema_key))
                .map(|v| v.as_str())
                .unwrap_or(default_value);
            css.push_str(&format!("{}--{}: {};\n", indent, key, value));
        }
    }
    css.push('\n');

    // Transitions
    css.push_str(&format!("{}/* Transitions */\n", indent));
    css.push_str(&emit_group(&source, defaults, &["transition-"], indent));
    css.push('\n');

    // Transforms (hover/active states)
    css.push_str(&format!("{}/* Transforms */\n", indent));
    css.push_str(&emit_group(&source, defaults, &["hover-", "active-"], indent));
    css.push('\n');

    // Focus
    css.push_str(&format!("{}/* Focus */\n", indent));
    css.push_str(&emit_group(&source, defaults, &["focus-"], indent));
    css.push('\n');

    // Icon
    css.push_str(&format!("{}/* Icon */\n", indent));
    css.push_str(&emit_group(&source, defaults, &["icon-"], indent));
    css.push('\n');

    // Skin axes (Layer 1 — density / type / motion / iconography / elevation / geometry)
    css.push_str(&emit_skin_axes(tokens, indent));

    css
}

/// Generate CSS for dark mode - complete set of variables
pub(crate) fn generate_tokens_css_dark(
    base_tokens: &ThemeTokens,
    dark_variant: Option<&ThemeVariant>,
    indent: &str,
    defaults: &BTreeMap<&str, &str>,
) -> String {
    let mut css = String::new();
    let dark_source = GroupSource {
        typography: dark_variant
            .and_then(|v| v.typography.as_ref())
            .or(base_tokens.typography.as_ref()),
        motion: dark_variant
            .and_then(|v| v.motion.as_ref())
            .or(base_tokens.motion.as_ref()),
        interaction: dark_variant
            .and_then(|v| v.interaction.as_ref())
            .or(base_tokens.interaction.as_ref()),
    };

    // Colors - start with dark mode defaults, overlay schema dark variant, then any base schema colors
    css.push_str(&format!("{}/* Colors */\n", indent));
    let dark_defaults = get_default_colors_dark();
    let dark_colors = dark_variant.and_then(|v| v.colors.as_ref());
    let _base_colors = base_tokens.colors.as_ref();

    for (key, default_value) in &dark_defaults {
        // Priority: dark variant > dark defaults
        let value = dark_colors
            .and_then(|c| c.get(*key))
            .map(|v| v.as_str())
            .unwrap_or(default_value);
        css.push_str(&format!("{}--color-{}: {};\n", indent, key, value));
    }

    // Also include any custom colors from dark variant not in defaults
    if let Some(colors) = dark_colors {
        for (key, value) in colors {
            if !dark_defaults.contains_key(key.as_str()) {
                css.push_str(&format!("{}--color-{}: {};\n", indent, key, value));
            }
        }
    }
    css.push('\n');

    // Border Radius - same as light mode (from base tokens)
    css.push_str(&format!("{}/* Border Radius */\n", indent));
    let default_radii = get_default_radii();
    let radii = base_tokens.radii.as_ref();

    for (key, default_value) in &default_radii {
        let value = radii
            .and_then(|r| r.get(*key))
            .map(|v| v.as_str())
            .unwrap_or(default_value);
        css.push_str(&format!("{}--radius-{}: {};\n", indent, key, value));
    }
    if let Some(schema_radii) = radii {
        for (key, value) in schema_radii {
            if !default_radii.contains_key(key.as_str()) {
                css.push_str(&format!("{}--radius-{}: {};\n", indent, key, value));
            }
        }
    }
    css.push('\n');

    css.push_str(&emit_spacing(dark_variant.and_then(|v| v.spacing.as_ref()).or(base_tokens.spacing.as_ref()), indent));

    // Border width
    css.push_str(&format!("{}/* Border Width */\n", indent));
    for (key, default_value) in defaults {
        if key.starts_with("border-width") {
            css.push_str(&format!("{}--{}: {};\n", indent, key, default_value));
        }
    }
    css.push('\n');

    // Typography - same as light mode
    css.push_str(&format!("{}/* Typography */\n", indent));
    for (key, default_value) in defaults {
        if key.starts_with("font-") || key.starts_with("letter-") || key.starts_with("line-") {
            let value = base_tokens
                .typography
                .as_ref()
                .and_then(|t| t.get(*key))
                .map(|v| v.as_str())
                .unwrap_or(default_value);
            css.push_str(&format!("{}--{}: {};\n", indent, key, value));
        }
    }
    css.push('\n');

    // Shadows - may be different in dark mode
    css.push_str(&format!("{}/* Shadows */\n", indent));
    let dark_shadows = dark_variant.and_then(|v| v.shadows.as_ref());
    for (key, default_value) in defaults {
        if key.starts_with("shadow-") {
            let schema_key = key.strip_prefix("shadow-").unwrap_or(key);
            // Check dark variant first, then base tokens, then defaults
            let value = dark_shadows
                .and_then(|s| s.get(schema_key))
                .or_else(|| base_tokens.shadows.as_ref().and_then(|s| s.get(schema_key)))
                .map(|v| v.as_str())
                .unwrap_or(default_value);
            css.push_str(&format!("{}--{}: {};\n", indent, key, value));
        }
    }
    css.push('\n');

    // Transitions - same as light mode
    css.push_str(&format!("{}/* Transitions */\n", indent));
    css.push_str(&emit_group(&dark_source, defaults, &["transition-"], indent));
    css.push('\n');

    // Transforms - same as light mode
    css.push_str(&format!("{}/* Transforms */\n", indent));
    css.push_str(&emit_group(&dark_source, defaults, &["hover-", "active-"], indent));
    css.push('\n');

    // Focus - same as light mode
    css.push_str(&format!("{}/* Focus */\n", indent));
    css.push_str(&emit_group(&dark_source, defaults, &["focus-"], indent));
    css.push('\n');

    // Icon - same as light mode
    css.push_str(&format!("{}/* Icon */\n", indent));
    css.push_str(&emit_group(&dark_source, defaults, &["icon-"], indent));
    css.push('\n');

    // Skin axes (Layer 1 — dark variant overrides cascade per category, same as colors / shadows above)
    css.push_str(&emit_skin_axes_dark(base_tokens, dark_variant, indent));

    css
}
