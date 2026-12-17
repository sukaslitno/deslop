import { expect, test, type Page } from "@playwright/test";

type BootOptions = {
  sixCategories?: boolean;
  categories?: any[];
  cachedMap?: any;
  macUserAgent?: boolean;
  preflight?: {
    entries?: any[];
    total?: number;
    blocked?: any[];
    requested_count?: number;
    requested_total?: number;
    blocked_total?: number;
    yellow_count?: number;
    requires_yellow_confirmation?: boolean;
  };
};

// No native invocation escapes this fixture; these tests never inspect or
// delete host files, open Finder/Explorer, or navigate to external services.
async function boot(page: Page, options: BootOptions = {}) {
  await page.addInitScript((opts: BootOptions) => {
    const { sixCategories = false, macUserAgent = false } = opts;
    if (macUserAgent) {
      Object.defineProperty(navigator, "userAgent", {
        value: "Mozilla/5.0 (Macintosh; Intel Mac OS X 14_0) AppleWebKit/605.1.15",
        configurable: true,
      });
    }
    const prefs = { schemaVersion: 1, locale: "en", appearance: "dark", safeCandidateSelection: "automatic", sizeUnits: "binary", rememberLastMapFolder: false, lastMapFolder: null };
    const rules = ["pkg", "appcache", "editors", "claude", "xcode", "hf"];
    const categoryIds = ["packageCaches", "applicationCaches", "editorCaches", "agentCaches", "developerCaches", "modelCaches"];
    const defaultCategories = rules.slice(0, sixCategories ? 6 : 1).map((id, i) => ({
      id, title: id, tier: "GREEN", note: "fixture", manual: null, total: 1024,
      entries: [{ id: `entry-${i}`, path: `/fixture/${id}/cache`, size: 1024, size_known: true, reason: "fixture", scope: "Exact owned cache path", restore: null }],
    }));
    const categories = opts.categories ?? defaultCategories;
    const breakdownCategories = categories.slice(0, categoryIds.length).map((c: any, i: number) => ({
      categoryId: categoryIds[i],
      candidateCount: c.entries.length,
      measuredBytes: c.total,
    }));
    const snapshot = { id: "snapshot-test", policy_fingerprint: "test", categories, skipped_roots: [], breakdown: {
      snapshotId: "snapshot-test", volumeId: "fixture", volumeCapacityBytes: 1e11, volumeAvailableBytes: 5e10, measurementKind: "logicalFallback", completedAt: Date.now() / 1000,
      scope: "exactRuleEngineHome", isPartial: false, skippedRoots: [], categories: breakdownCategories,
    } };
    const harness: any = {
      calls: [] as { command: string; args: any }[],
      phase: "completed",
      mapPhase: "running",
      homeBlocked: false,
      cancelError: false,
      snapshot,
      finishClean: null,
      releaseHome: null,
      blocked: opts.preflight?.blocked ?? ([] as any[]),
      preflightOverride: opts.preflight ?? null,
      cachedMap: opts.cachedMap ?? null,
      treeJob: null as null | { phase?: string; visited_nodes?: number; scanned_bytes?: number; current_folder?: string | null; snapshot?: any },
    };
    const job = () => ({ id: "scan-test", phase: harness.phase, completed_rules: 1, total_rules: 1, message: "fixture", snapshot: harness.phase === "completed" ? snapshot : null, error: harness.phase === "failed" ? "Fixture refresh failed" : null });
    (window as any).__deslopTest = harness;
    (window as any).__TAURI_INTERNALS__ = { invoke: async (command: string, args: any = {}) => {
      harness.calls.push({ command, args });
      switch (command) {
        case "get_preferences": return { preferences: prefs, hasPersistedPreferences: true };
        case "update_preferences": return { ...prefs, ...args.patch };
        case "default_roots": return ["/fixture"];
        case "disk_info": return { total: 1e11, free: 5e10 };
        case "app_info": return { name: "Deslop", version: "test", build: "fixture", license: "MIT" };
        case "cleanup_exclusions": return [];
        case "external_link_availability": return [];
        case "cached_map_snapshot": return harness.cachedMap ?? null;
        case "open_activity_monitor": return undefined;
        case "reveal_candidate": return undefined;
        case "start_scan": case "scan_job_status": return job();
        case "cancel_scan":
          if (harness.cancelError) throw new Error("Fixture cancellation failed");
          harness.phase = "cancelled"; return job();
        case "preflight":
        case "recheck_preflight": {
          const override = harness.preflightOverride;
          return {
            id: "preflight-test",
            snapshot_id: snapshot.id,
            total: override?.total ?? 1024,
            entries: override?.entries ?? categories.flatMap((c: any) => c.entries),
            yellow_count: override?.yellow_count ?? 1,
            warnings: [],
            running_apps: [],
            blocked_entries: harness.blocked,
            requires_yellow_confirmation: override?.requires_yellow_confirmation ?? true,
            ...(override?.requested_count !== undefined ? { requested_count: override.requested_count } : {}),
            ...(override?.requested_total !== undefined ? { requested_total: override.requested_total } : {}),
            ...(override?.blocked_total !== undefined ? { blocked_total: override.blocked_total } : {}),
          };
        }
        case "clean": return new Promise(resolve => { harness.finishClean = resolve; });
        case "home_dir": return harness.homeBlocked ? new Promise(resolve => { harness.releaseHome = () => resolve("/fixture"); }) : "/fixture";
        case "start_tree_scan": case "tree_job_status":
          return {
            id: "map-test",
            phase: harness.treeJob?.phase ?? harness.mapPhase,
            visited_nodes: harness.treeJob?.visited_nodes ?? 1,
            scanned_bytes: harness.treeJob?.scanned_bytes,
            current_folder: harness.treeJob?.current_folder ?? null,
            message: "fixture",
            snapshot: harness.treeJob?.snapshot ?? null,
            error: null,
          };
        case "cancel_tree_scan":
          harness.mapPhase = "cancelled";
          if (harness.treeJob) harness.treeJob.phase = "cancelled";
          return { id: "map-test", phase: "cancelled", visited_nodes: 1, message: "fixture", snapshot: null, error: null };
        default: throw new Error(`Unexpected native invocation: ${command}`);
      }
    } };
  }, options);
  await page.goto("/");
  await expect(page.getByRole("button", { name: "Start scanning", exact: true })).toBeEnabled();
}

async function scanAndConfirm(page: Page) {
  await page.getByRole("button", { name: "Start scanning", exact: true }).click();
  // The workspace navigation also has a Clean button; the last one is the
  // selected-entry action, following the results.
  await page.getByRole("button", { name: "Clean", exact: true }).last().click();
  await expect(page.getByRole("dialog")).toBeVisible();
}

const count = (page: Page, command: string) => page.evaluate(command => (window as any).__deslopTest.calls.filter((call: any) => call.command === command).length, command);
const partialResult = { run_id: "fixture-run", record_error: "Fixture history error", freed: 1024, freed_size_unknown: false, free_space_before: 5e10, free_space_after: 5e10 + 1024, free_space_delta: 1024, deleted: ["/fixture/deleted"], skipped: ["/fixture/skipped"], errors: ["/fixture/failed"], reinstall: [], outcomes: [{ id: "deleted", path: "/fixture/deleted", status: "deleted", detail: "", freed: 1024, remaining: 0, measurement: "allocated" }, { id: "skip", path: "/fixture/skipped", status: "skipped", detail: "Identity changed", freed: 0, remaining: 0, measurement: "unknown" }, { id: "error", path: "/fixture/failed", status: "error", detail: "Permission denied", freed: 0, remaining: 0, measurement: "unknown" }] };
const GIB = 1024 ** 3;
// 3 GiB of data removed but only 0.25 GiB of free space gained: the gap a
// Time Machine snapshot or an open file handle produces on APFS.
const heldSpaceResult = { run_id: "fixture-run", record_error: null, freed: 3 * GIB, freed_size_unknown: false, free_space_before: 5e10, free_space_after: 5e10 + GIB / 4, free_space_delta: GIB / 4, deleted: ["/fixture/pkg/cache", "/fixture/arc/Cache"], skipped: [], errors: [], reinstall: [], outcomes: [
  { id: "entry-0", path: "/fixture/pkg/cache", status: "partial", detail: "Permission denied", freed: 2 * GIB, remaining: GIB / 2, measurement: "allocated" },
  { id: "arc", path: "/fixture/arc/Cache", status: "recreated", detail: "Recreated by Arc", freed: GIB, remaining: 0, measurement: "scanEstimate" },
] };

test("preflight is explicit, traps focus, and Escape, Close, and backdrop dismiss without deleting", async ({ page }) => {
  await boot(page);
  await scanAndConfirm(page);
  await expect.poll(() => count(page, "clean")).toBe(0);
  const dialog = page.getByRole("dialog");
  await expect(dialog.getByRole("button", { name: "Cancel", exact: true })).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(dialog.getByRole("button", { name: "Confirm and clean · 1 KiB", exact: true })).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(dialog.getByRole("button", { name: "Close", exact: true })).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(dialog.getByRole("button", { name: "Do not clean", exact: true })).toBeFocused();
  await page.keyboard.press("Tab");
  await expect(dialog.getByRole("button", { name: "Cancel", exact: true })).toBeFocused();
  await page.keyboard.press("Shift+Tab");
  await expect(dialog.getByRole("button", { name: "Do not clean", exact: true })).toBeFocused();
  await page.keyboard.press("Shift+Tab");
  await expect(dialog.getByRole("button", { name: "Close", exact: true })).toBeFocused();
  await page.keyboard.press("Shift+Tab");
  await expect(dialog.getByRole("button", { name: "Confirm and clean · 1 KiB", exact: true })).toBeFocused();
  await page.keyboard.press("Escape");
  await expect(dialog).toBeHidden();
  await expect(page.getByRole("button", { name: "Clean", exact: true }).last()).toBeFocused();

  await page.getByRole("button", { name: "Clean", exact: true }).last().click();
  await expect(dialog).toBeVisible();
  await dialog.getByRole("button", { name: "Close", exact: true }).click();
  await expect(dialog).toBeHidden();

  await page.getByRole("button", { name: "Clean", exact: true }).last().click();
  await expect(dialog).toBeVisible();
  await dialog.click({ position: { x: 4, y: 4 } });
  await expect(dialog).toBeHidden();
  expect(await count(page, "clean")).toBe(0);
});

test("an active clean keeps keyboard focus inside the dialog and ignores Escape", async ({ page }) => {
  await boot(page);
  await scanAndConfirm(page);
  await page.getByRole("button", { name: /^Confirm and clean/ }).click();
  await expect.poll(() => count(page, "clean")).toBe(1);
  await page.keyboard.press("Tab");
  await page.keyboard.press("Escape");
  await page.keyboard.press("Control+,");
  const dialog = page.getByRole("dialog");
  await expect(dialog).toBeVisible();
  expect(await dialog.evaluate(el => el.contains(document.activeElement))).toBe(true);
  expect(await page.locator("[inert]").count()).toBe(1);
  expect(await page.evaluate(() => (window as any).__deslopTest.calls.find((call: any) => call.command === "clean").args.confirmYellow)).toBe(true);
});

test("partial cleanup survives refresh failure and retry never repeats deletion", async ({ page }) => {
  await boot(page);
  await scanAndConfirm(page);
  await page.getByRole("button", { name: /^Confirm and clean/ }).click();
  await page.evaluate(result => { const qa = (window as any).__deslopTest; qa.phase = "failed"; qa.finishClean(result); }, partialResult);
  await expect(page.getByText("Cleanup completed with issues", { exact: true })).toBeVisible();
  await expect(page.getByText(/1 deleted · 1 skipped · 1 errors/)).toBeVisible();
  await expect(page.getByText(/Fixture history error/)).toBeVisible();
  await expect(page.getByRole("button", { name: "Retry refresh", exact: true })).toBeVisible();
  await page.evaluate(() => { (window as any).__deslopTest.phase = "running"; });
  await page.getByRole("button", { name: "Retry refresh", exact: true }).dblclick();
  await expect.poll(() => count(page, "start_scan")).toBe(3);
  await expect(page.getByRole("button", { name: "Cancel scan", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Cancel scan", exact: true }).click();
  expect(await count(page, "clean")).toBe(1);
  await expect(page.getByText("Cleanup completed with issues", { exact: true })).toBeVisible();
});

test("post-clean refresh is cancellable and cancellation errors are visible", async ({ page }) => {
  await boot(page);
  await scanAndConfirm(page);
  await page.getByRole("button", { name: /^Confirm and clean/ }).click();
  await page.evaluate(result => { const qa = (window as any).__deslopTest; qa.phase = "running"; qa.cancelError = true; qa.finishClean(result); }, partialResult);
  const cancel = page.getByRole("button", { name: "Cancel scan", exact: true });
  await expect(cancel).toBeEnabled();
  await cancel.click();
  await expect(page.getByText(/Fixture cancellation failed/).first()).toBeVisible();
  expect(await count(page, "clean")).toBe(1);
});

test("map job survives Settings navigation and delayed startup cannot start a duplicate", async ({ page }) => {
  await boot(page);
  await page.evaluate(() => { (window as any).__deslopTest.homeBlocked = true; });
  await page.getByRole("button", { name: "Disk Map", exact: true }).click();
  await page.getByRole("button", { name: "View map", exact: true }).click();
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Back", exact: true }).click();
  await expect(page.getByRole("heading", { name: "Building map", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "View map", exact: true })).toHaveCount(0);
  await page.evaluate(() => { (window as any).__deslopTest.releaseHome(); });
  await expect.poll(() => count(page, "start_tree_scan")).toBe(1);
  await expect(page.getByRole("button", { name: "Cancel", exact: true })).toBeEnabled();
  await page.getByRole("button", { name: "Cancel", exact: true }).click();
  await expect(page.getByText("Disk map scan cancelled. No map was created.")).toBeVisible();
});

test("all six legends fit at minimum size and Settings returns keyboard focus", async ({ page }) => {
  await page.setViewportSize({ width: 920, height: 620 });
  await boot(page, { sixCategories: true });
  await page.getByRole("button", { name: "Start scanning", exact: true }).click();
  const legend = page.getByRole("list", { name: "Cache categories" });
  await expect(legend.locator("li")).toHaveCount(6);
  const last = await legend.locator("li").last().boundingBox();
  const card = await page.getByRole("region", { name: "Disk statistics" }).boundingBox();
  expect(last!.y + last!.height).toBeLessThanOrEqual(card!.y + card!.height);
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  await page.getByRole("button", { name: "Back", exact: true }).click();
  await expect(page.getByRole("button", { name: "Settings", exact: true })).toBeFocused();
});

test("result shows data removed and free-space change, flags partial/recreated as issues, and keeps error detail", async ({ page }) => {
  await boot(page);
  await scanAndConfirm(page);
  await page.getByRole("button", { name: /^Confirm and clean/ }).click();
  await page.evaluate(result => { (window as any).__deslopTest.finishClean(result); }, heldSpaceResult);
  await expect(page.getByText("Cleanup completed with issues", { exact: true })).toBeVisible();
  const removed = page.getByTestId("result-removed");
  await expect(removed).toContainText("Data removed");
  await expect(removed).toContainText("3 GiB");
  await expect(removed).toContainText("≈ scan estimate");
  const freeSpace = page.getByTestId("result-free-space");
  await expect(freeSpace).toContainText("Free space change");
  await expect(freeSpace).toContainText("256 MiB");
  await expect(page.getByText(/Free space grew less than the data removed/)).toBeVisible();
  await expect(page.getByText(/Partially removed: 2 GiB, 512 MiB left/)).toBeVisible();
  await expect(page.getByText("Permission denied")).toBeVisible();
  await expect(page.getByText("Removed; the app immediately recreated its cache", { exact: false })).toBeVisible();
  await expect(page.getByText(/0 deleted · 0 skipped · 0 errors · 1 partial · 1 recreated/)).toBeVisible();
});

test("a blocked preflight entry shows a localized reason and hides raw detail behind Details", async ({ page }) => {
  await boot(page);
  await page.evaluate(() => {
    (window as any).__deslopTest.blocked = [{ id: "cursor", path: "/fixture/Cursor/Cache", owner: "Cursor", state: "busy", reasonCode: "owner_running", detail: "Cursor is running (Cursor Helper)" }];
  });
  await scanAndConfirm(page);
  const dialog = page.getByRole("dialog");
  const blocked = dialog.getByRole("region", { name: /^Not included/ });
  await expect(blocked).toContainText("Cursor is running — quit the app and try again");
  await expect(blocked).not.toContainText("Cursor is running (Cursor Helper)");
  await blocked.getByRole("button", { name: "Details", exact: true }).click();
  await expect(blocked).toContainText("Cursor is running (Cursor Helper)");
  await expect(dialog.getByText(/1 ready to clean \(1 KiB\) · 1 blocked/)).toBeVisible();
  await page.evaluate(() => { (window as any).__deslopTest.blocked = []; });
  await dialog.getByRole("button", { name: "Recheck", exact: true }).click();
  await expect(blocked).toBeHidden();
  expect(await count(page, "recheck_preflight")).toBe(1);
  expect(await count(page, "clean")).toBe(0);
});

test("Start scanning fits inside 1040x700 and 920x620 and hides project-roots banner before scanning", async ({ page }) => {
  await page.setViewportSize({ width: 1040, height: 700 });
  await boot(page, { macUserAgent: true });
  const startButton = page.getByRole("button", { name: "Start scanning", exact: true });
  await expect(page.getByRole("button", { name: "Check project folders…" })).toHaveCount(0);
  await expect(page.getByText("Clean node_modules and builds")).toHaveCount(0);

  const boxLarge = await startButton.boundingBox();
  expect(boxLarge!.y).toBeGreaterThanOrEqual(0);
  expect(boxLarge!.y + boxLarge!.height).toBeLessThanOrEqual(700);

  await page.setViewportSize({ width: 920, height: 620 });
  const boxSmall = await startButton.boundingBox();
  expect(boxSmall!.y).toBeGreaterThanOrEqual(0);
  expect(boxSmall!.y + boxSmall!.height).toBeLessThanOrEqual(620);

  await startButton.click();
  await expect(page.getByText("Clean node_modules and builds")).toBeVisible();
});

test("tier splitting separates YELLOW entries, hides 0 B entries, and removes checkboxes in RED", async ({ page }) => {
  await boot(page, {
    categories: [
      {
        id: "appcache",
        title: "Known app caches",
        tier: "GREEN",
        note: "fixture",
        manual: null,
        total: 3072,
        entries: [
          { id: "g1", path: "/fixture/Library/Caches/com.figma.desktop/Cache", size: 2048, size_known: true, owner: "Figma", reason: "ok", scope: "cache", restore: null },
          { id: "g0", path: "/fixture/Library/Caches/com.empty.app/Cache", size: 0, size_known: true, owner: "EmptyApp", reason: "empty", scope: "cache", restore: null },
          { id: "y1", path: "/fixture/Library/Caches/com.figma.desktop/Service Worker/CacheStorage", size: 1024, size_known: true, tier: "YELLOW", owner: "Figma", reason: "offline", scope: "sw", restore: null },
        ],
      },
      {
        id: "review_dev",
        title: "Data to review manually",
        tier: "RED",
        note: "manual",
        manual: "Review manually",
        total: 50 * 1024 * 1024,
        entries: [
          { id: "r1", path: "/fixture/.orbstack/data/data.img", size: 50 * 1024 * 1024, size_known: true, owner: "OrbStack", reason: "vm", scope: "vm", restore: null },
        ],
      },
    ],
  });
  await page.getByRole("button", { name: "Start scanning", exact: true }).click();

  const readySection = page.getByRole("region", { name: "Ready to clean" });
  const questionableSection = page.getByRole("region", { name: "Questionable" });
  const manualSection = page.getByRole("region", { name: "Manual action only" });

  await expect(readySection).toContainText("Known app caches");
  await expect(readySection).toContainText("2 KiB");
  await expect(questionableSection).toContainText("Known app caches");
  await expect(questionableSection).toContainText("1 KiB");
  await expect(page.getByText("1 selected · 2 KiB")).toBeVisible();

  await readySection.getByRole("button", { name: "Known app caches" }).click();
  await expect(readySection).toContainText("Figma");
  await expect(readySection).not.toContainText("EmptyApp");

  await expect(manualSection.locator('[role="checkbox"]')).toHaveCount(0);
  await manualSection.getByRole("button", { name: "Data to review manually" }).click();
  await expect(manualSection.locator('[role="checkbox"]')).toHaveCount(0);
});

test("not_found admissions appear in Already removed without raw OS error and confirm button shows ready bytes", async ({ page }) => {
  const readyEntry = { id: "ready-1", path: "/fixture/Library/Caches/com.figma.desktop/Cache", size: 2048, size_known: true, owner: "Figma", reason: "ok", scope: "cache", restore: null };
  await boot(page, {
    categories: [{ id: "appcache", title: "Known app caches", tier: "GREEN", note: "fixture", manual: null, total: 2048, entries: [readyEntry] }],
    preflight: {
      entries: [readyEntry],
      total: 2048,
      requested_count: 2,
      requested_total: 6144,
      blocked_total: 0,
      yellow_count: 0,
      requires_yellow_confirmation: false,
      blocked: [
        {
          id: "gone-1",
          path: "/fixture/Library/Caches/com.spotify.client/Cache",
          owner: "Spotify",
          state: "unknown",
          reasonCode: "not_found",
          detail: "metadata failed: No such file or directory (os error 2)",
          size: 4096,
        },
      ],
    },
  });
  await scanAndConfirm(page);
  const dialog = page.getByRole("dialog");
  const alreadyRemoved = dialog.getByRole("region", { name: /^Already removed \(1\)/ });
  await expect(alreadyRemoved).toBeVisible();
  await expect(alreadyRemoved).toContainText("Spotify cache");
  await expect(dialog).not.toContainText("os error 2");
  await expect(dialog).not.toContainText("metadata failed:");
  await expect(dialog.getByRole("region", { name: /^Not included/ })).toHaveCount(0);
  await expect(dialog.getByRole("button", { name: "Recheck", exact: true })).toHaveCount(0);
  await expect(dialog.getByRole("button", { name: "Confirm and clean · 2 KiB", exact: true })).toBeEnabled();
});

test("Disk Map shows empty explanation, live progress, and hydrates cachedMap on reload", async ({ page }) => {
  await boot(page);
  await page.getByRole("button", { name: "Disk Map", exact: true }).click();
  await expect(page.getByText("Map not built yet", { exact: true })).toBeVisible();
  await expect(page.getByText("Clean checks only known caches. Disk Map scans your entire home folder, which takes longer")).toBeVisible();

  await page.evaluate((bytes) => {
    (window as any).__deslopTest.treeJob = {
      phase: "running",
      visited_nodes: 420,
      scanned_bytes: bytes,
      current_folder: "Library",
    };
  }, 2 * GIB);
  await page.getByRole("button", { name: "View map", exact: true }).click();
  await expect(page.getByText("Scanned 2 GiB · 420 items")).toBeVisible();
  await expect(page.getByText("Scanning: Library")).toBeVisible();

  const cachedMap = {
    id: "cached-map-1",
    created_at: Math.floor(Date.now() / 1000) - 120,
    is_partial: false,
    skipped_nodes: 0,
    root: {
      id: "root",
      name: "fixture",
      path: "/fixture",
      size: 5 * GIB,
      is_dir: true,
      can_reveal: true,
      cleanup_rule_id: null,
      children: [
        { id: "lib", name: "Library", path: "/fixture/Library", size: 5 * GIB, is_dir: true, can_reveal: true, cleanup_rule_id: null, children: [] },
      ],
    },
  };
  await boot(page, { cachedMap });
  await page.getByRole("button", { name: "Disk Map", exact: true }).click();
  await expect(page.getByRole("button", { name: "Rescan", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "View map", exact: true })).toHaveCount(0);
  await expect(page.getByRole("button", { name: /^Library,/ })).toBeVisible();
  expect(await count(page, "start_tree_scan")).toBe(0);
});

test("Settings card is content-sized at 1040x700", async ({ page }) => {
  await page.setViewportSize({ width: 1040, height: 700 });
  await boot(page);
  await page.getByRole("button", { name: "Settings", exact: true }).click();
  const card = page.getByTestId("settings-card");
  await expect(card).toBeVisible();
  const box = await card.boundingBox();
  expect(box!.y + box!.height).toBeLessThan(700 - 100);
});

test("noise-only scan (0 B entries) shows empty state with Scan again", async ({ page }) => {
  await boot(page, {
    categories: [
      {
        id: "appcache",
        title: "Known app caches",
        tier: "GREEN",
        note: "fixture",
        manual: null,
        total: 0,
        entries: [
          { id: "z1", path: "/fixture/Library/Caches/com.empty.app/Cache", size: 0, size_known: true, owner: "EmptyApp", reason: "empty", scope: "cache", restore: null },
        ],
      },
    ],
  });
  await page.getByRole("button", { name: "Start scanning", exact: true }).click();
  await expect(page.getByText("No cleanup candidates found", { exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Scan again", exact: true })).toBeVisible();
  await expect(page.getByRole("button", { name: "Rescan", exact: true })).toHaveCount(0);
});

test("cleanup summary does not double-count not_found skipped entries", async ({ page }) => {
  await boot(page);
  await scanAndConfirm(page);
  await page.getByRole("button", { name: /^Confirm and clean/ }).click();
  const mixedResult = {
    run_id: "fixture-mixed",
    record_error: null,
    freed: 2048,
    freed_size_unknown: false,
    free_space_before: 5e10,
    free_space_after: 5e10 + 2048,
    free_space_delta: 2048,
    deleted: ["/fixture/d1", "/fixture/d2"],
    skipped: ["/fixture/b1", "/fixture/nf1"],
    errors: [],
    reinstall: [],
    outcomes: [
      { id: "d1", path: "/fixture/d1", status: "deleted", detail: "", freed: 1024, remaining: 0, measurement: "allocated" },
      { id: "d2", path: "/fixture/d2", status: "deleted", detail: "", freed: 1024, remaining: 0, measurement: "allocated" },
      { id: "b1", path: "/fixture/b1", status: "skipped", reason_code: "owner_running", owner: "Google Chrome", detail: "Google Chrome is running", freed: 0, remaining: 512, measurement: "allocated" },
      { id: "nf1", path: "/fixture/Library/Caches/com.spotify.client/Cache", status: "skipped", reason_code: "not_found", owner: "Spotify", detail: "metadata failed: No such file or directory (os error 2)", freed: 0, remaining: 0, measurement: "unknown" },
    ],
  };
  await page.evaluate((result) => { (window as any).__deslopTest.finishClean(result); }, mixedResult);
  await expect(page.getByText(/2 deleted · 1 skipped · 0 errors · 1 already removed/)).toBeVisible();
  await expect(page.getByText(/2 skipped/)).toHaveCount(0);
  const alreadyRemoved = page.getByRole("region", { name: /^Already removed \(1\)/ });
  await expect(alreadyRemoved).toBeVisible();
  await expect(alreadyRemoved).not.toContainText("os error 2");
});

test("sqlite_in_use admission parses bare comma-separated process list into chips", async ({ page }) => {
  await boot(page);
  await page.evaluate(() => {
    (window as any).__deslopTest.blocked = [
      {
        id: "dia-sql",
        path: "/fixture/Library/Caches/company.thebrowser.dia/Cache",
        owner: "Dia",
        state: "busy",
        reasonCode: "sqlite_in_use",
        detail: "Dia, Browser Helper (Aperitif)",
      },
    ];
  });
  await scanAndConfirm(page);
  const dialog = page.getByRole("dialog");
  const blocked = dialog.getByRole("region", { name: /^Not included \(1\)/ });
  await expect(blocked.getByText("Dia", { exact: true })).toBeVisible();
  await expect(blocked.getByText("Browser Helper (Aperitif)", { exact: true })).toBeVisible();
});
