//! Device and server settings for Terraphim AI.
//!
//! Loads configuration from TOML files, environment variables, and optional
//! 1Password secrets via the `onepassword` feature flag. Settings follow a
//! layered precedence: defaults < file < environment < 1Password.
use directories::ProjectDirs;
use serde::de::{self, Deserializer};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::PathBuf;
use twelf::reexports::toml;
use twelf::{Layer, config};

#[cfg(feature = "onepassword")]
use terraphim_onepassword_cli::{OnePasswordLoader, SecretLoader};

/// Errors arising from loading or applying device settings.
#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("config error: {0}")]
    ConfigError(#[from] twelf::Error),
    #[error("io error: {0}")]
    IoError(#[from] std::io::Error),
    #[error("env error: {0}")]
    EnvError(#[from] std::env::VarError),
    #[cfg(feature = "onepassword")]
    #[error("1Password error: {0}")]
    OnePasswordError(#[from] terraphim_onepassword_cli::OnePasswordError),
}

// Need to name it explicitly to avoid conflict with std::Result
// which gets used by the `#[config]` macro below.
/// Convenience alias for `Result<T, Error>` used throughout settings operations.
pub type DeviceSettingsResult<T> = std::result::Result<T, Error>;

/// Default settings file
pub const DEFAULT_SETTINGS: &str = include_str!("../default/settings_local_dev.toml");

fn deserialize_bool_from_string<'de, D>(deserializer: D) -> Result<bool, D::Error>
where
    D: Deserializer<'de>,
{
    // This will accept both string and bool values
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum BoolOrString {
        Bool(bool),
        String(String),
    }

    match BoolOrString::deserialize(deserializer)? {
        BoolOrString::Bool(b) => Ok(b),
        BoolOrString::String(s) => match s.to_lowercase().as_str() {
            "true" => Ok(true),
            "false" => Ok(false),
            _ => Err(de::Error::custom(format!("invalid boolean value: {}", s))),
        },
    }
}

/// Configuration settings for the device (i.e. the server or runtime).
///
/// These values are set when the server is initialized, and do not change while
/// running. These are constructed from default or local files and ENV
/// variables.
#[config]
#[derive(Debug, Serialize, Clone)]
pub struct DeviceSettings {
    /// The address to listen on
    pub server_hostname: String,
    /// API endpoint for the server
    pub api_endpoint: String,
    /// init completed
    #[serde(deserialize_with = "deserialize_bool_from_string")]
    pub initialized: bool,
    /// default data path
    pub default_data_path: String,
    /// configured storage backends available on device
    pub profiles: HashMap<String, HashMap<String, String>>,
    /// Path to a JSON role configuration file (supports ~, $HOME, ${VAR:-default})
    /// On first run, roles are loaded from this file and saved to persistence.
    /// Subsequent runs use persistence (so CLI changes stick). Use `config reload` to re-read.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_config: Option<String>,
    /// Default role name to select on startup (must exist in the role_config file)
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub default_role: Option<String>,
}

impl Default for DeviceSettings {
    fn default() -> Self {
        Self::new()
    }
}

impl DeviceSettings {
    /// Create a new DeviceSettings
    pub fn new() -> Self {
        Self::load_from_env_and_file(None).unwrap_or_else(|e| {
            log::warn!(
                "Failed to load device settings from file: {:?}, using defaults",
                e
            );
            Self::default_embedded()
        })
    }

    /// Load settings with 1Password secret resolution
    #[cfg(feature = "onepassword")]
    pub async fn load_with_onepassword(config_path: Option<PathBuf>) -> DeviceSettingsResult<Self> {
        log::info!("Loading device settings with 1Password integration...");
        let config_path = config_path.unwrap_or_else(Self::default_config_path);

        log::debug!("Settings path: {:?}", config_path);
        let config_file = init_config_file(&config_path)?;
        log::debug!("Loading config_file: {:?}", config_file);

        // Read the raw configuration file
        let raw_config = std::fs::read_to_string(&config_file)?;

        // Process 1Password references
        let loader = OnePasswordLoader::new();
        let processed_config = if loader.is_available().await {
            log::info!("1Password CLI available, processing secrets...");
            loader.process_config(&raw_config).await?
        } else {
            log::warn!("1Password CLI not available, using raw configuration");
            raw_config
        };

        // Parse the processed configuration
        let settings: DeviceSettings = toml::from_str(&processed_config).map_err(|e| {
            Error::IoError(std::io::Error::other(format!("TOML parsing error: {}", e)))
        })?;

        log::info!("Successfully loaded settings with 1Password integration");
        Ok(settings)
    }

    /// Process a configuration string with 1Password secret resolution
    #[cfg(feature = "onepassword")]
    pub async fn process_config_with_secrets(config: &str) -> DeviceSettingsResult<String> {
        let loader = OnePasswordLoader::new();
        if loader.is_available().await {
            Ok(loader.process_config(config).await?)
        } else {
            log::warn!("1Password CLI not available, returning raw configuration");
            Ok(config.to_string())
        }
    }

    /// Create default embedded DeviceSettings without filesystem operations
    /// Used for embedded/offline mode where config files are not needed
    pub fn default_embedded() -> Self {
        use std::collections::HashMap;

        let mut profiles = HashMap::new();

        // Get user data directory for persistent storage
        // Use ProjectDirs for cross-platform paths, fallback to ~/.terraphim
        let data_dir = if let Some(proj_dirs) = ProjectDirs::from("com", "aks", "terraphim") {
            proj_dirs.data_dir().to_string_lossy().to_string()
        } else if let Ok(home) = std::env::var("HOME") {
            format!("{}/.terraphim", home)
        } else {
            // Fallback to /tmp only if we can't get a better path
            "/tmp/terraphim_embedded".to_string()
        };

        // Persistent storage is the plain-file store (ADR-3756 revision 2,
        // terraphim-ai#3756), shared by every Terraphim process on the host.
        let mut file_profile = HashMap::new();
        file_profile.insert("type".to_string(), "file".to_string());
        file_profile.insert("root".to_string(), format!("{}/store", data_dir));
        profiles.insert("file".to_string(), file_profile);

        Self {
            server_hostname: "127.0.0.1:8000".to_string(),
            api_endpoint: "http://localhost:8000/api".to_string(),
            initialized: true,
            default_data_path: data_dir,
            profiles,
            role_config: None,
            default_role: None,
        }
    }
    /// Get the default path for the config file
    ///
    /// This is the default path where the config file is stored.
    /// Always returns an absolute path to avoid creating config files
    /// in arbitrary working directories.
    pub fn default_config_path() -> PathBuf {
        if let Some(proj_dirs) = ProjectDirs::from("com", "aks", "terraphim") {
            let config_dir = proj_dirs.config_dir();
            config_dir.to_path_buf()
        } else {
            // Fallback to ~/.config/terraphim (Unix) or %APPDATA%/terraphim (Windows)
            // Never use a relative path to avoid polluting arbitrary directories
            if let Ok(home) = std::env::var("HOME") {
                PathBuf::from(home).join(".config").join("terraphim")
            } else if let Ok(user_profile) = std::env::var("USERPROFILE") {
                PathBuf::from(user_profile)
                    .join("AppData")
                    .join("Roaming")
                    .join("terraphim")
            } else {
                // Last resort: use /tmp with a warning
                log::warn!("Could not determine home directory, falling back to /tmp/terraphim");
                PathBuf::from("/tmp").join("terraphim")
            }
        }
    }

    /// Load settings from environment and file
    /// config path shall be a folder and not file
    pub fn load_from_env_and_file(config_path: Option<PathBuf>) -> DeviceSettingsResult<Self> {
        log::info!("Loading device settings...");
        let config_path = match config_path {
            Some(path) => path,
            None => DeviceSettings::default_config_path(),
        };

        log::debug!("Settings path: {:?}", config_path);
        let config_file = init_config_file(&config_path)?;
        log::debug!("Loading config_file: {:?}", config_file);

        // twelf passes the file through `shellexpand::env`, which ends a
        // `${VAR:-default}` default at the first `}` and so mangles a nested
        // default such as `${TERRAPHIM_DATA_PATH:-${HOME}/.terraphim}` into
        // `${HOME/.terraphim}` (#28). Resolve nested defaults first and hand
        // twelf a copy; files without one are passed through untouched.
        let text = std::fs::read_to_string(&config_file)?;
        let resolved = resolve_nested_defaults(&text, |name| std::env::var(name).ok());
        if resolved == text {
            return Ok(DeviceSettings::with_layers(&[
                Layer::Toml(config_file),
                Layer::Env(Some(String::from("TERRAPHIM_"))),
            ])?);
        }
        // An exclusive, owner-only temporary file (tempfile: O_EXCL, 0600),
        // removed when `expanded` drops, on every path out of here.
        let mut expanded = tempfile::Builder::new()
            .prefix("terraphim-settings-")
            .suffix(".toml")
            .tempfile()?;
        std::io::Write::write_all(&mut expanded, resolved.as_bytes())?;
        let loaded = DeviceSettings::with_layers(&[
            Layer::Toml(expanded.path().to_path_buf()),
            Layer::Env(Some(String::from("TERRAPHIM_"))),
        ]);
        Ok(loaded?)
    }
    /// Set the `initialized` flag and persist the updated settings to disk.
    ///
    /// Uses `settings_path` as the parent directory, falling back to
    /// [`DeviceSettings::default_config_path`] when `None` is supplied.
    pub fn update_initialized_flag(
        &mut self,
        settings_path: Option<PathBuf>,
        initialized: bool,
    ) -> Result<(), Error> {
        let settings_path = settings_path.unwrap_or_else(Self::default_config_path);
        let settings_path = settings_path.join("settings.toml");
        self.initialized = initialized;
        self.save(&settings_path)?;
        Ok(())
    }

    /// Save the current settings to a file
    pub fn save(&self, path: &PathBuf) -> Result<(), Error> {
        log::info!("Saving device settings to: {:?}", path);
        self.save_to_file(path)?;
        Ok(())
    }

    /// Save settings to a specified file
    fn save_to_file(&self, path: &PathBuf) -> Result<(), Error> {
        let serialized_settings =
            toml::to_string_pretty(self).map_err(|e| Error::IoError(std::io::Error::other(e)))?;

        std::fs::write(path, serialized_settings).map_err(Error::IoError)?;

        Ok(())
    }
}

/// Rewrite the one form `shellexpand::env` gets wrong, a nested default, and
/// leave every other byte exactly as it was.
///
/// The scan follows shellexpand's own tokenisation (shellexpand 3.1.2,
/// `env_with_context`), so it sees the same tokens shellexpand will:
/// - `$$` is an escaped dollar and is copied as is (so `$${...}` is not an
///   expansion);
/// - `$NAME` is copied as is;
/// - `${...}` runs to the first `}`, with an optional `:-DEFAULT` (not at the
///   start); it is copied as is unless DEFAULT contains an active `${`;
/// - `${` with no `}` anywhere after it, and a lone `$`, are copied as is.
///
/// Only a `${NAME:-DEFAULT}` whose DEFAULT holds an active `${` is rewritten,
/// matching braces by nesting depth (and skipping `$$` pairs): to NAME's
/// value when it is set and non-empty (shellexpand's rule), with `$` escaped
/// as `$$`, or else to DEFAULT, itself resolved recursively. What remains is
/// left for shellexpand. So a file with no nested default is returned
/// unchanged and loads exactly as before.
pub fn resolve_nested_defaults(
    text: &str,
    lookup: impl Fn(&str) -> Option<String> + Copy,
) -> String {
    let bytes = text.as_bytes();
    let mut out = String::with_capacity(text.len());
    let mut copied = 0; // text[..copied] is already in `out`
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] != b'$' {
            i += 1;
            continue;
        }
        match bytes.get(i + 1) {
            Some(b'$') => i += 2,
            Some(b'{') => {
                let Some(first_close) = text[i..].find('}').map(|offset| i + offset) else {
                    // shellexpand copies "${" and carries on after it.
                    i += 2;
                    continue;
                };
                let token = &text[i..first_close];
                let split = token.find(":-").filter(|&at| at != 2);
                let Some(split) = split.filter(|&at| has_active_brace(&token[at + 2..])) else {
                    i = first_close + 1;
                    continue;
                };
                let split = i + split;
                let name = &text[i + 2..split];
                let Some(close) = matching_close(text, split + 2) else {
                    // Unbalanced: leave it to shellexpand, as before.
                    i = first_close + 1;
                    continue;
                };
                out.push_str(&text[copied..i]);
                match lookup(name).filter(|value| !value.is_empty()) {
                    Some(value) => out.push_str(&value.replace('$', "$$")),
                    None => out.push_str(&resolve_nested_defaults(&text[split + 2..close], lookup)),
                }
                i = close + 1;
                copied = i;
            }
            _ => i += 1,
        }
    }
    out.push_str(&text[copied..]);
    out
}

/// Whether `text` holds a `${` that shellexpand would expand, that is one
/// not part of a `$$` escape pair.
fn has_active_brace(text: &str) -> bool {
    let bytes = text.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            (b'$', Some(b'$')) => i += 2,
            (b'$', Some(b'{')) => return true,
            _ => i += 1,
        }
    }
    false
}

/// The index of the `}` that closes a default starting at `from`, counting
/// active `${` openings and skipping `$$` escapes.
fn matching_close(text: &str, from: usize) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut depth = 1usize;
    let mut i = from;
    while i < bytes.len() {
        match (bytes[i], bytes.get(i + 1)) {
            (b'$', Some(b'$')) => i += 2,
            (b'$', Some(b'{')) => {
                depth += 1;
                i += 2;
            }
            (b'}', _) => {
                depth -= 1;
                if depth == 0 {
                    return Some(i);
                }
                i += 1;
            }
            _ => i += 1,
        }
    }
    None
}

/// Initialize the config file if it doesn't exist
fn init_config_file(path: &PathBuf) -> Result<PathBuf, std::io::Error> {
    if !path.exists() {
        std::fs::create_dir_all(path)?;
    }
    let config_file = path.join("settings.toml");
    if !config_file.exists() {
        log::info!("Initializing default config file at: {:?}", path);
        std::fs::write(&config_file, DEFAULT_SETTINGS)?;
    } else {
        log::debug!("Config file exists at: {:?}", config_file);
    }
    Ok(config_file)
}

/// To run test with logs and variables use:
/// RUST_LOG="info,warn" TERRAPHIM_API_ENDPOINT="test_endpoint" TERRAPHIM_PROFILE_S3_REGION="us-west-1" cargo test -- --nocapture
#[cfg(test)]
mod tests {
    use super::*;

    /// Every shipped settings file holds only profiles a default 3.0.0
    /// build opens (`file` or `memory`), and every `file` profile keeps its
    /// store under the data directory, never under /tmp (ADR-3756 revision
    /// 2). Reads the real files.
    #[test]
    fn shipped_profiles_are_file_or_memory_and_persist() {
        for (name, text) in [
            (
                "DEFAULT_SETTINGS (settings_local_dev.toml)",
                DEFAULT_SETTINGS,
            ),
            ("settings.toml", include_str!("../default/settings.toml")),
            (
                "settings_local.toml",
                include_str!("../default/settings_local.toml"),
            ),
            (
                "settings_full.toml",
                include_str!("../default/settings_full.toml"),
            ),
        ] {
            let parsed: toml::Value =
                toml::from_str(text).unwrap_or_else(|e| panic!("{name}: {e}"));
            let profiles = parsed["profiles"].as_table().unwrap();
            let mut files = 0;
            for (profile, body) in profiles {
                let kind = body["type"].as_str().unwrap();
                assert!(
                    kind == "file" || kind == "memory",
                    "{name}: profile {profile} has type {kind}"
                );
                if kind == "file" {
                    files += 1;
                    let root = body["root"].as_str().unwrap();
                    assert!(!root.contains("/tmp"), "{name}: {root}");
                    assert!(root.ends_with("/store"), "{name}: {root}");
                    assert!(!root.contains("{instance}"), "{name}: {root}");
                }
            }
            assert!(files > 0, "{name} has no file profile");
        }
        let embedded = DeviceSettings::default_embedded();
        assert_eq!(embedded.profiles.len(), 1);
        let file = &embedded.profiles["file"];
        assert_eq!(file["type"], "file");
        assert_eq!(
            file["root"],
            format!("{}/store", embedded.default_data_path)
        );
    }
    use test_log::test;

    use envtestkit::lock::lock_test;
    use tempfile::TempDir;

    #[test]
    fn test_env_variable() {
        let _lock = lock_test();
        let temp_dir = TempDir::new().unwrap();
        let config = DeviceSettings::load_from_env_and_file(Some(temp_dir.path().to_path_buf()));

        log::debug!("Config: {:?}", config);

        // Verify config loads successfully and has expected structure
        let config = config.unwrap();
        // The file a first run writes holds one file profile.
        let file_profile = config.profiles.get("file").unwrap();
        assert_eq!(file_profile.get("type").unwrap(), "file");
        assert!(file_profile.get("root").unwrap().ends_with("/store"));
    }

    #[test]
    fn test_update_initialized_flag() {
        let temp_dir = TempDir::new().unwrap();
        let test_config_path = temp_dir.path().to_path_buf();

        // Check if initialized is false
        let mut config =
            DeviceSettings::load_from_env_and_file(Some(test_config_path.clone())).unwrap();
        config.initialized = false;
        assert!(!config.initialized);

        // Update to true
        config
            .update_initialized_flag(Some(test_config_path.clone()), true)
            .unwrap();

        // Check if initialized is now true
        let config_copy =
            DeviceSettings::load_from_env_and_file(Some(test_config_path.clone())).unwrap();
        assert!(config_copy.initialized);
    }

    #[test]
    fn resolve_nested_defaults_handles_the_reported_value() {
        let home = |name: &str| (name == "HOME").then(|| "/home/u".to_string());
        let unset = |_: &str| None;
        let value = "${TERRAPHIM_DATA_PATH:-${HOME}/.terraphim}";
        // Unset: the default remains, with ${HOME} left for shellexpand.
        assert_eq!(resolve_nested_defaults(value, unset), "${HOME}/.terraphim");
        assert_eq!(resolve_nested_defaults(value, home), "${HOME}/.terraphim");
        // Set: the variable wins, with `$` escaped for shellexpand.
        let set = |name: &str| (name == "TERRAPHIM_DATA_PATH").then(|| "/d$x".to_string());
        assert_eq!(resolve_nested_defaults(value, set), "/d$$x");
        // Plain defaults and plain references are untouched.
        for plain in [
            "${A:-~/.terraphim}",
            "${A:-$HOME}",
            "${HOME}/x",
            "$HOME",
            "no vars",
            "${A:-${B",
        ] {
            assert_eq!(resolve_nested_defaults(plain, unset), plain);
        }
        // Deeper nesting resolves level by level.
        assert_eq!(
            resolve_nested_defaults("${A:-${B:-${HOME}/c}/d}", unset),
            "${HOME}/c/d"
        );
    }

    /// Every form shellexpand treats specially, other than a nested default,
    /// must pass through untouched, so it loads exactly as on base.
    #[test]
    fn resolve_nested_defaults_leaves_every_non_nested_form_alone() {
        let set = |name: &str| Some(format!("<{name}>"));
        let unset = |_: &str| None;
        for text in [
            "",
            "no vars",
            "$",
            "a$",
            "$$",
            "$$$",
            "$ {A}",
            "$HOME",
            "$$HOME",
            "$$$HOME",
            "${A}",
            "$${A}",
            "${A:-x}",
            "${A:-~/.terraphim}",
            "${A:-$B}",
            "${A:-$$}",
            "${A:-$${B}}",
            "${:-x}",
            "${:-${B}}",
            "${A B:-x}",
            "${A",
            "${A:-${B",
            "}${A}{",
            "$${A:-${B}}",
            "$${A:-${B}/x}",
        ] {
            assert_eq!(resolve_nested_defaults(text, set), text, "set: {text}");
            assert_eq!(resolve_nested_defaults(text, unset), text, "unset: {text}");
        }
    }

    /// Review round 3 on #29: an escaped `$${...}` is not an expansion, and a
    /// set-but-empty variable falls back to its default (shellexpand's rule).
    /// Both through the real loader.
    #[test]
    fn test_escaped_and_empty_forms_load_as_shellexpand_would() {
        let _lock = lock_test();
        struct Restore(&'static str, Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: lock_test serialises env-touching tests here.
                match self.1.take() {
                    Some(value) => unsafe { std::env::set_var(self.0, value) },
                    None => unsafe { std::env::remove_var(self.0) },
                }
            }
        }
        let _outer = Restore("SETTINGS28_OUTER", std::env::var_os("SETTINGS28_OUTER"));
        let _empty = Restore("SETTINGS28_EMPTY", std::env::var_os("SETTINGS28_EMPTY"));
        let _inner = Restore("SETTINGS28_INNER", std::env::var_os("SETTINGS28_INNER"));
        // SAFETY: under lock_test.
        unsafe {
            std::env::remove_var("SETTINGS28_OUTER");
            std::env::set_var("SETTINGS28_EMPTY", "");
            std::env::set_var("SETTINGS28_INNER", "inner");
        }
        let load = |value: &str| {
            let temp_dir = TempDir::new().unwrap();
            std::fs::write(
                temp_dir.path().join("settings.toml"),
                format!(
                    r#"
server_hostname = "127.0.0.1:8000"
api_endpoint = "http://localhost:8000/api"
initialized = "false"
default_data_path = "{value}"

[profiles.dashmap]
type = "dashmap"
root = "/tmp/test_dashmap"
"#
                ),
            )
            .unwrap();
            DeviceSettings::load_from_env_and_file(Some(temp_dir.path().to_path_buf()))
                .unwrap()
                .default_data_path
        };
        // Escaped outer: base shellexpand gives "${SETTINGS28_OUTER:-inner}".
        assert_eq!(
            load("$${SETTINGS28_OUTER:-${SETTINGS28_INNER}}"),
            "${SETTINGS28_OUTER:-inner}"
        );
        // An escape pair, then an active nested default.
        assert_eq!(
            load("$$${SETTINGS28_OUTER:-${SETTINGS28_INNER}/x}"),
            "$inner/x"
        );
        // Set but empty: the default applies.
        assert_eq!(
            load("${SETTINGS28_EMPTY:-${SETTINGS28_INNER}/x}"),
            "inner/x"
        );
    }

    /// Review round 2 on #29: shellexpand keeps a plain `$NAME` default
    /// literally (`${A:-$B}` with A unset loads as `$B`). Preprocessing must
    /// not turn that into a second expansion.
    #[test]
    fn test_plain_dollar_default_loads_as_before() {
        let _lock = lock_test();
        struct Restore(&'static str, Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: lock_test serialises env-touching tests here.
                match self.1.take() {
                    Some(value) => unsafe { std::env::set_var(self.0, value) },
                    None => unsafe { std::env::remove_var(self.0) },
                }
            }
        }
        let _outer = Restore("SETTINGS28_OUTER", std::env::var_os("SETTINGS28_OUTER"));
        let _inner = Restore("SETTINGS28_INNER", std::env::var_os("SETTINGS28_INNER"));
        // SAFETY: under lock_test.
        unsafe {
            std::env::remove_var("SETTINGS28_OUTER");
            std::env::set_var("SETTINGS28_INNER", "/expanded");
        }
        let temp_dir = TempDir::new().unwrap();
        std::fs::write(
            temp_dir.path().join("settings.toml"),
            r#"
server_hostname = "127.0.0.1:8000"
api_endpoint = "http://localhost:8000/api"
initialized = "false"
default_data_path = "${SETTINGS28_OUTER:-$SETTINGS28_INNER}"

[profiles.dashmap]
type = "dashmap"
root = "/tmp/test_dashmap"
"#,
        )
        .unwrap();
        let config =
            DeviceSettings::load_from_env_and_file(Some(temp_dir.path().to_path_buf())).unwrap();
        assert_eq!(config.default_data_path, "$SETTINGS28_INNER");
    }

    /// #28: twelf runs the file through `shellexpand::env`, which ends a
    /// `${VAR:-default}` default at the first `}`; this exact value loaded as
    /// `${HOME/.terraphim}`.
    #[test]
    fn test_nested_default_in_default_data_path_expands() {
        let _lock = lock_test();
        // The default only applies with TERRAPHIM_DATA_PATH unset; restore any
        // value the developer's shell had afterwards.
        // The test sets both variables the expansion reads and restores the
        // developer's values afterwards.
        struct Restore(&'static str, Option<std::ffi::OsString>);
        impl Drop for Restore {
            fn drop(&mut self) {
                // SAFETY: lock_test serialises the tests in this binary that
                // touch the environment, as the onepassword tests do.
                match self.1.take() {
                    Some(value) => unsafe { std::env::set_var(self.0, value) },
                    None => unsafe { std::env::remove_var(self.0) },
                }
            }
        }
        let _data = Restore(
            "TERRAPHIM_DATA_PATH",
            std::env::var_os("TERRAPHIM_DATA_PATH"),
        );
        let _home = Restore("HOME", std::env::var_os("HOME"));
        let temp_dir = TempDir::new().unwrap();
        let home = temp_dir.path().join("home").to_string_lossy().into_owned();
        // SAFETY: as above, under lock_test.
        unsafe {
            std::env::remove_var("TERRAPHIM_DATA_PATH");
            std::env::set_var("HOME", &home);
        }
        std::fs::write(
            temp_dir.path().join("settings.toml"),
            r#"
server_hostname = "127.0.0.1:8000"
api_endpoint = "http://localhost:8000/api"
initialized = "false"
default_data_path = "${TERRAPHIM_DATA_PATH:-${HOME}/.terraphim}"

[profiles.dashmap]
type = "dashmap"
root = "/tmp/test_dashmap"
"#,
        )
        .unwrap();

        let config =
            DeviceSettings::load_from_env_and_file(Some(temp_dir.path().to_path_buf())).unwrap();
        assert_eq!(config.default_data_path, format!("{home}/.terraphim"));
    }

    #[test]
    fn test_missing_role_config_defaults_to_none() {
        let temp_dir = TempDir::new().unwrap();
        let config =
            DeviceSettings::load_from_env_and_file(Some(temp_dir.path().to_path_buf())).unwrap();
        assert!(
            config.role_config.is_none(),
            "role_config should default to None when absent from TOML"
        );
        assert!(
            config.default_role.is_none(),
            "default_role should default to None when absent from TOML"
        );
    }

    #[test]
    fn test_role_config_loaded_from_toml() {
        let temp_dir = TempDir::new().unwrap();
        let settings_dir = temp_dir.path();
        std::fs::create_dir_all(settings_dir).unwrap();
        let settings_file = settings_dir.join("settings.toml");
        std::fs::write(
            &settings_file,
            r#"
server_hostname = "127.0.0.1:8000"
api_endpoint = "http://localhost:8000/api"
initialized = "false"
default_data_path = "/tmp/test"
role_config = "~/.config/terraphim/my_roles.json"
default_role = "MyRole"

[profiles.dashmap]
type = "dashmap"
root = "/tmp/test_dashmap"
"#,
        )
        .unwrap();

        let config =
            DeviceSettings::load_from_env_and_file(Some(settings_dir.to_path_buf())).unwrap();
        assert_eq!(
            config.role_config.as_deref(),
            Some("~/.config/terraphim/my_roles.json")
        );
        assert_eq!(config.default_role.as_deref(), Some("MyRole"));
    }
}
