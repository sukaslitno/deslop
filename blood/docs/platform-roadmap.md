# Deslop on Blood — Phase 2 Cross-Platform Roadmap (Linux & Windows)

> **Scope:** Phase 1 delivers native **macOS 15+ Apple Silicon (`arm64`)** on Blood `v0.0.25`. This document specifies the exact architecture, upstream dependencies, FFI boundaries, and packaging work required to bring Linux (`x86_64` / `arm64`) and Windows (`x86_64`) to parity without breaking `deslop_model` or `deslop_engine` contracts.

---

## 1. Current Baseline (Phase 1 — Verified Ground Truth)

All core business logic (`deslop_model`, `deslop_rules`, `deslop_engine`, `deslop_map`, `deslop_i18n`, `deslop_qa`) is already **pure Blood** parameterized over four open service contracts in `blood/pkg/deslop_model/src/services.blood`:

- `PlatformFs` — `lstat`, `list_dir`, `open_nofollow`, `fstat_handle`, `read_handle`, `close_handle`, `read_link`, `canonicalize`, `chmod_writable`, `unlink_nofollow`, `rmdir_nofollow`, `write_atomic_fsync`
- `ProcessProbe` — `snapshot`, `lookup_pid`, `current_uid`, `run_command`, `augmented_path`
- `VolumeInfo` — `statvfs`, `apfs_purgeable_bytes`, `apfs_local_snapshot_count`
- `DesktopBridge` — `platform`, `probe_full_disk_access`, `reveal_in_finder`, `open_activity_monitor`, `pick_folders`, `open_external_link`

`deslop_model` already carries cross-platform data types:
- `PlatformKind { Macos, Linux, Windows }`
- `FileIdentity { volume: u64, file_id_lo: u64, file_id_hi: u64, is_dir: bool }` (128-bit NTFS/ReFS `FILE_ID_INFO` ready)
- `deslop_rules.paths_for_with_env_at` already dispatches on `.Macos`, `.Windows` (with initial `windows_paths_for_locations`), and `.Linux` (currently an explicit stub returning `RulePaths.empty()`).

### Upstream Blood `v0.0.25` UI & Desktop Matrix

| Platform | `pkg/ui` Native Host | `pkg/ui.desktop` (`v0.0.25`) | Toolchain Maturity |
|---|---|---|---|
| **macOS 15+ arm64** | `mac/shell_mac.m`, `mac/metal_mac.m`, `mac/a11y_mac.m` (AppKit + Metal + CoreText, system frameworks only) | Full native (`mac/desktop_mac.m`: `NSOpenPanel`, `NSWorkspace`, reveal, URLs, notifications) | **Shipping (Phase 1)** |
| **Linux x86_64-v3 / arm64** | `linux/shell_linux.c`, `linux/wgpu_linux.c`, `linux/text_linux.c`, `linux/a11y_linux.c` (Wayland/XCB + `xkbcommon` + Vulkan via **`wgpu-native` v29** + HarfBuzz/FreeType/Fontconfig) | **Stub only** (`desktop_stub.c` returns `.Unsupported` for dialogs, reveal, and URLs) | Prebuilt `blood` archives available; GUI requires Clang 19+ & `libwgpu_native.so` |
| **Windows 10/11 x64** | `win/d3d12_win.c`, `win/text_win.c`, `win/shell_win.c`, `win/uia_win.c` (Win32/DirectComposition + D3D12 + DirectWrite + IMM32 + UIA — **zero WebView2, zero external DLLs**) | Native Win32/COM (`win/desktop_win.c`: file/folder dialogs, `ShellExecuteW`, reveal; dock badge & notifications return `.Unsupported`) | **Experimental in Blood `0.x`** (requires Clang 16+, `lld-link`, MSVC Build Tools, Windows SDK) |

---

## 2. Phase 2A — Linux (`x86_64-v3` and `arm64`)

### 2.1 `deslop_platform` Linux Layer (`linux:` FFI in `pkg/deslop_platform/package.blood`)

Add a small C11 shim (`c/linux_platform.c`) linked under `ffi.linux` exposing POSIX/Linux primitives analogous to `DarwinSys`:

1. **`PlatformFs` (`LiveLinuxPlatformFs`):**
   - `lstat`, `list_dir`, `open_nofollow`, `fstat_handle`, `read_handle`, `close_handle`, `read_link`, `canonicalize`, `unlink_nofollow`, `rmdir_nofollow`, `write_atomic_fsync`: reuse the existing POSIX `std.os` / `std.sys.Fs` code paths (factoring Darwin-only `SF_DATALESS` out so Linux always reports `is_dataless = false` and computes `allocated_bytes = st_blocks * 512`).
   - `chmod_writable`: `lstat` -> reject `S_ISLNK` with `ELOOP` -> `fchmodat(AT_FDCWD, path, next_mode, AT_SYMLINK_NOFOLLOW)` (no BSD `lchflags`).
2. **`ProcessProbe` (`LiveLinuxProcessProbe`):**
   - `current_uid`: thin `geteuid()` shim (identical signature to Darwin).
   - `snapshot` & `lookup_pid`: read **`/proc/<pid>/status`** (`Uid:` effective/real UID), **`/proc/<pid>/comm`**, and **`/proc/<pid>/exe`** (`readlink`) directly via `PlatformFs` — faster and more reliable than shelling out to `ps` across BusyBox/procps-ng variants.
   - SQLite open-file safety check (replacing macOS `/usr/sbin/lsof`): walk `/proc/<pid>/fd/*` for processes owned by `current_uid()`, matching `readlink` / `(st_dev, st_ino)` against target `.sqlite`/`.db` paths (zero external binary dependency, fail-closed on `EACCES`).
   - `augmented_path`: prepend `~/.local/bin`, `~/.cargo/bin`, `~/.nvm`/mise/asdf/nix standard user tool paths onto `$PATH`.
3. **`VolumeInfo` (`LiveLinuxVolumeInfo`):**
   - `statvfs`: call POSIX `statvfs(2)` for `f_blocks * f_frsize` (`total`) and `f_bavail * f_frsize` (`free`), and resolve the mount source / volume identifier from `/proc/self/mountinfo` (longest matching mountpoint prefix, handling escaped spaces `\040`).
   - `apfs_purgeable_bytes` and `apfs_local_snapshot_count`: always return `.None` (APFS-specific concepts).
4. **`DesktopBridge` (`LiveLinuxDesktopBridge`):**
   - Because Blood `v0.0.25`'s `ui.desktop` links `desktop_stub.c` on Linux, implement `DesktopBridge` directly in `deslop_platform` without relying on `ui.desktop.Host.Live`:
     - **`probe_full_disk_access`**: immediately returns `.NotApplicable` (TCC is macOS-only).
     - **`pick_folders`**:
       1. Primary: D-Bus call to **`org.freedesktop.portal.FileChooser.OpenFile`** (`directory: true`, `multiple: allows_multiple`) over `libdbus-1` (optional) or `gdbus`/`busctl`, compatible with Wayland, Flatpak, GNOME, KDE, and wlroots portals.
       2. Fallback chain (strict direct `execve` argv via `ProcessProbe.run_command`, never a shell): `zenity --file-selection --directory` (with `--multiple --separator=\n`) -> `kdialog --getexistingdirectory`. If none are installed, fail with `DesktopError.Unsupported`.
     - **`reveal_in_finder`**:
       1. Primary: D-Bus **`org.freedesktop.portal.OpenURI.OpenDirectory`** (passing an `O_RDONLY` fd) or `org.freedesktop.FileManager1.ShowItems` (highlights the exact file in Nautilus/Dolphin/Thunar).
       2. Fallback: `xdg-open <parent_dir>` (never passing untrusted strings to `sh -c`).
     - **`open_external_link`**: keep the exact `external_link_url` allowlist -> `org.freedesktop.portal.OpenURI.OpenURI` or `xdg-open <allowlisted_url>`.
     - **`open_activity_monitor`**: detect and launch `gnome-system-monitor`, `plasma-systemmonitor`, `ksysguard`, or `xfce4-taskmanager`, else return `DesktopError.Unsupported`.

### 2.2 Linux Cache Discovery Rules (`deslop_rules.paths_for_linux`)

Populate `paths_for_linux` in `blood/pkg/deslop_rules/src/discovery.blood` following the **XDG Base Directory Specification** (`XDG_CACHE_HOME` defaulting to `~/.cache`, `XDG_CONFIG_HOME` defaulting to `~/.config`, `XDG_DATA_HOME` defaulting to `~/.local/share`):
- **Editors:** `$XDG_CONFIG_HOME/{Code,Cursor,VSCodium}/{Cache,CachedData,GPUCache,Code Cache}`
- **Browsers:** `$XDG_CACHE_HOME/{google-chrome,chromium,BraveSoftware/Brave-Browser,microsoft-edge,mozilla/firefox/*}/...` (exact cache leaves only; never profile DBs, bookmarks, cookies, or logins)
- **Package managers:** `$XDG_CACHE_HOME/{pip,uv,yarn,pnpm,npm,go-build}`, `~/.npm/_cacache`, `~/.cargo/registry/cache` (never mutating `Cargo.lock` or active virtualenvs)
- **AI / Dev caches:** `$XDG_CACHE_HOME/huggingface/hub` (or `HF_HOME`), `~/.claude/{shell-snapshots,logs,statsig}`, `~/.cache/JetBrains`
- **Hard protection perimeter (`protection.blood`):** enforce `/`, `/bin`, `/boot`, `/dev`, `/etc`, `/lib`, `/lib64`, `/proc`, `/root`, `/run`, `/sbin`, `/sys`, `/usr`, `/var`, `$HOME`, `$HOME/.ssh`, `$HOME/.gnupg`, `$HOME/.local/share/keyrings`.
- **App data directory:** store Deslop's own `preferences.json`, `cleanup-exclusions.json`, `map-snapshot.json`, and `runs/` under `$XDG_DATA_HOME/deslop` (or `$XDG_STATE_HOME/deslop`), preserving identical JSON schemas.

### 2.3 Linux Packaging & Distribution (AppImage)

1. **Compiler & `wgpu-native` build wrapper:**
   - Blood clears `CPATH` and `C_INCLUDE_PATH` when compiling native FFI packages. Build Linux release binaries using a `BLOOD_CC` wrapper invoking Clang 19+ with:
     `-DUI_LINUX_HAS_WGPU=1 -I"$WGPU_PREFIX/include" -L"$WGPU_PREFIX/lib" -Wl,-rpath,'$ORIGIN/../lib'`
   - **Memory-footprint tuning:** Upstream `wgpu-native` v29 prebuilts default to 128 MiB device + 64 MiB host-visible initial GPU heaps. For production AppImages, build `wgpu-native` v29 from source with `memory_hints: wgt::MemoryHints::MemoryUsage` in `src/conv.rs` (reducing initial blocks to **8 MiB / 4 MiB**).
   - For `linux-arm64` portability across non-dotprod cores (e.g., Raspberry Pi 4 / older Neoverse), verify whether `BLOOD_CPU=generic` should be set for release artifacts.
2. **AppImage layout (`blood/scripts/bundle-linux.sh`):**
   - `Deslop.AppDir/usr/bin/deslop` (native Blood ELF binary)
   - `Deslop.AppDir/usr/lib/libwgpu_native.so` (bundled; never assume distros ship `wgpu-native` v29)
   - Keep `libc`, `libm`, `libpthread`, `libdl`, `libvulkan.so.1`, `libwayland-client.so.0`, `libxcb.so.1`, `libfreetype.so.6`, `libharfbuzz.so.0`, `libfontconfig.so.1`, `libxkbcommon.so.0`, `libdbus-1.so.3` dynamically linked against the host system (AppImage excludelist compliance).
   - `Deslop.AppDir/deslop.desktop` (`Categories=Utility;System;`, `StartupWMClass=Deslop`), PNG icon set (`app/src-tauri/icons/{32x32,128x128,128x128@2x}.png`), and `AppRun` launching `usr/bin/deslop`.
   - Package with `appimagetool` into `Deslop_<version>_x86_64.AppImage` and `Deslop_<version>_aarch64.AppImage` + `checksums.txt` (`sha256sum`).
3. **Linux CI (`.github/workflows/blood-linux.yml`):**
   - Run on `ubuntu-24.04` (x86_64) and `ubuntu-24.04-arm` (arm64), install pinned `blood` via SHA-256-verified archive, run `blood check --frozen`, `blood lint`, `blood test`, `blood test --asan pkg/deslop_platform`, plus a headless render smoke test (`./deslop --headless-render /tmp/smoke.png --frames 2`) under Mesa Lavapipe (`VK_ICD_FILENAMES` software Vulkan).

---

## 3. Phase 2B — Windows (`x86_64-pc-windows-msvc`)

### 3.1 Upstream Stabilization Gate (Hard Blocker Before Release)

Blood `v0.0.25` marks Windows x86-64-v3 and `pkg/ui`'s Win32/D3D12/DirectWrite backend as **experimental**:
- `blood toolchain install` / `default` are not yet supported on Windows (each release ZIP must be installed explicitly).
- Before cutting a production Windows Blood release (replacing the working Tauri NSIS build in `.github/workflows/windows-build.yml`), track upstream Blood `0.x` milestones for:
  1. Official signed/SHA-256-verified Windows release ZIPs on `anomalyco/blood/releases`
  2. Stable `pkg/ui` Win32/D3D12/DirectComposition + DirectWrite Cyrillic shaping, DPI scaling (100%/125%/150%/200%), resize relayout (`blood_ui_live_relayout_cb`), and UIA screen-reader pass on Windows 10 & 11
  3. Clean `std.sys.Process` spawning with hidden console windows (`CREATE_NO_WINDOW`)

### 3.2 `deslop_platform` Windows Layer (`windows:` FFI in `pkg/deslop_platform/package.blood`)

Add a focused C11/C23 Win32 shim (`c/win_platform.c`, linking `kernel32`, `advapi32`, `rstrtmgr`) matching the proven security invariants from `app/src-tauri/src/lib.rs`:

1. **`FileIdentity` & NTFS/ReFS Enforcement (TOCTOU Safety):**
   - Open every candidate/target with `CreateFileW(path, 0, FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE, NULL, OPEN_EXISTING, FILE_FLAG_OPEN_REPARSE_POINT | (is_dir ? FILE_FLAG_BACKUP_SEMANTICS : 0), NULL)`.
   - Query `GetFileInformationByHandleEx(h, FileIdInfo, &info, sizeof(info))` -> populate `deslop_model.FileIdentity { volume: info.VolumeSerialNumber, file_id_lo, file_id_hi, is_dir }` (splitting the 16-byte `FILE_ID_128` little-endian into `(file_id_lo, file_id_hi)`).
   - Query `GetVolumeInformationByHandleW` and **refuse cleanup identity on non-NTFS/ReFS filesystems** (FAT32/exFAT/network shares without stable 128-bit IDs) or zero `VolumeSerialNumber` / all-zero `FileId` — exact 1:1 parity with `file_identity_from_path` in `app/src-tauri/src/lib.rs`.
2. **Reparse Points, Junctions & Cloud Placeholders:**
   - Treat `FILE_ATTRIBUTE_REPARSE_POINT` as `.Symlink` / non-traversable in `PlatformFs.lstat` and `list_dir` (blocks NTFS directory junctions, directory symlinks, and WSL/AppExec links from ever being descended into during scan or deletion).
   - Detect OneDrive / Cloud Filter placeholders (`FILE_ATTRIBUTE_RECALL_ON_DATA_ACCESS`, `FILE_ATTRIBUTE_RECALL_ON_OPEN`, `FILE_ATTRIBUTE_OFFLINE`) and set `FileStat.is_dataless = true` with `allocated_bytes = 0` so cloud stubs are never dehydrated or miscounted.
   - `unlink_nofollow` / `rmdir_nofollow`: mirror Rust `unlink_leaf` — when `FILE_ATTRIBUTE_DIRECTORY | FILE_ATTRIBUTE_REPARSE_POINT` is set, call `RemoveDirectoryW` (removes only the junction itself without touching its target); for regular files clear `FILE_ATTRIBUTE_READONLY` in `chmod_writable` (`SetFileAttributesW`) before `DeleteFileW`.
3. **Process Probing & `CREATE_NO_WINDOW`:**
   - Every child process spawned by `ProcessProbe.run_command` (e.g., `pnpm`, `uv`, tool probes) MUST set **`CREATE_NO_WINDOW` (`0x0800_0000`)** on `CreateProcessW` so GUI actions never flash `cmd.exe`/console windows (matching `app/src-tauri/src/lib.rs` lines 1285 & 8361).
   - `ProcessProbe.snapshot` / `lookup_pid`: enumerate via `CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0)` + `OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION)` + `QueryFullProcessImageNameW`.
   - Active SQLite / open-file lock probe: use Windows **Restart Manager** (`RmStartSession` / `RmRegisterResources` / `RmGetList`) to detect processes holding open handles on candidate `.sqlite`/`.db` files instead of POSIX `lsof`.
4. **`VolumeInfo`:**
   - `statvfs`: `GetDiskFreeSpaceExW` (free bytes available to caller + total bytes) + `GetVolumePathNameW` / `GetVolumeNameForVolumeMountPointW` for canonical `VolumeStats.id`.
   - `apfs_purgeable_bytes` / `apfs_local_snapshot_count`: return `.None`.
5. **`DesktopBridge`:**
   - Delegate `pick_folders`, `reveal_in_finder`, and `open_external_link` directly to Blood's `ui.desktop.Host.Live` (already implemented in `pkg/ui/desktop/win/desktop_win.c` over Win32/COM `IFileOpenDialog`, `SHOpenFolderAndSelectItems`, and `ShellExecuteW`).
   - `probe_full_disk_access`: returns `.NotApplicable`.
   - `open_activity_monitor`: launch `taskmgr.exe` via `ShellExecuteW` (or `ProcessProbe.run_command` with no console).

### 3.3 Windows Rules & Path Normalization

- Build directly on the existing `deslop_rules.windows_paths_for_locations` in `blood/pkg/deslop_rules/src/discovery.blood` (`Editors`, `Appcache`, `Pkg` over `LOCALAPPDATA` / `APPDATA`).
- Expand Windows coverage to `Browsers` (`LOCALAPPDATA\Google\Chrome\User Data\*\Cache`, Edge, Brave, Firefox), `Devcaches` (`LOCALAPPDATA\pip\Cache`, `uv\cache`, `pnpm\store`, `go-build`, `Temp`), `Hf` (`USERPROFILE\.cache\huggingface\hub` / `HF_HOME`), and `Claude`/`Codex`.
- Normalize drive-letter casing, backslashes, `\\?\` extended-length prefixes, and case-insensitive prefix comparisons in `protection.blood` (protecting `%SystemRoot%`, `%ProgramFiles%`, `%ProgramFiles(x86)%`, `%ProgramData%`, `%USERPROFILE%`, and root drives `C:\`).
- Persist Deslop state under `%APPDATA%\Deslop` (or `%LOCALAPPDATA%\Deslop`, matching existing Tauri Windows builds for seamless upgrades).

### 3.4 Windows Packaging (Single `.exe` + NSIS — Zero WebView2)

Unlike Tauri, Blood's `pkg/ui` links exclusively built-in Windows system DLLs (`d3d12`, `dxgi`, `dwrite`, `dcomp`, `dwmapi`, `user32`, `gdi32`) — **no WebView2 bootstrapper, no Edge runtime check, and no external DLLs to bundle**.

1. **Native PE metadata & icon (`blood/app/deslop_app/package.blood`):**
   Use Blood's built-in manifest resource embedding (no `rc.exe` or FFI needed):
   ```blood
   windows: Windows {
       icon: "../../../app/src-tauri/icons/icon.ico"
       product: "Deslop"
       description: "Deslop — Developer & System Cache Cleaner"
       company: "Deslop"
       copyright: "MIT"
   }
   ```
2. **Release artifacts (`blood/scripts/bundle-windows.ps1`):**
   - Portable single-file binary: `Deslop_<version>_x64_portable.exe`
   - NSIS installer (`Deslop_<version>_x64-setup.exe`) preserving the exact silent-install (`/S /D=<dir>`), launch-window-handle smoke check, and clean uninstall (`uninstall.exe /S`) verification pattern already established in `.github/workflows/windows-build.yml`, plus `windows-checksums.txt` (SHA-256).
   - Authenticode code signing (`signtool` / Azure Trusted Signing) once Windows Blood replaces Tauri on the release channel.

---

## 4. Phased Rollout Milestones

| Milestone | Target | Exit Gate |
|---|---|---|
| **M1 (Current)** | macOS 15+ arm64 | `blood-verify.yml` green (`check --frozen`, `lint`, `test`, `--asan pkg/deslop_platform`, signed `Deslop.app` + `.dmg` + `checksums.txt`); local single-copy install via `blood/scripts/install-local.sh` |
| **M2** | Linux `x86_64` & `arm64` | `c/linux_platform.c` + `/proc` `ProcessProbe` + `xdg-desktop-portal`/`zenity` `DesktopBridge` + XDG rules + `wgpu-native` AppImage + Lavapipe headless render CI green |
| **M3** | Windows `x86_64` | Upstream Blood `0.x` Win32/D3D12 UI gate passed; `c/win_platform.c` (`FileIdentity` NTFS/ReFS + reparse points + `CREATE_NO_WINDOW`) + expanded `windows_paths_for_locations` + zero-WebView2 NSIS smoke CI green; retire Tauri `windows-build.yml` |
