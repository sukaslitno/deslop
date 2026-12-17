//! Deslop backend — a fail-closed, snapshot-based cleanup engine.
//!
//! The WebView never supplies paths to `clean`.  A scan creates immutable
//! candidates in backend state; preflight locks an exact selection from that
//! snapshot; clean revalidates identity immediately before every deletion.

mod rules;

use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::ffi::{OsStr, OsString};
use std::fs;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
#[cfg(unix)]
use std::sync::OnceLock;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

const POLICY_FINGERPRINT: &str = "2026-12-17-snapshot-v4";
const PROTECTED_SUFFIXES: &[&[&str]] = &[
    &[".claude", "projects"],
    &[".claude", "todos"],
    &[".claude", "file-history"],
    &[".claude", "memory"],
    &[".claude", "agents"],
    &[".claude", "commands"],
    &[".claude", "skills"],
    &[".claude", "hooks"],
    &[".claude", "plugins"],
    &[".claude", "plans"],
    &[".codex", "sessions"],
    &[".codex", "skills"],
    &[".codex", "memories"],
    &[".codex", "archived_sessions"],
    &[".codex", "rules"],
    &[".codex", "sqlite"],
    &[".cursor"],
    &[".gemini"],
    &[".windsurf"],
    &[".codeium"],
    &[".agents"],
    &[".ssh"],
    &[".gnupg"],
    &[".aws"],
    &[".kube"],
    &["Library", "Keychains"],
    &["Library", "Mail"],
    &["Library", "Messages"],
];
const NEVER_NAMES: &[&str] = &[
    ".git",
    ".env",
    ".env.local",
    ".env.production",
    "package.json",
    "pnpm-lock.yaml",
    "package-lock.json",
    "yarn.lock",
    "bun.lock",
    "bun.lockb",
    "uv.lock",
    "poetry.lock",
    "go.mod",
    "go.sum",
    "Gemfile.lock",
    "Cargo.toml",
    "Cargo.lock",
    "Podfile",
    "requirements.txt",
    "pyproject.toml",
    "CLAUDE.md",
    "AGENTS.md",
    "mcp.json",
    ".npmrc",
    ".netrc",
    "id_ed25519",
    "settings.json",
    "settings.local.json",
    ".credentials.json",
    "config.toml",
    "auth.json",
];
const EXTERNAL_MEASUREMENT_TIMEOUT: Duration = Duration::from_secs(10);
const EXTERNAL_PROBE_TIMEOUT: Duration = Duration::from_secs(3);
/// One `lsof` call covers every SQLite family of a candidate. `lsof` walks the
/// descriptors of every process, which regularly takes several seconds on a
/// busy Mac, so this budget is deliberately larger than the per-process probe.
#[cfg(not(windows))]
const SQLITE_PROBE_TIMEOUT: Duration = Duration::from_secs(8);
const NATIVE_TOOL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_SAFE_SIZE_ENTRIES: usize = 1_000_000;
const EXCLUSIONS_SCHEMA_VERSION: u32 = 1;
const MAP_CACHE_SCHEMA_VERSION: u32 = 1;
const MAX_MAP_CACHE_BYTES: u64 = 16 * 1024 * 1024;
const RUN_SCHEMA_VERSION: u8 = 3;

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "UPPERCASE")]
enum Tier {
    Green,
    Yellow,
    Red,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "camelCase")]
#[allow(clippy::enum_variant_names)]
enum CleanupCategoryId {
    AgentCaches,
    EditorCaches,
    ApplicationCaches,
    PackageCaches,
    DeveloperCaches,
    ModelCaches,
    ProjectArtifacts,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ActionMethod {
    Delete,
    NativeTool,
    Manual,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProbeRequirement {
    None,
    Owner,
    /// Owner process check, then the Chromium/Electron `SingletonLock` of the
    /// owner's profile, then a cheap, bounded open-file check of top-level
    /// SQLite families. It never walks a whole cache tree.
    OwnerAndSqlite,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum NativeToolKind {
    PnpmStorePrune,
    UvCachePrune,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum ProjectArtifactKind {
    NodeModules,
    CargoTarget,
    NextBuild,
}

impl ProjectArtifactKind {
    fn directory(self) -> &'static str {
        match self {
            Self::NodeModules => "node_modules",
            Self::CargoTarget => "target",
            Self::NextBuild => ".next",
        }
    }
    fn owner(self) -> &'static str {
        match self {
            Self::NodeModules | Self::NextBuild => "Project Node build",
            Self::CargoTarget => "Project Rust build",
        }
    }
    fn restore(self) -> &'static str {
        match self {
            Self::NodeModules => "Run your package install command in this project.",
            Self::CargoTarget => "Run cargo build in this project.",
            Self::NextBuild => "Run the project's Next.js build command.",
        }
    }
}

impl NativeToolKind {
    fn program(self) -> &'static str {
        match self {
            Self::PnpmStorePrune => "pnpm",
            Self::UvCachePrune => "uv",
        }
    }
    fn scope_args(self) -> &'static [&'static str] {
        match self {
            Self::PnpmStorePrune => &["store", "path"],
            Self::UvCachePrune => &["cache", "dir"],
        }
    }
    fn execute_args(self) -> &'static [&'static str] {
        match self {
            Self::PnpmStorePrune => &["store", "prune"],
            Self::UvCachePrune => &["cache", "prune"],
        }
    }
    fn label(self) -> &'static str {
        match self {
            Self::PnpmStorePrune => "pnpm store prune",
            Self::UvCachePrune => "uv cache prune",
        }
    }
}

#[derive(Clone)]
struct NativeToolSnapshot {
    kind: NativeToolKind,
    /// Original discovered path (preserved on spawn so multi-call shims keep
    /// their expected `argv[0]`).
    invocation: PathBuf,
    /// Canonical target path pinned to `executable_identity`.
    executable: PathBuf,
    executable_identity: FileIdentity,
    scope: PathBuf,
    scope_identity: FileIdentity,
    version: String,
}

#[derive(Clone, Copy)]
struct Rule {
    id: &'static str,
    title: &'static str,
    tier: Tier,
    cleanup_category: CleanupCategoryId,
    owner: &'static str,
    action: ActionMethod,
    required_probe: ProbeRequirement,
    supported_on: &'static [&'static str],
    note: &'static str,
    restore: Option<&'static str>,
}

// Every enabled rule below resolves an exact, owned cache location.  Project
// output names (build/dist/target/etc.) are intentionally absent until they
// have a project-aware rule and fixture coverage.
const RULES: &[Rule] = &[
    Rule { id: "claude", title: "Claude Code cache", tier: Tier::Green, cleanup_category: CleanupCategoryId::AgentCaches, owner: "Claude Code", action: ActionMethod::Delete, required_probe: ProbeRequirement::None, supported_on: &["macos"], note: "Only shell snapshots, logs and statsig. Projects, memory, agents, skills, hooks, plugins, plans, todos and file history stay protected.", restore: None },
    Rule { id: "codex", title: "Codex logs and runtimes", tier: Tier::Yellow, cleanup_category: CleanupCategoryId::AgentCaches, owner: "Codex CLI", action: ActionMethod::Delete, required_probe: ProbeRequirement::None, supported_on: &["macos"], note: "Sessions, skills, memories, rules and sqlite stay protected. Runtimes download again on demand.", restore: Some("Run Codex again to download required runtimes.") },
    Rule { id: "editors", title: "Cursor / VS Code caches", tier: Tier::Green, cleanup_category: CleanupCategoryId::EditorCaches, owner: "Editor", action: ActionMethod::Delete, required_probe: ProbeRequirement::OwnerAndSqlite, supported_on: &["macos", "windows"], note: "Exact render caches only; settings and extensions are not selected.", restore: None },
    Rule { id: "appcache", title: "Known app caches", tier: Tier::Green, cleanup_category: CleanupCategoryId::ApplicationCaches, owner: "Application", action: ActionMethod::Delete, required_probe: ProbeRequirement::OwnerAndSqlite, supported_on: &["macos", "windows"], note: "Exact application cache roots only. Service Worker CacheStorage is review-only because an exact path alone does not prove it can be recreated.", restore: Some("Open the owning application after cleanup; it may recreate cache data.") },
    Rule { id: "pkg", title: "Package caches", tier: Tier::Green, cleanup_category: CleanupCategoryId::PackageCaches, owner: "Package tools", action: ActionMethod::Delete, required_probe: ProbeRequirement::Owner, supported_on: &["macos", "windows"], note: "Exact package-manager cache roots; projects are not selected.", restore: None },
    Rule { id: "xcode", title: "Xcode caches", tier: Tier::Green, cleanup_category: CleanupCategoryId::DeveloperCaches, owner: "Xcode", action: ActionMethod::Delete, required_probe: ProbeRequirement::Owner, supported_on: &["macos"], note: "Derived data and simulator cache are rebuilt by Xcode.", restore: None },
    Rule { id: "hf", title: "Hugging Face cache", tier: Tier::Yellow, cleanup_category: CleanupCategoryId::ModelCaches, owner: "Hugging Face", action: ActionMethod::Delete, required_probe: ProbeRequirement::Owner, supported_on: &["macos"], note: "Models and datasets are never selected automatically; their exact path alone does not prove recovery is safe.", restore: Some("Re-run the model or dataset download.") },
    Rule { id: "browsers", title: "Browser caches", tier: Tier::Green, cleanup_category: CleanupCategoryId::ApplicationCaches, owner: "Browser", action: ActionMethod::Delete, required_probe: ProbeRequirement::OwnerAndSqlite, supported_on: &["macos"], note: "Exact browser cache leaves only. Cookies, passwords, form data, local storage, IndexedDB and sessions are never selected.", restore: Some("Reopen the browser; it recreates its caches while you browse.") },
    Rule { id: "devcaches", title: "Developer tool caches", tier: Tier::Green, cleanup_category: CleanupCategoryId::PackageCaches, owner: "Developer tools", action: ActionMethod::Delete, required_probe: ProbeRequirement::Owner, supported_on: &["macos"], note: "Exact tool cache roots (TypeScript, Vite, webpack, ESLint, ruff, mypy, Yarn v1, Go, Cargo, Rustup, CocoaPods, Poetry, SwiftPM, Android build caches); projects are not selected.", restore: Some("The tool rebuilds its cache on the next run.") },
    Rule { id: "maclogs", title: "macOS logs and thumbnails", tier: Tier::Green, cleanup_category: CleanupCategoryId::ApplicationCaches, owner: "macOS", action: ActionMethod::Delete, required_probe: ProbeRequirement::None, supported_on: &["macos"], note: "User log files older than 24 hours and the QuickLook thumbnail cache. DiagnosticReports and shared-pasteboard require explicit review.", restore: None },
    Rule { id: "review_models", title: "Large local models (review only)", tier: Tier::Red, cleanup_category: CleanupCategoryId::ModelCaches, owner: "Local models", action: ActionMethod::Manual, required_probe: ProbeRequirement::None, supported_on: &["macos"], note: "Downloaded local models can be very large and are expensive to fetch again. Deslop shows them but never deletes them.", restore: Some("Remove models yourself with the owning app (for example `ollama rm`).") },
    Rule { id: "review_dev", title: "Data to review manually", tier: Tier::Red, cleanup_category: CleanupCategoryId::DeveloperCaches, owner: "Developer data", action: ActionMethod::Manual, required_probe: ProbeRequirement::None, supported_on: &["macos"], note: "iOS backups, Android emulators, Docker disk images and VM bundles may hold irreplaceable data. Deslop shows them but never deletes them.", restore: Some("Review and remove them yourself in Finder or the owning application.") },
    Rule { id: "project", title: "Selected project artifacts", tier: Tier::Green, cleanup_category: CleanupCategoryId::ProjectArtifacts, owner: "Project build", action: ActionMethod::Delete, required_probe: ProbeRequirement::Owner, supported_on: &["macos"], note: "Only selected project roots with confirmed build artifacts are checked; arbitrary build and dist folders are never candidates.", restore: Some("Use the project's normal build or install command to recreate artifacts.") },
];

#[derive(Clone, Serialize)]
struct Entry {
    id: String,
    path: String,
    owner: String,
    /// Per-entry tier; may be stricter than its category (e.g. Service Worker
    /// CacheStorage inside the GREEN application-cache category).
    tier: Tier,
    size: u64,
    size_known: bool,
    reason: String,
    scope: String,
    restore: Option<String>,
}

#[derive(Clone, Serialize)]
struct Category {
    id: String,
    title: String,
    tier: Tier,
    note: String,
    manual: Option<String>,
    entries: Vec<Entry>,
    total: u64,
}

#[derive(Clone, Serialize)]
struct ScanSnapshot {
    id: String,
    policy_fingerprint: String,
    categories: Vec<Category>,
    skipped_roots: Vec<String>,
    denied_paths: Vec<String>,
    full_disk_access: String,
    breakdown: CleanupBreakdownSnapshot,
}

#[derive(Clone, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
struct FullDiskAccessStatus {
    /// `"granted"` | `"denied"` | `"unknown"` | `"not_applicable"`.
    state: String,
    checked_paths: Vec<String>,
    denied_paths: Vec<String>,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CleanupBreakdownCategory {
    category_id: CleanupCategoryId,
    candidate_count: usize,
    measured_bytes: u64,
}

#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct CleanupBreakdownSnapshot {
    snapshot_id: String,
    volume_id: String,
    volume_capacity_bytes: u64,
    volume_available_bytes: u64,
    measurement_kind: String,
    completed_at: u64,
    scope: String,
    is_partial: bool,
    skipped_roots: Vec<String>,
    categories: Vec<CleanupBreakdownCategory>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct FileIdentity {
    volume: u64,
    file_id: [u8; 16],
    is_dir: bool,
}

#[cfg(unix)]
fn file_identity(meta: &fs::Metadata) -> FileIdentity {
    use std::os::unix::fs::MetadataExt;
    FileIdentity {
        volume: meta.dev(),
        file_id: {
            let mut file_id = [0; 16];
            file_id[..8].copy_from_slice(&meta.ino().to_le_bytes());
            file_id
        },
        is_dir: meta.is_dir(),
    }
}

#[cfg(all(not(unix), not(windows)))]
fn file_identity(meta: &fs::Metadata) -> FileIdentity {
    FileIdentity {
        volume: 0,
        file_id: [0; 16],
        is_dir: meta.is_dir(),
    }
}

#[cfg(not(windows))]
fn file_identity_from_path(_path: &Path, meta: &fs::Metadata) -> Result<FileIdentity, String> {
    Ok(file_identity(meta))
}

#[cfg(windows)]
fn file_identity_from_path(path: &Path, meta: &fs::Metadata) -> Result<FileIdentity, String> {
    use std::fs::OpenOptions;
    use std::os::windows::fs::OpenOptionsExt;
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Storage::FileSystem::{
        FileIdInfo, GetFileInformationByHandleEx, GetVolumeInformationByHandleW,
        FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO,
    };

    let flags = if meta.is_dir() {
        FILE_FLAG_BACKUP_SEMANTICS
    } else {
        0
    } | FILE_FLAG_OPEN_REPARSE_POINT;
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(flags)
        .open(path)
        .map_err(|error| format!("file identity handle unavailable: {error}"))?;
    let mut info: FILE_ID_INFO = unsafe { std::mem::zeroed() };
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileIdInfo,
            &mut info as *mut FILE_ID_INFO as *mut std::ffi::c_void,
            std::mem::size_of::<FILE_ID_INFO>() as u32,
        )
    };
    if ok == 0 {
        return Err("file identity unavailable; cleanup is disabled for this entry".into());
    }
    let mut filesystem = [0u16; 32];
    let volume_ok = unsafe {
        GetVolumeInformationByHandleW(
            file.as_raw_handle(),
            std::ptr::null_mut(),
            0,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            filesystem.as_mut_ptr(),
            filesystem.len() as u32,
        )
    };
    let filesystem = String::from_utf16_lossy(&filesystem)
        .trim_end_matches('\0')
        .to_ascii_uppercase();
    if volume_ok == 0 || filesystem != "NTFS" {
        return Err("cleanup identity is supported only on NTFS volumes".into());
    }
    if info.VolumeSerialNumber == 0 || info.FileId.Identifier.iter().all(|byte| *byte == 0) {
        return Err(
            "file identity is unreliable on this filesystem; cleanup is disabled for this entry"
                .into(),
        );
    }
    Ok(FileIdentity {
        volume: info.VolumeSerialNumber,
        file_id: info.FileId.Identifier,
        is_dir: meta.is_dir(),
    })
}

#[derive(Clone)]
struct CandidateInternal {
    id: String,
    snapshot_id: String,
    rule_id: String,
    owner: String,
    tier: Tier,
    action: ActionMethod,
    required_probe: ProbeRequirement,
    native_tool: Option<NativeToolSnapshot>,
    project_root: Option<PathBuf>,
    project_git_root: Option<PathBuf>,
    project_artifact: Option<ProjectArtifactKind>,
    canonical_path: PathBuf,
    identity: FileIdentity,
    size: u64,
    size_known: bool,
    reason: String,
    scope: String,
    restore: Option<String>,
    policy_fingerprint: String,
}

struct SnapshotInternal {
    candidates: BTreeMap<String, CandidateInternal>,
}
struct PreflightInternal {
    snapshot_id: String,
    requested_candidate_ids: BTreeSet<String>,
    candidate_ids: BTreeSet<String>,
    blocked_entries: Vec<Admission>,
    exclusion_revision: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CleanupExclusion {
    id: String,
    rule_id: String,
    owner: String,
    path: String,
    created_at: u64,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ExclusionsDocument {
    schema_version: u32,
    revision: u64,
    entries: Vec<CleanupExclusion>,
}

impl Default for ExclusionsDocument {
    fn default() -> Self {
        Self {
            schema_version: EXCLUSIONS_SCHEMA_VERSION,
            revision: 0,
            entries: Vec::new(),
        }
    }
}

struct EngineState {
    home: PathBuf,
    env: rules::RuleEnv,
    snapshots: BTreeMap<String, SnapshotInternal>,
    preflights: BTreeMap<String, PreflightInternal>,
    exclusions: ExclusionsDocument,
    /// Set when an existing `cleanup-exclusions.json` cannot be read or parsed.
    /// Preflight, cleanup, and exclusion writes fail closed until resolved so
    /// user exclusions are never silently dropped or overwritten.
    exclusions_error: Option<String>,
    counter: AtomicU64,
}

impl EngineState {
    fn new(home: PathBuf) -> Self {
        #[cfg(test)]
        let env = rules::RuleEnv::empty();
        #[cfg(not(test))]
        let env = rules::RuleEnv::from_process();
        Self::with_env(home, env)
    }
    fn with_env(home: PathBuf, env: rules::RuleEnv) -> Self {
        let (exclusions, exclusions_error) = match load_exclusions(&home) {
            Ok(doc) => (doc, None),
            Err(error) => (ExclusionsDocument::default(), Some(error)),
        };
        Self {
            exclusions,
            exclusions_error,
            home,
            env,
            snapshots: BTreeMap::new(),
            preflights: BTreeMap::new(),
            counter: AtomicU64::new(1),
        }
    }
    fn next_id(&self, kind: &str) -> String {
        format!("{kind}-{}", self.counter.fetch_add(1, Ordering::Relaxed))
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct ScanProgress {
    completed_rules: usize,
    total_rules: usize,
    stage: &'static str,
    completed_items: usize,
    total_items: usize,
    current_label: Option<String>,
    message: String,
}

#[derive(Clone, Serialize)]
struct ScanJobStatus {
    id: String,
    phase: String,
    stage: String,
    completed_rules: usize,
    total_rules: usize,
    completed_items: usize,
    total_items: usize,
    current_label: Option<String>,
    message: String,
    snapshot: Option<ScanSnapshot>,
    error: Option<String>,
}

struct ScanJobInternal {
    status: ScanJobStatus,
    cancel: Arc<AtomicBool>,
}

#[derive(Clone, Serialize)]
struct TreeJobStatus {
    id: String,
    phase: String,
    visited_nodes: usize,
    scanned_bytes: u64,
    current_folder: Option<String>,
    message: String,
    snapshot: Option<MapSnapshot>,
    error: Option<String>,
}

struct TreeJobInternal {
    status: TreeJobStatus,
    cancel: Arc<AtomicBool>,
}

struct AppState {
    // Immutable platform state stays outside the deletion/snapshot mutex so
    // status, preferences and map commands never wait on a long cleanup.
    home: PathBuf,
    engine: Arc<Mutex<EngineState>>,
    /// Serializes active `clean` runs without holding `engine` across disk I/O.
    clean_lock: Arc<Mutex<()>>,
    scan_jobs: Arc<Mutex<BTreeMap<String, ScanJobInternal>>>,
    tree_jobs: Arc<Mutex<BTreeMap<String, TreeJobInternal>>>,
    map_snapshots: Arc<Mutex<BTreeMap<String, MapSnapshotInternal>>>,
    active_run_id: Arc<Mutex<Option<String>>>,
    next_job: Arc<AtomicU64>,
}

fn canonical_home_from(value: Option<PathBuf>) -> Result<PathBuf, String> {
    let raw = value
        .ok_or_else(|| "HOME is unavailable; cleanup is disabled (fail closed)".to_string())?;
    let canonical = raw
        .canonicalize()
        .map_err(|e| format!("HOME cannot be canonicalized; cleanup is disabled: {e}"))?;
    if !canonical.is_dir() {
        return Err("HOME is not a directory; cleanup is disabled".into());
    }
    Ok(canonical)
}

fn canonical_home() -> Result<PathBuf, String> {
    #[cfg(windows)]
    {
        return canonical_home_from(std::env::var_os("USERPROFILE").map(PathBuf::from));
    }
    #[cfg(not(windows))]
    canonical_home_from(std::env::var_os("HOME").map(PathBuf::from))
}

fn expand_under_home(input: &str, home: &Path) -> PathBuf {
    input
        .strip_prefix("~/")
        .map(|rest| home.join(rest))
        .unwrap_or_else(|| {
            if input == "~" {
                home.to_path_buf()
            } else {
                PathBuf::from(input)
            }
        })
}

fn is_protected(path: &Path) -> bool {
    // Keep non-UTF-8 components as explicit `None` placeholders instead of
    // dropping them via `filter_map`, so an invalid segment can never collapse
    // unrelated neighbors into a match or skip a protected suffix.
    let parts: Vec<Option<&str>> = path
        .components()
        .map(|component| component.as_os_str().to_str())
        .collect();
    PROTECTED_SUFFIXES.iter().any(|needle| {
        parts.windows(needle.len()).any(|window| {
            window.iter().zip(needle.iter()).all(|(actual, expected)| {
                let Some(actual) = actual else {
                    return false;
                };
                #[cfg(any(windows, target_os = "macos"))]
                {
                    actual.eq_ignore_ascii_case(expected)
                }
                #[cfg(not(any(windows, target_os = "macos")))]
                {
                    actual == expected
                }
            })
        })
    })
}

fn is_never_name(name: &str) -> bool {
    #[cfg(any(windows, target_os = "macos"))]
    return NEVER_NAMES
        .iter()
        .any(|blocked| name.eq_ignore_ascii_case(blocked));
    #[cfg(not(any(windows, target_os = "macos")))]
    NEVER_NAMES.contains(&name)
}

fn is_never_os_name(name: &OsStr) -> bool {
    match name.to_str() {
        Some(text) => is_never_name(text),
        // Fail closed on non-UTF-8 file names so they cannot bypass `NEVER_NAMES`.
        None => true,
    }
}

fn probe_full_disk_access(home: &Path) -> FullDiskAccessStatus {
    #[cfg(not(target_os = "macos"))]
    {
        let _ = home;
        return FullDiskAccessStatus {
            state: "not_applicable".into(),
            checked_paths: Vec::new(),
            denied_paths: Vec::new(),
        };
    }
    #[cfg(target_os = "macos")]
    {
        let mut probes = vec![
            home.join("Library/Mail"),
            home.join("Library/Safari/Bookmarks.plist"),
            home.join("Library/Safari/CloudTabs.db"),
            home.join("Library/Application Support/com.apple.TCC/TCC.db"),
            home.join("Library/Caches/com.apple.Safari"),
            home.join("Library/Application Support/MobileSync/Backup"),
        ];
        if !cfg!(test) && canonical_home().is_ok_and(|real| real == home) {
            probes.push(PathBuf::from(
                "/Library/Application Support/com.apple.TCC/TCC.db",
            ));
        }
        let mut checked_paths = Vec::new();
        let mut denied_paths = Vec::new();
        for path in probes {
            match fs::symlink_metadata(&path) {
                Err(error) if error.kind() == io::ErrorKind::NotFound => continue,
                Err(error) if rules::is_permission_denied(&error) => {
                    checked_paths.push(path.display().to_string());
                    denied_paths.push(path.display().to_string());
                }
                Err(_) => continue,
                Ok(meta) => {
                    let read_result = if meta.is_dir() {
                        fs::read_dir(&path).map(|_| ())
                    } else {
                        fs::File::open(&path).map(|_| ())
                    };
                    match read_result {
                        Ok(()) => checked_paths.push(path.display().to_string()),
                        Err(error) if rules::is_permission_denied(&error) => {
                            checked_paths.push(path.display().to_string());
                            denied_paths.push(path.display().to_string());
                        }
                        Err(_) => {}
                    }
                }
            }
        }
        let state = if !denied_paths.is_empty() {
            "denied"
        } else if !checked_paths.is_empty() {
            "granted"
        } else {
            "unknown"
        };
        FullDiskAccessStatus {
            state: state.into(),
            checked_paths,
            denied_paths,
        }
    }
}

/// Best-effort relaxation of user-owned read-only/immutable attributes on a
/// single non-symlink entry that already belongs to an authorized candidate.
fn make_entry_writable(path: &Path, meta: &fs::Metadata) {
    if meta.file_type().is_symlink() {
        return;
    }
    #[cfg(target_os = "macos")]
    {
        use std::ffi::{c_char, CString};
        use std::os::macos::fs::MetadataExt as MacMetadataExt;
        use std::os::unix::ffi::OsStrExt;
        const UF_IMMUTABLE: u32 = 0x0000_0002;
        const UF_APPEND: u32 = 0x0000_0004;
        extern "C" {
            fn lchflags(path: *const c_char, flags: u32) -> i32;
        }
        let flags = meta.st_flags();
        let cleared = flags & !(UF_IMMUTABLE | UF_APPEND);
        if cleared != flags {
            if let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) {
                let _ = unsafe { lchflags(c_path.as_ptr(), cleared) };
            }
        }
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = meta.permissions().mode();
        let needed = if meta.is_dir() { 0o700 } else { 0o200 };
        if mode & needed != needed {
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode | needed));
        }
    }
    #[cfg(windows)]
    {
        use windows_sys::Win32::Storage::FileSystem::{
            GetFileAttributesW, SetFileAttributesW, FILE_ATTRIBUTE_READONLY,
            FILE_ATTRIBUTE_REPARSE_POINT,
        };
        let wide = windows_verbatim_wide(path);
        let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attributes != u32::MAX
            && attributes & FILE_ATTRIBUTE_REPARSE_POINT == 0
            && attributes & FILE_ATTRIBUTE_READONLY != 0
        {
            let _ =
                unsafe { SetFileAttributesW(wide.as_ptr(), attributes & !FILE_ATTRIBUTE_READONLY) };
        }
    }
}

fn is_symlink_or_reparse(meta: &fs::Metadata) -> bool {
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_REPARSE_POINT;
        meta.file_type().is_symlink()
            || (meta.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT) != 0
    }
    #[cfg(not(windows))]
    {
        meta.file_type().is_symlink()
    }
}

#[cfg(windows)]
fn is_windows_directory_link(meta: &fs::Metadata) -> bool {
    use std::os::windows::fs::MetadataExt;
    use windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_DIRECTORY;
    (meta.file_attributes() & FILE_ATTRIBUTE_DIRECTORY) != 0 && is_symlink_or_reparse(meta)
}

fn unlink_leaf(path: &Path) -> Result<(), io::Error> {
    // On Windows, NTFS directory junctions and directory symlinks are reparse
    // points with FILE_ATTRIBUTE_DIRECTORY: `remove_file` returns AccessDenied,
    // while `remove_dir` removes only the link itself without touching its target.
    #[cfg(windows)]
    if let Ok(meta) = fs::symlink_metadata(path) {
        if is_windows_directory_link(&meta) {
            return fs::remove_dir(path);
        }
    }
    fs::remove_file(path)
}

fn remove_leaf_best_effort(path: &Path) -> Result<(), io::Error> {
    match unlink_leaf(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(error) => {
            if let Ok(meta) = fs::symlink_metadata(path) {
                make_entry_writable(path, &meta);
                if let Some(parent) = path.parent() {
                    if let Ok(parent_meta) = fs::symlink_metadata(parent) {
                        make_entry_writable(parent, &parent_meta);
                    }
                }
                match unlink_leaf(path) {
                    Ok(()) => return Ok(()),
                    Err(retry) if retry.kind() == io::ErrorKind::NotFound => return Ok(()),
                    Err(retry) => return Err(retry),
                }
            }
            Err(error)
        }
    }
}

fn remove_authorized_candidate(path: &Path, is_dir: bool) -> Result<(), io::Error> {
    if !is_dir {
        return remove_leaf_best_effort(path);
    }
    enum Visit {
        Enter(PathBuf),
        RemoveDir(PathBuf),
    }
    let mut stack = vec![Visit::Enter(path.to_path_buf())];
    let mut failed_count = 0usize;
    let mut first_error: Option<(io::ErrorKind, String)> = None;
    let mut record_err = |entry: &Path, err: io::Error| {
        failed_count += 1;
        if first_error.is_none() {
            first_error = Some((err.kind(), format!("{}: {err}", entry.display())));
        }
    };
    while let Some(step) = stack.pop() {
        match step {
            Visit::Enter(dir) => {
                let meta = match fs::symlink_metadata(&dir) {
                    Ok(meta) => meta,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        record_err(&dir, err);
                        continue;
                    }
                };
                // Never descend into a symbolic link or Windows reparse point;
                // unlink only the link itself.
                if is_symlink_or_reparse(&meta) || !meta.is_dir() {
                    if let Err(err) = remove_leaf_best_effort(&dir) {
                        record_err(&dir, err);
                    }
                    continue;
                }
                // Ensure the user-owned directory can be read and have entries unlinked.
                make_entry_writable(&dir, &meta);
                let entries = match fs::read_dir(&dir) {
                    Ok(entries) => entries,
                    Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                    Err(err) => {
                        record_err(&dir, err);
                        continue;
                    }
                };
                stack.push(Visit::RemoveDir(dir.clone()));
                for entry in entries {
                    let entry = match entry {
                        Ok(entry) => entry,
                        Err(err) => {
                            record_err(&dir, err);
                            continue;
                        }
                    };
                    let child = entry.path();
                    match entry.file_type() {
                        Ok(ft) if ft.is_symlink() => {
                            if let Err(err) = remove_leaf_best_effort(&child) {
                                record_err(&child, err);
                            }
                        }
                        Ok(ft) if ft.is_dir() => stack.push(Visit::Enter(child)),
                        Ok(_) => {
                            if let Err(err) = remove_leaf_best_effort(&child) {
                                record_err(&child, err);
                            }
                        }
                        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                        Err(err) => record_err(&child, err),
                    }
                }
            }
            Visit::RemoveDir(dir) => match fs::remove_dir(&dir) {
                Ok(()) => {}
                Err(err) if err.kind() == io::ErrorKind::NotFound => {}
                Err(err) => {
                    if let Ok(meta) = fs::symlink_metadata(&dir) {
                        make_entry_writable(&dir, &meta);
                    }
                    match fs::remove_dir(&dir) {
                        Ok(()) => {}
                        Err(retry) if retry.kind() == io::ErrorKind::NotFound => {}
                        Err(retry) => record_err(&dir, retry),
                    }
                    let _ = err;
                }
            },
        }
    }
    if let Some((kind, detail)) = first_error {
        Err(io::Error::new(
            kind,
            format!("{failed_count} item(s) could not be removed (first: {detail})"),
        ))
    } else {
        Ok(())
    }
}

fn canonical_roots(roots: &[String], home: &Path) -> (Vec<PathBuf>, Vec<String>) {
    let mut canonical = BTreeSet::new();
    let mut skipped = Vec::new();
    for root in roots {
        let expanded = expand_under_home(root, home);
        match expanded.canonicalize() {
            Ok(path) if path.is_dir() && path.starts_with(home) && !is_protected(&path) => {
                canonical.insert(path);
            }
            Ok(_) => skipped.push(format!(
                "{root}: outside HOME, protected, or not a directory"
            )),
            Err(_) => skipped.push(format!("{root}: unavailable or cannot be canonicalized")),
        }
    }
    let all: Vec<PathBuf> = canonical.into_iter().collect();
    let roots = all
        .iter()
        .filter(|candidate| {
            !all.iter()
                .any(|other| other != *candidate && candidate.starts_with(other))
        })
        .cloned()
        .collect();
    (roots, skipped)
}

struct ValidationError {
    code: &'static str,
    detail: String,
}

impl ValidationError {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

fn io_error_reason_code(error: &io::Error) -> &'static str {
    if error.kind() == io::ErrorKind::NotFound {
        "not_found"
    } else if rules::is_permission_denied(error) {
        "permission_denied"
    } else {
        "identity_or_scope_changed"
    }
}

fn io_validation_error(stage: &str, error: &io::Error) -> ValidationError {
    let code = io_error_reason_code(error);
    let detail = if code == "not_found" {
        "Path no longer exists".to_string()
    } else {
        format!("{stage}: {error}")
    };
    ValidationError::new(code, detail)
}

fn safe_metadata_typed(path: &Path) -> Result<(PathBuf, fs::Metadata), ValidationError> {
    #[cfg(windows)]
    windows_path_safety(path).map_err(|detail| {
        if detail == "file attributes are unavailable" {
            if let Err(error) = fs::symlink_metadata(path) {
                if error.kind() == io::ErrorKind::NotFound {
                    return io_validation_error("metadata failed", &error);
                }
            }
        }
        ValidationError::new("identity_or_scope_changed", detail)
    })?;
    let link =
        fs::symlink_metadata(path).map_err(|e| io_validation_error("metadata failed", &e))?;
    if link.file_type().is_symlink() {
        return Err(ValidationError::new("project_limit_or_symlink", "symlink"));
    }
    let canonical = path
        .canonicalize()
        .map_err(|e| io_validation_error("canonicalize failed", &e))?;
    let meta = fs::symlink_metadata(&canonical)
        .map_err(|e| io_validation_error("canonical metadata failed", &e))?;
    if meta.file_type().is_symlink() {
        return Err(ValidationError::new("project_limit_or_symlink", "symlink"));
    }
    Ok((canonical, meta))
}

fn safe_metadata(path: &Path) -> Result<(PathBuf, fs::Metadata), String> {
    safe_metadata_typed(path).map_err(|error| error.detail)
}

#[cfg(windows)]
fn windows_path_safety(path: &Path) -> Result<(), String> {
    use windows_sys::Win32::Storage::FileSystem::{
        GetFileAttributesW, FILE_ATTRIBUTE_OFFLINE, FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS,
        FILE_ATTRIBUTE_REPARSE_POINT,
    };

    for ancestor in path.ancestors() {
        let wide = windows_verbatim_wide(ancestor);
        let attributes = unsafe { GetFileAttributesW(wide.as_ptr()) };
        if attributes == u32::MAX {
            return Err("file attributes are unavailable".into());
        }
        if attributes
            & (FILE_ATTRIBUTE_REPARSE_POINT
                | FILE_ATTRIBUTE_OFFLINE
                | FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS)
            != 0
        {
            return Err("reparse or cloud-placeholder paths are not eligible for cleanup".into());
        }
    }
    Ok(())
}

#[cfg(windows)]
fn windows_verbatim_wide(path: &Path) -> Vec<u16> {
    use std::os::windows::ffi::OsStrExt;
    // Verbatim Win32 paths do not normalize forward slashes, and lossy UTF-8
    // conversion would change legal Windows filenames containing lone UTF-16
    // surrogates. Preserve the OS string throughout.
    let raw: Vec<u16> = path
        .as_os_str()
        .encode_wide()
        .map(|c| if c == 47 { 92 } else { c })
        .collect();
    let mut verbatim = if raw.starts_with(&[92, 92, 63, 92]) {
        raw
    } else if raw.starts_with(&[92, 92]) {
        r"\\?\UNC\"
            .encode_utf16()
            .chain(raw.into_iter().skip(2))
            .collect()
    } else {
        r"\\?\".encode_utf16().chain(raw).collect()
    };
    verbatim.push(0);
    verbatim
}

#[cfg(windows)]
type SeenFiles = BTreeSet<(u64, [u8; 16])>;
#[cfg(all(not(unix), not(windows)))]
type SeenFiles = BTreeSet<PathBuf>;

#[derive(Debug)]
enum MeasurementCommandError {
    TimedOut,
    Failed,
}

const MAX_COMMAND_OUTPUT_BYTES: usize = 4 * 1024 * 1024;

fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> Option<std::thread::JoinHandle<Vec<u8>>> {
    let mut reader = pipe?;
    Some(std::thread::spawn(move || {
        let mut collected = Vec::new();
        let mut buf = [0u8; 8192];
        loop {
            match reader.read(&mut buf) {
                Ok(0) => break,
                Ok(n) => {
                    if collected.len() < MAX_COMMAND_OUTPUT_BYTES {
                        let keep = (MAX_COMMAND_OUTPUT_BYTES - collected.len()).min(n);
                        collected.extend_from_slice(&buf[..keep]);
                    }
                    // Continue draining past the cap so the child never blocks
                    // on a full OS pipe buffer.
                }
                Err(err) if err.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => break,
            }
        }
        collected
    }))
}

fn terminate_child_process(child: &mut std::process::Child) {
    #[cfg(unix)]
    {
        const SIGKILL: i32 = 9;
        extern "C" {
            fn kill(pid: i32, sig: i32) -> i32;
        }
        let pid = child.id() as i32;
        if pid > 0 {
            // Kill the entire process group created via `setpgid(0, 0)` so
            // grandchildren (e.g. `pnpm` -> `node`) cannot survive as orphans.
            let _ = unsafe { kill(-pid, SIGKILL) };
        }
    }
    let _ = child.kill();
    let _ = child.wait();
}

fn output_with_timeout(
    command: &mut Command,
    timeout: Duration,
) -> Result<Output, MeasurementCommandError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    #[cfg(unix)]
    {
        use std::os::unix::process::CommandExt;
        extern "C" {
            fn setpgid(pid: i32, pgid: i32) -> i32;
        }
        // SAFETY: `setpgid` is async-signal-safe and runs solely in the child
        // before `exec` with no allocations or locks.
        unsafe {
            command.pre_exec(|| {
                let _ = setpgid(0, 0);
                Ok(())
            });
        }
    }
    let mut child = command
        .spawn()
        .map_err(|_| MeasurementCommandError::Failed)?;
    let stdout_handle = spawn_pipe_reader(child.stdout.take());
    let stderr_handle = spawn_pipe_reader(child.stderr.take());
    let started = Instant::now();
    let mut poll_delay = Duration::from_millis(1);
    loop {
        match child.try_wait() {
            Ok(Some(status)) => {
                let stdout = stdout_handle
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or_default();
                let stderr = stderr_handle
                    .and_then(|handle| handle.join().ok())
                    .unwrap_or_default();
                return Ok(Output {
                    status,
                    stdout,
                    stderr,
                });
            }
            Ok(None) if started.elapsed() >= timeout => {
                terminate_child_process(&mut child);
                drop(stdout_handle);
                drop(stderr_handle);
                return Err(MeasurementCommandError::TimedOut);
            }
            Ok(None) => {
                let remaining = timeout.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    terminate_child_process(&mut child);
                    drop(stdout_handle);
                    drop(stderr_handle);
                    return Err(MeasurementCommandError::TimedOut);
                }
                std::thread::sleep(poll_delay.min(remaining));
                poll_delay = (poll_delay * 2).min(Duration::from_millis(10));
            }
            Err(_) => {
                terminate_child_process(&mut child);
                drop(stdout_handle);
                drop(stderr_handle);
                return Err(MeasurementCommandError::Failed);
            }
        }
    }
}

fn du_bytes(path: &Path) -> Option<u64> {
    let mut command = Command::new("du");
    command.arg("-sk").arg(path);
    match output_with_timeout(&mut command, EXTERNAL_MEASUREMENT_TIMEOUT) {
        Ok(out) => {
            if out.status.success() {
                if let Ok(s) = String::from_utf8(out.stdout) {
                    if let Some(Ok(kb)) = s.split_whitespace().next().map(str::parse::<u64>) {
                        return Some(kb * 1024);
                    }
                }
            }
            walk_size(path)
        }
        // A timed-out external command has already been terminated and reaped.
        // Do not immediately restart a second unbounded walk of the same path.
        Err(MeasurementCommandError::TimedOut) => None,
        Err(MeasurementCommandError::Failed) => walk_size(path),
    }
}

fn walk_size(path: &Path) -> Option<u64> {
    let mut pending = vec![path.to_path_buf()];
    let mut bytes = 0u64;
    let mut visited = 0usize;
    while let Some(current) = pending.pop() {
        visited += 1;
        if visited > MAX_SAFE_SIZE_ENTRIES {
            return None;
        }
        #[cfg(windows)]
        if windows_path_safety(&current).is_err() {
            return None;
        }
        let meta = fs::symlink_metadata(&current).ok()?;
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            bytes = bytes.checked_add(meta.len())?;
            continue;
        }
        let entries = fs::read_dir(&current).ok()?;
        for entry in entries {
            pending.push(entry.ok()?.path());
        }
    }
    Some(bytes)
}

fn is_cold_cache_leaf(path: &Path) -> bool {
    let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
        return false;
    };
    if name.ends_with(".ShipIt")
        || name.ends_with("-updater")
        || name == "org.sparkle-project.Sparkle"
        || name == "CachedExtensionVSIXs"
        || name.ends_with("DeviceSupport")
    {
        return true;
    }
    if path.ends_with("Crashpad/pending")
        || path.ends_with("Crashpad/completed")
        || path.ends_with("Library/Logs/DiagnosticReports")
    {
        return true;
    }
    let parts: Vec<&str> = path
        .components()
        .filter_map(|c| c.as_os_str().to_str())
        .collect();
    parts
        .windows(2)
        .any(|w| w[0].eq_ignore_ascii_case("Library") && w[1].eq_ignore_ascii_case("Logs"))
}

#[cfg(test)]
fn add_candidate(
    state: &EngineState,
    snapshot_id: &str,
    rule: Rule,
    path: PathBuf,
    candidates: &mut BTreeMap<String, CandidateInternal>,
) {
    let mut skipped = Vec::new();
    let mut denied = BTreeSet::new();
    add_candidate_with_skipped(
        state,
        snapshot_id,
        rule,
        path,
        candidates,
        &mut skipped,
        &mut denied,
    );
}

fn add_candidate_with_skipped(
    state: &EngineState,
    snapshot_id: &str,
    rule: Rule,
    path: PathBuf,
    candidates: &mut BTreeMap<String, CandidateInternal>,
    skipped: &mut Vec<String>,
    denied: &mut BTreeSet<String>,
) {
    let (canonical_path, meta) = match safe_metadata_typed(&path) {
        Ok(pair) => pair,
        Err(error) => {
            if error.code == "project_limit_or_symlink" {
                let entry = format!("{}: symlink (skipped for safety)", path.display());
                if !skipped.contains(&entry) {
                    skipped.push(entry);
                }
            } else if error.code == "permission_denied" {
                let display = path.display().to_string();
                denied.insert(display.clone());
                let entry =
                    format!("{display}: permission denied (Full Disk Access may be required)");
                if !skipped.contains(&entry) {
                    skipped.push(entry);
                }
            }
            return;
        }
    };
    if !canonical_path.starts_with(&state.home) {
        let entry = format!(
            "{}: outside HOME (e.g. external volume; skipped for safety)",
            canonical_path.display()
        );
        if !skipped.contains(&entry) {
            skipped.push(entry);
        }
        return;
    }
    if is_protected(&canonical_path) {
        return;
    }
    if canonical_path.file_name().is_none_or(is_never_os_name) {
        return;
    }
    if candidates
        .values()
        .any(|c| c.canonical_path == canonical_path)
    {
        return;
    }
    // Avoid duplicating nested Sparkle caches when an enclosing app cache is already listed.
    if canonical_path
        .file_name()
        .is_some_and(|n| n == "org.sparkle-project.Sparkle")
        && candidates
            .values()
            .any(|c| canonical_path.starts_with(&c.canonical_path))
    {
        return;
    }
    let identity = match file_identity_from_path(&canonical_path, &meta) {
        Ok(identity) => identity,
        Err(_) => return,
    };
    let id = state.next_id("candidate");
    let owner = candidate_owner_with_env(rule, &canonical_path, &state.home, &state.env);
    let tier = candidate_tier_with_env(rule, &canonical_path, &state.home, &state.env);
    let action = if tier == Tier::Red {
        ActionMethod::Manual
    } else {
        rule.action
    };
    let required_probe = if is_cold_cache_leaf(&canonical_path) {
        ProbeRequirement::None
    } else {
        rule.required_probe
    };
    candidates.insert(
        id.clone(),
        CandidateInternal {
            id,
            snapshot_id: snapshot_id.into(),
            rule_id: rule.id.into(),
            owner,
            tier,
            action,
            required_probe,
            native_tool: None,
            project_root: None,
            project_git_root: None,
            project_artifact: None,
            size: 0,
            size_known: false,
            reason: candidate_reason_with_env(rule, &canonical_path, &state.home, &state.env),
            scope: "Exact owned cache path".into(),
            restore: candidate_restore_with_env(rule, &canonical_path, &state.home, &state.env),
            canonical_path,
            identity,
            policy_fingerprint: POLICY_FINGERPRINT.into(),
        },
    );
}

fn rule_for_id(rule_id: &str) -> Option<Rule> {
    RULES.iter().copied().find(|rule| rule.id == rule_id)
}

/// Path components below `home`. Owner and tier decisions must never depend on
/// the account name: a user called `Marcus`, `Arcadia` or `luvi` must not turn
/// every cache into "Arc" or "uv".
fn relative_components(path: &Path, home: &Path) -> Vec<String> {
    path.strip_prefix(home)
        .unwrap_or(path)
        .components()
        .filter_map(|component| match component {
            std::path::Component::Normal(part) => Some(part.to_string_lossy().to_string()),
            _ => None,
        })
        .collect()
}

fn has_part(parts: &[String], predicate: impl Fn(&str) -> bool) -> bool {
    parts.iter().any(|part| predicate(part))
}

#[cfg_attr(windows, allow(unused_variables))]
fn env_matches_path(env: &rules::RuleEnv, key: &str, home: &Path, path: &Path) -> bool {
    #[cfg(not(windows))]
    {
        env.get_path(key, home)
            .and_then(|p| p.canonicalize().ok().or(Some(p)))
            .is_some_and(|configured| path == configured || path.starts_with(&configured))
    }
    #[cfg(windows)]
    {
        false
    }
}

#[cfg(test)]
fn candidate_owner(rule: Rule, path: &Path, home: &Path) -> String {
    candidate_owner_with_env(rule, path, home, &rules::RuleEnv::empty())
}

fn candidate_owner_with_env(rule: Rule, path: &Path, home: &Path, env: &rules::RuleEnv) -> String {
    let parts = relative_components(path, home);
    let lower = |needle: &str| {
        has_part(&parts, |part: &str| {
            part.to_ascii_lowercase().contains(needle)
        })
    };
    let exact = |name: &str| has_part(&parts, |part: &str| part == name);
    match rule.id {
        "appcache" if lower("slack") => "Slack".into(),
        "appcache" if lower("figma") => "Figma".into(),
        // Match Dia before Arc: both share `company.thebrowser.*` bundle prefixes.
        "appcache" if exact("Dia") || lower("thebrowser.dia") => "Dia".into(),
        "appcache" if exact("Arc") || lower("thebrowser.browser") => "Arc".into(),
        "appcache" if exact("Claude") || lower("claudefordesktop") => "Claude Desktop".into(),
        "appcache" if lower("codex") => "Codex Desktop".into(),
        "appcache" if exact("ChatGPT") || exact("com.openai.chat") => "ChatGPT".into(),
        "appcache" if has_part(&parts, |part: &str| part.starts_with("Lark")) => "Lark".into(),
        "appcache" if lower("discord") => "Discord".into(),
        "appcache" if lower("zoom") => "Zoom".into(),
        "appcache" if lower("telegram") => "Telegram".into(),
        "appcache" if lower("notion") => "Notion".into(),
        "appcache" if lower("obsidian") => "Obsidian".into(),
        "appcache" if lower("spotify") => "Spotify".into(),
        "appcache" if exact("Linear") || exact("com.linear") => "Linear".into(),
        "appcache" if lower("raycast") => "Raycast".into(),
        "appcache" if exact("Steam") => "Steam".into(),
        "appcache" if lower("microsoft.teams") => "Microsoft Teams".into(),
        "appcache" if exact("Adobe") => "Adobe".into(),
        "appcache" if lower("dropbox") => "Dropbox".into(),
        "appcache" if exact("com.google.GoogleDrive") || exact("DriveFS") => "Google Drive".into(),
        "appcache" if exact("com.microsoft.OneDrive") => "OneDrive".into(),
        "browsers" if exact("Chrome Beta") => "Google Chrome Beta".into(),
        "browsers" if exact("Chrome Canary") => "Google Chrome Canary".into(),
        "browsers" if exact("Chrome Dev") => "Google Chrome Dev".into(),
        "browsers" if exact("Chrome") => "Google Chrome".into(),
        "browsers" if exact("Brave-Browser-Beta") => "Brave Browser Beta".into(),
        "browsers" if exact("Brave-Browser-Nightly") => "Brave Browser Nightly".into(),
        "browsers" if exact("BraveSoftware") => "Brave Browser".into(),
        "browsers" if exact("Microsoft Edge Beta") => "Microsoft Edge Beta".into(),
        "browsers" if exact("Microsoft Edge Canary") => "Microsoft Edge Canary".into(),
        "browsers" if exact("Microsoft Edge Dev") => "Microsoft Edge Dev".into(),
        "browsers" if exact("Microsoft Edge") => "Microsoft Edge".into(),
        "browsers" if exact("Chromium") => "Chromium".into(),
        "browsers" if exact("Vivaldi") => "Vivaldi".into(),
        "browsers" if lower("operasoftware.opera") => "Opera".into(),
        "browsers" if exact("Firefox") => "Firefox".into(),
        "browsers" if exact("Zen") || exact("zen") || exact("app.zen-browser.zen") => "Zen".into(),
        "browsers" if exact("com.kagi.kagimacOS") => "Orion".into(),
        "browsers" if exact("com.apple.Safari") => "Safari".into(),
        "devcaches" if exact("Yarn") || env_matches_path(env, "YARN_CACHE_FOLDER", home, path) => {
            "Yarn".into()
        }
        "devcaches" if exact(".cargo") || env_matches_path(env, "CARGO_HOME", home, path) => {
            "Cargo".into()
        }
        "devcaches" if exact(".rustup") || env_matches_path(env, "RUSTUP_HOME", home, path) => {
            "Rustup".into()
        }
        "devcaches"
            if exact("go-build")
                || path.ends_with("go/pkg/mod/cache")
                || env_matches_path(env, "GOCACHE", home, path)
                || env_matches_path(env, "GOMODCACHE", home, path) =>
        {
            "Go".into()
        }
        "devcaches" if exact("CocoaPods") => "CocoaPods".into(),
        "devcaches" if exact("pypoetry") => "Poetry".into(),
        "devcaches" if exact("org.swift.swiftpm") => "SwiftPM".into(),
        "devcaches"
            if exact(".gradle") || env_matches_path(env, "GRADLE_USER_HOME", home, path) =>
        {
            "Gradle".into()
        }
        "devcaches" if has_part(&parts, |part: &str| part.starts_with("AndroidStudio")) => {
            "Android Studio".into()
        }
        "devcaches" if exact(".android") || env_matches_path(env, "ANDROID_HOME", home, path) => {
            "Android SDK".into()
        }
        "devcaches" if exact("ruff") => "Ruff".into(),
        "devcaches" if exact("mypy") => "mypy".into(),
        "devcaches" if exact("typescript") => "TypeScript".into(),
        "devcaches" if exact("node-gyp") => "node-gyp".into(),
        "devcaches" if exact("vite") => "Vite".into(),
        "devcaches" if exact("webpack") => "webpack".into(),
        "devcaches" if exact("eslint") => "ESLint".into(),
        "devcaches" if exact("prettier") => "Prettier".into(),
        "devcaches" if exact(".turbo") => "Turborepo".into(),
        "devcaches" if exact(".parcel-cache") => "Parcel".into(),
        "devcaches" if exact("torch") => "PyTorch".into(),
        "devcaches" if exact("prisma") => "Prisma".into(),
        "devcaches" if exact("puppeteer") => "Puppeteer".into(),
        "devcaches" if exact("whisper") => "Whisper".into(),
        "devcaches" => "Developer tools".into(),
        "editors" if exact("Cursor") => "Cursor".into(),
        "editors" if exact("Code - Insiders") => "Code - Insiders".into(),
        "editors" if exact("Windsurf") => "Windsurf".into(),
        "editors" if exact("Antigravity") => "Antigravity".into(),
        "editors" if exact("dev.zed.Zed") || exact("Zed") => "Zed".into(),
        "editors" => "Code".into(),
        "pkg" if exact("uv") || env_matches_path(env, "UV_CACHE_DIR", home, path) => "uv".into(),
        "pkg"
            if has_part(&parts, |part: &str| part.starts_with("pnpm"))
                || env_matches_path(env, "PNPM_HOME", home, path) =>
        {
            "pnpm".into()
        }
        "pkg" if exact(".bun") || env_matches_path(env, "BUN_INSTALL", home, path) => "Bun".into(),
        "pkg"
            if exact(".npm")
                || exact("npm-cache")
                || env_matches_path(env, "NPM_CONFIG_CACHE", home, path)
                || env_matches_path(env, "npm_config_cache", home, path) =>
        {
            "npm".into()
        }
        "pkg" if exact("pip") || env_matches_path(env, "PIP_CACHE_DIR", home, path) => "pip".into(),
        "pkg" if exact("Homebrew") || env_matches_path(env, "HOMEBREW_CACHE", home, path) => {
            "Homebrew".into()
        }
        "pkg" if exact("JetBrains") => "JetBrains".into(),
        "pkg" if is_playwright_browsers_with_env(path, home, env) => "Playwright".into(),
        "xcode" if exact("CoreSimulator") => "CoreSimulator".into(),
        "xcode"
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("DeviceSupport")) =>
        {
            "Xcode DeviceSupport".into()
        }
        "xcode" if exact("CoreDevice") => "Xcode".into(),
        "review_dev" if path.ends_with("content_cache") => "Google Drive".into(),
        "review_dev" if path.ends_with("MobileSync/Backup") => "iPhone / iPad".into(),
        "review_dev" if path.ends_with("Xcode/Archives") => "Xcode".into(),
        "review_dev" if exact("Docker.raw") => "Docker".into(),
        "review_dev" if path.ends_with(".orbstack/data/data.img") => "OrbStack".into(),
        "review_dev" if path.ends_with(".colima/_lima") => "Colima".into(),
        "review_dev" if path.ends_with(".android/avd") => "Android Studio".into(),
        "review_dev" if path.ends_with("Claude/vm_bundles") => "Claude Desktop".into(),
        _ => rule.owner.into(),
    }
}

fn is_service_worker_cache(path: &Path) -> bool {
    path.ends_with("Service Worker/CacheStorage")
}

fn is_playwright_browsers_with_env(path: &Path, home: &Path, env: &rules::RuleEnv) -> bool {
    path.ends_with("ms-playwright") || env_matches_path(env, "PLAYWRIGHT_BROWSERS_PATH", home, path)
}

fn is_jetbrains_cache(path: &Path) -> bool {
    path.ends_with("Library/Caches/JetBrains")
}

fn is_pnpm_store_version(path: &Path) -> bool {
    path.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|n| n.starts_with('v'))
        && path
            .parent()
            .and_then(|p| p.file_name())
            .is_some_and(|n| n == "store")
}

/// Per-path overrides for entries that regenerate only at a download or
/// rebuild cost: (reason, restore). They are YELLOW and need confirmation.
fn costly_regeneration(
    rule: Rule,
    path: &Path,
    home: &Path,
    env: &rules::RuleEnv,
) -> Option<(&'static str, &'static str)> {
    let name = path.file_name().and_then(|name| name.to_str())?;
    let under = |suffix: &str| path.parent().is_some_and(|parent| parent.ends_with(suffix));
    match rule.id {
        "xcode" if path.ends_with("Library/Developer/Xcode/DerivedData") => Some((
            "Xcode derived data; the next build of each project starts from scratch",
            "Xcode rebuilds derived data on next build",
        )),
        "xcode" if name.ends_with("DeviceSupport") && under("Library/Developer/Xcode") => Some((
            "debug symbols for old iOS versions; Xcode re-downloads on next device connect",
            "Reconnect the device; Xcode downloads the symbols again.",
        )),
        "xcode" if path.ends_with("Library/Developer/CoreSimulator/Devices") => Some((
            "iOS/watchOS/tvOS simulator devices and their installed app data; removed devices must be recreated",
            "Recreate needed simulators in Xcode → Devices and Simulators.",
        )),
        "xcode" if path.ends_with("Library/Developer/Xcode/UserData/Previews/Simulator Devices") => {
            Some((
                "SwiftUI Preview simulator devices; Xcode recreates them on the next canvas preview",
                "Open a SwiftUI preview in Xcode to recreate its simulator.",
            ))
        }
        "xcode" if under("Library/Developer/CoreDevice") => Some((
            "CoreDevice caches and symbols; Xcode re-downloads them when pairing or debugging a device",
            "Reconnect the device in Xcode to rebuild CoreDevice caches.",
        )),
        "browsers"
            if name == "OptGuideOnDeviceModel" || name == "optimization_guide_model_store" =>
        {
            Some((
                "browser on-device AI models; they are downloaded again when needed",
                "The browser downloads the models again on demand.",
            ))
        }
        "browsers"
            if path.ends_with("Library/Caches/com.apple.Safari")
                || path.ends_with("Library/Containers/com.apple.Safari/Data/Library/Caches") =>
        {
            Some((
                "Safari cache; needs Full Disk Access for Deslop and Safari must be closed",
                "Safari rebuilds its cache while you browse.",
            ))
        }
        "appcache"
            if name == "OptGuideOnDeviceModel" || name == "optimization_guide_model_store" =>
        {
            Some((
                "browser on-device AI models; they are downloaded again when needed",
                "The browser downloads the models again on demand.",
            ))
        }
        "appcache"
            if (name == "Media Cache Files" || name == "Media Cache") && under("Adobe/Common") =>
        {
            Some((
                "Adobe media cache; previews and conformed audio must be rendered again",
                "Adobe apps rebuild the media cache on next open; large projects take time.",
            ))
        }
        "appcache"
            if (matches!(
                name,
                "com.getdropbox.dropbox" | "com.google.GoogleDrive" | "com.microsoft.OneDrive"
            ) && under("Library/Caches"))
                || (name == "thumbnails_cache"
                    && path.to_string_lossy().contains("Google/DriveFS")) =>
        {
            Some((
                "sync client cache; the client may re-index files on next launch",
                "Open the sync client; it rebuilds its cache.",
            ))
        }
        "appcache"
            if path.ends_with("postbox/media")
                || path.ends_with("Telegram Desktop/tdata/user_data/cache")
                || path.ends_with("Telegram Desktop/tdata/user_data/media_cache") =>
        {
            Some((
                "Telegram media cache; cloud media re-downloads on demand, but unbacked secret-chat media may be lost",
                "Open Telegram; cloud media is downloaded again as you view chats.",
            ))
        }
        "appcache"
            if path.ends_with("Steam/depotcache")
                || path.ends_with("Steam/steamapps/shadercache") =>
        {
            Some((
                "Steam depot or shader cache; Steam may re-download depots or recompile shaders before launch",
                "Launch Steam; missing shader caches are downloaded or compiled again.",
            ))
        }
        "appcache"
            if path.ends_with("Library/Caches/com.spotify.client")
                || path.ends_with("Library/Application Support/Spotify/PersistentCache") =>
        {
            Some((
                "Spotify audio and offline cache; cached tracks will be downloaded again",
                "Open Spotify to re-download any offline playlists.",
            ))
        }
        "pkg" if is_pnpm_store_version(path) => Some((
            "pnpm content-addressed store; existing hardlinked node_modules stay intact, but future installs will re-download packages",
            "Run pnpm install in a project to repopulate needed packages.",
        )),
        "devcaches"
            if path.ends_with("registry/cache")
                || path.ends_with("registry/src")
                || path.ends_with("registry/index")
                || path.ends_with("git/db")
                || path.ends_with("git/checkouts") =>
        {
            Some((
                "downloaded crate archives; Cargo fetches them again on the next build",
                "Run cargo build; crates are downloaded again.",
            ))
        }
        "devcaches"
            if (name == "downloads" || name == "tmp")
                && (path.to_string_lossy().contains(".rustup")
                    || env_matches_path(env, "RUSTUP_HOME", home, path)) =>
        {
            Some((
                "temporary rustup toolchain downloads; rustup re-downloads only if a toolchain update is needed",
                "Run rustup update if you need to resume an interrupted install.",
            ))
        }
        "devcaches"
            if path.ends_with("go/pkg/mod/cache")
                || env_matches_path(env, "GOMODCACHE", home, path) =>
        {
            Some((
                "Go module cache; Go downloads required modules again on the next build",
                "Run go mod download or go build to restore modules.",
            ))
        }
        "devcaches" if path.ends_with("caches/build-cache-1") => Some((
            "Gradle build cache; tasks run again without cache hits",
            "Run your Gradle build; it repopulates the cache.",
        )),
        "devcaches" if matches!(name, "torch" | "prisma" | "puppeteer" | "whisper") => Some((
            "downloaded tool models, engines or browsers; re-download is required on next use",
            "Run the tool again to re-download its cached assets.",
        )),
        "maclogs" if name == "shared-pasteboard" => Some((
            "macOS Universal Clipboard cache; clearing it may drop the active Handoff pasteboard item",
            "macOS recreates the shared pasteboard automatically when you copy again.",
        )),
        "maclogs" if path.ends_with("Library/Logs/DiagnosticReports") => Some((
            "macOS crash and diagnostic reports; keep if you still need recent crash logs for debugging",
            "New crash reports are written automatically when an app crashes.",
        )),
        _ => None,
    }
}

#[cfg(test)]
fn candidate_tier(rule: Rule, path: &Path) -> Tier {
    candidate_tier_with_env(rule, path, Path::new("/"), &rules::RuleEnv::empty())
}

fn candidate_tier_with_env(rule: Rule, path: &Path, home: &Path, env: &rules::RuleEnv) -> Tier {
    if rule.tier == Tier::Red {
        Tier::Red
    } else if costly_regeneration(rule, path, home, env).is_some() {
        Tier::Yellow
    } else if is_service_worker_cache(path) {
        // Exact location is not a recovery contract for offline application
        // data. It is visible only after explicit review and never selected
        // automatically.
        Tier::Yellow
    } else if rule.id == "pkg"
        && (is_playwright_browsers_with_env(path, home, env) || is_jetbrains_cache(path))
    {
        // Installed browser binaries and IDE indexes are expensive to
        // recreate; they are offered only after explicit review.
        Tier::Yellow
    } else {
        rule.tier
    }
}

#[cfg(test)]
fn candidate_reason(rule: Rule, path: &Path) -> String {
    candidate_reason_with_env(rule, path, Path::new("/"), &rules::RuleEnv::empty())
}

fn candidate_reason_with_env(rule: Rule, path: &Path, home: &Path, env: &rules::RuleEnv) -> String {
    if let Some((reason, _)) = costly_regeneration(rule, path, home, env) {
        reason.into()
    } else if is_service_worker_cache(path) {
        "Service Worker CacheStorage needs explicit review; Deslop never selects it automatically."
            .into()
    } else if rule.id == "pkg" && is_playwright_browsers_with_env(path, home, env) {
        "installed browser binaries for Playwright; re-download required".into()
    } else if rule.id == "pkg" && is_jetbrains_cache(path) {
        "IDE indexes rebuild slowly".into()
    } else if rule.id == "review_dev" && path.ends_with("content_cache") {
        "Google DriveFS content cache; may hold locally edited files waiting to upload. Review inside Google Drive before removing.".into()
    } else if rule.id == "review_dev" && path.ends_with("Library/Developer/Xcode/Archives") {
        "Xcode release archives and dSYM symbols; cannot be recovered if removed.".into()
    } else {
        rule.note.into()
    }
}

#[cfg(test)]
fn candidate_restore(rule: Rule, path: &Path) -> Option<String> {
    candidate_restore_with_env(rule, path, Path::new("/"), &rules::RuleEnv::empty())
}

fn candidate_restore_with_env(
    rule: Rule,
    path: &Path,
    home: &Path,
    env: &rules::RuleEnv,
) -> Option<String> {
    if let Some((_, restore)) = costly_regeneration(rule, path, home, env) {
        Some(restore.into())
    } else if rule.id == "pkg" && is_playwright_browsers_with_env(path, home, env) {
        Some("npx playwright install".into())
    } else if rule.id == "pkg" && is_jetbrains_cache(path) {
        Some("Reopen the JetBrains IDE; it rebuilds its indexes.".into())
    } else {
        rule.restore.map(str::to_string)
    }
}

struct ResolvedExecutable {
    invocation: PathBuf,
    canonical: PathBuf,
    identity: FileIdentity,
}

fn augmented_path(home: &Path) -> OsString {
    let mut dirs: Vec<PathBuf> = std::env::var_os("PATH")
        .map(|raw| std::env::split_paths(&raw).collect())
        .unwrap_or_default();
    let mut push_if_missing = |dir: PathBuf| {
        if !dir.as_os_str().is_empty()
            && !dirs.iter().any(|existing| existing == &dir)
            && dir.is_dir()
        {
            dirs.push(dir);
        }
    };
    #[cfg(target_os = "macos")]
    {
        for static_dir in [
            "/opt/homebrew/bin",
            "/opt/homebrew/sbin",
            "/usr/local/bin",
            "/usr/local/sbin",
        ] {
            push_if_missing(PathBuf::from(static_dir));
        }
        for rel in [
            ".local/bin",
            ".cargo/bin",
            "Library/pnpm",
            ".bun/bin",
            ".volta/bin",
            ".local/share/mise/shims",
            ".asdf/shims",
            ".nodenv/shims",
            ".fnm/current/bin",
            ".nvm/current/bin",
        ] {
            push_if_missing(home.join(rel));
        }
        let nvm_versions = home.join(".nvm/versions/node");
        if let Ok(entries) = fs::read_dir(&nvm_versions) {
            let mut versions: Vec<PathBuf> = entries.flatten().map(|entry| entry.path()).collect();
            versions.sort();
            if let Some(latest) = versions.into_iter().next_back() {
                push_if_missing(latest.join("bin"));
            }
        }
        for sys_dir in ["/usr/bin", "/bin", "/usr/sbin", "/sbin"] {
            push_if_missing(PathBuf::from(sys_dir));
        }
    }
    #[cfg(windows)]
    {
        push_if_missing(home.join(".local/bin"));
        push_if_missing(home.join(".cargo/bin"));
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            push_if_missing(PathBuf::from(local).join("pnpm"));
        }
        if let Some(roaming) = std::env::var_os("APPDATA") {
            push_if_missing(PathBuf::from(roaming).join("npm"));
        }
    }
    #[cfg(all(not(target_os = "macos"), not(windows)))]
    {
        let _ = &mut push_if_missing;
        let _ = home;
    }
    std::env::join_paths(dirs).unwrap_or_else(|_| std::env::var_os("PATH").unwrap_or_default())
}

fn is_executable_file(path: &Path) -> bool {
    let Ok(meta) = fs::metadata(path) else {
        return false;
    };
    if !meta.is_file() {
        return false;
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        meta.permissions().mode() & 0o111 != 0
    }
    #[cfg(not(unix))]
    {
        true
    }
}

fn resolve_executable(program: &str, path_env: &OsStr) -> Option<ResolvedExecutable> {
    #[cfg(windows)]
    let has_ext = Path::new(program).extension().is_some();
    for directory in std::env::split_paths(path_env) {
        #[cfg(windows)]
        let candidates: Vec<PathBuf> = if has_ext {
            vec![directory.join(program)]
        } else {
            // Check .exe before .cmd/.bat and skip extensionless POSIX shims
            // (e.g. npm/Corepack installs `pnpm` shell script beside `pnpm.cmd`).
            vec![
                directory.join(format!("{program}.exe")),
                directory.join(format!("{program}.cmd")),
                directory.join(format!("{program}.bat")),
            ]
        };
        #[cfg(not(windows))]
        let candidates = [directory.join(program)];
        for candidate in candidates {
            if !is_executable_file(&candidate) {
                continue;
            }
            let Ok(canonical_raw) = candidate.canonicalize() else {
                continue;
            };
            let Ok((canonical, meta)) = safe_metadata(&canonical_raw) else {
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            if let Ok(identity) = file_identity_from_path(&canonical, &meta) {
                return Some(ResolvedExecutable {
                    invocation: candidate,
                    canonical,
                    identity,
                });
            }
        }
    }
    None
}

fn command_for_executable(invocation: &Path, path_env: &OsStr) -> Command {
    #[cfg(windows)]
    {
        let is_batch = invocation
            .extension()
            .and_then(|ext| ext.to_str())
            .is_some_and(|ext| ext.eq_ignore_ascii_case("cmd") || ext.eq_ignore_ascii_case("bat"));
        if is_batch {
            let comspec = std::env::var_os("ComSpec").unwrap_or_else(|| OsString::from("cmd.exe"));
            let mut command = Command::new(comspec);
            command.args(["/d", "/c"]).arg(invocation);
            command.env("PATH", path_env);
            return command;
        }
    }
    let mut command = Command::new(invocation);
    command.env("PATH", path_env);
    command
}

fn parse_scope_output_line(stdout: &str) -> Option<&str> {
    // Tools such as Corepack or pnpm can emit an update/notice banner before
    // the reported store path. Prefer the last non-empty path-like line.
    let lines: Vec<&str> = stdout
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty())
        .collect();
    lines
        .iter()
        .rev()
        .copied()
        .find(|line| {
            line.starts_with('/')
                || line.starts_with('~')
                || line.starts_with("\\\\")
                || (line.len() >= 3
                    && line.as_bytes()[0].is_ascii_alphabetic()
                    && line.as_bytes()[1] == b':'
                    && matches!(line.as_bytes()[2], b'\\' | b'/'))
        })
        .or_else(|| lines.last().copied())
}

fn native_tool_snapshot_with_options(
    kind: NativeToolKind,
    home: &Path,
    include_version: bool,
) -> Result<NativeToolSnapshot, String> {
    let path_env = augmented_path(home);
    let resolved = resolve_executable(kind.program(), &path_env)
        .ok_or_else(|| format!("{} is not installed", kind.program()))?;
    let version = if include_version {
        let mut version_command = command_for_executable(&resolved.invocation, &path_env);
        version_command.arg("--version");
        let version_output = output_with_timeout(&mut version_command, EXTERNAL_PROBE_TIMEOUT)
            .map_err(|_| format!("{} version check failed", kind.program()))?;
        if !version_output.status.success() {
            return Err(format!("{} version check failed", kind.program()));
        }
        let parsed = String::from_utf8_lossy(&version_output.stdout)
            .lines()
            .rev()
            .find(|line| !line.trim().is_empty())
            .unwrap_or_default()
            .trim()
            .to_string();
        if parsed.is_empty() {
            return Err(format!("{} version is unavailable", kind.program()));
        }
        parsed
    } else {
        String::new()
    };
    let mut scope_command = command_for_executable(&resolved.invocation, &path_env);
    scope_command.args(kind.scope_args());
    let scope_output = output_with_timeout(&mut scope_command, EXTERNAL_PROBE_TIMEOUT)
        .map_err(|_| format!("{} scope check failed", kind.label()))?;
    if !scope_output.status.success() {
        return Err(format!("{} scope check failed", kind.label()));
    }
    let scope_raw = String::from_utf8_lossy(&scope_output.stdout);
    let scope_text = parse_scope_output_line(&scope_raw)
        .ok_or_else(|| format!("{} did not report a cache scope", kind.label()))?;
    let scope_path = expand_under_home(scope_text, home);
    let (scope, scope_meta) = safe_metadata(&scope_path)
        .map_err(|error| format!("{} scope is not safe: {error}", kind.label()))?;
    if !scope.starts_with(home) || !scope_meta.is_dir() {
        return Err(format!(
            "{} scope is outside the safe HOME boundary",
            kind.label()
        ));
    }
    let scope_identity = file_identity_from_path(&scope, &scope_meta)?;
    Ok(NativeToolSnapshot {
        kind,
        invocation: resolved.invocation,
        executable: resolved.canonical,
        executable_identity: resolved.identity,
        scope,
        scope_identity,
        version,
    })
}

fn add_native_tool_candidates(
    state: &EngineState,
    snapshot_id: &str,
    candidates: &mut BTreeMap<String, CandidateInternal>,
    cancelled: &AtomicBool,
    on_tool: &mut dyn FnMut(usize, usize, &'static str),
) -> Result<(), String> {
    let Some(rule) = rule_for_id("pkg") else {
        return Ok(());
    };
    let kinds = [NativeToolKind::PnpmStorePrune, NativeToolKind::UvCachePrune];
    let total = kinds.len();
    for (index, kind) in kinds.into_iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        on_tool(index, total, kind.program());
        let Ok(native_tool) = native_tool_snapshot_with_options(kind, &state.home, true) else {
            on_tool(index + 1, total, kind.program());
            continue;
        };
        // Skip if ANY candidate (including an exact `Delete` cache rule such as
        // `~/.cache/uv`) already owns the exact same canonical store path, so
        // the `0 B` NativeTool never duplicates or evicts measured bytes.
        if candidates
            .values()
            .any(|candidate| candidate.canonical_path == native_tool.scope)
        {
            on_tool(index + 1, total, kind.program());
            continue;
        }
        let id = state.next_id("candidate");
        candidates.insert(id.clone(), CandidateInternal {
            id,
            snapshot_id: snapshot_id.into(),
            rule_id: rule.id.into(),
            owner: match kind { NativeToolKind::PnpmStorePrune => "pnpm", NativeToolKind::UvCachePrune => "uv" }.into(),
            tier: Tier::Yellow,
            action: ActionMethod::NativeTool,
            required_probe: ProbeRequirement::Owner,
            native_tool: Some(native_tool.clone()),
            project_root: None,
            project_git_root: None,
            project_artifact: None,
            canonical_path: native_tool.scope.clone(),
            identity: native_tool.scope_identity.clone(),
            // A native prune can affect the entire reported store but does not
            // promise to reclaim its full current size.
            size: 0,
            size_known: false,
            reason: format!("{} runs the installed tool's own prune operation; it may affect unused data across this reported store.", kind.label()),
            scope: format!("{} {} — reported store: {}", kind.label(), native_tool.version, native_tool.scope.display()),
            restore: Some("Run the package tool again to download any pruned data.".into()),
            policy_fingerprint: POLICY_FINGERPRINT.into(),
        });
        on_tool(index + 1, total, kind.program());
    }
    Ok(())
}

fn validate_native_tool(candidate: &CandidateInternal, home: &Path) -> Result<(), String> {
    let expected = candidate
        .native_tool
        .as_ref()
        .ok_or("native tool snapshot is missing")?;
    let current = native_tool_snapshot_with_options(expected.kind, home, false)?;
    if current.executable != expected.executable
        || current.executable_identity != expected.executable_identity
    {
        return Err("native tool executable changed since review".into());
    }
    if current.scope != expected.scope || current.scope_identity != expected.scope_identity {
        return Err("native tool scope changed since review".into());
    }
    Ok(())
}

fn execute_native_tool(candidate: &CandidateInternal, home: &Path) -> Result<(), String> {
    let native = candidate
        .native_tool
        .as_ref()
        .ok_or("native tool snapshot is missing")?;
    let path_env = augmented_path(home);
    let mut command = command_for_executable(&native.invocation, &path_env);
    command.args(native.kind.execute_args());
    let output =
        output_with_timeout(&mut command, NATIVE_TOOL_TIMEOUT).map_err(|error| match error {
            MeasurementCommandError::TimedOut => {
                format!("{} timed out and was stopped", native.kind.label())
            }
            MeasurementCommandError::Failed => format!("{} could not start", native.kind.label()),
        })?;
    if output.status.success() {
        Ok(())
    } else {
        let detail = String::from_utf8_lossy(&output.stderr).trim().to_string();
        Err(if detail.is_empty() {
            match output.status.code() {
                Some(code) => format!("{} failed (exit {code})", native.kind.label()),
                None => format!("{} failed", native.kind.label()),
            }
        } else {
            format!("{} failed: {detail}", native.kind.label())
        })
    }
}

struct ProjectArtifactInspection {
    newest_modified: SystemTime,
}

fn project_marker(root: &Path, name: &str) -> bool {
    safe_metadata(&root.join(name)).is_ok_and(|(_, meta)| meta.is_file())
}

fn project_has_next_dependency(root: &Path) -> Result<bool, String> {
    let manifest = root.join("package.json");
    let metadata =
        fs::metadata(&manifest).map_err(|_| "package.json is unavailable".to_string())?;
    if metadata.len() > 1_048_576 {
        return Err("package.json exceeds the bounded project check".into());
    }
    let bytes = fs::read(manifest).map_err(|_| "package.json could not be read".to_string())?;
    let value: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| "package.json is not valid JSON".to_string())?;
    Ok([
        "dependencies",
        "devDependencies",
        "peerDependencies",
        "optionalDependencies",
    ]
    .iter()
    .any(|key| {
        value
            .get(key)
            .and_then(|value| value.as_object())
            .is_some_and(|map| map.contains_key("next"))
    }))
}

fn secured_git_command(root: &Path, home: &Path) -> Result<Command, String> {
    let path_env = augmented_path(home);
    let git = resolve_executable("git", &path_env)
        .ok_or("git is unavailable; project artifact cleanup is disabled")?;
    let mut command = Command::new(&git.invocation);
    // Do not inherit GIT_DIR/GIT_WORK_TREE or global config redirects, while
    // retaining the minimal OS environment required for git/xcrun/MSYS2.
    command.env_clear();
    command.env("PATH", &path_env);
    command.env("LC_ALL", "C");
    command.env("GIT_CONFIG_NOSYSTEM", "1");
    #[cfg(windows)]
    {
        command.env("GIT_CONFIG_GLOBAL", "NUL");
        for key in ["SYSTEMROOT", "WINDIR", "TEMP", "TMP", "USERPROFILE", "HOME"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    #[cfg(not(windows))]
    {
        command.env("GIT_CONFIG_GLOBAL", "/dev/null");
        for key in ["DEVELOPER_DIR", "HOME"] {
            if let Some(value) = std::env::var_os(key) {
                command.env(key, value);
            }
        }
    }
    command.arg("--no-optional-locks").arg("-C").arg(root);
    Ok(command)
}

fn find_git_toplevel(dir: &Path, home: &Path) -> Result<Option<PathBuf>, String> {
    let mut command = secured_git_command(dir, home)?;
    command.args(["rev-parse", "--show-toplevel"]);
    let output = output_with_timeout(&mut command, EXTERNAL_PROBE_TIMEOUT)
        .map_err(|_| "project Git root check timed out or failed".to_string())?;
    if !output.status.success() {
        return Ok(None);
    }
    let reported = String::from_utf8(output.stdout)
        .map_err(|_| "Git root output is invalid".to_string())?
        .lines()
        .next()
        .unwrap_or_default()
        .trim()
        .to_string();
    if reported.is_empty() {
        return Ok(None);
    }
    let (canonical, meta) = safe_metadata(Path::new(&reported))
        .map_err(|_| "Git reported an unsafe project root".to_string())?;
    // Allow monorepo subdirectories where the Git root is an ancestor of `dir`.
    if !meta.is_dir() || !dir.starts_with(&canonical) || !canonical.starts_with(home) {
        return Err("Git configuration resolves outside the safe HOME boundary".into());
    }
    Ok(Some(canonical))
}

fn project_artifact_has_tracked_files(
    git_toplevel: &Path,
    artifact: &Path,
    home: &Path,
) -> Result<bool, String> {
    let relative = artifact
        .strip_prefix(git_toplevel)
        .map_err(|_| "artifact escaped the Git repository root")?;
    let mut command = secured_git_command(git_toplevel, home)?;
    command
        .arg("ls-files")
        .arg("--full-name")
        .arg("--")
        .arg(relative);
    let output = output_with_timeout(&mut command, EXTERNAL_PROBE_TIMEOUT)
        .map_err(|_| "tracked-file check timed out or failed".to_string())?;
    if !output.status.success() {
        return Err("tracked-file check did not complete".into());
    }
    Ok(!output.stdout.is_empty())
}

fn is_top_level_artifact_env(name: &str) -> bool {
    name.eq_ignore_ascii_case(".env")
        || name.eq_ignore_ascii_case(".env.local")
        || name.eq_ignore_ascii_case(".env.production")
}

fn inspect_project_artifact(
    git_toplevel: Option<&Path>,
    artifact: &Path,
    home: &Path,
    cancelled: &AtomicBool,
) -> Result<ProjectArtifactInspection, String> {
    if let Some(toplevel) = git_toplevel {
        if project_artifact_has_tracked_files(toplevel, artifact, home)? {
            return Err("artifact contains Git-tracked files".into());
        }
    }
    let mut pending = vec![(artifact.to_path_buf(), 0usize)];
    let mut visited = 0usize;
    let mut newest_modified = UNIX_EPOCH;
    while let Some((current, depth)) = pending.pop() {
        visited += 1;
        if visited % 1024 == 0 && cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        let metadata = match fs::symlink_metadata(&current) {
            Ok(metadata) => metadata,
            Err(_) => continue,
        };
        if let Ok(modified) = metadata.modified() {
            newest_modified = newest_modified.max(modified);
        }
        // Internal symlinks (e.g. `node_modules/.bin/*` and pnpm layouts) are
        // allowed because deletion unlinks the link without traversing targets.
        if metadata.file_type().is_symlink() {
            continue;
        }
        let name = current
            .file_name()
            .and_then(|name| name.to_str())
            .unwrap_or_default();
        if depth > 0 && name.eq_ignore_ascii_case(".git") {
            return Err("artifact contains a nested .git repository marker".into());
        }
        if depth == 1 && is_top_level_artifact_env(name) {
            return Err("artifact contains a top-level .env file".into());
        }
        if metadata.is_dir() {
            let Ok(entries) = fs::read_dir(&current) else {
                continue;
            };
            for entry in entries.flatten() {
                pending.push((entry.path(), depth + 1));
            }
        }
    }
    Ok(ProjectArtifactInspection { newest_modified })
}

fn should_skip_project_search_dir(name: &str) -> bool {
    matches!(
        name,
        ".git"
            | "node_modules"
            | "target"
            | ".next"
            | ".venv"
            | "venv"
            | "vendor"
            | ".pnpm-store"
            | "dist"
            | "build"
            | "Library"
            | ".Trash"
    )
}

fn discover_project_dirs(
    root: &Path,
    home: &Path,
    cancelled: &AtomicBool,
) -> Result<Vec<PathBuf>, String> {
    const MAX_PROJECT_DISCOVERY_DEPTH: usize = 4;
    let mut found = Vec::new();
    let mut queue = std::collections::VecDeque::from([(root.to_path_buf(), 0usize)]);
    let mut visited = 0usize;
    while let Some((dir, depth)) = queue.pop_front() {
        visited += 1;
        if visited % 128 == 0 && cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        if !dir.starts_with(home) || is_protected(&dir) {
            continue;
        }
        if project_marker(&dir, "package.json") || project_marker(&dir, "Cargo.toml") {
            found.push(dir.clone());
        }
        if depth >= MAX_PROJECT_DISCOVERY_DEPTH {
            continue;
        }
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let Ok(ft) = entry.file_type() else {
                continue;
            };
            if ft.is_symlink() || !ft.is_dir() {
                continue;
            }
            let name = entry.file_name();
            if name.to_str().is_some_and(should_skip_project_search_dir) {
                continue;
            }
            queue.push_back((entry.path(), depth + 1));
        }
    }
    found.sort();
    found.dedup();
    Ok(found)
}

fn add_project_artifact_candidates(
    state: &EngineState,
    snapshot_id: &str,
    roots: &[PathBuf],
    candidates: &mut BTreeMap<String, CandidateInternal>,
    skipped_roots: &mut Vec<String>,
    cancelled: &AtomicBool,
    on_root: &mut dyn FnMut(usize, usize, &Path),
) -> Result<(), String> {
    let Some(rule) = rule_for_id("project") else {
        return Ok(());
    };
    let mut git_cache = BTreeMap::<PathBuf, Option<PathBuf>>::new();
    let total_roots = roots.len();
    for (root_index, requested_root) in roots.iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        on_root(root_index, total_roots, requested_root);
        let (base_root, root_meta) = match safe_metadata(requested_root) {
            Ok(pair) => pair,
            Err(err) => {
                skipped_roots.push(format!("{}: {err}", requested_root.display()));
                continue;
            }
        };
        if !root_meta.is_dir() || !base_root.starts_with(&state.home) || is_protected(&base_root) {
            skipped_roots.push(format!(
                "{}: outside HOME, protected, or not a directory",
                requested_root.display()
            ));
            continue;
        }
        let project_dirs = discover_project_dirs(&base_root, &state.home, cancelled)?;
        let before_candidates = candidates.len();
        let before_skipped = skipped_roots.len();
        for root in project_dirs {
            if cancelled.load(Ordering::Relaxed) {
                return Err("scan cancelled".into());
            }
            let git_toplevel = if let Some(cached) = git_cache
                .iter()
                .find_map(|(k, v)| root.starts_with(k).then(|| v.clone()))
            {
                cached
            } else {
                match find_git_toplevel(&root, &state.home) {
                    Ok(Some(toplevel)) => {
                        git_cache.insert(toplevel.clone(), Some(toplevel.clone()));
                        Some(toplevel)
                    }
                    Ok(None) => {
                        git_cache.insert(root.clone(), None);
                        None
                    }
                    Err(err) => {
                        skipped_roots.push(format!("{}: {err}", root.display()));
                        continue;
                    }
                }
            };
            let is_node = project_marker(&root, "package.json");
            let is_rust = project_marker(&root, "Cargo.toml");
            let is_next = is_node && project_has_next_dependency(&root).unwrap_or(false);
            for kind in [
                ProjectArtifactKind::NodeModules,
                ProjectArtifactKind::CargoTarget,
                ProjectArtifactKind::NextBuild,
            ] {
                let context_matches = match kind {
                    ProjectArtifactKind::NodeModules => is_node,
                    ProjectArtifactKind::CargoTarget => is_rust,
                    ProjectArtifactKind::NextBuild => is_next,
                };
                if !context_matches {
                    continue;
                }
                let path = root.join(kind.directory());
                if let Err(err) = fs::symlink_metadata(&path) {
                    if err.kind() != io::ErrorKind::NotFound {
                        skipped_roots.push(format!("{}: {err}", path.display()));
                    }
                    continue;
                }
                let (canonical_path, metadata) = match safe_metadata(&path) {
                    Ok(pair) => pair,
                    Err(err) => {
                        skipped_roots.push(format!("{}: skipped ({err})", path.display()));
                        continue;
                    }
                };
                if !metadata.is_dir()
                    || !canonical_path.starts_with(&root)
                    || canonical_path == root
                {
                    skipped_roots.push(format!(
                        "{}: skipped (not a directory inside project)",
                        path.display()
                    ));
                    continue;
                }
                if candidates
                    .values()
                    .any(|existing| existing.canonical_path == canonical_path)
                {
                    continue;
                }
                let inspection = match inspect_project_artifact(
                    git_toplevel.as_deref(),
                    &canonical_path,
                    &state.home,
                    cancelled,
                ) {
                    Ok(inspection) => inspection,
                    Err(err) if err == "scan cancelled" => return Err(err),
                    Err(err) => {
                        skipped_roots.push(format!("{}: skipped ({err})", path.display()));
                        continue;
                    }
                };
                let identity = match file_identity_from_path(&canonical_path, &metadata) {
                    Ok(identity) => identity,
                    Err(err) => {
                        skipped_roots.push(format!("{}: skipped ({err})", path.display()));
                        continue;
                    }
                };
                let recent = current_unix_seconds().saturating_sub(
                    inspection
                        .newest_modified
                        .duration_since(UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_secs(),
                ) < 7 * 24 * 60 * 60;
                let has_git = git_toplevel.is_some();
                let tier = if !has_git || recent {
                    Tier::Yellow
                } else {
                    Tier::Green
                };
                let reason = if !has_git {
                    "Selected project is not inside a Git repository; verify no custom files live in this artifact before deleting.".into()
                } else if recent {
                    "This selected project artifact changed in the last 7 days, so it requires explicit review.".into()
                } else {
                    "Confirmed project build artifact under a selected Git project root.".into()
                };
                let id = state.next_id("candidate");
                candidates.insert(
                    id.clone(),
                    CandidateInternal {
                        id,
                        snapshot_id: snapshot_id.into(),
                        rule_id: rule.id.into(),
                        owner: kind.owner().into(),
                        tier,
                        action: ActionMethod::Delete,
                        required_probe: ProbeRequirement::Owner,
                        native_tool: None,
                        project_root: Some(root.clone()),
                        project_git_root: git_toplevel.clone(),
                        project_artifact: Some(kind),
                        canonical_path,
                        identity,
                        size: 0,
                        size_known: false,
                        reason,
                        scope: format!("Selected project root: {}", root.display()),
                        restore: Some(kind.restore().into()),
                        policy_fingerprint: POLICY_FINGERPRINT.into(),
                    },
                );
            }
        }
        if candidates.len() == before_candidates && skipped_roots.len() == before_skipped {
            skipped_roots.push(format!(
                "{}: no node_modules, target, or Next.js .next artifacts found",
                requested_root.display()
            ));
        }
    }
    Ok(())
}

fn validate_project_artifact(candidate: &CandidateInternal, home: &Path) -> Result<(), String> {
    let root = candidate
        .project_root
        .as_ref()
        .ok_or("project root snapshot is missing")?;
    let kind = candidate
        .project_artifact
        .ok_or("project artifact type is missing")?;
    let (canonical_root, meta) = safe_metadata(root)?;
    if !meta.is_dir() || canonical_root != *root || !root.starts_with(home) {
        return Err("selected project root changed since review".into());
    }
    if let Some(expected_git) = &candidate.project_git_root {
        let current_git = find_git_toplevel(root, home)?;
        if current_git.as_deref() != Some(expected_git.as_path()) {
            return Err("Git repository root changed since review".into());
        }
    }
    let expected = root.join(kind.directory());
    if expected != candidate.canonical_path {
        return Err("project artifact scope changed since review".into());
    }
    let never_cancelled = AtomicBool::new(false);
    inspect_project_artifact(
        candidate.project_git_root.as_deref(),
        &candidate.canonical_path,
        home,
        &never_cancelled,
    )?;
    Ok(())
}

#[cfg(unix)]
fn allocated_file_bytes(meta: &fs::Metadata) -> u64 {
    use std::os::unix::fs::MetadataExt;
    #[cfg(target_os = "macos")]
    {
        use std::os::macos::fs::MetadataExt as MacMetadataExt;
        const SF_DATALESS: u32 = 0x4000_0000;
        if (meta.st_flags() & SF_DATALESS) != 0 {
            return 0;
        }
    }
    meta.blocks().saturating_mul(512)
}

fn entry_disk_bytes(meta: &fs::Metadata) -> u64 {
    #[cfg(unix)]
    {
        allocated_file_bytes(meta)
    }
    #[cfg(not(unix))]
    {
        meta.len()
    }
}

#[cfg(unix)]
fn logical_bytes_with_dedupe(
    path: &Path,
    seen: &mut BTreeSet<(u64, u64)>,
    cancelled: &AtomicBool,
    on_tick: &mut dyn FnMut(),
) -> Result<(u64, bool), String> {
    use std::os::unix::fs::MetadataExt;
    const TICK_ENTRIES: usize = 2_048;
    const TICK_INTERVAL: Duration = Duration::from_millis(150);
    let root_meta = match fs::symlink_metadata(path) {
        Ok(meta) => meta,
        Err(_) => return Ok((0, true)),
    };
    let root_dev = root_meta.dev();
    let mut pending = vec![path.to_path_buf()];
    let mut bytes = 0u64;
    let mut partial = false;
    let mut since_tick = 0usize;
    let mut last_tick = Instant::now();
    while let Some(current) = pending.pop() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        since_tick += 1;
        if since_tick >= TICK_ENTRIES || last_tick.elapsed() >= TICK_INTERVAL {
            since_tick = 0;
            last_tick = Instant::now();
            on_tick();
        }
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        if meta.dev() != root_dev {
            continue;
        }
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            let should_count = if meta.nlink() > 1 {
                seen.insert((meta.dev(), meta.ino()))
            } else {
                true
            };
            if should_count {
                bytes = bytes.saturating_add(allocated_file_bytes(&meta));
            }
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        for entry in entries {
            match entry {
                Ok(entry) => pending.push(entry.path()),
                Err(_) => partial = true,
            }
        }
    }
    Ok((bytes, partial))
}

#[cfg(not(unix))]
fn logical_bytes_with_dedupe(
    path: &Path,
    seen: &mut SeenFiles,
    cancelled: &AtomicBool,
    on_tick: &mut dyn FnMut(),
) -> Result<(u64, bool), String> {
    const TICK_ENTRIES: usize = 2_048;
    const TICK_INTERVAL: Duration = Duration::from_millis(150);
    let mut pending = vec![path.to_path_buf()];
    let mut bytes = 0u64;
    let mut partial = false;
    let mut since_tick = 0usize;
    let mut last_tick = Instant::now();
    while let Some(current) = pending.pop() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        since_tick += 1;
        if since_tick >= TICK_ENTRIES || last_tick.elapsed() >= TICK_INTERVAL {
            since_tick = 0;
            last_tick = Instant::now();
            on_tick();
        }
        #[cfg(windows)]
        if windows_path_safety(&current).is_err() {
            partial = true;
            continue;
        }
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_file() {
            #[cfg(windows)]
            let key = match file_identity_from_path(&current, &meta) {
                Ok(identity) => (identity.volume, identity.file_id),
                Err(_) => {
                    partial = true;
                    continue;
                }
            };
            #[cfg(not(windows))]
            let key = current;
            if seen.insert(key) {
                bytes = bytes.saturating_add(meta.len());
            }
            continue;
        }
        if !meta.is_dir() {
            continue;
        }
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(_) => {
                partial = true;
                continue;
            }
        };
        for entry in entries {
            match entry {
                Ok(entry) => pending.push(entry.path()),
                Err(_) => partial = true,
            }
        }
    }
    Ok((bytes, partial))
}

#[cfg(test)]
fn assign_candidate_measurements(
    candidates: &mut BTreeMap<String, CandidateInternal>,
    cancelled: &AtomicBool,
) -> Result<bool, String> {
    assign_candidate_measurements_with_progress(candidates, cancelled, |_, _, _| {})
}

fn assign_candidate_measurements_with_progress<F>(
    candidates: &mut BTreeMap<String, CandidateInternal>,
    cancelled: &AtomicBool,
    mut on_progress: F,
) -> Result<bool, String>
where
    F: FnMut(usize, usize, Option<&str>),
{
    let mut ids: Vec<String> = candidates.keys().cloned().collect();
    ids.sort_by(|left, right| {
        candidates[left]
            .canonical_path
            .cmp(&candidates[right].canonical_path)
    });
    let total_items = ids.len();
    let mut partial = false;
    #[cfg(unix)]
    let mut seen = BTreeSet::<(u64, u64)>::new();
    #[cfg(not(unix))]
    let mut seen = SeenFiles::new();
    let mut measured_dirs = Vec::<PathBuf>::new();
    for (index, id) in ids.into_iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        let (owner, path, is_native, is_dir) = {
            let candidate = candidates.get(&id).ok_or("candidate disappeared")?;
            (
                candidate.owner.clone(),
                candidate.canonical_path.clone(),
                candidate.action == ActionMethod::NativeTool,
                candidate.identity.is_dir,
            )
        };
        on_progress(index, total_items, Some(&owner));
        if is_native {
            let candidate = candidates.get_mut(&id).ok_or("candidate disappeared")?;
            // A tool-owned prune has an intentionally unknown reclaim size;
            // never turn the whole current store size into a promise.
            candidate.size = 0;
            candidate.size_known = false;
            on_progress(index + 1, total_items, Some(&owner));
            continue;
        }
        if measured_dirs
            .iter()
            .any(|root| path.starts_with(root) && path != *root)
        {
            let candidate = candidates.get_mut(&id).ok_or("candidate disappeared")?;
            candidate.size = 0;
            candidate.size_known = true;
            on_progress(index + 1, total_items, Some(&owner));
            continue;
        }
        let mut tick = || on_progress(index, total_items, Some(&owner));
        let (bytes, was_partial) =
            logical_bytes_with_dedupe(&path, &mut seen, cancelled, &mut tick)?;
        if is_dir {
            measured_dirs.push(path);
        }
        let candidate = candidates.get_mut(&id).ok_or("candidate disappeared")?;
        candidate.size = bytes;
        candidate.size_known = !was_partial;
        partial |= was_partial;
        on_progress(index + 1, total_items, Some(&owner));
    }
    Ok(partial)
}

fn current_unix_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn current_platform() -> &'static str {
    #[cfg(windows)]
    {
        "windows"
    }
    #[cfg(not(windows))]
    {
        "macos"
    }
}

fn cleanup_breakdown_snapshot(
    snapshot_id: &str,
    home: &Path,
    candidates: &BTreeMap<String, CandidateInternal>,
    skipped_roots: &[String],
    measurement_partial: bool,
) -> CleanupBreakdownSnapshot {
    // Candidates were just canonicalized and policy-checked during discovery;
    // skip redundant filesystem re-validation here (preflight and clean still
    // revalidate every candidate at the action boundary).
    let mut selected: Vec<&CandidateInternal> = candidates
        .values()
        .filter(|candidate| {
            candidate.policy_fingerprint == POLICY_FINGERPRINT
                && candidate.canonical_path.starts_with(home)
                && !is_protected(&candidate.canonical_path)
        })
        .collect();
    let invalid_candidates = candidates.len().saturating_sub(selected.len());
    selected.sort_by(|left, right| {
        left.canonical_path
            .components()
            .count()
            .cmp(&right.canonical_path.components().count())
            .then_with(|| left.canonical_path.cmp(&right.canonical_path))
            .then_with(|| {
                (left.action != ActionMethod::Delete).cmp(&(right.action != ActionMethod::Delete))
            })
            .then_with(|| right.size.cmp(&left.size))
    });
    let mut accepted_roots = Vec::<&CandidateInternal>::new();
    for candidate in selected {
        if !accepted_roots
            .iter()
            .any(|root| candidate.canonical_path.starts_with(&root.canonical_path))
        {
            accepted_roots.push(candidate);
        }
    }
    let mut totals = BTreeMap::<CleanupCategoryId, (usize, u64)>::new();
    for candidate in accepted_roots {
        let Some(rule) = rule_for_id(&candidate.rule_id) else {
            continue;
        };
        let total = totals.entry(rule.cleanup_category).or_insert((0, 0));
        total.0 += 1;
        total.1 += candidate.size;
    }
    let volume = volume_stats(home);
    CleanupBreakdownSnapshot {
        snapshot_id: snapshot_id.into(),
        volume_id: volume.id,
        volume_capacity_bytes: volume.total,
        volume_available_bytes: volume.free,
        measurement_kind: if cfg!(unix) {
            "allocated"
        } else {
            "logicalFallback"
        }
        .into(),
        completed_at: current_unix_seconds(),
        scope: "exactRuleEngineHome".into(),
        is_partial: !skipped_roots.is_empty() || invalid_candidates > 0 || measurement_partial,
        skipped_roots: skipped_roots.to_vec(),
        categories: totals
            .into_iter()
            .map(
                |(category_id, (candidate_count, measured_bytes))| CleanupBreakdownCategory {
                    category_id,
                    candidate_count,
                    measured_bytes,
                },
            )
            .collect(),
    }
}

fn scan_snapshot(
    state: &mut EngineState,
    roots: &[String],
    only: Option<Vec<String>>,
) -> ScanSnapshot {
    let cancelled = AtomicBool::new(false);
    scan_snapshot_with_progress(state, roots, only, &cancelled, |_| {})
        .expect("in-memory scan cannot be cancelled")
}

fn scan_snapshot_with_progress<F>(
    state: &mut EngineState,
    roots: &[String],
    only: Option<Vec<String>>,
    cancelled: &AtomicBool,
    mut progress: F,
) -> Result<ScanSnapshot, String>
where
    F: FnMut(ScanProgress),
{
    let snapshot_id = state.next_id("snapshot");
    let wanted: Option<BTreeSet<String>> = only.map(|items| items.into_iter().collect());
    let run_project_scan = wanted
        .as_ref()
        .is_some_and(|items| items.contains("project"))
        && rule_for_id("project")
            .is_some_and(|rule| rule.supported_on.contains(&current_platform()));
    // Root input is only a delete/scan authority in explicit project-artifact
    // mode; do not validate unrelated default_roots on exact-rule home scans.
    let (validated_roots, mut skipped_roots) = if run_project_scan {
        canonical_roots(roots, &state.home)
    } else {
        (Vec::new(), Vec::new())
    };
    let mut candidates = BTreeMap::new();
    let mut denied_set = BTreeSet::new();
    let selected_rules: Vec<Rule> = RULES
        .iter()
        .copied()
        .filter(|rule| rule.supported_on.contains(&current_platform()))
        .filter(|rule| rule.id != "project" || run_project_scan)
        .filter(|rule| wanted.as_ref().is_none_or(|items| items.contains(rule.id)))
        .collect();
    let run_pkg_native = selected_rules.iter().any(|rule| rule.id == "pkg");
    let total_rules = selected_rules.len();
    for (index, rule) in selected_rules.into_iter().enumerate() {
        if cancelled.load(Ordering::Relaxed) {
            return Err("scan cancelled".into());
        }
        progress(ScanProgress {
            completed_rules: index,
            total_rules,
            stage: "discovering",
            completed_items: index,
            total_items: total_rules,
            current_label: Some(rule.id.into()),
            message: format!("Scanning {}", rule.title),
        });
        let discovered = rules::paths_for_with_env(rule.id, &state.home, &state.env);
        for denied_path in discovered.denied {
            let display = denied_path.display().to_string();
            denied_set.insert(display.clone());
            let note = format!("{display}: permission denied (Full Disk Access may be required)");
            if !skipped_roots.contains(&note) {
                skipped_roots.push(note);
            }
        }
        for path in discovered.paths {
            if cancelled.load(Ordering::Relaxed) {
                return Err("scan cancelled".into());
            }
            add_candidate_with_skipped(
                state,
                &snapshot_id,
                rule,
                path,
                &mut candidates,
                &mut skipped_roots,
                &mut denied_set,
            );
        }
        progress(ScanProgress {
            completed_rules: index + 1,
            total_rules,
            stage: "discovering",
            completed_items: index + 1,
            total_items: total_rules,
            current_label: Some(rule.id.into()),
            message: format!("Scanned {}", rule.title),
        });
    }
    if run_pkg_native {
        let mut on_tool = |completed_items, total_items, tool: &'static str| {
            progress(ScanProgress {
                completed_rules: total_rules,
                total_rules,
                stage: "tools",
                completed_items,
                total_items,
                current_label: Some(tool.into()),
                message: format!("Checking {tool}"),
            });
        };
        add_native_tool_candidates(
            state,
            &snapshot_id,
            &mut candidates,
            cancelled,
            &mut on_tool,
        )?;
    }
    if run_project_scan {
        let total_roots = validated_roots.len();
        progress(ScanProgress {
            completed_rules: total_rules,
            total_rules,
            stage: "projects",
            completed_items: 0,
            total_items: total_roots,
            current_label: None,
            message: "Scanning selected project folders".into(),
        });
        let mut on_root = |completed_items, total_items, root: &Path| {
            let label = format_project_label(root);
            progress(ScanProgress {
                completed_rules: total_rules,
                total_rules,
                stage: "projects",
                completed_items,
                total_items,
                current_label: Some(label.clone()),
                message: format!("Scanning project {label}"),
            });
        };
        add_project_artifact_candidates(
            state,
            &snapshot_id,
            &validated_roots,
            &mut candidates,
            &mut skipped_roots,
            cancelled,
            &mut on_root,
        )?;
        progress(ScanProgress {
            completed_rules: total_rules,
            total_rules,
            stage: "projects",
            completed_items: total_roots,
            total_items: total_roots,
            current_label: None,
            message: "Scanned selected project folders".into(),
        });
    }
    let measurement_partial = assign_candidate_measurements_with_progress(
        &mut candidates,
        cancelled,
        |completed_items, total_items, label| {
            let message = match label {
                Some(owner) => format!("Measuring {owner} ({completed_items}/{total_items})"),
                None => format!("Measuring candidates ({completed_items}/{total_items})"),
            };
            progress(ScanProgress {
                completed_rules: total_rules,
                total_rules,
                stage: "measuring",
                completed_items,
                total_items,
                current_label: label.map(str::to_string),
                message,
            });
        },
    )?;
    let mut categories = Vec::new();
    for rule in RULES {
        if rule.id == "project" {
            let mut by_root = BTreeMap::<PathBuf, Vec<&CandidateInternal>>::new();
            for candidate in candidates
                .values()
                .filter(|candidate| candidate.rule_id == rule.id)
            {
                if let Some(root) = &candidate.project_root {
                    by_root.entry(root.clone()).or_default().push(candidate);
                }
            }
            for (root, group) in by_root {
                let mut entries: Vec<Entry> = group
                    .into_iter()
                    .map(|candidate| Entry {
                        id: candidate.id.clone(),
                        path: candidate.canonical_path.to_string_lossy().to_string(),
                        owner: candidate.owner.clone(),
                        size: candidate.size,
                        size_known: candidate.size_known,
                        reason: candidate.reason.clone(),
                        scope: candidate.scope.clone(),
                        restore: candidate.restore.clone(),
                        tier: candidate.tier,
                    })
                    .collect();
                entries.sort_by(|a, b| b.size.cmp(&a.size));
                let total = entries.iter().map(|entry| entry.size).sum();
                let tier = if candidates.values().any(|candidate| {
                    candidate.project_root.as_ref() == Some(&root) && candidate.tier == Tier::Yellow
                }) {
                    Tier::Yellow
                } else {
                    Tier::Green
                };
                categories.push(Category {
                    id: format!("project:{}", root.display()),
                    title: format!("Project artifacts — {}", format_project_label(&root)),
                    tier,
                    note: rule.note.into(),
                    manual: rule.restore.map(str::to_string),
                    entries,
                    total,
                });
            }
            continue;
        }
        let mut entries: Vec<Entry> = candidates
            .values()
            .filter(|candidate| candidate.rule_id == rule.id)
            .map(|candidate| Entry {
                id: candidate.id.clone(),
                path: candidate.canonical_path.to_string_lossy().to_string(),
                owner: candidate.owner.clone(),
                size: candidate.size,
                size_known: candidate.size_known,
                reason: candidate.reason.clone(),
                scope: candidate.scope.clone(),
                restore: candidate.restore.clone(),
                tier: candidate.tier,
            })
            .collect();
        entries.sort_by(|a, b| b.size.cmp(&a.size));
        let total = entries.iter().map(|entry| entry.size).sum();
        if !entries.is_empty() {
            categories.push(Category {
                id: rule.id.into(),
                title: rule.title.into(),
                tier: rule.tier,
                note: rule.note.into(),
                manual: rule.restore.map(str::to_string),
                entries,
                total,
            });
        }
    }
    if cancelled.load(Ordering::Relaxed) {
        return Err("scan cancelled".into());
    }
    let total_candidates = candidates.len();
    progress(ScanProgress {
        completed_rules: total_rules,
        total_rules,
        stage: "finalizing",
        completed_items: total_candidates,
        total_items: total_candidates,
        current_label: None,
        message: "Finalizing scan results".into(),
    });
    let fda = probe_full_disk_access(&state.home);
    if !run_project_scan {
        for denied_path in &fda.denied_paths {
            denied_set.insert(denied_path.clone());
            let note =
                format!("{denied_path}: permission denied (Full Disk Access may be required)");
            if !skipped_roots.contains(&note) {
                skipped_roots.push(note);
            }
        }
    }
    let denied_paths: Vec<String> = denied_set.into_iter().collect();
    let breakdown = cleanup_breakdown_snapshot(
        &snapshot_id,
        &state.home,
        &candidates,
        &skipped_roots,
        measurement_partial,
    );
    if cancelled.load(Ordering::Relaxed) {
        return Err("scan cancelled".into());
    }
    state
        .snapshots
        .insert(snapshot_id.clone(), SnapshotInternal { candidates });
    Ok(ScanSnapshot {
        id: snapshot_id,
        policy_fingerprint: POLICY_FINGERPRINT.into(),
        categories,
        skipped_roots,
        denied_paths,
        full_disk_access: fda.state,
        breakdown,
    })
}

fn format_project_label(root: &Path) -> String {
    let base = root
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or("selected project");
    let generic = matches!(
        base,
        "app" | "src-tauri" | "web" | "landing" | "frontend" | "backend" | "client" | "server"
    );
    if generic {
        if let Some(parent) = root
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
        {
            return format!("{parent} / {base}");
        }
    }
    base.to_string()
}

fn validate_candidate_classified(
    candidate: &CandidateInternal,
    home: &Path,
) -> Result<(), ValidationError> {
    if candidate.policy_fingerprint != POLICY_FINGERPRINT {
        return Err(ValidationError::new(
            "identity_or_scope_changed",
            "policy changed since scan",
        ));
    }
    if candidate.snapshot_id.is_empty() || candidate.rule_id.is_empty() {
        return Err(ValidationError::new(
            "identity_or_scope_changed",
            "invalid snapshot candidate",
        ));
    }
    let (canonical, meta) = safe_metadata_typed(&candidate.canonical_path)?;
    if canonical != candidate.canonical_path {
        return Err(ValidationError::new(
            "identity_or_scope_changed",
            "path changed since scan",
        ));
    }
    if !canonical.starts_with(home) || is_protected(&canonical) {
        return Err(ValidationError::new(
            "identity_or_scope_changed",
            "outside safe HOME policy or protected",
        ));
    }
    if canonical.file_name().is_none_or(is_never_os_name) {
        return Err(ValidationError::new(
            "identity_or_scope_changed",
            "protected name",
        ));
    }
    let current = file_identity_from_path(&canonical, &meta)
        .map_err(|detail| ValidationError::new("identity_or_scope_changed", detail))?;
    if current != candidate.identity {
        return Err(ValidationError::new(
            "identity_or_scope_changed",
            "file identity changed since scan",
        ));
    }
    if candidate.action == ActionMethod::NativeTool {
        validate_native_tool(candidate, home)
            .map_err(|detail| ValidationError::new("tool_unavailable", detail))?;
    }
    if candidate.project_root.is_some() {
        validate_project_artifact(candidate, home).map_err(|detail| {
            let lower = detail.to_ascii_lowercase();
            let code =
                if lower.contains("symlink") || lower.contains("limit") || lower.contains("exceed")
                {
                    "project_limit_or_symlink"
                } else if lower.contains("permission") || lower.contains("denied") {
                    "permission_denied"
                } else if lower.contains("not found")
                    || lower.contains("no such file")
                    || lower.contains("no longer exists")
                {
                    "not_found"
                } else {
                    "identity_or_scope_changed"
                };
            let detail = if code == "not_found" {
                "Path no longer exists".to_string()
            } else {
                detail
            };
            ValidationError::new(code, detail)
        })?;
    }
    Ok(())
}

fn validate_candidate(candidate: &CandidateInternal, home: &Path) -> Result<(), String> {
    validate_candidate_classified(candidate, home).map_err(|error| error.detail)
}

#[derive(Clone, Debug, PartialEq, Eq)]
enum ProbeState {
    Idle,
    Busy(Vec<String>),
    Unknown {
        reason_code: &'static str,
        detail: String,
    },
}

/// OS-facing state is isolated so the policy can be fixture-tested without
/// invoking `pgrep`/`ps`/`lsof`/`tasklist`. A probe failure is deliberately
/// not an idle result.
trait SafetyProbe {
    fn owner_state(&self, owner: &str) -> ProbeState;
    fn sqlite_state(&self, candidate: &Path) -> ProbeState;
    /// Chromium/Electron profile lock of the owner. The default is the real
    /// check below `home`; a fixture home without a lock file is inert.
    fn singleton_lock_state(&self, owner: &str, candidate: &Path, home: &Path) -> ProbeState {
        system_singleton_lock_state(owner, candidate, home)
    }
    /// Allocated bytes of a path, measured immediately before the effect.
    fn allocated_bytes(&self, path: &Path) -> Option<u64> {
        du_bytes(path)
    }
    /// Clears cached process/lock snapshots before a fresh final admission
    /// check at the deletion boundary (e.g. after a slow `du` measurement).
    fn invalidate_process_cache(&self) {}
}

#[cfg(unix)]
#[derive(Clone, Debug, PartialEq, Eq)]
struct ProcessEntry {
    uid: u32,
    pid: u32,
    comm_path: String,
    comm_name: String,
}

#[cfg(unix)]
#[derive(Default)]
struct UnixProbeCache {
    snapshot: Option<Result<Vec<ProcessEntry>, (&'static str, String)>>,
    owners: BTreeMap<String, ProbeState>,
    locks: BTreeMap<(String, PathBuf), ProbeState>,
}

#[cfg(windows)]
#[derive(Default)]
struct WindowsProbeCache {
    images: Option<Result<BTreeSet<String>, (&'static str, String)>>,
    owners: BTreeMap<String, ProbeState>,
}

struct SystemSafetyProbe {
    #[cfg(unix)]
    cache: Mutex<UnixProbeCache>,
    #[cfg(windows)]
    cache: Mutex<WindowsProbeCache>,
}

impl SystemSafetyProbe {
    fn new() -> Self {
        Self {
            #[cfg(unix)]
            cache: Mutex::new(UnixProbeCache::default()),
            #[cfg(windows)]
            cache: Mutex::new(WindowsProbeCache::default()),
        }
    }
}

#[cfg(unix)]
fn current_euid() -> u32 {
    extern "C" {
        fn geteuid() -> u32;
    }
    // SAFETY: `geteuid` takes no arguments and cannot fail.
    unsafe { geteuid() }
}

#[cfg(unix)]
fn local_hostname() -> Option<String> {
    static HOST: OnceLock<Option<String>> = OnceLock::new();
    HOST.get_or_init(|| {
        extern "C" {
            fn gethostname(name: *mut std::ffi::c_char, namelen: usize) -> std::ffi::c_int;
        }
        let mut buf = [0u8; 256];
        // SAFETY: `buf` is valid writable memory of `buf.len()` bytes.
        let rc = unsafe { gethostname(buf.as_mut_ptr().cast(), buf.len()) };
        if rc != 0 {
            return None;
        }
        let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
        let text = String::from_utf8_lossy(&buf[..end]).trim().to_string();
        (!text.is_empty()).then_some(text)
    })
    .clone()
}

#[cfg(unix)]
fn hosts_match(lock_host: &str, local_host: &str) -> bool {
    let normalize = |value: &str| {
        let lower = value.trim().to_ascii_lowercase();
        lower.strip_suffix(".local").unwrap_or(&lower).to_string()
    };
    let a = normalize(lock_host);
    let b = normalize(local_host);
    !a.is_empty() && a == b
}

#[cfg(unix)]
fn parse_ps_output(stdout: &str) -> Vec<ProcessEntry> {
    let mut entries = Vec::new();
    for line in stdout.lines() {
        let trimmed = line.trim_start();
        if trimmed.is_empty() {
            continue;
        }
        let Some((uid_str, rest)) = trimmed.split_once(char::is_whitespace) else {
            continue;
        };
        let rest = rest.trim_start();
        let Some((pid_str, comm_raw)) = rest.split_once(char::is_whitespace) else {
            continue;
        };
        let (Ok(uid), Ok(pid)) = (uid_str.parse::<u32>(), pid_str.parse::<u32>()) else {
            continue;
        };
        let comm_path = comm_raw.trim().to_string();
        if comm_path.is_empty() {
            continue;
        }
        let comm_name = Path::new(&comm_path)
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or(&comm_path)
            .to_string();
        entries.push(ProcessEntry {
            uid,
            pid,
            comm_path,
            comm_name,
        });
    }
    entries
}

#[cfg(unix)]
fn capture_process_snapshot() -> Result<Vec<ProcessEntry>, (&'static str, String)> {
    #[cfg(target_os = "macos")]
    let ps_bin = "/bin/ps";
    #[cfg(not(target_os = "macos"))]
    let ps_bin = "ps";
    let mut command = Command::new(ps_bin);
    command.args(["-axo", "uid=,pid=,comm="]);
    match output_with_timeout(&mut command, EXTERNAL_PROBE_TIMEOUT) {
        Ok(output) if output.status.success() => {
            Ok(parse_ps_output(&String::from_utf8_lossy(&output.stdout)))
        }
        Ok(_) => Err((
            "process_probe_unavailable",
            "process table snapshot returned an unexpected status".into(),
        )),
        Err(MeasurementCommandError::TimedOut) => Err((
            "process_probe_timeout",
            "process table snapshot timed out".into(),
        )),
        Err(MeasurementCommandError::Failed) => Err((
            "process_probe_unavailable",
            "process table snapshot is unavailable".into(),
        )),
    }
}

#[derive(Clone, Copy)]
#[cfg_attr(windows, allow(dead_code))]
enum OwnerMatcher {
    ExactName(&'static str),
    PathContains(&'static str),
    NamePrefix(&'static str),
}

/// Exact-string and path-based process matchers (never regex, so names like
/// `Browser Helper (Aperitif Renderer)` and `zoom.us` match literally).
/// Generic runtimes (`node`, `python`, `python3`, `ruby`) are absent.
#[cfg_attr(windows, allow(dead_code))]
fn process_matchers_for_owner(owner: &str) -> Vec<OwnerMatcher> {
    use OwnerMatcher::{ExactName as Name, NamePrefix as Prefix, PathContains as Path};
    match owner {
        "Cursor" => vec![
            Name("Cursor"),
            Name("Cursor Helper"),
            Name("Cursor Helper (Renderer)"),
            Name("Cursor Helper (GPU)"),
            Name("Cursor Helper (Plugin)"),
        ],
        "Code" => vec![
            Name("Code"),
            Name("Code Helper"),
            Name("Code Helper (Renderer)"),
            Name("Code Helper (GPU)"),
            Name("Code Helper (Plugin)"),
        ],
        "Code - Insiders" => vec![
            Name("Code - Insiders"),
            Name("Code - Insiders Helper"),
            Name("Code - Insiders Helper (Renderer)"),
            Name("Code - Insiders Helper (GPU)"),
        ],
        "Windsurf" => vec![
            Name("Windsurf"),
            Name("Windsurf Helper"),
            Name("Windsurf Helper (Renderer)"),
            Name("Windsurf Helper (GPU)"),
        ],
        "Antigravity" => vec![
            Name("Antigravity"),
            Name("Antigravity Helper"),
            Name("Antigravity Helper (Renderer)"),
            Name("Antigravity Helper (GPU)"),
        ],
        "Zed" => vec![Name("zed"), Name("Zed")],
        "Slack" => vec![
            Name("Slack"),
            Name("Slack Helper"),
            Name("Slack Helper (Renderer)"),
            Name("Slack Helper (GPU)"),
        ],
        "Figma" => vec![
            Name("Figma"),
            Name("Figma Helper"),
            Name("Figma Helper (Renderer)"),
            Name("Figma Helper (GPU)"),
        ],
        // Scope shared `Browser Helper (Aperitif*)` processes by app bundle so
        // Dia never blocks Arc and vice versa.
        "Dia" => vec![Name("Dia"), Path("/Dia.app/Contents/")],
        "Arc" => vec![
            Name("Arc"),
            Name("Arc Helper"),
            Name("Arc Helper (Renderer)"),
            Name("Arc Helper (GPU)"),
            Path("/Arc.app/Contents/"),
        ],
        "Claude Desktop" => vec![
            Name("Claude"),
            Name("Claude Helper"),
            Name("Claude Helper (Renderer)"),
            Name("Claude Helper (GPU)"),
            Path("/Claude.app/Contents/"),
        ],
        "Claude Code" => vec![Name("claude")],
        "Codex Desktop" => vec![
            Name("Codex"),
            Name("Codex Helper"),
            Name("Codex Helper (Renderer)"),
            Name("Codex Helper (GPU)"),
            Path("/Codex.app/Contents/"),
        ],
        "Codex CLI" => vec![Name("codex")],
        "ChatGPT" => vec![Name("ChatGPT"), Name("ChatGPT Helper")],
        "Lark" => vec![
            Name("Lark"),
            Name("Lark Helper"),
            Name("Lark Helper (Renderer)"),
        ],
        "Xcode" => vec![
            Name("Xcode"),
            Name("xcodebuild"),
            Name("xctest"),
            Name("XCTRunner"),
            Name("XCBBuildService"),
            Name("swift-frontend"),
        ],
        "CoreSimulator" => vec![
            Name("Simulator"),
            Name("CoreSimulatorService"),
            Name("simctl"),
        ],
        "Xcode DeviceSupport" => vec![Name("Xcode"), Name("devicectl")],
        "Discord" => vec![
            Name("Discord"),
            Name("Discord Helper"),
            Name("Discord Helper (Renderer)"),
            Name("Discord Helper (GPU)"),
        ],
        "Zoom" => vec![Name("zoom.us")],
        "Telegram" => vec![Name("Telegram"), Name("Telegram Desktop")],
        "Notion" => vec![
            Name("Notion"),
            Name("Notion Helper"),
            Name("Notion Helper (Renderer)"),
            Name("Notion Helper (GPU)"),
        ],
        "Obsidian" => vec![
            Name("Obsidian"),
            Name("Obsidian Helper"),
            Name("Obsidian Helper (Renderer)"),
            Name("Obsidian Helper (GPU)"),
        ],
        "Spotify" => vec![
            Name("Spotify"),
            Name("Spotify Helper"),
            Name("Spotify Helper (Renderer)"),
            Name("Spotify Helper (GPU)"),
        ],
        "Linear" => vec![
            Name("Linear"),
            Name("Linear Helper"),
            Name("Linear Helper (Renderer)"),
            Name("Linear Helper (GPU)"),
        ],
        "Raycast" => vec![Name("Raycast")],
        "Steam" => vec![Name("steam_osx"), Name("Steam Helper")],
        "Microsoft Teams" => vec![Name("MSTeams"), Name("Microsoft Teams")],
        "Adobe" => vec![Prefix("Adobe "), Path("/Adobe ")],
        "Dropbox" => vec![Name("Dropbox")],
        "Google Drive" => vec![Name("Google Drive")],
        "OneDrive" => vec![Name("OneDrive")],
        "Google Chrome" => vec![
            Name("Google Chrome"),
            Name("Google Chrome Helper"),
            Name("Google Chrome Helper (Renderer)"),
            Name("Google Chrome Helper (GPU)"),
        ],
        "Google Chrome Beta" => vec![
            Name("Google Chrome Beta"),
            Name("Google Chrome Beta Helper"),
            Path("/Google Chrome Beta.app/Contents/"),
        ],
        "Google Chrome Canary" => vec![
            Name("Google Chrome Canary"),
            Name("Google Chrome Canary Helper"),
            Path("/Google Chrome Canary.app/Contents/"),
        ],
        "Google Chrome Dev" => vec![
            Name("Google Chrome Dev"),
            Name("Google Chrome Dev Helper"),
            Path("/Google Chrome Dev.app/Contents/"),
        ],
        "Brave Browser" => vec![
            Name("Brave Browser"),
            Name("Brave Browser Helper"),
            Name("Brave Browser Helper (Renderer)"),
            Name("Brave Browser Helper (GPU)"),
        ],
        "Brave Browser Beta" => vec![
            Name("Brave Browser Beta"),
            Path("/Brave Browser Beta.app/Contents/"),
        ],
        "Brave Browser Nightly" => vec![
            Name("Brave Browser Nightly"),
            Path("/Brave Browser Nightly.app/Contents/"),
        ],
        "Microsoft Edge" => vec![
            Name("Microsoft Edge"),
            Name("Microsoft Edge Helper"),
            Name("Microsoft Edge Helper (Renderer)"),
            Name("Microsoft Edge Helper (GPU)"),
        ],
        "Microsoft Edge Beta" => vec![
            Name("Microsoft Edge Beta"),
            Path("/Microsoft Edge Beta.app/Contents/"),
        ],
        "Microsoft Edge Canary" => vec![
            Name("Microsoft Edge Canary"),
            Path("/Microsoft Edge Canary.app/Contents/"),
        ],
        "Microsoft Edge Dev" => vec![
            Name("Microsoft Edge Dev"),
            Path("/Microsoft Edge Dev.app/Contents/"),
        ],
        "Chromium" => vec![Name("Chromium"), Name("Chromium Helper")],
        "Vivaldi" => vec![Name("Vivaldi"), Name("Vivaldi Helper")],
        "Opera" => vec![
            Name("Opera"),
            Name("Opera Helper"),
            Path("/Opera.app/Contents/"),
        ],
        "Firefox" => vec![Name("firefox"), Path("/Firefox.app/Contents/")],
        "Zen" => vec![
            Name("zen"),
            Name("Zen"),
            Path("/Zen.app/Contents/"),
            Path("/Zen Browser.app/Contents/"),
        ],
        "Orion" => vec![Name("Orion")],
        "Safari" => vec![Name("Safari"), Path("/Safari.app/Contents/")],
        "JetBrains" => vec![
            Name("idea"),
            Name("pycharm"),
            Name("webstorm"),
            Name("goland"),
            Name("clion"),
            Name("rustrover"),
            Name("rubymine"),
            Name("phpstorm"),
            Name("datagrip"),
            Name("rider"),
            Name("fleet"),
            Name("jetbrains-toolbox"),
        ],
        "Playwright" => vec![Name("playwright"), Path("/ms-playwright/")],
        "TypeScript" => vec![Name("tsc"), Name("tsserver")],
        "node-gyp" => vec![Name("node-gyp")],
        "Vite" => vec![Name("vite")],
        "webpack" => vec![Name("webpack")],
        "ESLint" => vec![Name("eslint"), Name("eslint_d")],
        "Prettier" => vec![Name("prettier")],
        "Turborepo" => vec![Name("turbo")],
        "Parcel" => vec![Name("parcel")],
        "Ruff" => vec![Name("ruff")],
        "mypy" => vec![Name("mypy"), Name("dmypy")],
        "Yarn" => vec![Name("yarn")],
        "Cargo" => vec![Name("cargo"), Name("rustc")],
        "Rustup" => vec![Name("rustup")],
        "Go" => vec![Name("go")],
        "CocoaPods" => vec![Name("pod")],
        "Poetry" => vec![Name("poetry")],
        "SwiftPM" => vec![Name("swift-package"), Name("swift-build")],
        "Gradle" => vec![Name("gradle")],
        // Background `adb` does not write static SDK caches; omit it to avoid false blocks.
        "Android SDK" => vec![Name("emulator"), Name("studio")],
        "Android Studio" => vec![Name("studio")],
        "pnpm" => vec![Name("pnpm")],
        "npm" => vec![Name("npm")],
        "Bun" => vec![Name("bun")],
        "uv" => vec![Name("uv")],
        "pip" => vec![Name("pip"), Name("pip3")],
        // Never include `ruby`: unrelated Ruby processes must not block Homebrew.
        "Homebrew" => vec![Name("brew")],
        "Hugging Face" => vec![Name("huggingface-cli"), Name("hf")],
        "Project Node build" => vec![
            Name("pnpm"),
            Name("npm"),
            Name("npx"),
            Name("yarn"),
            Name("bun"),
        ],
        "Project Rust build" => vec![Name("cargo"), Name("rustc"), Name("build-script-build")],
        _ => Vec::new(),
    }
}

#[cfg(test)]
fn process_names_for_owner(owner: &str) -> Vec<&'static str> {
    process_matchers_for_owner(owner)
        .into_iter()
        .filter_map(|matcher| match matcher {
            OwnerMatcher::ExactName(name) => Some(name),
            _ => None,
        })
        .collect()
}

/// Returns true when a bundle-relative path (the suffix after `.app/Contents/`)
/// points to a macOS background app extension, XPC service, login item, crash
/// handler, or updater helper that can run while the owning app is closed.
#[cfg(unix)]
fn is_background_bundle_service(relative: &str) -> bool {
    let trimmed = relative.trim_start_matches('/');
    let has_segment = |segment: &str| {
        trimmed.starts_with(segment)
            || trimmed
                .as_bytes()
                .windows(segment.len() + 1)
                .any(|window| window[0] == b'/' && &window[1..] == segment.as_bytes())
    };
    trimmed.contains(".appex/")
        || trimmed.ends_with(".appex")
        || has_segment("PlugIns/")
        || has_segment("Extensions/")
        || has_segment("XPCServices/")
        || has_segment("Library/LoginItems/")
        || has_segment("Library/Spotlight/")
        || has_segment("Library/QuickLook/")
        || trimmed.contains("crashpad_handler")
        || trimmed.contains("ShipIt")
}

#[cfg(unix)]
fn process_matches_owner(entry: &ProcessEntry, owner: &str) -> bool {
    let matchers = process_matchers_for_owner(owner);
    matchers.iter().any(|matcher| match matcher {
        OwnerMatcher::ExactName(name) => entry.comm_name == *name,
        OwnerMatcher::PathContains(fragment) => {
            entry
                .comm_path
                .split_once(fragment)
                .is_some_and(|(_, suffix)| {
                    !(fragment.contains(".app/Contents/") && is_background_bundle_service(suffix))
                })
        }
        OwnerMatcher::NamePrefix(prefix) => entry.comm_name.starts_with(prefix),
    })
}

#[cfg(unix)]
fn owner_state_from_snapshot(owner: &str, entries: &[ProcessEntry], euid: u32) -> ProbeState {
    if process_matchers_for_owner(owner).is_empty() {
        return ProbeState::Idle;
    }
    let mut busy = BTreeSet::new();
    for entry in entries {
        if entry.uid == euid && process_matches_owner(entry, owner) {
            busy.insert(entry.comm_name.clone());
        }
    }
    if busy.is_empty() {
        ProbeState::Idle
    } else {
        ProbeState::Busy(busy.into_iter().collect())
    }
}

#[cfg(unix)]
impl SystemSafetyProbe {
    fn snapshot_cloned(&self) -> Result<Vec<ProcessEntry>, (&'static str, String)> {
        let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(cached) = &guard.snapshot {
            return cached.clone();
        }
        drop(guard);
        let fresh = capture_process_snapshot();
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        guard.snapshot = Some(fresh.clone());
        fresh
    }
}

#[cfg(not(windows))]
impl SafetyProbe for SystemSafetyProbe {
    fn owner_state(&self, owner: &str) -> ProbeState {
        if process_matchers_for_owner(owner).is_empty() {
            return ProbeState::Idle;
        }
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .get(owner)
            .cloned();
        if let Some(cached) = cached {
            return cached;
        }
        let state = match self.snapshot_cloned() {
            Ok(entries) => owner_state_from_snapshot(owner, &entries, current_euid()),
            Err((reason_code, detail)) => ProbeState::Unknown {
                reason_code,
                detail,
            },
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .insert(owner.to_string(), state.clone());
        state
    }

    fn singleton_lock_state(&self, owner: &str, candidate: &Path, home: &Path) -> ProbeState {
        let dirs = singleton_lock_dirs(owner, candidate, home);
        let mut unknown: Option<(&'static str, String)> = None;
        for dir in dirs {
            let key = (owner.to_string(), dir.clone());
            let cached = self
                .cache
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .locks
                .get(&key)
                .cloned();
            let dir_state = if let Some(cached) = cached {
                cached
            } else {
                let computed = singleton_lock_state_for_dir(owner, &dir, &mut |pid| {
                    let entries = self.snapshot_cloned()?;
                    Ok(entries.into_iter().find(|entry| entry.pid == pid))
                });
                self.cache
                    .lock()
                    .unwrap_or_else(|e| e.into_inner())
                    .locks
                    .insert(key, computed.clone());
                computed
            };
            match dir_state {
                ProbeState::Busy(holders) => return ProbeState::Busy(holders),
                ProbeState::Unknown {
                    reason_code,
                    detail,
                } => unknown = Some((reason_code, detail)),
                ProbeState::Idle => {}
            }
        }
        match unknown {
            Some((reason_code, detail)) => ProbeState::Unknown {
                reason_code,
                detail,
            },
            None => ProbeState::Idle,
        }
    }

    fn sqlite_state(&self, candidate: &Path) -> ProbeState {
        system_sqlite_state(candidate)
    }

    fn invalidate_process_cache(&self) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = UnixProbeCache::default();
    }
}

/// Windows captures all running image names in one `tasklist /FO CSV /NH` call
/// per probe instance (avoiding extra `windows-sys` features / `Cargo.lock` churn).
#[cfg(windows)]
impl SafetyProbe for SystemSafetyProbe {
    fn owner_state(&self, owner: &str) -> ProbeState {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        let images = windows_image_names_for_owner(owner);
        if images.is_empty() {
            return ProbeState::Idle;
        }
        let cached = self
            .cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .get(owner)
            .cloned();
        if let Some(cached) = cached {
            return cached;
        }
        let running = {
            let guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.images.clone()
        };
        let running = match running {
            Some(cached) => cached,
            None => {
                let mut command = Command::new("tasklist");
                command
                    .args(["/FO", "CSV", "/NH"])
                    .creation_flags(CREATE_NO_WINDOW);
                let fresh = match output_with_timeout(&mut command, WINDOWS_PROCESS_PROBE_TIMEOUT) {
                    Ok(output) if output.status.success() => {
                        let mut set = BTreeSet::new();
                        for line in String::from_utf8_lossy(&output.stdout).lines() {
                            if let Some((name, _)) = line
                                .trim()
                                .strip_prefix('"')
                                .and_then(|r| r.split_once('"'))
                            {
                                set.insert(name.to_ascii_lowercase());
                            }
                        }
                        Ok(set)
                    }
                    Ok(_) => Err((
                        "process_probe_unavailable",
                        "process list returned an unexpected status".into(),
                    )),
                    Err(MeasurementCommandError::TimedOut) => {
                        Err(("process_probe_timeout", "process list timed out".into()))
                    }
                    Err(MeasurementCommandError::Failed) => Err((
                        "process_probe_unavailable",
                        "process list is unavailable".into(),
                    )),
                };
                self.cache.lock().unwrap_or_else(|e| e.into_inner()).images = Some(fresh.clone());
                fresh
            }
        };
        let state = match running {
            Ok(set) => {
                let busy: Vec<String> = images
                    .into_iter()
                    .filter(|image| set.contains(&image.to_ascii_lowercase()))
                    .map(str::to_string)
                    .collect();
                if busy.is_empty() {
                    ProbeState::Idle
                } else {
                    ProbeState::Busy(busy)
                }
            }
            Err((reason_code, detail)) => ProbeState::Unknown {
                reason_code,
                detail,
            },
        };
        self.cache
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .owners
            .insert(owner.to_string(), state.clone());
        state
    }

    fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
        ProbeState::Idle
    }

    fn invalidate_process_cache(&self) {
        let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        *guard = WindowsProbeCache::default();
    }
}

#[cfg(windows)]
const WINDOWS_PROCESS_PROBE_TIMEOUT: Duration = Duration::from_secs(8);

/// Windows image names per owner. `npm`/`yarn` run as `*.cmd` scripts under
/// the generic `node.exe`, which is never used as evidence (see
/// `process_matchers_for_owner`), so those owners have no image to check.
#[cfg(any(windows, test))]
fn windows_image_names_for_owner(owner: &str) -> Vec<&'static str> {
    match owner {
        "Cursor" => vec!["Cursor.exe"],
        "Code" => vec!["Code.exe"],
        "Code - Insiders" => vec!["Code - Insiders.exe"],
        "Windsurf" => vec!["Windsurf.exe"],
        "Slack" => vec!["slack.exe"],
        "Figma" => vec!["Figma.exe"],
        "Arc" => vec!["Arc.exe"],
        "Dia" => vec!["Dia.exe"],
        "Claude Desktop" | "Claude Code" | "Claude" => vec!["claude.exe"],
        "Codex Desktop" | "Codex CLI" | "Codex" => vec!["codex.exe"],
        "ChatGPT" => vec!["ChatGPT.exe"],
        "Lark" => vec!["Lark.exe"],
        "pnpm" => vec!["pnpm.exe"],
        "Bun" => vec!["bun.exe"],
        "uv" => vec!["uv.exe"],
        "pip" => vec!["pip.exe", "pip3.exe"],
        "Project Node build" => vec!["pnpm.exe", "bun.exe"],
        "Project Rust build" => vec!["cargo.exe", "rustc.exe"],
        _ => Vec::new(),
    }
}

/// `tasklist /FO CSV /NH` prints one quoted CSV row per match and a localized
/// "INFO: ..." line when nothing matches, so only a quoted first field that
/// equals the image name counts as a running process.
#[cfg(test)]
fn tasklist_lists_image(stdout: &str, image: &str) -> bool {
    stdout.lines().any(|line| {
        line.trim()
            .strip_prefix('"')
            .and_then(|rest| rest.split_once('"'))
            .is_some_and(|(name, _)| name.eq_ignore_ascii_case(image))
    })
}

/// Windows has no `SingletonLock` symlink (the file there carries no pid), so
/// the lock check is skipped and `tasklist` is the owner evidence.
#[cfg(windows)]
fn system_singleton_lock_state(_owner: &str, _candidate: &Path, _home: &Path) -> ProbeState {
    ProbeState::Idle
}

#[cfg(not(windows))]
fn system_singleton_lock_state(owner: &str, candidate: &Path, home: &Path) -> ProbeState {
    singleton_lock_state_for_dirs(owner, &singleton_lock_dirs(owner, candidate, home))
}

/// Chromium "user data" directories whose `SingletonLock` proves a live
/// instance of the owner. When the candidate lives inside one of them, only
/// those directories are consulted (so a Slack cache never touches the
/// sandbox container of a different Slack install).
#[cfg(not(windows))]
fn singleton_lock_dirs(owner: &str, candidate: &Path, home: &Path) -> Vec<PathBuf> {
    const MAX_PROFILE_DIRS: usize = 32;
    let support = home.join("Library/Application Support");
    let mut dirs = match owner {
        "Cursor" => vec![support.join("Cursor")],
        "Code" => vec![support.join("Code")],
        "Code - Insiders" => vec![support.join("Code - Insiders")],
        "Windsurf" => vec![support.join("Windsurf")],
        "Antigravity" => vec![support.join("Antigravity")],
        "Slack" => vec![
            support.join("Slack"),
            home.join(
                "Library/Containers/com.tinyspeck.slackmacgap/Data/Library/Application Support/Slack",
            ),
        ],
        "Figma" => vec![support.join("Figma")],
        "Dia" => vec![support.join("Dia/User Data"), support.join("Dia")],
        "Arc" => vec![support.join("Arc/User Data"), support.join("Arc")],
        "Claude Desktop" | "Claude" => vec![support.join("Claude")],
        "Codex Desktop" | "Codex" => vec![support.join("Codex")],
        "ChatGPT" => vec![support.join("ChatGPT"), support.join("com.openai.chat")],
        "Lark" => vec![support.join("LarkInternational"), support.join("Lark")],
        "Discord" => vec![support.join("discord")],
        "Notion" => vec![support.join("Notion")],
        "Obsidian" => vec![support.join("obsidian")],
        "Spotify" => vec![support.join("Spotify")],
        "Linear" => vec![support.join("Linear")],
        "Google Chrome" => vec![support.join("Google/Chrome")],
        "Google Chrome Beta" => vec![support.join("Google/Chrome Beta")],
        "Google Chrome Canary" => vec![support.join("Google/Chrome Canary")],
        "Google Chrome Dev" => vec![support.join("Google/Chrome Dev")],
        "Brave Browser" => vec![support.join("BraveSoftware/Brave-Browser")],
        "Brave Browser Beta" => vec![support.join("BraveSoftware/Brave-Browser-Beta")],
        "Brave Browser Nightly" => vec![support.join("BraveSoftware/Brave-Browser-Nightly")],
        "Microsoft Edge" => vec![support.join("Microsoft Edge")],
        "Microsoft Edge Beta" => vec![support.join("Microsoft Edge Beta")],
        "Microsoft Edge Canary" => vec![support.join("Microsoft Edge Canary")],
        "Microsoft Edge Dev" => vec![support.join("Microsoft Edge Dev")],
        "Chromium" => vec![support.join("Chromium")],
        "Vivaldi" => vec![support.join("Vivaldi")],
        "Opera" => vec![support.join("com.operasoftware.Opera")],
        _ => Vec::new(),
    };
    if owner == "Figma" {
        if let Ok(entries) = fs::read_dir(support.join("Figma/DesktopProfile")) {
            for entry in entries.flatten().take(MAX_PROFILE_DIRS) {
                if entry.file_name().to_string_lossy().starts_with('v')
                    && entry.file_type().is_ok_and(|ft| ft.is_dir())
                {
                    dirs.push(entry.path());
                }
            }
        }
    }
    let related: Vec<PathBuf> = dirs
        .iter()
        .filter(|dir| candidate.starts_with(dir))
        .cloned()
        .collect();
    if related.is_empty() {
        dirs
    } else {
        related
    }
}

#[cfg(not(windows))]
enum SingletonLock {
    Absent,
    Target { host: String, pid: u32 },
    Unreadable(String),
}

/// Chromium writes `SingletonLock` as a symlink whose target is
/// `<hostname>-<pid>`. The pid is the last `-`-separated field because host
/// names may themselves contain dashes.
#[cfg(not(windows))]
fn parse_singleton_lock_host_and_pid(target: &str) -> Option<(String, u32)> {
    let (host, pid) = target.rsplit_once('-')?;
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    let pid = pid.parse::<u32>().ok().filter(|pid| *pid > 0)?;
    Some((host.to_string(), pid))
}

#[cfg(all(test, not(windows)))]
fn parse_singleton_lock_target(target: &str) -> Option<u32> {
    parse_singleton_lock_host_and_pid(target).map(|(_, pid)| pid)
}

#[cfg(not(windows))]
fn read_singleton_lock(dir: &Path) -> SingletonLock {
    let lock = dir.join("SingletonLock");
    match fs::symlink_metadata(&lock) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => SingletonLock::Absent,
        Err(error) => {
            SingletonLock::Unreadable(format!("{} could not be read: {error}", lock.display()))
        }
        Ok(_) => match fs::read_link(&lock) {
            Ok(target) => match parse_singleton_lock_host_and_pid(&target.to_string_lossy()) {
                Some((host, pid)) => SingletonLock::Target { host, pid },
                None => SingletonLock::Unreadable(format!(
                    "{} does not name an owner process",
                    lock.display()
                )),
            },
            Err(error) => SingletonLock::Unreadable(format!(
                "{} is not a readable lock: {error}",
                lock.display()
            )),
        },
    }
}

#[cfg(unix)]
fn process_info_by_pid(pid: u32) -> Result<Option<ProcessEntry>, (&'static str, String)> {
    #[cfg(target_os = "macos")]
    let ps_bin = "/bin/ps";
    #[cfg(not(target_os = "macos"))]
    let ps_bin = "ps";
    let mut command = Command::new(ps_bin);
    command
        .arg("-p")
        .arg(pid.to_string())
        .args(["-o", "uid=,pid=,comm="]);
    match output_with_timeout(&mut command, EXTERNAL_PROBE_TIMEOUT) {
        Ok(output) if output.status.success() => {
            Ok(parse_ps_output(&String::from_utf8_lossy(&output.stdout))
                .into_iter()
                .find(|entry| entry.pid == pid))
        }
        Ok(output) if output.status.code() == Some(1) => Ok(None),
        Ok(_) => Err((
            "process_probe_unavailable",
            format!("process check for pid {pid} returned an unexpected status"),
        )),
        Err(MeasurementCommandError::TimedOut) => Err((
            "process_probe_timeout",
            format!("process check for pid {pid} timed out"),
        )),
        Err(MeasurementCommandError::Failed) => Err((
            "process_probe_unavailable",
            format!("process check for pid {pid} is unavailable"),
        )),
    }
}

/// Validates a `SingletonLock` against hostname, current UID, and owner process
/// identity so stale locks from another Mac or recycled PIDs do not block forever.
#[cfg(unix)]
fn evaluate_singleton_lock_target(
    owner: &str,
    lock_host: &str,
    pid: u32,
    local_host: Option<&str>,
    euid: u32,
    lookup_pid: &mut dyn FnMut(u32) -> Result<Option<ProcessEntry>, (&'static str, String)>,
) -> ProbeState {
    if let Some(local) = local_host {
        if !hosts_match(lock_host, local) {
            return ProbeState::Idle;
        }
    }
    match lookup_pid(pid) {
        Ok(Some(entry)) => {
            if entry.uid != euid {
                return ProbeState::Idle;
            }
            let has_matchers = !process_matchers_for_owner(owner).is_empty();
            let matches_owner = if has_matchers {
                process_matches_owner(&entry, owner)
            } else {
                entry
                    .comm_path
                    .to_ascii_lowercase()
                    .contains(&owner.to_ascii_lowercase())
            };
            if matches_owner {
                ProbeState::Busy(vec![format!("{owner} profile lock held by pid {pid}")])
            } else {
                ProbeState::Idle
            }
        }
        Ok(None) => ProbeState::Idle,
        Err((reason_code, detail)) => ProbeState::Unknown {
            reason_code,
            detail,
        },
    }
}

#[cfg(unix)]
fn singleton_lock_state_for_dir(
    owner: &str,
    dir: &Path,
    lookup_pid: &mut dyn FnMut(u32) -> Result<Option<ProcessEntry>, (&'static str, String)>,
) -> ProbeState {
    match read_singleton_lock(dir) {
        SingletonLock::Absent => ProbeState::Idle,
        SingletonLock::Unreadable(detail) => ProbeState::Unknown {
            reason_code: "lock_unreadable",
            detail,
        },
        SingletonLock::Target { host, pid } => {
            let local = local_hostname();
            evaluate_singleton_lock_target(
                owner,
                &host,
                pid,
                local.as_deref(),
                current_euid(),
                lookup_pid,
            )
        }
    }
}

/// Live owner pid on this host → busy; no lock, another host, dead pid, or
/// recycled unrelated pid → idle; an unreadable or unparsable lock → unknown.
#[cfg(unix)]
fn singleton_lock_state_for_dirs(owner: &str, dirs: &[PathBuf]) -> ProbeState {
    let mut unknown: Option<(&'static str, String)> = None;
    let mut lookup = |pid: u32| process_info_by_pid(pid);
    for dir in dirs {
        match singleton_lock_state_for_dir(owner, dir, &mut lookup) {
            ProbeState::Busy(holders) => return ProbeState::Busy(holders),
            ProbeState::Unknown {
                reason_code,
                detail,
            } => unknown = Some((reason_code, detail)),
            ProbeState::Idle => {}
        }
    }
    match unknown {
        Some((reason_code, detail)) => ProbeState::Unknown {
            reason_code,
            detail,
        },
        None => ProbeState::Idle,
    }
}

/// Read-only OS indexers/backup daemons ignored when checking SQLite caches
/// after the owning application itself has already been verified idle.
#[cfg(not(windows))]
const IGNORED_SQLITE_INDEXERS: &[&str] = &[
    "mds",
    "mds_stores",
    "mdworker",
    "mdworker_shared",
    "backupd",
    "backupd-helper",
    "fseventsd",
    "revisiond",
    "fileproviderd",
];

#[cfg(not(windows))]
struct LsofHolders {
    holders: Vec<String>,
    saw_any_entry: bool,
}

#[cfg(not(windows))]
fn lsof_sqlite_args(uid_arg: &str) -> [&str; 10] {
    [
        "-n", "-P", "-a", "+c", "0", "-u", uid_arg, "-w", "-Fpc", "--",
    ]
}

/// Chunked `lsof` calls for every SQLite family near the candidate root.
#[cfg(not(windows))]
fn system_sqlite_state(candidate: &Path) -> ProbeState {
    const LSOF_CHUNK_SIZE: usize = 256;
    let files: Vec<PathBuf> = sqlite_families(candidate).into_iter().flatten().collect();
    if files.is_empty() {
        return ProbeState::Idle;
    }
    #[cfg(target_os = "macos")]
    let lsof_bin = "/usr/sbin/lsof";
    #[cfg(not(target_os = "macos"))]
    let lsof_bin = "lsof";
    let uid_arg = current_euid().to_string();
    let mut all_holders = BTreeSet::new();
    let mut saw_unparsed_busy = false;
    for chunk in files.chunks(LSOF_CHUNK_SIZE) {
        let mut command = Command::new(lsof_bin);
        // `-n -P` skips slow DNS/service resolution; `-a` ANDs `-u <euid>` with
        // the file list instead of ORing; `+c 0` prevents 9-char command-name
        // truncation so `IGNORED_SQLITE_INDEXERS` matches; `-w` suppresses
        // unrelated mount warnings.
        command.args(lsof_sqlite_args(&uid_arg)).args(chunk);
        match output_with_timeout(&mut command, SQLITE_PROBE_TIMEOUT) {
            Ok(output) => {
                let parsed = parse_lsof_holders(&String::from_utf8_lossy(&output.stdout));
                all_holders.extend(parsed.holders);
                if output.status.success() && !parsed.saw_any_entry {
                    saw_unparsed_busy = true;
                } else if !output.status.success()
                    && output.status.code() != Some(1)
                    && all_holders.is_empty()
                {
                    return ProbeState::Unknown {
                        reason_code: "sqlite_probe_unavailable",
                        detail: format!(
                            "open-file check for SQLite data in {} was incomplete",
                            candidate.display()
                        ),
                    };
                }
            }
            Err(MeasurementCommandError::TimedOut) => {
                return ProbeState::Unknown {
                    reason_code: "sqlite_probe_timeout",
                    detail: format!(
                        "open-file check for SQLite data in {} timed out",
                        candidate.display()
                    ),
                };
            }
            Err(MeasurementCommandError::Failed) => {
                return ProbeState::Unknown {
                    reason_code: "sqlite_probe_unavailable",
                    detail: format!(
                        "open-file check for SQLite data in {} is unavailable",
                        candidate.display()
                    ),
                };
            }
        }
    }
    if !all_holders.is_empty() {
        ProbeState::Busy(all_holders.into_iter().collect())
    } else if saw_unparsed_busy {
        ProbeState::Busy(vec![format!("SQLite database in {}", candidate.display())])
    } else {
        ProbeState::Idle
    }
}

/// Process names (`c` lines) from `lsof -F`, falling back to pids (`p` lines),
/// filtering out read-only OS indexers (Spotlight, Time Machine).
#[cfg(not(windows))]
fn parse_lsof_holders(stdout: &str) -> LsofHolders {
    let mut holders = BTreeSet::new();
    let mut saw_any_entry = false;
    let mut current_pid: Option<&str> = None;
    let mut current_cmd: Option<&str> = None;
    let flush = |pid: Option<&str>, cmd: Option<&str>, out: &mut BTreeSet<String>| {
        if let Some(name) = cmd {
            if !IGNORED_SQLITE_INDEXERS.contains(&name) {
                out.insert(name.to_string());
            }
        } else if let Some(pid) = pid {
            out.insert(format!("pid {pid}"));
        }
    };
    for line in stdout.lines() {
        if let Some(pid) = line.strip_prefix('p') {
            flush(current_pid.take(), current_cmd.take(), &mut holders);
            saw_any_entry = true;
            current_pid = Some(pid);
        } else if let Some(name) = line.strip_prefix('c') {
            saw_any_entry = true;
            current_cmd = Some(name);
        }
    }
    flush(current_pid, current_cmd, &mut holders);
    LsofHolders {
        holders: holders.into_iter().collect(),
        saw_any_entry,
    }
}

/// Returns complete SQLite families at depth ≤ 2 below the candidate (BFS so a
/// single large sibling directory at depth 1 does not hide top-level databases).
#[cfg_attr(windows, allow(dead_code))]
fn sqlite_families(candidate: &Path) -> Vec<Vec<PathBuf>> {
    const MAX_SQLITE_DEPTH: usize = 2;
    const MAX_SQLITE_DISCOVERY_ENTRIES: usize = 2_048;
    let mut pending = VecDeque::from([(candidate.to_path_buf(), 0usize)]);
    let mut bases = BTreeSet::new();
    let mut visited = 0usize;
    while let Some((current, depth)) = pending.pop_front() {
        visited += 1;
        if visited > MAX_SQLITE_DISCOVERY_ENTRIES {
            break;
        }
        let Ok(meta) = fs::symlink_metadata(&current) else {
            continue;
        };
        if meta.file_type().is_symlink() {
            continue;
        }
        if meta.is_dir() {
            if depth >= MAX_SQLITE_DEPTH {
                continue;
            }
            let Ok(entries) = fs::read_dir(&current) else {
                continue;
            };
            let room = MAX_SQLITE_DISCOVERY_ENTRIES.saturating_sub(visited + pending.len());
            for entry in entries.flatten().take(room) {
                pending.push_back((entry.path(), depth + 1));
            }
            continue;
        }
        let Some(name) = current.file_name().and_then(|name| name.to_str()) else {
            continue;
        };
        let lower = name.to_ascii_lowercase();
        if lower.ends_with(".db") || lower.ends_with(".sqlite") || lower.ends_with(".sqlite3") {
            bases.insert(current);
        }
    }
    bases
        .into_iter()
        .map(|base| {
            let mut family = vec![base.clone()];
            for suffix in ["-wal", "-shm"] {
                let mut raw = base.as_os_str().to_os_string();
                raw.push(suffix);
                let companion = PathBuf::from(raw);
                if fs::symlink_metadata(&companion).is_ok_and(|m| m.file_type().is_file()) {
                    family.push(companion);
                }
            }
            family
        })
        .collect()
}

fn default_true() -> bool {
    true
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct Admission {
    id: String,
    path: String,
    owner: String,
    state: String,
    reason_code: String,
    detail: String,
    #[serde(default)]
    size: u64,
    #[serde(default = "default_true")]
    size_known: bool,
}

impl Admission {
    fn allowed(candidate: &CandidateInternal) -> Self {
        Self {
            id: candidate.id.clone(),
            path: candidate.canonical_path.to_string_lossy().to_string(),
            owner: candidate.owner.clone(),
            state: "allowed".into(),
            reason_code: "allowed".into(),
            detail: "Ready to clean after current safety checks.".into(),
            size: candidate.size,
            size_known: candidate.size_known,
        }
    }
    fn blocked(
        candidate: &CandidateInternal,
        state: &str,
        reason_code: impl Into<String>,
        detail: impl Into<String>,
    ) -> Self {
        Self {
            id: candidate.id.clone(),
            path: candidate.canonical_path.to_string_lossy().to_string(),
            owner: candidate.owner.clone(),
            state: state.into(),
            reason_code: reason_code.into(),
            detail: detail.into(),
            size: candidate.size,
            size_known: candidate.size_known,
        }
    }
}

fn is_excluded(candidate: &CandidateInternal, exclusions: &ExclusionsDocument) -> bool {
    exclusions.entries.iter().any(|exclusion| {
        exclusion.rule_id == candidate.rule_id
            && exclusion.owner == candidate.owner
            && (candidate
                .canonical_path
                .starts_with(Path::new(&exclusion.path))
                || Path::new(&exclusion.path).starts_with(&candidate.canonical_path))
    })
}

fn candidate_admission(
    candidate: &CandidateInternal,
    home: &Path,
    exclusions: &ExclusionsDocument,
    probe: &dyn SafetyProbe,
) -> Admission {
    if let Err(error) = validate_candidate_classified(candidate, home) {
        return Admission::blocked(candidate, "protected", error.code, error.detail);
    }
    if is_excluded(candidate, exclusions) {
        return Admission::blocked(
            candidate,
            "protected",
            "excluded",
            "Protected by your cleanup exclusion.",
        );
    }
    if candidate.action == ActionMethod::Manual || candidate.tier == Tier::Red {
        return Admission::blocked(
            candidate,
            "protected",
            "manual_only",
            "This path needs manual review and is not deleted by Deslop.",
        );
    }
    if candidate.required_probe == ProbeRequirement::None {
        return Admission::allowed(candidate);
    }
    match probe.owner_state(&candidate.owner) {
        ProbeState::Idle => {}
        ProbeState::Busy(processes) => {
            return Admission::blocked(
                candidate,
                "busy",
                "owner_running",
                format!("{} is running ({})", candidate.owner, processes.join(", ")),
            )
        }
        ProbeState::Unknown {
            reason_code,
            detail,
        } => return Admission::blocked(candidate, "unknown", reason_code, detail),
    }
    if candidate.required_probe == ProbeRequirement::OwnerAndSqlite {
        match probe.singleton_lock_state(&candidate.owner, &candidate.canonical_path, home) {
            ProbeState::Idle => {}
            ProbeState::Busy(holders) => {
                return Admission::blocked(
                    candidate,
                    "busy",
                    "singleton_lock_live",
                    format!("{} is running ({})", candidate.owner, holders.join(", ")),
                )
            }
            ProbeState::Unknown {
                reason_code,
                detail,
            } => return Admission::blocked(candidate, "unknown", reason_code, detail),
        }
        match probe.sqlite_state(&candidate.canonical_path) {
            ProbeState::Idle => {}
            ProbeState::Busy(processes) => {
                return Admission::blocked(candidate, "busy", "sqlite_in_use", processes.join(", "))
            }
            ProbeState::Unknown {
                reason_code,
                detail,
            } => return Admission::blocked(candidate, "unknown", reason_code, detail),
        }
    }
    Admission::allowed(candidate)
}

#[derive(Serialize)]
struct Preflight {
    id: String,
    snapshot_id: String,
    entries: Vec<Entry>,
    total: u64,
    requested_count: usize,
    requested_total: u64,
    blocked_total: u64,
    yellow_count: usize,
    warnings: Vec<String>,
    running_apps: Vec<String>,
    blocked_entries: Vec<Admission>,
    requires_yellow_confirmation: bool,
}

fn default_measurement() -> String {
    "unknown".into()
}

/// `status`: deleted | completed | partial | recreated | skipped | error | unknown.
/// `measurement`: allocated (du before the effect) | scanEstimate (the scan's
/// size, used when du timed out) | unknown.
#[derive(Clone, Deserialize, Serialize)]
struct CandidateOutcome {
    id: String,
    path: String,
    status: String,
    detail: String,
    freed: u64,
    /// Bytes still present after a failed or partial removal; 0 otherwise.
    #[serde(default)]
    remaining: u64,
    #[serde(default = "default_measurement")]
    measurement: String,
    /// Admission reason (same vocabulary as `Admission.reason_code`);
    /// `allowed` for every outcome whose effect was attempted.
    #[serde(default = "default_outcome_reason")]
    reason_code: String,
    #[serde(default)]
    owner: String,
}

fn default_outcome_reason() -> String {
    "allowed".into()
}

impl CandidateOutcome {
    fn without_effect(id: &str, path: &Path, status: &str, detail: String) -> Self {
        Self {
            id: id.into(),
            path: path.to_string_lossy().to_string(),
            status: status.into(),
            detail,
            freed: 0,
            remaining: 0,
            measurement: default_measurement(),
            reason_code: default_outcome_reason(),
            owner: String::new(),
        }
    }

    fn for_candidate(mut self, candidate: &CandidateInternal) -> Self {
        self.owner = candidate.owner.clone();
        self
    }

    fn skipped(candidate: &CandidateInternal, admission: Admission) -> Self {
        let remaining = if admission.reason_code == "not_found" {
            0
        } else {
            candidate.size
        };
        let measurement = if candidate.size_known {
            "scanEstimate"
        } else {
            "unknown"
        };
        Self {
            remaining,
            measurement: measurement.into(),
            reason_code: admission.reason_code,
            ..Self::without_effect(
                &candidate.id,
                &candidate.canonical_path,
                "skipped",
                admission.detail,
            )
            .for_candidate(candidate)
        }
    }
}

#[derive(Serialize)]
struct CleanResult {
    run_id: Option<String>,
    record_error: Option<String>,
    /// Sum of what Deslop removed by its own accounting (deleted, partial and
    /// recreated outcomes).
    freed: u64,
    freed_size_unknown: bool,
    /// Free space of the home volume before the first and after the last
    /// effect. `None` when the volume could not be measured. The delta can
    /// differ from `freed`: APFS snapshots and files held open by running
    /// applications keep blocks allocated after an unlink.
    free_space_before: Option<u64>,
    free_space_after: Option<u64>,
    free_space_delta: Option<i64>,
    outcomes: Vec<CandidateOutcome>,
    deleted: Vec<String>,
    completed: Vec<String>,
    skipped: Vec<String>,
    errors: Vec<String>,
    reinstall: Vec<(String, String)>,
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(rename_all = "camelCase")]
struct RunAction {
    candidate_id: String,
    path: String,
    method: String,
    status: String,
    detail: String,
    updated_at: u64,
}

fn default_run_status() -> String {
    "completed".into()
}

#[derive(Clone, Deserialize, Serialize)]
struct RunRecord {
    id: String,
    schema_version: u8,
    policy_fingerprint: String,
    #[serde(default)]
    started_at: u64,
    completed_at: u64,
    #[serde(default = "default_run_status")]
    status: String,
    freed: u64,
    #[serde(default)]
    freed_size_unknown: bool,
    deleted: usize,
    #[serde(default)]
    completed: usize,
    skipped: usize,
    errors: usize,
    #[serde(default)]
    actions: Vec<RunAction>,
    outcomes: Vec<CandidateOutcome>,
    #[serde(default)]
    free_space_before: Option<u64>,
    #[serde(default)]
    free_space_after: Option<u64>,
    #[serde(default)]
    free_space_delta: Option<i64>,
}

fn app_data_dir(home: &Path) -> PathBuf {
    #[cfg(windows)]
    {
        #[cfg(test)]
        return home.join("AppData/Roaming/Deslop");
        #[cfg(not(test))]
        // APPDATA is the roaming per-user data location. A missing value is
        // confined to the validated profile; it never falls back to cwd or /.
        return std::env::var_os("APPDATA")
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData/Roaming"))
            .join("Deslop");
    }
    #[cfg(not(windows))]
    home.join("Library/Application Support/Deslop")
}

fn runs_dir(home: &Path) -> PathBuf {
    app_data_dir(home).join("runs")
}

fn exclusions_path(home: &Path) -> PathBuf {
    app_data_dir(home).join("cleanup-exclusions.json")
}

static TEMP_FILE_NONCE: AtomicU64 = AtomicU64::new(1);

struct StorageWriteError {
    message: String,
    is_no_space: bool,
}

fn is_storage_full(error: &io::Error) -> bool {
    if error.kind() == io::ErrorKind::StorageFull {
        return true;
    }
    #[cfg(unix)]
    if error.raw_os_error() == Some(28) {
        return true;
    }
    #[cfg(windows)]
    if matches!(error.raw_os_error(), Some(39 | 112)) {
        return true;
    }
    false
}

fn load_exclusions(home: &Path) -> Result<ExclusionsDocument, String> {
    let path = exclusions_path(home);
    let bytes = match fs::read(&path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(ExclusionsDocument::default());
        }
        Err(error) => {
            return Err(format!(
                "cleanup exclusions file could not be read ({error}); fix or remove {} before cleaning",
                path.display()
            ));
        }
    };
    let document = serde_json::from_slice::<ExclusionsDocument>(&bytes).map_err(|error| {
        format!(
            "cleanup exclusions file is corrupt ({error}); fix or remove {} before cleaning",
            path.display()
        )
    })?;
    if document.schema_version != EXCLUSIONS_SCHEMA_VERSION {
        return Err(format!(
            "cleanup exclusions file has unsupported schema version {}; fix or remove {} before cleaning",
            document.schema_version,
            path.display()
        ));
    }
    // Stored paths never grant deletion authority: an exclusion only matches a
    // snapshot candidate that has independently passed canonical validation.
    Ok(document)
}

fn write_json_atomically_checked(
    path: &Path,
    value: &impl Serialize,
) -> Result<(), StorageWriteError> {
    let parent = path.parent().ok_or_else(|| StorageWriteError {
        message: "local storage path has no parent".into(),
        is_no_space: false,
    })?;
    fs::create_dir_all(parent).map_err(|error| StorageWriteError {
        message: format!("cannot create local storage: {error}"),
        is_no_space: is_storage_full(&error),
    })?;
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos();
    let seq = TEMP_FILE_NONCE.fetch_add(1, Ordering::Relaxed);
    let temporary = parent.join(format!(
        ".{}.{}.{nonce}.{seq}.tmp",
        path.file_name()
            .and_then(|name| name.to_str())
            .unwrap_or("record"),
        std::process::id(),
        nonce = nanos,
    ));
    let bytes = serde_json::to_vec_pretty(value).map_err(|error| StorageWriteError {
        message: format!("cannot encode local storage: {error}"),
        is_no_space: false,
    })?;
    let write_result = (|| -> Result<(), StorageWriteError> {
        // Close the temporary file handle before renaming/removing it so
        // Windows and antivirus scanners never see a sharing violation.
        {
            let mut file = fs::OpenOptions::new()
                .create_new(true)
                .write(true)
                .open(&temporary)
                .map_err(|error| StorageWriteError {
                    message: format!("cannot create local storage transaction: {error}"),
                    is_no_space: is_storage_full(&error),
                })?;
            file.write_all(&bytes).map_err(|error| StorageWriteError {
                message: format!("cannot write local storage transaction: {error}"),
                is_no_space: is_storage_full(&error),
            })?;
            file.sync_all().map_err(|error| StorageWriteError {
                message: format!("cannot sync local storage transaction: {error}"),
                is_no_space: is_storage_full(&error),
            })?;
        }
        fs::rename(&temporary, path).map_err(|error| StorageWriteError {
            message: format!("cannot replace local storage atomically: {error}"),
            is_no_space: is_storage_full(&error),
        })?;
        // Directory sync makes the completed rename durable on filesystems
        // that support it; Windows cannot open a directory handle this way
        // (ERROR_ACCESS_DENIED), and NTFS journals the rename itself.
        #[cfg(not(windows))]
        fs::File::open(parent)
            .and_then(|directory| directory.sync_all())
            .map_err(|error| StorageWriteError {
                message: format!("cannot sync local storage directory: {error}"),
                is_no_space: is_storage_full(&error),
            })?;
        Ok(())
    })();
    if write_result.is_err() {
        let _ = fs::remove_file(&temporary);
    }
    write_result
}

fn write_json_atomically(path: &Path, value: &impl Serialize) -> Result<(), String> {
    write_json_atomically_checked(path, value).map_err(|error| error.message)
}

fn persist_exclusions(home: &Path, exclusions: &ExclusionsDocument) -> Result<(), String> {
    write_json_atomically(&exclusions_path(home), exclusions)
}

#[tauri::command]
async fn cleanup_exclusions(
    state: tauri::State<'_, AppState>,
) -> Result<Vec<CleanupExclusion>, String> {
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let engine = engine.lock().map_err(|_| "engine state unavailable")?;
        if let Some(error) = &engine.exclusions_error {
            return Err(error.clone());
        }
        Ok(engine.exclusions.entries.clone())
    })
    .await
    .map_err(|error| format!("exclusions task failed: {error}"))?
}

#[tauri::command]
async fn add_cleanup_exclusion(
    state: tauri::State<'_, AppState>,
    snapshot_id: String,
    candidate_id: String,
) -> Result<Vec<CleanupExclusion>, String> {
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (home, env, candidate) = {
            let guard = engine.lock().map_err(|_| "engine state unavailable")?;
            if let Some(error) = &guard.exclusions_error {
                return Err(error.clone());
            }
            let candidate = guard
                .snapshots
                .get(&snapshot_id)
                .and_then(|snapshot| snapshot.candidates.get(&candidate_id))
                .cloned()
                .ok_or("candidate is unavailable; rescan before adding an exclusion")?;
            (guard.home.clone(), guard.env.clone(), candidate)
        };
        // Run filesystem/tool validation outside `engine.lock()` so concurrent
        // UI calls are never blocked behind disk or subprocess checks.
        validate_candidate(&candidate, &home)?;
        let exact_owned_scope =
            rules::exact_rule_for_path_with_env(&candidate.canonical_path, &home, &env)
                == Some(candidate.rule_id.as_str());
        let selected_project_scope = candidate.project_root.is_some()
            && validate_project_artifact(&candidate, &home).is_ok();
        let native_tool_scope =
            candidate.native_tool.is_some() && validate_native_tool(&candidate, &home).is_ok();
        if !exact_owned_scope && !selected_project_scope && !native_tool_scope {
            return Err("an exclusion may only protect an exact owned cache candidate".into());
        }
        let mut guard = engine.lock().map_err(|_| "engine state unavailable")?;
        if let Some(error) = &guard.exclusions_error {
            return Err(error.clone());
        }
        if guard.exclusions.entries.iter().any(|entry| {
            entry.rule_id == candidate.rule_id
                && entry.owner == candidate.owner
                && entry.path == candidate.canonical_path.to_string_lossy()
        }) {
            return Ok(guard.exclusions.entries.clone());
        }
        let mut next = guard.exclusions.clone();
        next.revision = next.revision.saturating_add(1);
        let id = format!(
            "exclusion-{}-{}-{}",
            current_unix_seconds(),
            std::process::id(),
            guard.next_id("exclude")
        );
        next.entries.push(CleanupExclusion {
            id,
            rule_id: candidate.rule_id,
            owner: candidate.owner,
            path: candidate.canonical_path.to_string_lossy().to_string(),
            created_at: current_unix_seconds(),
        });
        persist_exclusions(&guard.home, &next)?;
        guard.exclusions = next;
        Ok(guard.exclusions.entries.clone())
    })
    .await
    .map_err(|error| format!("exclusions task failed: {error}"))?
}

#[tauri::command]
async fn remove_cleanup_exclusion(
    state: tauri::State<'_, AppState>,
    exclusion_id: String,
) -> Result<Vec<CleanupExclusion>, String> {
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let mut guard = engine.lock().map_err(|_| "engine state unavailable")?;
        if let Some(error) = &guard.exclusions_error {
            return Err(error.clone());
        }
        let mut next = guard.exclusions.clone();
        let before = next.entries.len();
        next.entries.retain(|entry| entry.id != exclusion_id);
        if next.entries.len() == before {
            return Err("cleanup exclusion not found".into());
        }
        next.revision = next.revision.saturating_add(1);
        persist_exclusions(&guard.home, &next)?;
        guard.exclusions = next;
        Ok(guard.exclusions.entries.clone())
    })
    .await
    .map_err(|error| format!("exclusions task failed: {error}"))?
}

fn run_path(home: &Path, id: &str) -> PathBuf {
    runs_dir(home).join(format!("{id}.json"))
}

fn persist_run_record(home: &Path, record: &RunRecord) -> Result<(), String> {
    write_json_atomically(&run_path(home, &record.id), record)
}

fn persist_run_record_checked(home: &Path, record: &RunRecord) -> Result<(), StorageWriteError> {
    write_json_atomically_checked(&run_path(home, &record.id), record)
}

struct RunJournal {
    record: RunRecord,
    /// When the volume is completely full (`ENOSPC`), Deslop switches to
    /// in-memory journaling instead of refusing to clean the disk, then
    /// retries saving the full record once `finish` runs after deletions.
    degraded: bool,
}

impl RunJournal {
    fn new_record(run_nonce: u64) -> RunRecord {
        let started_at = current_unix_seconds();
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let id = format!(
            "run-{started_at}-{nanos}-{}-{run_nonce}",
            std::process::id()
        );
        RunRecord {
            id,
            schema_version: RUN_SCHEMA_VERSION,
            policy_fingerprint: POLICY_FINGERPRINT.into(),
            started_at,
            completed_at: 0,
            status: "running".into(),
            freed: 0,
            freed_size_unknown: false,
            deleted: 0,
            completed: 0,
            skipped: 0,
            errors: 0,
            actions: Vec::new(),
            outcomes: Vec::new(),
            free_space_before: None,
            free_space_after: None,
            free_space_delta: None,
        }
    }

    #[cfg(test)]
    fn begin(home: &Path, run_nonce: u64) -> Result<Self, String> {
        let journal = Self {
            record: Self::new_record(run_nonce),
            degraded: false,
        };
        persist_run_record(home, &journal.record)?;
        Ok(journal)
    }

    fn begin_for_clean(home: &Path, run_nonce: u64) -> Result<(Self, Option<String>), String> {
        let mut journal = Self {
            record: Self::new_record(run_nonce),
            degraded: false,
        };
        match persist_run_record_checked(home, &journal.record) {
            Ok(()) => Ok((journal, None)),
            Err(error) if error.is_no_space => {
                journal.degraded = true;
                Ok((journal, Some(error.message)))
            }
            Err(error) => Err(error.message),
        }
    }

    fn push_intent(&mut self, candidate: &CandidateInternal) {
        self.record.actions.push(RunAction {
            candidate_id: candidate.id.clone(),
            path: candidate.canonical_path.to_string_lossy().to_string(),
            method: match candidate.action {
                ActionMethod::Delete => "delete",
                ActionMethod::NativeTool => "nativeTool",
                ActionMethod::Manual => "manual",
            }
            .into(),
            status: "intended".into(),
            detail:
                "Effect has not started; recovery outcome is unknown if this run is interrupted."
                    .into(),
            updated_at: current_unix_seconds(),
        });
    }

    #[cfg(test)]
    fn intent(&mut self, home: &Path, candidate: &CandidateInternal) -> Result<(), String> {
        self.push_intent(candidate);
        persist_run_record(home, &self.record)
    }

    fn intent_checked(
        &mut self,
        home: &Path,
        candidate: &CandidateInternal,
        record_error: &mut Option<String>,
    ) -> Result<(), String> {
        self.push_intent(candidate);
        if self.degraded {
            return Ok(());
        }
        match persist_run_record_checked(home, &self.record) {
            Ok(()) => Ok(()),
            Err(error) if error.is_no_space => {
                self.degraded = true;
                if record_error.is_none() {
                    *record_error = Some(error.message);
                }
                Ok(())
            }
            Err(error) => Err(error.message),
        }
    }

    fn push_outcome(&mut self, outcome: CandidateOutcome) {
        if let Some(action) = self
            .record
            .actions
            .iter_mut()
            .rev()
            .find(|action| action.candidate_id == outcome.id && action.status == "intended")
        {
            action.status = match outcome.status.as_str() {
                "deleted" | "completed" | "recreated" => "completed",
                "partial" => "partial",
                "skipped" => "skipped",
                "error" => "error",
                _ => "unknown",
            }
            .into();
            action.detail = outcome.detail.clone();
            action.updated_at = current_unix_seconds();
        }
        self.record.outcomes.push(outcome);
    }

    #[cfg(test)]
    fn record_outcome(&mut self, home: &Path, outcome: CandidateOutcome) -> Result<(), String> {
        self.push_outcome(outcome);
        persist_run_record(home, &self.record)
    }

    fn record_outcome_checked(
        &mut self,
        home: &Path,
        outcome: CandidateOutcome,
        record_error: &mut Option<String>,
    ) -> Result<(), String> {
        self.push_outcome(outcome);
        if self.degraded {
            return Ok(());
        }
        match persist_run_record_checked(home, &self.record) {
            Ok(()) => Ok(()),
            Err(error) if error.is_no_space => {
                self.degraded = true;
                if record_error.is_none() {
                    *record_error = Some(error.message);
                }
                Ok(())
            }
            Err(error) => Err(error.message),
        }
    }

    fn finish(&mut self, home: &Path, result: &CleanResult) -> Result<(), String> {
        self.record.completed_at = current_unix_seconds();
        self.record.status = "completed".into();
        self.record.freed = result.freed;
        self.record.freed_size_unknown = result.freed_size_unknown;
        self.record.free_space_before = result.free_space_before;
        self.record.free_space_after = result.free_space_after;
        self.record.free_space_delta = result.free_space_delta;
        self.record.deleted = result.deleted.len();
        self.record.completed = result.completed.len();
        self.record.skipped = result.skipped.len();
        self.record.errors = result.errors.len();
        persist_run_record(home, &self.record)
    }
}

fn load_run_history_with_active(home: &Path, active_run_id: Option<&str>) -> Vec<RunRecord> {
    let mut records: Vec<RunRecord> = fs::read_dir(runs_dir(home))
        .ok()
        .into_iter()
        .flatten()
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name();
            let name_str = name.to_str()?;
            if name_str.starts_with('.') || !name_str.ends_with(".json") {
                return None;
            }
            let ft = entry.file_type().ok()?;
            if !ft.is_file() {
                return None;
            }
            fs::read(entry.path()).ok()
        })
        .filter_map(|bytes| serde_json::from_slice::<RunRecord>(&bytes).ok())
        .filter(|record| record.schema_version >= 1 && record.schema_version <= RUN_SCHEMA_VERSION)
        .map(|mut record| {
            if record.status == "running" && active_run_id != Some(record.id.as_str()) {
                record.status = "interrupted".into();
                for action in &mut record.actions {
                    if action.status == "intended" {
                        action.status = "unknown".into();
                        action.detail = "The app stopped before this action could be recorded as completed; its outcome is unknown.".into();
                    }
                }
            }
            record
        })
        .collect();
    records.sort_by(|a, b| {
        b.completed_at
            .max(b.started_at)
            .cmp(&a.completed_at.max(a.started_at))
            .then_with(|| b.id.cmp(&a.id))
    });
    records.truncate(20);
    records
}

#[cfg(test)]
fn load_run_history(home: &Path) -> Vec<RunRecord> {
    load_run_history_with_active(home, None)
}

#[derive(Serialize)]
struct DiskInfo {
    total: u64,
    free: u64,
}

struct VolumeStats {
    id: String,
    total: u64,
    free: u64,
}

/// Free bytes of the volume holding `path`, or `None` when it could not be
/// measured (never a fabricated 0).
fn free_space(path: &Path) -> Option<u64> {
    let volume = volume_stats(path);
    (volume.id != "unknown").then_some(volume.free)
}

fn free_space_delta(before: Option<u64>, after: Option<u64>) -> Option<i64> {
    let before = i64::try_from(before?).ok()?;
    let after = i64::try_from(after?).ok()?;
    after.checked_sub(before)
}

#[cfg(windows)]
fn volume_stats(path: &Path) -> VolumeStats {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::GetDiskFreeSpaceExW;

    let wide: Vec<u16> = path.as_os_str().encode_wide().chain(Some(0)).collect();
    let mut available = 0u64;
    let mut total = 0u64;
    let mut free = 0u64;
    let ok = unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) };
    if ok != 0 {
        return VolumeStats {
            id: path.to_string_lossy().into(),
            total,
            free: available,
        };
    }
    VolumeStats {
        id: "unknown".into(),
        total: 0,
        free: 0,
    }
}

#[cfg(not(windows))]
fn volume_stats(path: &Path) -> VolumeStats {
    let mut command = Command::new("df");
    command.arg("-k").arg(path);
    if let Ok(out) = output_with_timeout(&mut command, EXTERNAL_MEASUREMENT_TIMEOUT) {
        if let Ok(text) = String::from_utf8(out.stdout) {
            if let Some(line) = text.lines().nth(1) {
                let fields: Vec<&str> = line.split_whitespace().collect();
                if fields.len() >= 4 {
                    return VolumeStats {
                        id: fields[0].into(),
                        total: fields[1].parse::<u64>().unwrap_or(0) * 1024,
                        free: fields[3].parse::<u64>().unwrap_or(0) * 1024,
                    };
                }
            }
        }
    }
    VolumeStats {
        id: "unknown".into(),
        total: 0,
        free: 0,
    }
}

#[tauri::command]
fn default_roots(state: tauri::State<'_, AppState>) -> Result<Vec<String>, String> {
    let home = &state.home;
    let raw: Vec<String> = ["Documents", "Developer", "code", "Projects"]
        .iter()
        .map(|part| home.join(part).to_string_lossy().to_string())
        .collect();
    let (roots, _) = canonical_roots(&raw, home);
    Ok(roots
        .into_iter()
        .map(|root| root.to_string_lossy().to_string())
        .collect())
}

#[tauri::command]
fn home_dir(state: tauri::State<'_, AppState>) -> Result<String, String> {
    Ok(state.home.to_string_lossy().to_string())
}

#[tauri::command]
async fn full_disk_access_status(
    state: tauri::State<'_, AppState>,
) -> Result<FullDiskAccessStatus, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || Ok(probe_full_disk_access(&home)))
        .await
        .map_err(|error| format!("Full Disk Access check failed: {error}"))?
}

#[tauri::command]
async fn disk_info(state: tauri::State<'_, AppState>) -> Result<DiskInfo, String> {
    let home = state.home.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let volume = volume_stats(&home);
        Ok(DiskInfo {
            total: volume.total,
            free: volume.free,
        })
    })
    .await
    .map_err(|error| format!("disk information task failed: {error}"))?
}

#[tauri::command]
fn scan(
    state: tauri::State<'_, AppState>,
    roots: Vec<String>,
    only: Option<Vec<String>>,
) -> Result<ScanSnapshot, String> {
    let mut state = state
        .engine
        .lock()
        .map_err(|_| "engine state unavailable")?;
    Ok(scan_snapshot(&mut state, &roots, only))
}

/// Start an exact-rule scan off the command thread. Progress is intentionally
/// coarse (rule granularity) so it never exposes arbitrary filesystem paths.
#[tauri::command]
fn start_scan(
    state: tauri::State<'_, AppState>,
    roots: Vec<String>,
    only: Option<Vec<String>>,
) -> Result<ScanJobStatus, String> {
    let id = format!(
        "scan-job-{}",
        state.next_job.fetch_add(1, Ordering::Relaxed)
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let initial = ScanJobStatus {
        id: id.clone(),
        phase: "running".into(),
        stage: "discovering".into(),
        completed_rules: 0,
        total_rules: 0,
        completed_items: 0,
        total_items: 0,
        current_label: None,
        message: "Preparing safe scan".into(),
        snapshot: None,
        error: None,
    };
    state
        .scan_jobs
        .lock()
        .map_err(|_| "job state unavailable")?
        .insert(
            id.clone(),
            ScanJobInternal {
                status: initial.clone(),
                cancel: cancel.clone(),
            },
        );
    // Take only immutable startup data while holding the shared engine lock.
    // Filesystem traversal and measurement happen on the worker without
    // blocking navigation, preferences, cancellation, or status commands.
    let home = state.home.clone();
    let snapshot_id = format!("snapshot-from-{id}");
    let engine = state.engine.clone();
    let jobs = state.scan_jobs.clone();
    std::thread::spawn(move || {
        let progress_jobs = jobs.clone();
        let progress_id = id.clone();
        let mut worker = EngineState::new(home);
        let result = scan_snapshot_with_progress(&mut worker, &roots, only, &cancel, |update| {
            if let Ok(mut jobs) = progress_jobs.lock() {
                if let Some(job) = jobs.get_mut(&progress_id) {
                    if job.status.phase == "running" {
                        job.status.completed_rules = update.completed_rules;
                        job.status.total_rules = update.total_rules;
                        job.status.stage = update.stage.into();
                        job.status.completed_items = update.completed_items;
                        job.status.total_items = update.total_items;
                        job.status.current_label = update.current_label;
                        job.status.message = update.message;
                    }
                }
            }
        });
        let result = if cancel.load(Ordering::Relaxed) {
            Err("scan cancelled".into())
        } else {
            result
        };
        // Attaching the immutable snapshot can wait behind clean's engine
        // mutex. Do that before acquiring the jobs mutex, so cancel/status
        // remain responsive while cleanup is active.
        let mut inserted_snapshot_id = None;
        let result = match result {
            Ok(mut snapshot) => {
                let old_snapshot_id = snapshot.id.clone();
                if let Some(mut internal) = worker.snapshots.remove(&old_snapshot_id) {
                    for candidate in internal.candidates.values_mut() {
                        candidate.snapshot_id = snapshot_id.clone();
                    }
                    snapshot.id = snapshot_id.clone();
                    snapshot.breakdown.snapshot_id = snapshot_id.clone();
                    match engine.lock() {
                        Ok(mut engine) => {
                            if cancel.load(Ordering::Relaxed) {
                                Err("scan cancelled".into())
                            } else {
                                engine.snapshots.insert(snapshot_id.clone(), internal);
                                inserted_snapshot_id = Some(snapshot_id);
                                Ok(snapshot)
                            }
                        }
                        Err(_) => Err("engine state unavailable".into()),
                    }
                } else {
                    Err("scan snapshot state unavailable".into())
                }
            }
            Err(error) => Err(error),
        };
        let mut orphan_snapshot_id = None;
        if let Ok(mut jobs) = jobs.lock() {
            if let Some(job) = jobs.get_mut(&id) {
                // Serialize the terminal decision with cancellation. A cancel
                // that arrives after the worker's last filesystem check still
                // wins over a completed result.
                let result =
                    if job.cancel.load(Ordering::Relaxed) || job.status.phase == "cancelling" {
                        orphan_snapshot_id = inserted_snapshot_id.take();
                        Err("scan cancelled".into())
                    } else {
                        result
                    };
                match result {
                    Ok(snapshot) => {
                        job.status.phase = "completed".into();
                        job.status.stage = "finalizing".into();
                        job.status.completed_rules = job.status.total_rules;
                        job.status.completed_items = job.status.total_items;
                        job.status.current_label = None;
                        job.status.message = "Scan complete".into();
                        job.status.snapshot = Some(snapshot);
                    }
                    Err(error) if error == "scan cancelled" => {
                        job.status.phase = "cancelled".into();
                        job.status.current_label = None;
                        job.status.message = "Scan cancelled; no snapshot was created".into();
                    }
                    Err(error) => {
                        job.status.phase = "failed".into();
                        job.status.current_label = None;
                        job.status.error = Some(error);
                        job.status.message = "Scan failed".into();
                    }
                }
            }
        }
        if let Some(orphan_id) = orphan_snapshot_id {
            if let Ok(mut engine) = engine.lock() {
                engine.snapshots.remove(&orphan_id);
            }
        }
    });
    Ok(initial)
}

#[tauri::command]
fn scan_job_status(state: tauri::State<'_, AppState>, id: String) -> Result<ScanJobStatus, String> {
    state
        .scan_jobs
        .lock()
        .map_err(|_| "job state unavailable")?
        .get(&id)
        .map(|job| job.status.clone())
        .ok_or("scan job not found".into())
}

#[tauri::command]
fn cancel_scan(state: tauri::State<'_, AppState>, id: String) -> Result<ScanJobStatus, String> {
    let mut jobs = state
        .scan_jobs
        .lock()
        .map_err(|_| "job state unavailable")?;
    let job = jobs.get_mut(&id).ok_or("scan job not found")?;
    if job.status.phase == "running" {
        job.cancel.store(true, Ordering::Relaxed);
        job.status.phase = "cancelling".into();
        job.status.message = "Cancelling after the current safe operation".into();
    }
    Ok(job.status.clone())
}

struct EvaluatedPreflight {
    entries: Vec<Entry>,
    warnings: Vec<String>,
    running_apps: Vec<String>,
    blocked_entries: Vec<Admission>,
    allowed_ids: BTreeSet<String>,
    yellow_count: usize,
}

fn evaluate_preflight_candidates(
    candidates: &[CandidateInternal],
    home: &Path,
    exclusions: &ExclusionsDocument,
    probe: &dyn SafetyProbe,
) -> EvaluatedPreflight {
    let mut entries = Vec::new();
    let mut warnings = Vec::new();
    let mut running_apps = BTreeSet::new();
    let mut blocked_entries = Vec::new();
    let mut allowed_ids = BTreeSet::new();
    let mut yellow_count = 0;
    for candidate in candidates {
        let admission = candidate_admission(candidate, home, exclusions, probe);
        if admission.state != "allowed" {
            if admission.state == "busy" {
                running_apps.insert(candidate.owner.clone());
            }
            warnings.push(format!(
                "{}: {}",
                candidate.canonical_path.display(),
                admission.detail
            ));
            blocked_entries.push(admission);
            continue;
        }
        if candidate.tier == Tier::Yellow {
            yellow_count += 1;
        }
        allowed_ids.insert(candidate.id.clone());
        entries.push(Entry {
            id: candidate.id.clone(),
            path: candidate.canonical_path.to_string_lossy().to_string(),
            owner: candidate.owner.clone(),
            size: candidate.size,
            size_known: candidate.size_known,
            reason: candidate.reason.clone(),
            scope: candidate.scope.clone(),
            restore: candidate.restore.clone(),
            tier: candidate.tier,
        });
    }
    EvaluatedPreflight {
        entries,
        warnings,
        running_apps: running_apps.into_iter().collect(),
        blocked_entries,
        allowed_ids,
        yellow_count,
    }
}

fn finalize_preflight(
    state: &mut EngineState,
    snapshot_id: String,
    requested: BTreeSet<String>,
    exclusion_revision: u64,
    evaluated: EvaluatedPreflight,
) -> Result<Preflight, String> {
    if let Some(error) = &state.exclusions_error {
        return Err(error.clone());
    }
    if state.exclusions.revision != exclusion_revision {
        return Err("cleanup exclusions changed during review; review the selection again".into());
    }
    let id = state.next_id("preflight");
    let total: u64 = evaluated
        .entries
        .iter()
        .fold(0u64, |acc, entry| acc.saturating_add(entry.size));
    let all_blocked_total: u64 = evaluated
        .blocked_entries
        .iter()
        .fold(0u64, |acc, admission| acc.saturating_add(admission.size));
    let blocked_total: u64 = evaluated
        .blocked_entries
        .iter()
        .filter(|admission| admission.reason_code != "not_found")
        .fold(0u64, |acc, admission| acc.saturating_add(admission.size));
    let requested_count = evaluated.entries.len() + evaluated.blocked_entries.len();
    let requested_total = total.saturating_add(all_blocked_total);
    state.preflights.insert(
        id.clone(),
        PreflightInternal {
            snapshot_id: snapshot_id.clone(),
            requested_candidate_ids: requested,
            candidate_ids: evaluated.allowed_ids,
            blocked_entries: evaluated.blocked_entries.clone(),
            exclusion_revision,
        },
    );
    let has_entries = !evaluated.entries.is_empty();
    Ok(Preflight {
        id,
        snapshot_id,
        entries: evaluated.entries,
        total,
        requested_count,
        requested_total,
        blocked_total,
        yellow_count: evaluated.yellow_count,
        warnings: evaluated.warnings,
        running_apps: evaluated.running_apps,
        blocked_entries: evaluated.blocked_entries,
        requires_yellow_confirmation: evaluated.yellow_count > 0 && has_entries,
    })
}

#[tauri::command]
async fn preflight(
    state: tauri::State<'_, AppState>,
    snapshot_id: String,
    candidate_ids: Vec<String>,
) -> Result<Preflight, String> {
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        if candidate_ids.is_empty() {
            return Err("select at least one scanned entry".into());
        }
        let supplied_count = candidate_ids.len();
        let requested: BTreeSet<String> = candidate_ids.into_iter().collect();
        if requested.len() != supplied_count {
            return Err("duplicate candidate ids".into());
        }
        let (home, exclusions, candidates) = {
            let guard = engine.lock().map_err(|_| "engine state unavailable")?;
            if let Some(error) = &guard.exclusions_error {
                return Err(error.clone());
            }
            let snapshot = guard
                .snapshots
                .get(&snapshot_id)
                .ok_or("scan snapshot is unavailable; rescan before cleaning")?;
            let mut list = Vec::with_capacity(requested.len());
            for id in &requested {
                let candidate = snapshot
                    .candidates
                    .get(id)
                    .cloned()
                    .ok_or_else(|| format!("candidate {id} was not in this snapshot"))?;
                list.push(candidate);
            }
            (guard.home.clone(), guard.exclusions.clone(), list)
        };
        // Run safety probes outside `engine.lock()` with one cached process snapshot.
        let probe = SystemSafetyProbe::new();
        let evaluated = evaluate_preflight_candidates(&candidates, &home, &exclusions, &probe);
        let mut guard = engine.lock().map_err(|_| "engine state unavailable")?;
        finalize_preflight(
            &mut guard,
            snapshot_id,
            requested,
            exclusions.revision,
            evaluated,
        )
    })
    .await
    .map_err(|error| format!("preflight task failed: {error}"))?
}

fn commit_recheck_preflight(
    state: &mut EngineState,
    preflight_id: &str,
    snapshot_id: String,
    requested: BTreeSet<String>,
    exclusion_revision: u64,
    evaluated: EvaluatedPreflight,
) -> Result<Preflight, String> {
    if !state.preflights.contains_key(preflight_id) {
        return Err("preflight is unavailable or already used".into());
    }
    let next = finalize_preflight(state, snapshot_id, requested, exclusion_revision, evaluated)?;
    state.preflights.remove(preflight_id);
    Ok(next)
}

/// Re-evaluates the full originally requested candidate set of an open
/// preflight so the user can quit a blocking app and click Recheck without
/// closing the dialog or losing their selection.
#[tauri::command]
async fn recheck_preflight(
    state: tauri::State<'_, AppState>,
    preflight_id: String,
) -> Result<Preflight, String> {
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let (snapshot_id, requested, home, exclusions, candidates) = {
            let guard = engine.lock().map_err(|_| "engine state unavailable")?;
            if let Some(error) = &guard.exclusions_error {
                return Err(error.clone());
            }
            let existing = guard
                .preflights
                .get(&preflight_id)
                .ok_or("preflight is unavailable or already used")?;
            let snapshot_id = existing.snapshot_id.clone();
            let requested = existing.requested_candidate_ids.clone();
            let snapshot = guard
                .snapshots
                .get(&snapshot_id)
                .ok_or("scan snapshot is unavailable; rescan before cleaning")?;
            let mut list = Vec::with_capacity(requested.len());
            for id in &requested {
                let candidate = snapshot
                    .candidates
                    .get(id)
                    .cloned()
                    .ok_or_else(|| format!("candidate {id} was not in this snapshot"))?;
                list.push(candidate);
            }
            (
                snapshot_id,
                requested,
                guard.home.clone(),
                guard.exclusions.clone(),
                list,
            )
        };
        let probe = SystemSafetyProbe::new();
        let evaluated = evaluate_preflight_candidates(&candidates, &home, &exclusions, &probe);
        let mut guard = engine.lock().map_err(|_| "engine state unavailable")?;
        commit_recheck_preflight(
            &mut guard,
            &preflight_id,
            snapshot_id,
            requested,
            exclusions.revision,
            evaluated,
        )
    })
    .await
    .map_err(|error| format!("preflight recheck failed: {error}"))?
}

#[cfg(test)]
fn create_preflight(
    state: &mut EngineState,
    snapshot_id: String,
    candidate_ids: Vec<String>,
) -> Result<Preflight, String> {
    let probe = SystemSafetyProbe::new();
    create_preflight_with_probe(state, snapshot_id, candidate_ids, &probe)
}

#[cfg(test)]
fn create_preflight_with_probe(
    state: &mut EngineState,
    snapshot_id: String,
    candidate_ids: Vec<String>,
    probe: &dyn SafetyProbe,
) -> Result<Preflight, String> {
    if let Some(error) = &state.exclusions_error {
        return Err(error.clone());
    }
    if candidate_ids.is_empty() {
        return Err("select at least one scanned entry".into());
    }
    let supplied_count = candidate_ids.len();
    let requested: BTreeSet<String> = candidate_ids.into_iter().collect();
    if requested.len() != supplied_count {
        return Err("duplicate candidate ids".into());
    }
    let snapshot = state
        .snapshots
        .get(&snapshot_id)
        .ok_or("scan snapshot is unavailable; rescan before cleaning")?;
    let mut candidates = Vec::with_capacity(requested.len());
    for id in &requested {
        let candidate = snapshot
            .candidates
            .get(id)
            .cloned()
            .ok_or_else(|| format!("candidate {id} was not in this snapshot"))?;
        candidates.push(candidate);
    }
    let evaluated =
        evaluate_preflight_candidates(&candidates, &state.home, &state.exclusions, probe);
    let revision = state.exclusions.revision;
    finalize_preflight(state, snapshot_id, requested, revision, evaluated)
}

struct CleanPlan {
    home: PathBuf,
    exclusions: ExclusionsDocument,
    candidates: Vec<CandidateInternal>,
    preflight_blocked: Vec<Admission>,
    run_nonce: u64,
}

/// Validates and consumes a single-use preflight without consuming it on a
/// missing `confirm_yellow` flag (so the user can confirm without losing review).
fn take_clean_plan(
    state: &mut EngineState,
    preflight_id: &str,
    confirm_yellow: bool,
) -> Result<CleanPlan, String> {
    if let Some(error) = &state.exclusions_error {
        return Err(error.clone());
    }
    let (snapshot_id, exclusion_revision, requested_empty, candidate_ids) = {
        let preflight = state
            .preflights
            .get(preflight_id)
            .ok_or("preflight is unavailable or already used")?;
        (
            preflight.snapshot_id.clone(),
            preflight.exclusion_revision,
            preflight.requested_candidate_ids.is_empty(),
            preflight.candidate_ids.clone(),
        )
    };
    if exclusion_revision != state.exclusions.revision {
        state.preflights.remove(preflight_id);
        return Err("cleanup exclusions changed after review; review the selection again".into());
    }
    if requested_empty {
        state.preflights.remove(preflight_id);
        return Err("preflight has no reviewed candidates".into());
    }
    let snapshot = state
        .snapshots
        .get(&snapshot_id)
        .ok_or("scan snapshot is unavailable; rescan before cleaning")?;
    let candidates: Vec<CandidateInternal> = candidate_ids
        .iter()
        .filter_map(|id| snapshot.candidates.get(id).cloned())
        .collect();
    if candidates.is_empty() {
        return Err(
            "no selected entries are currently safe to clean; close the dialog and review again"
                .into(),
        );
    }
    let has_yellow = candidates
        .iter()
        .any(|candidate| candidate.tier == Tier::Yellow);
    if has_yellow && !confirm_yellow {
        return Err("YELLOW entries require explicit preflight confirmation".into());
    }
    let preflight_blocked = state
        .preflights
        .remove(preflight_id)
        .map(|preflight| preflight.blocked_entries)
        .unwrap_or_default();
    Ok(CleanPlan {
        home: state.home.clone(),
        exclusions: state.exclusions.clone(),
        candidates,
        preflight_blocked,
        run_nonce: state.counter.fetch_add(1, Ordering::Relaxed),
    })
}

#[tauri::command]
async fn clean(
    state: tauri::State<'_, AppState>,
    preflight_id: String,
    confirm_yellow: bool,
) -> Result<CleanResult, String> {
    let engine = state.engine.clone();
    let clean_lock = state.clean_lock.clone();
    let active_run_id = state.active_run_id.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let _clean_guard = clean_lock
            .try_lock()
            .map_err(|_| "another cleanup is already running")?;
        let plan = {
            let mut guard = engine.lock().map_err(|_| "engine state unavailable")?;
            take_clean_plan(&mut guard, &preflight_id, confirm_yellow)?
        };
        // Execute deletions and journaling outside `engine.lock()` so status,
        // exclusions, and scan reads stay responsive during long cleanups.
        let probe = SystemSafetyProbe::new();
        execute_clean_plan(plan, &probe, Some(active_run_id))
    })
    .await
    .map_err(|error| format!("cleanup task failed: {error}"))?
}

struct ActiveRunGuard(Option<Arc<Mutex<Option<String>>>>);

impl Drop for ActiveRunGuard {
    fn drop(&mut self) {
        if let Some(slot) = &self.0 {
            if let Ok(mut guard) = slot.lock() {
                *guard = None;
            }
        }
    }
}

#[cfg(test)]
fn clean_engine_with_probe(
    state: &mut EngineState,
    preflight_id: String,
    confirm_yellow: bool,
    probe: &dyn SafetyProbe,
) -> Result<CleanResult, String> {
    clean_engine_with_probe_and_tracker(state, preflight_id, confirm_yellow, probe, None)
}

#[cfg(test)]
fn clean_engine_with_probe_and_tracker(
    state: &mut EngineState,
    preflight_id: String,
    confirm_yellow: bool,
    probe: &dyn SafetyProbe,
    active_run_slot: Option<Arc<Mutex<Option<String>>>>,
) -> Result<CleanResult, String> {
    let plan = take_clean_plan(state, &preflight_id, confirm_yellow)?;
    execute_clean_plan(plan, probe, active_run_slot)
}

fn execute_clean_plan(
    plan: CleanPlan,
    probe: &dyn SafetyProbe,
    active_run_slot: Option<Arc<Mutex<Option<String>>>>,
) -> Result<CleanResult, String> {
    let home = &plan.home;
    let exclusions = &plan.exclusions;
    let candidates = plan.candidates;
    // Persist the run before beginning an effect. Non-ENOSPC errors still fail
    // closed; on a 100%-full disk (`ENOSPC`), continue in degraded in-memory
    // mode so cleanup can actually reclaim space and write the record at finish.
    let (mut journal, mut record_error) = RunJournal::begin_for_clean(home, plan.run_nonce)?;
    if let Some(slot) = &active_run_slot {
        if let Ok(mut guard) = slot.lock() {
            *guard = Some(journal.record.id.clone());
        }
    }
    let _active_run_guard = ActiveRunGuard(active_run_slot);
    // The volume delta is reported next to Deslop's own accounting so the
    // user can see snapshot/open-file effects instead of trusting one number.
    let free_space_before = free_space(home);
    let mut freed_size_unknown = false;
    let mut outcomes = Vec::new();
    let mut deleted = Vec::new();
    let mut completed = Vec::new();
    let mut skipped = Vec::new();
    let mut errors = Vec::new();
    let mut reinstall = BTreeMap::new();
    let mut journal_fatal = false;
    for candidate in &candidates {
        let id = &candidate.id;
        let path = candidate.canonical_path.clone();
        let admission = candidate_admission(candidate, home, exclusions, probe);
        if admission.state != "allowed" {
            if admission.reason_code != "not_found" {
                skipped.push(format!("{} — {}", path.display(), admission.detail));
            }
            let outcome = CandidateOutcome::skipped(candidate, admission);
            if let Err(error) =
                journal.record_outcome_checked(home, outcome.clone(), &mut record_error)
            {
                record_error = Some(error);
                journal_fatal = true;
                outcomes.push(CandidateOutcome {
                    status: "unknown".into(),
                    detail: "cleanup journal could not record this skipped action".into(),
                    ..outcome
                });
                break;
            }
            outcomes.push(outcome);
            continue;
        }
        // Allocated size immediately before the effect. A timed-out `du`
        // falls back to the size the scan already measured instead of
        // reporting 0 B for data that is really removed (F-05).
        let (before, measurement) = if candidate.action == ActionMethod::NativeTool {
            (None, "unknown")
        } else {
            match probe.allocated_bytes(&path) {
                Some(bytes) => (Some(bytes), "allocated"),
                None if candidate.size_known => (Some(candidate.size), "scanEstimate"),
                None => (None, "unknown"),
            }
        };
        // Measurement can take long enough for a concurrent rename,
        // application start, or database open. Invalidate cached process/lock
        // snapshots and re-run the *entire* admission policy at the boundary.
        probe.invalidate_process_cache();
        let final_admission = candidate_admission(candidate, home, exclusions, probe);
        if final_admission.state != "allowed" {
            if final_admission.reason_code != "not_found" {
                skipped.push(format!("{} — {}", path.display(), final_admission.detail));
            }
            let outcome = CandidateOutcome::skipped(candidate, final_admission);
            if let Err(error) =
                journal.record_outcome_checked(home, outcome.clone(), &mut record_error)
            {
                record_error = Some(error);
                journal_fatal = true;
                outcomes.push(CandidateOutcome {
                    status: "unknown".into(),
                    detail: "cleanup journal could not record this skipped action".into(),
                    ..outcome
                });
                break;
            }
            outcomes.push(outcome);
            continue;
        }
        // The durable intent is the last step before the effect. If the app
        // exits after this write and before the outcome write, history reports
        // the action as interrupted/unknown instead of claiming success.
        if let Err(error) = journal.intent_checked(home, candidate, &mut record_error) {
            record_error = Some(error);
            journal_fatal = true;
            let detail = "cleanup journal could not persist the action intent; nothing was deleted"
                .to_string();
            errors.push(format!("{} — {detail}", path.display()));
            outcomes.push(
                CandidateOutcome::without_effect(id, &path, "error", detail)
                    .for_candidate(candidate),
            );
            break;
        }
        let outcome = match candidate.action {
            ActionMethod::NativeTool => match execute_native_tool(candidate, home) {
                Ok(()) => CandidateOutcome {
                    detail: "The installed tool completed its own prune operation; released space is not estimated.".into(),
                    ..CandidateOutcome::without_effect(id, &path, "completed", String::new())
                },
                Err(detail) => CandidateOutcome::without_effect(id, &path, "error", detail),
            },
            ActionMethod::Manual => CandidateOutcome::without_effect(
                id,
                &path,
                "error",
                "manual-only candidates cannot be executed".into(),
            ),
            ActionMethod::Delete => {
                let result = remove_authorized_candidate(&path, candidate.identity.is_dir)
                    .map_err(|error| error.to_string());
                let remeasure = |remaining: &Path| {
                    if measurement == "allocated" {
                        probe.allocated_bytes(remaining)
                    } else {
                        walk_size(remaining)
                    }
                };
                let report = classify_removal(&path, result, before, &remeasure);
                CandidateOutcome {
                    id: id.clone(),
                    path: path.to_string_lossy().to_string(),
                    status: report.status.into(),
                    detail: report.detail,
                    freed: report.freed,
                    remaining: report.remaining,
                    measurement: measurement.into(),
                    reason_code: default_outcome_reason(),
                    owner: candidate.owner.clone(),
                }
            }
        };
        let outcome = outcome.for_candidate(candidate);
        if let Err(error) = journal.record_outcome_checked(home, outcome.clone(), &mut record_error)
        {
            // The filesystem effect may have completed, but it is not safe
            // to report it as a confirmed result without its journal record.
            // Do not process later candidates.
            record_error = Some(error);
            journal_fatal = true;
            freed_size_unknown = true;
            errors.push(format!(
                "{} — cleanup outcome is unknown because the journal write failed",
                path.display()
            ));
            outcomes.push(CandidateOutcome {
                status: "unknown".into(),
                detail:
                    "The action may have completed, but its journal result could not be written."
                        .into(),
                freed: 0,
                remaining: 0,
                ..outcome
            });
            break;
        }
        match outcome.status.as_str() {
            "deleted" | "recreated" => {
                if outcome.measurement == "unknown" {
                    freed_size_unknown = true;
                }
                deleted.push(outcome.path.clone());
            }
            "completed" => {
                freed_size_unknown = true;
                completed.push(outcome.path.clone());
            }
            "partial" | "error" => {
                if outcome.measurement == "unknown" {
                    freed_size_unknown = true;
                }
                errors.push(format!("{} — {}", path.display(), outcome.detail));
            }
            _ => {}
        }
        if matches!(
            outcome.status.as_str(),
            "deleted" | "recreated" | "partial" | "completed"
        ) {
            if let Some(hint) = &candidate.restore {
                reinstall.insert(outcome.path.clone(), hint.clone());
            }
        }
        outcomes.push(outcome);
    }
    if !journal_fatal {
        for admission in plan.preflight_blocked {
            let skipped_path = admission.path.clone();
            let remaining = if admission.reason_code == "not_found" {
                0
            } else {
                admission.size
            };
            let measurement = if admission.size_known {
                "scanEstimate"
            } else {
                "unknown"
            };
            let outcome = CandidateOutcome {
                id: admission.id,
                path: admission.path,
                status: "skipped".into(),
                detail: admission.detail,
                freed: 0,
                remaining,
                measurement: measurement.into(),
                reason_code: admission.reason_code,
                owner: admission.owner,
            };
            // Mirror runtime-skipped candidates: no deletion intent is written
            // because no filesystem effect is attempted.
            if let Err(error) =
                journal.record_outcome_checked(home, outcome.clone(), &mut record_error)
            {
                record_error = Some(error);
                journal_fatal = true;
                outcomes.push(CandidateOutcome {
                    status: "unknown".into(),
                    detail: "cleanup journal could not record this skipped action".into(),
                    ..outcome
                });
                break;
            }
            if outcome.reason_code != "not_found" {
                skipped.push(skipped_path);
            }
            outcomes.push(outcome);
        }
    }
    let freed = outcomes
        .iter()
        .filter(|outcome| matches!(outcome.status.as_str(), "deleted" | "partial" | "recreated"))
        .fold(0u64, |total, outcome| total.saturating_add(outcome.freed));
    let free_space_after = free_space(home);
    let mut result = CleanResult {
        run_id: Some(journal.record.id.clone()),
        record_error,
        freed,
        freed_size_unknown,
        free_space_before,
        free_space_after,
        free_space_delta: free_space_delta(free_space_before, free_space_after),
        outcomes,
        deleted,
        completed,
        skipped,
        errors,
        reinstall: reinstall.into_iter().collect(),
    };
    if !journal_fatal {
        match journal.finish(home, &result) {
            Ok(()) => {
                // If we degraded earlier due to ENOSPC, space has now been
                // reclaimed and the full record is durably persisted.
                result.record_error = None;
            }
            Err(error) => {
                result.record_error = Some(error);
            }
        }
    }
    Ok(result)
}

/// What a delete effect actually achieved, judged from the filesystem after
/// it returned rather than from its return value alone.
struct RemovalReport {
    status: &'static str,
    detail: String,
    freed: u64,
    remaining: u64,
}

/// `remove_dir_all` stops at the first failure without restoring what it
/// already removed (F-07), and a running application may recreate its cache
/// a moment after a successful removal (F-08). Both are reported as such.
fn classify_removal(
    path: &Path,
    result: Result<(), String>,
    before: Option<u64>,
    remeasure: &dyn Fn(&Path) -> Option<u64>,
) -> RemovalReport {
    let still_exists = fs::symlink_metadata(path).is_ok();
    match result {
        Ok(()) if still_exists => RemovalReport {
            status: "recreated",
            detail: "the owning application recreated this cache immediately".into(),
            freed: before.unwrap_or(0),
            remaining: 0,
        },
        Ok(()) => RemovalReport {
            status: "deleted",
            detail: if before.is_some() {
                "deleted after safety and identity revalidation".into()
            } else {
                "deleted after safety and identity revalidation; removed size was not measured"
                    .into()
            },
            freed: before.unwrap_or(0),
            remaining: 0,
        },
        Err(error) if !still_exists => RemovalReport {
            status: "deleted",
            detail: format!("deleted; the system also reported: {error}"),
            freed: before.unwrap_or(0),
            remaining: 0,
        },
        Err(error) => match (before, remeasure(path)) {
            (Some(before), Some(remaining)) if remaining < before => RemovalReport {
                status: "partial",
                detail: format!(
                    "partially removed; {remaining} bytes remain because the system reported: {error}"
                ),
                freed: before - remaining,
                remaining,
            },
            _ => RemovalReport {
                status: "error",
                detail: error,
                freed: 0,
                remaining: 0,
            },
        },
    }
}

#[tauri::command]
fn run_history(state: tauri::State<'_, AppState>) -> Result<Vec<RunRecord>, String> {
    let active = state
        .active_run_id
        .lock()
        .ok()
        .and_then(|guard| guard.clone());
    Ok(load_run_history_with_active(&state.home, active.as_deref()))
}

const PREFERENCES_SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SupportedLocale {
    En,
    Ru,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum Appearance {
    System,
    Light,
    Dark,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
enum SafeCandidateSelection {
    Automatic,
    Manual,
}

#[derive(Clone, Copy, Debug, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
enum SizeUnits {
    Binary,
    Decimal,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppPreferences {
    schema_version: u32,
    locale: SupportedLocale,
    appearance: Appearance,
    safe_candidate_selection: SafeCandidateSelection,
    size_units: SizeUnits,
    remember_last_map_folder: bool,
    last_map_folder: Option<String>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct AppPreferencesPatch {
    locale: Option<SupportedLocale>,
    appearance: Option<Appearance>,
    safe_candidate_selection: Option<SafeCandidateSelection>,
    size_units: Option<SizeUnits>,
    remember_last_map_folder: Option<bool>,
    last_map_folder: Option<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PreferencesResponse {
    preferences: AppPreferences,
    has_persisted_preferences: bool,
}

fn default_locale() -> SupportedLocale {
    let locale = std::env::var("LC_ALL")
        .ok()
        .or_else(|| std::env::var("LANG").ok())
        .unwrap_or_default()
        .to_lowercase();
    if locale.starts_with("ru") {
        SupportedLocale::Ru
    } else {
        SupportedLocale::En
    }
}

fn default_preferences() -> AppPreferences {
    AppPreferences {
        schema_version: PREFERENCES_SCHEMA_VERSION,
        locale: default_locale(),
        appearance: Appearance::System,
        safe_candidate_selection: SafeCandidateSelection::Automatic,
        size_units: SizeUnits::Binary,
        remember_last_map_folder: false,
        last_map_folder: None,
    }
}

fn preferences_path(home: &Path) -> PathBuf {
    app_data_dir(home).join("preferences.json")
}

fn load_preferences(home: &Path) -> PreferencesResponse {
    let path = preferences_path(home);
    let Ok(bytes) = fs::read(path) else {
        return PreferencesResponse {
            preferences: default_preferences(),
            has_persisted_preferences: false,
        };
    };
    let Ok(mut preferences) = serde_json::from_slice::<AppPreferences>(&bytes) else {
        return PreferencesResponse {
            preferences: default_preferences(),
            has_persisted_preferences: false,
        };
    };
    if preferences.schema_version != PREFERENCES_SCHEMA_VERSION {
        return PreferencesResponse {
            preferences: default_preferences(),
            has_persisted_preferences: false,
        };
    }
    if !preferences.remember_last_map_folder {
        preferences.last_map_folder = None;
    }
    PreferencesResponse {
        preferences,
        has_persisted_preferences: true,
    }
}

fn persist_preferences(home: &Path, preferences: &AppPreferences) -> Result<(), String> {
    let path = preferences_path(home);
    let parent = path.parent().ok_or("preferences path unavailable")?;
    fs::create_dir_all(parent)
        .map_err(|error| format!("preferences directory unavailable: {error}"))?;
    let bytes = serde_json::to_vec_pretty(preferences)
        .map_err(|error| format!("preferences serialization failed: {error}"))?;
    let temporary = parent.join(format!(
        ".preferences-{}-{}.tmp",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos()
    ));
    fs::write(&temporary, bytes).map_err(|error| format!("preferences write failed: {error}"))?;
    fs::rename(&temporary, path).map_err(|error| format!("preferences replace failed: {error}"))
}

fn validated_map_folder(path: &str) -> Result<String, String> {
    let (canonical, meta) = safe_metadata(Path::new(path))
        .map_err(|error| format!("map folder is not safe to remember: {error}"))?;
    if !meta.is_dir() {
        return Err("map folder is not a directory".into());
    }
    Ok(canonical.to_string_lossy().to_string())
}

#[tauri::command]
fn get_preferences(state: tauri::State<'_, AppState>) -> Result<PreferencesResponse, String> {
    Ok(load_preferences(&state.home))
}

#[tauri::command]
fn update_preferences(
    state: tauri::State<'_, AppState>,
    patch: AppPreferencesPatch,
) -> Result<AppPreferences, String> {
    let home = state.home.clone();
    let mut preferences = load_preferences(&home).preferences;
    if let Some(locale) = patch.locale {
        preferences.locale = locale;
    }
    if let Some(appearance) = patch.appearance {
        preferences.appearance = appearance;
    }
    if let Some(selection) = patch.safe_candidate_selection {
        preferences.safe_candidate_selection = selection;
    }
    if let Some(size_units) = patch.size_units {
        preferences.size_units = size_units;
    }
    if let Some(remember) = patch.remember_last_map_folder {
        preferences.remember_last_map_folder = remember;
        if !remember {
            preferences.last_map_folder = None;
        }
    }
    if let Some(last_map_folder) = patch.last_map_folder {
        if !preferences.remember_last_map_folder {
            return Err("enable remembered map folder before setting it".into());
        }
        preferences.last_map_folder = Some(validated_map_folder(&last_map_folder)?);
    }
    preferences.schema_version = PREFERENCES_SCHEMA_VERSION;
    persist_preferences(&home, &preferences)?;
    Ok(preferences)
}

#[tauri::command]
fn reset_preferences(state: tauri::State<'_, AppState>) -> Result<AppPreferences, String> {
    let home = state.home.clone();
    let path = preferences_path(&home);
    match fs::remove_file(path) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(error) => return Err(format!("preferences reset failed: {error}")),
    }
    Ok(default_preferences())
}

// ------------------------------------------------------------------ treemap
#[derive(Serialize, Deserialize, Clone)]
struct TreeNode {
    #[serde(default)]
    id: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    path: String,
    #[serde(default)]
    size: u64,
    #[serde(default)]
    is_dir: bool,
    #[serde(default)]
    can_reveal: bool,
    #[serde(default)]
    cleanup_rule_id: Option<String>,
    #[serde(default)]
    children: Vec<TreeNode>,
}

#[derive(Serialize, Deserialize, Clone)]
struct MapSnapshot {
    #[serde(default)]
    id: String,
    #[serde(default)]
    created_at: u64,
    #[serde(default)]
    is_partial: bool,
    #[serde(default)]
    skipped_nodes: usize,
    root: TreeNode,
}

#[derive(Serialize, Deserialize)]
struct CachedMapSnapshot {
    schema_version: u32,
    root_path: String,
    snapshot: MapSnapshot,
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct TreeProgress {
    visited_nodes: usize,
    scanned_bytes: u64,
    current_folder: Option<String>,
}

struct TreeProgressState<'a, F> {
    visited_nodes: usize,
    scanned_bytes: u64,
    current_folder: Option<String>,
    since_emit: usize,
    last_emit: Instant,
    emit: &'a mut F,
}

impl<'a, F: FnMut(TreeProgress)> TreeProgressState<'a, F> {
    fn new(emit: &'a mut F) -> Self {
        Self {
            visited_nodes: 0,
            scanned_bytes: 0,
            current_folder: None,
            since_emit: 0,
            last_emit: Instant::now(),
            emit,
        }
    }

    fn record(&mut self, nodes: usize, bytes: u64) {
        const EMIT_NODES: usize = 1_024;
        const EMIT_INTERVAL: Duration = Duration::from_millis(120);
        self.visited_nodes = self.visited_nodes.saturating_add(nodes);
        self.scanned_bytes = self.scanned_bytes.saturating_add(bytes);
        self.since_emit = self.since_emit.saturating_add(nodes);
        if self.since_emit >= EMIT_NODES || self.last_emit.elapsed() >= EMIT_INTERVAL {
            self.flush();
        }
    }

    fn flush(&mut self) {
        self.since_emit = 0;
        self.last_emit = Instant::now();
        (self.emit)(TreeProgress {
            visited_nodes: self.visited_nodes,
            scanned_bytes: self.scanned_bytes,
            current_folder: self.current_folder.clone(),
        });
    }
}

#[derive(Clone, Copy)]
struct TreeWalkOptions {
    max_depth: usize,
    min_size: u64,
    #[cfg(unix)]
    root_dev: u64,
}

#[derive(Default)]
struct TreeTraversalStats {
    skipped_nodes: usize,
}

#[derive(Clone)]
struct MapNodeInternal {
    canonical_path: PathBuf,
    identity: FileIdentity,
}

struct MapSnapshotInternal {
    root: PathBuf,
    nodes: BTreeMap<String, MapNodeInternal>,
}

fn walk_size_with_cancel<F>(
    path: &Path,
    opts: TreeWalkOptions,
    cancel: &AtomicBool,
    stats: &mut TreeTraversalStats,
    tracker: &mut TreeProgressState<'_, F>,
) -> Result<u64, String>
where
    F: FnMut(TreeProgress),
{
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    #[cfg(not(unix))]
    let _ = opts;
    // The depth limit hands the rest of a subtree to this iterative walker so
    // a deep fixture cannot overflow the thread stack.
    let mut pending = vec![path.to_path_buf()];
    let mut total = 0u64;
    while let Some(current) = pending.pop() {
        if cancel.load(Ordering::Relaxed) {
            return Err("tree scan cancelled".into());
        }
        #[cfg(windows)]
        if windows_path_safety(&current).is_err() {
            stats.skipped_nodes += 1;
            tracker.record(1, 0);
            continue;
        }
        let meta = match fs::symlink_metadata(&current) {
            Ok(meta) => meta,
            Err(_) => {
                stats.skipped_nodes += 1;
                tracker.record(1, 0);
                continue;
            }
        };
        #[cfg(unix)]
        if meta.dev() != opts.root_dev {
            continue;
        }
        if meta.file_type().is_symlink() {
            tracker.record(1, 0);
            continue;
        }
        if meta.is_file() {
            let size = entry_disk_bytes(&meta);
            total = total.saturating_add(size);
            tracker.record(1, size);
            continue;
        }
        if !meta.is_dir() {
            tracker.record(1, 0);
            continue;
        }
        tracker.record(1, 0);
        let entries = match fs::read_dir(&current) {
            Ok(entries) => entries,
            Err(_) => {
                stats.skipped_nodes += 1;
                continue;
            }
        };
        for entry in entries {
            match entry {
                Ok(entry) => pending.push(entry.path()),
                Err(_) => stats.skipped_nodes += 1,
            }
        }
    }
    Ok(total)
}

fn build_node_with_progress<F>(
    path: &Path,
    depth: usize,
    max_depth: usize,
    min_size: u64,
    cancel: &AtomicBool,
    stats: &mut TreeTraversalStats,
    progress: &mut F,
) -> Result<TreeNode, String>
where
    F: FnMut(TreeProgress),
{
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    if cancel.load(Ordering::Relaxed) {
        return Err("tree scan cancelled".into());
    }
    #[cfg(windows)]
    windows_path_safety(path)?;
    let root_meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    let opts = TreeWalkOptions {
        max_depth,
        min_size,
        #[cfg(unix)]
        root_dev: root_meta.dev(),
    };
    #[cfg(not(unix))]
    let _ = root_meta;
    let mut tracker = TreeProgressState::new(progress);
    let node = build_node_inner(path, depth, opts, cancel, stats, &mut tracker)?
        .ok_or_else(|| "selected map root is unavailable".to_string())?;
    tracker.current_folder = None;
    tracker.flush();
    Ok(node)
}

fn build_node_inner<F>(
    path: &Path,
    depth: usize,
    opts: TreeWalkOptions,
    cancel: &AtomicBool,
    stats: &mut TreeTraversalStats,
    tracker: &mut TreeProgressState<'_, F>,
) -> Result<Option<TreeNode>, String>
where
    F: FnMut(TreeProgress),
{
    #[cfg(unix)]
    use std::os::unix::fs::MetadataExt;
    if cancel.load(Ordering::Relaxed) {
        return Err("tree scan cancelled".into());
    }
    let name = path
        .file_name()
        .and_then(|name| name.to_str())
        .unwrap_or_else(|| path.to_str().unwrap_or("/"))
        .to_string();
    let path_string = path.to_string_lossy().to_string();
    #[cfg(windows)]
    windows_path_safety(path)?;
    let meta = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    #[cfg(unix)]
    if depth > 0 && meta.dev() != opts.root_dev {
        return Ok(None);
    }
    if meta.file_type().is_symlink() {
        tracker.record(1, 0);
        return Ok(Some(TreeNode {
            id: String::new(),
            name,
            path: path_string,
            size: 0,
            is_dir: false,
            can_reveal: false,
            cleanup_rule_id: None,
            children: vec![],
        }));
    }
    if !meta.is_dir() {
        let size = if meta.is_file() {
            entry_disk_bytes(&meta)
        } else {
            0
        };
        tracker.record(1, size);
        return Ok(Some(TreeNode {
            id: String::new(),
            name,
            path: path_string,
            size,
            is_dir: false,
            can_reveal: false,
            cleanup_rule_id: None,
            children: vec![],
        }));
    }
    if depth >= opts.max_depth {
        let size = walk_size_with_cancel(path, opts, cancel, stats, tracker)?;
        return Ok(Some(TreeNode {
            id: String::new(),
            name,
            path: path_string,
            size,
            is_dir: true,
            can_reveal: false,
            cleanup_rule_id: None,
            children: vec![],
        }));
    }
    tracker.record(1, 0);
    let mut children = Vec::new();
    for entry in fs::read_dir(path).map_err(|e| e.to_string())? {
        let entry = match entry {
            Ok(entry) => entry,
            Err(_) => {
                stats.skipped_nodes += 1;
                continue;
            }
        };
        let is_top_level_dir = depth == 0 && entry.file_type().is_ok_and(|ft| ft.is_dir());
        if depth == 0 {
            tracker.current_folder = if is_top_level_dir {
                Some(entry.file_name().to_string_lossy().to_string())
            } else {
                None
            };
        }
        match build_node_inner(&entry.path(), depth + 1, opts, cancel, stats, tracker) {
            Ok(Some(child)) => children.push(child),
            Ok(None) => {}
            Err(error) if error == "tree scan cancelled" => return Err(error),
            Err(_) => stats.skipped_nodes += 1,
        }
        if is_top_level_dir {
            tracker.flush();
        }
    }
    Ok(Some(aggregate_small(
        TreeNode {
            id: String::new(),
            name,
            path: path_string,
            size: 0,
            is_dir: true,
            can_reveal: false,
            cleanup_rule_id: None,
            children,
        },
        opts.min_size,
    )))
}

fn aggregate_small(mut node: TreeNode, min_size: u64) -> TreeNode {
    node.size = node
        .children
        .iter()
        .fold(0u64, |acc, child| acc.saturating_add(child.size));
    let children = std::mem::take(&mut node.children);
    let (mut keep, small): (Vec<_>, Vec<_>) = children
        .into_iter()
        .partition(|child| child.size >= min_size);
    keep.sort_by(|a, b| b.size.cmp(&a.size));
    let small_size: u64 = small
        .iter()
        .fold(0u64, |acc, child| acc.saturating_add(child.size));
    if !small.is_empty() && small_size > 0 {
        keep.push(TreeNode {
            id: String::new(),
            name: format!("… {} smaller items", small.len()),
            path: node.path.clone(),
            size: small_size,
            is_dir: true,
            can_reveal: false,
            cleanup_rule_id: None,
            children: vec![],
        });
    }
    node.children = keep;
    node
}

fn resolve_map_root(input: &str, home: &Path) -> Result<PathBuf, String> {
    let expanded = expand_under_home(input, home);
    let (canonical, meta) = safe_metadata(&expanded)
        .map_err(|error| format!("cannot scan selected folder safely: {error}"))?;
    if !meta.is_dir() {
        return Err("selected map root is not a directory".into());
    }
    Ok(canonical)
}

fn materialize_map_node(
    mut node: TreeNode,
    rule_index: &HashMap<PathBuf, &'static str>,
    root: &Path,
    snapshot_id: &str,
    next_node: &mut u64,
    nodes: &mut BTreeMap<String, MapNodeInternal>,
    cancel: &AtomicBool,
) -> Result<TreeNode, String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("tree scan cancelled".into());
    }
    let mut children = Vec::with_capacity(node.children.len());
    for child in node.children {
        children.push(materialize_map_node(
            child,
            rule_index,
            root,
            snapshot_id,
            next_node,
            nodes,
            cancel,
        )?);
    }
    node.children = children;
    // Every display node needs an identity for React selection. Synthetic and
    // unavailable nodes deliberately receive an ID that is never registered
    // as a Finder-reveal capability.
    let id = format!("map-node-{snapshot_id}-{}", *next_node);
    *next_node += 1;
    node.id = id.clone();
    node.can_reveal = false;
    if node.name.starts_with('…') {
        return Ok(node);
    }
    let Ok((canonical_path, meta)) = safe_metadata(Path::new(&node.path)) else {
        return Ok(node);
    };
    if !canonical_path.starts_with(root) {
        return Ok(node);
    }
    let identity = match file_identity_from_path(&canonical_path, &meta) {
        Ok(identity) => identity,
        Err(_) => return Ok(node),
    };
    node.cleanup_rule_id = rule_index.get(&canonical_path).copied().map(str::to_string);
    node.can_reveal = true;
    nodes.insert(
        id,
        MapNodeInternal {
            canonical_path,
            identity,
        },
    );
    Ok(node)
}

#[cfg(test)]
fn create_map_snapshot(
    tree: TreeNode,
    home: &Path,
    root: &Path,
    snapshot_id: String,
    stats: TreeTraversalStats,
) -> (MapSnapshot, MapSnapshotInternal) {
    let cancel = AtomicBool::new(false);
    create_map_snapshot_with_cancel(tree, home, root, snapshot_id, stats, &cancel)
        .expect("in-memory map snapshot cannot be cancelled")
}

fn create_map_snapshot_with_cancel(
    tree: TreeNode,
    home: &Path,
    root: &Path,
    snapshot_id: String,
    stats: TreeTraversalStats,
    cancel: &AtomicBool,
) -> Result<(MapSnapshot, MapSnapshotInternal), String> {
    if cancel.load(Ordering::Relaxed) {
        return Err("tree scan cancelled".into());
    }
    let env = rules::default_env();
    let rule_index = rules::exact_rule_index_with_env(home, &env);
    let mut nodes = BTreeMap::new();
    let mut next_node = 1;
    let root_node = materialize_map_node(
        tree,
        &rule_index,
        root,
        &snapshot_id,
        &mut next_node,
        &mut nodes,
        cancel,
    )?;
    let created_at = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs();
    Ok((
        MapSnapshot {
            id: snapshot_id,
            created_at,
            is_partial: stats.skipped_nodes > 0,
            skipped_nodes: stats.skipped_nodes,
            root: root_node,
        },
        MapSnapshotInternal {
            root: root.to_path_buf(),
            nodes,
        },
    ))
}

fn map_cache_path(home: &Path) -> PathBuf {
    app_data_dir(home).join("map-snapshot.json")
}

fn save_cached_map_snapshot(home: &Path, root: &Path, snapshot: &MapSnapshot) {
    let cached = CachedMapSnapshot {
        schema_version: MAP_CACHE_SCHEMA_VERSION,
        root_path: root.to_string_lossy().to_string(),
        snapshot: snapshot.clone(),
    };
    let _ = write_json_atomically(&map_cache_path(home), &cached);
}

fn read_bounded_regular_file(path: &Path, max_bytes: u64) -> Option<Vec<u8>> {
    let link_meta = fs::symlink_metadata(path).ok()?;
    if link_meta.file_type().is_symlink() || !link_meta.is_file() || link_meta.len() > max_bytes {
        return None;
    }
    let file = fs::File::open(path).ok()?;
    let meta = file.metadata().ok()?;
    if !meta.is_file() || meta.len() > max_bytes {
        return None;
    }
    let mut bytes = Vec::with_capacity((meta.len() as usize).min(64 * 1024));
    file.take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .ok()?;
    if (bytes.len() as u64) > max_bytes {
        return None;
    }
    Some(bytes)
}

fn revalidate_cached_map_node(
    node: &mut TreeNode,
    root: &Path,
    nodes: &mut BTreeMap<String, MapNodeInternal>,
) {
    if node.can_reveal {
        node.can_reveal = false;
        if !node.id.is_empty() && !node.name.starts_with('…') && !nodes.contains_key(&node.id) {
            if let Ok((canonical_path, meta)) = safe_metadata(Path::new(&node.path)) {
                if canonical_path.starts_with(root)
                    && canonical_path.to_string_lossy() == node.path
                    && meta.is_dir() == node.is_dir
                {
                    if let Ok(identity) = file_identity_from_path(&canonical_path, &meta) {
                        nodes.insert(
                            node.id.clone(),
                            MapNodeInternal {
                                canonical_path,
                                identity,
                            },
                        );
                        node.can_reveal = true;
                    }
                }
            }
        }
    }
    for child in &mut node.children {
        revalidate_cached_map_node(child, root, nodes);
    }
}

fn load_cached_map_snapshot(
    home: &Path,
    root: Option<&str>,
    map_snapshots: &Mutex<BTreeMap<String, MapSnapshotInternal>>,
    next_job: &AtomicU64,
) -> Option<MapSnapshot> {
    let expected_root = match root {
        Some(raw) => resolve_map_root(raw, home).ok()?,
        None => {
            let prefs = load_preferences(home).preferences;
            if prefs.remember_last_map_folder {
                match prefs.last_map_folder {
                    Some(last) => resolve_map_root(&last, home).ok()?,
                    None => home.to_path_buf(),
                }
            } else {
                home.to_path_buf()
            }
        }
    };
    let bytes = read_bounded_regular_file(&map_cache_path(home), MAX_MAP_CACHE_BYTES)?;
    let mut cached = serde_json::from_slice::<CachedMapSnapshot>(&bytes).ok()?;
    if cached.schema_version != MAP_CACHE_SCHEMA_VERSION || cached.snapshot.id.is_empty() {
        return None;
    }
    if cached.root_path != expected_root.to_string_lossy()
        || cached.snapshot.root.path != expected_root.to_string_lossy()
    {
        return None;
    }
    let mut nodes = BTreeMap::new();
    revalidate_cached_map_node(&mut cached.snapshot.root, &expected_root, &mut nodes);
    // Mint a fresh session-unique snapshot ID so a persisted ID such as
    // `map-snapshot-tree-job-1` can never collide with a new live tree scan
    // after `AppState.next_job` resets on restart.
    let snapshot_id = format!(
        "map-snapshot-cached-{}",
        next_job.fetch_add(1, Ordering::Relaxed)
    );
    cached.snapshot.id = snapshot_id.clone();
    let mut snapshots = map_snapshots.lock().ok()?;
    snapshots.insert(
        snapshot_id,
        MapSnapshotInternal {
            root: expected_root,
            nodes,
        },
    );
    Some(cached.snapshot)
}

#[tauri::command]
async fn cached_map_snapshot(
    state: tauri::State<'_, AppState>,
    root: Option<String>,
) -> Result<Option<MapSnapshot>, String> {
    let home = state.home.clone();
    let map_snapshots = state.map_snapshots.clone();
    let next_job = state.next_job.clone();
    tauri::async_runtime::spawn_blocking(move || {
        Ok(load_cached_map_snapshot(
            &home,
            root.as_deref(),
            &map_snapshots,
            &next_job,
        ))
    })
    .await
    .map_err(|error| format!("cached map snapshot task failed: {error}"))?
}

fn resolve_map_node(
    snapshots: &BTreeMap<String, MapSnapshotInternal>,
    snapshot_id: &str,
    node_id: &str,
) -> Result<PathBuf, String> {
    let snapshot = snapshots.get(snapshot_id).ok_or("map snapshot not found")?;
    let node = snapshot.nodes.get(node_id).ok_or("map node not found")?;
    let (canonical_path, meta) = safe_metadata(&node.canonical_path)
        .map_err(|error| format!("map node is no longer safe to reveal: {error}"))?;
    if !canonical_path.starts_with(&snapshot.root) {
        return Err("map node escaped its snapshot root".into());
    }
    if file_identity_from_path(&canonical_path, &meta)? != node.identity {
        return Err("map node changed since the snapshot".into());
    }
    Ok(canonical_path)
}

#[tauri::command]
fn start_tree_scan(
    state: tauri::State<'_, AppState>,
    root: String,
    max_depth: Option<usize>,
    min_size: Option<u64>,
) -> Result<TreeJobStatus, String> {
    let home = state.home.clone();
    let canonical = resolve_map_root(&root, &home)?;
    let id = format!(
        "tree-job-{}",
        state.next_job.fetch_add(1, Ordering::Relaxed)
    );
    let cancel = Arc::new(AtomicBool::new(false));
    let initial = TreeJobStatus {
        id: id.clone(),
        phase: "running".into(),
        visited_nodes: 0,
        scanned_bytes: 0,
        current_folder: None,
        message: "Building disk map".into(),
        snapshot: None,
        error: None,
    };
    state
        .tree_jobs
        .lock()
        .map_err(|_| "job state unavailable")?
        .insert(
            id.clone(),
            TreeJobInternal {
                status: initial.clone(),
                cancel: cancel.clone(),
            },
        );
    let jobs = state.tree_jobs.clone();
    let map_snapshots = state.map_snapshots.clone();
    std::thread::spawn(move || {
        let progress_jobs = jobs.clone();
        let progress_id = id.clone();
        let mut stats = TreeTraversalStats::default();
        let result = build_node_with_progress(
            &canonical,
            0,
            max_depth.unwrap_or(6),
            min_size.unwrap_or(20 * 1024 * 1024),
            &cancel,
            &mut stats,
            &mut |update| {
                if let Ok(mut jobs) = progress_jobs.lock() {
                    if let Some(job) = jobs.get_mut(&progress_id) {
                        if job.status.phase == "running" {
                            job.status.visited_nodes = update.visited_nodes;
                            job.status.scanned_bytes = update.scanned_bytes;
                            job.status.current_folder = update.current_folder.clone();
                            job.status.message = match update.current_folder {
                                Some(folder) => {
                                    format!("Scanning {folder} ({} items)", update.visited_nodes)
                                }
                                None => {
                                    format!("Indexed {} filesystem nodes", update.visited_nodes)
                                }
                            };
                        }
                    }
                }
            },
        );
        // Snapshot materialization touches the filesystem; never perform it
        // while status/cancel callers are waiting on the jobs mutex.
        let mut inserted_snapshot_id = None;
        let result = match result {
            Ok(tree) if !cancel.load(Ordering::Relaxed) => {
                let snapshot_id = format!("map-snapshot-{id}");
                match create_map_snapshot_with_cancel(
                    tree,
                    &home,
                    &canonical,
                    snapshot_id.clone(),
                    stats,
                    &cancel,
                ) {
                    Ok((snapshot, internal)) => match map_snapshots.lock() {
                        Ok(mut snapshots) => {
                            if cancel.load(Ordering::Relaxed) {
                                Err("tree scan cancelled".into())
                            } else {
                                snapshots.insert(snapshot_id.clone(), internal);
                                inserted_snapshot_id = Some(snapshot_id);
                                Ok(snapshot)
                            }
                        }
                        Err(_) => Err("map snapshot state unavailable".into()),
                    },
                    Err(error) => Err(error),
                }
            }
            Ok(_) => Err("tree scan cancelled".into()),
            Err(_) if cancel.load(Ordering::Relaxed) => Err("tree scan cancelled".into()),
            Err(error) => Err(error),
        };
        let mut orphan_snapshot_id = None;
        let mut completed_snapshot = None;
        if let Ok(mut jobs) = jobs.lock() {
            if let Some(job) = jobs.get_mut(&id) {
                let result =
                    if job.cancel.load(Ordering::Relaxed) || job.status.phase == "cancelling" {
                        orphan_snapshot_id = inserted_snapshot_id.take();
                        Err("tree scan cancelled".into())
                    } else {
                        result
                    };
                match result {
                    Ok(snapshot) => {
                        job.status.phase = "completed".into();
                        job.status.current_folder = None;
                        job.status.message =
                            format!("Indexed {} filesystem nodes", job.status.visited_nodes);
                        completed_snapshot = Some(snapshot.clone());
                        job.status.snapshot = Some(snapshot);
                    }
                    Err(error) if error == "tree scan cancelled" => {
                        job.status.phase = "cancelled".into();
                        job.status.current_folder = None;
                        job.status.message = "Disk map cancelled".into();
                    }
                    Err(error) => {
                        job.status.phase = "failed".into();
                        job.status.current_folder = None;
                        job.status.error = Some(error);
                        job.status.message = "Disk map failed".into();
                    }
                }
            }
        }
        if let Some(snapshot) = completed_snapshot {
            save_cached_map_snapshot(&home, &canonical, &snapshot);
        }
        if let Some(orphan_id) = orphan_snapshot_id {
            if let Ok(mut snapshots) = map_snapshots.lock() {
                snapshots.remove(&orphan_id);
            }
        }
    });
    Ok(initial)
}

#[tauri::command]
fn tree_job_status(state: tauri::State<'_, AppState>, id: String) -> Result<TreeJobStatus, String> {
    state
        .tree_jobs
        .lock()
        .map_err(|_| "job state unavailable")?
        .get(&id)
        .map(|job| job.status.clone())
        .ok_or("tree job not found".into())
}

#[tauri::command]
fn cancel_tree_scan(
    state: tauri::State<'_, AppState>,
    id: String,
) -> Result<TreeJobStatus, String> {
    let mut jobs = state
        .tree_jobs
        .lock()
        .map_err(|_| "job state unavailable")?;
    let job = jobs.get_mut(&id).ok_or("tree job not found")?;
    if job.status.phase == "running" {
        job.cancel.store(true, Ordering::Relaxed);
        job.status.phase = "cancelling".into();
        job.status.message = "Cancelling after the current directory".into();
    }
    Ok(job.status.clone())
}

fn reveal_path_in_os(path: &Path) -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("/usr/bin/open")
            .arg("-R")
            .arg(path)
            .status()
            .map_err(|error| format!("Finder could not be opened: {error}"))?;
        if !status.success() {
            return Err("Finder could not reveal the selected item".into());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let display = path.to_string_lossy();
        let trimmed = display.strip_prefix(r"\\?\").unwrap_or(&display);
        Command::new("explorer.exe")
            .arg(format!("/select,{trimmed}"))
            .spawn()
            .map_err(|error| format!("Explorer could not be opened: {error}"))?;
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = path;
        Err("File reveal is unavailable on this platform".into())
    }
}

#[tauri::command]
async fn reveal_candidate(
    state: tauri::State<'_, AppState>,
    snapshot_id: String,
    candidate_id: String,
) -> Result<(), String> {
    let home = state.home.clone();
    let engine = state.engine.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let path = {
            let guard = engine.lock().map_err(|_| "engine state unavailable")?;
            guard
                .snapshots
                .get(&snapshot_id)
                .and_then(|snapshot| snapshot.candidates.get(&candidate_id))
                .map(|candidate| candidate.canonical_path.clone())
                .ok_or("candidate is unavailable; rescan to reveal it")?
        };
        if !path.starts_with(&home) {
            return Err("path is outside HOME".into());
        }
        reveal_path_in_os(&path)
    })
    .await
    .map_err(|error| format!("reveal task failed: {error}"))?
}

#[tauri::command]
fn reveal_map_node(
    state: tauri::State<'_, AppState>,
    snapshot_id: String,
    node_id: String,
) -> Result<(), String> {
    let path = {
        let snapshots = state
            .map_snapshots
            .lock()
            .map_err(|_| "map snapshot state unavailable")?;
        resolve_map_node(&snapshots, &snapshot_id, &node_id)?
    };
    reveal_path_in_os(&path)
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum ExternalLinkKind {
    GithubRepository,
    GithubStar,
    BuyMeACoffee,
    TelegramChannel,
    BetaTestersChat,
}

#[derive(Serialize)]
struct ExternalLinkAvailability {
    kind: String,
    available: bool,
}

fn external_link_url(kind: ExternalLinkKind) -> Option<&'static str> {
    // Links are deliberately maintained here instead of accepting renderer-provided URLs.
    // This keeps external navigation constrained to the user-supplied allowlist.
    match kind {
        ExternalLinkKind::TelegramChannel => Some("https://t.me/insideverbes"),
        ExternalLinkKind::BetaTestersChat => Some("https://t.me/+pEqQ2UBbciAyZGYy"),
        ExternalLinkKind::GithubRepository | ExternalLinkKind::GithubStar => {
            Some("https://github.com/sukaslitno/deslop")
        }
        ExternalLinkKind::BuyMeACoffee => None,
    }
}

#[tauri::command]
fn external_link_availability() -> Vec<ExternalLinkAvailability> {
    [
        (ExternalLinkKind::GithubRepository, "github_repository"),
        (ExternalLinkKind::GithubStar, "github_star"),
        (ExternalLinkKind::BuyMeACoffee, "buy_me_a_coffee"),
        (ExternalLinkKind::TelegramChannel, "telegram_channel"),
        (ExternalLinkKind::BetaTestersChat, "beta_testers_chat"),
    ]
    .into_iter()
    .map(|(kind, name)| ExternalLinkAvailability {
        kind: name.into(),
        available: external_link_url(kind).is_some(),
    })
    .collect()
}

#[tauri::command]
async fn open_activity_monitor() -> Result<(), String> {
    tauri::async_runtime::spawn_blocking(|| {
        #[cfg(target_os = "macos")]
        {
            let status = Command::new("/usr/bin/open")
                .args(["-b", "com.apple.ActivityMonitor"])
                .status()
                .map_err(|error| format!("Activity Monitor could not be opened: {error}"))?;
            if !status.success() {
                return Err("Activity Monitor could not be opened".into());
            }
            Ok(())
        }
        #[cfg(target_os = "windows")]
        {
            Command::new("taskmgr.exe")
                .spawn()
                .map_err(|error| format!("Task Manager could not be opened: {error}"))?;
            Ok(())
        }
        #[cfg(not(any(target_os = "macos", target_os = "windows")))]
        {
            Err("Activity Monitor is not available on this platform".into())
        }
    })
    .await
    .map_err(|error| format!("Activity Monitor task failed: {error}"))?
}

#[tauri::command]
fn open_external_link(kind: ExternalLinkKind) -> Result<(), String> {
    let url = external_link_url(kind).ok_or("this link is not configured for this build")?;
    #[cfg(target_os = "macos")]
    {
        let status = Command::new("open")
            .arg(url)
            .status()
            .map_err(|error| format!("link could not be opened: {error}"))?;
        if !status.success() {
            return Err("link could not be opened".into());
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let status = Command::new("rundll32.exe")
            .arg("url.dll,FileProtocolHandler")
            .arg(url)
            .status()
            .map_err(|error| format!("link could not be opened: {error}"))?;
        if !status.success() {
            return Err("link could not be opened".into());
        }
        Ok(())
    }
    #[cfg(not(any(target_os = "macos", windows)))]
    {
        let _ = url;
        Err("external links are available only on macOS".into())
    }
}

#[derive(Serialize)]
struct AppInfo {
    name: String,
    version: String,
    build: String,
    license: String,
}

#[derive(Clone, Copy, Debug, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum MonetizationMode {
    OpenPreview,
    Enforced,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum AccessClass {
    CoreFree,
    PlannedPaid,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum FeatureAvailability {
    Available,
    Experimental,
    Unavailable,
}

#[derive(Clone, Copy, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum FeatureId {
    Scan,
    Cleanup,
    DiskMap,
    FolderScan,
    FinderReveal,
    BasicHistory,
    Automation,
    DuplicateFinder,
    AppUninstaller,
    StorageTrends,
}

#[derive(Serialize)]
struct FeatureCapability {
    feature_id: FeatureId,
    access_class: AccessClass,
    availability: FeatureAvailability,
    entitlement: String,
}

#[derive(Serialize)]
struct EntitlementResponse {
    mode: MonetizationMode,
    features: Vec<FeatureCapability>,
}

trait EntitlementService {
    fn entitlement(&self, feature: FeatureId, mode: MonetizationMode) -> &'static str;
}

struct DefaultEntitlementService;

impl EntitlementService for DefaultEntitlementService {
    fn entitlement(&self, feature: FeatureId, mode: MonetizationMode) -> &'static str {
        if mode == MonetizationMode::OpenPreview
            || feature_access_class(feature) == AccessClass::CoreFree
        {
            "free"
        } else {
            // There is no LicenseProvider yet.  Future paid features are only
            // eligible for enforcement after one exists; core never is.
            "unavailable"
        }
    }
}

fn feature_access_class(feature: FeatureId) -> AccessClass {
    match feature {
        FeatureId::Scan
        | FeatureId::Cleanup
        | FeatureId::DiskMap
        | FeatureId::FolderScan
        | FeatureId::FinderReveal
        | FeatureId::BasicHistory => AccessClass::CoreFree,
        FeatureId::Automation
        | FeatureId::DuplicateFinder
        | FeatureId::AppUninstaller
        | FeatureId::StorageTrends => AccessClass::PlannedPaid,
    }
}

fn feature_availability(feature: FeatureId) -> FeatureAvailability {
    match feature {
        FeatureId::Scan
        | FeatureId::Cleanup
        | FeatureId::DiskMap
        | FeatureId::FolderScan
        | FeatureId::FinderReveal
        | FeatureId::BasicHistory => FeatureAvailability::Available,
        FeatureId::Automation => FeatureAvailability::Experimental,
        _ => FeatureAvailability::Unavailable,
    }
}

fn monetization_mode_from(value: Option<&str>) -> MonetizationMode {
    match value {
        Some("enforced") => MonetizationMode::Enforced,
        _ => MonetizationMode::OpenPreview,
    }
}

fn entitlement_response(mode: MonetizationMode) -> EntitlementResponse {
    let service = DefaultEntitlementService;
    let features = [
        FeatureId::Scan,
        FeatureId::Cleanup,
        FeatureId::DiskMap,
        FeatureId::FolderScan,
        FeatureId::FinderReveal,
        FeatureId::BasicHistory,
        FeatureId::Automation,
        FeatureId::DuplicateFinder,
        FeatureId::AppUninstaller,
        FeatureId::StorageTrends,
    ]
    .into_iter()
    .map(|feature_id| FeatureCapability {
        feature_id,
        access_class: feature_access_class(feature_id),
        availability: feature_availability(feature_id),
        entitlement: service.entitlement(feature_id, mode).into(),
    })
    .collect();
    EntitlementResponse { mode, features }
}

#[tauri::command]
fn entitlements() -> EntitlementResponse {
    entitlement_response(monetization_mode_from(option_env!(
        "DESLOP_MONETIZATION_MODE"
    )))
}

#[tauri::command]
fn app_info() -> AppInfo {
    AppInfo {
        name: "Deslop".into(),
        version: env!("CARGO_PKG_VERSION").into(),
        build: option_env!("DESLOP_BUILD").unwrap_or("local").into(),
        license: "MIT".into(),
    }
}

// GrandPerspective import: stream gzip/XML and reject intentionally oversized
// or malformed input before it can consume unbounded memory.
#[cfg(test)]
const MAX_GPSCAN_NODES: usize = 250_000;
#[cfg(test)]
const MAX_GPSCAN_DEPTH: usize = 128;

#[cfg(test)]
struct LimitedReader<R> {
    inner: R,
    read: u64,
    limit: u64,
}
#[cfg(test)]
impl<R: std::io::Read> std::io::Read for LimitedReader<R> {
    fn read(&mut self, buffer: &mut [u8]) -> std::io::Result<usize> {
        let read = self.inner.read(buffer)?;
        self.read += read as u64;
        if self.read > self.limit {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "decompressed .gpscan exceeds 512 MiB limit",
            ));
        }
        Ok(read)
    }
}

#[cfg(test)]
fn xml_attribute(
    start: &quick_xml::events::BytesStart<'_>,
    key: &[u8],
    decoder: quick_xml::encoding::Decoder,
) -> Result<Option<String>, String> {
    for attribute in start.attributes().with_checks(false) {
        let attribute = attribute.map_err(|e| format!("invalid XML attribute: {e}"))?;
        if attribute.key.as_ref() == key {
            return attribute
                .decode_and_unescape_value(decoder)
                .map(|value| Some(value.into_owned()))
                .map_err(|e| format!("invalid XML value: {e}"));
        }
    }
    Ok(None)
}

#[cfg(test)]
fn parse_gpscan_stream<R: std::io::BufRead>(reader: R) -> Result<TreeNode, String> {
    use quick_xml::events::Event;
    let mut reader = quick_xml::Reader::from_reader(reader);
    reader.config_mut().trim_text(true);
    let mut buffer = Vec::new();
    let mut stack = Vec::<TreeNode>::new();
    let mut root = None;
    let mut nodes = 0usize;
    loop {
        match reader
            .read_event_into(&mut buffer)
            .map_err(|e| format!("malformed .gpscan XML: {e}"))?
        {
            Event::Start(start) if start.name().as_ref() == b"Folder" => {
                if stack.len() >= MAX_GPSCAN_DEPTH {
                    return Err(".gpscan folder depth exceeds limit".into());
                }
                nodes += 1;
                if nodes > MAX_GPSCAN_NODES {
                    return Err(".gpscan node count exceeds limit".into());
                }
                let name = xml_attribute(&start, b"name", reader.decoder())?.unwrap_or_default();
                let parent = stack
                    .last()
                    .map(|node| node.path.clone())
                    .unwrap_or_default();
                let path = if parent.is_empty() {
                    name.clone()
                } else {
                    format!("{parent}/{name}")
                };
                stack.push(TreeNode {
                    id: String::new(),
                    name,
                    path,
                    size: 0,
                    is_dir: true,
                    can_reveal: false,
                    cleanup_rule_id: None,
                    children: vec![],
                });
            }
            Event::End(end) if end.name().as_ref() == b"Folder" => {
                let Some(mut node) = stack.pop() else {
                    return Err("unbalanced Folder tag".into());
                };
                node.size = node.children.iter().map(|child| child.size).sum();
                if let Some(parent) = stack.last_mut() {
                    parent.children.push(node);
                } else if root.is_none() {
                    root = Some(node);
                } else {
                    return Err("multiple folder roots".into());
                }
            }
            Event::Start(start) | Event::Empty(start) if start.name().as_ref() == b"File" => {
                nodes += 1;
                if nodes > MAX_GPSCAN_NODES {
                    return Err(".gpscan node count exceeds limit".into());
                }
                if let Some(parent) = stack.last_mut() {
                    let name =
                        xml_attribute(&start, b"name", reader.decoder())?.unwrap_or_default();
                    let size = xml_attribute(&start, b"size", reader.decoder())?
                        .and_then(|value| value.parse().ok())
                        .unwrap_or(0);
                    parent.children.push(TreeNode {
                        id: String::new(),
                        path: format!("{}/{}", parent.path, name),
                        name,
                        size,
                        is_dir: false,
                        can_reveal: false,
                        cleanup_rule_id: None,
                        children: vec![],
                    });
                }
            }
            Event::Eof => break,
            _ => {}
        }
        buffer.clear();
    }
    if !stack.is_empty() {
        return Err("unclosed Folder tag".into());
    }
    root.ok_or_else(|| "no folder data found in scan file".into())
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let home = match canonical_home() {
        Ok(home) => home,
        Err(error) => {
            // Do not substitute cwd, `/`, or an unvalidated environment path.
            // Startup remains fail-closed instead of panicking before Tauri.
            eprintln!("Deslop startup disabled: {error}");
            return;
        }
    };
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(AppState {
            engine: Arc::new(Mutex::new(EngineState::new(home.clone()))),
            clean_lock: Arc::new(Mutex::new(())),
            home,
            scan_jobs: Arc::new(Mutex::new(BTreeMap::new())),
            tree_jobs: Arc::new(Mutex::new(BTreeMap::new())),
            map_snapshots: Arc::new(Mutex::new(BTreeMap::new())),
            active_run_id: Arc::new(Mutex::new(None)),
            next_job: Arc::new(AtomicU64::new(1)),
        })
        .invoke_handler(tauri::generate_handler![
            default_roots,
            disk_info,
            full_disk_access_status,
            scan,
            start_scan,
            scan_job_status,
            cancel_scan,
            preflight,
            recheck_preflight,
            clean,
            run_history,
            cleanup_exclusions,
            add_cleanup_exclusion,
            remove_cleanup_exclusion,
            get_preferences,
            update_preferences,
            reset_preferences,
            start_tree_scan,
            tree_job_status,
            cancel_tree_scan,
            cached_map_snapshot,
            reveal_candidate,
            reveal_map_node,
            external_link_availability,
            open_external_link,
            open_activity_monitor,
            entitlements,
            app_info,
            home_dir
        ])
        .run(tauri::generate_context!())
        .expect("error while running Deslop");
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU64, Ordering};
    use std::time::{SystemTime, UNIX_EPOCH};
    static TEST_COUNTER: AtomicU64 = AtomicU64::new(1);
    fn fixture() -> PathBuf {
        let path = std::env::temp_dir().join(format!(
            "deslop-test-{}-{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
            TEST_COUNTER.fetch_add(1, Ordering::Relaxed)
        ));
        fs::create_dir_all(&path).unwrap();
        path
    }
    fn engine(home: &Path) -> EngineState {
        EngineState::new(home.canonicalize().unwrap())
    }
    fn fixture_candidate(path: PathBuf, rule_id: &str) -> CandidateInternal {
        let (canonical_path, meta) = safe_metadata(&path).unwrap();
        let identity = file_identity_from_path(&canonical_path, &meta).unwrap();
        CandidateInternal {
            id: format!("fixture-{rule_id}"),
            snapshot_id: "fixture-snapshot".into(),
            rule_id: rule_id.into(),
            owner: rule_for_id(rule_id)
                .map(|rule| rule.owner)
                .unwrap_or("fixture")
                .into(),
            tier: Tier::Green,
            action: ActionMethod::Delete,
            required_probe: ProbeRequirement::None,
            native_tool: None,
            project_root: None,
            project_git_root: None,
            project_artifact: None,
            canonical_path,
            identity,
            size: 0,
            size_known: true,
            reason: "fixture".into(),
            scope: "fixture".into(),
            restore: None,
            policy_fingerprint: POLICY_FINGERPRINT.into(),
        }
    }

    struct FakeProbe {
        owner: ProbeState,
        sqlite: ProbeState,
    }

    impl FakeProbe {
        fn idle() -> Self {
            Self {
                owner: ProbeState::Idle,
                sqlite: ProbeState::Idle,
            }
        }
    }

    impl SafetyProbe for FakeProbe {
        fn owner_state(&self, _owner: &str) -> ProbeState {
            self.owner.clone()
        }
        fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
            self.sqlite.clone()
        }
    }

    fn snapshot_with_candidate(
        state: &mut EngineState,
        mut candidate: CandidateInternal,
    ) -> String {
        let snapshot_id = "fixture-snapshot".to_string();
        candidate.snapshot_id = snapshot_id.clone();
        let candidate_id = candidate.id.clone();
        let mut candidates = BTreeMap::new();
        candidates.insert(candidate_id, candidate);
        state
            .snapshots
            .insert(snapshot_id.clone(), SnapshotInternal { candidates });
        snapshot_id
    }
    #[test]
    fn protected_fragments_match_real_absolute_paths() {
        let home = Path::new("/Users/tester");
        assert!(is_protected(&home.join(".claude/projects")));
        assert!(is_protected(&home.join(".claude/projects/deep/nested")));
        assert!(is_protected(&home.join(".claude/todos")));
        assert!(is_protected(&home.join(".claude/file-history")));
        assert!(is_protected(&home.join(".codex/sessions")));
        assert!(is_protected(&home.join(".codex/sessions/deep/nested")));
        assert!(!is_protected(&home.join(".claude/logs")));
        assert!(!is_protected(&home.join(".claude-backup/projects")));
        assert!(!is_protected(&home.join(".claude/projects-backup")));
        assert!(!is_protected(&home.join(".codex/sessions-backup")));
    }
    #[test]
    fn home_fails_closed_when_unavailable() {
        assert!(canonical_home_from(None).is_err());
    }
    #[test]
    fn preferences_persist_validate_and_reset_only_in_temp_home() {
        let home = fixture();
        let mut preferences = default_preferences();
        preferences.locale = SupportedLocale::Ru;
        preferences.appearance = Appearance::Dark;
        preferences.safe_candidate_selection = SafeCandidateSelection::Manual;
        preferences.size_units = SizeUnits::Decimal;
        let map_folder = home.join("map-folder");
        fs::create_dir_all(&map_folder).unwrap();
        preferences.remember_last_map_folder = true;
        preferences.last_map_folder =
            Some(validated_map_folder(&map_folder.display().to_string()).unwrap());
        persist_preferences(&home, &preferences).unwrap();
        let loaded = load_preferences(&home);
        assert!(loaded.has_persisted_preferences);
        assert_eq!(loaded.preferences.locale, SupportedLocale::Ru);
        assert_eq!(loaded.preferences.appearance, Appearance::Dark);
        assert_eq!(loaded.preferences.size_units, SizeUnits::Decimal);
        assert!(loaded.preferences.last_map_folder.is_some());
        fs::write(preferences_path(&home), b"not json").unwrap();
        assert!(!load_preferences(&home).has_persisted_preferences);
        assert!(validated_map_folder(&home.join("missing").display().to_string()).is_err());
        fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn roots_are_canonical_deduped_and_nested_roots_removed() {
        let home = fixture();
        let inner = home.join("Documents/VIBE BUILD");
        fs::create_dir_all(&inner).unwrap();
        let (roots, skipped) = canonical_roots(
            &[
                home.join("Documents").display().to_string(),
                inner.display().to_string(),
                "/".into(),
            ],
            &home.canonicalize().unwrap(),
        );
        assert_eq!(roots.len(), 1);
        assert_eq!(roots[0], home.join("Documents").canonicalize().unwrap());
        assert_eq!(skipped.len(), 1);
        fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn generic_build_folder_is_never_a_candidate() {
        let home = fixture();
        let project = home.join("Documents/project/build");
        fs::create_dir_all(&project).unwrap();
        fs::write(project.join("important.txt"), b"keep").unwrap();
        let mut state = engine(&home);
        let scan = scan_snapshot(
            &mut state,
            &[home.join("Documents").display().to_string()],
            None,
        );
        assert!(scan
            .categories
            .iter()
            .flat_map(|category| &category.entries)
            .all(|entry| entry.path != project.canonicalize().unwrap().display().to_string()));
        assert!(project.exists());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn admission_blocks_busy_or_unknown_candidates_without_blocking_other_entries() {
        let home = fixture();
        let busy_path = home.join("busy-cache");
        let idle_path = home.join("idle-cache");
        fs::write(&busy_path, b"busy").unwrap();
        fs::write(&idle_path, b"idle").unwrap();
        let mut state = engine(&home);
        let mut busy = fixture_candidate(busy_path, "editors");
        busy.id = "busy".into();
        busy.owner = "Cursor".into();
        busy.required_probe = ProbeRequirement::Owner;
        let mut idle = fixture_candidate(idle_path, "editors");
        idle.id = "idle".into();
        idle.owner = "Code".into();
        idle.required_probe = ProbeRequirement::Owner;
        let snapshot_id = "fixture-snapshot".to_string();
        busy.snapshot_id = snapshot_id.clone();
        idle.snapshot_id = snapshot_id.clone();
        let mut candidates = BTreeMap::new();
        candidates.insert(busy.id.clone(), busy);
        candidates.insert(idle.id.clone(), idle);
        state
            .snapshots
            .insert(snapshot_id.clone(), SnapshotInternal { candidates });
        let probe = FakeProbe {
            owner: ProbeState::Busy(vec!["Cursor".into()]),
            sqlite: ProbeState::Idle,
        };
        let preflight = create_preflight_with_probe(
            &mut state,
            snapshot_id,
            vec!["busy".into(), "idle".into()],
            &probe,
        )
        .unwrap();
        assert!(preflight.entries.is_empty());
        assert_eq!(preflight.blocked_entries.len(), 2);
        assert!(preflight
            .blocked_entries
            .iter()
            .all(|entry| entry.state == "busy"));
        let unknown = FakeProbe {
            owner: ProbeState::Unknown {
                reason_code: "process_probe_timeout",
                detail: "timed out".into(),
            },
            sqlite: ProbeState::Idle,
        };
        let snapshot_id = "fixture-unknown".to_string();
        let mut candidate = fixture_candidate(home.join("idle-cache"), "editors");
        candidate.snapshot_id = snapshot_id.clone();
        candidate.owner = "Code".into();
        candidate.required_probe = ProbeRequirement::Owner;
        let id = candidate.id.clone();
        state.snapshots.insert(
            snapshot_id.clone(),
            SnapshotInternal {
                candidates: BTreeMap::from([(id.clone(), candidate)]),
            },
        );
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &unknown).unwrap();
        assert!(preflight.entries.is_empty());
        assert_eq!(preflight.blocked_entries[0].state, "unknown");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn candidate_becoming_busy_after_preflight_is_skipped_before_effect() {
        let home = fixture();
        let path = home.join("cache");
        fs::write(&path, b"data").unwrap();
        let mut state = engine(&home);
        let mut candidate = fixture_candidate(path.clone(), "editors");
        candidate.owner = "Cursor".into();
        candidate.required_probe = ProbeRequirement::Owner;
        candidate.size = 12_288;
        candidate.size_known = true;
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .unwrap();
        let busy = FakeProbe {
            owner: ProbeState::Busy(vec!["Cursor Helper".into()]),
            sqlite: ProbeState::Idle,
        };
        let result = clean_engine_with_probe(&mut state, preflight.id, false, &busy).unwrap();
        assert!(result.deleted.is_empty());
        assert_eq!(result.skipped.len(), 1);
        assert_eq!(result.outcomes[0].status, "skipped");
        assert_eq!(result.outcomes[0].reason_code, "owner_running");
        assert_eq!(result.outcomes[0].owner, "Cursor");
        assert_eq!(result.outcomes[0].remaining, 12_288);
        assert_eq!(result.outcomes[0].measurement, "scanEstimate");
        assert!(path.exists());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn replacement_after_measurement_boundary_is_not_deleted() {
        struct ReplacingProbe {
            path: PathBuf,
            calls: std::sync::atomic::AtomicUsize,
        }
        impl SafetyProbe for ReplacingProbe {
            fn owner_state(&self, _owner: &str) -> ProbeState {
                if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    fs::remove_file(&self.path).unwrap();
                    fs::write(&self.path, b"replacement").unwrap();
                }
                ProbeState::Idle
            }
            fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
                ProbeState::Idle
            }
        }
        let home = fixture();
        let path = home.join("cache");
        fs::write(&path, b"original").unwrap();
        let mut state = engine(&home);
        let mut candidate = fixture_candidate(path.clone(), "editors");
        candidate.owner = "Cursor".into();
        candidate.required_probe = ProbeRequirement::Owner;
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .unwrap();
        let result = clean_engine_with_probe(
            &mut state,
            preflight.id,
            false,
            &ReplacingProbe {
                path: path.clone(),
                calls: std::sync::atomic::AtomicUsize::new(0),
            },
        )
        .unwrap();
        assert!(result.deleted.is_empty());
        assert_eq!(fs::read(&path).unwrap(), b"replacement");
        assert_eq!(result.outcomes[0].status, "skipped");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn preflight_is_single_use_even_when_no_effect_is_repeated() {
        let home = fixture();
        let path = home.join("cache");
        fs::write(&path, b"data").unwrap();
        let mut state = engine(&home);
        let candidate = fixture_candidate(path.clone(), "pkg");
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .unwrap();
        let result =
            clean_engine_with_probe(&mut state, preflight.id.clone(), false, &FakeProbe::idle())
                .unwrap();
        assert_eq!(result.deleted.len(), 1);
        assert!(
            clean_engine_with_probe(&mut state, preflight.id, false, &FakeProbe::idle()).is_err()
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn sqlite_families_require_the_main_database_and_include_wal_shm() {
        let root = fixture();
        fs::write(root.join("old.db-shm"), b"old").unwrap();
        assert!(sqlite_families(&root).is_empty());
        fs::write(root.join("active.sqlite"), b"db").unwrap();
        fs::write(root.join("active.sqlite-wal"), b"wal").unwrap();
        fs::write(root.join("active.sqlite-shm"), b"shm").unwrap();
        let families = sqlite_families(&root);
        assert_eq!(families.len(), 1);
        assert_eq!(families[0].len(), 3);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn exclusion_child_protects_parent_and_revision_invalidates_preflight() {
        let home = fixture();
        let parent = home.join("cache");
        let child = parent.join("keep");
        fs::create_dir_all(&child).unwrap();
        fs::write(parent.join("removable"), b"data").unwrap();
        let mut state = engine(&home);
        let candidate = fixture_candidate(parent.clone(), "pkg");
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate.clone());
        state.exclusions.entries.push(CleanupExclusion {
            id: "child".into(),
            rule_id: "pkg".into(),
            owner: candidate.owner.clone(),
            path: child.canonicalize().unwrap().to_string_lossy().to_string(),
            created_at: current_unix_seconds(),
        });
        assert!(is_excluded(&candidate, &state.exclusions));
        state.exclusions.entries.clear();
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .unwrap();
        state.exclusions.revision = state.exclusions.revision.saturating_add(1);
        assert!(
            clean_engine_with_probe(&mut state, preflight.id, false, &FakeProbe::idle()).is_err()
        );
        assert!(parent.exists());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn interrupted_run_is_reported_as_unknown_not_completed() {
        let home = fixture();
        let record = RunRecord {
            id: "run-interrupted".into(),
            schema_version: RUN_SCHEMA_VERSION,
            policy_fingerprint: POLICY_FINGERPRINT.into(),
            started_at: current_unix_seconds(),
            completed_at: 0,
            status: "running".into(),
            freed: 0,
            freed_size_unknown: false,
            deleted: 0,
            completed: 0,
            skipped: 0,
            errors: 0,
            outcomes: Vec::new(),
            free_space_before: None,
            free_space_after: None,
            free_space_delta: None,
            actions: vec![RunAction {
                candidate_id: "candidate".into(),
                path: "/fixture".into(),
                method: "delete".into(),
                status: "intended".into(),
                detail: "pending".into(),
                updated_at: current_unix_seconds(),
            }],
        };
        persist_run_record(&home, &record).unwrap();
        let history = load_run_history(&home);
        assert_eq!(history[0].status, "interrupted");
        assert_eq!(history[0].actions[0].status, "unknown");
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn project_artifacts_require_selected_git_context_and_recent_activity_is_review_only() {
        let home = fixture();
        let project = home.join("project");
        let artifact = project.join("node_modules");
        fs::create_dir_all(&artifact).unwrap();
        fs::write(
            project.join("package.json"),
            br#"{"dependencies":{"next":"1.0.0"}}"#,
        )
        .unwrap();
        fs::write(artifact.join("recent-output"), b"new").unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .arg(&project)
            .status()
            .unwrap()
            .success());
        let state = engine(&home);
        let mut candidates = BTreeMap::new();
        let mut skipped = Vec::new();
        let cancelled = AtomicBool::new(false);
        add_project_artifact_candidates(
            &state,
            "project-snapshot",
            &[project.canonicalize().unwrap()],
            &mut candidates,
            &mut skipped,
            &cancelled,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = candidates.values().next().unwrap();
        assert_eq!(
            candidate.project_artifact,
            Some(ProjectArtifactKind::NodeModules)
        );
        assert_eq!(candidate.tier, Tier::Yellow);
        assert!(validate_project_artifact(candidate, &state.home).is_ok());
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn project_artifact_rejects_tracked_files_and_nested_repositories() {
        let home = fixture();
        let project = home.join("project");
        let artifact = project.join("target");
        fs::create_dir_all(&artifact).unwrap();
        fs::write(
            project.join("Cargo.toml"),
            "[package]\nname='fixture'\nversion='0.1.0'\n",
        )
        .unwrap();
        fs::write(artifact.join("tracked"), b"keep").unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .arg(&project)
            .status()
            .unwrap()
            .success());
        assert!(Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["add", "--", "target/tracked"])
            .status()
            .unwrap()
            .success());
        let cancelled = AtomicBool::new(false);
        let canon_home = home.canonicalize().unwrap();
        let canon_project = project.canonicalize().unwrap();
        let canon_artifact = artifact.canonicalize().unwrap();
        assert!(inspect_project_artifact(
            Some(&canon_project),
            &canon_artifact,
            &canon_home,
            &cancelled,
        )
        .is_err());
        assert!(Command::new("git")
            .arg("-C")
            .arg(&project)
            .args(["reset", "-q"])
            .status()
            .unwrap()
            .success());
        fs::remove_file(artifact.join("tracked")).unwrap();
        fs::create_dir_all(artifact.join("nested/.git")).unwrap();
        assert!(inspect_project_artifact(
            Some(&canon_project),
            &canon_artifact,
            &canon_home,
            &cancelled,
        )
        .is_err());
        fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn snapshot_rejects_renderer_tampering_and_only_deletes_selected_candidate() {
        let home = fixture();
        #[cfg(windows)]
        let safe = home.join("AppData/Local/npm-cache");
        #[cfg(not(windows))]
        let safe = home.join(".npm/_cacache");
        let protected = home.join(".codex/sessions/keep");
        fs::create_dir_all(&safe).unwrap();
        fs::write(safe.join("cache"), b"cache").unwrap();
        fs::create_dir_all(&protected).unwrap();
        fs::write(protected.join("session"), b"keep").unwrap();
        let mut state = engine(&home);
        let scan = scan_snapshot(&mut state, &[], Some(vec!["pkg".into()]));
        let id = scan.categories[0].entries[0].id.clone();
        assert!(
            create_preflight(&mut state, scan.id.clone(), vec!["renderer-path".into()]).is_err()
        );
        let preflight =
            create_preflight_with_probe(&mut state, scan.id.clone(), vec![id], &FakeProbe::idle())
                .unwrap();
        let result =
            clean_engine_with_probe(&mut state, preflight.id, false, &FakeProbe::idle()).unwrap();
        assert_eq!(result.deleted.len(), 1);
        assert!(result.run_id.is_some());
        assert_eq!(load_run_history(&home).len(), 1);
        assert!(protected.exists());
        fs::remove_dir_all(home).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn symlink_candidate_is_rejected() {
        let home = fixture();
        let external = fixture();
        let link = home.join(".npm/_cacache");
        fs::create_dir_all(link.parent().unwrap()).unwrap();
        std::os::unix::fs::symlink(&external, &link).unwrap();
        let mut state = engine(&home);
        let scan = scan_snapshot(&mut state, &[], Some(vec!["pkg".into()]));
        assert!(scan.categories.is_empty());
        assert!(external.exists());
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(external).unwrap();
    }
    fn test_expected_disk_bytes(path: &Path) -> u64 {
        entry_disk_bytes(&fs::symlink_metadata(path).unwrap())
    }
    #[test]
    fn cancelled_scan_creates_no_snapshot() {
        let home = fixture();
        fs::create_dir_all(home.join(".npm/_cacache")).unwrap();
        let mut state = engine(&home);
        let cancelled = AtomicBool::new(true);
        let outcome = scan_snapshot_with_progress(
            &mut state,
            &[],
            Some(vec!["pkg".into()]),
            &cancelled,
            |_| {},
        );
        assert!(outcome.is_err());
        assert!(state.snapshots.is_empty());
        fs::remove_dir_all(home).unwrap();
    }
    #[test]
    fn disk_tree_uses_temp_fixture_and_can_cancel() {
        let root = fixture();
        fs::create_dir_all(root.join("a/b")).unwrap();
        let data = root.join("a/b/data");
        fs::write(&data, b"12345").unwrap();
        let cancel = AtomicBool::new(false);
        let tree = build_node_with_progress(
            &root,
            0,
            1,
            0,
            &cancel,
            &mut TreeTraversalStats::default(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(tree.size, test_expected_disk_bytes(&data));
        cancel.store(true, Ordering::Relaxed);
        assert!(build_node_with_progress(
            &root,
            0,
            1,
            0,
            &cancel,
            &mut TreeTraversalStats::default(),
            &mut |_| {},
        )
        .is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn measurement_timeout_terminates_the_child_process() {
        let mut command = Command::new("sh");
        command.arg("-c").arg("sleep 1");
        assert!(matches!(
            output_with_timeout(&mut command, Duration::from_millis(20)),
            Err(MeasurementCommandError::TimedOut)
        ));
    }
    #[cfg(unix)]
    #[test]
    fn disk_tree_keeps_readable_siblings_when_a_child_is_unavailable() {
        use std::os::unix::fs::PermissionsExt;

        let root = fixture();
        fs::write(root.join("available"), b"12345").unwrap();
        let blocked = root.join("blocked");
        fs::create_dir_all(&blocked).unwrap();
        fs::write(blocked.join("hidden"), b"12345").unwrap();
        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o000)).unwrap();

        let cancel = AtomicBool::new(false);
        let mut stats = TreeTraversalStats::default();
        let tree =
            build_node_with_progress(&root, 0, 4, 0, &cancel, &mut stats, &mut |_| {}).unwrap();
        assert_eq!(tree.size, test_expected_disk_bytes(&root.join("available")));
        assert!(stats.skipped_nodes > 0);

        fs::set_permissions(&blocked, fs::Permissions::from_mode(0o755)).unwrap();
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn disk_tree_depth_limit_uses_an_iterative_size_walk() {
        let root = fixture();
        let mut current = root.clone();
        for _ in 0..300 {
            current = current.join("d");
            fs::create_dir_all(&current).unwrap();
        }
        let payload = current.join("payload");
        fs::write(&payload, b"123").unwrap();
        let cancel = AtomicBool::new(false);
        let tree = build_node_with_progress(
            &root,
            0,
            2,
            0,
            &cancel,
            &mut TreeTraversalStats::default(),
            &mut |_| {},
        )
        .unwrap();
        assert_eq!(tree.size, test_expected_disk_bytes(&payload));
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn aggregate_map_nodes_are_selectable_but_never_revealable() {
        let root = fixture();
        let one = root.join("one");
        let two = root.join("two");
        fs::write(&one, [1u8; 4096]).unwrap();
        fs::write(&two, [2u8; 4096]).unwrap();
        let min_size = test_expected_disk_bytes(&one).max(test_expected_disk_bytes(&two)) + 1;
        let cancel = AtomicBool::new(false);
        let tree = build_node_with_progress(
            &root,
            0,
            2,
            min_size,
            &cancel,
            &mut TreeTraversalStats::default(),
            &mut |_| {},
        )
        .unwrap();
        let canonical = root.canonicalize().unwrap();
        let (snapshot, internal) = create_map_snapshot(
            tree,
            &canonical,
            &canonical,
            "map-snapshot-aggregate".into(),
            TreeTraversalStats::default(),
        );
        let aggregate = &snapshot.root.children[0];
        assert!(!aggregate.id.is_empty());
        assert!(!aggregate.can_reveal);
        let mut snapshots = BTreeMap::new();
        snapshots.insert(snapshot.id.clone(), internal);
        assert!(resolve_map_node(&snapshots, &snapshot.id, &aggregate.id).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn breakdown_uses_exact_rule_categories_and_dedupes_overlap_hardlinks_and_symlinks() {
        let home = fixture();
        let cache = home.join("Library/Caches/exact-cache");
        let nested = cache.join("nested");
        let outside = fixture();
        fs::create_dir_all(&nested).unwrap();
        fs::write(cache.join("payload"), b"1234567").unwrap();
        fs::hard_link(cache.join("payload"), cache.join("payload-hardlink")).unwrap();
        fs::write(nested.join("nested-payload"), b"12345").unwrap();
        fs::write(outside.join("outside-payload"), b"123456789").unwrap();
        std::os::unix::fs::symlink(outside.join("outside-payload"), cache.join("outside-link"))
            .unwrap();
        let mut candidates = BTreeMap::new();
        candidates.insert("parent".into(), fixture_candidate(cache.clone(), "pkg"));
        candidates.insert(
            "nested".into(),
            fixture_candidate(nested.clone(), "editors"),
        );
        let canonical_home = home.canonicalize().unwrap();
        let measurement_partial =
            assign_candidate_measurements(&mut candidates, &AtomicBool::new(false)).unwrap();
        let breakdown = cleanup_breakdown_snapshot(
            "fixture-snapshot",
            &canonical_home,
            &candidates,
            &[],
            measurement_partial,
        );
        assert_eq!(
            breakdown.measurement_kind,
            if cfg!(unix) {
                "allocated"
            } else {
                "logicalFallback"
            }
        );
        assert!(!breakdown.is_partial);
        assert_eq!(breakdown.categories.len(), 1);
        assert_eq!(
            breakdown.categories[0].category_id,
            CleanupCategoryId::PackageCaches
        );
        assert_eq!(breakdown.categories[0].candidate_count, 1);
        let expected_bytes = test_expected_disk_bytes(&cache.join("payload"))
            + test_expected_disk_bytes(&nested.join("nested-payload"));
        assert_eq!(breakdown.categories[0].measured_bytes, expected_bytes);
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
    #[test]
    fn map_node_resolution_is_snapshot_bound_and_revalidates_identity() {
        let root = fixture();
        let item = root.join("cache");
        fs::write(&item, b"old").unwrap();
        let cancel = AtomicBool::new(false);
        let tree = build_node_with_progress(
            &root,
            0,
            2,
            0,
            &cancel,
            &mut TreeTraversalStats::default(),
            &mut |_| {},
        )
        .unwrap();
        let canonical_root = root.canonicalize().unwrap();
        let (snapshot, internal) = create_map_snapshot(
            tree,
            &canonical_root,
            &canonical_root,
            "map-snapshot-test".into(),
            TreeTraversalStats::default(),
        );
        let node_id = snapshot.root.children[0].id.clone();
        let mut snapshots = BTreeMap::new();
        snapshots.insert(snapshot.id.clone(), internal);
        assert_eq!(
            resolve_map_node(&snapshots, &snapshot.id, &node_id).unwrap(),
            item.canonicalize().unwrap()
        );
        assert!(resolve_map_node(&snapshots, &snapshot.id, "renderer-path").is_err());
        fs::remove_file(&item).unwrap();
        fs::write(&item, b"new identity").unwrap();
        assert!(resolve_map_node(&snapshots, &snapshot.id, &node_id).is_err());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(unix)]
    #[test]
    fn map_node_resolution_rejects_symlinks_and_root_escape() {
        let root = fixture();
        let outside = fixture();
        let link = root.join("outside-link");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        let (outside_path, outside_meta) = safe_metadata(&outside).unwrap();
        let mut nodes = BTreeMap::new();
        nodes.insert(
            "escaped".into(),
            MapNodeInternal {
                canonical_path: outside_path,
                identity: file_identity(&outside_meta),
            },
        );
        nodes.insert(
            "symlink".into(),
            MapNodeInternal {
                canonical_path: link,
                identity: file_identity(&outside_meta),
            },
        );
        let mut snapshots = BTreeMap::new();
        snapshots.insert(
            "map-snapshot-test".into(),
            MapSnapshotInternal {
                root: root.canonicalize().unwrap(),
                nodes,
            },
        );
        assert!(resolve_map_node(&snapshots, "map-snapshot-test", "escaped").is_err());
        assert!(resolve_map_node(&snapshots, "map-snapshot-test", "symlink").is_err());
        fs::remove_dir_all(root).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
    #[test]
    fn open_preview_unlocks_all_and_enforced_keeps_core_free() {
        let preview = entitlement_response(MonetizationMode::OpenPreview);
        assert!(preview
            .features
            .iter()
            .all(|feature| feature.entitlement == "free"));
        let enforced = entitlement_response(MonetizationMode::Enforced);
        assert!(enforced
            .features
            .iter()
            .filter(|feature| feature.access_class == AccessClass::CoreFree)
            .all(|feature| feature.entitlement == "free"));
        assert_eq!(
            monetization_mode_from(Some("enforced")),
            MonetizationMode::Enforced
        );
        assert_eq!(monetization_mode_from(None), MonetizationMode::OpenPreview);
        assert_eq!(
            external_link_url(ExternalLinkKind::GithubRepository),
            Some("https://github.com/sukaslitno/deslop")
        );
        assert_eq!(
            external_link_url(ExternalLinkKind::TelegramChannel),
            Some("https://t.me/insideverbes")
        );
        assert_eq!(
            external_link_url(ExternalLinkKind::BetaTestersChat),
            Some("https://t.me/+pEqQ2UBbciAyZGYy")
        );
    }
    #[cfg(windows)]
    #[test]
    fn windows_exact_cache_paths_keep_neighbouring_profile_data_out() {
        let home = fixture();
        let local = home.join("AppData/Local");
        let roaming = home.join("AppData/Roaming");
        let code_cache = roaming.join("Code/Cache");
        let code_cookies = roaming.join("Code/Cookies");
        let npm_cache = local.join("npm-cache");
        let generic_cache = home.join("Documents/project/Cache");
        fs::create_dir_all(&code_cache).unwrap();
        fs::create_dir_all(&code_cookies).unwrap();
        fs::create_dir_all(&npm_cache).unwrap();
        fs::create_dir_all(&generic_cache).unwrap();
        let editors =
            rules::windows_paths_for_locations("editors", &home, Some(&local), Some(&roaming));
        let packages =
            rules::windows_paths_for_locations("pkg", &home, Some(&local), Some(&roaming));
        let local_only_pkg = rules::windows_paths_for_locations("pkg", &home, Some(&local), None);
        assert!(editors.contains(&code_cache));
        assert!(!editors.contains(&code_cookies));
        assert!(packages.contains(&npm_cache));
        assert!(local_only_pkg.contains(&npm_cache));
        assert!(!packages
            .iter()
            .any(|p| p.to_string_lossy().contains("pnpm-store")));
        assert!(!editors.contains(&generic_cache));
        fs::remove_dir_all(home).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_identity_is_distinct_and_replacement_is_rejected() {
        let root = fixture().join("профиль с пробелом");
        fs::create_dir_all(&root).unwrap();
        let first = root.join("first");
        let second = root.join("second");
        fs::write(&first, b"one").unwrap();
        fs::write(&second, b"two").unwrap();
        let (_, first_meta) = safe_metadata(&first).unwrap();
        let (_, second_meta) = safe_metadata(&second).unwrap();
        let first_identity = file_identity_from_path(&first, &first_meta).unwrap();
        let second_identity = file_identity_from_path(&second, &second_meta).unwrap();
        assert_ne!(first_identity, second_identity);
        fs::remove_file(&first).unwrap();
        fs::write(&first, b"replacement").unwrap();
        let (_, replacement_meta) = safe_metadata(&first).unwrap();
        assert_ne!(
            first_identity,
            file_identity_from_path(&first, &replacement_meta).unwrap()
        );
        fs::remove_dir_all(root.parent().unwrap()).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_protected_paths_are_case_insensitive() {
        let home = Path::new("C:\\Users\\Tester");
        assert!(is_protected(&home.join(".CODEX/SESSIONS/keep")));
        assert!(is_protected(&home.join(".Claude/Projects/keep")));
    }
    #[cfg(windows)]
    #[test]
    fn windows_readonly_is_cleared_only_for_the_authorized_entry() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{
            SetFileAttributesW, FILE_ATTRIBUTE_READONLY,
        };

        let root = fixture();
        let candidate = root.join("owned-cache");
        let sibling = root.join("sibling");
        fs::write(&candidate, b"cache").unwrap();
        fs::write(&sibling, b"keep").unwrap();
        let wide: Vec<u16> = candidate.as_os_str().encode_wide().chain(Some(0)).collect();
        assert_ne!(
            unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_READONLY) },
            0
        );
        remove_authorized_candidate(&candidate, false).unwrap();
        assert!(!candidate.exists());
        assert!(sibling.exists());
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_hardlinks_in_sibling_candidates_are_counted_once() {
        let root = fixture();
        let first = root.join("first-cache");
        let second = root.join("second-cache");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(first.join("payload"), b"12345").unwrap();
        fs::hard_link(first.join("payload"), second.join("payload")).unwrap();
        let mut candidates = BTreeMap::new();
        candidates.insert("first".into(), fixture_candidate(first, "pkg"));
        candidates.insert("second".into(), fixture_candidate(second, "editors"));
        assert!(!assign_candidate_measurements(&mut candidates, &AtomicBool::new(false)).unwrap());
        assert_eq!(
            candidates
                .values()
                .map(|candidate| candidate.size)
                .sum::<u64>(),
            5
        );
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_locked_candidate_reports_an_error_without_touching_sibling() {
        use std::fs::OpenOptions;
        use std::os::windows::fs::OpenOptionsExt;

        let root = fixture();
        let candidate = root.join("locked-cache");
        let sibling = root.join("sibling");
        fs::write(&candidate, b"cache").unwrap();
        fs::write(&sibling, b"keep").unwrap();
        let lock = OpenOptions::new()
            .read(true)
            .share_mode(0)
            .open(&candidate)
            .unwrap();
        assert!(remove_authorized_candidate(&candidate, false).is_err());
        assert!(sibling.exists());
        drop(lock);
        fs::remove_dir_all(root).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_junction_ancestor_is_rejected_without_touching_its_target() {
        let home = fixture();
        let outside = fixture();
        let link = home.join("linked-cache");
        fs::write(outside.join("child"), b"keep").unwrap();
        assert!(safe_metadata(&outside.join("child")).is_ok());
        let created = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(
            created.status.success(),
            "junction fixture failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        assert!(safe_metadata(&link).is_err());
        assert!(safe_metadata(&link.join("child")).is_err());
        assert_eq!(fs::read(outside.join("child")).unwrap(), b"keep");
        fs::remove_dir(&link).unwrap();
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_cleanup_never_follows_a_junction_inside_an_owned_cache() {
        let home = fixture();
        let outside = fixture();
        // cmd's mklink interprets slash-delimited segments as switches. Build
        // its fixture path with native separators; the application separately
        // tests mixed-slash and verbatim Win32 paths.
        let cache = home.join("AppData").join("Local").join("npm-cache");
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("cache-data"), b"cache").unwrap();
        fs::write(outside.join("valuable"), b"keep").unwrap();
        let link = cache.join("external");
        let created = Command::new("cmd.exe")
            .args(["/C", "mklink", "/J"])
            .arg(&link)
            .arg(&outside)
            .output()
            .unwrap();
        assert!(
            created.status.success(),
            "junction fixture failed: {}",
            String::from_utf8_lossy(&created.stderr)
        );
        let mut state = engine(&home);
        let snapshot = scan_snapshot(&mut state, &[], Some(vec!["pkg".into()]));
        let candidate = snapshot.categories[0].entries[0].id.clone();
        let preflight = create_preflight_with_probe(
            &mut state,
            snapshot.id,
            vec![candidate],
            &FakeProbe::idle(),
        )
        .unwrap();
        let result =
            clean_engine_with_probe(&mut state, preflight.id, false, &FakeProbe::idle()).unwrap();
        assert_eq!(
            result.deleted.len(),
            1,
            "errors={:?} skipped={:?}",
            result.errors,
            result.skipped
        );
        assert_eq!(fs::read(outside.join("valuable")).unwrap(), b"keep");
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }
    #[cfg(windows)]
    #[test]
    fn windows_offline_attribute_is_rejected_when_supported_by_the_volume() {
        use std::os::windows::ffi::OsStrExt;
        use windows_sys::Win32::Storage::FileSystem::{SetFileAttributesW, FILE_ATTRIBUTE_OFFLINE};

        let root = fixture();
        let candidate = root.join("cloud-placeholder");
        fs::write(&candidate, b"local").unwrap();
        let wide: Vec<u16> = candidate.as_os_str().encode_wide().chain(Some(0)).collect();
        if unsafe { SetFileAttributesW(wide.as_ptr(), FILE_ATTRIBUTE_OFFLINE) } != 0 {
            assert!(windows_path_safety(&candidate).is_err());
        } else {
            eprintln!("SKIP: FILE_ATTRIBUTE_OFFLINE cannot be set on this fixture volume");
        }
        fs::remove_dir_all(root).unwrap();
    }
    #[test]
    fn gpscan_stream_parser_handles_fixture_and_rejects_unclosed_xml() {
        let xml = br#"<Folder name="home"><Folder name="cache"><File name="a&amp;b" size="7"/></Folder></Folder>"#;
        let tree = parse_gpscan_stream(std::io::Cursor::new(xml)).unwrap();
        assert_eq!(tree.size, 7);
        assert_eq!(tree.children[0].children[0].name, "a&b");
        assert!(
            parse_gpscan_stream(std::io::Cursor::new(b"<Folder name=\"broken\">" as &[u8]))
                .is_err()
        );
    }
    #[test]
    fn gpscan_limits_are_enforced() {
        use std::io::Read;
        let mut limited = LimitedReader {
            inner: std::io::Cursor::new(b"abc"),
            read: 0,
            limit: 2,
        };
        let mut out = Vec::new();
        assert!(limited.read_to_end(&mut out).is_err());
        let mut xml = String::new();
        for _ in 0..=MAX_GPSCAN_DEPTH {
            xml.push_str("<Folder name=\"x\">");
        }
        assert!(parse_gpscan_stream(std::io::Cursor::new(xml)).is_err());
    }
    #[test]
    fn exact_app_rules_include_variants_but_never_protected_siblings() {
        let home = fixture();
        let cache = home.join("Library/Containers/com.tinyspeck.slackmacgap/Data/Library/Application Support/Slack/Service Worker/CacheStorage");
        let cookies = home.join("Library/Containers/com.tinyspeck.slackmacgap/Data/Library/Application Support/Slack/Cookies");
        fs::create_dir_all(&cache).unwrap();
        fs::create_dir_all(&cookies).unwrap();
        let paths = rules::app_cache_paths(&home);
        assert!(paths.contains(&cache));
        assert!(!paths.contains(&cookies));
        fs::remove_dir_all(home).unwrap();
    }

    /// The exact set the frontend maps to translated reasons (T5).
    const STABLE_REASON_CODES: &[&str] = &[
        "allowed",
        "identity_or_scope_changed",
        "not_found",
        "permission_denied",
        "project_limit_or_symlink",
        "tool_unavailable",
        "excluded",
        "manual_only",
        "owner_running",
        "singleton_lock_live",
        "sqlite_in_use",
        "process_probe_unavailable",
        "process_probe_timeout",
        "process_probe_unsupported",
        "sqlite_probe_unavailable",
        "sqlite_probe_timeout",
        "lock_unreadable",
    ];

    fn assert_stable_reason(admission: &Admission) {
        assert!(
            STABLE_REASON_CODES.contains(&admission.reason_code.as_str()),
            "unexpected reason code {}",
            admission.reason_code
        );
    }

    fn electron_candidate(home: &Path, app: &str) -> CandidateInternal {
        let cache = home.join(format!("Library/Application Support/{app}/Cache"));
        fs::create_dir_all(&cache).unwrap();
        fs::write(cache.join("data_0"), b"cache").unwrap();
        let mut candidate = fixture_candidate(cache, "editors");
        candidate.owner = app.into();
        candidate.required_probe = ProbeRequirement::OwnerAndSqlite;
        candidate
    }

    #[cfg(unix)]
    fn write_singleton_lock(home: &Path, app: &str, target: &str) {
        let lock = home.join(format!("Library/Application Support/{app}/SingletonLock"));
        let _ = fs::remove_file(&lock);
        std::os::unix::fs::symlink(target, &lock).unwrap();
    }

    #[cfg(unix)]
    fn dead_pid() -> u32 {
        let mut child = Command::new("true").spawn().unwrap();
        let pid = child.id();
        child.wait().unwrap();
        pid
    }

    #[cfg(not(windows))]
    #[test]
    fn cache_with_thousands_of_files_is_admitted_without_a_full_walk() {
        struct SystemSqliteProbe;
        impl SafetyProbe for SystemSqliteProbe {
            fn owner_state(&self, _owner: &str) -> ProbeState {
                ProbeState::Idle
            }
            fn sqlite_state(&self, candidate: &Path) -> ProbeState {
                system_sqlite_state(candidate)
            }
        }
        let home = fixture();
        let mut state = engine(&home);
        let candidate = electron_candidate(&state.home, "Cursor");
        let data = candidate.canonical_path.join("Cache_Data");
        fs::create_dir_all(&data).unwrap();
        for index in 0..3_000 {
            fs::write(data.join(format!("f_{index:06x}")), b"x").unwrap();
        }
        // A database deep inside the cache tree is out of the bounded probe.
        let deep = candidate.canonical_path.join("a/b/c");
        fs::create_dir_all(&deep).unwrap();
        fs::write(deep.join("index.db"), b"db").unwrap();
        assert!(sqlite_families(&candidate.canonical_path).is_empty());
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &SystemSqliteProbe,
        );
        assert_eq!(admission.state, "allowed");
        assert_eq!(admission.owner, "Cursor");
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &SystemSqliteProbe)
                .unwrap();
        assert_eq!(preflight.entries.len(), 1);
        assert!(preflight.blocked_entries.is_empty());
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn sqlite_discovery_stops_at_its_bound_without_failing() {
        let root = fixture();
        for index in 0..2_500 {
            fs::write(root.join(format!("entry-{index}")), b"x").unwrap();
        }
        fs::write(root.join("profile.sqlite"), b"db").unwrap();
        // Reaching the bound is "checked what we could", never an error.
        let families = sqlite_families(&root);
        assert!(families.len() <= 1);
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn live_singleton_lock_blocks_and_dead_pid_lock_admits() {
        let cursor_proc = ProcessEntry {
            uid: 501,
            pid: 4242,
            comm_path: "/Applications/Cursor.app/Contents/MacOS/Cursor".into(),
            comm_name: "Cursor".into(),
        };
        let unrelated_proc = ProcessEntry {
            uid: 501,
            pid: 4242,
            comm_path: "/usr/bin/sleep".into(),
            comm_name: "sleep".into(),
        };
        let other_user_proc = ProcessEntry {
            uid: 502,
            pid: 4242,
            comm_path: "/Applications/Cursor.app/Contents/MacOS/Cursor".into(),
            comm_name: "Cursor".into(),
        };
        // Same host + same UID + matching owner process → Busy.
        assert!(matches!(
            evaluate_singleton_lock_target(
                "Cursor",
                "my-mac.local",
                4242,
                Some("my-mac.local"),
                501,
                &mut |_| Ok(Some(cursor_proc.clone())),
            ),
            ProbeState::Busy(_)
        ));
        // Lock copied from another Mac → ignored (Idle).
        assert_eq!(
            evaluate_singleton_lock_target(
                "Cursor",
                "old-mac.local",
                4242,
                Some("my-mac.local"),
                501,
                &mut |_| Ok(Some(cursor_proc.clone())),
            ),
            ProbeState::Idle
        );
        // Recycled PID owned by an unrelated command → Idle.
        assert_eq!(
            evaluate_singleton_lock_target(
                "Cursor",
                "my-mac.local",
                4242,
                Some("my-mac.local"),
                501,
                &mut |_| Ok(Some(unrelated_proc.clone())),
            ),
            ProbeState::Idle
        );
        // Different UID → Idle.
        assert_eq!(
            evaluate_singleton_lock_target(
                "Cursor",
                "my-mac.local",
                4242,
                Some("my-mac.local"),
                501,
                &mut |_| Ok(Some(other_user_proc.clone())),
            ),
            ProbeState::Idle
        );
        // Dead PID on disk → allowed.
        let home = fixture();
        let state = engine(&home);
        let candidate = electron_candidate(&state.home, "Cursor");
        let host = local_hostname().unwrap_or_else(|| "localhost".into());
        write_singleton_lock(&state.home, "Cursor", &format!("{host}-{}", dead_pid()));
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        assert_eq!(admission.state, "allowed");
        assert_stable_reason(&admission);
        // Foreign host pointing at current (live) PID → allowed.
        write_singleton_lock(
            &state.home,
            "Cursor",
            &format!("foreign-host-{}", std::process::id()),
        );
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        assert_eq!(admission.state, "allowed");
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn unreadable_singleton_lock_is_unknown() {
        let home = fixture();
        let state = engine(&home);
        let candidate = electron_candidate(&state.home, "Slack");
        write_singleton_lock(&state.home, "Slack", "no-pid-here");
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        assert_eq!(admission.state, "unknown");
        assert_eq!(admission.reason_code, "lock_unreadable");
        assert_eq!(admission.owner, "Slack");
        assert_stable_reason(&admission);

        // A regular file is not a Chromium lock either.
        let lock = state
            .home
            .join("Library/Application Support/Slack/SingletonLock");
        fs::remove_file(&lock).unwrap();
        fs::write(&lock, b"").unwrap();
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        assert_eq!(admission.reason_code, "lock_unreadable");
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn singleton_lock_target_parsing_takes_the_last_field() {
        assert_eq!(parse_singleton_lock_target("my-mac.local-4321"), Some(4321));
        assert_eq!(parse_singleton_lock_target("host-0"), None);
        assert_eq!(parse_singleton_lock_target("4321"), None);
        assert_eq!(parse_singleton_lock_target("host-abc"), None);
    }

    #[test]
    fn admission_reason_codes_come_from_the_stable_set() {
        let home = fixture();
        let state = engine(&home);
        let candidate = electron_candidate(&state.home, "Code");
        let probes = [
            (
                FakeProbe {
                    owner: ProbeState::Busy(vec!["Code".into()]),
                    sqlite: ProbeState::Idle,
                },
                "owner_running",
            ),
            (
                FakeProbe {
                    owner: ProbeState::Idle,
                    sqlite: ProbeState::Busy(vec!["Code Helper".into()]),
                },
                "sqlite_in_use",
            ),
            (
                FakeProbe {
                    owner: ProbeState::Idle,
                    sqlite: ProbeState::Unknown {
                        reason_code: "sqlite_probe_timeout",
                        detail: "timed out".into(),
                    },
                },
                "sqlite_probe_timeout",
            ),
            (FakeProbe::idle(), "allowed"),
        ];
        for (probe, expected) in probes {
            let admission = candidate_admission(&candidate, &state.home, &state.exclusions, &probe);
            assert_eq!(admission.reason_code, expected);
            assert_eq!(admission.owner, "Code");
            assert_stable_reason(&admission);
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn generic_runtimes_never_block_package_caches() {
        for owner in ["npm", "pnpm", "Project Node build"] {
            assert!(!process_names_for_owner(owner).contains(&"node"));
        }
        for owner in ["uv", "pip", "Hugging Face"] {
            let names = process_names_for_owner(owner);
            assert!(!names.contains(&"python") && !names.contains(&"python3"));
        }
        assert!(process_names_for_owner("npm").contains(&"npm"));
        assert!(process_names_for_owner("Project Node build").contains(&"yarn"));

        // A probe that reports `node` running whenever the owner would have
        // listed it: the npm cache must still be admitted.
        struct NodeRunningProbe;
        impl SafetyProbe for NodeRunningProbe {
            fn owner_state(&self, owner: &str) -> ProbeState {
                if process_names_for_owner(owner).contains(&"node") {
                    ProbeState::Busy(vec!["node".into()])
                } else {
                    ProbeState::Idle
                }
            }
            fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
                ProbeState::Idle
            }
        }
        let home = fixture();
        let path = home.join(".npm/_cacache");
        fs::create_dir_all(&path).unwrap();
        let state = engine(&home);
        let mut candidate = fixture_candidate(path, "pkg");
        candidate.owner = "npm".into();
        candidate.required_probe = ProbeRequirement::Owner;
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &NodeRunningProbe,
        );
        assert_eq!(admission.state, "allowed");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn windows_owner_images_and_tasklist_rows_are_parsed() {
        assert!(windows_image_names_for_owner("npm").is_empty());
        for owner in [
            "Cursor",
            "Code",
            "Slack",
            "npm",
            "pnpm",
            "uv",
            "pip",
            "Project Node build",
        ] {
            assert!(!windows_image_names_for_owner(owner).contains(&"node.exe"));
        }
        assert_eq!(windows_image_names_for_owner("Code"), ["Code.exe"]);
        let row = "\"Code.exe\",\"1234\",\"Console\",\"1\",\"120,000 K\"\r\n";
        assert!(tasklist_lists_image(row, "Code.exe"));
        assert!(tasklist_lists_image(row, "code.exe"));
        assert!(!tasklist_lists_image(row, "Cursor.exe"));
        assert!(!tasklist_lists_image(
            "INFO: No tasks are running which match the specified criteria.\r\n",
            "Code.exe"
        ));
        assert!(!tasklist_lists_image("", "Code.exe"));
    }

    #[test]
    fn du_timeout_falls_back_to_the_scan_estimate() {
        struct NoDuProbe;
        impl SafetyProbe for NoDuProbe {
            fn owner_state(&self, _owner: &str) -> ProbeState {
                ProbeState::Idle
            }
            fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
                ProbeState::Idle
            }
            fn allocated_bytes(&self, _path: &Path) -> Option<u64> {
                None
            }
        }
        let home = fixture();
        let path = home.join("cache");
        fs::write(&path, b"data").unwrap();
        let mut state = engine(&home);
        let mut candidate = fixture_candidate(path.clone(), "pkg");
        candidate.size = 4_096;
        candidate.size_known = true;
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &NoDuProbe).unwrap();
        let result = clean_engine_with_probe(&mut state, preflight.id, false, &NoDuProbe).unwrap();
        assert!(!path.exists());
        assert_eq!(result.outcomes[0].status, "deleted");
        assert_eq!(result.outcomes[0].measurement, "scanEstimate");
        assert_eq!(result.outcomes[0].freed, 4_096);
        assert_eq!(result.freed, 4_096);
        assert!(!result.freed_size_unknown);

        fs::write(&path, b"data").unwrap();
        let mut candidate = fixture_candidate(path.clone(), "pkg");
        candidate.size_known = false;
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &NoDuProbe).unwrap();
        let result = clean_engine_with_probe(&mut state, preflight.id, false, &NoDuProbe).unwrap();
        assert_eq!(result.outcomes[0].measurement, "unknown");
        assert_eq!(result.freed, 0);
        assert!(result.freed_size_unknown);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn partial_removal_reports_freed_and_remaining_bytes() {
        use std::os::unix::fs::PermissionsExt;

        // The first measurement is inflated so the result does not depend on
        // the order in which `remove_dir_all` visits the two children.
        struct InflatedBeforeProbe {
            calls: std::sync::atomic::AtomicUsize,
        }
        impl SafetyProbe for InflatedBeforeProbe {
            fn owner_state(&self, _owner: &str) -> ProbeState {
                ProbeState::Idle
            }
            fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
                ProbeState::Idle
            }
            fn allocated_bytes(&self, path: &Path) -> Option<u64> {
                if self.calls.fetch_add(1, Ordering::Relaxed) == 0 {
                    Some(64 * 1024 * 1024)
                } else {
                    du_bytes(path)
                }
            }
        }
        let home = fixture();
        let cache = home.join("cache");
        let locked = cache.join("locked");
        fs::create_dir_all(&locked).unwrap();
        fs::write(cache.join("removable.bin"), [1u8; 64 * 1024]).unwrap();
        fs::write(locked.join("kept.bin"), [2u8; 16 * 1024]).unwrap();
        fs::set_permissions(&locked, fs::Permissions::from_mode(0o500)).unwrap();
        let mut state = engine(&home);
        let candidate = fixture_candidate(cache.clone(), "pkg");
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let probe = InflatedBeforeProbe {
            calls: std::sync::atomic::AtomicUsize::new(0),
        };
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &probe).unwrap();
        let result = clean_engine_with_probe(&mut state, preflight.id, false, &probe).unwrap();
        if locked.exists() {
            let _ = fs::set_permissions(&locked, fs::Permissions::from_mode(0o700));
        }
        if result.outcomes[0].status == "deleted" {
            eprintln!("SKIP: read-only directory was cleared or permissions are not enforced");
            fs::remove_dir_all(home).unwrap();
            return;
        }
        let outcome = &result.outcomes[0];
        assert_eq!(outcome.status, "partial");
        assert_eq!(outcome.measurement, "allocated");
        assert!(outcome.remaining > 0);
        assert!(outcome.freed > 0);
        assert_eq!(outcome.freed + outcome.remaining, 64 * 1024 * 1024);
        assert_eq!(result.freed, outcome.freed);
        assert_eq!(result.errors.len(), 1);
        assert!(result.deleted.is_empty());
        assert!(locked.join("kept.bin").exists());
        let history = load_run_history(&state.home);
        assert_eq!(history[0].actions[0].status, "partial");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn removal_classification_reports_recreated_deleted_and_error() {
        let root = fixture();
        let recreated = root.join("recreated");
        fs::create_dir_all(&recreated).unwrap();
        let report = classify_removal(&recreated, Ok(()), Some(1_000), &|_: &Path| Some(0_u64));
        assert_eq!(report.status, "recreated");
        assert_eq!(report.freed, 1_000);
        assert_eq!(
            report.detail,
            "the owning application recreated this cache immediately"
        );

        let gone = root.join("gone");
        let report = classify_removal(&gone, Ok(()), Some(500), &|_: &Path| Some(0_u64));
        assert_eq!(report.status, "deleted");
        assert_eq!(report.freed, 500);
        let report = classify_removal(&gone, Err("busy".into()), Some(500), &|_: &Path| {
            Some(0_u64)
        });
        assert_eq!(report.status, "deleted");

        let report = classify_removal(&recreated, Err("denied".into()), Some(500), &|_: &Path| {
            Some(500_u64)
        });
        assert_eq!(report.status, "error");
        assert_eq!(report.freed, 0);
        assert_eq!(report.remaining, 0);
        let report = classify_removal(&recreated, Err("denied".into()), Some(500), &|_: &Path| {
            Some(200_u64)
        });
        assert_eq!(report.status, "partial");
        assert_eq!((report.freed, report.remaining), (300, 200));
        let report = classify_removal(&recreated, Err("denied".into()), None, &|_: &Path| {
            Some(200_u64)
        });
        assert_eq!(report.status, "error");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn clean_result_reports_free_space_before_and_after() {
        let home = fixture();
        let path = home.join("cache");
        fs::write(&path, [0u8; 8 * 1024]).unwrap();
        let mut state = engine(&home);
        let candidate = fixture_candidate(path, "pkg");
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .unwrap();
        let result =
            clean_engine_with_probe(&mut state, preflight.id, false, &FakeProbe::idle()).unwrap();
        assert!(result.free_space_before.is_some());
        assert!(result.free_space_after.is_some());
        assert_eq!(
            result.free_space_delta,
            free_space_delta(result.free_space_before, result.free_space_after)
        );
        assert!(result.free_space_delta.is_some());
        let json = serde_json::to_value(&result).unwrap();
        for key in ["free_space_before", "free_space_after", "free_space_delta"] {
            assert!(json.get(key).is_some(), "missing {key}");
        }
        let outcome = &json["outcomes"][0];
        assert!(outcome.get("remaining").is_some());
        assert_eq!(outcome["measurement"], "allocated");
        assert_eq!(outcome["reason_code"], "allowed");
        assert_eq!(outcome["owner"], "Package tools");
        let history = load_run_history(&state.home);
        assert_eq!(history[0].schema_version, 3);
        assert_eq!(history[0].free_space_before, result.free_space_before);
        assert_eq!(free_space_delta(Some(10), Some(4)), Some(-6));
        assert_eq!(free_space_delta(None, Some(4)), None);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn journal_maps_partial_and_recreated_outcomes() {
        let home = fixture();
        let path = home.join("cache");
        fs::write(&path, b"x").unwrap();
        let candidate = fixture_candidate(path.clone(), "pkg");
        let mut journal = RunJournal::begin(&home, 1).unwrap();
        journal.intent(&home, &candidate).unwrap();
        journal
            .record_outcome(
                &home,
                CandidateOutcome::without_effect(&candidate.id, &path, "partial", "x".into()),
            )
            .unwrap();
        journal.intent(&home, &candidate).unwrap();
        journal
            .record_outcome(
                &home,
                CandidateOutcome::without_effect(&candidate.id, &path, "recreated", "x".into()),
            )
            .unwrap();
        assert_eq!(journal.record.actions[0].status, "partial");
        assert_eq!(journal.record.actions[1].status, "completed");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn version_two_run_records_still_load() {
        let home = fixture();
        let runs = runs_dir(&home);
        fs::create_dir_all(&runs).unwrap();
        let legacy = r#"{"id":"run-v2","schema_version":2,"policy_fingerprint":"2026-09-25-snapshot-v2","started_at":1,"completed_at":2,"status":"completed","freed":10,"freed_size_unknown":false,"deleted":1,"skipped":0,"errors":0,"actions":[],"outcomes":[{"id":"c","path":"/p","status":"deleted","detail":"d","freed":10}]}"#;
        fs::write(runs.join("run-v2.json"), legacy).unwrap();
        let history = load_run_history(&home);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].schema_version, 2);
        assert_eq!(history[0].free_space_delta, None);
        assert_eq!(history[0].outcomes[0].remaining, 0);
        assert_eq!(history[0].outcomes[0].measurement, "unknown");
        assert_eq!(history[0].outcomes[0].reason_code, "allowed");
        assert_eq!(history[0].outcomes[0].owner, "");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn expensive_package_paths_need_review_and_appcache_is_green() {
        let home = Path::new("/Users/tester");
        let pkg = rule_for_id("pkg").unwrap();
        let playwright = home.join("Library/Caches/ms-playwright");
        assert_eq!(candidate_tier(pkg, &playwright), Tier::Yellow);
        assert_eq!(
            candidate_reason(pkg, &playwright),
            "installed browser binaries for Playwright; re-download required"
        );
        assert_eq!(
            candidate_restore(pkg, &playwright).as_deref(),
            Some("npx playwright install")
        );
        let jetbrains = home.join("Library/Caches/JetBrains");
        assert_eq!(candidate_tier(pkg, &jetbrains), Tier::Yellow);
        assert_eq!(
            candidate_reason(pkg, &jetbrains),
            "IDE indexes rebuild slowly"
        );
        assert_eq!(
            candidate_tier(pkg, &home.join("Library/Caches/Homebrew")),
            Tier::Green
        );
        assert_eq!(candidate_restore(pkg, &home.join(".npm/_cacache")), None);

        let appcache = rule_for_id("appcache").unwrap();
        assert_eq!(appcache.tier, Tier::Green);
        assert_eq!(
            candidate_tier(appcache, &home.join("Library/Caches/Arc")),
            Tier::Green
        );
        assert_eq!(
            candidate_tier(
                appcache,
                &home.join("Library/Application Support/Arc/User Data/Default/GPUCache")
            ),
            Tier::Green
        );
        let worker = home.join("Library/Application Support/Slack/Service Worker/CacheStorage");
        assert_eq!(candidate_tier(appcache, &worker), Tier::Yellow);
    }

    #[cfg(not(windows))]
    #[test]
    fn package_rule_skips_npx_and_app_rule_covers_both_openai_bundles() {
        let home = fixture();
        for relative in [
            ".npm/_cacache",
            ".npm/_npx",
            "Library/Caches/com.openai.chat",
            "Library/Caches/com.openai.codex",
        ] {
            fs::create_dir_all(home.join(relative)).unwrap();
        }
        let packages = rules::paths_for("pkg", &home);
        assert!(packages.contains(&home.join(".npm/_cacache")));
        assert!(!packages.contains(&home.join(".npm/_npx")));
        let apps = rules::app_cache_paths(&home);
        assert!(apps.contains(&home.join("Library/Caches/com.openai.chat")));
        assert!(apps.contains(&home.join("Library/Caches/com.openai.codex")));
        let appcache = rule_for_id("appcache").unwrap();
        assert_eq!(
            candidate_owner(
                appcache,
                &home.join("Library/Caches/com.openai.codex"),
                &home
            ),
            "Codex Desktop"
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn owner_detection_ignores_the_account_name() {
        let appcache = rule_for_id("appcache").unwrap();
        let pkg = rule_for_id("pkg").unwrap();
        let editors = rule_for_id("editors").unwrap();
        let marcus = Path::new("/Users/Marcus");
        assert_eq!(
            candidate_owner(
                appcache,
                &marcus.join("Library/Application Support/Slack/Cache"),
                marcus
            ),
            "Slack"
        );
        assert_eq!(
            candidate_owner(
                appcache,
                &marcus.join("Library/Caches/LarkInternational"),
                marcus
            ),
            "Lark"
        );
        assert_eq!(
            candidate_owner(pkg, &marcus.join("Library/Caches/Homebrew"), marcus),
            "Homebrew"
        );
        let arcadia = Path::new("/Users/Arcadia");
        assert_eq!(
            candidate_owner(
                appcache,
                &arcadia.join("Library/Application Support/Claude/Cache"),
                arcadia
            ),
            "Claude Desktop"
        );
        let luvi = Path::new("/Users/luvi");
        assert_eq!(
            candidate_owner(pkg, &luvi.join(".npm/_cacache"), luvi),
            "npm"
        );
        assert_eq!(candidate_owner(pkg, &luvi.join(".cache/uv"), luvi), "uv");
        let cursor = Path::new("/Users/Cursor");
        assert_eq!(
            candidate_owner(
                editors,
                &cursor.join("Library/Application Support/Code/Cache"),
                cursor
            ),
            "Code"
        );
    }

    #[cfg(not(windows))]
    fn make_dirs(home: &Path, relatives: &[&str]) {
        for relative in relatives {
            fs::create_dir_all(home.join(relative)).unwrap();
        }
    }

    #[cfg(not(windows))]
    #[test]
    fn browser_rule_selects_cache_leaves_and_never_profile_data() {
        let home = fixture();
        let chrome = "Library/Application Support/Google/Chrome";
        make_dirs(
            &home,
            &[
                "Library/Caches/Google/Chrome",
                "Library/Application Support/Google/Chrome/Default/Code Cache",
                "Library/Application Support/Google/Chrome/Default/GPUCache",
                "Library/Application Support/Google/Chrome/Default/Cookies",
                "Library/Application Support/Google/Chrome/Default/Local Storage",
                "Library/Application Support/Google/Chrome/Default/IndexedDB",
                "Library/Application Support/Google/Chrome/Default/Sessions",
                "Library/Application Support/Google/Chrome/Default/Service Worker/ScriptCache",
                "Library/Application Support/Google/Chrome/ShaderCache",
                "Library/Application Support/Google/Chrome/Crashpad/completed",
                "Library/Application Support/Google/Chrome/Crashpad/pending",
                "Library/Application Support/Google/Chrome/OptGuideOnDeviceModel",
                "Library/Application Support/Firefox/Profiles/abc.default/cache2",
                "Library/Application Support/Firefox/Profiles/abc.default/storage",
                "Library/Caches/com.apple.Safari",
                "Library/Application Support/BraveSoftware/Brave-Browser/Default/GPUCache",
            ],
        );
        fs::write(home.join(chrome).join("Default/Login Data"), b"x").unwrap();
        fs::write(home.join(chrome).join("Default/Web Data"), b"x").unwrap();
        fs::write(home.join(chrome).join("Local State"), b"x").unwrap();
        fs::write(
            home.join("Library/Application Support/Firefox/Profiles/abc.default/cookies.sqlite"),
            b"x",
        )
        .unwrap();
        let paths = rules::paths_for("browsers", &home);
        for leaf in [
            "Library/Caches/Google/Chrome",
            "Library/Application Support/Google/Chrome/Default/Code Cache",
            "Library/Application Support/Google/Chrome/Default/GPUCache",
            "Library/Application Support/Google/Chrome/ShaderCache",
            "Library/Application Support/Google/Chrome/Crashpad/completed",
            "Library/Application Support/Google/Chrome/OptGuideOnDeviceModel",
            "Library/Application Support/Firefox/Profiles/abc.default/cache2",
            "Library/Caches/com.apple.Safari",
            "Library/Application Support/BraveSoftware/Brave-Browser/Default/GPUCache",
        ] {
            assert!(paths.contains(&home.join(leaf)), "missing {leaf}");
        }
        for protected in [
            "Default/Cookies",
            "Default/Login Data",
            "Default/Web Data",
            "Default/Local Storage",
            "Default/IndexedDB",
            "Default/Sessions",
            "Default/Service Worker/ScriptCache",
            "Crashpad/pending",
            "Crashpad",
            "Local State",
        ] {
            assert!(
                !paths.contains(&home.join(chrome).join(protected)),
                "protected {protected} selected"
            );
        }
        assert!(!paths.contains(&home.join(chrome)));
        assert!(!paths.contains(
            &home.join("Library/Application Support/Firefox/Profiles/abc.default/cookies.sqlite")
        ));
        assert!(!paths.contains(
            &home.join("Library/Application Support/Firefox/Profiles/abc.default/storage")
        ));
        let rule = rule_for_id("browsers").unwrap();
        assert_eq!(rule.required_probe, ProbeRequirement::OwnerAndSqlite);
        let owner = |relative: &str| candidate_owner(rule, &home.join(relative), &home);
        assert_eq!(owner("Library/Caches/Google/Chrome"), "Google Chrome");
        assert_eq!(
            owner("Library/Application Support/BraveSoftware/Brave-Browser/Default/GPUCache"),
            "Brave Browser"
        );
        assert_eq!(owner("Library/Caches/com.apple.Safari"), "Safari");
        assert_eq!(
            owner("Library/Application Support/Firefox/Profiles/abc.default/cache2"),
            "Firefox"
        );
        let tier = |relative: &str| candidate_tier(rule, &home.join(relative));
        assert_eq!(tier("Library/Caches/Google/Chrome"), Tier::Green);
        assert_eq!(
            tier("Library/Application Support/Google/Chrome/OptGuideOnDeviceModel"),
            Tier::Yellow
        );
        assert_eq!(tier("Library/Caches/com.apple.Safari"), Tier::Yellow);
        assert!(
            candidate_reason(rule, &home.join("Library/Caches/com.apple.Safari"))
                .contains("Full Disk Access")
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn xcode_device_support_and_derived_data_need_confirmation_but_simulator_devices_stay_out() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                "Library/Developer/Xcode/DerivedData",
                "Library/Developer/Xcode/iOS DeviceSupport",
                "Library/Developer/Xcode/watchOS DeviceSupport",
                "Library/Developer/Xcode/tvOS DeviceSupport",
                "Library/Developer/Xcode/Archives",
                "Library/Developer/CoreSimulator/Caches",
                "Library/Developer/CoreSimulator/Devices",
                "Library/Caches/com.apple.dt.Xcode",
            ],
        );
        let paths = rules::paths_for("xcode", &home);
        assert_eq!(paths.len(), 6);
        assert!(paths.contains(&home.join("Library/Developer/CoreSimulator/Devices")));
        for excluded in [
            "Library/Developer/Xcode/Archives",
            "Library/Caches/com.apple.dt.Xcode",
        ] {
            assert!(!paths.contains(&home.join(excluded)));
        }
        assert!(rules::paths_for("review_dev", &home)
            .contains(&home.join("Library/Developer/Xcode/Archives")));
        let rule = rule_for_id("xcode").unwrap();
        let tier = |relative: &str| candidate_tier(rule, &home.join(relative));
        assert_eq!(tier("Library/Developer/Xcode/DerivedData"), Tier::Yellow);
        assert_eq!(
            tier("Library/Developer/Xcode/iOS DeviceSupport"),
            Tier::Yellow
        );
        assert_eq!(
            tier("Library/Developer/CoreSimulator/Devices"),
            Tier::Yellow
        );
        assert_eq!(tier("Library/Developer/CoreSimulator/Caches"), Tier::Green);
        assert_eq!(
            candidate_restore(rule, &home.join("Library/Developer/Xcode/DerivedData")).as_deref(),
            Some("Xcode rebuilds derived data on next build")
        );
        assert!(candidate_reason(
            rule,
            &home.join("Library/Developer/Xcode/watchOS DeviceSupport")
        )
        .contains("re-downloads on next device connect"));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn dev_cache_rule_selects_exact_tool_caches_and_skips_yarn_berry_and_project_files() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                ".cache/typescript",
                ".cache/ruff",
                ".cache/mypy",
                ".cache/other-tool",
                ".turbo/cache",
                ".turbo/config",
                "Library/Caches/Yarn",
                ".yarn/berry",
                ".cargo/registry/cache",
                ".cargo/registry/src",
                ".cargo/bin",
                ".gradle/caches/build-cache-1",
                ".gradle/caches/modules-2",
                ".android/build-cache",
                ".android/avd",
                "Library/Caches/Google/AndroidStudio2024.1",
                "Library/Caches/Google/Chrome",
            ],
        );
        fs::write(home.join(".cache/package.json"), b"{}").unwrap();
        let paths = rules::paths_for("devcaches", &home);
        for leaf in [
            ".cache/typescript",
            ".cache/ruff",
            ".turbo/cache",
            "Library/Caches/Yarn",
            ".cargo/registry/cache",
            ".cargo/registry/src",
            ".gradle/caches/build-cache-1",
            ".android/build-cache",
            "Library/Caches/Google/AndroidStudio2024.1",
        ] {
            assert!(paths.contains(&home.join(leaf)), "missing {leaf}");
        }
        for excluded in [
            ".cache/other-tool",
            ".turbo/config",
            ".yarn/berry",
            ".cargo/bin",
            ".gradle/caches/modules-2",
            ".android/avd",
            "Library/Caches/Google/Chrome",
        ] {
            assert!(!paths.contains(&home.join(excluded)), "{excluded}");
        }
        let rule = rule_for_id("devcaches").unwrap();
        let owner = |relative: &str| candidate_owner(rule, &home.join(relative), &home);
        assert_eq!(owner(".cache/typescript"), "TypeScript");
        assert_eq!(owner(".cache/mypy"), "mypy");
        assert_eq!(owner("Library/Caches/Yarn"), "Yarn");
        assert_eq!(owner(".cargo/registry/cache"), "Cargo");
        assert_eq!(owner(".gradle/caches/build-cache-1"), "Gradle");
        assert_eq!(owner(".android/build-cache"), "Android SDK");
        assert_eq!(
            owner("Library/Caches/Google/AndroidStudio2024.1"),
            "Android Studio"
        );
        let tier = |relative: &str| candidate_tier(rule, &home.join(relative));
        assert_eq!(tier(".cache/vite"), Tier::Green);
        assert_eq!(tier(".cargo/registry/cache"), Tier::Yellow);
        assert_eq!(tier(".gradle/caches/build-cache-1"), Tier::Yellow);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn app_rule_extension_covers_exact_app_caches_and_skips_user_data() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                "Library/Caches/com.anthropic.claudefordesktop",
                "Library/Logs/Claude",
                "Library/Application Support/Codex/Crashpad/pending",
                "Library/Application Support/Codex/sessions",
                "Library/Application Support/discord/Cache",
                "Library/Application Support/discord/Local Storage",
                "Library/Application Support/Steam/steamapps/shadercache",
                "Library/Application Support/Steam/steamapps/common",
                "Library/Application Support/Steam/userdata",
                "Library/Application Support/Adobe/Common/Media Cache Files",
                "Library/Application Support/Adobe/Common/Presets",
                "Library/Caches/com.getdropbox.dropbox",
                "Library/Caches/com.spotify.client",
                "Library/Caches/us.zoom.xos",
                "Library/Caches/notion.id",
                ".claude/projects",
                ".codex/sessions",
            ],
        );
        fs::write(
            home.join("Library/Application Support/discord/Cookies"),
            b"x",
        )
        .unwrap();
        let paths = rules::app_cache_paths(&home);
        for leaf in [
            "Library/Caches/com.anthropic.claudefordesktop",
            "Library/Logs/Claude",
            "Library/Application Support/Codex/Crashpad/pending",
            "Library/Application Support/discord/Cache",
            "Library/Application Support/Steam/steamapps/shadercache",
            "Library/Application Support/Adobe/Common/Media Cache Files",
            "Library/Caches/com.getdropbox.dropbox",
            "Library/Caches/com.spotify.client",
            "Library/Caches/us.zoom.xos",
            "Library/Caches/notion.id",
        ] {
            assert!(paths.contains(&home.join(leaf)), "missing {leaf}");
        }
        for excluded in [
            "Library/Application Support/Codex/sessions",
            "Library/Application Support/discord/Local Storage",
            "Library/Application Support/discord/Cookies",
            "Library/Application Support/Steam/steamapps/common",
            "Library/Application Support/Steam/userdata",
            "Library/Application Support/Adobe/Common/Presets",
            ".claude/projects",
            ".codex/sessions",
        ] {
            assert!(!paths.contains(&home.join(excluded)), "{excluded}");
        }
        let rule = rule_for_id("appcache").unwrap();
        let owner = |relative: &str| candidate_owner(rule, &home.join(relative), &home);
        assert_eq!(
            owner("Library/Caches/com.anthropic.claudefordesktop"),
            "Claude Desktop"
        );
        assert_eq!(owner("Library/Logs/Claude"), "Claude Desktop");
        assert_eq!(
            owner("Library/Application Support/Codex/Crashpad/pending"),
            "Codex Desktop"
        );
        assert_eq!(
            owner("Library/Application Support/discord/Cache"),
            "Discord"
        );
        assert_eq!(
            owner("Library/Application Support/Steam/steamapps/shadercache"),
            "Steam"
        );
        assert_eq!(owner("Library/Caches/us.zoom.xos"), "Zoom");
        assert_eq!(owner("Library/Caches/notion.id"), "Notion");
        assert_eq!(
            owner("Library/Application Support/Adobe/Common/Media Cache Files"),
            "Adobe"
        );
        assert_eq!(owner("Library/Caches/com.getdropbox.dropbox"), "Dropbox");
        let tier = |relative: &str| candidate_tier(rule, &home.join(relative));
        assert_eq!(tier("Library/Caches/us.zoom.xos"), Tier::Green);
        assert_eq!(
            tier("Library/Application Support/Steam/steamapps/shadercache"),
            Tier::Yellow
        );
        assert_eq!(tier("Library/Caches/com.spotify.client"), Tier::Yellow);
        assert_eq!(
            tier("Library/Application Support/Adobe/Common/Media Cache Files"),
            Tier::Yellow
        );
        assert_eq!(tier("Library/Caches/com.getdropbox.dropbox"), Tier::Yellow);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn mac_logs_rule_lists_log_children_but_never_diagnostic_reports() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                "Library/Logs/Homebrew",
                "Library/Logs/DiagnosticReports",
                "Library/Logs/CrashReporter",
                "Library/Logs/Claude",
                "Library/Caches/com.apple.QuickLook.thumbnailcache",
                "Library/Group Containers/group.com.apple.coreservices.useractivityd/shared-pasteboard",
                "Library/Group Containers/group.com.apple.coreservices.useractivityd/other",
            ],
        );
        fs::write(home.join("Library/Logs/DiagnosticReports/crash.ips"), b"x").unwrap();
        let old_time = SystemTime::now() - Duration::from_secs(48 * 3600);
        let old_root_log = home.join("Library/Logs/old.log");
        fs::File::create(&old_root_log)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let old_nested_log = home.join("Library/Logs/Homebrew/old.log");
        fs::File::create(&old_nested_log)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let fresh_log = home.join("Library/Logs/fresh.log");
        fs::write(&fresh_log, b"new").unwrap();
        let crash_reporter_log = home.join("Library/Logs/CrashReporter/old.plist");
        fs::File::create(&crash_reporter_log)
            .unwrap()
            .set_modified(old_time)
            .unwrap();
        let paths = rules::paths_for("maclogs", &home);
        assert!(paths.contains(&old_root_log));
        assert!(paths.contains(&old_nested_log));
        assert!(!paths.contains(&fresh_log));
        assert!(!paths.contains(&home.join("Library/Logs/Homebrew")));
        assert!(!paths.contains(&crash_reporter_log));
        assert!(paths.contains(&home.join("Library/Caches/com.apple.QuickLook.thumbnailcache")));
        assert!(paths.contains(&home.join(
            "Library/Group Containers/group.com.apple.coreservices.useractivityd/shared-pasteboard"
        )));
        assert!(paths.contains(&home.join("Library/Logs/DiagnosticReports")));
        assert!(!paths.contains(&home.join("Library/Logs")));
        assert!(!paths.contains(&home.join("Library/Logs/DiagnosticReports/crash.ips")));
        assert!(!paths.contains(&home.join("Library/Logs/Claude")));
        assert!(!paths.contains(
            &home.join("Library/Group Containers/group.com.apple.coreservices.useractivityd/other")
        ));
        assert!(rules::paths_for("appcache", &home).contains(&home.join("Library/Logs/Claude")));
        let rule = rule_for_id("maclogs").unwrap();
        assert_eq!(rule.required_probe, ProbeRequirement::None);
        assert_eq!(rule.tier, Tier::Green);
        assert_eq!(
            candidate_tier(rule, &home.join("Library/Logs/DiagnosticReports")),
            Tier::Yellow
        );
        assert_eq!(
            candidate_tier(
                rule,
                &home.join(
                    "Library/Group Containers/group.com.apple.coreservices.useractivityd/shared-pasteboard"
                )
            ),
            Tier::Yellow
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn review_rules_are_red_manual_and_scanned_as_manual_candidates() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                ".ollama/models",
                ".lmstudio/models",
                "Library/Application Support/MobileSync/Backup",
                ".android/avd",
                "Library/Application Support/Claude/vm_bundles",
                "Library/Application Support/Claude/Cache",
                ".ollama/history",
            ],
        );
        fs::create_dir_all(home.join("Library/Containers/com.docker.docker/Data/vms/0/data"))
            .unwrap();
        fs::write(
            home.join("Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw"),
            b"x",
        )
        .unwrap();
        let models = rules::paths_for("review_models", &home);
        assert!(models.contains(&home.join(".ollama/models")));
        assert!(models.contains(&home.join(".lmstudio/models")));
        assert!(!models.contains(&home.join(".ollama/history")));
        let dev = rules::paths_for("review_dev", &home);
        assert_eq!(dev.len(), 4);
        assert!(dev.contains(&home.join("Library/Application Support/Claude/vm_bundles")));
        assert!(!dev.contains(&home.join("Library/Application Support/Claude/Cache")));
        let models_rule = rule_for_id("review_models").unwrap();
        let dev_rule = rule_for_id("review_dev").unwrap();
        assert_eq!(models_rule.cleanup_category, CleanupCategoryId::ModelCaches);
        assert_eq!(
            dev_rule.cleanup_category,
            CleanupCategoryId::DeveloperCaches
        );
        for rule in [models_rule, dev_rule] {
            assert_eq!(rule.tier, Tier::Red);
            assert_eq!(rule.action, ActionMethod::Manual);
            assert_eq!(rule.supported_on, &["macos"]);
        }
        let state = engine(&home);
        let mut candidates = BTreeMap::new();
        for path in models.into_iter().chain(dev) {
            let rule = if path.ends_with(".ollama/models") || path.ends_with(".lmstudio/models") {
                models_rule
            } else {
                dev_rule
            };
            add_candidate(&state, "snapshot", rule, path, &mut candidates);
        }
        assert_eq!(candidates.len(), 6);
        assert!(candidates
            .values()
            .all(|c| c.tier == Tier::Red && c.action == ActionMethod::Manual));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn new_rules_are_recognised_by_exact_rule_lookup_and_have_owner_mappings() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                "Library/Caches/Google/Chrome",
                ".cache/vite",
                "Library/Caches/com.apple.QuickLook.thumbnailcache",
                ".ollama/models",
                "Library/Application Support/MobileSync/Backup",
            ],
        );
        let lookup = |relative: &str| rules::exact_rule_for_path(&home.join(relative), &home);
        assert_eq!(lookup("Library/Caches/Google/Chrome"), Some("browsers"));
        assert_eq!(lookup(".cache/vite"), Some("devcaches"));
        assert_eq!(
            lookup("Library/Caches/com.apple.QuickLook.thumbnailcache"),
            Some("maclogs")
        );
        assert_eq!(lookup(".ollama/models"), Some("review_models"));
        assert_eq!(
            lookup("Library/Application Support/MobileSync/Backup"),
            Some("review_dev")
        );
        for owner in [
            "Google Chrome",
            "Brave Browser",
            "Microsoft Edge",
            "Chromium",
            "Vivaldi",
            "Firefox",
            "Safari",
            "Discord",
            "Zoom",
            "Telegram",
            "Notion",
            "Obsidian",
            "Steam",
            "Microsoft Teams",
            "Dropbox",
            "Google Drive",
            "OneDrive",
            "Dia",
            "Arc",
            "Claude Desktop",
            "Claude Code",
            "Codex Desktop",
            "Codex CLI",
            "Spotify",
            "Linear",
            "Raycast",
            "Windsurf",
            "Zed",
            "Antigravity",
            "Opera",
            "Zen",
            "Orion",
            "JetBrains",
            "Playwright",
            "CoreSimulator",
            "TypeScript",
            "Vite",
            "Ruff",
            "mypy",
            "Go",
            "Rustup",
            "CocoaPods",
            "Poetry",
            "SwiftPM",
            "Yarn",
            "Cargo",
            "Gradle",
            "Android SDK",
            "Android Studio",
        ] {
            assert!(
                !process_matchers_for_owner(owner).is_empty(),
                "no process matchers for {owner}"
            );
        }
        assert!(process_names_for_owner("Google Chrome").contains(&"Google Chrome Helper"));
        assert!(process_names_for_owner("Firefox").contains(&"firefox"));
        let chrome_cache = home.join("Library/Caches/Google/Chrome");
        assert!(singleton_lock_dirs("Google Chrome", &chrome_cache, &home)
            .contains(&home.join("Library/Application Support/Google/Chrome")));
        assert!(singleton_lock_dirs("Discord", &chrome_cache, &home)
            .contains(&home.join("Library/Application Support/discord")));
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn output_with_timeout_drains_large_stdout_without_deadlock() {
        let mut command = Command::new("sh");
        // 256 KiB exceeds the macOS/Linux OS pipe buffer (~16-64 KiB).
        command
            .arg("-c")
            .arg("dd if=/dev/zero bs=1024 count=256 2>/dev/null | tr '\\0' 'x'");
        let output = output_with_timeout(&mut command, Duration::from_secs(3))
            .expect("large stdout should drain without deadlocking");
        assert!(output.status.success());
        assert_eq!(output.stdout.len(), 256 * 1024);
    }

    #[cfg(unix)]
    #[test]
    fn best_effort_removal_clears_readonly_dir_and_preserves_symlink_target() {
        use std::os::unix::fs::PermissionsExt;

        let root = fixture();
        let outside = root.join("outside-keep.txt");
        fs::write(&outside, b"important").unwrap();
        let cache = root.join("cache");
        let ro_dir = cache.join("readonly");
        fs::create_dir_all(&ro_dir).unwrap();
        let ro_file = ro_dir.join("file.bin");
        fs::write(&ro_file, b"data").unwrap();
        std::os::unix::fs::symlink(&outside, cache.join("link")).unwrap();
        fs::set_permissions(&ro_file, fs::Permissions::from_mode(0o400)).unwrap();
        fs::set_permissions(&ro_dir, fs::Permissions::from_mode(0o500)).unwrap();

        remove_authorized_candidate(&cache, true).unwrap();
        assert!(!cache.exists());
        assert_eq!(fs::read(&outside).unwrap(), b"important");
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn load_exclusions_fails_closed_on_corrupt_json_and_blocks_preflight() {
        let home = fixture();
        let excl = exclusions_path(&home);
        fs::create_dir_all(excl.parent().unwrap()).unwrap();
        fs::write(&excl, b"{not valid json").unwrap();
        assert!(load_exclusions(&home).is_err());

        let cache = home.join("cache");
        fs::create_dir_all(&cache).unwrap();
        let mut state = engine(&home);
        assert!(state.exclusions_error.is_some());
        let candidate = fixture_candidate(cache, "pkg");
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate);
        let err =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .err()
                .expect("preflight must fail closed on corrupt exclusions");
        assert!(err.contains("corrupt"));
        // File must not have been overwritten or removed.
        assert_eq!(fs::read(&excl).unwrap(), b"{not valid json");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn run_history_keeps_active_run_orders_interrupted_and_ignores_tmp() {
        let home = fixture();
        let runs = runs_dir(&home);
        fs::create_dir_all(&runs).unwrap();
        let mut old_done = RunJournal::new_record(1);
        old_done.id = "run-old".into();
        old_done.started_at = 100;
        old_done.completed_at = 110;
        old_done.status = "completed".into();
        persist_run_record(&home, &old_done).unwrap();

        let mut interrupted = RunJournal::new_record(2);
        interrupted.id = "run-mid".into();
        interrupted.started_at = 200;
        interrupted.completed_at = 0;
        interrupted.status = "running".into();
        persist_run_record(&home, &interrupted).unwrap();

        let mut active = RunJournal::new_record(3);
        active.id = "run-live".into();
        active.started_at = 300;
        active.completed_at = 0;
        active.status = "running".into();
        persist_run_record(&home, &active).unwrap();

        fs::write(runs.join(".run-orphan.tmp"), b"{}").unwrap();

        let history = load_run_history_with_active(&home, Some("run-live"));
        assert_eq!(history.len(), 3);
        assert_eq!(history[0].id, "run-live");
        assert_eq!(history[0].status, "running");
        assert_eq!(history[1].id, "run-mid");
        assert_eq!(history[1].status, "interrupted");
        assert_eq!(history[2].id, "run-old");
        assert_eq!(history[2].status, "completed");
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn project_artifacts_allow_internal_symlinks_fixture_keys_monorepo_and_report_empty_root() {
        let home = fixture();
        let repo = home.join("mono");
        let app_dir = repo.join("app");
        let nm = app_dir.join("node_modules");
        let bin = nm.join(".bin");
        let pkg_dir = nm.join("some-pkg");
        fs::create_dir_all(&bin).unwrap();
        fs::create_dir_all(&pkg_dir).unwrap();
        fs::write(app_dir.join("package.json"), br#"{"name":"web"}"#).unwrap();
        fs::write(pkg_dir.join("cli.js"), b"#!/usr/bin/env node\n").unwrap();
        fs::write(pkg_dir.join("fixture.pem"), b"cert").unwrap();
        fs::write(pkg_dir.join("test.key"), b"key").unwrap();
        fs::write(pkg_dir.join(".env.example"), b"A=1").unwrap();
        std::os::unix::fs::symlink(pkg_dir.join("cli.js"), bin.join("some-cli")).unwrap();
        assert!(Command::new("git")
            .args(["init", "-q"])
            .arg(&repo)
            .status()
            .unwrap()
            .success());

        let empty = home.join("empty-folder");
        fs::create_dir_all(&empty).unwrap();

        let state = engine(&home);
        let mut candidates = BTreeMap::new();
        let mut skipped = Vec::new();
        let cancelled = AtomicBool::new(false);
        add_project_artifact_candidates(
            &state,
            "snap",
            &[repo.canonicalize().unwrap(), empty.canonicalize().unwrap()],
            &mut candidates,
            &mut skipped,
            &cancelled,
            &mut |_, _, _| {},
        )
        .unwrap();
        assert_eq!(candidates.len(), 1);
        let candidate = candidates.values().next().unwrap();
        assert_eq!(
            candidate.project_artifact,
            Some(ProjectArtifactKind::NodeModules)
        );
        assert!(candidate.project_git_root.is_some());
        assert!(validate_project_artifact(candidate, &state.home).is_ok());
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("no node_modules"));
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn parse_scope_output_line_ignores_update_banners() {
        let out = "! Corepack is about to download pnpm\nUpdate available\n/Users/dev/Library/pnpm/store/v10\n";
        assert_eq!(
            parse_scope_output_line(out),
            Some("/Users/dev/Library/pnpm/store/v10")
        );
        let win = "notice: hello\r\nC:\\Users\\dev\\AppData\\Local\\pnpm\\store\\v10\r\n";
        assert_eq!(
            parse_scope_output_line(win),
            Some("C:\\Users\\dev\\AppData\\Local\\pnpm\\store\\v10")
        );
    }

    #[test]
    fn breakdown_prefers_measured_delete_over_zero_byte_native_tool_at_same_path() {
        let home = fixture();
        let uv_cache = home.join(".cache/uv");
        fs::create_dir_all(&uv_cache).unwrap();
        let mut native = fixture_candidate(uv_cache.clone(), "pkg");
        native.id = "candidate-1".into(); // sorts before candidate-2
        native.action = ActionMethod::NativeTool;
        native.size = 0;
        native.size_known = false;
        let mut delete = fixture_candidate(uv_cache, "pkg");
        delete.id = "candidate-2".into();
        delete.action = ActionMethod::Delete;
        delete.size = 15_000_000_000;
        delete.size_known = true;
        let mut candidates = BTreeMap::new();
        candidates.insert(native.id.clone(), native);
        candidates.insert(delete.id.clone(), delete);
        let snap =
            cleanup_breakdown_snapshot("s", &home.canonicalize().unwrap(), &candidates, &[], false);
        assert_eq!(snap.categories.len(), 1);
        assert_eq!(snap.categories[0].measured_bytes, 15_000_000_000);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn resolve_executable_preserves_shim_invocation_and_skips_non_executable() {
        use std::os::unix::fs::PermissionsExt;

        let root = fixture();
        let first = root.join("first");
        let second = root.join("second");
        let real = root.join("real-bin");
        fs::create_dir_all(&first).unwrap();
        fs::create_dir_all(&second).unwrap();
        fs::write(&real, b"#!/bin/sh\necho ok\n").unwrap();
        fs::set_permissions(&real, fs::Permissions::from_mode(0o755)).unwrap();
        // Non-executable file earlier on PATH must be skipped.
        let non_exec = first.join("mytool");
        fs::write(&non_exec, b"not exec").unwrap();
        fs::set_permissions(&non_exec, fs::Permissions::from_mode(0o644)).unwrap();
        // Symlink shim later on PATH preserves invocation path.
        let shim = second.join("mytool");
        std::os::unix::fs::symlink(&real, &shim).unwrap();

        let path_env = std::env::join_paths([&first, &second]).unwrap();
        let resolved = resolve_executable("mytool", &path_env).unwrap();
        assert_eq!(resolved.invocation, shim);
        assert_eq!(resolved.canonical, real.canonicalize().unwrap());
        fs::remove_dir_all(root).unwrap();
    }

    #[cfg(target_os = "macos")]
    #[test]
    fn is_protected_and_never_name_handle_case_non_utf8_and_agent_dirs() {
        use std::os::unix::ffi::OsStrExt;
        let home = Path::new("/Users/tester");
        assert!(is_protected(&home.join(".CLAUDE/MEMORY")));
        assert!(is_protected(&home.join(".codex/SKILLS/foo")));
        assert!(is_protected(&home.join(".cursor/rules")));
        assert!(is_protected(&home.join(".gemini")));
        assert!(is_protected(&home.join(".ssh/id_rsa")));
        assert!(is_protected(&home.join("library/keychains")));
        assert!(is_never_name("AGENTS.md"));
        assert!(is_never_name("agents.md"));
        assert!(is_never_name("ID_ED25519"));
        assert!(is_never_name("bun.lock"));
        assert!(is_never_os_name(OsStr::from_bytes(b"bad-\xff-name")));
        // Non-UTF-8 segment between `.claude` and `projects` must NOT collapse into `.claude/projects`.
        let mut tricky = home.join(".claude");
        tricky.push(OsStr::from_bytes(b"seg-\xff"));
        tricky.push("projects");
        assert!(!is_protected(&tricky));
    }

    #[cfg(not(windows))]
    #[test]
    fn rules_env_overrides_and_outside_home_symlink_reporting() {
        let home = fixture();
        let outside = fixture();
        let custom_uv = home.join("custom-uv");
        let custom_go = home.join("custom-go");
        let custom_ollama = home.join("custom-ollama");
        let ext_cache = outside.join("ext-brew");
        let link_target = home.join("real-pip");
        let link_pip = home.join(".cache/pip");
        make_dirs(
            &home,
            &[
                "custom-uv",
                "custom-go",
                "custom-ollama",
                "real-pip",
                ".cache",
            ],
        );
        fs::create_dir_all(&ext_cache).unwrap();
        std::os::unix::fs::symlink(&link_target, &link_pip).unwrap();

        let env = rules::RuleEnv::from_pairs([
            ("UV_CACHE_DIR", custom_uv.to_string_lossy().to_string()),
            ("GOCACHE", custom_go.to_string_lossy().to_string()),
            ("OLLAMA_MODELS", custom_ollama.to_string_lossy().to_string()),
            ("HOMEBREW_CACHE", ext_cache.to_string_lossy().to_string()),
        ]);
        let mut state = EngineState::with_env(home.canonicalize().unwrap(), env);
        let snap = scan_snapshot(&mut state, &[], None);
        let found: Vec<&str> = snap
            .categories
            .iter()
            .flat_map(|c| c.entries.iter().map(|e| e.path.as_str()))
            .collect();
        assert!(found.iter().any(|p| p.ends_with("custom-uv")));
        assert!(found.iter().any(|p| p.ends_with("custom-go")));
        assert!(found.iter().any(|p| p.ends_with("custom-ollama")));
        assert!(snap
            .skipped_roots
            .iter()
            .any(|s| s.contains("ext-brew") && s.contains("outside HOME")));
        assert!(snap
            .skipped_roots
            .iter()
            .any(|s| s.contains("pip") && s.contains("symlink")));
        fs::remove_dir_all(home).unwrap();
        fs::remove_dir_all(outside).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn dia_telegram_pnpm_drivefs_and_sparkle_rules_and_owners() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                "Library/Caches/Dia",
                "Library/Caches/company.thebrowser.dia/org.sparkle-project.Sparkle",
                "Library/Application Support/Dia/User Data/Default/Service Worker/CacheStorage",
                "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-1/postbox/media",
                "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/temp",
                "Library/pnpm/store/v10",
                "Library/Application Support/Google/DriveFS/Logs",
                "Library/Application Support/Google/DriveFS/12345/content_cache",
                "Library/Application Support/Google/DriveFS/12345/thumbnails_cache",
                "Library/Caches/orca-updater",
                "Library/Caches/com.example.App/org.sparkle-project.Sparkle",
            ],
        );
        let app = rule_for_id("appcache").unwrap();
        let pkg = rule_for_id("pkg").unwrap();
        let app_paths = rules::paths_for("appcache", &home);
        assert!(app_paths.contains(&home.join("Library/Caches/Dia")));
        assert!(app_paths.contains(&home.join("Library/Caches/company.thebrowser.dia")));
        assert!(!app_paths.contains(
            &home.join("Library/Caches/company.thebrowser.dia/org.sparkle-project.Sparkle")
        ));
        assert!(app_paths
            .contains(&home.join("Library/Caches/com.example.App/org.sparkle-project.Sparkle")));
        assert!(app_paths.contains(&home.join("Library/Caches/orca-updater")));
        assert!(app_paths.contains(&home.join(
            "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-1/postbox/media"
        )));
        assert!(app_paths.contains(&home.join("Library/Application Support/Google/DriveFS/Logs")));
        assert!(app_paths.contains(
            &home.join("Library/Application Support/Google/DriveFS/12345/thumbnails_cache")
        ));
        assert!(!app_paths.contains(
            &home.join("Library/Application Support/Google/DriveFS/12345/content_cache")
        ));
        assert!(rules::paths_for("review_dev", &home).contains(
            &home.join("Library/Application Support/Google/DriveFS/12345/content_cache")
        ));
        assert!(rules::paths_for("pkg", &home).contains(&home.join("Library/pnpm/store/v10")));
        assert_eq!(
            candidate_owner(
                app,
                &home.join("Library/Caches/company.thebrowser.dia"),
                &home
            ),
            "Dia"
        );
        assert_eq!(
            candidate_owner(
                app,
                &home.join("Library/Caches/company.thebrowser.Browser"),
                &home
            ),
            "Arc"
        );
        assert_eq!(
            candidate_tier(
                app,
                &home.join(
                    "Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-1/postbox/media"
                )
            ),
            Tier::Yellow
        );
        assert_eq!(
            candidate_tier(pkg, &home.join("Library/pnpm/store/v10")),
            Tier::Yellow
        );
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(unix)]
    #[test]
    fn process_snapshot_matches_literals_scopes_dia_vs_arc_and_ignores_ruby() {
        let entries = parse_ps_output(
            "501 100 /Applications/Dia.app/Contents/Frameworks/ArcCore.framework/Helpers/Browser Helper (Aperitif Renderer).app/Contents/MacOS/Browser Helper (Aperitif Renderer)\n\
             501 101 /usr/bin/ruby\n\
             501 102 /Users/tester/.codex/bin/codex\n\
             501 103 /Applications/Adobe Photoshop 2027/Adobe Photoshop 2027.app/Contents/MacOS/Adobe Photoshop 2027\n\
             501 104 /Applications/zoom.us.app/Contents/MacOS/zoom.us\n\
             502 105 /Applications/Slack.app/Contents/MacOS/Slack\n\
             501 106 /Users/tester/Library/Caches/ms-playwright/chromium-1255/chrome-mac-arm64/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing\n",
        );
        assert!(matches!(
            owner_state_from_snapshot("Dia", &entries, 501),
            ProbeState::Busy(_)
        ));
        assert_eq!(
            owner_state_from_snapshot("Arc", &entries, 501),
            ProbeState::Idle
        );
        assert_eq!(
            owner_state_from_snapshot("Homebrew", &entries, 501),
            ProbeState::Idle
        );
        assert_eq!(
            owner_state_from_snapshot("Codex Desktop", &entries, 501),
            ProbeState::Idle
        );
        assert!(matches!(
            owner_state_from_snapshot("Codex CLI", &entries, 501),
            ProbeState::Busy(_)
        ));
        assert!(matches!(
            owner_state_from_snapshot("Adobe", &entries, 501),
            ProbeState::Busy(_)
        ));
        assert!(matches!(
            owner_state_from_snapshot("Zoom", &entries, 501),
            ProbeState::Busy(_)
        ));
        // Other UID (502) does not block current user (501).
        assert_eq!(
            owner_state_from_snapshot("Slack", &entries, 501),
            ProbeState::Idle
        );
        assert!(matches!(
            owner_state_from_snapshot("Playwright", &entries, 501),
            ProbeState::Busy(_)
        ));
        assert_eq!(
            owner_state_from_snapshot("Google Chrome", &entries, 501),
            ProbeState::Idle
        );
        assert!(!process_names_for_owner("Android SDK").contains(&"adb"));
        assert!(!process_names_for_owner("CoreSimulator").contains(&"swift-frontend"));
    }

    #[cfg(not(windows))]
    #[test]
    fn lsof_holders_ignores_read_only_indexers_and_sqlite_uses_bfs() {
        let only_indexers = parse_lsof_holders("p12\ncmdworker_shared\np34\ncbackupd\n");
        assert!(only_indexers.saw_any_entry);
        assert!(only_indexers.holders.is_empty());

        let with_app = parse_lsof_holders("p12\ncmdworker_shared\np56\ncCursor\n");
        assert_eq!(with_app.holders, vec!["Cursor"]);

        let root = fixture();
        let big = root.join("000-big");
        fs::create_dir_all(&big).unwrap();
        for i in 0..2_500 {
            fs::write(big.join(format!("f-{i}")), b"x").unwrap();
        }
        let top_db = root.join("zzz.sqlite");
        fs::write(&top_db, b"db").unwrap();
        // BFS visits depth-1 `zzz.sqlite` before draining 2,500 depth-2 files.
        let families = sqlite_families(&root);
        assert_eq!(families.len(), 1);
        assert_eq!(families[0], vec![top_db]);
        fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn take_clean_plan_preserves_preflight_when_yellow_unconfirmed_and_splits_reason_codes() {
        let home = fixture();
        let path = home.join("yellow-cache");
        fs::write(&path, b"data").unwrap();
        let mut state = engine(&home);
        let mut candidate = fixture_candidate(path.clone(), "hf");
        candidate.tier = Tier::Yellow;
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate.clone());
        let preflight =
            create_preflight_with_probe(&mut state, snapshot_id, vec![id], &FakeProbe::idle())
                .unwrap();
        // Missing `confirm_yellow` must NOT burn the single-use preflight.
        assert!(take_clean_plan(&mut state, &preflight.id, false).is_err());
        assert!(state.preflights.contains_key(&preflight.id));
        let plan = take_clean_plan(&mut state, &preflight.id, true).unwrap();
        assert_eq!(plan.candidates.len(), 1);
        assert!(!state.preflights.contains_key(&preflight.id));

        // Removing the file classifies as `not_found` instead of generic `identity_or_scope_changed`.
        fs::remove_file(&path).unwrap();
        let admission = candidate_admission(
            &candidate,
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        assert_eq!(admission.reason_code, "not_found");
        assert_stable_reason(&admission);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn cold_cache_leaves_skip_owner_probe_and_figma_non_dir_version_is_ignored() {
        let home = fixture();
        make_dirs(
            &home,
            &[
                "Library/Caches/com.figma.Desktop.ShipIt",
                "Library/Application Support/Figma/DesktopProfile/v44",
                "Library/Application Support/Code/CachedExtensionVSIXs",
            ],
        );
        // A regular file named `version` must not become a SingletonLock directory.
        fs::write(
            home.join("Library/Application Support/Figma/DesktopProfile/version"),
            b"44",
        )
        .unwrap();
        let state = engine(&home);
        let dirs = singleton_lock_dirs(
            "Figma",
            &state.home.join("Library/Caches/com.figma.Desktop"),
            &state.home,
        );
        assert!(!dirs
            .iter()
            .any(|d| d.file_name().is_some_and(|n| n == "version")));
        assert!(dirs
            .iter()
            .any(|d| d.file_name().is_some_and(|n| n == "v44")));

        let mut candidates = BTreeMap::new();
        add_candidate(
            &state,
            "s1",
            rule_for_id("editors").unwrap(),
            state
                .home
                .join("Library/Application Support/Code/CachedExtensionVSIXs"),
            &mut candidates,
        );
        let c = candidates.values().next().unwrap();
        assert_eq!(c.required_probe, ProbeRequirement::None);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn lsof_sqlite_args_ands_uid_and_disables_command_truncation() {
        let args = lsof_sqlite_args("501");
        assert_eq!(
            args,
            ["-n", "-P", "-a", "+c", "0", "-u", "501", "-w", "-Fpc", "--"]
        );
        assert!(args.contains(&"-a"));
        assert!(args.windows(2).any(|w| w == ["+c", "0"]));
        assert!(args.windows(2).any(|w| w == ["-u", "501"]));
        assert_eq!(args.last(), Some(&"--"));
    }

    #[cfg(unix)]
    #[test]
    fn safari_and_arc_ignore_background_bundle_services_only() {
        let entries = parse_ps_output(
            "501 10 /System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app/Contents/PlugIns/SafariWidgetExtension.appex/Contents/MacOS/SafariWidgetExtension\n\
             501 11 /Applications/Safari.app/Contents/XPCServices/com.apple.Safari.SandboxBroker.xpc/Contents/MacOS/com.apple.Safari.SandboxBroker\n\
             501 12 /Applications/Safari.app/Contents/Library/LoginItems/Helper.app/Contents/MacOS/Helper\n\
             501 13 /Applications/Safari.app/Contents/Frameworks/crashpad_handler\n\
             501 14 /Applications/Safari.app/Contents/Frameworks/Squirrel.framework/Resources/ShipIt\n\
             501 15 /Applications/Arc.app/Contents/Frameworks/Arc Helper.app/Contents/MacOS/Arc Helper\n",
        );
        assert_eq!(
            owner_state_from_snapshot("Safari", &entries, 501),
            ProbeState::Idle
        );
        assert!(matches!(
            owner_state_from_snapshot("Arc", &entries, 501),
            ProbeState::Busy(_)
        ));
        let safari_app = parse_ps_output("501 20 /Applications/Safari.app/Contents/MacOS/Safari\n");
        assert!(matches!(
            owner_state_from_snapshot("Safari", &safari_app, 501),
            ProbeState::Busy(_)
        ));
        let safari_cryptex = parse_ps_output(
            "501 21 /System/Volumes/Preboot/Cryptexes/App/System/Applications/Safari.app/Contents/MacOS/Safari\n",
        );
        assert!(matches!(
            owner_state_from_snapshot("Safari", &safari_cryptex, 501),
            ProbeState::Busy(_)
        ));
        let under_extensions_dir = parse_ps_output(
            "501 22 /Users/tester/Extensions/Dia.app/Contents/Frameworks/ArcCore.framework/Helpers/Browser Helper (Aperitif Renderer).app/Contents/MacOS/Browser Helper (Aperitif Renderer)\n\
             501 23 /Users/tester/PlugIns/Arc.app/Contents/Frameworks/ArcCore.framework/Helpers/Browser Helper.app/Contents/MacOS/Browser Helper\n",
        );
        assert!(matches!(
            owner_state_from_snapshot("Dia", &under_extensions_dir, 501),
            ProbeState::Busy(_)
        ));
        assert!(matches!(
            owner_state_from_snapshot("Arc", &under_extensions_dir, 501),
            ProbeState::Busy(_)
        ));
    }

    #[cfg(unix)]
    #[test]
    fn playwright_matcher_ignores_standalone_chrome_for_testing() {
        let standalone = parse_ps_output(
            "501 30 /Applications/Google Chrome for Testing.app/Contents/MacOS/Google Chrome for Testing\n\
             501 31 /usr/local/bin/chrome-headless-shell\n",
        );
        assert_eq!(
            owner_state_from_snapshot("Playwright", &standalone, 501),
            ProbeState::Idle
        );
        let managed = parse_ps_output(
            "501 32 /Users/tester/Library/Caches/ms-playwright/chromium-123/Google Chrome for Testing\n",
        );
        assert!(matches!(
            owner_state_from_snapshot("Playwright", &managed, 501),
            ProbeState::Busy(_)
        ));
    }

    #[test]
    fn recheck_reports_clean_not_found_and_rejects_already_consumed_preflight() {
        let home = fixture();
        let parent = home.join("nested");
        fs::create_dir_all(&parent).unwrap();
        let file = parent.join("cache");
        fs::write(&file, b"data").unwrap();
        let mut state = engine(&home);
        let mut candidate = fixture_candidate(file.clone(), "pkg");
        candidate.size = 4_096;
        let id = candidate.id.clone();
        let snapshot_id = snapshot_with_candidate(&mut state, candidate.clone());
        let preflight = create_preflight_with_probe(
            &mut state,
            snapshot_id.clone(),
            vec![id.clone()],
            &FakeProbe::idle(),
        )
        .unwrap();

        fs::remove_dir_all(&parent).unwrap();
        let evaluated = evaluate_preflight_candidates(
            std::slice::from_ref(&candidate),
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        let requested = BTreeSet::from([id.clone()]);
        let revision = state.exclusions.revision;
        let rechecked = commit_recheck_preflight(
            &mut state,
            &preflight.id,
            snapshot_id.clone(),
            requested.clone(),
            revision,
            evaluated,
        )
        .unwrap();
        assert_eq!(rechecked.entries.len(), 0);
        assert_eq!(rechecked.blocked_entries.len(), 1);
        assert_eq!(rechecked.blocked_entries[0].reason_code, "not_found");
        assert!(!rechecked.blocked_entries[0].detail.contains("os error"));
        assert!(!rechecked.blocked_entries[0]
            .detail
            .contains("metadata failed"));
        assert!(!rechecked.blocked_entries[0]
            .detail
            .contains("canonicalize failed"));
        assert_eq!(rechecked.blocked_total, 0);
        assert_eq!(rechecked.requested_count, 1);
        assert_eq!(rechecked.requested_total, 4_096);
        assert!(!state.preflights.contains_key(&preflight.id));

        // If `clean` concurrently consumed the preflight before commit, do not mint a new one.
        let before_count = state.preflights.len();
        state.preflights.remove(&rechecked.id);
        let evaluated_again = evaluate_preflight_candidates(
            std::slice::from_ref(&candidate),
            &state.home,
            &state.exclusions,
            &FakeProbe::idle(),
        );
        let err = commit_recheck_preflight(
            &mut state,
            &rechecked.id,
            snapshot_id,
            requested,
            revision,
            evaluated_again,
        )
        .err()
        .unwrap();
        assert_eq!(err, "preflight is unavailable or already used");
        assert_eq!(state.preflights.len(), before_count - 1);
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn preflight_blocked_entries_are_recorded_as_skipped_in_clean_result_and_totals() {
        struct PerOwnerProbe;
        impl SafetyProbe for PerOwnerProbe {
            fn owner_state(&self, owner: &str) -> ProbeState {
                if owner == "Cursor" {
                    ProbeState::Busy(vec!["Cursor".into()])
                } else {
                    ProbeState::Idle
                }
            }
            fn sqlite_state(&self, _candidate: &Path) -> ProbeState {
                ProbeState::Idle
            }
        }
        let home = fixture();
        let allowed_path = home.join("allowed-cache");
        let blocked_path = home.join("blocked-cache");
        let missing_path = home.join("missing-cache");
        let vanished_path = home.join("vanished-cache");
        fs::write(&allowed_path, b"ok").unwrap();
        fs::write(&blocked_path, b"busy").unwrap();
        fs::write(&missing_path, b"gone-before-preflight").unwrap();
        fs::write(&vanished_path, b"gone-before-clean").unwrap();
        let mut state = engine(&home);
        let mut allowed = fixture_candidate(allowed_path.clone(), "pkg");
        allowed.id = "c-allowed".into();
        allowed.owner = "npm".into();
        allowed.size = 4_096;
        allowed.size_known = true;
        let mut blocked = fixture_candidate(blocked_path.clone(), "editors");
        blocked.id = "c-blocked".into();
        blocked.owner = "Cursor".into();
        blocked.required_probe = ProbeRequirement::Owner;
        blocked.size = 8_192;
        blocked.size_known = true;
        let mut missing = fixture_candidate(missing_path.clone(), "pkg");
        missing.id = "c-missing".into();
        missing.owner = "npm".into();
        missing.size = 16_384;
        missing.size_known = true;
        let mut vanished = fixture_candidate(vanished_path.clone(), "pkg");
        vanished.id = "c-vanished".into();
        vanished.owner = "npm".into();
        vanished.size = 2_048;
        vanished.size_known = false;
        let snapshot_id = "fixture-mixed".to_string();
        allowed.snapshot_id = snapshot_id.clone();
        blocked.snapshot_id = snapshot_id.clone();
        missing.snapshot_id = snapshot_id.clone();
        vanished.snapshot_id = snapshot_id.clone();
        let blocked_canonical = blocked.canonical_path.to_string_lossy().to_string();
        fs::remove_file(&missing_path).unwrap();
        state.snapshots.insert(
            snapshot_id.clone(),
            SnapshotInternal {
                candidates: BTreeMap::from([
                    (allowed.id.clone(), allowed),
                    (blocked.id.clone(), blocked),
                    (missing.id.clone(), missing),
                    (vanished.id.clone(), vanished),
                ]),
            },
        );
        let preflight = create_preflight_with_probe(
            &mut state,
            snapshot_id,
            vec![
                "c-allowed".into(),
                "c-blocked".into(),
                "c-missing".into(),
                "c-vanished".into(),
            ],
            &PerOwnerProbe,
        )
        .unwrap();
        assert_eq!(preflight.total, 6_144);
        assert_eq!(preflight.blocked_total, 8_192);
        assert_eq!(preflight.requested_total, 30_720);
        assert_eq!(preflight.requested_count, 4);
        assert_eq!(
            preflight
                .entries
                .iter()
                .find(|entry| entry.id == "c-allowed")
                .unwrap()
                .owner,
            "npm"
        );
        let blocked_admission = preflight
            .blocked_entries
            .iter()
            .find(|entry| entry.id == "c-blocked")
            .unwrap();
        assert_eq!(blocked_admission.size, 8_192);
        assert!(blocked_admission.size_known);

        fs::remove_file(&vanished_path).unwrap();
        let result =
            clean_engine_with_probe(&mut state, preflight.id, false, &PerOwnerProbe).unwrap();
        assert_eq!(result.deleted.len(), 1);
        assert_eq!(result.skipped, vec![blocked_canonical.clone()]);
        assert!(!allowed_path.exists());
        assert!(blocked_path.exists());
        let skipped_outcome = result
            .outcomes
            .iter()
            .find(|outcome| outcome.id == "c-blocked")
            .expect("blocked entry must be present in outcomes");
        assert_eq!(skipped_outcome.status, "skipped");
        assert_eq!(skipped_outcome.freed, 0);
        assert_eq!(skipped_outcome.remaining, 8_192);
        assert_eq!(skipped_outcome.measurement, "scanEstimate");
        assert_eq!(skipped_outcome.reason_code, "owner_running");
        assert_eq!(skipped_outcome.owner, "Cursor");
        assert_eq!(skipped_outcome.path, blocked_canonical);
        let missing_outcome = result
            .outcomes
            .iter()
            .find(|outcome| outcome.id == "c-missing")
            .expect("preflight not_found entry must be present in outcomes");
        assert_eq!(missing_outcome.status, "skipped");
        assert_eq!(missing_outcome.reason_code, "not_found");
        assert_eq!(missing_outcome.remaining, 0);
        let vanished_outcome = result
            .outcomes
            .iter()
            .find(|outcome| outcome.id == "c-vanished")
            .expect("runtime not_found entry must be present in outcomes");
        assert_eq!(vanished_outcome.status, "skipped");
        assert_eq!(vanished_outcome.reason_code, "not_found");
        assert_eq!(vanished_outcome.remaining, 0);
        assert_eq!(vanished_outcome.measurement, "unknown");
        let history = load_run_history(&state.home);
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].skipped, 1);
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn scan_progress_reports_measuring_stage_and_populates_entry_owner() {
        let home = fixture();
        fs::create_dir_all(home.join(".npm/_cacache")).unwrap();
        fs::write(home.join(".npm/_cacache/item"), b"payload").unwrap();
        let mut state = engine(&home);
        let cancelled = AtomicBool::new(false);
        let mut events = Vec::new();
        let snapshot = scan_snapshot_with_progress(
            &mut state,
            &[],
            Some(vec!["pkg".into()]),
            &cancelled,
            |event| events.push(event),
        )
        .unwrap();
        assert!(events.iter().any(|e| e.stage == "discovering"));
        assert!(events.iter().any(|e| e.stage == "tools"));
        assert!(events
            .iter()
            .any(|e| e.stage == "measuring" && e.total_items >= 1 && e.completed_items >= 1));
        assert!(events.iter().any(|e| e.stage == "finalizing"));
        let entry = &snapshot.categories[0].entries[0];
        assert_eq!(entry.owner, "npm");
        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn map_cache_persists_reloads_and_revalidates_nodes() {
        let home = fixture();
        let canonical = home.canonicalize().unwrap();
        let keep = canonical.join("keep.bin");
        let gone = canonical.join("gone.bin");
        let swap = canonical.join("swap.bin");
        let sub = canonical.join("sub");
        let other = canonical.join("other");
        fs::create_dir_all(&sub).unwrap();
        fs::create_dir_all(&other).unwrap();
        fs::write(&keep, [1u8; 4096]).unwrap();
        fs::write(&gone, [2u8; 4096]).unwrap();
        fs::write(&swap, [3u8; 4096]).unwrap();
        fs::write(sub.join("deep.bin"), [4u8; 4096]).unwrap();

        let cancel = AtomicBool::new(false);
        let mut stats = TreeTraversalStats::default();
        let mut updates = Vec::new();
        let tree = build_node_with_progress(&canonical, 0, 2, 0, &cancel, &mut stats, &mut |u| {
            updates.push(u);
        })
        .unwrap();
        assert!(updates
            .iter()
            .any(|u| u.current_folder.as_deref() == Some("sub")));
        let last = updates.last().unwrap();
        assert!(last.visited_nodes >= 6);
        assert_eq!(last.scanned_bytes, tree.size);

        cancel.store(true, Ordering::Relaxed);
        assert!(create_map_snapshot_with_cancel(
            tree.clone(),
            &canonical,
            &canonical,
            "map-cancelled".into(),
            TreeTraversalStats::default(),
            &cancel,
        )
        .is_err());

        let (snapshot, _) = create_map_snapshot(
            tree,
            &canonical,
            &canonical,
            "map-snapshot-tree-job-1".into(),
            stats,
        );
        save_cached_map_snapshot(&canonical, &canonical, &snapshot);

        fs::remove_file(&gone).unwrap();
        fs::remove_file(&swap).unwrap();
        fs::create_dir_all(&swap).unwrap();

        let store = Mutex::new(BTreeMap::new());
        let next_job = AtomicU64::new(1);
        let reloaded = load_cached_map_snapshot(&canonical, None, &store, &next_job)
            .expect("cached snapshot should load");
        assert!(reloaded.id.starts_with("map-snapshot-cached-"));
        assert_ne!(reloaded.id, "map-snapshot-tree-job-1");
        let reloaded_again = load_cached_map_snapshot(&canonical, None, &store, &next_job)
            .expect("second cached reload should succeed");
        assert_ne!(reloaded_again.id, reloaded.id);
        let keep_node = reloaded
            .root
            .children
            .iter()
            .find(|n| n.name == "keep.bin")
            .unwrap();
        let gone_node = reloaded
            .root
            .children
            .iter()
            .find(|n| n.name == "gone.bin")
            .unwrap();
        let swap_node = reloaded
            .root
            .children
            .iter()
            .find(|n| n.name == "swap.bin")
            .unwrap();
        assert!(keep_node.can_reveal);
        assert!(!gone_node.can_reveal);
        assert!(!swap_node.can_reveal);
        {
            let guard = store.lock().unwrap();
            assert!(resolve_map_node(&guard, "map-snapshot-tree-job-1", &keep_node.id).is_err());
            assert_eq!(
                resolve_map_node(&guard, &reloaded.id, &keep_node.id).unwrap(),
                keep
            );
            assert!(resolve_map_node(&guard, &reloaded.id, &gone_node.id).is_err());
            assert!(resolve_map_node(&guard, &reloaded.id, &swap_node.id).is_err());
        }

        // Mismatched root returns None.
        let other_str = other.to_string_lossy().to_string();
        assert!(
            load_cached_map_snapshot(&canonical, Some(&other_str), &store, &next_job).is_none()
        );

        // Remembered last map folder mismatch returns None when root is omitted.
        let mut prefs = default_preferences();
        prefs.remember_last_map_folder = true;
        prefs.last_map_folder = Some(other_str);
        persist_preferences(&canonical, &prefs).unwrap();
        assert!(load_cached_map_snapshot(&canonical, None, &store, &next_job).is_none());

        // Corrupt cache returns None.
        fs::write(map_cache_path(&canonical), b"{not valid json").unwrap();
        let canonical_str = canonical.to_string_lossy().to_string();
        assert!(
            load_cached_map_snapshot(&canonical, Some(&canonical_str), &store, &next_job).is_none()
        );

        fs::remove_dir_all(home).unwrap();
    }

    #[test]
    fn nested_single_link_candidate_is_zeroed_without_double_counting() {
        let home = fixture();
        let parent = home.join("Library").join("Logs").join("Zed");
        let nested_file = parent.join("Zed.log");
        let nested_dir = parent.join("sub");
        let nested_dir_file = nested_dir.join("child.log");
        fs::create_dir_all(&nested_dir).unwrap();
        fs::write(&nested_file, [7u8; 4096]).unwrap();
        fs::write(&nested_dir_file, [9u8; 8192]).unwrap();
        let expected_total =
            test_expected_disk_bytes(&nested_file) + test_expected_disk_bytes(&nested_dir_file);

        let mut candidates = BTreeMap::new();
        candidates.insert(
            "parent".into(),
            fixture_candidate(parent.clone(), "editors"),
        );
        candidates.insert(
            "nested-file".into(),
            fixture_candidate(nested_file, "maclogs"),
        );
        candidates.insert(
            "nested-dir".into(),
            fixture_candidate(nested_dir, "maclogs"),
        );
        assert!(!assign_candidate_measurements(&mut candidates, &AtomicBool::new(false)).unwrap());
        assert_eq!(candidates["parent"].size, expected_total);
        assert!(candidates["parent"].size_known);
        assert_eq!(candidates["nested-file"].size, 0);
        assert!(candidates["nested-file"].size_known);
        assert_eq!(candidates["nested-dir"].size, 0);
        assert!(candidates["nested-dir"].size_known);

        let breakdown = cleanup_breakdown_snapshot(
            "snap-overlap",
            &home.canonicalize().unwrap(),
            &candidates,
            &[],
            false,
        );
        assert_eq!(breakdown.categories.len(), 1);
        assert_eq!(breakdown.categories[0].measured_bytes, expected_total);
        #[cfg(not(windows))]
        {
            let old = SystemTime::now() - Duration::from_secs(rules::MAC_LOG_MIN_AGE_SECS + 3600);
            let old_log = parent.join("Zed.log");
            fs::File::options()
                .write(true)
                .open(&old_log)
                .unwrap()
                .set_modified(old)
                .unwrap();
            assert!(!rules::paths_for("maclogs", &home).contains(&old_log));
            assert!(rules::paths_for("editors", &home).contains(&parent));
        }
        fs::remove_dir_all(home).unwrap();
    }

    #[cfg(not(windows))]
    #[test]
    fn review_dev_owner_mappings_and_title() {
        let home = Path::new("/Users/tester");
        let rule = rule_for_id("review_dev").unwrap();
        assert_eq!(rule.title, "Data to review manually");
        let cases = [
            (
                "Library/Application Support/Google/DriveFS/12345/content_cache",
                "Google Drive",
            ),
            (
                "Library/Application Support/MobileSync/Backup",
                "iPhone / iPad",
            ),
            ("Library/Developer/Xcode/Archives", "Xcode"),
            (
                "Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw",
                "Docker",
            ),
            (".orbstack/data/data.img", "OrbStack"),
            (".colima/_lima", "Colima"),
            (".android/avd", "Android Studio"),
            (
                "Library/Application Support/Claude/vm_bundles",
                "Claude Desktop",
            ),
            ("Library/Application Support/Unknown/blob", "Developer data"),
        ];
        for (rel, expected) in cases {
            assert_eq!(
                candidate_owner(rule, &home.join(rel), home),
                expected,
                "unexpected owner for {rel}"
            );
        }
    }
}
