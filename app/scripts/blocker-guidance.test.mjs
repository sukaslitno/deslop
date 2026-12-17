import assert from "node:assert/strict";
import test from "node:test";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const output = process.env.DESLOP_STATE_TEST_OUTPUT;
if (!output) throw new Error("DESLOP_STATE_TEST_OUTPUT is required");
const {
  blockerHintKey,
  parseBlockerProcesses,
  formatProcessPreview,
  isAlreadyRemovedCode,
  splitAdmissions,
  isRawOsDetail,
} = await import(pathToFileURL(resolve(output, "blocker-guidance.js")).href);

test("blockerHintKey classifies busy owners and returns null for non-busy reasons", () => {
  assert.equal(blockerHintKey("Cursor", "not_found"), null);
  assert.equal(blockerHintKey("Cursor", "excluded"), null);
  assert.equal(blockerHintKey("Cursor", "permission_denied"), null);
  assert.equal(blockerHintKey("Cursor", null), null);

  for (const app of ["Google Drive", "Dropbox", "OneDrive", "Raycast", "Docker", "OrbStack", "Colima"]) {
    assert.equal(blockerHintKey(app, "owner_running"), "blockerHintMenuBar", app);
  }
  for (const tool of ["uv", "Playwright", "cargo", "pnpm", "npm", "yarn", "pip", "go", "rustup", "Gradle", "Package tools", "Developer tools", "Codex CLI", "Claude Code", "PyTorch", "Prisma", "Puppeteer", "Whisper"]) {
    assert.equal(blockerHintKey(tool, "singleton_lock_live"), "blockerHintCli", tool);
  }
  for (const browser of ["Safari", "Arc", "Dia", "Google Chrome", "Google Chrome Canary", "Brave Browser", "Microsoft Edge", "Chromium", "Vivaldi", "Opera", "Firefox", "Zen", "Orion"]) {
    assert.equal(blockerHintKey(browser, "sqlite_in_use"), "blockerHintBrowser", browser);
  }

  assert.equal(blockerHintKey("Google Chrome", "owner_running", "Google Chrome is running (Google Chrome)"), "blockerHintBrowser");
  assert.equal(blockerHintKey("Project Rust build", "owner_running", "Project Rust build is running (cargo, rustc)"), "blockerHintCli");
  assert.equal(blockerHintKey("", "owner_running", "held by uv"), "blockerHintCli");
  assert.equal(blockerHintKey("Cursor", "owner_running", "Cursor is running (Cursor)"), "blockerHintApp");
  assert.equal(blockerHintKey(null, "owner_running", ""), "blockerHintApp");
});

test("parseBlockerProcesses extracts, trims, and deduplicates process names", () => {
  assert.deepEqual(parseBlockerProcesses("Cursor is running (Cursor Helper, Cursor, Cursor)"), ["Cursor Helper", "Cursor"]);
  assert.deepEqual(
    parseBlockerProcesses("Cursor is running (Cursor Helper (Renderer), Cursor Helper (GPU), Cursor)"),
    ["Cursor Helper (Renderer)", "Cursor Helper (GPU)", "Cursor"],
  );
  assert.deepEqual(parseBlockerProcesses("Lock held by pid 1234"), ["pid 1234"]);
  assert.deepEqual(parseBlockerProcesses("Database open by sqlite3, Cursor, ."), ["sqlite3", "Cursor"]);
  assert.deepEqual(parseBlockerProcesses("Blocked by processes: node, pnpm, node."), ["node", "pnpm"]);
  assert.deepEqual(parseBlockerProcesses("Lock held by processes: node, pnpm"), ["node", "pnpm"]);
  assert.deepEqual(parseBlockerProcesses("Cursor is running ()"), []);
  assert.deepEqual(parseBlockerProcesses("Cursor is running"), []);
  assert.deepEqual(parseBlockerProcesses("Protected by your cleanup exclusion."), []);
  assert.deepEqual(parseBlockerProcesses("Google Chrome, Dia", "sqlite_in_use"), ["Google Chrome", "Dia"]);
  assert.deepEqual(
    parseBlockerProcesses("Dia, Browser Helper (Aperitif)", "sqlite_in_use"),
    ["Dia", "Browser Helper (Aperitif)"],
  );
  assert.deepEqual(parseBlockerProcesses("SQLite database in /tmp/foo", "sqlite_in_use"), []);
  assert.deepEqual(parseBlockerProcesses(null), []);
});

test("formatProcessPreview slices visible items and counts hidden ones", () => {
  assert.deepEqual(formatProcessPreview(["a", "b"]), { visible: ["a", "b"], hiddenCount: 0 });
  assert.deepEqual(formatProcessPreview(["a", "b", "c", "d", "e"]), { visible: ["a", "b", "c"], hiddenCount: 2 });
  assert.deepEqual(formatProcessPreview(["a", "b", "c"], 1), { visible: ["a"], hiddenCount: 2 });
  assert.deepEqual(formatProcessPreview(["a", "b"], 0), { visible: [], hiddenCount: 2 });
});

test("isAlreadyRemovedCode, splitAdmissions, and isRawOsDetail handle expected inputs", () => {
  assert.equal(isAlreadyRemovedCode("not_found"), true);
  assert.equal(isAlreadyRemovedCode(" not_found "), true);
  assert.equal(isAlreadyRemovedCode("owner_running"), false);
  assert.equal(isAlreadyRemovedCode(undefined), false);

  const { blocked, alreadyRemoved } = splitAdmissions([
    { id: "1", reasonCode: "owner_running" },
    { id: "2", reasonCode: "not_found" },
    { id: "3", reason_code: "not_found" },
    { id: "4", reason_code: "sqlite_in_use" },
  ]);
  assert.deepEqual(blocked.map((a) => a.id), ["1", "4"]);
  assert.deepEqual(alreadyRemoved.map((a) => a.id), ["2", "3"]);

  assert.equal(isRawOsDetail("metadata failed: No such file or directory (os error 2)"), true);
  assert.equal(isRawOsDetail("os error 13"), true);
  assert.equal(isRawOsDetail("metadata failed: boom"), true);
  assert.equal(isRawOsDetail("no such file or directory"), true);
  assert.equal(isRawOsDetail("Cursor is running (Cursor)"), false);
  assert.equal(isRawOsDetail(null), false);
});
