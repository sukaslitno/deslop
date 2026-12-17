/**
 * Pure summary of a cleanup result for the result card and the toast.
 *
 * "Data removed" (sum of per-candidate `freed`) and "free space gained"
 * (`free_space_delta`, a before/after volume measurement) are different
 * quantities on APFS: open file handles of running apps and local Time
 * Machine snapshots can keep blocks allocated after unlink. Both numbers are
 * reported, and a gap is explained instead of hidden.
 */
export interface SummaryOutcome {
  status: string;
  freed: number;
  remaining?: number;
  measurement?: string;
  reason_code?: string;
}

export interface SummaryResult {
  freed: number;
  freed_size_unknown: boolean;
  outcomes: readonly SummaryOutcome[];
  deleted: readonly unknown[];
  skipped: readonly unknown[];
  errors: readonly unknown[];
  record_error: string | null;
  free_space_delta?: number | null;
}

export type CleanResultTitle = "finished" | "finishedWithIssues" | "nothingRemoved";

export interface CleanResultSummary {
  /** Bytes of data removed according to per-candidate measurement. */
  removedBytes: number;
  removedUnknown: boolean;
  /** True when at least one successful outcome only has a scan estimate. */
  removedIsEstimate: boolean;
  /** Signed free-space change on the volume (may be negative); null when not measured. */
  freeSpaceDelta: number | null;
  /** Free space grew substantially less than data removed. */
  spaceHeld: boolean;
  /** Clean completions (`deleted` + `completed`), excluding `partial` and `recreated`. */
  succeeded: number;
  deleted: number;
  completed: number;
  partial: number;
  recreated: number;
  skipped: number;
  alreadyRemoved: number;
  blockedSkipped: number;
  blockedBytes: number;
  failed: number;
  hasIssues: boolean;
  title: CleanResultTitle;
}

/** Free space below this share of removed data triggers the explanation. */
export const SPACE_HELD_RATIO = 0.7;

const SUCCESS_STATUSES = new Set(["deleted", "completed"]);
const EFFECT_STATUSES = new Set(["deleted", "completed", "partial", "recreated"]);

export function isSuccessfulOutcome(status: string) {
  return SUCCESS_STATUSES.has(status);
}

export function summarizeCleanResult(result: SummaryResult): CleanResultSummary {
  const outcomes = result.outcomes ?? [];
  const counted = outcomes.length > 0;
  const deleted = counted ? outcomes.filter((outcome) => outcome.status === "deleted").length : result.deleted.length;
  const completed = counted ? outcomes.filter((outcome) => outcome.status === "completed").length : 0;
  const succeeded = deleted + completed;
  const skippedOutcomes = counted ? outcomes.filter((outcome) => outcome.status === "skipped") : [];
  const skipped = counted ? skippedOutcomes.length : result.skipped.length;
  const alreadyRemoved = counted
    ? skippedOutcomes.filter((outcome) => (outcome.reason_code ?? "").trim() === "not_found").length
    : 0;
  const blockedSkipped = skipped - alreadyRemoved;
  const blockedBytes = counted
    ? skippedOutcomes.reduce((sum, outcome) => {
        if ((outcome.reason_code ?? "").trim() === "not_found") return sum;
        const remaining = outcome.remaining ?? 0;
        return sum + (Number.isFinite(remaining) ? Math.max(0, remaining) : 0);
      }, 0)
    : 0;
  const failed = counted
    ? outcomes.filter((outcome) => outcome.status === "error" || outcome.status === "unknown").length
    : result.errors.length;
  const partial = outcomes.filter((outcome) => outcome.status === "partial").length;
  const recreated = outcomes.filter((outcome) => outcome.status === "recreated").length;
  const withEffect = outcomes.filter((outcome) => EFFECT_STATUSES.has(outcome.status));
  const removedBytes = Math.max(0, result.freed);
  const rawDelta = result.free_space_delta;
  const freeSpaceDelta = typeof rawDelta === "number" && Number.isFinite(rawDelta) ? rawDelta : null;
  const spaceHeld = freeSpaceDelta !== null && removedBytes > 0 && freeSpaceDelta < removedBytes * SPACE_HELD_RATIO;
  const hasIssues = blockedSkipped > 0 || failed > 0 || partial > 0 || recreated > 0 || Boolean(result.record_error);
  return {
    removedBytes,
    removedUnknown: result.freed_size_unknown || completed > 0,
    removedIsEstimate: withEffect.some((outcome) => outcome.measurement === "scanEstimate"),
    freeSpaceDelta,
    spaceHeld,
    succeeded,
    deleted,
    completed,
    partial,
    recreated,
    skipped,
    alreadyRemoved,
    blockedSkipped,
    blockedBytes,
    failed,
    hasIssues,
    title: hasIssues ? "finishedWithIssues" : succeeded > 0 ? "finished" : "nothingRemoved",
  };
}
