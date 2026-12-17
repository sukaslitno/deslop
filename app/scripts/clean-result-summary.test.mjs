import assert from "node:assert/strict";
import test from "node:test";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const output = process.env.DESLOP_STATE_TEST_OUTPUT;
if (!output) throw new Error("DESLOP_STATE_TEST_OUTPUT is required");
const { summarizeCleanResult } = await import(pathToFileURL(resolve(output, "clean-result-summary.js")).href);

const GB = 1024 ** 3;
const base = { freed: 0, freed_size_unknown: false, outcomes: [], deleted: [], skipped: [], errors: [], record_error: null, free_space_delta: null };

test("reports removed data and free-space gain as separate numbers", () => {
  const summary = summarizeCleanResult({ ...base, freed: 3 * GB, free_space_delta: 2.9 * GB, outcomes: [{ status: "deleted", freed: 3 * GB }] });
  assert.equal(summary.removedBytes, 3 * GB);
  assert.equal(summary.freeSpaceDelta, 2.9 * GB);
  assert.equal(summary.spaceHeld, false);
  assert.equal(summary.title, "finished");
});

test("explains when free space grew much less than data removed", () => {
  const summary = summarizeCleanResult({ ...base, freed: 3 * GB, free_space_delta: 0.3 * GB, outcomes: [{ status: "deleted", freed: 3 * GB }] });
  assert.equal(summary.spaceHeld, true);
});

test("an unmeasured delta stays null and never triggers the explanation", () => {
  const summary = summarizeCleanResult({ ...base, freed: GB, outcomes: [{ status: "deleted", freed: GB }] });
  assert.equal(summary.freeSpaceDelta, null);
  assert.equal(summary.spaceHeld, false);
  const legacy = summarizeCleanResult({ ...base, freed: GB, free_space_delta: undefined, outcomes: [{ status: "deleted", freed: GB }] });
  assert.equal(legacy.freeSpaceDelta, null);
});

test("a negative delta is preserved rather than clamped to zero", () => {
  const summary = summarizeCleanResult({ ...base, freed: GB, free_space_delta: -5, outcomes: [{ status: "deleted", freed: GB }] });
  assert.equal(summary.freeSpaceDelta, -5);
  assert.equal(summary.spaceHeld, true);
});

test("partial and recreated outcomes raise issues and are counted separately from deleted", () => {
  const summary = summarizeCleanResult({ ...base, freed: GB, outcomes: [
    { status: "partial", freed: GB / 2, remaining: GB / 4, measurement: "allocated" },
    { status: "recreated", freed: GB / 2, measurement: "scanEstimate" },
  ] });
  assert.equal(summary.succeeded, 0);
  assert.equal(summary.deleted, 0);
  assert.equal(summary.partial, 1);
  assert.equal(summary.recreated, 1);
  assert.equal(summary.failed, 0);
  assert.equal(summary.hasIssues, true);
  assert.equal(summary.removedIsEstimate, true);
  assert.equal(summary.title, "finishedWithIssues");
});

test("completed native tool marks removed size unknown and counts separately from deleted", () => {
  const summary = summarizeCleanResult({ ...base, outcomes: [
    { status: "completed", freed: 0, measurement: "unknown" },
  ] });
  assert.equal(summary.completed, 1);
  assert.equal(summary.deleted, 0);
  assert.equal(summary.succeeded, 1);
  assert.equal(summary.removedUnknown, true);
  assert.equal(summary.hasIssues, false);
  assert.equal(summary.title, "finished");
});

test("skipped, error and unknown outcomes are issues", () => {
  const summary = summarizeCleanResult({ ...base, outcomes: [
    { status: "skipped", freed: 0 }, { status: "error", freed: 0 }, { status: "unknown", freed: 0 },
  ] });
  assert.equal(summary.skipped, 1);
  assert.equal(summary.failed, 2);
  assert.equal(summary.title, "finishedWithIssues");
  assert.equal(summarizeCleanResult(base).title, "nothingRemoved");
});

test("already-removed (not_found) skipped outcomes do not trigger issues or count toward blockedBytes", () => {
  const summary = summarizeCleanResult({
    ...base,
    freed: GB,
    outcomes: [
      { status: "deleted", freed: GB },
      { status: "skipped", freed: 0, reason_code: "not_found", remaining: 500 },
    ],
  });
  assert.equal(summary.skipped, 1);
  assert.equal(summary.alreadyRemoved, 1);
  assert.equal(summary.blockedSkipped, 0);
  assert.equal(summary.blockedBytes, 0);
  assert.equal(summary.hasIssues, false);
  assert.equal(summary.title, "finished");

  const onlyGone = summarizeCleanResult({
    ...base,
    outcomes: [{ status: "skipped", freed: 0, reason_code: "not_found" }],
  });
  assert.equal(onlyGone.alreadyRemoved, 1);
  assert.equal(onlyGone.blockedSkipped, 0);
  assert.equal(onlyGone.hasIssues, false);
  assert.equal(onlyGone.title, "nothingRemoved");
});

test("blocked skipped outcomes sum positive remaining bytes separately from alreadyRemoved", () => {
  const summary = summarizeCleanResult({
    ...base,
    freed: 100,
    outcomes: [
      { status: "deleted", freed: 100 },
      { status: "skipped", freed: 0, reason_code: "owner_running", remaining: 1024 },
      { status: "skipped", freed: 0, reason_code: "sqlite_in_use", remaining: 2048 },
      { status: "skipped", freed: 0, reason_code: "excluded", remaining: -50 },
      { status: "skipped", freed: 0, reason_code: "not_found", remaining: 9999 },
      { status: "partial", freed: 10, remaining: 4096 },
    ],
  });
  assert.equal(summary.skipped, 4);
  assert.equal(summary.alreadyRemoved, 1);
  assert.equal(summary.blockedSkipped, 3);
  assert.equal(summary.blockedBytes, 3072);
  assert.equal(summary.hasIssues, true);
  assert.equal(summary.title, "finishedWithIssues");

  const legacy = summarizeCleanResult({ ...base, skipped: ["/a", "/b"] });
  assert.equal(legacy.skipped, 2);
  assert.equal(legacy.alreadyRemoved, 0);
  assert.equal(legacy.blockedSkipped, 2);
  assert.equal(legacy.blockedBytes, 0);
  assert.equal(legacy.hasIssues, true);
});
