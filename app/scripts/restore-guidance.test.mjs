import assert from "node:assert/strict";
import test from "node:test";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const output = process.env.DESLOP_STATE_TEST_OUTPUT;
if (!output) throw new Error("DESLOP_STATE_TEST_OUTPUT is required");
const { groupRestoreInstructions } = await import(
  pathToFileURL(resolve(output, "restore-guidance.js")).href
);

const ALL_KNOWN = [
  ["Run your package install command in this project.", "project", "restoreProjectNode"],
  ["Run cargo build in this project.", "project", "restoreProjectCargo"],
  ["Run the project's Next.js build command.", "project", "restoreProjectNext"],
  ["Open the owning application after cleanup; it may recreate cache data.", "other", "restoreAppRecreate"],
  ["Reopen the browser; it recreates its caches while you browse.", "other", "restoreBrowserRecreate"],
  ["The tool rebuilds its cache on the next run.", "other", "restoreToolRebuild"],
  ["Run Codex again to download required runtimes.", "other", "restoreCodex"],
  ["Re-run the model or dataset download.", "other", "restoreHf"],
  ["Xcode rebuilds derived data on next build", "other", "restoreXcodeDerived"],
  ["Reconnect the device; Xcode downloads the symbols again.", "other", "restoreXcodeDevice"],
  ["Recreate needed simulators in Xcode → Devices and Simulators.", "other", "restoreXcodeSim"],
  ["Open a SwiftUI preview in Xcode to recreate its simulator.", "other", "restoreXcodePreview"],
  ["Reconnect the device in Xcode to rebuild CoreDevice caches.", "other", "restoreXcodeCoreDevice"],
  ["The browser downloads the models again on demand.", "other", "restoreBrowserModels"],
  ["Safari rebuilds its cache while you browse.", "other", "restoreSafari"],
  ["Adobe apps rebuild the media cache on next open; large projects take time.", "other", "restoreAdobe"],
  ["Open the sync client; it rebuilds its cache.", "other", "restoreSyncClient"],
  ["Open Telegram; cloud media is downloaded again as you view chats.", "other", "restoreTelegram"],
  ["Launch Steam; missing shader caches are downloaded or compiled again.", "other", "restoreSteam"],
  ["Open Spotify to re-download any offline playlists.", "other", "restoreSpotify"],
  ["Run pnpm install in a project to repopulate needed packages.", "other", "restorePnpm"],
  ["Run cargo build; crates are downloaded again.", "other", "restoreCargo"],
  ["Run rustup update if you need to resume an interrupted install.", "other", "restoreRustup"],
  ["Run go mod download or go build to restore modules.", "other", "restoreGo"],
  ["Run your Gradle build; it repopulates the cache.", "other", "restoreGradle"],
  ["Run the tool again to re-download its cached assets.", "other", "restoreToolAssets"],
  ["macOS recreates the shared pasteboard automatically when you copy again.", "other", "restorePasteboard"],
  ["New crash reports are written automatically when an app crashes.", "other", "restoreCrashReports"],
  ["npx playwright install", "other", "restorePlaywright"],
  ["Reopen the JetBrains IDE; it rebuilds its indexes.", "other", "restoreJetbrains"],
  ["Run the package tool again to download any pruned data.", "other", "restorePackageTool"],
  ["Review and remove them yourself in Finder or the owning application.", "other", "restoreManual"],
  ["Remove models yourself with the owning app (for example `ollama rm`).", "other", "restoreManualModels"],
];

test("every known backend restore instruction maps to its exact kind and key", () => {
  for (const [text, expectedKind, expectedKey] of ALL_KNOWN) {
    const grouped = groupRestoreInstructions([["/tmp/unknown/path", text]]);
    assert.equal(grouped.totalCount, 1, text);
    const list = expectedKind === "project" ? grouped.project : grouped.other;
    assert.equal(list.length, 1, text);
    assert.equal(list[0].key, expectedKey, text);
    assert.equal(list[0].rawText, text);
  }
});

test("other instructions deduplicate, merge sorted owners, skip generic owners, and switch to namedKey", () => {
  const genericApp = "Open the owning application after cleanup; it may recreate cache data.";
  const genericBrowser = "Reopen the browser; it recreates its caches while you browse.";
  const genericTool = "The tool rebuilds its cache on the next run.";
  const owners = new Map([
    ["/Users/a/Library/Caches/com.tinyspeck.slackmacgap", "Slack"],
    ["/Users/a/Library/Caches/com.unknown.app", "Application"],
    ["/Users/a/Library/Caches/arc", "Arc"],
    ["/Users/a/Library/Caches/chrome", "Browser"],
    ["/Users/a/Library/Caches/macos-log", "macOS"],
    ["/Users/a/.cache/ruff", "Developer tools"],
  ]);

  const grouped = groupRestoreInstructions(
    [
      ["/Users/a/Library/Caches/com.tinyspeck.slackmacgap", genericApp],
      ["/Users/a/Library/Caches/com.figma.Desktop", genericApp],
      ["/Users/a/Library/Caches/com.unknown.app", genericApp],
      ["/Users/a/Library/Caches/macos-log", genericApp],
      ["/Users/a/Library/Caches/arc", genericBrowser],
      ["/Users/a/Library/Caches/chrome", genericBrowser],
      ["/Users/a/.cache/ruff", genericTool],
    ],
    owners,
  );

  assert.equal(grouped.project.length, 0);
  assert.equal(grouped.other.length, 3);
  assert.equal(grouped.totalCount, 3);

  const appGroup = grouped.other.find((g) => g.rawText === genericApp);
  assert.equal(appGroup.key, "restoreAppRecreateNamed");
  assert.deepEqual(appGroup.owners, ["Figma", "Slack"]);
  assert.equal(appGroup.count, 4);

  const browserGroup = grouped.other.find((g) => g.rawText === genericBrowser);
  assert.equal(browserGroup.key, "restoreBrowserRecreateNamed");
  assert.deepEqual(browserGroup.owners, ["Arc"]);
  assert.equal(browserGroup.count, 2);

  const toolGroup = grouped.other.find((g) => g.rawText === genericTool);
  assert.equal(toolGroup.key, "restoreToolRebuild");
  assert.deepEqual(toolGroup.owners, []);
  assert.equal(toolGroup.count, 1);
});

test("project instructions stay separate per project path and deduplicate identical (path, key)", () => {
  const node = "Run your package install command in this project.";
  const cargo = "Run cargo build in this project.";
  const grouped = groupRestoreInstructions([
    ["/Users/a/proj/web/node_modules", node],
    ["/Users/a/proj/web/node_modules", node],
    ["/Users/a/proj/api/node_modules", node],
    ["/Users/a/proj/api/target", cargo],
  ]);

  assert.equal(grouped.project.length, 3);
  assert.equal(grouped.other.length, 0);
  assert.equal(grouped.totalCount, 3);
  assert.deepEqual(grouped.project.map((g) => g.paths), [
    ["/Users/a/proj/web/node_modules"],
    ["/Users/a/proj/api/node_modules"],
    ["/Users/a/proj/api/target"],
  ]);
});

test("unknown instructions stay in other with key null and deduplicate by rawText", () => {
  const grouped = groupRestoreInstructions([
    ["/tmp/a", "Run custom-tool --rebuild."],
    ["/tmp/b", "Run custom-tool --rebuild."],
  ]);
  assert.equal(grouped.other.length, 1);
  assert.equal(grouped.other[0].key, null);
  assert.equal(grouped.other[0].rawText, "Run custom-tool --rebuild.");
  assert.equal(grouped.other[0].count, 2);
});
