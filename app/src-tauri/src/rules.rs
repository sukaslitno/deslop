//! Exact, owned cache paths. This module deliberately never discovers a
//! project artifact by folder name: every returned path is a cache leaf below
//! a known application/tool location (or a user-configured tool cache env var).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
#[cfg(not(windows))]
use std::time::{Duration, SystemTime};

/// Minimum age before loose log files inside `~/Library/Logs` become cleanup
/// candidates, preventing deletion of active or just-rotated logs.
#[cfg(not(windows))]
pub const MAC_LOG_MIN_AGE_SECS: u64 = 24 * 60 * 60;

#[cfg(not(windows))]
const MAX_MAC_LOG_FILES: usize = 256;

const ALL_RULE_IDS: &[&str] = &[
    "claude",
    "codex",
    "editors",
    "appcache",
    "pkg",
    "xcode",
    "hf",
    "browsers",
    "devcaches",
    "maclogs",
    "review_models",
    "review_dev",
];

#[cfg(all(not(windows), not(test)))]
const CACHE_ENV_KEYS: &[&str] = &[
    "XDG_CACHE_HOME",
    "UV_CACHE_DIR",
    "HOMEBREW_CACHE",
    "NPM_CONFIG_CACHE",
    "npm_config_cache",
    "PNPM_HOME",
    "CARGO_HOME",
    "RUSTUP_HOME",
    "HF_HOME",
    "PIP_CACHE_DIR",
    "BUN_INSTALL",
    "GOCACHE",
    "GOMODCACHE",
    "GRADLE_USER_HOME",
    "ANDROID_HOME",
    "OLLAMA_MODELS",
    "YARN_CACHE_FOLDER",
    "PLAYWRIGHT_BROWSERS_PATH",
];

/// Snapshot of cache-location environment variables so unit tests stay
/// isolated from the host machine's shell environment.
#[derive(Clone, Debug, Default)]
pub struct RuleEnv {
    #[cfg_attr(windows, allow(dead_code))]
    vars: BTreeMap<String, String>,
}

impl RuleEnv {
    #[cfg(test)]
    pub fn empty() -> Self {
        Self::default()
    }

    #[cfg(not(test))]
    pub fn from_process() -> Self {
        #[cfg(not(windows))]
        {
            let mut vars = BTreeMap::new();
            for &key in CACHE_ENV_KEYS {
                if let Some(value) = std::env::var_os(key) {
                    let text = value.to_string_lossy().trim().to_string();
                    if !text.is_empty() {
                        vars.insert(key.to_string(), text);
                    }
                }
            }
            Self { vars }
        }
        #[cfg(windows)]
        {
            Self::default()
        }
    }

    #[cfg(test)]
    pub fn from_pairs<K: Into<String>, V: Into<String>>(
        pairs: impl IntoIterator<Item = (K, V)>,
    ) -> Self {
        let vars = pairs
            .into_iter()
            .map(|(k, v)| (k.into(), v.into()))
            .filter(|(_, v)| !v.trim().is_empty())
            .collect();
        Self { vars }
    }

    #[cfg(not(windows))]
    pub fn get(&self, key: &str) -> Option<&str> {
        self.vars
            .get(key)
            .map(String::as_str)
            .filter(|v| !v.is_empty())
    }

    #[cfg(not(windows))]
    pub fn get_path(&self, key: &str, home: &Path) -> Option<PathBuf> {
        let raw = self.get(key)?.trim();
        if raw.is_empty() {
            return None;
        }
        if raw == "~" {
            return Some(home.to_path_buf());
        }
        if let Some(rest) = raw.strip_prefix("~/") {
            return Some(home.join(rest));
        }
        Some(PathBuf::from(raw))
    }
}

pub fn default_env() -> RuleEnv {
    #[cfg(test)]
    {
        RuleEnv::empty()
    }
    #[cfg(not(test))]
    {
        RuleEnv::from_process()
    }
}

/// Discovered paths for one rule together with paths that could not be
/// inspected because of OS/TCC permissions (`EACCES` / `EPERM`).
#[derive(Debug, Default)]
pub struct RulePaths {
    pub paths: Vec<PathBuf>,
    pub denied: Vec<PathBuf>,
}

pub fn is_permission_denied(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::PermissionDenied {
        return true;
    }
    #[cfg(unix)]
    if matches!(error.raw_os_error(), Some(1 | 13)) {
        return true;
    }
    false
}

/// Checks each candidate via `fs::symlink_metadata` so `PermissionDenied`
/// (such as macOS TCC/Full Disk Access) is reported instead of silently
/// disappearing like `Path::exists()` would do.
fn collect_checked(raw_paths: Vec<PathBuf>, initial_denied: Vec<PathBuf>) -> RulePaths {
    let mut seen = BTreeSet::new();
    let mut seen_denied: BTreeSet<PathBuf> = initial_denied.iter().cloned().collect();
    let mut out = RulePaths {
        paths: Vec::new(),
        denied: initial_denied,
    };
    for path in raw_paths {
        if !seen.insert(path.clone()) {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(_) => out.paths.push(path),
            Err(error) if is_permission_denied(&error) => {
                if seen_denied.insert(path.clone()) {
                    out.denied.push(path);
                }
            }
            Err(_) => {}
        }
    }
    out
}

#[cfg(any(not(windows), test))]
fn read_dir_checked(dir: &Path, denied: &mut Vec<PathBuf>) -> Vec<fs::DirEntry> {
    match fs::read_dir(dir) {
        Ok(entries) => entries.flatten().collect(),
        Err(error) if is_permission_denied(&error) => {
            if !denied.iter().any(|existing| existing == dir) {
                denied.push(dir.to_path_buf());
            }
            Vec::new()
        }
        Err(_) => Vec::new(),
    }
}

#[cfg(test)]
pub fn paths_for(rule_id: &str, home: &Path) -> Vec<PathBuf> {
    paths_for_with_env(rule_id, home, &default_env()).paths
}

pub fn paths_for_with_env(rule_id: &str, home: &Path, env: &RuleEnv) -> RulePaths {
    #[cfg(windows)]
    {
        let _ = env;
        return windows_paths_for(rule_id, home);
    }
    #[cfg(not(windows))]
    paths_for_macos(rule_id, home, env)
}

#[cfg(not(windows))]
fn push_pnpm_stores(paths: &mut Vec<PathBuf>, base: &Path, denied: &mut Vec<PathBuf>) {
    let store = base.join("store");
    for entry in read_dir_checked(&store, denied) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('v') && entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            paths.push(entry.path());
        }
    }
}

#[cfg(not(windows))]
fn paths_for_macos(rule_id: &str, home: &Path, env: &RuleEnv) -> RulePaths {
    let path = |relative: &str| home.join(relative);
    let xdg = env.get_path("XDG_CACHE_HOME", home);
    let mut denied = Vec::new();
    let raw = match rule_id {
        "claude" => [".claude/shell-snapshots", ".claude/logs", ".claude/statsig"]
            .into_iter()
            .map(path)
            .collect(),
        "codex" => [".codex/log", ".codex/logs", ".cache/codex-runtimes"]
            .into_iter()
            .map(path)
            .collect(),
        "editors" => editor_cache_paths(home),
        "appcache" => app_cache_paths_raw(home, &mut denied),
        "pkg" => {
            let mut paths: Vec<PathBuf> = [
                // `.npm/_npx` is deliberately absent: it holds the packages of
                // running `npx` commands, and removing it breaks them.
                ".npm/_cacache",
                ".bun/install/cache",
                ".cache/uv",
                ".cache/pip",
                "Library/Caches/pip",
                "Library/Caches/pnpm",
                "Library/Caches/JetBrains",
                "Library/Caches/ms-playwright",
                "Library/Caches/Homebrew",
            ]
            .into_iter()
            .map(path)
            .collect();
            push_pnpm_stores(&mut paths, &home.join("Library/pnpm"), &mut denied);
            if let Some(ref xdg_dir) = xdg {
                paths.push(xdg_dir.join("uv"));
                paths.push(xdg_dir.join("pip"));
                paths.push(xdg_dir.join("pnpm"));
            }
            if let Some(npm_cache) = env
                .get_path("NPM_CONFIG_CACHE", home)
                .or_else(|| env.get_path("npm_config_cache", home))
            {
                paths.push(npm_cache.join("_cacache"));
            }
            if let Some(bun) = env.get_path("BUN_INSTALL", home) {
                paths.push(bun.join("install/cache"));
            }
            if let Some(uv) = env.get_path("UV_CACHE_DIR", home) {
                paths.push(uv);
            }
            if let Some(pip) = env.get_path("PIP_CACHE_DIR", home) {
                paths.push(pip);
            }
            if let Some(pnpm_home) = env.get_path("PNPM_HOME", home) {
                push_pnpm_stores(&mut paths, &pnpm_home, &mut denied);
            }
            if let Some(brew) = env.get_path("HOMEBREW_CACHE", home) {
                paths.push(brew);
            }
            if let Some(pw_raw) = env.get("PLAYWRIGHT_BROWSERS_PATH") {
                if pw_raw != "0" {
                    if let Some(pw) = env.get_path("PLAYWRIGHT_BROWSERS_PATH", home) {
                        paths.push(pw);
                    }
                }
            }
            paths
        }
        "xcode" => [
            "Library/Developer/Xcode/DerivedData",
            "Library/Developer/Xcode/ModuleCache.noindex",
            "Library/Developer/Xcode/UserData/Previews/Simulator Devices",
            "Library/Developer/Xcode/iOS DeviceSupport",
            "Library/Developer/Xcode/watchOS DeviceSupport",
            "Library/Developer/Xcode/tvOS DeviceSupport",
            "Library/Developer/Xcode/visionOS DeviceSupport",
            "Library/Developer/CoreDevice/Caches",
            "Library/Developer/CoreDevice/Symbols",
            "Library/Developer/CoreSimulator/Caches",
            "Library/Developer/CoreSimulator/Temp",
            "Library/Developer/CoreSimulator/Devices",
        ]
        .into_iter()
        .map(path)
        .collect(),
        "hf" => {
            let mut paths: Vec<PathBuf> = [".cache/huggingface/hub", ".cache/huggingface/datasets"]
                .into_iter()
                .map(path)
                .collect();
            if let Some(ref xdg_dir) = xdg {
                paths.push(xdg_dir.join("huggingface/hub"));
                paths.push(xdg_dir.join("huggingface/datasets"));
            }
            if let Some(hf) = env.get_path("HF_HOME", home) {
                paths.push(hf.join("hub"));
                paths.push(hf.join("datasets"));
            }
            paths
        }
        "browsers" => browser_cache_paths(home, &mut denied),
        "devcaches" => dev_cache_paths(home, env, xdg.as_deref(), &mut denied),
        "maclogs" => mac_system_paths(home, &mut denied),
        // Review-only: shown, never deleted (the rules are RED / Manual).
        "review_models" => {
            let mut paths: Vec<PathBuf> = [
                ".ollama/models",
                ".lmstudio/models",
                ".cache/lm-studio/models",
            ]
            .into_iter()
            .map(path)
            .collect();
            if let Some(ollama) = env.get_path("OLLAMA_MODELS", home) {
                paths.push(ollama);
            }
            paths
        }
        "review_dev" => {
            let mut paths: Vec<PathBuf> = [
                "Library/Application Support/MobileSync/Backup",
                "Library/Developer/Xcode/Archives",
                ".android/avd",
                "Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw",
                ".orbstack/data/data.img",
                ".colima/_lima",
                "Library/Application Support/Claude/vm_bundles",
            ]
            .into_iter()
            .map(path)
            .collect();
            // Check TCC-protected backup directory readability even when stat succeeds.
            let mobilesync = home.join("Library/Application Support/MobileSync/Backup");
            if fs::symlink_metadata(&mobilesync).is_ok_and(|m| m.is_dir()) {
                let _ = read_dir_checked(&mobilesync, &mut denied);
            }
            // Google DriveFS `content_cache` may hold locally edited files
            // waiting to upload, so keep it manual-only (RED) for inspection.
            let drivefs = home.join("Library/Application Support/Google/DriveFS");
            for entry in read_dir_checked(&drivefs, &mut denied) {
                let name = entry.file_name();
                let name = name.to_string_lossy();
                if !name.is_empty()
                    && name.bytes().all(|b| b.is_ascii_digit())
                    && entry.file_type().is_ok_and(|ft| ft.is_dir())
                {
                    paths.push(entry.path().join("content_cache"));
                }
            }
            paths
        }
        _ => Vec::new(),
    };
    collect_checked(raw, denied)
}

#[cfg(windows)]
fn windows_paths_for(rule_id: &str, home: &Path) -> RulePaths {
    #[cfg(test)]
    {
        let local = home.join("AppData/Local");
        let roaming = home.join("AppData/Roaming");
        return collect_checked(
            windows_paths_for_locations(rule_id, home, Some(&local), Some(&roaming)),
            Vec::new(),
        );
    }
    #[cfg(not(test))]
    {
        let local = std::env::var_os("LOCALAPPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        let roaming = std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from);
        collect_checked(
            windows_paths_for_locations(rule_id, home, local.as_deref(), roaming.as_deref()),
            Vec::new(),
        )
    }
}

#[cfg(windows)]
pub(crate) fn windows_paths_for_locations(
    rule_id: &str,
    _home: &Path,
    local: Option<&Path>,
    roaming: Option<&Path>,
) -> Vec<PathBuf> {
    // Each path is an owned cache leaf. We deliberately never search for a
    // generic directory named Cache or delete `pnpm-store/v3/files` directly
    // (which would corrupt pnpm's adjacent `index/` and `metadata/`).
    let mut paths = Vec::new();
    match rule_id {
        "claude" | "codex" => {}
        "editors" => {
            if let Some(roaming) = roaming {
                paths.extend([
                    roaming.join("Code/Cache"),
                    roaming.join("Code/CachedData"),
                    roaming.join("Cursor/Cache"),
                    roaming.join("Cursor/CachedData"),
                ]);
            }
        }
        "appcache" => {
            if let Some(roaming) = roaming {
                paths.extend([
                    roaming.join("Slack/Cache"),
                    roaming.join("Slack/Code Cache"),
                ]);
            }
            if let Some(local) = local {
                paths.push(local.join("slack/Cache"));
            }
        }
        "pkg" => {
            if let Some(local) = local {
                paths.push(local.join("npm-cache"));
            }
        }
        _ => {}
    }
    paths
}

/// Returns a rule only for an exact, existing cache root owned by that rule.
/// This intentionally does not infer cleanup eligibility from a folder name or
/// from a descendant path: map coloring must not become delete authority.
#[cfg(test)]
pub fn exact_rule_for_path(path: &Path, home: &Path) -> Option<&'static str> {
    exact_rule_for_path_with_env(path, home, &default_env())
}

/// Precomputes canonical path -> owning rule ID once per snapshot so treemap
/// materialization stays O(N + R) instead of O(N * R * FS).
pub fn exact_rule_index_with_env(home: &Path, env: &RuleEnv) -> HashMap<PathBuf, &'static str> {
    let mut index = HashMap::new();
    for &rule_id in ALL_RULE_IDS {
        for candidate in paths_for_with_env(rule_id, home, env).paths {
            if let Ok(canonical) = candidate.canonicalize() {
                index.entry(canonical).or_insert(rule_id);
            }
        }
    }
    index
}

pub fn exact_rule_for_path_with_env(
    path: &Path,
    home: &Path,
    env: &RuleEnv,
) -> Option<&'static str> {
    let canonical = path.canonicalize().ok()?;
    ALL_RULE_IDS.iter().copied().find(|rule_id| {
        paths_for_with_env(rule_id, home, env)
            .paths
            .into_iter()
            .any(|candidate| {
                candidate
                    .canonicalize()
                    .is_ok_and(|candidate| candidate == canonical)
            })
    })
}

#[cfg(not(windows))]
fn editor_cache_paths(home: &Path) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for app in [
        "Cursor",
        "Code",
        "Code - Insiders",
        "Windsurf",
        "Antigravity",
    ] {
        for cache in [
            "CachedData",
            "Cache",
            "GPUCache",
            "Code Cache",
            "CachedExtensionVSIXs",
            "ShaderCache",
            "DawnWebGPUCache",
            "DawnGraphiteCache",
            "logs",
            "Crashpad/completed",
        ] {
            paths.push(home.join(format!("Library/Application Support/{app}/{cache}")));
        }
    }
    paths.push(home.join("Library/Caches/dev.zed.Zed"));
    paths.push(home.join("Library/Logs/Zed"));
    paths
}

#[cfg(any(not(windows), test))]
const ELECTRON_APP_LEAVES: &[&str] = &[
    "Cache",
    "Code Cache",
    "GPUCache",
    "DawnWebGPUCache",
    "DawnGraphiteCache",
    "Service Worker/CacheStorage",
    "Crashpad/completed",
];

#[cfg(any(not(windows), test))]
fn push_leaves(paths: &mut Vec<PathBuf>, root: PathBuf, leaves: &[&str]) {
    for leaf in leaves {
        paths.push(root.join(leaf));
    }
}

#[cfg(any(not(windows), test))]
#[allow(dead_code)]
pub fn app_cache_paths(home: &Path) -> Vec<PathBuf> {
    let mut denied = Vec::new();
    let raw = app_cache_paths_raw(home, &mut denied);
    collect_checked(raw, denied).paths
}

#[cfg(any(not(windows), test))]
fn app_cache_paths_raw(home: &Path, denied: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let support = home.join("Library/Application Support");
    let caches = home.join("Library/Caches");
    let mut paths = vec![
        caches.join("com.figma.Desktop"),
        caches.join("com.figma.Desktop.ShipIt"),
        caches.join("Arc"),
        caches.join("company.thebrowser.Browser"),
        caches.join("Dia"),
        caches.join("company.thebrowser.dia"),
        caches.join("company.thebrowser.dia.helper"),
        caches.join("LarkInternational"),
        caches.join("Codex"),
        // Both bundle ids exist on different machines (ChatGPT desktop and
        // the Codex desktop app).
        caches.join("com.openai.chat"),
        caches.join("com.openai.codex"),
        // Claude / Codex desktop apps (never anything under ~/.claude or ~/.codex).
        caches.join("com.anthropic.claudefordesktop"),
        home.join("Library/Logs/Claude"),
        support.join("Codex/Crashpad/pending"),
        support.join("discord/Cache"),
        support.join("discord/Code Cache"),
        support.join("discord/GPUCache"),
        support.join("discord/DawnWebGPUCache"),
        support.join("discord/DawnGraphiteCache"),
        caches.join("us.zoom.xos"),
        caches.join("ru.keepcoder.Telegram"),
        home.join("Library/Containers/ru.keepcoder.Telegram/Data/Library/Caches"),
        support.join("Telegram Desktop/tdata/user_data/cache"),
        support.join("Telegram Desktop/tdata/user_data/media_cache"),
        caches.join("notion.id"),
        caches.join("md.obsidian"),
        caches.join("com.microsoft.teams2"),
        home.join("Library/Containers/com.microsoft.teams2/Data/Library/Caches"),
        home.join("Library/Group Containers/UBF8T346G9.com.microsoft.teams/Library/Caches"),
        caches.join("com.spotify.client"),
        support.join("Spotify/PersistentCache"),
        caches.join("com.linear"),
        caches.join("com.raycast.macos"),
        support.join("Steam/htmlcache"),
        // Narrowed from `Steam/appcache` (which holds active client state) to `httpcache`.
        support.join("Steam/appcache/httpcache"),
        support.join("Steam/depotcache"),
        support.join("Steam/steamapps/shadercache"),
        support.join("Adobe/Common/Media Cache Files"),
        support.join("Adobe/Common/Media Cache"),
        caches.join("com.getdropbox.dropbox"),
        caches.join("com.google.GoogleDrive"),
        support.join("Google/DriveFS/Logs"),
        support.join("Google/DriveFS/Crashpad/completed"),
        caches.join("com.microsoft.OneDrive"),
    ];
    for root in [
        support.join("Slack"),
        home.join(
            "Library/Containers/com.tinyspeck.slackmacgap/Data/Library/Application Support/Slack",
        ),
        support.join("Claude"),
        support.join("Codex"),
        support.join("Figma"),
        support.join("Notion"),
        support.join("obsidian"),
        support.join("Linear"),
    ] {
        push_leaves(&mut paths, root, ELECTRON_APP_LEAVES);
    }
    append_profile_caches(
        &mut paths,
        &support.join("Figma/DesktopProfile"),
        [
            "Cache",
            "Code Cache",
            "GPUCache",
            "DawnWebGPUCache",
            "DawnGraphiteCache",
            "Service Worker/CacheStorage",
        ],
        denied,
    );
    for user_data in [support.join("Arc/User Data"), support.join("Dia/User Data")] {
        for leaf in CHROMIUM_ROOT_LEAVES {
            paths.push(user_data.join(leaf));
        }
        paths.push(user_data.join("Crashpad/completed"));
        append_chromium_profile_caches(&mut paths, &user_data, denied);
    }
    // Sandboxed Telegram for macOS (`appstore` / `stable` / `beta`).
    let tg_group = home.join("Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram");
    for channel in read_dir_checked(&tg_group, denied) {
        let name = channel.file_name();
        let name = name.to_string_lossy();
        if matches!(&*name, "Library" | "AgentHarness")
            || name.starts_with('.')
            || !channel.file_type().is_ok_and(|ft| ft.is_dir())
        {
            continue;
        }
        let channel_path = channel.path();
        paths.push(channel_path.join("temp"));
        paths.push(channel_path.join("logs"));
        for entry in read_dir_checked(&channel_path, denied) {
            let entry_name = entry.file_name();
            if entry_name.to_string_lossy().starts_with("account-")
                && entry.file_type().is_ok_and(|ft| ft.is_dir())
            {
                paths.push(entry.path().join("postbox/media"));
            }
        }
    }
    // Google DriveFS per-account thumbnail caches (`content_cache` stays in `review_dev`).
    let drivefs = support.join("Google/DriveFS");
    for entry in read_dir_checked(&drivefs, denied) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if !name.is_empty()
            && name.bytes().all(|b| b.is_ascii_digit())
            && entry.file_type().is_ok_and(|ft| ft.is_dir())
        {
            paths.push(entry.path().join("thumbnails_cache"));
        }
    }
    // Sparkle / Squirrel.Mac (`*.ShipIt`) / electron-updater (`*-updater`) caches.
    let explicit_roots: BTreeSet<PathBuf> = paths.iter().cloned().collect();
    for entry in read_dir_checked(&caches, denied) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.starts_with('.') {
            continue;
        }
        let entry_path = entry.path();
        if name == "org.sparkle-project.Sparkle"
            || name.ends_with(".ShipIt")
            || name.ends_with("-updater")
        {
            paths.push(entry_path);
        } else if !explicit_roots.contains(&entry_path)
            && !matches!(
                &*name,
                "com.apple.Safari"
                    | "com.apple.QuickLook.thumbnailcache"
                    | "com.kagi.kagimacOS"
                    | "app.zen-browser.zen"
                    | "Zen"
                    | "Firefox"
                    | "com.operasoftware.Opera"
                    | "dev.zed.Zed"
                    | "org.swift.swiftpm"
                    | "JetBrains"
                    | "ms-playwright"
                    | "Homebrew"
                    | "Yarn"
                    | "CocoaPods"
                    | "pypoetry"
                    | "go-build"
                    | "node-gyp"
                    | "pip"
                    | "pnpm"
            )
            && entry.file_type().is_ok_and(|ft| ft.is_dir())
        {
            let sparkle = entry_path.join("org.sparkle-project.Sparkle");
            if fs::symlink_metadata(&sparkle).is_ok() {
                paths.push(sparkle);
            }
        }
    }
    paths
}

#[cfg(any(not(windows), test))]
fn append_profile_caches<const N: usize>(
    paths: &mut Vec<PathBuf>,
    profiles: &Path,
    children: [&str; N],
    denied: &mut Vec<PathBuf>,
) {
    for entry in read_dir_checked(profiles, denied) {
        if !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        for child in children {
            paths.push(entry.path().join(child));
        }
    }
}

/// Chromium-family browsers. Only these known roots are enumerated; no folder
/// is discovered by name elsewhere.
#[cfg(not(windows))]
const CHROMIUM_BROWSERS: &[&str] = &[
    "Google/Chrome",
    "Google/Chrome Beta",
    "Google/Chrome Canary",
    "Google/Chrome Dev",
    "BraveSoftware/Brave-Browser",
    "BraveSoftware/Brave-Browser-Beta",
    "BraveSoftware/Brave-Browser-Nightly",
    "Microsoft Edge",
    "Microsoft Edge Beta",
    "Microsoft Edge Canary",
    "Microsoft Edge Dev",
    "Chromium",
    "Vivaldi",
];

/// Cache leaves directly under a Chromium user-data root (not profiles).
#[cfg(any(not(windows), test))]
const CHROMIUM_ROOT_LEAVES: &[&str] = &[
    "ShaderCache",
    "GrShaderCache",
    "GraphiteDawnCache",
    "GPUPersistentCache",
    "component_crx_cache",
    "extensions_crx_cache",
    "OptGuideOnDeviceModel",
    "optimization_guide_model_store",
];

#[cfg(not(windows))]
fn browser_cache_paths(home: &Path, denied: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut paths = Vec::new();
    for browser in CHROMIUM_BROWSERS {
        paths.push(home.join("Library/Caches").join(browser));
        let root = home.join("Library/Application Support").join(browser);
        for leaf in CHROMIUM_ROOT_LEAVES {
            paths.push(root.join(leaf));
        }
        paths.push(root.join("Crashpad/completed"));
        append_chromium_profile_caches(&mut paths, &root, denied);
    }
    // Opera keeps its profile directly in its Application Support root.
    paths.push(home.join("Library/Caches/com.operasoftware.Opera"));
    push_leaves(
        &mut paths,
        home.join("Library/Application Support/com.operasoftware.Opera"),
        &[
            "Cache",
            "Code Cache",
            "GPUCache",
            "DawnWebGPUCache",
            "DawnGraphiteCache",
            "ShaderCache",
            "GrShaderCache",
            "GraphiteDawnCache",
            "Service Worker/CacheStorage",
            "Crashpad/completed",
        ],
    );
    // Firefox: the cache root plus the per-profile cache2 directories.
    paths.push(home.join("Library/Caches/Firefox"));
    append_profile_caches(
        &mut paths,
        &home.join("Library/Application Support/Firefox/Profiles"),
        ["cache2"],
        denied,
    );
    // Zen (Gecko-based).
    paths.push(home.join("Library/Caches/Zen"));
    paths.push(home.join("Library/Caches/app.zen-browser.zen"));
    append_profile_caches(
        &mut paths,
        &home.join("Library/Application Support/zen/Profiles"),
        ["cache2"],
        denied,
    );
    // Orion (WebKit-based).
    paths.push(home.join("Library/Caches/com.kagi.kagimacOS"));
    // Safari (needs Full Disk Access; reported as YELLOW by the engine).
    for safari in [
        home.join("Library/Caches/com.apple.Safari"),
        home.join("Library/Containers/com.apple.Safari/Data/Library/Caches"),
    ] {
        // Without FDA `symlink_metadata` can still succeed on the directory
        // while `read_dir` returns EPERM; record the denied root explicitly.
        if fs::symlink_metadata(&safari).is_ok_and(|m| m.is_dir()) {
            let _ = read_dir_checked(&safari, denied);
        }
        paths.push(safari);
    }
    paths
}

/// Per-profile render caches of one Chromium user-data root. Cookies, Login
/// Data, Local Storage, IndexedDB and Sessions are never named here.
#[cfg(any(not(windows), test))]
fn append_chromium_profile_caches(
    paths: &mut Vec<PathBuf>,
    root: &Path,
    denied: &mut Vec<PathBuf>,
) {
    for entry in read_dir_checked(root, denied) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        let is_root_leaf = CHROMIUM_ROOT_LEAVES.contains(&&*name) || name == "Crashpad";
        if is_root_leaf || !entry.file_type().is_ok_and(|ft| ft.is_dir()) {
            continue;
        }
        for child in [
            "Code Cache",
            "GPUCache",
            "DawnCache",
            "DawnWebGPUCache",
            "DawnGraphiteCache",
            "GrShaderCache",
            "GraphiteDawnCache",
            "ShaderCache",
            "Service Worker/CacheStorage",
        ] {
            paths.push(entry.path().join(child));
        }
    }
}

#[cfg(not(windows))]
fn dev_cache_paths(
    home: &Path,
    env: &RuleEnv,
    xdg: Option<&Path>,
    denied: &mut Vec<PathBuf>,
) -> Vec<PathBuf> {
    let xdg_leaves = [
        "typescript",
        "node-gyp",
        "vite",
        "webpack",
        "eslint",
        "prettier",
        "ruff",
        "mypy",
        "torch",
        "prisma",
        "puppeteer",
        "whisper",
    ];
    let mut paths: Vec<PathBuf> = xdg_leaves
        .iter()
        .map(|leaf| home.join(".cache").join(leaf))
        .collect();
    if let Some(xdg_dir) = xdg {
        for leaf in xdg_leaves {
            paths.push(xdg_dir.join(leaf));
        }
    }
    paths.extend(
        [
            ".turbo/cache",
            ".parcel-cache",
            // Yarn v1 only; Yarn Berry's cache lives in projects and is untouched.
            "Library/Caches/Yarn",
            "Library/Caches/node-gyp",
            "Library/Caches/CocoaPods",
            "Library/Caches/pypoetry",
            "Library/Caches/org.swift.swiftpm",
            "Library/Caches/go-build",
            "go/pkg/mod/cache",
            ".cargo/registry/cache",
            ".cargo/registry/src",
            ".cargo/registry/index",
            ".cargo/git/db",
            ".cargo/git/checkouts",
            ".rustup/downloads",
            ".rustup/tmp",
            ".gradle/caches/build-cache-1",
            ".android/build-cache",
            ".android/cache",
        ]
        .into_iter()
        .map(|relative| home.join(relative)),
    );
    if let Some(yarn) = env.get_path("YARN_CACHE_FOLDER", home) {
        paths.push(yarn);
    }
    if let Some(gocache) = env.get_path("GOCACHE", home) {
        paths.push(gocache);
    }
    if let Some(gomod) = env.get_path("GOMODCACHE", home) {
        paths.push(gomod);
    }
    if let Some(cargo) = env.get_path("CARGO_HOME", home) {
        for rel in [
            "registry/cache",
            "registry/src",
            "registry/index",
            "git/db",
            "git/checkouts",
        ] {
            paths.push(cargo.join(rel));
        }
    }
    if let Some(rustup) = env.get_path("RUSTUP_HOME", home) {
        paths.push(rustup.join("downloads"));
        paths.push(rustup.join("tmp"));
    }
    if let Some(gradle) = env.get_path("GRADLE_USER_HOME", home) {
        paths.push(gradle.join("caches/build-cache-1"));
    }
    if let Some(android) = env.get_path("ANDROID_HOME", home) {
        // Never select SDK platforms or system-images; only transient caches.
        paths.push(android.join(".temp"));
        paths.push(android.join("build-cache"));
    }
    for entry in read_dir_checked(&home.join("Library/Caches/Google"), denied) {
        if entry
            .file_name()
            .to_string_lossy()
            .starts_with("AndroidStudio")
        {
            paths.push(entry.path());
        }
    }
    paths
}

#[cfg(not(windows))]
fn is_older_than(meta: &fs::Metadata, min_age: Duration) -> bool {
    meta.modified()
        .ok()
        .and_then(|modified| SystemTime::now().duration_since(modified).ok())
        .is_some_and(|age| age >= min_age)
}

/// macOS user-level logs and thumbnails. Removes only individual log files
/// older than 24 hours (never whole app log directories, `CrashReporter`,
/// `Library/Logs/Claude`, or `Library/Logs/Zed`, which `editors` owns).
/// `DiagnosticReports` and `shared-pasteboard` are surfaced separately as
/// YELLOW (review-only) by the engine.
#[cfg(not(windows))]
fn mac_system_paths(home: &Path, denied: &mut Vec<PathBuf>) -> Vec<PathBuf> {
    let mut paths = vec![
        home.join("Library/Caches/com.apple.QuickLook.thumbnailcache"),
        home.join(
            "Library/Group Containers/group.com.apple.coreservices.useractivityd/shared-pasteboard",
        ),
        home.join("Library/Logs/DiagnosticReports"),
    ];
    let min_age = Duration::from_secs(MAC_LOG_MIN_AGE_SECS);
    let mut log_count = 0usize;
    let mut push_log_file = |entry_path: PathBuf| -> bool {
        if log_count >= MAX_MAC_LOG_FILES {
            return false;
        }
        if let Ok(meta) = fs::symlink_metadata(&entry_path) {
            if meta.file_type().is_file() && is_older_than(&meta, min_age) {
                paths.push(entry_path);
                log_count += 1;
            }
        }
        log_count < MAX_MAC_LOG_FILES
    };
    'outer: for entry in read_dir_checked(&home.join("Library/Logs"), denied) {
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if matches!(
            &*name,
            "DiagnosticReports" | "Claude" | "CrashReporter" | "CoreTelephony" | "Zed"
        ) || name.starts_with('.')
        {
            continue;
        }
        let Ok(ft) = entry.file_type() else {
            continue;
        };
        if ft.is_file() {
            if !push_log_file(entry.path()) {
                break 'outer;
            }
        } else if ft.is_dir() {
            for child in read_dir_checked(&entry.path(), denied) {
                if child.file_name().to_string_lossy().starts_with('.') {
                    continue;
                }
                if child.file_type().is_ok_and(|cft| cft.is_file()) && !push_log_file(child.path())
                {
                    break 'outer;
                }
            }
        }
    }
    paths
}
