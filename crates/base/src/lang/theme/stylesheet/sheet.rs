#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

use super::css::{generate_theme_css, program_themes, program_themes_css, theme_font_files};
use crate::schema::ThemeDefinition;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;

/// The generate option a compile carries its [`ThemeSheet`] in.
pub const THEME_SHEET_OPTION: &str = "themeSheet";
/// The compiled sheet a native app reads, beside the program.
pub const THEME_SHEET_CSS_FILE: &str = "themes.css";
/// The font files the compiled sheet names, as a JSON list of strings, beside [`THEME_SHEET_CSS_FILE`].
pub const THEME_SHEET_FILES_FILE: &str = "themes.files.json";

/// One painted theme's stylesheet block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThemeBlock {
    pub name: String,
    pub css: String,
}

/// A program's themes sheet as `std-theme-boot` answers it (`THEME_SHEET`), carried by a compile as data: the whole
/// sheet (`css`), the font files its themes name (`files`), each painted theme's block (`blocks`), their names
/// (`themes`) and the definitions the sheet was painted from (`definitions`, which the client's theme list reads).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct ThemeSheet {
    pub css: String,
    pub files: Vec<String>,
    pub blocks: Vec<ThemeBlock>,
    pub themes: Vec<String>,
    pub definitions: Vec<ThemeDefinition>,
}

impl ThemeSheet {
    /// The sheet Rust's own generator paints for `declared`; the compile-time `std-theme-boot` sheet equals it.
    pub fn painted(declared: &[ThemeDefinition]) -> Self {
        let definitions = program_themes(declared);
        Self {
            css: program_themes_css(declared),
            files: theme_font_files(&definitions),
            blocks: definitions.iter().map(|t| ThemeBlock { name: t.name.to_string(), css: generate_theme_css(t) }).collect(),
            themes: definitions.iter().map(|t| t.name.to_string()).collect(),
            definitions,
        }
    }

    /// The sheet a generate request carries in its `themeSheet` option; a request without one is refused.
    pub fn from_options(options: &BTreeMap<String, serde_json::Value>) -> Result<Self, String> {
        let value = options
            .get(THEME_SHEET_OPTION)
            .ok_or_else(|| format!("the generate request carries no `{THEME_SHEET_OPTION}`: the compile paints its themes with std-theme-boot and sends the sheet"))?;
        crate::json_value::from_json_value(value).map_err(|e| format!("`{THEME_SHEET_OPTION}` is not a theme sheet: {e}"))
    }

    /// The font file list written beside the sheet ([`THEME_SHEET_FILES_FILE`]).
    pub fn files_json(&self) -> String {
        serde_json::to_string(&self.files).expect("a list of strings serializes")
    }
}
