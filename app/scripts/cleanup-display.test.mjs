import assert from "node:assert/strict";
import test from "node:test";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const output = process.env.DESLOP_STATE_TEST_OUTPUT;
if (!output) throw new Error("DESLOP_STATE_TEST_OUTPUT is required");
const {
  REVIEW_DEV_MIN_BYTES,
  cacheLeaf,
  tierCategoryKey,
  isNoiseEntry,
  filterNoiseCategories,
  splitCategoriesByTier,
  describeEntryPath,
  disambiguateLabels,
} = await import(pathToFileURL(resolve(output, "cleanup-display.js")).href);

const MB = 1024 * 1024;

test("cacheLeaf keeps last two segments and drops long numeric account IDs", () => {
  assert.equal(cacheLeaf("/Users/alice/Library/Caches/com.foo.bar"), "Caches / com.foo.bar");
  assert.equal(
    cacheLeaf("/Users/alice/Library/Application Support/Google/DriveFS/112499313732020120551/content_cache"),
    "content_cache",
  );
  assert.equal(cacheLeaf("/Users/alice/123456789/cache"), "123456789 / cache");
  assert.equal(cacheLeaf("C:\\Users\\alice\\AppData\\Local\\Slack\\Cache"), "Slack / Cache");
  assert.equal(cacheLeaf("/single"), "single");
  assert.equal(cacheLeaf("/"), "/");
});

test("tierCategoryKey formats tier and category id", () => {
  assert.equal(tierCategoryKey("GREEN", "appcache"), "GREEN:appcache");
  assert.equal(tierCategoryKey("YELLOW", "appcache"), "YELLOW:appcache");
  assert.equal(tierCategoryKey("RED", "review_dev"), "RED:review_dev");
});

test("isNoiseEntry and filterNoiseCategories drop zero-byte and small review_dev entries", () => {
  assert.equal(REVIEW_DEV_MIN_BYTES, 10 * MB);
  assert.equal(isNoiseEntry("appcache", { size: 0 }), true);
  assert.equal(isNoiseEntry("appcache", { size: 0, size_known: true }), true);
  assert.equal(isNoiseEntry("appcache", { size: 0, size_known: false }), false);
  assert.equal(isNoiseEntry("appcache", { size: 1 }), false);
  assert.equal(isNoiseEntry("review_dev", { size: 10 * MB - 1 }), true);
  assert.equal(isNoiseEntry("review_dev", { size: 10 * MB }), false);
  assert.equal(isNoiseEntry("review_dev", { size: 100, size_known: false }), false);

  const categories = [
    {
      id: "appcache",
      total: 300,
      entries: [
        { id: "a", size: 0 },
        { id: "b", size: 200 },
        { id: "c", size: 0, size_known: false },
      ],
    },
    {
      id: "review_dev",
      total: 15 * MB,
      entries: [
        { id: "d", size: 2 * MB },
        { id: "e", size: 13 * MB },
      ],
    },
    {
      id: "empty_cat",
      total: 0,
      entries: [{ id: "f", size: 0 }],
    },
  ];

  const filtered = filterNoiseCategories(categories);
  assert.equal(filtered.length, 2);
  assert.deepEqual(filtered[0].entries.map((e) => e.id), ["b", "c"]);
  assert.equal(filtered[0].total, 200);
  assert.deepEqual(filtered[1].entries.map((e) => e.id), ["e"]);
  assert.equal(filtered[1].total, 13 * MB);
});

test("splitCategoriesByTier filters by per-entry tier, sets tier, recomputes total, and drops empties", () => {
  const categories = [
    {
      id: "appcache",
      tier: "GREEN",
      total: 600,
      entries: [
        { id: "g1", size: 100 },
        { id: "y1", size: 200, tier: "YELLOW" },
        { id: "g2", size: 300, tier: "GREEN" },
      ],
    },
    {
      id: "review_dev",
      tier: "RED",
      total: 500,
      entries: [{ id: "r1", size: 500 }],
    },
  ];

  const green = splitCategoriesByTier(categories, "GREEN");
  assert.equal(green.length, 1);
  assert.equal(green[0].tier, "GREEN");
  assert.equal(green[0].total, 400);
  assert.deepEqual(green[0].entries.map((e) => e.id), ["g1", "g2"]);

  const yellow = splitCategoriesByTier(categories, "YELLOW");
  assert.equal(yellow.length, 1);
  assert.equal(yellow[0].tier, "YELLOW");
  assert.equal(yellow[0].total, 200);
  assert.deepEqual(yellow[0].entries.map((e) => e.id), ["y1"]);

  const red = splitCategoriesByTier(categories, "RED");
  assert.equal(red.length, 1);
  assert.equal(red[0].total, 500);
});

test("describeEntryPath maps known macOS and dev cache patterns and respects omitOwner", () => {
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-1/postbox/media"),
    { key: "pathLabelMediaCache", fallback: "postbox / media", owner: "Telegram" },
  );
  assert.equal(
    describeEntryPath("/Users/a/Library/Application Support/Telegram Desktop/tdata/user_data/cache").key,
    "pathLabelMediaCache",
  );
  assert.equal(
    describeEntryPath("/Users/a/Library/Application Support/Telegram Desktop/tdata/user_data/media_cache").key,
    "pathLabelMediaCache",
  );
  assert.equal(
    describeEntryPath("/Users/a/Library/Application Support/Slack/Service Worker/CacheStorage").key,
    "pathLabelServiceWorker",
  );
  assert.equal(
    describeEntryPath("/Users/a/Library/Application Support/Slack/Service Worker/ScriptCache").key,
    "pathLabelServiceWorker",
  );
  assert.equal(describeEntryPath("/Users/a/Library/Logs/DiagnosticReports").key, "pathLabelCrashReports");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Arc/Crashpad/pending").key, "pathLabelCrashDumps");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Arc/Crashpad/completed").key, "pathLabelCrashDumps");
  assert.equal(describeEntryPath("/Users/a/Library/Caches/com.apple.coreservices.useractivityd/shared-pasteboard").key, "pathLabelSharedPasteboard");
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Application Support/Google/DriveFS/112499313732020120551/content_cache"),
    { key: "pathLabelDriveContentCache", fallback: "content_cache", owner: "Google Drive" },
  );
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Google/DriveFS/thumbnails_cache").key, "pathLabelThumbnailsCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Google/Chrome/OptGuideOnDeviceModel").key, "pathLabelOnDeviceModels");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Google/Chrome/optimization_guide_model_store").key, "pathLabelOnDeviceModels");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Adobe/Common/Media Cache Files").key, "pathLabelAdobeMediaCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Adobe/Common/Media Cache").key, "pathLabelAdobeMediaCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Steam/steamapps/shadercache").key, "pathLabelSteamShaders");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Steam/depotcache").key, "pathLabelSteamShaders");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Spotify/PersistentCache").key, "pathLabelSpotifyOffline");
  assert.equal(describeEntryPath("/Users/a/Library/Developer/Xcode/DerivedData").key, "pathLabelDerivedData");
  assert.equal(describeEntryPath("/Users/a/Library/Developer/Xcode/Archives").key, "pathLabelXcodeArchives");
  assert.equal(describeEntryPath("/Users/a/Library/Developer/Xcode/iOS DeviceSupport").key, "pathLabelDeviceSupport");
  assert.equal(describeEntryPath("/Users/a/Library/Developer/CoreSimulator/Devices").key, "pathLabelSimulators");
  assert.equal(describeEntryPath("/Users/a/Library/Developer/Xcode/UserData/Previews/Simulator Devices").key, "pathLabelSimulators");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/MobileSync/Backup").key, "pathLabelIosBackups");
  assert.equal(describeEntryPath("/Users/a/Library/Caches/ms-playwright").key, "pathLabelPlaywrightBrowsers");
  assert.equal(describeEntryPath("/Users/a/Library/pnpm/store").key, "pathLabelPnpmStore");
  assert.equal(describeEntryPath("/Users/a/Library/pnpm/store/v3").key, "pathLabelPnpmStore");
  assert.equal(describeEntryPath("/Users/a/.android/avd").key, "pathLabelAndroidEmulator");
  assert.equal(describeEntryPath("/Users/a/projects/web/node_modules").key, "pathLabelNodeModules");
  assert.equal(describeEntryPath("/Users/a/projects/web/.next").key, "pathLabelNextBuild");
  assert.equal(describeEntryPath("/Users/a/projects/rust-app/target").key, "pathLabelCargoTarget");
  assert.equal(describeEntryPath("/Users/a/Library/Caches/foo/target").key, null);
  assert.equal(describeEntryPath("/Users/a/Library/Caches/foo/target", { owner: "Project Rust build" }).key, "pathLabelCargoTarget");
  assert.equal(describeEntryPath("/Users/a/Library/Caches/com.figma.Desktop.ShipIt").key, "pathLabelUpdaterCache");
  assert.equal(describeEntryPath("/Users/a/Library/Caches/app-updater").key, "pathLabelUpdaterCache");
  assert.equal(describeEntryPath("/Users/a/Library/Caches/org.sparkle-project.Sparkle").key, "pathLabelUpdaterCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Cursor/CachedExtensionVSIXs").key, "pathLabelUpdaterCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Cursor/Code Cache").key, "pathLabelCodeCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Cursor/Code Cache/js").key, "pathLabelCodeCache");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Cursor/Code Cache/wasm").key, "pathLabelCodeCache");
  for (const gpu of ["GPUCache", "DawnCache", "DawnGraphiteCache", "DawnWebGPUCache", "GrShaderCache", "ShaderCache"]) {
    assert.equal(describeEntryPath(`/Users/a/Library/Application Support/Cursor/${gpu}`).key, "pathLabelGpuCache");
  }
  assert.equal(describeEntryPath("/Users/a/.rustup/tmp").key, "pathLabelTempDownloads");
  assert.equal(describeEntryPath("/Users/a/.rustup/downloads").key, "pathLabelTempDownloads");
  assert.equal(describeEntryPath("/Users/a/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/temp").key, "pathLabelTempDownloads");
  assert.equal(describeEntryPath("/Users/a/work/tmp").key, "pathLabelTempDownloads");

  // Owned vs un-owned & omitOwner
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Containers/ru.keepcoder.Telegram/Data/Library/Caches"),
    { key: "pathLabelContainerCacheOwned", fallback: "Library / Caches", owner: "Telegram" },
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Containers/ru.keepcoder.Telegram/Data/Library/Caches", { omitOwner: true }),
    { key: "pathLabelContainerCache", fallback: "Library / Caches", owner: "Telegram" },
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Group Containers/UBF8T346G9.com.microsoft.teams/Library/Caches"),
    { key: "pathLabelContainerCacheOwned", fallback: "Library / Caches", owner: "Microsoft Teams" },
  );
  assert.equal(
    describeEntryPath("/Users/a/Library/Containers/com.unknown.app/Data/Library/Caches").key,
    "pathLabelContainerCache",
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Caches/com.apple.Safari"),
    { key: "pathLabelHttpCacheOwned", fallback: "Caches / com.apple.Safari", owner: "Safari" },
  );
  assert.equal(
    describeEntryPath("/Users/a/Library/Caches/com.apple.Safari", { omitOwner: true }).key,
    "pathLabelHttpCache",
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Application Support/Slack/Cache/Cache_Data"),
    { key: "pathLabelAppCacheOwned", fallback: "Cache / Cache_Data", owner: "Slack" },
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Caches/company.thebrowser.dia"),
    { key: "pathLabelAppCacheOwned", fallback: "Caches / company.thebrowser.dia", owner: "Dia" },
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Caches/company.thebrowser.dia", { omitOwner: true }),
    { key: "pathLabelAppCache", fallback: "Caches / company.thebrowser.dia", owner: "Dia" },
  );
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Application Support/Google/DriveFS/Logs"),
    { key: "pathLabelLogsOwned", fallback: "DriveFS / Logs", owner: "Google Drive" },
  );
  assert.equal(describeEntryPath("/Users/a/Library/Logs/unlisted-app").key, "pathLabelLogs");
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Logs/unlisted-app", { owner: "CustomTool" }),
    { key: "pathLabelLogsOwned", fallback: "Logs / unlisted-app", owner: "CustomTool" },
  );

  // Inferred VM and package cache owners
  assert.equal(describeEntryPath("/Users/a/Library/Containers/com.docker.docker/Data/vms/0/data/Docker.raw").owner, "Docker");
  assert.equal(describeEntryPath("/Users/a/.orbstack/data/data.img").owner, "OrbStack");
  assert.equal(describeEntryPath("/Users/a/.colima/_lima/default/diffdisk").owner, "Colima");
  assert.equal(describeEntryPath("/Users/a/Library/Application Support/Claude/vm_bundles").owner, "Claude");
  assert.equal(describeEntryPath("/Users/a/.orbstack/data/data.img", { omitOwner: true }).key, "pathLabelVmDisk");

  const pkgCases = [
    ["/Users/a/Library/Caches/uv", "uv"],
    ["/Users/a/.cache/uv", "uv"],
    ["/Users/a/Library/Caches/Homebrew", "Homebrew"],
    ["/Users/a/Library/Caches/pip", "pip"],
    ["/Users/a/.cache/pip", "pip"],
    ["/Users/a/.npm/_cacache", "npm"],
    ["/Users/a/Library/Caches/Yarn", "Yarn"],
    ["/Users/a/.cache/yarn", "Yarn"],
    ["/Users/a/.cargo/registry/cache", "Cargo"],
    ["/Users/a/.cargo/registry/src", "Cargo"],
    ["/Users/a/.cargo/registry/index", "Cargo"],
    ["/Users/a/.cargo/git/db", "Cargo"],
    ["/Users/a/.cargo/git/checkouts", "Cargo"],
    ["/Users/a/go/pkg/mod/cache", "Go"],
    ["/Users/a/.gradle/caches/build-cache-1", "Gradle"],
  ];
  for (const [path, owner] of pkgCases) {
    const res = describeEntryPath(path, { owner: "Package tools" });
    assert.equal(res.key, "pathLabelPackageCacheOwned", path);
    assert.equal(res.owner, owner, path);
  }

  // Fallback
  assert.deepEqual(
    describeEntryPath("/Users/a/Library/Caches/com.unknown.widget"),
    { key: null, fallback: "Caches / com.unknown.widget" },
  );
});

test("disambiguateLabels keeps singletons, uses clean segments, and falls back to #1/#2 for numeric IDs", () => {
  const result = disambiguateLabels([
    { id: "solo", label: "GPU cache", path: "/Users/a/Library/Application Support/Cursor/GPUCache" },
    { id: "p2", label: "App cache", path: "/Users/a/Library/Application Support/Chrome/Profile 1/Cache" },
    { id: "p1", label: "App cache", path: "/Users/a/Library/Application Support/Chrome/Default/Cache" },
    { id: "c2", label: "Container cache", path: "/Users/a/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/Library/Caches" },
    { id: "c1", label: "Container cache", path: "/Users/a/Library/Containers/ru.keepcoder.Telegram/Data/Library/Caches" },
    { id: "m2", label: "Media cache", path: "/Users/a/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-67890/postbox/media" },
    { id: "m1", label: "Media cache", path: "/Users/a/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-12345/postbox/media" },
    { id: "u1", label: "Logs", path: "/Users/a/550e8400-e29b-41d4-a716-446655440000/Logs" },
    { id: "u2", label: "Logs", path: "/Users/a/660e8400-e29b-41d4-a716-446655440000/Logs" },
  ]);

  assert.equal(result.get("solo"), "GPU cache");
  assert.equal(result.get("p1"), "App cache (Default)");
  assert.equal(result.get("p2"), "App cache (Profile 1)");
  assert.equal(result.get("c1"), "Container cache (Containers)");
  assert.equal(result.get("c2"), "Container cache (Group Containers)");
  assert.equal(result.get("m1"), "Media cache #1");
  assert.equal(result.get("m2"), "Media cache #2");
  assert.equal(result.get("u1"), "Logs #1");
  assert.equal(result.get("u2"), "Logs #2");
});
