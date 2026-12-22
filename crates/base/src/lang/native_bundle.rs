//! A prebuilt native renderer library a shell links into the app it generates: `<bundle>/manifest.json`
//! names the contract, shell version and feature set it was built for, and the SHA-256 of the library
//! under each target directory (`<bundle>/<target>/<library>`). A shell refuses any other bundle.
//! [`NativeBundle`] is the asset set that app carries beside the library.

use crate::generate::GeneratedFile;
use crate::json_value::{from_json_slice, program_document};
use crate::schema::OrbitalSchema;
use crate::shell_protocol::LazyProgram;
use crate::theme::{ThemeSheet, THEME_SHEET_CSS_FILE, THEME_SHEET_FILES_FILE};
use std::prelude::v1::*;

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use thiserror::Error;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NativeBundleManifest {
    pub contract_version: u32,
    pub shell_version: String,
    pub feature_set: String,
    /// Target directory (`arm64-v8a`, `aarch64-apple-ios-sim`) → the library's SHA-256, lowercase hex.
    pub libraries: BTreeMap<String, String>,
}

/// What the shell emitting against `contract_version` needs from a bundle.
pub struct NativeBundleExpectation<'a> {
    pub contract_version: u32,
    pub shell_version: &'a str,
    pub feature_set: &'a str,
    pub library: &'a str,
    pub targets: &'a [&'a str],
}

#[derive(Debug, Error)]
pub enum NativeBundleError {
    #[error("{path}: {source}")]
    Io { path: PathBuf, source: std::io::Error },
    #[error("{path}: {message}")]
    Manifest { path: PathBuf, message: String },
    #[error("{path}: {message}")]
    Library { path: PathBuf, message: String },
}

/// The file a generated native app lists the remote files it carries in: [`BundledFiles`], beside its program.
pub const BUNDLED_FILES: &str = "bundle-files.json";

/// The remote files a generated native app carries instead of downloading: `orb` fetches each `url` to `path`
/// (relative to [`BUNDLED_FILES`]) when it compiles the app, and the app registers the bytes under `url` at boot.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BundledFiles {
    pub files: Vec<BundledFile>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct BundledFile {
    pub url: String,
    pub path: String,
}

impl BundledFiles {
    /// The font files a compiled themes sheet names (`ThemeSheet::files`), at `fonts/<n>`; an empty entry names no file.
    pub fn from_theme_files(files: &[String]) -> Self {
        let files = files
            .iter()
            .filter(|url| !url.is_empty())
            .enumerate()
            .map(|(index, url)| BundledFile { url: url.clone(), path: format!("fonts/{index}") })
            .collect();
        Self { files }
    }
}

/// The assets a generated native app carries; each shell writes them under its own asset directory.
pub struct NativeBundle {
    program: String,
    language: String,
    host: String,
    /// Each lazy page's program (EXEC-LOAD-2) and its file beside `program.orb`.
    lazy: Vec<(String, String)>,
    /// The remote files the app carries ([`BUNDLED_FILES`]), which `orb` downloads beside it.
    bundled: String,
    /// The compiled themes sheet and the font files it names, which the native host paints instead of building them.
    themes: ThemeSheet,
}

impl NativeBundle {
    pub fn new(
        schema: &OrbitalSchema,
        language: String,
        backend_url: Option<&str>,
        lazy: &[LazyProgram],
        themes: ThemeSheet,
    ) -> Result<Self, serde_json::Error> {
        let canonical = |schema: &OrbitalSchema| -> Result<String, serde_json::Error> {
            program_document(schema).map_err(<serde_json::Error as serde::ser::Error>::custom)
        };
        let program = canonical(schema)?;
        let lazy = lazy
            .iter()
            .map(|page| Ok((page.orb_ref.clone(), canonical(&page.program)?)))
            .collect::<Result<Vec<_>, serde_json::Error>>()?;
        let host = match backend_url {
            Some(url) => serde_json::json!({ "mode": "server", "backendUrl": url }),
            None => serde_json::json!({ "mode": "embedded" }),
        };
        let bundled = BundledFiles::from_theme_files(&themes.files);
        Ok(Self {
            program,
            language,
            host: serde_json::to_string(&host)?,
            lazy,
            bundled: serde_json::to_string(&bundled)?,
            themes,
        })
    }

    /// Every asset at `prefix` (empty, or a directory ending in `/`).
    pub fn files(&self, prefix: &str) -> Vec<GeneratedFile> {
        let file = |name: &str, content: &str| GeneratedFile::new(format!("{prefix}{name}"), content);
        let mut files = vec![
            file("program.orb", &self.program),
            file("language.json", &self.language),
            file("native-host.json", &self.host),
            file(BUNDLED_FILES, &self.bundled),
            file(THEME_SHEET_CSS_FILE, &self.themes.css),
            file(THEME_SHEET_FILES_FILE, &self.themes.files_json()),
        ];
        files.extend(self.lazy.iter().map(|(orb_ref, program)| file(orb_ref, program)));
        files
    }
}

/// The SHA-256 of `path`'s bytes, lowercase hex.
pub fn file_sha256(path: &Path) -> Result<String, NativeBundleError> {
    let io = |source| NativeBundleError::Io { path: path.to_path_buf(), source };
    let mut file = std::fs::File::open(path).map_err(io)?;
    let mut digest = Sha256::new();
    let mut chunk = [0u8; 65536];
    loop {
        let size = file.read(&mut chunk).map_err(io)?;
        if size == 0 {
            break;
        }
        digest.update(&chunk[..size]);
    }
    Ok(format!("{:x}", digest.finalize()))
}

/// Each expected target's library path, once the manifest matches `expected` and every library has
/// the recorded SHA-256 and a header `header_ok` accepts (its first bytes).
pub fn verified_libraries(
    bundle: &Path,
    expected: &NativeBundleExpectation<'_>,
    header_ok: impl Fn(&[u8]) -> bool,
) -> Result<Vec<(String, PathBuf)>, NativeBundleError> {
    let manifest_path = bundle.join("manifest.json");
    let bytes = std::fs::read(&manifest_path)
        .map_err(|source| NativeBundleError::Io { path: manifest_path.clone(), source })?;
    let manifest: NativeBundleManifest = from_json_slice(&bytes).map_err(|e| NativeBundleError::Manifest {
        path: manifest_path.clone(),
        message: e.to_string(),
    })?;
    if manifest.contract_version != expected.contract_version
        || manifest.shell_version != expected.shell_version
        || manifest.feature_set != expected.feature_set
    {
        return Err(NativeBundleError::Manifest {
            path: manifest_path,
            message: format!(
                "expected native contract {}, shell {}, feature set {:?}; the bundle carries {}, {}, {:?}",
                expected.contract_version,
                expected.shell_version,
                expected.feature_set,
                manifest.contract_version,
                manifest.shell_version,
                manifest.feature_set
            ),
        });
    }
    let mut out = Vec::new();
    for target in expected.targets {
        let Some(sha) = manifest.libraries.get(*target) else {
            return Err(NativeBundleError::Manifest {
                path: manifest_path.clone(),
                message: format!("no library for target {target}"),
            });
        };
        let library = bundle.join(target).join(expected.library);
        let mut header = [0u8; 64];
        let read = std::fs::File::open(&library)
            .and_then(|mut f| f.read(&mut header))
            .map_err(|source| NativeBundleError::Io { path: library.clone(), source })?;
        if !header_ok(&header[..read]) {
            return Err(NativeBundleError::Library {
                path: library,
                message: format!("not a {target} library"),
            });
        }
        if &file_sha256(&library)? != sha {
            return Err(NativeBundleError::Library {
                path: library,
                message: "SHA-256 does not match the manifest".to_string(),
            });
        }
        out.push(((*target).to_string(), library));
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_sheets_font_files_are_listed_once_each_at_their_own_path() {
        let bundled = BundledFiles::from_theme_files(&[
            "https://fonts.test/Body.ttf".to_string(),
            String::new(),
            "https://fonts.test/Display.ttf".to_string(),
        ]);
        assert_eq!(
            bundled.files,
            [
                BundledFile { url: "https://fonts.test/Body.ttf".into(), path: "fonts/0".into() },
                BundledFile { url: "https://fonts.test/Display.ttf".into(), path: "fonts/1".into() },
            ]
        );
        let text = serde_json::to_string(&bundled).unwrap();
        assert_eq!(crate::json_value::from_json_str::<BundledFiles>(&text).unwrap(), bundled);
        assert!(BundledFiles::from_theme_files(&[]).files.is_empty(), "control: a sheet naming no file bundles none");
    }

    #[test]
    fn a_bundles_assets_are_the_same_names_under_any_prefix() {
        let program = crate::json_value::from_json_str::<OrbitalSchema>(
            r#"{"name":"App","typeContractVersion":1,"orbitals":[{"name":"Home","entity":{"name":"Row","fields":[{"name":"id","type":"string"}]},"traits":[],"pages":[{"name":"HomePage","path":"/","traits":[]}]}]}"#,
        )
        .unwrap();
        let sheet = ThemeSheet {
            css: "/* themes */".to_string(),
            files: Vec::new(),
            blocks: Vec::new(),
            themes: Vec::new(),
            definitions: Vec::new(),
        };
        let lazy = [LazyProgram { orb_ref: "lazy/Blog.orb".into(), program: program.clone() }];
        let bundle = NativeBundle::new(&program, "{}".into(), None, &lazy, sheet).unwrap();
        let names = |prefix: &str| -> Vec<String> {
            bundle.files(prefix).iter().map(|f| f.path.strip_prefix(prefix).unwrap().to_string()).collect()
        };
        assert_eq!(
            names(""),
            ["program.orb", "language.json", "native-host.json", "bundle-files.json", "themes.css", "themes.files.json", "lazy/Blog.orb"]
        );
        assert_eq!(names("app/src/main/assets/"), names(""));
        assert_eq!(bundle.files("assets/")[0].path, "assets/program.orb", "control: the prefix is written");
    }

    fn bundle(root: &Path, feature_set: &str, body: &[u8]) -> PathBuf {
        let dir = root.join("bundle");
        std::fs::create_dir_all(dir.join("t1")).unwrap();
        std::fs::write(dir.join("t1/lib.a"), body).unwrap();
        let manifest = NativeBundleManifest {
            contract_version: 1,
            shell_version: "1.0.0".into(),
            feature_set: feature_set.into(),
            libraries: [("t1".to_string(), file_sha256(&dir.join("t1/lib.a")).unwrap())].into_iter().collect(),
        };
        std::fs::write(dir.join("manifest.json"), serde_json::to_vec(&manifest).unwrap()).unwrap();
        dir
    }

    fn expect<'a>(feature_set: &'a str, targets: &'a [&'a str]) -> NativeBundleExpectation<'a> {
        NativeBundleExpectation { contract_version: 1, shell_version: "1.0.0", feature_set, library: "lib.a", targets }
    }

    #[test]
    fn a_matching_bundle_answers_each_target_library_and_any_drift_is_refused() {
        let root = std::env::temp_dir().join(format!("orbital-native-bundle-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let dir = bundle(&root, "", b"!<arch>\nbody");
        let ar = |h: &[u8]| h.starts_with(b"!<arch>\n");
        let libs = verified_libraries(&dir, &expect("", &["t1"]), ar).unwrap();
        assert_eq!(libs, vec![("t1".to_string(), dir.join("t1/lib.a"))]);
        assert!(verified_libraries(&dir, &expect("research", &["t1"]), ar).is_err(), "another feature set");
        assert!(verified_libraries(&dir, &expect("", &["t1", "t2"]), ar).is_err(), "a missing target");
        assert!(verified_libraries(&dir, &expect("", &["t1"]), |h: &[u8]| h.starts_with(b"\x7fELF")).is_err(), "a foreign header");
        std::fs::write(dir.join("t1/lib.a"), b"!<arch>\ntampered").unwrap();
        assert!(verified_libraries(&dir, &expect("", &["t1"]), ar).is_err(), "a changed library");
        std::fs::remove_dir_all(root).unwrap();
    }
}
