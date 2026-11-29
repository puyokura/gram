//! Paths to locations used by Gram.

use std::env;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, OnceLock};

pub use util::paths::home_dir;
use util::rel_path::RelPath;

/// A default editorconfig file name to use when resolving project settings.
pub const EDITORCONFIG_NAME: &str = ".editorconfig";

/// A custom data directory override, set only by `set_custom_data_dir`.
/// This is used to override the default data directory location.
/// The directory will be created if it doesn't exist when set.
static CUSTOM_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The resolved data directory, combining custom override or platform defaults.
/// This is set once and cached for subsequent calls.
/// On macOS, this is `~/Library/Application Support/Gram`.
/// On Linux/FreeBSD, this is `$XDG_DATA_HOME/gram`.
/// On Windows, this is `%LOCALAPPDATA%\Gram`.
static CURRENT_DATA_DIR: OnceLock<PathBuf> = OnceLock::new();

/// The resolved config directory, combining custom override or platform defaults.
/// This is set once and cached for subsequent calls.
/// On macOS, this is `~/.config/gram`.
/// On Linux/FreeBSD, this is `$XDG_CONFIG_HOME/gram`.
/// On Windows, this is `%APPDATA%\Gram`.
static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();

/// Returns the relative path to the gram_server directory on the ssh host.
pub fn remote_server_dir_relative() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".gram_server").unwrap());
    *CACHED
}

/// Returns the relative path to the gram_wsl_server directory on the wsl host.
pub fn remote_wsl_server_dir_relative() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".gram_wsl_server").unwrap());
    *CACHED
}

/// Sets a custom directory for all user data, overriding the default data directory.
/// This function must be called before any other path operations that depend on the data directory.
/// The directory's path will be canonicalized to an absolute path by a blocking FS operation.
/// The directory will be created if it doesn't exist.
///
/// # Arguments
///
/// * `dir` - The path to use as the custom data directory. This will be used as the base
///   directory for all user data, including databases, extensions, and logs.
///
/// # Returns
///
/// A reference to the static `PathBuf` containing the custom data directory path.
///
/// # Panics
///
/// Panics if:
/// * Called after the data directory has been initialized (e.g., via `data_dir` or `config_dir`)
/// * The directory's path cannot be canonicalized to an absolute path
/// * The directory cannot be created
pub fn set_custom_data_dir(dir: &str) -> &'static PathBuf {
    if CURRENT_DATA_DIR.get().is_some() || CONFIG_DIR.get().is_some() {
        panic!("set_custom_data_dir called after data_dir or config_dir was initialized");
    }
    CUSTOM_DATA_DIR.get_or_init(|| {
        let mut path = PathBuf::from(dir);
        if path.is_relative() && path.exists() {
            let abs_path = path
                .canonicalize()
                .expect("failed to canonicalize custom data directory's path to an absolute path");
            path = util::paths::SanitizedPath::new(&abs_path).into()
        }
        std::fs::create_dir_all(&path).expect("failed to create custom data directory");
        path
    })
}

/// Returns the path to the configuration directory used by Gram.
pub fn config_dir() -> &'static PathBuf {
    CONFIG_DIR.get_or_init(|| {
        if let Some(custom_dir) = CUSTOM_DATA_DIR.get() {
            custom_dir.join("config")
        } else if cfg!(target_os = "windows") {
            dirs::config_dir()
                .expect("failed to determine RoamingAppData directory")
                .join("Gram")
        } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            if let Ok(flatpak_xdg_config) = std::env::var("FLATPAK_XDG_CONFIG_HOME") {
                flatpak_xdg_config.into()
            } else {
                dirs::config_dir().expect("failed to determine XDG_CONFIG_HOME directory")
            }
            .join("gram")
        } else {
            home_dir().join(".config").join("gram")
        }
    })
}

/// Returns the path to the data directory used by Gram.
pub fn data_dir() -> &'static PathBuf {
    CURRENT_DATA_DIR.get_or_init(|| {
        if let Some(custom_dir) = CUSTOM_DATA_DIR.get() {
            custom_dir.clone()
        } else if cfg!(target_os = "macos") {
            home_dir().join("Library/Application Support/Gram")
        } else if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            if let Ok(flatpak_xdg_data) = std::env::var("FLATPAK_XDG_DATA_HOME") {
                flatpak_xdg_data.into()
            } else {
                dirs::data_local_dir().expect("failed to determine XDG_DATA_HOME directory")
            }
            .join("gram")
        } else if cfg!(target_os = "windows") {
            dirs::data_local_dir()
                .expect("failed to determine LocalAppData directory")
                .join("Gram")
        } else {
            config_dir().clone() // Fallback
        }
    })
}

/// Returns `true` when Gram should run in portable mode (all state stored next to executable).
pub fn is_portable_mode() -> bool {
    if cfg!(feature = "portable-offline") {
        return true;
    }
    if env_flag_enabled("GRAM_PORTABLE") {
        return true;
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| has_portable_marker(d)))
        .unwrap_or(false)
}

/// Returns `true` when Gram should run in strictly offline mode (all outbound HTTP blocked).
pub fn is_offline_mode() -> bool {
    if cfg!(feature = "portable-offline") {
        return true;
    }
    if env_flag_enabled("GRAM_OFFLINE") {
        return true;
    }
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| has_offline_marker(d)))
        .unwrap_or(false)
}

fn env_flag_enabled(name: &str) -> bool {
    std::env::var(name)
        .map(|v| matches!(v.trim().to_ascii_lowercase().as_str(), "1" | "true" | "yes" | "on"))
        .unwrap_or(false)
}

pub fn has_portable_marker(exe_dir: &Path) -> bool {
    exe_dir.join("portable").exists()
        || exe_dir.join("portable.txt").exists()
        || exe_dir.join(".portable").exists()
        || exe_dir.join("data").is_dir()
}

pub fn has_offline_marker(exe_dir: &Path) -> bool {
    exe_dir.join("offline").exists()
        || exe_dir.join("offline.txt").exists()
        || exe_dir.join(".offline").exists()
}

/// Resolves the portable data directory (`<exe_dir>/data`) if portable mode is active.
pub fn resolve_portable_data_dir(exe_dir: &Path) -> Option<PathBuf> {
    if cfg!(feature = "portable-offline") || env_flag_enabled("GRAM_PORTABLE") || has_portable_marker(exe_dir) {
        Some(exe_dir.join("data"))
    } else {
        None
    }
}

/// Detects portable mode relative to `current_exe()` and redirects all Gram paths
/// (`config_dir`, `data_dir`, `temp_dir`, `logs_dir`, etc.) into `<exe_dir>/data`.
pub fn detect_and_enable_portable_mode() -> Option<&'static PathBuf> {
    if CUSTOM_DATA_DIR.get().is_some() {
        return CUSTOM_DATA_DIR.get();
    }
    let exe_dir = std::env::current_exe().ok()?.parent()?.to_path_buf();
    let portable_data = resolve_portable_data_dir(&exe_dir)?;
    let dir_str = portable_data.to_string_lossy().into_owned();
    Some(set_custom_data_dir(&dir_str))
}

/// Returns the path to the temp directory used by Gram.
pub fn temp_dir() -> &'static PathBuf {
    static TEMP_DIR: OnceLock<PathBuf> = OnceLock::new();
    TEMP_DIR.get_or_init(|| {
        if let Some(custom_dir) = CUSTOM_DATA_DIR.get() {
            return custom_dir.join("temp");
        }

        if cfg!(target_os = "macos") {
            return dirs::cache_dir()
                .expect("failed to determine cachesDirectory directory")
                .join("Gram");
        }

        if cfg!(target_os = "windows") {
            return dirs::cache_dir()
                .expect("failed to determine LocalAppData directory")
                .join("Gram");
        }

        if cfg!(any(target_os = "linux", target_os = "freebsd")) {
            return if let Ok(flatpak_xdg_cache) = std::env::var("FLATPAK_XDG_CACHE_HOME") {
                flatpak_xdg_cache.into()
            } else {
                dirs::cache_dir().expect("failed to determine XDG_CACHE_HOME directory")
            }
            .join("gram");
        }

        home_dir().join(".cache").join("gram")
    })
}

/// Returns the path to the hang traces directory.
pub fn hang_traces_dir() -> &'static PathBuf {
    static LOGS_DIR: OnceLock<PathBuf> = OnceLock::new();
    LOGS_DIR.get_or_init(|| data_dir().join("hang_traces"))
}

/// Returns the path to the logs directory.
///
/// When a custom data directory is set, this is `custom_dir/logs` on every platform.
/// Otherwise, this is `~/Library/Logs/Gram` on macOS and `data_dir()/logs` everywhere else.
pub fn logs_dir() -> &'static PathBuf {
    static LOGS_DIR: OnceLock<PathBuf> = OnceLock::new();
    LOGS_DIR.get_or_init(|| {
        logs_dir_from(
            CUSTOM_DATA_DIR.get().map(PathBuf::as_path),
            data_dir(),
            cfg!(target_os = "macos"),
        )
    })
}

/// Resolves the logs directory for a given custom override, data directory, and platform.
///
/// The platform is a parameter (rather than a `cfg!` inside) so that every branch can be
/// exercised on any host OS by tests.
fn logs_dir_from(custom_data_dir: Option<&Path>, data_dir: &Path, is_macos: bool) -> PathBuf {
    if let Some(custom_dir) = custom_data_dir {
        custom_dir.join("logs")
    } else if is_macos {
        home_dir().join("Library/Logs/Gram")
    } else {
        data_dir.join("logs")
    }
}

/// Returns the path to the Gram server directory on this SSH host.
pub fn remote_server_state_dir() -> &'static PathBuf {
    static REMOTE_SERVER_STATE: OnceLock<PathBuf> = OnceLock::new();
    REMOTE_SERVER_STATE.get_or_init(|| data_dir().join("server_state"))
}

/// Returns the path to the `Gram.log` file.
pub fn log_file() -> &'static PathBuf {
    static LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
    LOG_FILE.get_or_init(|| logs_dir().join("Gram.log"))
}

/// Returns the path to the `Gram.log.old` file.
pub fn old_log_file() -> &'static PathBuf {
    static OLD_LOG_FILE: OnceLock<PathBuf> = OnceLock::new();
    OLD_LOG_FILE.get_or_init(|| logs_dir().join("Gram.log.old"))
}

/// Returns the path to the database directory.
pub fn database_dir() -> &'static PathBuf {
    static DATABASE_DIR: OnceLock<PathBuf> = OnceLock::new();
    DATABASE_DIR.get_or_init(|| data_dir().join("db"))
}

/// Returns the path to the crashes directory, if it exists for the current platform.
pub fn crashes_dir() -> &'static Option<PathBuf> {
    static CRASHES_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    CRASHES_DIR.get_or_init(|| cfg!(target_os = "macos").then_some(home_dir().join("Library/Logs/DiagnosticReports")))
}

/// Returns the path to the `settings.jsonc` file.
pub fn settings_file() -> &'static PathBuf {
    static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    SETTINGS_FILE.get_or_init(|| config_dir().join("settings.jsonc"))
}

/// Returns the path to the global settings file.
pub fn global_settings_file() -> &'static PathBuf {
    static GLOBAL_SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    GLOBAL_SETTINGS_FILE.get_or_init(|| config_dir().join("global_settings.jsonc"))
}

/// Returns the path to the `settings_backup.json` file.
pub fn settings_backup_file() -> &'static PathBuf {
    static SETTINGS_FILE: OnceLock<PathBuf> = OnceLock::new();
    SETTINGS_FILE.get_or_init(|| config_dir().join("settings_backup.jsonc"))
}

/// Returns the path to the `keymap.json` file.
pub fn keymap_file() -> &'static PathBuf {
    static KEYMAP_FILE: OnceLock<PathBuf> = OnceLock::new();
    KEYMAP_FILE.get_or_init(|| config_dir().join("keymap.jsonc"))
}

/// Returns the path to the `keymap_backup.json` file.
pub fn keymap_backup_file() -> &'static PathBuf {
    static KEYMAP_FILE: OnceLock<PathBuf> = OnceLock::new();
    KEYMAP_FILE.get_or_init(|| config_dir().join("keymap_backup.jsonc"))
}

/// Returns the path to the `tasks.jsonc` file.
pub fn tasks_file() -> &'static PathBuf {
    static TASKS_FILE: OnceLock<PathBuf> = OnceLock::new();
    TASKS_FILE.get_or_init(|| config_dir().join("tasks.jsonc"))
}

/// Returns the path to the `debug.json` file.
pub fn debug_scenarios_file() -> &'static PathBuf {
    static DEBUG_SCENARIOS_FILE: OnceLock<PathBuf> = OnceLock::new();
    DEBUG_SCENARIOS_FILE.get_or_init(|| config_dir().join("debug.jsonc"))
}

/// Returns the path to the user extensions directory.
///
/// This is where user-installed extensions are stored.
pub fn user_extensions_dir() -> &'static PathBuf {
    static EXTENSIONS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTENSIONS_DIR.get_or_init(|| data_dir().join("extensions"))
}

/// Returns the path to the (optional) system extensions directory.
///
/// This is where system-installed extensions are stored.
pub fn system_extensions_dir() -> &'static Option<PathBuf> {
    static SYSTEM_EXTENSIONS_DIR: OnceLock<Option<PathBuf>> = OnceLock::new();
    SYSTEM_EXTENSIONS_DIR.get_or_init(|| match std::env::var("GRAM_SYSTEM_EXTENSIONS_DIR") {
        Ok(dir) => Some(dir.into()),
        Err(_) => option_env!("GRAM_SYSTEM_EXTENSIONS_DIR").map(|dir| dir.into()),
    })
}

/// This is where installed extensions are stored on a remote.
pub fn remote_extensions_dir() -> &'static PathBuf {
    static EXTENSIONS_DIR: OnceLock<PathBuf> = OnceLock::new();
    EXTENSIONS_DIR.get_or_init(|| data_dir().join("remote_extensions"))
}

/// This is where installed extensions are uploaded on a remote.
pub fn remote_extensions_uploads_dir() -> &'static PathBuf {
    static UPLOAD_DIR: OnceLock<PathBuf> = OnceLock::new();
    UPLOAD_DIR.get_or_init(|| remote_extensions_dir().join("uploads"))
}

/// Returns the path to the themes directory.
///
/// This is where themes that are not provided by extensions are stored.
pub fn themes_dir() -> &'static PathBuf {
    static THEMES_DIR: OnceLock<PathBuf> = OnceLock::new();
    THEMES_DIR.get_or_init(|| config_dir().join("themes"))
}

/// Returns the path to the snippets directory.
pub fn snippets_dir() -> &'static PathBuf {
    static SNIPPETS_DIR: OnceLock<PathBuf> = OnceLock::new();
    SNIPPETS_DIR.get_or_init(|| config_dir().join("snippets"))
}

/// Returns the path to the languages directory.
///
/// This is where language servers are downloaded to for languages built-in to Gram.
pub fn languages_dir() -> &'static PathBuf {
    static LANGUAGES_DIR: OnceLock<PathBuf> = OnceLock::new();
    LANGUAGES_DIR.get_or_init(|| data_dir().join("languages"))
}

/// Returns the path to the debug adapters directory
///
/// This is where debug adapters are downloaded to for DAPs that are built-in to Gram.
pub fn debug_adapters_dir() -> &'static PathBuf {
    static DEBUG_ADAPTERS_DIR: OnceLock<PathBuf> = OnceLock::new();
    DEBUG_ADAPTERS_DIR.get_or_init(|| data_dir().join("debug_adapters"))
}

/// Returns the path to the default Prettier directory.
pub fn default_prettier_dir() -> &'static PathBuf {
    static DEFAULT_PRETTIER_DIR: OnceLock<PathBuf> = OnceLock::new();
    DEFAULT_PRETTIER_DIR.get_or_init(|| data_dir().join("prettier"))
}

/// Returns the relative path to a `.gram` folder within a project.
pub fn local_settings_folder_name() -> &'static str {
    ".gram"
}

/// Returns the relative path to a `.vscode` folder within a project.
pub fn local_vscode_folder_name() -> &'static str {
    ".vscode"
}

/// Returns the relative path to a `.vscodium` folder within a project.
pub fn local_vscodium_folder_name() -> &'static str {
    ".vscodium"
}

/// Returns the relative path to a `settings.jsonc` file within a project.
pub fn local_settings_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".gram/settings.jsonc").unwrap());
    *CACHED
}

/// Returns the relative path to a `tasks.jsonc` file within a project.
pub fn local_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".gram/tasks.jsonc").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/tasks.json` file within a project.
pub fn local_vscode_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".vscode/tasks.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/tasks.json` file within a project.
pub fn local_vscodium_tasks_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".vscodium/tasks.json").unwrap());
    *CACHED
}

pub fn debug_task_file_name() -> &'static str {
    "debug.jsonc"
}

pub fn task_file_name() -> &'static str {
    "tasks.jsonc"
}

/// Returns the relative path to a `debug.json` file within a project.
/// .gram/debug.json
pub fn local_debug_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".gram/debug.jsonc").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/launch.json` file within a project.
pub fn local_vscode_launch_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".vscode/launch.json").unwrap());
    *CACHED
}

/// Returns the relative path to a `.vscode/launch.json` file within a project.
pub fn local_vscodium_launch_file_relative_path() -> &'static RelPath {
    static CACHED: LazyLock<&'static RelPath> = LazyLock::new(|| RelPath::unix(".vscodium/launch.json").unwrap());
    *CACHED
}

pub fn user_ssh_config_file() -> PathBuf {
    home_dir().join(".ssh/config")
}

pub fn global_ssh_config_file() -> Option<&'static Path> {
    if cfg!(windows) {
        None
    } else {
        Some(Path::new("/etc/ssh/ssh_config"))
    }
}

/// Returns candidate paths for the vscode user settings file
pub fn vscode_settings_file_paths() -> Vec<PathBuf> {
    let mut paths = vscode_user_data_paths();
    for path in paths.iter_mut() {
        path.push("User/settings.json");
    }
    paths
}

/// Returns candidate paths for the cursor user settings file
pub fn cursor_settings_file_paths() -> Vec<PathBuf> {
    let mut paths = cursor_user_data_paths();
    for path in paths.iter_mut() {
        path.push("User/settings.json");
    }
    paths
}

fn vscode_user_data_paths() -> Vec<PathBuf> {
    // https://github.com/microsoft/vscode/blob/23e7148cdb6d8a27f0109ff77e5b1e019f8da051/src/vs/platform/environment/node/userDataPath.ts#L45
    const VSCODE_PRODUCT_NAMES: &[&str] = &[
        "Code",
        "Code - OSS",
        "VSCodium",
        "Code Dev",
        "Code - OSS Dev",
        "code-oss-dev",
    ];
    let mut paths = Vec::new();
    if let Ok(portable_path) = env::var("VSCODE_PORTABLE") {
        paths.push(Path::new(&portable_path).join("user-data"));
    }
    if let Ok(vscode_appdata) = env::var("VSCODE_APPDATA") {
        for product_name in VSCODE_PRODUCT_NAMES {
            paths.push(Path::new(&vscode_appdata).join(product_name));
        }
    }
    for product_name in VSCODE_PRODUCT_NAMES {
        add_vscode_user_data_paths(&mut paths, product_name);
    }
    paths
}

fn cursor_user_data_paths() -> Vec<PathBuf> {
    let mut paths = Vec::new();
    add_vscode_user_data_paths(&mut paths, "Cursor");
    paths
}

fn add_vscode_user_data_paths(paths: &mut Vec<PathBuf>, product_name: &str) {
    if cfg!(target_os = "macos") {
        paths.push(home_dir().join("Library/Application Support").join(product_name));
    } else if cfg!(target_os = "windows") {
        if let Some(data_local_dir) = dirs::data_local_dir() {
            paths.push(data_local_dir.join(product_name));
        }
        if let Some(data_dir) = dirs::data_dir() {
            paths.push(data_dir.join(product_name));
        }
    } else {
        paths.push(
            dirs::config_dir()
                .unwrap_or(home_dir().join(".config"))
                .join(product_name),
        );
    }
}

#[cfg(any(test, feature = "test-support"))]
#[expect(
    clippy::unnecessary_wraps,
    reason = "The other version of this function can actually return None."
)]
pub fn global_gitignore_path() -> Option<PathBuf> {
    Some(home_dir().join(".config").join("git").join("ignore"))
}

#[cfg(not(any(test, feature = "test-support")))]
pub fn global_gitignore_path() -> Option<PathBuf> {
    static GLOBAL_GITIGNORE_PATH: OnceLock<Option<PathBuf>> = OnceLock::new();
    GLOBAL_GITIGNORE_PATH
        .get_or_init(::ignore::gitignore::gitconfig_excludes_path)
        .clone()
}

#[cfg(test)]
mod portable_tests {
    use super::*;

    #[test]
    fn custom_data_dir_redirects_config_data_logs_and_temp() {
        let dir = tempfile::tempdir().unwrap();
        let dir_str = dir.path().to_string_lossy().into_owned();
        set_custom_data_dir(&dir_str);

        assert!(config_dir().starts_with(dir.path()));
        assert!(data_dir().starts_with(dir.path()));
        assert!(temp_dir().starts_with(dir.path()));
        assert!(logs_dir().starts_with(dir.path()));
        assert!(hang_traces_dir().starts_with(dir.path()));
        assert!(database_dir().starts_with(dir.path()));
        assert!(user_extensions_dir().starts_with(dir.path()));
    }

    #[test]
    fn logs_dir_honors_custom_data_dir_on_every_platform() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("default-data");
        let expected = dir.path().join("logs");

        for is_macos in [true, false] {
            assert_eq!(logs_dir_from(Some(dir.path()), &data_dir, is_macos), expected);
        }
    }

    #[test]
    fn logs_dir_keeps_defaults_without_custom_data_dir() {
        let dir = tempfile::tempdir().unwrap();
        let data_dir = dir.path().join("data");

        // macOS keeps its per-user Logs location, which is outside the data directory.
        let macos = logs_dir_from(None, &data_dir, true);
        assert!(macos.ends_with("Library/Logs/Gram"));
        assert!(!macos.starts_with(&data_dir));

        // Other platforms stay under the resolved data directory.
        assert_eq!(logs_dir_from(None, &data_dir, false), data_dir.join("logs"));
    }

    #[test]
    fn portable_marker_and_feature_detection() {
        let dir = tempfile::tempdir().unwrap();
        assert!(!has_portable_marker(dir.path()));
        assert!(!has_offline_marker(dir.path()));

        std::fs::write(dir.path().join("portable.txt"), "").unwrap();
        std::fs::write(dir.path().join("offline.txt"), "").unwrap();
        assert!(has_portable_marker(dir.path()));
        assert!(has_offline_marker(dir.path()));
        assert_eq!(resolve_portable_data_dir(dir.path()), Some(dir.path().join("data")));

        #[cfg(feature = "portable-offline")]
        {
            assert!(is_portable_mode());
            assert!(is_offline_mode());
        }
    }
}
