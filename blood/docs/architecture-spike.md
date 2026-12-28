# Deslop on Blood (`v0.0.25`) — Wave 0 Architecture Spike Report (`DESLOP-51`)

## 1. Executive Verdict: **GO** (with one documented dependency constraint)

Blood `v0.0.25` is **production-viable for native macOS arm64 desktop development** for Deslop:

- Single native Mach-O arm64 binary (**1.8 MB / 1,841,855 bytes**) linking exclusively Apple system frameworks (`AppKit`, `Metal`, `QuartzCore`, `CoreText`, `CoreGraphics`, `ImageIO`, `UniformTypeIdentifiers`, `Carbon`, `CoreVideo`, `IOSurface`, `Foundation`, `Security`, `UserNotifications`, `CoreFoundation`, `libSystem`, `libobjc`) — **56% smaller** than the current Tauri Mach-O binary (`4,191,344` bytes / `4.4 MB` `.app`) with zero WebView/Chromium overhead.
- Native Cyrillic + English text shaping, `ui.kit.rolling_number` (`Odometer`), interactive GPU Treemap `v.canvas` (`tri_solid` + `line` + `v.on_input`), `ui.desktop` dialogs & links (with deterministic `Host.Memory` test double), structured background worker threads (`std.tasks.PoolTasks` + `ui.inbox.TicketTable` + `std.sync.Channel`), and **0 heap allocations per steady-state UI frame** all compile, pass headless tests, lint with 0 findings, and launch cleanly on macOS arm64.
- **One upstream v0.0.25 constraint found and mitigated:** Do **not** depend on `pkg/objc` or `pkg/ui.inbox.darwin` as external `.Blood` dependencies. In `v0.0.25`, `pkg/objc/class_builder.blood` declares 7 functions with `needs { std.Unsafe }`, which workspace-wide `blood check` rejects in external packages (`service_wiring: external dependency may never hold .Unsafe`). Use pure-Blood **`ui.inbox`** (`ui.inbox.TicketTable`, `caps: []`, zero FFI) paired with bounded `std.sync.Channel` + `cmds.after(...)` (or `ui.app.Runner` + `Shell.fd` self-pipe for zero-polling wakeups in Wave 3).

---

## 2. Environment & Exact Measurements

| Metric | Measured Value | Notes |
|---|---|---|
| Host OS | macOS 26.6.2 (Build `25G83`, `arm64-apple-darwin`) | Apple Silicon |
| Compiler / Toolchain | `blood 0.0.25 (store vintage #e480e909)` | Pinned in `blood/workspace.blood` |
| C/ObjC Compiler | Apple clang 21.0.0 (`clang-2100.5.3.3`) | Compiles `ui` (`13` ObjC/C files) + `ui.desktop` (`4` ObjC/C files) |
| Verified external deps | `13` locked packages (`blood/package.lock`) | Only `ui`, `ui.app`, `ui.desktop` carry FFI |
| Release binary size (`deslop_app.main`) | **1,841,855 bytes (1.76 MiB / 1.8 MB)** | Mach-O 64-bit `arm64`; Tauri baseline binary is `4,191,344` bytes (`4.00 MiB`) |
| Cold release build (`blood build -o ...`) | **16.83 s** real (`30.44 s` user, `4.24 s` sys) | Includes full `-O3` LLVM + Metal/AppKit ObjC compile & link |
| Cold `blood check` (full workspace) | **5.79 s** real | `ok: check` (0 errors) |
| Incremental `blood check` | **1.20 s** real | `ok: check` (0 errors) |
| `blood lint` (full workspace) | **0.31 s** real | `ok: 0 lint findings` (0 errors, 0 warnings, 0 advice) |
| `blood test` (13 tests: 8 model + 5 UI/worker) | **12.41 s** real (6 native executed + 7 cached) | `13/13 passed, 0 failed, 0 skipped, 0 refused` |
| Steady-state UI frame allocations | **0 heap allocs** (`std.perf.heap_allocs() == before`) | Verified after 2 warmups + `w.invalidate()` in `app_tests.blood` |
| Hot-path `@budget(max_heap_allocs: 0)` | **Verified** | Enforced on `hit_test_tile` + `Odometer.update` wrapper |
| Live binary smoke check | **PASS** | `--check-startup` prints `deslop_app startup ok` (exit 0); live Metal/AppKit `1040×700` window stayed alive cleanly with empty stderr and exited cleanly on `SIGTERM` |

---

## 3. Verified Capabilities Checklist

| Capability | Status | Evidence |
|---|---|---|
| Workspace & capability isolation | **PASS** | `blood/workspace.blood` pins `toolchain: "0.0.25"`; `deslop_model` has `caps: []` (zero host/FFI access); `deslop_app` holds minimal `[.Scheduler, .Clock, .Env, .Stdio]` |
| Persisted JSON schema compatibility | **PASS** | Round-trip tests verified against exact real files from `~/Library/Application Support/Deslop/preferences.json` and `runs/run-*.json`, plus `cleanup-exclusions.json`, `map-snapshot.json` (recursive `MapNode`), `ScanSnapshot`, `Preflight`, `CleanResult` (`reinstall` as `[["owner","instruction"]]`), `DiskInfo` |
| Native Cyrillic + English text + live RU/EN toggle | **PASS** | Verified in `ui.Window.headless(.Dark)` at `1040×700` and `920×620`; switch toggles `.Ru <-> .En` cleanly |
| `ui.kit.rolling_number` (`Odometer`) | **PASS** | Verified in `draw_spike` and under `@budget(max_heap_allocs: 0)` |
| Interactive GPU Treemap (`v.canvas`) | **PASS** | 6 color-coded rectangles painted via `c.tri_solid` (14 tris) + `c.line` (24 strokes), `dropped == 0`; pointer `.Move` hover and `.Down` click verified on `ui.FakeShell` via `v.on_input` |
| Background worker + `ui.inbox` + cancel + `w.invalidate()` | **PASS** | `scope { fork { run_worker_loop(...) } }` on `std.tasks.PoolTasks` stages 5 scan phases through `std.sync.Mutex<WorkerProgress>`, delivers POD `(Ticket, Outcome)` via `std.sync.Channel` into `ui.inbox.TicketTable`, handles cancellation (`FinishStatus.Cancelled`), and repaints cleanly after `w.invalidate()` |
| `ui.desktop` integration | **PASS** | Folder picker (`open_files` with `can_choose_directories: true`) and allowlisted link (`open_url`) wired against `ui.desktop.Host.Live` in `main` and asserted deterministically via `ui.desktop.Host.Memory` + `MemoryDesktopCtrl` in tests |

> [!NOTE]
> **Treemap scaling note for Wave 3:** `ui.canvas.Ctx` caps a single `v.canvas` box at `CTX_TRIS = 128` triangles (64 rectangles) and `CTX_STROKES = 256` strokes (64 bordered rectangles). For full disk-map trees with >64 visible tiles, Wave 3 should either render tile fills with `View.tris(slice)` (unbounded triangle mesh attached to a container, keeping `v.canvas` for hover/selection overlays) or cap visible treemap cells + aggregate tail nodes (`is_aggregate: true`), matching Deslop's existing treemap aggregation model.

---

## 4. FFI & Platform Gap Matrix for Wave 1 (`deslop_platform`)

Blood `v0.0.25`'s `std.sys`, `std.os`, and `ui.desktop` already cover roughly **90%** of Deslop's platform surface. Wave 1 (`deslop_platform`) needs only a **very narrow Darwin FFI surface** (~3 POSIX symbols + 1 small CoreFoundation C shim).

| Deslop Requirement | Service Op (`deslop_model`) | Covered by Blood `v0.0.25` `std` / `ui.desktop`? | Wave 1 (`deslop_platform`) Implementation Strategy |
|---|---|---|---|
| `lstat` + `(st_dev, st_ino)` identity + `st_blocks * 512` + macOS `SF_DATALESS` (`0x4000_0000`) | `PlatformFs.lstat` | **YES (`std.os` + `std.sys`)** — `std.os.lstat(path) -> std.sys.CStat` + `std.sys.stat_dev`, `stat_ino`, `stat_blocks`, `stat_flags` (Darwin word 14 >> 32), `stat_mode`, `stat_size`, `stat_mtime`, `stat_nlink` | Pure Blood over `std.os.Libc` (`std.os.lstat` + `std.sys.stat_*`). No custom C needed! |
| Directory listing (skipping `.`/`..`, UTF-8-safe) | `PlatformFs.list_dir` | **YES (`std.os` / `std.sys.Fs`)** — `std.os.list_dir_lossless` uses Darwin `__getdirentries64` bulk reads + `AT_SYMLINK_NOFOLLOW` fallback for `DT_UNKNOWN` | Wrap `std.os.list_dir_lossless` (fail closed on `invalid` non-UTF-8 entries where `NEVER_NAMES` applies) |
| `open(..., O_RDONLY \| O_NOFOLLOW \| O_CLOEXEC)` + `fstat` + bounded read + `close` | `PlatformFs.open_nofollow`, `fstat_handle`, `read_handle`, `close_handle` | **YES (`std.os`)** — `std.os.open(path, O_RDONLY \| o_nofollow() \| O_CLOEXEC, 0)`, `std.os.DirFd.open_dir_nofollow`, `std.os.DirFd.fstatat`, `std.os.read`, `std.os.close_quiet` | Pure Blood over `std.os.Libc` + `std.os.Fd`; wrap raw fd in `deslop_model.FileHandle.from_raw` |
| `readlink` & canonical path resolution | `PlatformFs.read_link`, `canonicalize` | **YES (`std.sys.Fs` / `std.os`)** — `std.sys.Fs.read_link`, `std.sys.Fs.resolve`, `std.os.readlinkat` | Direct delegation to `std.sys.Fs` / `std.os` |
| Unlink file / rmdir empty dir without following symlinks | `PlatformFs.unlink_nofollow`, `rmdir_nofollow` | **YES (`std.os`)** — `std.os.DirFd.open_dir_nofollow` on parent + `DirFd.unlink_at(rel, 0)` / `DirFd.unlink_at(rel, AT_REMOVEDIR)` | Pure Blood `DirFd` parent-relative `unlinkat` (TOCTOU-hardened!) |
| Atomic file write with `fsync` + parent dir `fsync` | `PlatformFs.write_atomic_fsync` | **YES (`std.sys.Fs` / `std.os`)** — `std.sys.Fs.write` delegates to `std.os.save_atomic` (sibling temp + `fsync` + atomic rename + parent `fsync`) | Direct delegation to `std.sys.Fs.write` (map `ENOSPC` / `IoKind` -> `FsError.StorageFull`) |
| `chmod_writable` without following symlinks | `PlatformFs.chmod_writable` | **PARTIAL** — `std.os.fchmod(raw_fd, mode)` exists, but `fchmodat` is `priv` inside `std.os.unix` | **Thin Darwin FFI (1 symbol):** `extern service` binding `fchmodat(AT_FDCWD, path, mode, AT_SYMLINK_NOFOLLOW)` (handles `0o000` read-only entries that cannot be opened `O_RDONLY`) |
| Effective UID (`geteuid`) | `ProcessProbe.current_uid` | **NO** — `geteuid` is `priv` in `std.os.unix` | **Thin Darwin FFI (1 symbol):** `extern service` binding `geteuid() -> u32` |
| Process snapshot & PID lookup | `ProcessProbe.snapshot`, `lookup_pid` | **YES via `std.sys.Process`** (`/bin/ps -axo uid=,pid=,comm=` + `/usr/sbin/lsof`) | Either run `/bin/ps` with `Command.timeout_ns` (matches Rust 1:1, zero FFI) or optionally bind `<libproc.h>` `proc_listpids`/`proc_pidpath` via C shim if profiling shows `/bin/ps` overhead |
| Command execution with wall-clock timeout & custom `PATH` | `ProcessProbe.run_command`, `augmented_path` | **YES (`std.sys.Process`)** — `std.sys.Command` natively supports `timeout_ns: u64` (kills child on timeout -> `IoKind.TimedOut`) and `env: Option<Vec<str>>` | Pure Blood over `std.sys.Process.run_status`; construct `augmented_path` via `std.sys.Env` |
| Volume `statvfs` (`total`, `free`, mount/volume id) | `VolumeInfo.statvfs` | **NO** — `std.os` only has Linux `fstatfs` syscall for `f_type` | **Thin Darwin FFI (1 symbol):** `extern service` binding `statvfs(path, mut buf)` (or `statfs` to get both `f_mntfromname` volume ID and `f_blocks`/`f_bavail` in one syscall, avoiding spawning `/bin/df`!) |
| macOS APFS purgeable capacity (`kCFURLVolumeAvailableCapacityForImportantUsageKey`) | `VolumeInfo.apfs_purgeable_bytes` | **NO** | **Tiny C shim (~35 lines in `deslop_platform`)** linking `frameworks: ["CoreFoundation"]` exposing `deslop_apfs_important_available(path, len, *out_bytes) -> i32` |
| macOS APFS local snapshot count | `VolumeInfo.apfs_local_snapshot_count` | **YES via `std.sys.Process`** — `/usr/bin/tmutil listlocalsnapshots /` with `timeout_ns` | Pure Blood over `std.sys.Process` + parser (matches Rust `parse_tmutil_local_snapshots`) |
| Full Disk Access (FDA) TCC probe | `DesktopBridge.probe_full_disk_access` | **YES (`std.sys.Fs` / `std.os`)** — `lstat` + `list_dir`/`open` on the 7 TCC probe paths | Pure Blood over `PlatformFs` / `std.sys.Fs` checking `PermissionDenied` |
| Reveal in Finder | `DesktopBridge.reveal_in_finder` | **YES (`ui.desktop`)** — `ui.desktop.reveal_file(path)` uses `NSWorkspace.activateFileViewerSelectingURLs:` | Direct delegation to `ui.desktop.reveal_file` |
| Folder picker (`NSOpenPanel`) | `DesktopBridge.pick_folders` | **YES (`ui.desktop`)** — `ui.desktop.open_files(OpenFileOptions { can_choose_files: false, can_choose_directories: true, ... })` | Direct delegation to `ui.desktop.open_files` |
| Allowlisted external links (`NSWorkspace`) | `DesktopBridge.open_external_link` | **YES (`ui.desktop`)** — `ui.desktop.open_url(url)` validates `https://` scheme without a shell | Map `ExternalLinkKind` -> hardcoded allowlist URL -> `ui.desktop.open_url` |
| Open Activity Monitor | `DesktopBridge.open_activity_monitor` | **YES via `std.sys.Process`** — `/usr/bin/open -b com.apple.ActivityMonitor` | Pure Blood over `std.sys.Process` (matches Rust 1:1) |

**Total Wave 1 FFI budget:** `deslop_platform` needs only `ffi: Ffi { symbols: ["geteuid", "fchmodat", "statfs", "deslop_apfs_*"], macos: Link { c_sources: ["c/apfs_mac.c"], frameworks: ["CoreFoundation"] } }`. Zero dependency on `pkg/objc`!

---

## 5. `deslop_model` Signatures (`blood map --sig pkg/deslop_model`)

### Open Service Interfaces (`pkg/deslop_model/src/services.blood`)

```blood
pub linear struct FileHandle { priv raw: i32 }
pub fn FileHandle.from_raw(raw: i32) -> FileHandle
pub fn FileHandle.raw(handle: FileHandle) -> i32
pub fn FileHandle.into_raw(move handle: FileHandle) -> i32

pub shareable service PlatformFs {
    fn lstat(path: str) -> FileStat fails { FsError }
    fn list_dir(dir: str) -> Vec<DirItem> fails { FsError }
    fn open_nofollow(path: str) -> FileHandle fails { FsError }
    fn fstat_handle(handle: FileHandle) -> FileStat fails { FsError }
    fn read_handle(handle: FileHandle, max_bytes: u64) -> Vec<u8> fails { FsError }
    fn close_handle(move handle: FileHandle) fails { FsError }
    fn close_handle_quiet(move handle: FileHandle)
    fn read_link(path: str) -> str fails { FsError }
    fn canonicalize(path: str) -> str fails { FsError }
    fn chmod_writable(path: str) fails { FsError }
    fn unlink_nofollow(path: str) fails { FsError }
    fn rmdir_nofollow(path: str) fails { FsError }
    fn write_atomic_fsync(path: str, data: [u8]) fails { FsError }
}

pub shareable service ProcessProbe {
    fn snapshot() -> Vec<ProcessEntry> fails { ProcessError }
    fn lookup_pid(pid: u32) -> Option<ProcessEntry> fails { ProcessError }
    fn current_uid() -> u32
    fn run_command(
        program: str,
        args: [str],
        timeout_ms: u64,
        extra_path: Option<str>,
    ) -> CommandOutput fails { ProcessError }
    fn augmented_path(home: str) -> str
}

pub shareable service VolumeInfo {
    fn statvfs(path: str) -> VolumeStats fails { VolumeError }
    fn apfs_purgeable_bytes(path: str, free_bytes: u64) -> Option<u64>
    fn apfs_local_snapshot_count() -> Option<u64>
}

pub service DesktopBridge {
    fn platform() -> PlatformKind
    fn probe_full_disk_access(home: str) -> FullDiskAccessStatus
    fn reveal_in_finder(path: str) fails { DesktopError }
    fn open_activity_monitor() fails { DesktopError }
    fn pick_folders(
        title: str,
        start_dir: Option<str>,
        allows_multiple: bool,
    ) -> Option<Vec<str>> fails { DesktopError }
    fn open_external_link(kind: ExternalLinkKind) fails { DesktopError }
}
```

### Full `blood map --sig pkg/deslop_model` Output

```text
pkg/deslop_model/src/services.blood:
  pub service DesktopBridge
  pub enum DesktopError
  impl Eq for deslop_model.DesktopError
  impl Eq for deslop_model.FsError
  impl Eq for deslop_model.ProcessError
  impl Eq for deslop_model.VolumeError
  pub linear struct FileHandle
  pub fn FileHandle.from_raw(raw: i32) -> FileHandle
  pub fn FileHandle.into_raw(move handle: FileHandle) -> i32
  pub fn FileHandle.raw(handle: FileHandle) -> i32
  pub enum FsError
  pub shareable service PlatformFs
  pub enum ProcessError
  pub shareable service ProcessProbe
  impl Show for deslop_model.DesktopError
  impl Show for deslop_model.FsError
  impl Show for deslop_model.ProcessError
  impl Show for deslop_model.VolumeError
  pub enum VolumeError
  pub shareable service VolumeInfo

pkg/deslop_model/src/types.blood:
  pub const EXCLUSIONS_SCHEMA_VERSION: u32
  pub const MAP_CACHE_SCHEMA_VERSION: u32
  pub const PREFERENCES_SCHEMA_VERSION: u32
  pub const RUN_SCHEMA_VERSION: u8
  pub struct Admission                         // @derive(Eq, Show, std.Json) camelCase
  pub enum AdmissionReasonCode                 // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub enum AdmissionState                      // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub struct AppInfo                           // @derive(Eq, Show, std.Json)
  pub struct AppPreferences                    // @derive(Eq, Show, std.Json) camelCase
  pub struct AppPreferencesPatch               // @derive(Eq, Show, std.Json) camelCase + omit_empty
  pub enum Appearance                          // @derive(Copy, Eq, Hash, Show, std.Json) lowercase
  pub struct CachedMapSnapshot                 // @derive(Eq, Show, std.Json)
  pub struct CandidateOutcome                  // @derive(Eq, Show, std.Json)
  pub enum CandidateOutcomeStatus              // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub struct Category                          // @derive(Eq, Show, std.Json)
  pub struct CleanResult                       // @derive(Eq, Show, std.Json)
  pub struct CleanupBreakdownCategory          // @derive(Copy, Eq, Show, std.Json) camelCase
  pub struct CleanupBreakdownSnapshot          // @derive(Eq, Show, std.Json) camelCase
  pub enum CleanupCategoryId                   // @derive(Copy, Eq, Ord, Hash, Show, std.Json) camelCase
  pub struct CleanupExclusion                  // @derive(Eq, Show, std.Json) camelCase
  pub struct CommandOutput                     // @derive(Eq, Show)
  pub struct DirItem                           // @derive(Eq, Show)
  pub struct DiskInfo                          // @derive(Copy, Eq, Show, std.Json)
  pub struct Entry                             // @derive(Eq, Show, std.Json)
  pub struct ExclusionsDocument                // @derive(Eq, Show, std.Json) camelCase
  pub struct ExternalLinkAvailability          // @derive(Copy, Eq, Show, std.Json)
  pub enum ExternalLinkKind                    // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub struct FileIdentity                      // @derive(Copy, Eq, Hash, Show)
  pub fn FileIdentity.from_posix(volume: u64, inode: u64, is_dir: bool) -> FileIdentity
  pub enum FileKind                            // @derive(Copy, Eq, Hash, Show)
  pub struct FileStat                          // @derive(Eq, Show) (72B, intentionally non-Copy)
  pub enum FullDiskAccessState                 // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub struct FullDiskAccessStatus              // @derive(Eq, Show, std.Json) camelCase
  pub struct MapNode                           // @derive(Eq, Show, std.Json) recursive Vec<MapNode>
  pub struct MapSnapshot                       // @derive(Eq, Show, std.Json)
  pub enum MeasurementKind                     // @derive(Copy, Eq, Hash, Show, std.Json) camelCase
  pub enum PlatformKind                        // @derive(Copy, Eq, Hash, Show, std.Json) lowercase
  pub struct PreferencesResponse               // @derive(Eq, Show, std.Json) camelCase
  pub struct Preflight                         // @derive(Eq, Show, std.Json)
  pub struct ProcessEntry                      // @derive(Eq, Show)
  pub struct ReinstallHint                     // @derive(Eq, Show) + custom std.Json as [owner, instruction]
  pub struct RunAction                         // @derive(Eq, Show, std.Json) camelCase
  pub struct RunRecord                         // @derive(Eq, Show, std.Json)
  pub enum RunStatus                           // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub enum SafeCandidateSelection              // @derive(Copy, Eq, Hash, Show, std.Json) camelCase
  pub struct ScanJobStatus                     // @derive(Eq, Show, std.Json)
  pub enum ScanPhase                           // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub struct ScanSnapshot                      // @derive(Eq, Show, std.Json)
  pub enum ScanStage                           // @derive(Copy, Eq, Hash, Show, std.Json) snake_case
  pub enum SizeUnits                           // @derive(Copy, Eq, Hash, Show, std.Json) lowercase
  pub enum SupportedLocale                     // @derive(Copy, Eq, Hash, Show, std.Json) lowercase
  pub enum Tier                                // @derive(Copy, Eq, Ord, Hash, Show, std.Json) UPPERCASE
  pub struct TreeJobStatus                     // @derive(Eq, Show, std.Json)
  pub struct VolumeStats                       // @derive(Eq, Show)
  pub fn VolumeStats.unknown() -> VolumeStats
```

---

## 6. Compiler, Stdlib & UI Quirks Hit During Wave 0 (Avoid in Waves 1–3)

1. **Avoid `pkg/objc` & `pkg/ui.inbox.darwin` as external `.Blood` deps (`v0.0.25`):**
   - `pkg/objc/class_builder.blood` uses `needs { std.Unsafe }`, which causes bare `blood check` (whole-workspace check) to fail with 7 `service_wiring` refusals when `objc` is fetched externally (`blood check pkg/...` skips unchecked external items, masking it until bare `blood check` runs).
   - **Fix:** Use pure-Blood `ui.inbox` (`TicketTable`, `caps: []`) + `std.sync.Channel` for cross-thread completions; keep any needed macOS C/CoreFoundation FFI inside local workspace package `deslop_platform`.
2. **Tuples `(A, B)` do not implement `std.Json`:**
   - `@derive(std.Json)` refuses `Vec<(str, str)>` (`has no Json impl`).
   - **Fix:** Wrap fixed-arity JSON arrays in a named struct (`ReinstallHint`) with a custom `impl std.Json` delegating to `Vec<str>` (verifying `len() == 2`). Note: omit `from {}` on `impl` method headers — `from` is only legal on `fn`, `service`, and `trait` declarations.
3. **Recursive `@derive(std.Json)` structs over `Vec<Self>` work natively:**
   - `MapNode { children: Vec<MapNode> }` derived and round-tripped cleanly with zero manual JSON code.
4. **Linear types + early `?` exits require `defer` cleanup:**
   - Both `FileHandle` (returned by `PlatformFs.open_nofollow`) and `Task<T, E>` (returned by `fork { ... }`) are `linear`. Any `?` between creation and consumption triggers `linear_not_consumed`. Always register `defer PlatformFs.close_handle_quiet(move fh)` immediately after open, and consume `fork` handles on all paths (avoid `?` inside `scope` before `Task.join`).
5. **`provide` takes layers/bundles, not services:**
   - Writing `provide { std.sys.Env, std.sys.Stdio }` fails with `unsupported construct: provide`. Always `provide { std.sys.Host }` (lazy per-capability billing) and, for `ui.desktop`, provide both `ui.desktop.DesktopSys` and `ui.desktop.Host.Live`.
6. **UI callback signature split (`ui.app.run` vs `ui.Scene.input_with`):**
   - `ui.app.run` expects `on: (mut S, move Msg, mut ui.Cmds<Msg>) -> ()`.
   - `ui.Scene.input_with` (headless tests) expects `on: (mut A, move Msg, move ui.Cmds<Msg>) -> ui.Cmds<Msg>`.
7. **`ui.InputEvent.x` and `.y` are already node-local:**
   - `step.blood`'s `make_pos_ev` already subtracts `(ev.rect.x, ev.rect.y)` before calling `v.on_input`. Do **not** subtract `ev.rect.x` / `ev.rect.y` again inside canvas hit-testers.
8. **`ui.Style`, `ui.Font`, `ui.Justify`, and `ui.kit.switch` exact spellings:**
   - Borders use `border_w: 1.0, border: .Some(t.border)` (there is no `ui.Border`).
   - Explicit font size uses `ui.Font { size_pt: 22.0, face: ui.FACE_SEMIBOLD }` (not `size`).
   - Main-axis spacing uses `ui.Justify.SpaceBetween` (not `.Between`).
   - `ui.kit.switch(mut v, "key", ...)` defaults to `w: .Fill` and places its clickable button at `.child("action")`. Inside a `w: .Hug` row, wrap it in a fixed-width container (`ui.Box { w: .Fixed { pt: 136.0 } }`), and target `.child("key").child("action")` in headless `.Activate` tests.
9. **Lint hygiene (`blood lint`):**
   - Structs `> 64` bytes (like `FileStat`, 72 B) trigger `large_copy_struct` if deriving `Copy` — drop `Copy` (parameters borrow by default).
   - Never use `std.tasks.sleep` in tests (`sleep_in_test` warning) — wait directly on `Channel.recv()` / `WaitFlag` or provide `Tasks.Deterministic`.
   - Never discard `let _ = try expr` (`silent_try_discard` advice) — handle errors explicitly in `try { ... } catch { ... }` or expose a dedicated infallible op.
   - To achieve **0 heap allocations per steady-state UI frame**, pre-format dynamic interpolated strings (`"${n} MB"`) inside state updates (`on`) rather than inside `draw`.
