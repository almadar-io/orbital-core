//! The CSS custom-property map the stylesheet emitters fill (`css_axes`).

/// CSS custom properties keyed by variable name, in emission order.
pub type CssVars = crate::collections::IndexMap<String, String>;
