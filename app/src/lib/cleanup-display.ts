import { resolveAppGroupName } from "./app-cache-name.js";
import { entryTier, type SelectionTier } from "./initial-selection.js";

export const REVIEW_DEV_MIN_BYTES = 10 * 1024 * 1024;

export type HumanPathLabelKey =
  | "pathLabelMediaCache"
  | "pathLabelAppCache"
  | "pathLabelAppCacheOwned"
  | "pathLabelContainerCache"
  | "pathLabelContainerCacheOwned"
  | "pathLabelCodeCache"
  | "pathLabelGpuCache"
  | "pathLabelServiceWorker"
  | "pathLabelCrashReports"
  | "pathLabelThumbnailsCache"
  | "pathLabelDriveContentCache"
  | "pathLabelLogs"
  | "pathLabelLogsOwned"
  | "pathLabelCrashDumps"
  | "pathLabelUpdaterCache"
  | "pathLabelDerivedData"
  | "pathLabelDeviceSupport"
  | "pathLabelSimulators"
  | "pathLabelXcodeArchives"
  | "pathLabelIosBackups"
  | "pathLabelPlaywrightBrowsers"
  | "pathLabelPnpmStore"
  | "pathLabelOnDeviceModels"
  | "pathLabelAdobeMediaCache"
  | "pathLabelSteamShaders"
  | "pathLabelSpotifyOffline"
  | "pathLabelSharedPasteboard"
  | "pathLabelNodeModules"
  | "pathLabelCargoTarget"
  | "pathLabelNextBuild"
  | "pathLabelVmDisk"
  | "pathLabelVmDiskOwned"
  | "pathLabelAndroidEmulator"
  | "pathLabelTempDownloads"
  | "pathLabelPackageCache"
  | "pathLabelPackageCacheOwned"
  | "pathLabelHttpCache"
  | "pathLabelHttpCacheOwned";

export interface ResolvedPathLabel {
  key: HumanPathLabelKey | null;
  fallback: string;
  owner?: string;
}

const LONG_NUMERIC_ID = /^\d{10,}$/;

export function cacheLeaf(path: string): string {
  const parts = path.split(/[\\/]+/).filter(Boolean);
  const tail = parts.slice(-2);
  if (tail.length === 2 && LONG_NUMERIC_ID.test(tail[0])) {
    return tail[1];
  }
  return tail.join(" / ") || path;
}

export function tierCategoryKey(tier: SelectionTier, categoryId: string): string {
  return `${tier}:${categoryId}`;
}

export function isNoiseEntry(
  categoryId: string,
  entry: { size: number; size_known?: boolean },
): boolean {
  if (entry.size_known !== false && entry.size === 0) return true;
  if (categoryId === "review_dev" && entry.size_known !== false && entry.size < REVIEW_DEV_MIN_BYTES) {
    return true;
  }
  return false;
}

export function filterNoiseCategories<
  E extends { size: number; size_known?: boolean },
  C extends { id: string; entries: readonly E[]; total: number },
>(categories: readonly C[]): (Omit<C, "entries"> & { entries: E[] })[] {
  const filtered: (Omit<C, "entries"> & { entries: E[] })[] = [];
  for (const category of categories) {
    const entries = category.entries.filter((entry) => !isNoiseEntry(category.id, entry));
    if (entries.length === 0) continue;
    const total = entries.reduce((sum, entry) => sum + entry.size, 0);
    filtered.push({ ...category, entries, total });
  }
  return filtered;
}

export function splitCategoriesByTier<
  E extends { id: string; size: number; tier?: SelectionTier },
  C extends { id: string; tier: SelectionTier; entries: readonly E[]; total: number },
>(
  categories: readonly C[],
  targetTier: SelectionTier,
): (Omit<C, "entries" | "tier"> & { tier: SelectionTier; entries: E[] })[] {
  const result: (Omit<C, "entries" | "tier"> & { tier: SelectionTier; entries: E[] })[] = [];
  for (const category of categories) {
    const entries = category.entries.filter((entry) => entryTier(entry, category) === targetTier);
    if (entries.length === 0) continue;
    const total = entries.reduce((sum, entry) => sum + entry.size, 0);
    result.push({ ...category, tier: targetTier, entries, total });
  }
  return result;
}

const GPU_CACHE_SEGMENTS = new Set([
  "gpucache",
  "dawncache",
  "dawngraphitecache",
  "dawnwebgpucache",
  "grshadercache",
  "shadercache",
]);

const PACKAGE_CACHE_PATTERNS: ReadonlyArray<readonly [string, string]> = [
  ["go/pkg/mod/cache", "Go"],
  ["registry/cache", "Cargo"],
  ["registry/src", "Cargo"],
  ["registry/index", "Cargo"],
  ["git/db", "Cargo"],
  ["git/checkouts", "Cargo"],
  ["caches/build-cache-1", "Gradle"],
  [".cache/uv", "uv"],
  ["library/caches/uv", "uv"],
  [".npm/_cacache", "npm"],
  ["library/caches/pip", "pip"],
  [".cache/pip", "pip"],
  ["library/caches/yarn", "Yarn"],
  [".cache/yarn", "Yarn"],
  ["library/caches/homebrew", "Homebrew"],
];

function hasSubpath(normalized: string, subpath: string): boolean {
  return (
    normalized === subpath ||
    normalized.startsWith(`${subpath}/`) ||
    normalized.endsWith(`/${subpath}`) ||
    normalized.includes(`/${subpath}/`)
  );
}

function hasSuffix(normalized: string, suffix: string): boolean {
  return normalized === suffix || normalized.endsWith(`/${suffix}`);
}

export function describeEntryPath(
  path: string,
  options?: { owner?: string | null; omitOwner?: boolean },
): ResolvedPathLabel {
  const normalized = path.replace(/\\/g, "/").replace(/\/+$/, "").toLowerCase();
  const segments = normalized.split("/").filter(Boolean);
  const last = segments[segments.length - 1] ?? "";
  const fallback = cacheLeaf(path);
  const cleanOwner = resolveAppGroupName(path, "", options?.owner) || undefined;
  const omitOwner = Boolean(options?.omitOwner);

  const plain = (key: HumanPathLabelKey | null, owner = cleanOwner): ResolvedPathLabel =>
    owner ? { key, fallback, owner } : { key, fallback };

  const owned = (
    baseKey: HumanPathLabelKey,
    ownedKey: HumanPathLabelKey,
    inferredOwner?: string,
  ): ResolvedPathLabel => {
    const resolvedOwner = cleanOwner ?? inferredOwner;
    if (!omitOwner && resolvedOwner) {
      return { key: ownedKey, fallback, owner: resolvedOwner };
    }
    return plain(baseKey, resolvedOwner);
  };

  if (
    hasSubpath(normalized, "postbox/media") ||
    hasSubpath(normalized, "telegram desktop/tdata/user_data/cache") ||
    hasSubpath(normalized, "telegram desktop/tdata/user_data/media_cache")
  ) {
    return plain("pathLabelMediaCache");
  }

  if (
    hasSubpath(normalized, "service worker/cachestorage") ||
    hasSubpath(normalized, "service worker/scriptcache")
  ) {
    return plain("pathLabelServiceWorker");
  }

  if (hasSubpath(normalized, "logs/diagnosticreports")) {
    return plain("pathLabelCrashReports");
  }

  if (hasSubpath(normalized, "crashpad/pending") || hasSubpath(normalized, "crashpad/completed")) {
    return plain("pathLabelCrashDumps");
  }

  if (hasSubpath(normalized, "shared-pasteboard")) {
    return plain("pathLabelSharedPasteboard");
  }

  if (hasSubpath(normalized, "google/drivefs") && hasSubpath(normalized, "content_cache")) {
    return plain("pathLabelDriveContentCache");
  }

  if (hasSubpath(normalized, "thumbnails_cache")) {
    return plain("pathLabelThumbnailsCache");
  }

  if (
    hasSubpath(normalized, "optguideondevicemodel") ||
    hasSubpath(normalized, "optimization_guide_model_store")
  ) {
    return plain("pathLabelOnDeviceModels");
  }

  if (
    hasSubpath(normalized, "adobe/common") &&
    (hasSubpath(normalized, "media cache") || hasSubpath(normalized, "media cache files"))
  ) {
    return plain("pathLabelAdobeMediaCache");
  }

  if (
    hasSubpath(normalized, "steam/steamapps/shadercache") ||
    hasSubpath(normalized, "steam/depotcache")
  ) {
    return plain("pathLabelSteamShaders");
  }

  if (hasSubpath(normalized, "spotify/persistentcache")) {
    return plain("pathLabelSpotifyOffline");
  }

  if (hasSubpath(normalized, "xcode/deriveddata")) {
    return plain("pathLabelDerivedData");
  }

  if (hasSubpath(normalized, "xcode/archives")) {
    return plain("pathLabelXcodeArchives");
  }

  if (hasSubpath(normalized, "xcode") && last.endsWith("devicesupport")) {
    return plain("pathLabelDeviceSupport");
  }

  if (
    hasSubpath(normalized, "coresimulator/devices") ||
    hasSubpath(normalized, "previews/simulator devices")
  ) {
    return plain("pathLabelSimulators");
  }

  if (hasSubpath(normalized, "mobilesync/backup")) {
    return plain("pathLabelIosBackups");
  }

  if (hasSubpath(normalized, "ms-playwright")) {
    return plain("pathLabelPlaywrightBrowsers");
  }

  if (hasSubpath(normalized, "pnpm/store")) {
    return plain("pathLabelPnpmStore");
  }

  if (
    hasSubpath(normalized, "docker.raw") ||
    hasSuffix(normalized, ".orbstack/data/data.img") ||
    hasSubpath(normalized, ".colima/_lima") ||
    hasSubpath(normalized, "vm_bundles")
  ) {
    const inferredVmOwner = hasSubpath(normalized, "docker.raw")
      ? "Docker"
      : hasSubpath(normalized, ".orbstack")
        ? "OrbStack"
        : hasSubpath(normalized, ".colima")
          ? "Colima"
          : hasSubpath(normalized, "claude/vm_bundles")
            ? "Claude"
            : undefined;
    return owned("pathLabelVmDisk", "pathLabelVmDiskOwned", inferredVmOwner);
  }

  if (hasSubpath(normalized, ".android/avd")) {
    return plain("pathLabelAndroidEmulator");
  }

  if (last === "node_modules") {
    return plain("pathLabelNodeModules");
  }

  if (last === ".next") {
    return plain("pathLabelNextBuild");
  }

  if (last === "target") {
    const isSystemCache =
      hasSubpath(normalized, "library/caches") ||
      hasSubpath(normalized, "library/containers") ||
      hasSubpath(normalized, "library/group containers") ||
      hasSubpath(normalized, "appdata") ||
      hasSubpath(normalized, ".cache");
    if (options?.owner?.trim() === "Project Rust build" || !isSystemCache) {
      return plain("pathLabelCargoTarget");
    }
  }

  if (
    last.endsWith(".shipit") ||
    last.endsWith("-updater") ||
    last === "org.sparkle-project.sparkle" ||
    last === "cachedextensionvsixs" ||
    hasSubpath(normalized, "org.sparkle-project.sparkle")
  ) {
    return plain("pathLabelUpdaterCache");
  }

  if (
    hasSuffix(normalized, "code cache") ||
    hasSuffix(normalized, "code cache/js") ||
    hasSuffix(normalized, "code cache/wasm")
  ) {
    return plain("pathLabelCodeCache");
  }

  if (GPU_CACHE_SEGMENTS.has(last)) {
    return plain("pathLabelGpuCache");
  }

  if (
    last === "httpcache" ||
    hasSuffix(normalized, "network/cache") ||
    hasSuffix(normalized, "library/caches/com.apple.safari")
  ) {
    const inferredHttpOwner = hasSuffix(normalized, "library/caches/com.apple.safari")
      ? "Safari"
      : undefined;
    return owned("pathLabelHttpCache", "pathLabelHttpCacheOwned", inferredHttpOwner);
  }

  if (
    (hasSubpath(normalized, "library/containers") && hasSuffix(normalized, "data/library/caches")) ||
    (hasSubpath(normalized, "library/group containers") && hasSuffix(normalized, "library/caches"))
  ) {
    return owned("pathLabelContainerCache", "pathLabelContainerCacheOwned");
  }

  for (const [pattern, inferredPkgOwner] of PACKAGE_CACHE_PATTERNS) {
    if (hasSubpath(normalized, pattern)) {
      return owned("pathLabelPackageCache", "pathLabelPackageCacheOwned", inferredPkgOwner);
    }
  }

  if (
    hasSubpath(normalized, ".rustup/tmp") ||
    hasSubpath(normalized, ".rustup/downloads") ||
    hasSubpath(normalized, "appstore/temp") ||
    last === "tmp" ||
    last === "temp"
  ) {
    return plain("pathLabelTempDownloads");
  }

  if (last === "logs" || hasSubpath(normalized, "library/logs")) {
    return owned("pathLabelLogs", "pathLabelLogsOwned");
  }

  if (last === "cache" || last === "caches" || last === "cache_data") {
    return owned("pathLabelAppCache", "pathLabelAppCacheOwned");
  }

  // Direct child of `Library/Caches/<bundle-or-app>` (e.g. `company.thebrowser.dia`).
  if (
    cleanOwner &&
    segments.length >= 3 &&
    segments[segments.length - 3] === "library" &&
    segments[segments.length - 2] === "caches"
  ) {
    return owned("pathLabelAppCache", "pathLabelAppCacheOwned");
  }

  return plain(null);
}

const NUMERIC_OR_ACCOUNT_SEGMENT = /^(account[-_]?)?-?\d+$/i;
const HEX_OR_UUID_SEGMENT = /^[0-9a-f-]{8,}$/i;
const DRIVE_SEGMENT = /^[a-z]:$/i;
const GENERIC_DISAMBIGUATION_SEGMENTS = new Set([
  "data",
  "library",
  "caches",
  "cache",
  "cache_data",
  "postbox",
  "media",
  "users",
  "appdata",
  "roaming",
  "local",
  "application support",
  "logs",
  "tmp",
  "temp",
]);

function isCleanDisambiguationSegment(segment: string): boolean {
  if (segment.length < 1 || segment.length > 24) return false;
  if (DRIVE_SEGMENT.test(segment)) return false;
  if (NUMERIC_OR_ACCOUNT_SEGMENT.test(segment)) return false;
  if (HEX_OR_UUID_SEGMENT.test(segment)) return false;
  return !GENERIC_DISAMBIGUATION_SEGMENTS.has(segment.toLowerCase());
}

function pickUniqueSegments(candidates: readonly (string | undefined)[]): string[] | null {
  const seen = new Set<string>();
  const resolved: string[] = [];
  for (const candidate of candidates) {
    if (!candidate) return null;
    const lowered = candidate.toLowerCase();
    if (seen.has(lowered)) return null;
    seen.add(lowered);
    resolved.push(candidate);
  }
  return resolved;
}

export function disambiguateLabels(
  items: readonly { id: string; label: string; path: string }[],
): Map<string, string> {
  const groups = new Map<string, { id: string; label: string; path: string }[]>();
  for (const item of items) {
    const existing = groups.get(item.label);
    if (existing) {
      existing.push(item);
    } else {
      groups.set(item.label, [item]);
    }
  }

  const result = new Map<string, string>();
  for (const group of groups.values()) {
    if (group.length === 1) {
      result.set(group[0].id, group[0].label);
      continue;
    }

    const sorted = [...group].sort((a, b) => (a.path < b.path ? -1 : a.path > b.path ? 1 : 0));
    const parsed = sorted.map((item) => item.path.split(/[\\/]+/).filter(Boolean));
    const minLen = Math.min(...parsed.map((parts) => parts.length));

    let prefixLen = 0;
    while (prefixLen < minLen && parsed.every((parts) => parts[prefixLen] === parsed[0][prefixLen])) {
      prefixLen += 1;
    }

    let suffixLen = 0;
    while (
      suffixLen < minLen - prefixLen &&
      parsed.every(
        (parts) => parts[parts.length - 1 - suffixLen] === parsed[0][parsed[0].length - 1 - suffixLen],
      )
    ) {
      suffixLen += 1;
    }

    const cleanMiddles = parsed.map((parts) =>
      parts.slice(prefixLen, parts.length - suffixLen).filter(isCleanDisambiguationSegment),
    );

    const chosen =
      pickUniqueSegments(cleanMiddles.map((segments) => segments[0])) ??
      pickUniqueSegments(cleanMiddles.map((segments) => segments[segments.length - 1]));

    for (let index = 0; index < sorted.length; index += 1) {
      const item = sorted[index];
      result.set(item.id, chosen ? `${item.label} (${chosen[index]})` : `${item.label} #${index + 1}`);
    }
  }

  return result;
}
