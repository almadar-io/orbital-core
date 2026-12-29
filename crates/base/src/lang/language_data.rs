//! Language data: the pattern vocabulary every phase validates against, read
//! from the INSTALLED, version-pinned `@almadar/core` package, and the operator
//! table, read from the installed `@almadar/std` (neither is baked into the
//! binary). `docs/Almadar_Behavior_Packages.md` §14.
//!
//! One loader serves L1 (`orbital-lolo`) and L2 (`orbital-compiler`): the
//! package is found with the §5 node-style walk (project `node_modules`
//! ancestors first, the `~/.orb` user store last), its `package.json`
//! top-level `orbLanguage` block names the data files and the language version
//! (`orbLanguage.version`) it provides, which must be one this kernel reads
//! ([`LANGUAGE_READS`]); every other package's `language` range is checked
//! against that version. There is no embedded fallback and no env override.
use crate::json_value::{from_json_str, from_json_value};
#[cfg(not(feature = "std"))]
use std::prelude::v1::*;

#[cfg(feature = "std")]
use std::fs;
#[cfg(feature = "std")]
use std::path::{Path, PathBuf};
/// A bare-metal host has no filesystem; an error's location is its text.
#[cfg(not(feature = "std"))]
type PathBuf = String;
use crate::sync::OnceLock;

use serde_json::Value;
use thiserror::Error;

#[cfg(feature = "std")]
use crate::behavior_packages::{find_npm_package, user_store_dir};

/// The package that ships the pattern vocabulary.
pub const CORE_PACKAGE: &str = "@almadar/core";
/// The canonical `@almadar/std` package name — the one behavior package every
/// loader/lowerer/CLI path requires installed, with no embedded fallback
/// (Phase 2). It ships the canonical operator table.
pub const STD_PACKAGE: &str = "@almadar/std";

/// The language-data versions this kernel reads (`@almadar/core`'s `orbLanguage.version`). Every host embedding this
/// crate reads the same range, and every package range names a language version, never a host release (P-022).
pub const LANGUAGE_READS: &str = ">=1.7";

/// The `language` key every language-ranged block declares (`orb`, `orbLanguage` on std, `orbVocabulary`).
pub const LANGUAGE_RANGE_FIELD: &str = "language";

/// Whether `language` (the installed core's) satisfies `range` (a declared `language` range); `Err` names a range that
/// is not semver.
pub fn language_satisfies(range: &str, language: &str) -> Result<bool, String> {
    semver_satisfies(range, language)
        .map_err(|e| format!("`{LANGUAGE_RANGE_FIELD}` {range:?} is not a semver range: {e}"))
}

pub fn std_peer_satisfies(range: &str, std_version: &str) -> Result<bool, semver::Error> {
    semver_satisfies(range, std_version)
}

pub fn core_satisfies(range: &str, core_version: &str) -> Result<bool, semver::Error> {
    semver_satisfies(range, core_version)
}

fn semver_satisfies(range: &str, version: &str) -> Result<bool, semver::Error> {
    let req = semver::VersionReq::parse(range)?;
    let ver = semver::Version::parse(version)?;
    Ok(req.matches(&ver))
}

pub const CODE_NOT_INSTALLED: &str = "ORB_LANGUAGE_DATA_NOT_INSTALLED";
pub const CODE_INCOMPATIBLE: &str = "ORB_LANGUAGE_DATA_INCOMPATIBLE";
pub const CODE_INVALID: &str = "ORB_LANGUAGE_DATA_INVALID";
/// A missing `@almadar/std` is a missing behavior package, whichever check
/// notices first: the same code the compiler's inline phase reports.
pub const CODE_STD_NOT_INSTALLED: &str = "ORB_BEHAVIOR_PACKAGE_NOT_INSTALLED";

/// The raw text of the four language-data files plus where they came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LanguageData {
    /// The language version core provides (`orbLanguage.version`), which every package range names.
    pub language: String,
    pub core_version: String,
    pub root: PathBuf,
    pub patterns: String,
    pub component_mapping: String,
    pub event_contracts: String,
    pub services: String,
    /// `BINDING_CONTEXT_RULES` (`orbLanguage.bindingRules`): the sigil roots
    /// each binding context (guard / effect / tick) allows.
    pub binding_rules: String,
    /// The program value types (`orbLanguage.programTypes`): the records `orbital`, `trait` and `behavior` values
    /// are, by name, in the `.orb` field-definition shape.
    pub program_types: String,
    /// The endpoint protocol table (`orbLanguage.protocols`): the rows `crate::protocols` reads.
    pub protocols: String,
    /// The theme presets (`orbLanguage.themes`, a directory of one
    /// `ThemeDefinition` per `.json` file), sorted by file name.
    pub themes: Vec<String>,
}

impl LanguageData {
    /// Where the data was read from, as text for a message.
    pub fn root_text(&self) -> String {
        #[cfg(feature = "std")]
        return self.root.display().to_string();
        #[cfg(not(feature = "std"))]
        return self.root.clone();
    }
}

/// The canonical operator table plus where it came from.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OperatorData {
    /// The orb release the table was admitted against: the version a host passed into discovery.
    pub running: String,
    pub std_version: String,
    pub root: PathBuf,
    pub operators: String,
    /// The table's one typed read, made when it is first checked, certified or read by the registry.
    pub typed: TypedTable,
}

/// The typed read of an [`OperatorData`] text, shared by every copy of the data; it is the cache of `operators`, so it
/// never makes two data differ.
#[derive(Clone, Default)]
pub struct TypedTable(std::sync::Arc<OnceLock<crate::language::registry::OperatorsSchema>>);

impl core::fmt::Debug for TypedTable {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TypedTable")
    }
}

impl PartialEq for TypedTable {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

impl Eq for TypedTable {}

impl OperatorData {
    /// The table as the registry's types, read from the text once.
    pub(crate) fn typed(&self) -> Result<&crate::language::registry::OperatorsSchema, crate::language::registry::TableError> {
        if let Some(read) = self.typed.0.get() {
            return Ok(read);
        }
        let read = crate::language::registry::parse_operator_table(&self.operators)?;
        Ok(self.typed.0.get_or_init(|| read))
    }

    fn table_error(&self, error: crate::language::registry::TableError) -> LanguageDataError {
        use crate::language::registry::TableError;
        match error {
            TableError::Json(reason) => LanguageDataError::Invalid { path: self.root.clone(), reason: format!("invalid JSON: {reason}") },
            TableError::Missing(name) => LanguageDataError::Invalid { path: self.root.clone(), reason: format!("missing `{name}`") },
            TableError::Entry { entry, reason } => LanguageDataError::Unreadable {
                package: STD_PACKAGE,
                version: self.std_version.clone(),
                entry,
                reason,
            },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum LanguageDataError {
    #[error("{}", not_installed_message(package))]
    NotInstalled { package: &'static str },
    #[error(
        "installed {package}@{version} provides language {language}, but this orb reads language {reads} \
         — run `orb update` for a matching orb and {package}"
    )]
    LanguageUnread {
        package: &'static str,
        version: String,
        language: String,
        reads: &'static str,
    },
    #[error(
        "installed {package}@{version} provides language {language}, newer than language {built} this orb was built \
         against, whose grammar it may not parse — run `orb update` for a matching orb"
    )]
    LanguageNewer {
        package: &'static str,
        version: String,
        language: String,
        built: String,
    },
    #[error(
        "installed {package}@{version} needs language {range}, but the installed {CORE_PACKAGE} provides language \
         {language} — run `orb update`"
    )]
    Incompatible {
        package: &'static str,
        version: String,
        range: String,
        language: String,
    },
    #[error(
        "installed {package}@{version} declares {} rust-target operator(s) this orb does not \
         implement: {} — upgrade orb, or install a {package} this orb supports",
        operators.len(),
        operators.join(", ")
    )]
    Unimplemented {
        package: &'static str,
        version: String,
        operators: Vec<String>,
    },
    #[error(
        "installed {package}@{version} declares {entry} this orb cannot read ({reason}) \
         — upgrade orb, or install a {package} this orb supports"
    )]
    Unreadable {
        package: &'static str,
        version: String,
        entry: String,
        reason: String,
    },
    #[error("installed language data is invalid at {path:?}: {reason}")]
    Invalid { path: PathBuf, reason: String },
    #[error(
        "installed language pack {package}@{version} needs language {range}, but the installed {CORE_PACKAGE} \
         provides language {language} — run `orb update`"
    )]
    PackIncompatible {
        package: String,
        version: String,
        range: String,
        language: String,
    },
}

impl LanguageDataError {
    pub fn code(&self) -> &'static str {
        match self {
            LanguageDataError::NotInstalled { package } if *package == STD_PACKAGE => {
                CODE_STD_NOT_INSTALLED
            }
            LanguageDataError::NotInstalled { .. } => CODE_NOT_INSTALLED,
            LanguageDataError::Incompatible { .. }
            | LanguageDataError::LanguageUnread { .. }
            | LanguageDataError::LanguageNewer { .. }
            | LanguageDataError::Unimplemented { .. }
            | LanguageDataError::Unreadable { .. }
            | LanguageDataError::PackIncompatible { .. } => CODE_INCOMPATIBLE,
            LanguageDataError::Invalid { .. } => CODE_INVALID,
        }
    }

    /// True when installing the package would fix it (drives the CLI's
    /// `needs_install`).
    pub fn needs_install(&self) -> bool {
        matches!(self, LanguageDataError::NotInstalled { .. })
    }
}

/// The command that installs `package`: `orb update` for what every orb needs
/// (`@almadar/core`, `@almadar/std`, which it installs itself), `orb add
/// <package>` for anything else.
pub fn install_command(package: &str) -> String {
    if package == STD_PACKAGE || package == CORE_PACKAGE {
        "orb update".to_string()
    } else {
        format!("orb add {package}")
    }
}

/// The shared "not installed" message for a missing package — `orbital-compiler`'s
/// loader, `orbital-lolo`'s contracts loader, the language-data loader and
/// `orbital-cli` all report a missing package through this one function.
pub fn not_installed_message(package: &str) -> String {
    format!(
        "{package} is not installed — run `{}` (or with `--global`)",
        install_command(package)
    )
}

static HOST_RELEASE: OnceLock<&'static str> = OnceLock::new();

/// A host names its own release version once, at start-up: an operator option's `optionSince` names the release that
/// added it, and orbital-core is embedded by hosts that each release on their own version (G-ORB-563). The first registration wins; a later one is refused with the version already registered.
pub fn register_host_release(version: &'static str) -> Result<(), &'static str> {
    match HOST_RELEASE.set(version) {
        Ok(()) => Ok(()),
        Err(_) => Err(HOST_RELEASE.get().copied().unwrap_or(version)),
    }
}

/// The release the running host registered, else this crate's own version (a host that registers nothing).
pub fn running_version() -> &'static str {
    HOST_RELEASE.get().copied().unwrap_or(env!("CARGO_PKG_VERSION"))
}

#[cfg(feature = "std")]
/// Resolves `@almadar/core` from `start_dir` / `user_store` and reads the
/// language data it declares. Pure: touches no global state.
pub fn load_language_data(
    start_dir: &Path,
    user_store: &Path,
) -> Result<LanguageData, LanguageDataError> {
    let block = read_language_block(CORE_PACKAGE, start_dir, user_store)?;
    let path = block.package_json.clone();
    let language = core_language(block.block.get("version").and_then(Value::as_str), &block.pkg.version, |reason| LanguageDataError::Invalid {
        path: path.clone(),
        reason,
    })?;
    let program_types = block.read("programTypes")?;
    crate::language::program_types::parse(&program_types).map_err(|reason| LanguageDataError::Invalid {
        path: block.declared_path("programTypes").unwrap_or_default(),
        reason,
    })?;
    let protocols = block.read("protocols")?;
    crate::protocols::parse(&protocols).map_err(|reason| LanguageDataError::Invalid {
        path: block.declared_path("protocols").unwrap_or_default(),
        reason,
    })?;
    Ok(LanguageData {
        patterns: block.read("patterns")?,
        component_mapping: block.read("componentMapping")?,
        event_contracts: block.read("eventContracts")?,
        services: block.read("services")?,
        binding_rules: block.read("bindingRules")?,
        program_types,
        protocols,
        themes: block.read_json_dir("themes")?,
        language,
        core_version: block.pkg.version,
        root: block.pkg.root,
    })
}

#[cfg(feature = "std")]
/// Resolves `@almadar/std` from `start_dir` / `user_store` and reads the
/// operator table it declares; the evaluator crate certifies it
/// ([`certify_operator_data`]). Pure: touches no global state.
pub fn load_operator_data(
    start_dir: &Path,
    user_store: &Path,
) -> Result<OperatorData, LanguageDataError> {
    load_operator_data_for(start_dir, user_store, running_version())
}

#[cfg(feature = "std")]
pub fn load_operator_data_for(
    start_dir: &Path,
    user_store: &Path,
    running: &str,
) -> Result<OperatorData, LanguageDataError> {
    let block = read_language_block(STD_PACKAGE, start_dir, user_store)?;
    let language = installed_language(start_dir, user_store)?;
    let path = block.package_json.clone();
    require_language(STD_PACKAGE, &block.pkg.version, &block.block, &language, |reason| LanguageDataError::Invalid {
        path: path.clone(),
        reason,
    })?;
    let operators = block.read("operators")?;
    let data = OperatorData {
        running: running.to_string(),
        operators,
        std_version: block.pkg.version,
        root: block.pkg.root,
        typed: TypedTable::default(),
    };
    check_operator_entries(&data)?;
    Ok(data)
}

/// Every category and operator entry reads as this binary's registry types, so a table from a newer std (a new type
/// kind, a new required field) is refused here, naming the entry, instead of panicking where the registry is first read.
/// Each `optionSince` names a plain release and an option its operator declares; a program that states one newer than
/// the running orb is refused where it is validated.
pub fn check_operator_entries(data: &OperatorData) -> Result<(), LanguageDataError> {
    let schema = data.typed().map_err(|e| data.table_error(e))?;
    let operators = &schema.operators;
    let mut names: Vec<&String> = operators.keys().collect();
    names.sort();
    let mut ids: std::collections::HashMap<u32, &str> = std::collections::HashMap::new();
    for name in names {
        let operator = &operators[name];
        let refuse_id = |reason: String| LanguageDataError::Unreadable {
            package: STD_PACKAGE,
            version: data.std_version.clone(),
            entry: format!("operator `{name}`"),
            reason,
        };
        if operator.op_id == 0 {
            return Err(refuse_id("declares no `opId` (ids start at 1) — run `orb update` for a matching orb and std".to_string()));
        }
        if let Some(other) = ids.insert(operator.op_id, name.as_str()) {
            return Err(refuse_id(format!("`opId` {} is also declared by `{other}`", operator.op_id)));
        }
        check_option_since(data, name, operator)?;
        if crate::os::OsOp::from_name(name).is_some() {
            if let Some(reason) = operator.grant.as_ref().and_then(|grant| grant.unreadable.first()) {
                return Err(LanguageDataError::Unreadable {
                    package: STD_PACKAGE,
                    version: data.std_version.clone(),
                    entry: format!("operator `{name}` grant"),
                    reason: reason.clone(),
                });
            }
        }
    }
    let declared = |name: &str| operators.get(name);
    for (name, field, present) in [
        ("emit", "busExcluded", declared("emit").is_some_and(|op| op.bus_excluded.is_some())),
        ("emit", "kernelProduced", declared("emit").is_some_and(|op| op.kernel_produced.is_some())),
        ("program/dispatch", "targetOptions", declared("program/dispatch").is_some_and(|op| op.target_options.is_some())),
    ] {
        if !present {
            return Err(LanguageDataError::Unreadable {
                package: STD_PACKAGE,
                version: data.std_version.clone(),
                entry: format!("operator `{name}`"),
                reason: format!("declares no `{field}` list"),
            });
        }
    }
    Ok(())
}

fn check_option_since(
    data: &OperatorData,
    name: &str,
    operator: &crate::language::registry::EmbeddedOperator,
) -> Result<(), LanguageDataError> {
    let refuse = |reason: String| LanguageDataError::Unreadable {
        package: STD_PACKAGE,
        version: data.std_version.clone(),
        entry: format!("operator `{name}`"),
        reason,
    };
    for (option, since) in &operator.option_since {
        semver::Version::parse(since)
            .ok()
            .filter(|v| v.pre.is_empty() && v.build.is_empty())
            .ok_or_else(|| refuse(format!("`optionSince` {option:?} is {since:?}, not a release version")))?;
        let segments: Vec<&str> = option.split('/').collect();
        let declared = segments.split_first().is_some_and(|(param, rest)| {
            !rest.is_empty()
                && operator
                    .params
                    .iter()
                    .find(|p| p.name == *param)
                    .is_some_and(|p| declares_path(&p.ty, rest))
        });
        if !declared {
            return Err(refuse(format!("`optionSince` names {option:?}, which is not an option the operator declares")));
        }
    }
    Ok(())
}

/// Whether the operator-table type `ty` declares the object-field path `segments`; an array's element and a union's
/// branches are looked through.
fn declares_path(ty: &crate::language::registry::OperatorTypeRef, segments: &[&str]) -> bool {
    use crate::language::registry::{OperatorTypeRef, OperatorTypeRefKind};
    let Some((first, rest)) = segments.split_first() else {
        return true;
    };
    match ty {
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Object { fields, .. }) => {
            fields.get(*first).is_some_and(|field| declares_path(field, rest))
        }
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Union { of }) => of.iter().any(|branch| declares_path(branch, segments)),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Array { of }) => declares_path(of, segments),
        OperatorTypeRef::Tagged(OperatorTypeRefKind::Sexpr { of: Some(inner) }) => declares_path(inner, segments),
        _ => false,
    }
}

/// Whether the release `since` is newer than the release `running`.
pub fn release_newer(since: &str, running: &str) -> Result<bool, semver::Error> {
    Ok(semver::Version::parse(since)? > semver::Version::parse(running)?)
}

/// Operators whose canonical category targets `rust` but that the evaluator
/// cannot resolve, sorted.
pub fn unimplemented_rust_operators(table: &crate::language::registry::OperatorsSchema, implemented: OperatorProbe) -> Vec<String> {
    let targets_rust = |category: &str| {
        table
            .categories
            .get(category)
            .is_some_and(|c| c.target.iter().any(|target| target == "rust"))
    };
    let mut missing: Vec<String> = table
        .operators
        .iter()
        .filter(|(_, operator)| targets_rust(&operator.category))
        .filter(|(name, _)| !implemented(name))
        .map(|(name, _)| name.clone())
        .collect();
    missing.sort();
    missing
}

#[cfg(feature = "std")]
pub struct LanguageBlock {
    pkg: crate::behavior_packages::NpmPackage,
    block: serde_json::Map<String, Value>,
    package_json: PathBuf,
}

#[cfg(feature = "std")]
impl LanguageBlock {
    pub fn declared_path(&self, field: &str) -> Option<PathBuf> {
        self.block
            .get(field)
            .and_then(Value::as_str)
            .map(|rel| self.pkg.root.join(rel))
    }

    pub fn read_json_dir(&self, field: &str) -> Result<Vec<String>, LanguageDataError> {
        let dir = self
            .declared_path(field)
            .ok_or_else(|| LanguageDataError::Invalid {
                path: self.package_json.clone(),
                reason: format!("missing `orbLanguage.{field}`"),
            })?;
        let invalid = |reason: String| LanguageDataError::Invalid {
            path: dir.clone(),
            reason,
        };
        let mut files: Vec<PathBuf> = fs::read_dir(&dir)
            .map_err(|e| invalid(e.to_string()))?
            .filter_map(|entry| entry.ok().map(|e| e.path()))
            .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("json"))
            .collect();
        if files.is_empty() {
            return Err(invalid("no `.json` files".to_string()));
        }
        files.sort();
        files
            .iter()
            .map(|p| {
                fs::read_to_string(p).map_err(|e| LanguageDataError::Invalid {
                    path: p.clone(),
                    reason: e.to_string(),
                })
            })
            .collect()
    }

    pub fn read(&self, field: &str) -> Result<String, LanguageDataError> {
        let path = self
            .declared_path(field)
            .ok_or_else(|| LanguageDataError::Invalid {
                path: self.package_json.clone(),
                reason: format!("missing `orbLanguage.{field}`"),
            })?;
        fs::read_to_string(&path).map_err(|e| LanguageDataError::Invalid {
            path,
            reason: e.to_string(),
        })
    }
}

#[cfg(feature = "std")]
/// Finds `package` and returns its top-level `orbLanguage` block; the caller checks the block's language.
pub fn read_language_block(
    package: &'static str,
    start_dir: &Path,
    user_store: &Path,
) -> Result<LanguageBlock, LanguageDataError> {
    let pkg = find_npm_package(package, start_dir, user_store)
        .ok_or(LanguageDataError::NotInstalled { package })?;
    let package_json = pkg.root.join("package.json");
    let invalid = |reason: String| LanguageDataError::Invalid {
        path: package_json.clone(),
        reason,
    };
    let raw = fs::read_to_string(&package_json).map_err(|e| invalid(e.to_string()))?;
    let value: Value =
        from_json_str(&raw).map_err(|e| invalid(format!("invalid JSON: {e}")))?;
    // Its own top-level key, never inside `orb`: an `orb` block is a behavior
    // package to every orb binary, and older binaries reject one without the
    // behavior fields — so a language block there would break them all.
    let block = value
        .get("orbLanguage")
        .and_then(Value::as_object)
        .cloned()
        .ok_or_else(|| invalid("missing `orbLanguage` block".to_string()))?;
    Ok(LanguageBlock {
        pkg,
        block,
        package_json,
    })
}

/// `language`, the version `@almadar/core` (at `core_version`) provides, once it is one this kernel reads
/// ([`LANGUAGE_READS`]).
pub fn core_language(
    language: Option<&str>,
    core_version: &str,
    invalid: impl Fn(String) -> LanguageDataError,
) -> Result<String, LanguageDataError> {
    let language = language.ok_or_else(|| invalid("missing the language version core provides".to_string()))?;
    semver::Version::parse(language)
        .map_err(|e| invalid(format!("language version {language:?} is not a semver version: {e}")))?;
    match language_satisfies(LANGUAGE_READS, language) {
        Ok(true) => Ok(language.to_string()),
        Ok(false) => Err(LanguageDataError::LanguageUnread {
            package: CORE_PACKAGE,
            version: core_version.to_string(),
            language: language.to_string(),
            reads: LANGUAGE_READS,
        }),
        Err(reason) => Err(invalid(reason)),
    }
}

/// The loaded core's language against `built`, the language the reading binary was built against: a newer one is
/// refused by name, since the grammar that reads `.lolo` is only as new as the binary (G-CROSS-872).
pub fn require_built_language(data: &LanguageData, built: &str) -> Result<(), LanguageDataError> {
    let invalid = |reason: String| LanguageDataError::Invalid { path: data.root.clone(), reason };
    let built_version = semver::Version::parse(built).map_err(|e| invalid(format!("built language {built:?} is not a semver version: {e}")))?;
    let language = semver::Version::parse(&data.language)
        .map_err(|e| invalid(format!("language version {:?} is not a semver version: {e}", data.language)))?;
    if language > built_version {
        return Err(LanguageDataError::LanguageNewer {
            package: CORE_PACKAGE,
            version: data.core_version.clone(),
            language: data.language.clone(),
            built: built.to_string(),
        });
    }
    Ok(())
}

/// `block`'s declared `language` range (`package` at `version`) against the installed core's `language`.
pub fn require_language(
    package: &'static str,
    version: &str,
    block: &serde_json::Map<String, Value>,
    language: &str,
    invalid: impl Fn(String) -> LanguageDataError,
) -> Result<(), LanguageDataError> {
    let range = block
        .get(LANGUAGE_RANGE_FIELD)
        .and_then(Value::as_str)
        .ok_or_else(|| invalid(format!("missing `{LANGUAGE_RANGE_FIELD}` range")))?;
    match language_satisfies(range, language) {
        Ok(true) => Ok(()),
        Ok(false) => Err(LanguageDataError::Incompatible {
            package,
            version: version.to_string(),
            range: range.to_string(),
            language: language.to_string(),
        }),
        Err(reason) => Err(invalid(reason)),
    }
}

#[cfg(feature = "std")]
/// The language the installed `@almadar/core` provides, checked against [`LANGUAGE_READS`].
pub fn installed_language(start_dir: &Path, user_store: &Path) -> Result<String, LanguageDataError> {
    let core = read_language_block(CORE_PACKAGE, start_dir, user_store)?;
    let path = core.package_json.clone();
    core_language(core.block.get("version").and_then(Value::as_str), &core.pkg.version, |reason| {
        LanguageDataError::Invalid { path: path.clone(), reason }
    })
}

/// Where the installed packages are looked up; a platform with no working directory (a browser) has nothing installed
/// until its host installs a bundle.
#[cfg(feature = "std")]
pub(crate) fn working_dir(package: &'static str) -> Result<PathBuf, LanguageDataError> {
    std::env::current_dir().map_err(|e| match e.kind() {
        std::io::ErrorKind::Unsupported => LanguageDataError::NotInstalled { package },
        _ => LanguageDataError::Invalid {
            path: PathBuf::new(),
            reason: format!("cannot read the working directory: {e}"),
        },
    })
}

pub static LANGUAGE_DATA: OnceLock<LanguageData> = OnceLock::new();

/// Installs the language data process-wide, for hosts that cannot walk
/// `node_modules` (wasm, tests). Returns the data back if something was
/// already installed or lazily loaded.
#[expect(clippy::result_large_err, reason = "public unboxed layout is the API; pinned by tests/public_layout_contract.rs")]
pub fn install_language_data(data: LanguageData) -> Result<(), LanguageData> {
    LANGUAGE_DATA.set(data)
}

/// The process-wide language data: whatever `install_language_data` set, else
/// lazily loaded from the current working directory (and the user store).
/// A failure is not cached, so a later install or a fixed environment is
/// picked up.
pub fn language_data() -> Result<&'static LanguageData, LanguageDataError> {
    if let Some(data) = LANGUAGE_DATA.get() {
        return Ok(data);
    }
    #[cfg(not(feature = "std"))]
    {
        Err(LanguageDataError::NotInstalled { package: CORE_PACKAGE })
    }
    #[cfg(feature = "std")]
    {
        let cwd = working_dir(CORE_PACKAGE)?;
        let data = load_language_data(&cwd, &user_store_dir().unwrap_or_default())?;
        Ok(LANGUAGE_DATA.get_or_init(|| data))
    }
}

/// Accessors that cannot return a `Result` (`embedded::patterns()` and
/// friends) call this. Every entry point that returns a `Result` calls
/// [`language_data`] first and surfaces the structured error, so reaching the
/// panic here means an entry point skipped that preflight.
pub fn language_data_after_preflight() -> &'static LanguageData {
    match language_data() {
        Ok(data) => data,
        Err(e) => panic!(
            "{}: {e} (the entry point must call language_data() first)",
            e.code()
        ),
    }
}

/// The one check every compiler-backed entry point runs first: the pattern
/// vocabulary (`@almadar/core`) and the operator table (`@almadar/std`) are
/// installed, compatible, and implemented by this binary, and every installed
/// language pack is compatible and unambiguous.
pub fn preflight() -> Result<(), LanguageDataError> {
    language_data()?;
    operator_data()?;
    crate::i18n::packs::vocabulary_packs()?;
    Ok(())
}

/// Installs the language data for a host that cannot walk `node_modules`
/// (wasm): the same data the native loaders read, handed over as one JSON
/// bundle the host assembles from ITS installed packages —
/// `{ core: { version, language, patterns, componentMapping, eventContracts,
/// services, bindingRules, programTypes, protocols, themes: [ThemeDefinition…] }, std: { version, language,
/// operators }, vocabularies: [{ package, version, language, vocabulary }] }`.
/// The same checks apply: core's `language` must be one this kernel reads, each other `language` range must accept
/// it, and the language packs must be unambiguous; the evaluator crate's wrapper also
/// certifies the operators. The first install wins; a later call leaves the installed data
/// unchanged.
pub fn install_language_bundle(bundle: &str) -> Result<(), LanguageDataError> {
    let (language, ops, packs) = parse_language_bundle(bundle, running_version())?;
    let _ = install_language_data(language);
    let _ = install_operator_data(ops);
    crate::i18n::packs::install_vocabulary_packs(packs)?;
    Ok(())
}

/// Every installed language pack as `[{ package, version, language, vocabulary }]`, the `vocabularies` of the bundle
/// ([`language_bundle_json`]); what `orb language-data packs` prints.
pub fn vocabulary_packs_value() -> Result<Vec<Value>, LanguageDataError> {
    let packs = crate::i18n::packs::vocabulary_packs()?;
    let invalid = |reason: String| LanguageDataError::Invalid {
        path: PathBuf::from("<language bundle>"),
        reason,
    };
    packs
        .iter()
        .map(|pack| {
            serde_json::to_value(&pack.definition)
                .map(|vocabulary| {
                    serde_json::json!({
                        "package": pack.package,
                        "version": pack.version,
                        "language": pack.language,
                        "vocabulary": vocabulary,
                    })
                })
                .map_err(|e| invalid(format!("{}: {e}", pack.package)))
        })
        .collect::<Result<Vec<_>, _>>()
}

/// The installed language as the bundle [`install_language_bundle`] takes: the Rust twin of `readLanguageBundle`, for a
/// host with no `node_modules` (a generated Python app) that ships the language beside its program. std's `language`
/// range is exactly the language core provides, since the data was just checked against it.
pub fn language_bundle_json() -> Result<String, LanguageDataError> {
    let language = language_data()?;
    let operators = operator_data()?;
    let invalid = |reason: String| LanguageDataError::Invalid {
        path: PathBuf::from("<language bundle>"),
        reason,
    };
    let part = |field: &str, text: &str| {
        from_json_str::<Value>(text).map_err(|e| invalid(format!("`{field}` is not JSON: {e}")))
    };
    let themes = language
        .themes
        .iter()
        .map(|theme| part("themes", theme))
        .collect::<Result<Vec<_>, _>>()?;
    let exact = format!("={}", language.language);
    let vocabularies = vocabulary_packs_value()?;
    let bundle = serde_json::json!({
        "core": {
            "version": language.core_version,
            "language": language.language,
            "patterns": part("patterns", &language.patterns)?,
            "componentMapping": part("componentMapping", &language.component_mapping)?,
            "eventContracts": part("eventContracts", &language.event_contracts)?,
            "services": part("services", &language.services)?,
            "bindingRules": part("bindingRules", &language.binding_rules)?,
            "programTypes": part("programTypes", &language.program_types)?,
            "protocols": part("protocols", &language.protocols)?,
            "themes": themes,
        },
        "std": {
            "version": operators.std_version,
            "language": exact,
            "operators": part("operators", &operators.operators)?,
        },
        "vocabularies": vocabularies,
    });
    serde_json::to_string(&bundle).map_err(|e| invalid(e.to_string()))
}

pub fn parse_language_bundle(
    bundle: &str,
    running: &str,
) -> Result<
    (
        LanguageData,
        OperatorData,
        Vec<crate::i18n::packs::VocabularyPack>,
    ),
    LanguageDataError,
> {
    let invalid = |reason: String| LanguageDataError::Invalid {
        path: PathBuf::from("<language bundle>"),
        reason,
    };
    let value: Value =
        from_json_str(bundle).map_err(|e| invalid(format!("invalid JSON: {e}")))?;
    let part = |name: &str| -> Result<&serde_json::Map<String, Value>, LanguageDataError> {
        value
            .get(name)
            .and_then(Value::as_object)
            .ok_or_else(|| invalid(format!("missing `{name}`")))
    };
    let text = |obj: &serde_json::Map<String, Value>, field: &str, part: &str| {
        obj.get(field)
            .map(Value::to_string)
            .ok_or_else(|| invalid(format!("missing `{part}.{field}`")))
    };
    let version = |obj: &serde_json::Map<String, Value>, part: &str| {
        obj.get("version")
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| invalid(format!("missing `{part}.version`")))
    };
    let core = part("core")?;
    let std = part("std")?;
    let core_version = version(core, "core")?;
    let language = core_language(core.get("language").and_then(Value::as_str), &core_version, |reason| {
        invalid(format!("`core.language`: {reason}"))
    })?;
    require_language(STD_PACKAGE, &version(std, "std")?, std, &language, |reason| invalid(format!("`std`: {reason}")))?;
    let themes = core
        .get("themes")
        .and_then(Value::as_array)
        .filter(|t| !t.is_empty())
        .ok_or_else(|| invalid("missing or empty `core.themes`".to_string()))?
        .iter()
        .map(Value::to_string)
        .collect();
    let operators = text(std, "operators", "std")?;
    let program_types = text(core, "programTypes", "core")?;
    crate::language::program_types::parse(&program_types)
        .map_err(|reason| invalid(format!("`core.programTypes`: {reason}")))?;
    let protocols = text(core, "protocols", "core")?;
    crate::protocols::parse(&protocols).map_err(|reason| invalid(format!("`core.protocols`: {reason}")))?;
    let language = LanguageData {
        language,
        core_version,
        root: PathBuf::new(),
        patterns: text(core, "patterns", "core")?,
        component_mapping: text(core, "componentMapping", "core")?,
        event_contracts: text(core, "eventContracts", "core")?,
        services: text(core, "services", "core")?,
        binding_rules: text(core, "bindingRules", "core")?,
        program_types,
        protocols,
        themes,
    };
    let ops = OperatorData {
        running: running.to_string(),
        std_version: version(std, "std")?,
        root: PathBuf::new(),
        operators,
        typed: TypedTable::default(),
    };
    check_operator_entries(&ops)?;
    let packs = value
        .get("vocabularies")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            invalid(
                "missing `vocabularies` (an array, empty when no language pack is installed)"
                    .to_string(),
            )
        })?
        .iter()
        .map(|entry| bundle_pack(entry, &language.language).map_err(&invalid))
        .collect::<Result<Vec<_>, _>>()?;
    Ok((language, ops, packs))
}

pub fn bundle_pack(entry: &Value, language: &str) -> Result<crate::i18n::packs::VocabularyPack, String> {
    let text = |field: &str| {
        entry
            .get(field)
            .and_then(Value::as_str)
            .map(str::to_string)
            .ok_or_else(|| format!("a `vocabularies` entry is missing `{field}`"))
    };
    let package = text("package")?;
    let range = text(LANGUAGE_RANGE_FIELD)?;
    match language_satisfies(&range, language) {
        Ok(true) => {}
        Ok(false) => {
            return Err(format!(
                "language pack {package} needs language {range}, but the installed {CORE_PACKAGE} provides language {language}"
            ))
        }
        Err(reason) => return Err(format!("{package}: {reason}")),
    }
    let definition = entry
        .get("vocabulary")
        .cloned()
        .ok_or_else(|| format!("{package}: missing `vocabulary`"))
        .and_then(|v| from_json_value(&v).map_err(|e| format!("{package}: {e}")))?;
    Ok(crate::i18n::packs::VocabularyPack {
        package,
        version: text("version")?,
        language: range,
        definition,
    })
}

pub static OPERATOR_DATA: OnceLock<OperatorData> = OnceLock::new();

/// Installs the operator table process-wide (wasm, tests). Returns the data
/// back if something was already installed or lazily loaded.
pub fn install_operator_data(data: OperatorData) -> Result<(), OperatorData> {
    OPERATOR_DATA.set(data)
}

/// The process-wide operator table: whatever `install_operator_data` set, else
/// lazily loaded from the working directory (and the user store). A failure is
/// not cached.
pub fn operator_data() -> Result<&'static OperatorData, LanguageDataError> {
    if let Some(data) = OPERATOR_DATA.get() {
        return Ok(data);
    }
    #[cfg(not(feature = "std"))]
    {
        Err(LanguageDataError::NotInstalled { package: STD_PACKAGE })
    }
    #[cfg(feature = "std")]
    {
        let cwd = working_dir(STD_PACKAGE)?;
        let data = load_operator_data(&cwd, &user_store_dir().unwrap_or_default())?;
        Ok(OPERATOR_DATA.get_or_init(|| data))
    }
}

/// The operator table when something already installed or loaded it; never touches the filesystem.
pub fn operator_data_if_loaded() -> Option<&'static OperatorData> {
    OPERATOR_DATA.get()
}

/// For accessors that cannot return a `Result`; see
/// [`language_data_after_preflight`].
pub fn operator_data_after_preflight() -> &'static OperatorData {
    match operator_data() {
        Ok(data) => data,
        Err(e) => panic!(
            "{}: {e} (the entry point must call operator_data() first)",
            e.code()
        ),
    }
}

pub type OperatorProbe = fn(&str) -> bool;

/// Refuses an operator table naming a rust-target operator `implemented` rejects.
pub fn certify_operator_data(data: &OperatorData, implemented: OperatorProbe) -> Result<(), LanguageDataError> {
    let missing = unimplemented_rust_operators(data.typed().map_err(|e| data.table_error(e))?, implemented);
    if missing.is_empty() {
        return certify_os_operator_coverage(data);
    }
    Err(LanguageDataError::Unimplemented {
        package: STD_PACKAGE,
        version: data.std_version.clone(),
        operators: missing,
    })
}

/// Refuses an operator table that predates this orb: every os operation the binary carries must be declared in it.
fn certify_os_operator_coverage(data: &OperatorData) -> Result<(), LanguageDataError> {
    let invalid = |reason: String| LanguageDataError::Invalid { path: data.root.clone(), reason };
    let declared = &data.typed().map_err(|e| data.table_error(e))?.operators;
    let lacking: Vec<&str> = crate::os::OsOp::ALL.iter().map(|op| op.name()).filter(|name| !declared.contains_key(*name)).collect();
    if lacking.is_empty() {
        return Ok(());
    }
    Err(invalid(format!(
        "the installed {STD_PACKAGE}@{} lacks operator(s) {} this orb carries — this orb is newer than the table: run `orb update` for a matching {STD_PACKAGE}",
        data.std_version,
        lacking.join(", ")
    )))
}

#[cfg(all(test, feature = "std"))]
mod built_language_tests {
    use super::*;

    fn core_at(language: &str) -> LanguageData {
        LanguageData {
            language: language.to_string(),
            core_version: "11.9.0".to_string(),
            root: PathBuf::from("/core"),
            patterns: String::new(),
            component_mapping: String::new(),
            event_contracts: String::new(),
            services: String::new(),
            binding_rules: String::new(),
            program_types: String::new(),
            protocols: String::new(),
            themes: Vec::new(),
        }
    }

    #[test]
    fn a_core_language_newer_than_the_built_language_is_refused_by_name() {
        let err = require_built_language(&core_at("1.11.0"), "1.10.0").unwrap_err();
        assert_eq!(err.code(), CODE_INCOMPATIBLE);
        assert!(!err.needs_install());
        let msg = err.to_string();
        assert!(msg.contains("@almadar/core@11.9.0") && msg.contains("1.11.0") && msg.contains("1.10.0"), "{msg}");
    }

    #[test]
    fn control_the_built_language_and_an_older_one_are_read() {
        assert_eq!(require_built_language(&core_at("1.10.0"), "1.10.0"), Ok(()));
        assert_eq!(require_built_language(&core_at("1.10.0"), "1.10.3"), Ok(()));
        assert_eq!(require_built_language(&core_at("1.9.2"), "1.10.0"), Ok(()));
    }
}

#[cfg(all(test, feature = "std"))]
mod grant_variant_tests {
    use crate::language::registry::EmbeddedOperator;

    fn operator_with(grant: &str) -> String {
        format!(
            r#"{{"category":"os","minArity":1,"returnType":"void","grant":{grant}}}"#
        )
    }

    #[test]
    fn a_grant_need_naming_a_variant_a_newer_language_added_is_skipped_not_refused() {
        let text = operator_with(r#"[{"kind":"sys","access":"future-kind"},{"kind":"env","name":0}]"#);
        let operator: EmbeddedOperator = crate::json_value::from_json_str(&text).expect("a typed skip");
        assert_eq!(operator.grant.expect("a grant").len(), 1);
    }

    fn table_with(operators: &str) -> super::OperatorData {
        let lists = r#""emit":{"opId":900,"category":"effect","minArity":0,"returnType":"void","busExcluded":[],"kernelProduced":[]},"program/dispatch":{"opId":901,"category":"effect","minArity":0,"returnType":"void","targetOptions":[]}"#;
        super::OperatorData {
            running: "1.0.0".to_string(),
            std_version: "1.0.0".to_string(),
            root: std::path::PathBuf::new(),
            operators: format!(r#"{{"categories":{{}},"operators":{{{lists},{operators}}}}}"#),
            typed: Default::default(),
        }
    }

    #[test]
    fn the_operator_table_text_is_parsed_once() {
        let data = table_with(r#""a":{"opId":5,"category":"x","minArity":0,"returnType":"void"}"#);
        let before = crate::language::registry::TYPED_PARSES.with(std::cell::Cell::get);
        assert_eq!(super::check_operator_entries(&data), Ok(()));
        let _ = super::certify_operator_data(&data, |_| true);
        let copy = data.clone();
        assert!(copy.typed().is_ok(), "the registry reads the table through `typed`");
        assert!(data.typed().is_ok());
        let parses = crate::language::registry::TYPED_PARSES.with(std::cell::Cell::get) - before;
        assert_eq!(parses, 1, "checking, certifying and reading the registry share one typed read");
    }

    // TODO: no allocation meter is installed in this crate's unit tests (a binary installs the counting allocator);
    // `loading_the_operator_table_allocates_under_a_bound` belongs in runtime/tests/dispatch_alloc_count.rs.

    #[test]
    fn a_table_entry_that_does_not_read_is_named() {
        use crate::language::registry::TableError;
        let broken = table_with(r#""a":{"opId":"five"}"#);
        let Err(TableError::Entry { entry, .. }) = broken.typed() else {
            panic!("the broken entry is named");
        };
        assert_eq!(entry, "operator `a`");
        let mut cut = table_with(r#""a":{}"#);
        cut.operators = "{".to_string();
        assert!(matches!(cut.typed(), Err(TableError::Json(_))), "control: unreadable text names no entry");
    }

    #[test]
    fn an_operator_without_an_op_id_is_refused() {
        let data = table_with(r#""a":{"category":"x","minArity":0,"returnType":"void"}"#);
        let err = super::check_operator_entries(&data).expect_err("refused");
        assert!(err.to_string().contains("declares no `opId`"), "{err}");
    }

    #[test]
    fn two_operators_sharing_an_op_id_are_refused() {
        let data = table_with(
            r#""a":{"opId":5,"category":"x","minArity":0,"returnType":"void"},"b":{"opId":5,"category":"x","minArity":0,"returnType":"void"}"#,
        );
        let err = super::check_operator_entries(&data).expect_err("refused");
        assert!(err.to_string().contains("`opId` 5 is also declared by"), "{err}");
    }

    #[test]
    fn control_distinct_op_ids_are_admitted() {
        let data = table_with(
            r#""a":{"opId":5,"category":"x","minArity":0,"returnType":"void"},"b":{"opId":6,"category":"x","minArity":0,"returnType":"void"}"#,
        );
        assert_eq!(super::check_operator_entries(&data), Ok(()));
    }

    #[test]
    fn control_every_readable_grant_need_is_kept() {
        let text = operator_with(r#"[{"kind":"sys","access":"processes"},{"kind":"env","name":0}]"#);
        let operator: EmbeddedOperator = crate::json_value::from_json_str(&text).expect("read");
        assert_eq!(operator.grant.expect("a grant").len(), 2);
    }
}

#[cfg(all(test, feature = "std"))]
mod core_block_tests {
    use super::*;
    use serde_json::json;

    fn core_root(tag: &str, omit: Option<&str>, themes: &[&str]) -> PathBuf {
        let root = std::env::temp_dir().join(format!(
            "orb-langdata-{tag}-{}-{}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let pkg = root.join("node_modules").join(CORE_PACKAGE);
        fs::create_dir_all(pkg.join("themes")).unwrap();
        let files = [
            ("patterns", "patterns.json", "{}"),
            ("componentMapping", "component-mapping.json", "{}"),
            ("eventContracts", "event-contracts.json", "{}"),
            ("services", "services.json", "{}"),
            ("bindingRules", "binding-rules.json", "{}"),
            ("programTypes", "program-types.json", "{}"),
            (
                "protocols",
                "protocols.json",
                r#"[{"name":"route","address":null,"viewer":false,"grant":null,"side":"client"}]"#,
            ),
        ];
        let mut block = serde_json::Map::new();
        block.insert("version".to_string(), json!("1.10.0"));
        block.insert("themes".to_string(), json!("themes"));
        for (key, file, body) in files {
            fs::write(pkg.join(file), body).unwrap();
            if Some(key) != omit {
                block.insert(key.to_string(), json!(file));
            }
        }
        for t in themes {
            fs::write(pkg.join("themes").join(t), "{}").unwrap();
        }
        fs::write(
            pkg.join("package.json"),
            json!({"name": CORE_PACKAGE, "version": "11.9.0", "orbLanguage": block}).to_string(),
        )
        .unwrap();
        root
    }

    fn load(root: &Path) -> Result<LanguageData, LanguageDataError> {
        load_language_data(root, &root.join("store"))
    }

    #[test]
    fn control_a_complete_core_block_is_read() {
        let root = core_root("ok", None, &["a.json"]);
        let data = load(&root).expect("read");
        assert_eq!(data.themes.len(), 1);
    }

    #[test]
    fn a_core_block_missing_a_required_key_is_refused_naming_the_key() {
        for key in ["bindingRules", "programTypes", "protocols"] {
            let root = core_root(key, Some(key), &["a.json"]);
            let err = load(&root).expect_err(key);
            assert_eq!(err.code(), CODE_INVALID);
            assert!(err.to_string().contains(&format!("missing `orbLanguage.{key}`")), "{key}: {err}");
        }
    }

    #[test]
    fn edge_an_empty_theme_directory_is_refused() {
        let root = core_root("themes", None, &[]);
        let err = load(&root).expect_err("no themes");
        assert!(err.to_string().contains("no `.json` files"), "{err}");
    }
}
