import { Fragment, useCallback, useEffect, useMemo, useRef, useState, type ReactNode } from "react";
import { open } from "@tauri-apps/plugin-dialog";
import diskIcon from "@/assets/storage-drive-3d-256.png";
import automationEmptyIcon from "@/assets/figma/automation-empty.svg?no-inline";
import warningHex from "@/assets/figma/warning-hex.svg?no-inline";
import {
  api,
  type Category,
  type CleanupExclusion,
  type DiskInfo,
  type Entry,
  type Preflight,
  type ScanJobStatus,
  type Tier,
  type TreeJobStatus,
  type MapSnapshot,
  type ExternalLinkAvailability,
  type CleanupBreakdownSnapshot,
  type CleanupCategoryId,
  type AppPreferences,
  type AppPreferencesPatch,
  type ScanSnapshot,
  type CleanResult,
  type Admission,
  type CandidateOutcome,
} from "@/lib/api";
import { cn, human } from "@/lib/utils";
import {
  Badge,
  Button,
  ButtonIcon,
  ButtonSmall,
  Checkbox,
  Controls,
  DiskStats,
  Icon,
  Island,
  Progress,
  TabBar,
  Tooltip,
  TooltipContent,
  TooltipProvider,
  TooltipTrigger,
} from "@/design-system";
import { toast, ToastHost } from "@/lib/toast";
import { Treemap } from "@/components/treemap";
import { mapScreenState } from "@/lib/map-screen-state";
import { OrbitingCircles } from "@/components/orbiting-circles";
import { ScanningGlow } from "@/components/scanning-glow";
import { scanCtaFor } from "@/lib/clean-screen-state";
import { resolveAppGroupName } from "@/lib/app-cache-name";
import {
  cacheLeaf,
  describeEntryPath,
  disambiguateLabels,
  filterNoiseCategories,
  splitCategoriesByTier,
  tierCategoryKey,
} from "@/lib/cleanup-display";
import {
  blockerHintKey,
  formatProcessPreview,
  isAlreadyRemovedCode,
  isRawOsDetail,
  parseBlockerProcesses,
  splitAdmissions,
} from "@/lib/blocker-guidance";
import { groupRestoreInstructions } from "@/lib/restore-guidance";
import { admissionReasonKey, outcomeLabelKey } from "@/lib/admission-reason";
import { isSuccessfulOutcome, summarizeCleanResult } from "@/lib/clean-result-summary";
import { entryTier, initialSelection as computeInitialSelection, selectableEntries } from "@/lib/initial-selection";
import { normalizeMapTree } from "@/lib/map-snapshot";
import { initialMessage, LocaleProvider, useLocale } from "@/i18n";

type AppRoute = "clean" | "map" | "automations" | "assistant" | "settings";
type WorkspaceRoute = Exclude<AppRoute, "settings">;
type Translator = ReturnType<typeof useLocale>["t"];

type CleanContext = {
  requestedCount: number;
  requestedTotal: number;
  requestedHasUnknown: boolean;
  blockedCount: number;
  blockedTotal: number;
  blockedHasUnknown: boolean;
};

function diskLabel(bytes: number) {
  return human(bytes);
}

function formatNumber(value: number, locale: string) {
  return new Intl.NumberFormat(locale).format(value);
}

function formatEntryLabel(
  path: string,
  t: Translator,
  options?: { owner?: string | null; omitOwner?: boolean },
): string {
  const described = describeEntryPath(path, options);
  if (!described.key) return described.fallback;
  return described.owner ? t(described.key, { owner: described.owner }) : t(described.key);
}

function projectFolderName(path: string): string {
  const parts = path.split(/[\\/]+/).filter(Boolean);
  const last = parts[parts.length - 1]?.toLowerCase();
  if ((last === "node_modules" || last === "target" || last === ".next") && parts.length >= 2) {
    return parts[parts.length - 2];
  }
  return cacheLeaf(path);
}

function admissionReasonCode(admission: Admission): string | undefined {
  // The backend struct is camelCase; accept the snake_case spelling too so a
  // serde change on either side cannot regress the UI to raw text.
  return admission.reasonCode ?? (admission as { reason_code?: string }).reason_code;
}

function PathLabel({
  label,
  path,
  className,
  wrapperClassName,
}: {
  label: string;
  path: string;
  className?: string;
  wrapperClassName?: string;
}) {
  return (
    <span className={cn("inline-flex min-w-0 max-w-full items-center [&>span]:min-w-0 [&>span]:max-w-full", wrapperClassName)}>
      <Tooltip>
        <TooltipTrigger asChild>
          <span
            className={cn("block min-w-0 max-w-full truncate select-text", className)}
            style={{ lineHeight: "1.3" }}
            title={path}
          >
            {label}
          </span>
        </TooltipTrigger>
        <TooltipContent className="select-text break-all">{path}</TooltipContent>
      </Tooltip>
    </span>
  );
}

function formatTotalSize(
  total: number,
  hasUnknown: boolean,
  t: ReturnType<typeof useLocale>["t"],
) {
  if (!hasUnknown) return human(total);
  return total > 0 ? t("atLeastBytes", { bytes: human(total) }) : t("sizeUnknown");
}

function formatEntrySize(
  entry: { size: number; size_known?: boolean },
  t: ReturnType<typeof useLocale>["t"],
) {
  return formatTotalSize(entry.size, entry.size_known === false, t);
}

async function copyPathToClipboard(path: string, t: ReturnType<typeof useLocale>["t"]) {
  try {
    await navigator.clipboard.writeText(path);
    toast(t("mapPathCopied"));
  } catch {
    toast(t("mapCopyFailed"), "danger");
  }
}

function PathActions({
  path,
  isMac,
  onReveal,
}: {
  path: string;
  isMac: boolean;
  onReveal?: () => void;
}) {
  const { t } = useLocale();
  const revealLabel = isMac ? t("showInFinder") : t("showInFolder");
  return (
    <span className="inline-flex shrink-0 items-center gap-[var(--vc-gap-4)]">
      <button
        aria-label={t("copyPath")}
        className="vc-corner-smooth grid size-6 cursor-pointer place-items-center rounded-[var(--vc-radius-4)] text-[var(--vc-text-secondary)] outline-none hover:bg-[var(--vc-surface-active)] hover:text-[var(--vc-text-primary)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
        onClick={() => void copyPathToClipboard(path, t)}
        title={t("copyPath")}
        type="button"
      >
        <Icon className="size-3.5" name="copy" />
      </button>
      {onReveal ? (
        <button
          aria-label={revealLabel}
          className="vc-corner-smooth grid size-6 cursor-pointer place-items-center rounded-[var(--vc-radius-4)] text-[var(--vc-text-secondary)] outline-none hover:bg-[var(--vc-surface-active)] hover:text-[var(--vc-text-primary)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
          onClick={onReveal}
          title={revealLabel}
          type="button"
        >
          <Icon className="size-3.5" name="folder" />
        </button>
      ) : null}
    </span>
  );
}

// Main Palette only — one token per candidate category, no second palette.
const STORAGE_CATEGORY_META: Record<CleanupCategoryId, { token: string }> = {
  agentCaches: { token: "bg-[var(--vc-color-aqua)]" },
  editorCaches: { token: "bg-[var(--vc-color-purple)]" },
  applicationCaches: { token: "bg-[var(--vc-color-blue)]" },
  packageCaches: { token: "bg-[var(--vc-color-orange)]" },
  developerCaches: { token: "bg-[var(--vc-color-green)]" },
  modelCaches: { token: "bg-[var(--vc-color-dark-aqua)]" },
  projectArtifacts: { token: "bg-[var(--vc-color-purple)]" },
};

const RULE_TITLE_KEYS = {
  claude: "ruleClaude",
  codex: "ruleCodex",
  editors: "ruleEditors",
  appcache: "ruleAppCache",
  pkg: "rulePackageCache",
  xcode: "ruleXcode",
  hf: "ruleHuggingFace",
  browsers: "ruleBrowsers",
  devcaches: "ruleDevCaches",
  maclogs: "ruleMacLogs",
  review_models: "ruleReviewModels",
  review_dev: "ruleReviewDev",
} as const;

function localizedCategoryTitle(category: Pick<Category, "id" | "title">, t: Translator) {
  const key = RULE_TITLE_KEYS[category.id as keyof typeof RULE_TITLE_KEYS];
  return key ? t(key) : category.title;
}

function localizedRuleLabel(label: string, t: Translator) {
  return localizedCategoryTitle({ id: label, title: label }, t);
}

function StorageBreakdownBar({
  disk,
  breakdown,
  scanning,
}: {
  disk: DiskInfo | null;
  breakdown: CleanupBreakdownSnapshot | null;
  scanning: boolean;
}) {
  const { t, locale } = useLocale();
  const capacity = breakdown?.volumeCapacityBytes ?? disk?.total ?? 0;
  const available = breakdown?.volumeAvailableBytes ?? disk?.free ?? 0;
  const categories = breakdown?.categories ?? [];
  const candidateBytes = categories.reduce((total, category) => total + category.measuredBytes, 0);
  const used = Math.max(0, capacity - available);
  const otherUsed = Math.max(0, used - candidateBytes);
  const percent = (bytes: number) => capacity > 0 ? (bytes / capacity) * 100 : 0;
  const age = breakdown ? Math.max(0, Math.floor(Date.now() / 1000 - breakdown.completedAt)) : 0;
  const relative = new Intl.RelativeTimeFormat(locale, { numeric: "auto" });
  const ageLabel = age < 60 ? relative.format(0, "second") : age < 3600 ? relative.format(-Math.floor(age / 60), "minute") : relative.format(-Math.floor(age / 3600), "hour");
  const caption = !breakdown
    ? scanning ? t("scanProgress") : t("scanToCalculate")
    : scanning ? t("scanProgressPrevious") : t(breakdown.isPartial ? "basedPartial" : "basedCompleted", { age: ageLabel });
  const Segment = ({ label, bytes, color }: { label: string; bytes: number; color: string }) => bytes > 0 ? (
    <div
      role="img"
      tabIndex={0}
      aria-label={`${label}: ${human(bytes)}`}
      className={cn("relative h-full shrink-0 overflow-hidden first:rounded-l-full last:rounded-r-full outline-none focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)] focus-visible:ring-inset", color)}
      style={{ width: `${percent(bytes)}%` }}
    />
  ) : null;
  return (
    <section className="vc-corner-smooth w-full rounded-[var(--vc-radius-24)] border border-[var(--vc-border-subtle)] bg-[var(--vc-surface-foreground)] px-[var(--vc-gap-24)] py-[var(--vc-gap-16)]" aria-label={t("storageBreakdown")}>
      <div className="flex items-start justify-between gap-4">
        <div className="flex min-w-0 items-center gap-2">
          <img className="size-11 shrink-0" src={diskIcon} alt="" />
          <div className="min-w-0">
            <p className="text-[var(--vc-text-secondary)] text-style-caption font-medium tracking-[0.08em] uppercase">{t("currentVolume")}</p>
            {disk ? <p className="truncate text-style-body-small tracking-tight"><span className="text-style-heading font-medium tabular-nums">{t("availableOf", { available: human(available), capacity: human(capacity) })}</span></p> : <p className="text-[var(--vc-text-secondary)] mt-0.5 text-style-body-small">{t("readingCapacity")}</p>}
          </div>
        </div>
        {breakdown && <span className="text-[var(--vc-text-secondary)] pt-1 text-right text-style-caption tabular-nums">{candidateBytes ? t("candidateData", { bytes: human(candidateBytes) }) : t("noVerifiedCandidates")}</span>}
      </div>
      <div className="mt-4 flex h-5 overflow-hidden rounded-[var(--vc-radius-full)] border border-[var(--vc-border-subtle)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-2)]" aria-label={t("capacitySegments")}>
        <Segment label={t("otherUsed")} bytes={otherUsed} color="bg-[var(--vc-surface-active)]" />
        {categories.map((category) => <Segment key={category.categoryId} label={t(category.categoryId)} bytes={category.measuredBytes} color={STORAGE_CATEGORY_META[category.categoryId].token} />)}
        <Segment label={t("available")} bytes={available} color="bg-[var(--vc-color-white)]" />
      </div>
      <div className="text-[var(--vc-text-secondary)] mt-2 text-style-caption" aria-live="polite">{caption}</div>
      {breakdown?.measurementKind === "logicalFallback" && candidateBytes > 0 && <div className="text-[var(--vc-text-secondary)] mt-1 text-style-caption">{t("candidateDataLogicalEstimate")}</div>}
      {breakdown && categories.length > 0 && <ul className="mt-3 flex flex-wrap gap-x-4 gap-y-1 text-style-caption" aria-label={t("candidateCategories")}>
        {categories.map((category) => {
          const meta = STORAGE_CATEGORY_META[category.categoryId];
          const label = t(category.categoryId);
          return <li key={category.categoryId} className="flex items-center gap-1.5" tabIndex={0} aria-label={`${label}: ${human(category.measuredBytes)}, ${t("candidateCount", { count: category.candidateCount })}`}><span className={cn("vc-corner-smooth size-2 rounded-[var(--vc-radius-2)]", meta.token)} aria-hidden="true" />{label} · {human(category.measuredBytes)} · {t("candidateCount", { count: category.candidateCount })}</li>;
        })}
      </ul>}
      {breakdown && categories.length === 0 && <div className="text-[var(--vc-text-secondary)] mt-3 text-style-caption">{t("noVerifiedCandidates")}</div>}
    </section>
  );
}

const FALLBACK_PREFERENCES: AppPreferences = {
  schemaVersion: 1,
  locale: "en",
  appearance: "system",
  safeCandidateSelection: "automatic",
  sizeUnits: "binary",
  rememberLastMapFolder: false,
  lastMapFolder: null,
};

export default function App() {
  const [preferences, setPreferences] = useState<AppPreferences | null>(null);
  useEffect(() => {
    void api.getPreferences().then((response) => {
      const locale = response.hasPersistedPreferences
        ? response.preferences.locale
        : navigator.language.toLowerCase().startsWith("ru") ? "ru" : "en";
      setPreferences({ ...response.preferences, locale });
    }).catch(() => setPreferences(FALLBACK_PREFERENCES));
  }, []);
  if (!preferences) {
    const locale = navigator.language.toLowerCase().startsWith("ru") ? "ru" : "en";
    return <div className="flex h-screen items-center justify-center bg-[var(--vc-surface-background)] text-style-body-small text-[var(--vc-text-secondary)]">{initialMessage(locale, "loading")}</div>;
  }
  return <LocaleProvider preferences={preferences}><AppShell preferences={preferences} onPreferencesChange={setPreferences} /></LocaleProvider>;
}

function ScanningWorkspace({
  disk,
  isMac,
  onCancel,
  onOpenSettings,
  onViewChange,
  scanJob,
}: {
  disk: DiskInfo | null;
  isMac: boolean;
  onCancel: () => void;
  onOpenSettings: () => void;
  onViewChange: (view: WorkspaceRoute) => void;
  scanJob: ScanJobStatus | null;
}) {
  const { t } = useLocale();
  const used = disk ? Math.max(0, disk.total - disk.free) : 0;
  const usedPercentage = disk?.total ? (used / disk.total) * 100 : 0;
  const stage = scanJob?.stage;
  const jobId = scanJob?.id ?? null;
  const completed = scanJob?.completed_rules ?? 0;
  const total = scanJob?.total_rules ?? 0;
  const completedItems = scanJob?.completed_items ?? 0;
  const totalItems = scanJob?.total_items ?? 0;

  const measuringStartRef = useRef<number | null>(null);
  useEffect(() => {
    if (stage === "measuring" && jobId) {
      measuringStartRef.current = Date.now();
    } else {
      measuringStartRef.current = null;
    }
  }, [stage, jobId]);

  let detail: string;
  let progressPct: number;
  switch (stage) {
    case "discovering":
      detail = total > 0 ? t("scanStageDiscovering", { completed, total }) : t("preparingRules");
      progressPct = Math.round((completed / Math.max(1, total)) * 25);
      break;
    case "tools":
      detail = t("scanStageTools");
      progressPct = 28;
      break;
    case "projects":
      detail = t("scanStageProjects");
      progressPct = 32;
      break;
    case "measuring":
      detail = totalItems > 0
        ? t("scanStageMeasuring", { completed: completedItems, total: totalItems })
        : t("scanStageMeasuringStart");
      progressPct = totalItems === 0 ? 40 : 35 + Math.round((completedItems / Math.max(1, totalItems)) * 60);
      break;
    case "finalizing":
      detail = t("scanStageFinalizing");
      progressPct = 97;
      break;
    default:
      detail = total > 0 ? t("scanProgressDetail", { completed, total }) : t("preparingRules");
      progressPct = Math.min(85, Math.round((completed / Math.max(1, total)) * 85));
      break;
  }
  progressPct = Math.min(100, Math.max(0, progressPct));

  let etaText: string | null = null;
  if (
    stage === "measuring" &&
    completedItems >= 2 &&
    totalItems > completedItems &&
    measuringStartRef.current !== null
  ) {
    const elapsedMs = Date.now() - measuringStartRef.current;
    if (elapsedMs >= 1500) {
      const remainingSec = Math.round(((elapsedMs / completedItems) * (totalItems - completedItems)) / 1000);
      if (remainingSec <= 2) {
        etaText = t("scanEtaAlmostDone");
      } else if (remainingSec < 90) {
        etaText = t("scanEtaSeconds", { seconds: remainingSec });
      } else {
        etaText = t("scanEtaMinutes", { minutes: Math.round(remainingSec / 60) });
      }
    }
  }

  const currentItemText = scanJob?.current_label?.trim()
    ? t("scanCurrentItem", {
        item: stage === "discovering"
          ? localizedRuleLabel(scanJob.current_label.trim(), t)
          : scanJob.current_label.trim(),
      })
    : null;
  const subDetail = [currentItemText, etaText].filter(Boolean).join(" · ");

  return (
    <main className="relative min-h-0 w-full flex-1 overflow-hidden bg-[var(--vc-surface-background)] text-[var(--vc-text-primary)]">
      <ScanningGlow />

      <div className={cn(
        "relative z-10 flex h-full min-h-0 flex-col items-start gap-[var(--vc-gap-32)] px-[var(--vc-gap-32)] pb-[var(--vc-gap-32)]",
        isMac ? "pt-[44px]" : "pt-[var(--vc-gap-24)]",
      )}>
        <Controls
          actionLabel={t("settings")}
          onActionClick={onOpenSettings}
          onValueChange={(value) => onViewChange(value as WorkspaceRoute)}
          tabs={[
            { id: "clean", label: t("clean"), icon: "clean" },
            { id: "map", label: t("diskMap"), icon: "layers" },
            { id: "automations", label: t("automations"), icon: "automation" },
          ]}
          value="clean"
        />
        <DiskStats
          capacityLabel={disk?.total ? diskLabel(disk.total) : "—"}
          state="empty"
          usedLabel={disk?.total ? diskLabel(used) : "—"}
          usedPercentage={usedPercentage}
        />

        <section className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-[var(--vc-gap-24)] overflow-hidden text-center" role="status" aria-live="polite">
          <div className="vc-corner-smooth grid size-16 place-items-center overflow-hidden rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)]">
            <OrbitingCircles size={44} tone="aqua" />
          </div>
          <div className="flex max-w-md flex-col items-center gap-[var(--vc-gap-8)] px-2">
            <h1 className="text-style-heading font-medium tracking-[-0.02em]">{t("scanningLocations")}</h1>
            <p className="text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">{detail}</p>
            <Progress className="mt-[var(--vc-gap-8)] w-64" value={progressPct} />
            {subDetail ? (
              <p className="max-w-md text-center text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)] break-words">
                {subDetail}
              </p>
            ) : null}
          </div>
          <Button disabled={!scanJob} icon="x" onClick={onCancel} variant="destructive">
            {t("cancelScanShort")}
          </Button>
        </section>
      </div>
    </main>
  );
}

type CleanupResultsWorkspaceProps = {
  breakdown: CleanupBreakdownSnapshot | null;
  cats: Category[];
  cleanContext: CleanContext | null;
  cleanPathOwners: ReadonlyMap<string, string>;
  cleaning: boolean;
  cleanResult: CleanResult | null;
  cleanSnapshotId: string | null;
  cleanRefreshFailed: boolean;
  disk: DiskInfo | null;
  error: string;
  expanded: Set<string>;
  fdaDenied: boolean;
  initializing: boolean;
  isMac: boolean;
  isProjectScan: boolean;
  onBackToFullScan: () => void;
  onCancelScan: () => void;
  onDismissCleanResult: () => void;
  onOpenSettings: () => void;
  onRequestClean: (ids: string[]) => void;
  onRetryCleanRefresh: () => void;
  onRevealCandidate: (snapshotId: string, candidateId: string) => void;
  onScan: () => void;
  onScanProjects: () => void;
  onToggleCategory: (entryIds: string[]) => void;
  onToggleEntry: (id: string) => void;
  onToggleExpand: (id: string) => void;
  onViewChange: (view: WorkspaceRoute) => void;
  preflighting: boolean;
  scanCta: ReturnType<typeof scanCtaFor>;
  scannedOnce: boolean;
  scanJob: ScanJobStatus | null;
  scanning: boolean;
  selectable: readonly Category["entries"][number][];
  selected: Set<string>;
  selectedHasUnknown: boolean;
  selectedTotal: number;
  skippedRoots: readonly string[];
  snapshotId: string | null;
  visibleCats: readonly Category[];
};

function CleanupResultsWorkspace({
  breakdown,
  cats,
  cleanContext,
  cleanPathOwners,
  cleaning,
  cleanResult,
  cleanSnapshotId,
  cleanRefreshFailed,
  disk,
  error,
  expanded,
  fdaDenied,
  initializing,
  isMac,
  isProjectScan,
  onBackToFullScan,
  onCancelScan,
  onDismissCleanResult,
  onOpenSettings,
  onRequestClean,
  onRetryCleanRefresh,
  onRevealCandidate,
  onScan,
  onScanProjects,
  onToggleCategory,
  onToggleEntry,
  onToggleExpand,
  onViewChange,
  preflighting,
  scanCta,
  scannedOnce,
  scanJob,
  scanning,
  selectable,
  selected,
  selectedHasUnknown,
  selectedTotal,
  skippedRoots,
  snapshotId,
  visibleCats,
}: CleanupResultsWorkspaceProps) {
  const { collator, locale, t } = useLocale();
  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!breakdown) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 30_000);
    return () => window.clearInterval(timer);
  }, [breakdown]);
  const capacity = breakdown?.volumeCapacityBytes ?? disk?.total ?? 0;
  const available = breakdown?.volumeAvailableBytes ?? disk?.free ?? 0;
  const used = Math.max(0, capacity - available);
  const breakdownById = new Map(
    (breakdown?.categories ?? []).map((category) => [category.categoryId, category.measuredBytes]),
  );
  const legendDefinitions: Array<{
    categoryId: CleanupCategoryId;
    label: string;
    tone: "green" | "blue" | "orange" | "white" | "aqua" | "purple" | "darkAqua";
  }> = [
    { categoryId: "agentCaches", label: t("agentCaches"), tone: "aqua" },
    { categoryId: "editorCaches", label: t("editorCaches"), tone: "purple" },
    { categoryId: "applicationCaches", label: t("applicationCaches"), tone: "orange" },
    { categoryId: "packageCaches", label: t("packageCaches"), tone: "blue" },
    { categoryId: "developerCaches", label: t("developerCaches"), tone: "green" },
    { categoryId: "modelCaches", label: t("modelCaches"), tone: "darkAqua" },
    { categoryId: "projectArtifacts", label: t("projectArtifacts"), tone: "purple" },
  ];
  const segments = legendDefinitions.flatMap((definition) => {
    const bytes = breakdownById.get(definition.categoryId) ?? 0;
    if (!bytes || !capacity) return [];
    return [{
      id: definition.categoryId,
      label: `${definition.label}: ${human(bytes)}`,
      percentage: (bytes / capacity) * 100,
      tone: definition.tone,
    }];
  });
  const representedBytes = segments.reduce(
    (sum, segment) => sum + (segment.percentage / 100) * capacity,
    0,
  );
  const neutralUsedPercentage = capacity
    ? (Math.max(0, used - representedBytes) / capacity) * 100
    : 0;
  const elapsedSeconds = breakdown
    ? Math.max(0, Math.floor(now / 1000 - breakdown.completedAt))
    : 0;
  const relativeTime = new Intl.RelativeTimeFormat(locale, { numeric: "auto" });
  const scanAge = elapsedSeconds < 60
    ? relativeTime.format(0, "second")
    : elapsedSeconds < 3600
      ? relativeTime.format(-Math.floor(elapsedSeconds / 60), "minute")
      : relativeTime.format(-Math.floor(elapsedSeconds / 3600), "hour");
  const categoryGroups = ["GREEN", "YELLOW", "RED"] as const;
  const showIsland = visibleCats.length > 0 && (selectable.length > 0 || scanCta.location === "header");
  const logicalTooltip = breakdown?.measurementKind === "logicalFallback" ? (
    <Tooltip>
      <TooltipTrigger asChild>
        <button
          aria-label={t("logicalEstimateTooltip")}
          className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-full text-[var(--vc-text-secondary)] outline-none hover:text-[var(--vc-text-primary)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
          type="button"
        >
          <Icon className="size-3.5" name="info" />
        </button>
      </TooltipTrigger>
      <TooltipContent>{t("logicalEstimateTooltip")}</TooltipContent>
    </Tooltip>
  ) : null;
  const diskLastScanLabel = breakdown ? (
    <span className="inline-flex items-center gap-[var(--vc-gap-4)]">
      <span>{t("lastScan", { age: scanAge })}</span>
      {logicalTooltip}
    </span>
  ) : undefined;

  return (
    <main className="relative min-h-0 w-full flex-1 overflow-hidden bg-[var(--vc-surface-background)] text-[var(--vc-text-primary)]">
      <div className="h-full min-h-0 overflow-y-auto">
        <div className={cn(
          "flex min-h-full flex-col gap-[var(--vc-gap-32)] px-[var(--vc-gap-32)]",
          isMac ? "pt-[44px]" : "pt-[var(--vc-gap-24)]",
          showIsland ? "pb-[calc(var(--vc-gap-64)+var(--vc-gap-32))]" : "pb-[var(--vc-gap-32)]",
        )}>
          <Controls
            actionLabel={t("settings")}
            onActionClick={onOpenSettings}
            onValueChange={(value) => onViewChange(value as WorkspaceRoute)}
            tabs={[
              { id: "clean", label: t("clean"), icon: "clean" },
              { id: "map", label: t("diskMap"), icon: "layers" },
              { id: "automations", label: t("automations"), icon: "automation" },
            ]}
            value="clean"
          />
          <DiskStats
            capacityLabel={capacity > 0 ? diskLabel(capacity) : "—"}
            lastScanLabel={diskLastScanLabel}
            segments={segments}
            state={visibleCats.length ? "results" : "empty"}
            usedLabel={capacity > 0 ? diskLabel(used) : "—"}
            usedPercentage={neutralUsedPercentage}
          />

          {isProjectScan ? (
            <section className="vc-corner-smooth flex flex-wrap items-center justify-between gap-[var(--vc-gap-16)] rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-24)]">
              <p className="min-w-0 flex-1 text-style-caption text-[var(--vc-text-secondary)]">
                {t("projectScanActive")}
              </p>
              <div className="flex flex-wrap items-center gap-[var(--vc-gap-8)]">
                <Button disabled={cleaning || scanning || preflighting} icon="arrowLeft" onClick={onBackToFullScan} variant="gray">
                  {t("backToFullScan")}
                </Button>
                <Button disabled={cleaning || scanning || preflighting} icon="folder" onClick={onScanProjects} variant="gray">
                  {t("selectProjectRoots")}
                </Button>
              </div>
            </section>
          ) : null}

          {initializing ? <LoadingState message={t("preparing")} /> : null}
          {scanCta.location === "center" ? <EmptyState action={scanCta.label} onScan={onScan} /> : null}
          {error ? <Notice tone="danger"><span className="select-text break-words">{error}</span></Notice> : null}

          {(fdaDenied && isMac && !isProjectScan) || breakdown?.isPartial || skippedRoots.length > 0 ? (
            <Notice tone="warning">
              <span className="font-medium">
                {fdaDenied && isMac && !isProjectScan ? t("fdaDeniedNotice") : t("scanPartialNotice")}
              </span>
              {isMac && !isProjectScan ? (
                <span className="text-style-caption text-[var(--vc-text-secondary)]">{t("scanPartialFdaHint")}</span>
              ) : null}
              {skippedRoots.length > 0 ? (
                <ul className="mt-[var(--vc-gap-4)] flex flex-col gap-[var(--vc-gap-2)] text-style-caption text-[var(--vc-text-secondary)]">
                  {skippedRoots.map((item) => (
                    <li className="select-text break-words" key={item}>{item}</li>
                  ))}
                </ul>
              ) : null}
            </Notice>
          ) : null}

          {cleanResult ? (
            <CleanupResultSummary
              cleanContext={cleanContext}
              cleanRefreshFailed={cleanRefreshFailed}
              cleanSnapshotId={cleanSnapshotId}
              isMac={isMac}
              onDismiss={onDismissCleanResult}
              onRetryRefresh={onRetryCleanRefresh}
              onRevealCandidate={onRevealCandidate}
              pathOwners={cleanPathOwners}
              result={cleanResult}
            />
          ) : null}

          {categoryGroups.map((tier) => {
            const categories = splitCategoriesByTier<Entry, Category>(visibleCats, tier).sort(
              (a, b) =>
                b.total - a.total ||
                collator.compare(localizedCategoryTitle(a, t), localizedCategoryTitle(b, t)),
            );
            return categories.length ? (
              <CleanupTierSection
                categories={categories}
                expanded={expanded}
                isMac={isMac}
                key={tier}
                onRevealCandidate={snapshotId ? (candidateId) => onRevealCandidate(snapshotId, candidateId) : undefined}
                onToggleCategory={onToggleCategory}
                onToggleEntry={onToggleEntry}
                onToggleExpand={onToggleExpand}
                selected={selected}
                tier={tier}
              />
            ) : null;
          })}

          {isMac && (scannedOnce || cats.length > 0) && !isProjectScan ? (
            <section className="vc-corner-smooth flex flex-wrap items-center justify-between gap-[var(--vc-gap-16)] rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-24)]">
              <div className="min-w-0 flex-1">
                <h2 className="text-style-body font-medium tracking-[-0.02em] text-[var(--vc-text-primary)]" style={{ lineHeight: "1.4" }}>
                  {t("projectFoldersTitle")}
                </h2>
                <p className="mt-[var(--vc-gap-4)] text-style-caption text-[var(--vc-text-secondary)]">
                  {t("projectRootsHelp")}
                </p>
              </div>
              <Button disabled={cleaning || scanning || preflighting} icon="folder" onClick={onScanProjects} variant="gray">
                {t("selectProjectRoots")}
              </Button>
            </section>
          ) : null}
        </div>
      </div>

      {showIsland ? (
        <div className="pointer-events-none absolute inset-x-0 bottom-[var(--vc-gap-24)] z-30 flex justify-center px-[var(--vc-gap-24)]">
          <Island className="pointer-events-auto">
            {selectable.length > 0 ? (
              <div className="flex h-full items-center justify-center px-[var(--vc-gap-16)] text-style-body font-medium tabular-nums tracking-[-0.02em] text-[var(--vc-text-secondary)]">
                {t("selectedSummary", { count: selected.size, bytes: formatTotalSize(selectedTotal, selectedHasUnknown, t) })}
              </div>
            ) : null}
            {scanCta.location === "header" ? (
              scanCta.label === "Cancel scan" ? (
                <Button
                  disabled={cleaning || preflighting || !scanJob}
                  icon="x"
                  onClick={onCancelScan}
                  variant="gray"
                >
                  {t("cancelScan")}
                </Button>
              ) : (
                <Button disabled={cleaning || preflighting} icon="refresh" onClick={onScan} variant="gray">
                  {t("rescanShort")}
                </Button>
              )
            ) : null}
            {selectable.length > 0 ? (
              <Button
                disabled={cleaning || scanning || preflighting || selected.size === 0}
                icon="delete"
                onClick={() => onRequestClean([...selected])}
                variant="destructive"
              >
                {preflighting ? t("checking") : t("cleanAction")}
              </Button>
            ) : null}
          </Island>
        </div>
      ) : null}
    </main>
  );
}

function CleanupResultSummary({
  result,
  cleanContext,
  pathOwners,
  cleanRefreshFailed,
  cleanSnapshotId,
  isMac,
  onDismiss,
  onRetryRefresh,
  onRevealCandidate,
}: {
  result: CleanResult;
  cleanContext: CleanContext | null;
  pathOwners: ReadonlyMap<string, string>;
  cleanRefreshFailed: boolean;
  cleanSnapshotId: string | null;
  isMac: boolean;
  onDismiss: () => void;
  onRetryRefresh: () => void;
  onRevealCandidate: (snapshotId: string, candidateId: string) => void;
}) {
  const { t } = useLocale();
  const [restoreOpen, setRestoreOpen] = useState(false);
  const summary = summarizeCleanResult(result);
  const notes = useMemo(
    () => result.outcomes.filter((outcome) => outcome.status === "partial" || outcome.status === "recreated"),
    [result.outcomes],
  );
  const alreadyRemovedOutcomes = useMemo(
    () => result.outcomes.filter((outcome) => outcome.status === "skipped" && isAlreadyRemovedCode(outcome.reason_code)),
    [result.outcomes],
  );
  const issues = useMemo(
    () => result.outcomes.filter(
      (outcome) =>
        !isSuccessfulOutcome(outcome.status) &&
        outcome.status !== "partial" &&
        outcome.status !== "recreated" &&
        !(outcome.status === "skipped" && isAlreadyRemovedCode(outcome.reason_code)),
    ),
    [result.outcomes],
  );
  const labelForOutcome = useCallback(
    (outcome: CandidateOutcome) =>
      formatEntryLabel(outcome.path, t, { owner: outcome.owner ?? pathOwners.get(outcome.path) }),
    [pathOwners, t],
  );
  const noteLabels = useMemo(
    () => disambiguateLabels(notes.map((outcome) => ({ id: outcome.id, path: outcome.path, label: labelForOutcome(outcome) }))),
    [notes, labelForOutcome],
  );
  const issueLabels = useMemo(
    () => disambiguateLabels(issues.map((outcome) => ({ id: outcome.id, path: outcome.path, label: labelForOutcome(outcome) }))),
    [issues, labelForOutcome],
  );
  const alreadyRemovedLabels = useMemo(
    () => disambiguateLabels(alreadyRemovedOutcomes.map((outcome) => ({ id: outcome.id, path: outcome.path, label: labelForOutcome(outcome) }))),
    [alreadyRemovedOutcomes, labelForOutcome],
  );
  const restoreGroups = useMemo(
    () => groupRestoreInstructions(result.reinstall, pathOwners),
    [result.reinstall, pathOwners],
  );
  const title = summary.title === "finishedWithIssues"
    ? t("cleanupFinishedWithIssues")
    : summary.title === "finished" ? t("cleanupFinished") : t("nothingRemoved");
  const summaryParts = [
    t("cleanupOutcomeSummary", { deleted: summary.deleted, skipped: summary.blockedSkipped, errors: summary.failed }),
  ];
  if (summary.completed > 0) summaryParts.push(t("summaryCompleted", { count: summary.completed }));
  if (summary.partial > 0) summaryParts.push(t("summaryPartial", { count: summary.partial }));
  if (summary.recreated > 0) summaryParts.push(t("summaryRecreated", { count: summary.recreated }));
  if (summary.alreadyRemoved > 0) summaryParts.push(t("resultAlreadyRemovedCount", { count: summary.alreadyRemoved }));

  const showBreakdown = (cleanContext?.blockedCount ?? 0) > 0 || summary.blockedSkipped > 0;
  const selectedCount = cleanContext?.requestedCount ?? (summary.succeeded + summary.partial + summary.recreated + summary.skipped + summary.failed);
  const selectedBytes = cleanContext?.requestedTotal ?? 0;
  const bCount = Math.max(summary.blockedSkipped, cleanContext?.blockedCount ?? 0);
  const bBytes = summary.blockedBytes > 0 ? summary.blockedBytes : (cleanContext?.blockedTotal ?? 0);
  const hasUnknownBlockedOutcome = result.outcomes.some(
    (outcome) =>
      outcome.status === "skipped" &&
      !isAlreadyRemovedCode(outcome.reason_code) &&
      (outcome.measurement === "unknown" || outcome.remaining === undefined),
  );
  const selectedHasUnknown =
    Boolean(cleanContext?.requestedHasUnknown) ||
    (summary.blockedSkipped > (cleanContext?.blockedCount ?? 0) && hasUnknownBlockedOutcome);
  const blockedHasUnknown =
    Boolean(cleanContext?.blockedHasUnknown) ||
    (summary.blockedSkipped > 0 && hasUnknownBlockedOutcome);
  const breakdownText = showBreakdown
    ? selectedBytes > 0 || selectedHasUnknown
      ? t("resultSelectedBreakdown", {
          selectedCount,
          selectedBytes: formatTotalSize(selectedBytes, selectedHasUnknown, t),
          blockedCount: bCount,
          blockedBytes: formatTotalSize(bBytes, blockedHasUnknown, t),
        })
      : t("resultSelectedBreakdownNoBytes", {
          selectedCount,
          blockedCount: bCount,
        })
    : null;

  const removedValue = summary.removedUnknown && summary.removedBytes === 0
    ? null
    : summary.removedUnknown
      ? t("atLeastBytes", { bytes: human(summary.removedBytes) })
      : human(summary.removedBytes);
  const freeSpaceValue = summary.freeSpaceDelta === null
    ? null
    : summary.freeSpaceDelta < 0
      ? t("resultFreeSpaceDecreased", { bytes: human(Math.abs(summary.freeSpaceDelta)) })
      : human(summary.freeSpaceDelta);

  return (
    <section
      aria-live="polite"
      aria-label={title}
      className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-16)] rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-24)]"
    >
      <div className="flex items-start justify-between gap-[var(--vc-gap-16)]">
        <div className="flex min-w-0 items-start gap-[var(--vc-gap-16)]">
          <span className={cn(
            "vc-corner-smooth grid size-12 shrink-0 place-items-center rounded-[var(--vc-radius-16)]",
            summary.title === "finished"
              ? "bg-[var(--vc-success-foreground)] text-[var(--vc-success)]"
              : summary.title === "finishedWithIssues"
                ? "bg-[var(--vc-warning-foreground)] text-[var(--vc-warning)]"
                : "bg-[var(--vc-surface-active)] text-[var(--vc-text-secondary)]",
          )}>
            <Icon className="size-6" name={summary.title === "finished" ? "check24" : "info"} />
          </span>
          <div className="min-w-0">
            <h2 className="text-style-heading font-medium tracking-[-0.02em]" style={{ lineHeight: "1.2" }}>{title}</h2>
            <p className="mt-[var(--vc-gap-4)] text-style-caption text-[var(--vc-text-secondary)]">
              {summaryParts.join(" · ")}
            </p>
            {breakdownText ? (
              <p className="mt-[var(--vc-gap-2)] text-style-caption tabular-nums text-[var(--vc-text-secondary)]">
                {breakdownText}
              </p>
            ) : null}
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-[var(--vc-gap-8)]">
          {cleanRefreshFailed ? <Button icon="refresh" onClick={onRetryRefresh} variant="gray">{t("retryRefresh")}</Button> : null}
          <ButtonIcon icon="x" label={t("dismissSummary")} onClick={onDismiss} size="small" />
        </div>
      </div>
      <dl className="grid grid-cols-1 gap-[var(--vc-gap-8)] sm:grid-cols-2">
        <ResultMetric
          label={t("resultRemovedData")}
          testId="result-removed"
          value={removedValue}
          fallback={t("resultNotMeasured")}
          suffix={summary.removedIsEstimate ? t("resultScanEstimate") : undefined}
        />
        <ResultMetric
          label={t("resultFreeSpaceGain")}
          testId="result-free-space"
          value={freeSpaceValue}
          fallback={t("resultNotMeasured")}
        />
      </dl>
      {summary.spaceHeld ? (
        <p className="text-style-caption text-[var(--vc-text-secondary)]">
          {isMac ? t("resultSpaceHeld") : t("resultSpaceHeldGeneric")}
        </p>
      ) : null}
      {notes.length > 0 ? (
        <ul className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-16)]">
          {notes.map((outcome) => (
            <OutcomeRow
              isMac={isMac}
              key={outcome.id}
              label={noteLabels.get(outcome.id) ?? labelForOutcome(outcome)}
              onReveal={cleanSnapshotId ? () => onRevealCandidate(cleanSnapshotId, outcome.id) : undefined}
              outcome={outcome}
            />
          ))}
        </ul>
      ) : null}
      {issues.length > 0 ? (
        <ul className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-16)]">
          {issues.map((outcome) => (
            <OutcomeRow
              isMac={isMac}
              key={outcome.id}
              label={issueLabels.get(outcome.id) ?? labelForOutcome(outcome)}
              onReveal={cleanSnapshotId ? () => onRevealCandidate(cleanSnapshotId, outcome.id) : undefined}
              outcome={outcome}
            />
          ))}
        </ul>
      ) : null}
      {alreadyRemovedOutcomes.length > 0 ? (
        <section
          aria-labelledby="result-already-removed-title"
          className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-16)]"
        >
          <h3 id="result-already-removed-title" className="text-style-caption font-medium text-[var(--vc-text-secondary)]">
            {t("resultAlreadyRemovedSection", { count: alreadyRemovedOutcomes.length })}
          </h3>
          <ul className="flex flex-col gap-[var(--vc-gap-8)]">
            {alreadyRemovedOutcomes.map((outcome) => (
              <li className="flex min-w-0 items-center justify-between gap-[var(--vc-gap-8)]" data-outcome-status={outcome.status} key={outcome.id}>
                <PathLabel
                  className="text-style-body-small text-[var(--vc-text-secondary)]"
                  label={alreadyRemovedLabels.get(outcome.id) ?? labelForOutcome(outcome)}
                  path={outcome.path}
                  wrapperClassName="flex-1"
                />
                <span className="shrink-0 text-style-caption text-[var(--vc-text-secondary)]">{t("outcomeAlreadyRemoved")}</span>
              </li>
            ))}
          </ul>
        </section>
      ) : null}
      {restoreGroups.totalCount > 0 ? (
        <section className="vc-corner-smooth flex flex-col rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)]">
          <button
            aria-expanded={restoreOpen}
            className="flex w-full cursor-pointer items-center justify-between gap-[var(--vc-gap-16)] rounded-[var(--vc-radius-16)] p-[var(--vc-gap-16)] text-left text-style-body-small font-medium tracking-[-0.02em] text-[var(--vc-text-primary)] outline-none transition-colors hover:bg-[var(--vc-surface-active)]/40 focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
            onClick={() => setRestoreOpen((openState) => !openState)}
            type="button"
          >
            <span>{t("restoreAccordionTitle", { count: restoreGroups.totalCount })}</span>
            <Icon className="size-4 text-[var(--vc-text-secondary)]" name={restoreOpen ? "arrowUp" : "arrowDown"} />
          </button>
          {restoreOpen ? (
            <div className="flex flex-col gap-[var(--vc-gap-16)] px-[var(--vc-gap-16)] pb-[var(--vc-gap-16)]">
              {restoreGroups.project.length > 0 ? (
                <div className="flex flex-col gap-[var(--vc-gap-8)]">
                  <h3 className="text-style-caption font-medium text-[var(--vc-text-secondary)]">{t("restoreProjectsHeading")}</h3>
                  <ul className="flex flex-col gap-[var(--vc-gap-4)] text-style-caption text-[var(--vc-text-secondary)]">
                    {restoreGroups.project.map((group) => {
                      const projectPath = group.paths[0] ?? "";
                      const commandText = group.key ? t(group.key) : group.rawText;
                      return (
                        <li className="flex min-w-0 flex-wrap items-baseline gap-x-1.5 select-text break-words" key={group.id}>
                          <PathLabel
                            className="font-medium text-[var(--vc-text-primary)]"
                            label={projectFolderName(projectPath)}
                            path={projectPath}
                          />
                          <span>— {commandText}</span>
                        </li>
                      );
                    })}
                  </ul>
                </div>
              ) : null}
              {restoreGroups.other.length > 0 ? (
                <div className="flex flex-col gap-[var(--vc-gap-8)]">
                  <h3 className="text-style-caption font-medium text-[var(--vc-text-secondary)]">{t("restoreAppsHeading")}</h3>
                  <ul className="flex flex-col gap-[var(--vc-gap-4)] text-style-caption text-[var(--vc-text-secondary)]">
                    {restoreGroups.other.map((group) => {
                      const line = group.key
                        ? group.owners.length > 0
                          ? t(group.key, { owners: group.owners.join(", ") })
                          : t(group.key)
                        : group.rawText;
                      return (
                        <li className="select-text break-words" key={group.id}>{line}</li>
                      );
                    })}
                  </ul>
                </div>
              ) : null}
            </div>
          ) : null}
        </section>
      ) : null}
      {result.record_error ? <Notice tone="warning">{t("historyWriteError")} <ReasonCaption>{result.record_error}</ReasonCaption></Notice> : null}
      {cleanRefreshFailed ? <p className="text-style-caption text-[var(--vc-text-secondary)]">{t("cleanupRefreshFailed")}</p> : null}
    </section>
  );
}

function ResultMetric({ label, value, fallback, suffix, testId }: { label: string; value: string | null; fallback: string; suffix?: string; testId: string }) {
  return (
    <div className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-16)]" data-testid={testId}>
      <dt className="text-style-caption text-[var(--vc-text-secondary)]">{label}</dt>
      <dd className="flex flex-wrap items-baseline gap-[var(--vc-gap-8)]">
        {value === null
          ? <span className="text-style-body-small text-[var(--vc-text-secondary)]">{fallback}</span>
          : <span className="text-style-numeric-small tracking-[-0.02em] text-[var(--vc-text-primary)]">{value}</span>}
        {suffix ? <span className="text-style-caption text-[var(--vc-text-secondary)]">{suffix}</span> : null}
      </dd>
    </div>
  );
}

/** One cleanup outcome: localized primary line, raw backend detail as a muted caption. */
function OutcomeRow({
  outcome,
  label: displayLabel,
  isMac,
  onReveal,
}: {
  outcome: CandidateOutcome;
  label: string;
  isMac: boolean;
  onReveal?: () => void;
}) {
  const { t } = useLocale();
  const key = outcomeLabelKey(outcome.status, outcome.reason_code, outcome.owner);
  const label = t(key, {
    owner: outcome.owner ?? "",
    freed: human(outcome.freed),
    remaining: human(outcome.remaining ?? 0),
  });
  const estimate = outcome.measurement === "scanEstimate" && (
    isSuccessfulOutcome(outcome.status) || outcome.status === "partial" || outcome.status === "recreated"
  );
  const showDetail = Boolean(outcome.detail?.trim()) && !(isAlreadyRemovedCode(outcome.reason_code) && isRawOsDetail(outcome.detail));
  return (
    <li className="flex min-w-0 flex-col gap-[var(--vc-gap-2)]" data-outcome-status={outcome.status}>
      <div className="flex min-w-0 items-center justify-between gap-[var(--vc-gap-8)]">
        <PathLabel
          className="text-style-body-small font-medium text-[var(--vc-text-primary)]"
          label={displayLabel}
          path={outcome.path}
          wrapperClassName="flex-1"
        />
        <PathActions isMac={isMac} onReveal={onReveal} path={outcome.path} />
      </div>
      <span className="text-style-caption text-[var(--vc-text-primary)]">
        {label}{estimate ? ` ${t("resultScanEstimate")}` : ""}
      </span>
      {showDetail ? <ReasonCaption>{outcome.detail}</ReasonCaption> : null}
    </li>
  );
}

/** Blocked preflight entry with localized reason, actionable hints, process chips, and collapsible raw detail. */
function AdmissionRow({
  admission,
  label,
  isMac,
  onReveal,
}: {
  admission: Admission;
  label: string;
  isMac: boolean;
  onReveal?: () => void;
}) {
  const { t } = useLocale();
  const [showAllProcesses, setShowAllProcesses] = useState(false);
  const [showDetails, setShowDetails] = useState(false);
  const code = admissionReasonCode(admission);
  const owner = admission.owner?.trim() ?? "";
  const key = admissionReasonKey(code, admission.state, owner);
  const hintKey = blockerHintKey(admission.owner, code, admission.detail);
  const processes = useMemo(() => parseBlockerProcesses(admission.detail, code), [admission.detail, code]);
  const preview = formatProcessPreview(processes, 3);
  const visibleProcesses = showAllProcesses ? processes : preview.visible;
  const canShowDetails = Boolean(admission.detail?.trim()) && !(isAlreadyRemovedCode(code) && isRawOsDetail(admission.detail));
  const showActivityMonitor = isMac && (hintKey !== null || admission.state === "busy");

  return (
    <li className="flex min-w-0 flex-col gap-[var(--vc-gap-4)]" data-reason-code={code}>
      <div className="flex min-w-0 items-center justify-between gap-[var(--vc-gap-8)]">
        <PathLabel
          className="text-style-body-small font-medium text-[var(--vc-text-primary)]"
          label={label}
          path={admission.path}
          wrapperClassName="flex-1"
        />
        <div className="flex shrink-0 items-center gap-[var(--vc-gap-8)]">
          {admission.size != null ? (
            <span className="w-[104px] shrink-0 text-right text-style-caption tabular-nums whitespace-nowrap text-[var(--vc-text-secondary)]">
              {formatTotalSize(admission.size, admission.sizeKnown === false, t)}
            </span>
          ) : null}
          <PathActions isMac={isMac} onReveal={onReveal} path={admission.path} />
        </div>
      </div>
      <span className="text-style-caption text-[var(--vc-text-primary)]">{t(key, { owner })}</span>
      {hintKey !== null ? (
        <span className="text-style-caption text-[var(--vc-text-secondary)]">{t(hintKey)}</span>
      ) : null}
      {processes.length > 0 ? (
        <div className="flex flex-wrap items-center gap-[var(--vc-gap-4)]">
          {visibleProcesses.map((proc) => (
            <span
              className="vc-corner-smooth max-w-full truncate rounded-[var(--vc-radius-4)] bg-[var(--vc-surface-background)]/75 px-2 py-0.5 text-style-caption text-[var(--vc-text-primary)] select-text"
              key={proc}
              title={proc}
            >
              {proc}
            </span>
          ))}
          {preview.hiddenCount > 0 ? (
            <button
              className="vc-corner-smooth cursor-pointer rounded-[var(--vc-radius-4)] px-1.5 py-0.5 text-style-caption text-[var(--vc-text-secondary)] outline-none hover:text-[var(--vc-text-primary)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
              onClick={() => setShowAllProcesses((value) => !value)}
              type="button"
            >
              {showAllProcesses ? t("blockerProcessesHide") : t("blockerProcessesMore", { count: preview.hiddenCount })}
            </button>
          ) : null}
        </div>
      ) : null}
      {showActivityMonitor || canShowDetails ? (
        <div className="flex flex-wrap items-center gap-[var(--vc-gap-8)]">
          {showActivityMonitor ? (
            <button
              className="vc-corner-smooth inline-flex cursor-pointer items-center gap-1 rounded-[var(--vc-radius-8)] bg-[var(--vc-surface-active)] px-2.5 py-1 text-style-caption font-medium text-[var(--vc-text-primary)] outline-none transition-colors hover:bg-[var(--vc-surface-active-hover)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
              onClick={() => void api.openActivityMonitor().catch(() => toast(t("openActivityMonitorFailed"), "danger"))}
              type="button"
            >
              {t("openActivityMonitor")}
            </button>
          ) : null}
          {canShowDetails ? (
            <button
              aria-expanded={showDetails}
              className="vc-corner-smooth cursor-pointer rounded-[var(--vc-radius-4)] text-style-caption text-[var(--vc-text-secondary)] underline-offset-2 outline-none hover:text-[var(--vc-text-primary)] hover:underline focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
              onClick={() => setShowDetails((value) => !value)}
              type="button"
            >
              {showDetails ? t("blockerDetailsHide") : t("blockerDetailsShow")}
            </button>
          ) : null}
        </div>
      ) : null}
      {canShowDetails && showDetails ? <ReasonCaption>{admission.detail}</ReasonCaption> : null}
    </li>
  );
}

function ReasonCaption({ children }: { children: string }) {
  return <span className="select-text break-words text-style-caption text-[var(--vc-text-secondary)]">{children}</span>;
}

function CleanupTierSection({
  categories,
  expanded,
  isMac,
  onRevealCandidate,
  onToggleCategory,
  onToggleEntry,
  onToggleExpand,
  selected,
  tier,
}: {
  categories: readonly Category[];
  expanded: Set<string>;
  isMac: boolean;
  onRevealCandidate?: (candidateId: string) => void;
  onToggleCategory: (entryIds: string[]) => void;
  onToggleEntry: (id: string) => void;
  onToggleExpand: (id: string) => void;
  selected: Set<string>;
  tier: Tier;
}) {
  const { t } = useLocale();
  const isSafe = tier === "GREEN";
  const isWarning = tier === "YELLOW";
  const title = isSafe ? t("readyToClean") : isWarning ? t("questionable") : t("manualOnly");
  const description = isSafe
    ? t("tierRecommendedDetail")
    : isWarning
      ? t("tierReviewDetail")
      : t("tierManualDetail");

  return (
    <section className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-24)] rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-24)]" aria-labelledby={`tier-${tier}`}>
      <header className="flex h-12 items-center gap-[var(--vc-gap-16)]">
        <span className={cn(
          "vc-corner-smooth grid size-12 shrink-0 place-items-center rounded-[var(--vc-radius-16)]",
          isSafe
            ? "bg-[var(--vc-success-foreground)]"
            : isWarning
              ? "bg-[var(--vc-warning-foreground)]"
              : "bg-[var(--vc-danger-foreground)] text-[var(--vc-danger)]",
        )}>
          {isSafe ? (
            <span className="grid size-6 place-items-center rounded-full bg-[var(--vc-success)]">
              <span aria-hidden className="mb-px h-[9px] w-[5px] rotate-45 border-b-2 border-r-2 border-[var(--vc-success-foreground)]" />
            </span>
          ) : isWarning ? (
            <img alt="" className="size-8" src={warningHex} />
          ) : (
            <Icon className="size-6" name="info" />
          )}
        </span>
        <div className="min-w-0">
          <h1 id={`tier-${tier}`} className="text-style-heading font-normal tracking-[-0.02em]">{title}</h1>
          <p className="mt-[var(--vc-gap-4)] text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">{description}</p>
        </div>
      </header>
      <div className="flex flex-col gap-[var(--vc-gap-8)]">
        {categories.map((category) => {
          const categoryKey = tierCategoryKey(tier, category.id);
          return (
            <CleanupCategoryRow
              category={category}
              categoryKey={categoryKey}
              expanded={expanded}
              isMac={isMac}
              key={categoryKey}
              onRevealCandidate={onRevealCandidate}
              onToggleCategory={onToggleCategory}
              onToggleEntry={onToggleEntry}
              onToggleExpand={onToggleExpand}
              selected={selected}
            />
          );
        })}
      </div>
    </section>
  );
}

function CleanupCategoryRow({
  category,
  categoryKey,
  expanded,
  isMac,
  onRevealCandidate,
  onToggleCategory,
  onToggleEntry,
  onToggleExpand,
  selected,
}: {
  category: Category;
  categoryKey: string;
  expanded: Set<string>;
  isMac: boolean;
  onRevealCandidate?: (candidateId: string) => void;
  onToggleCategory: (entryIds: string[]) => void;
  onToggleEntry: (id: string) => void;
  onToggleExpand: (id: string) => void;
  selected: Set<string>;
}) {
  const { t } = useLocale();
  const categoryTitle = localizedCategoryTitle(category, t);
  const isOpen = expanded.has(categoryKey);
  const entryIds = category.entries.filter((entry) => entryTier(entry, category) !== "RED").map((entry) => entry.id);
  const checkable = category.tier !== "RED" && entryIds.length > 0;
  const hasUnknownSize = category.entries.some((entry) => entry.size_known === false);
  const allSelected = entryIds.length > 0 && entryIds.every((id) => selected.has(id));
  const someSelected = !allSelected && entryIds.some((id) => selected.has(id));
  const sortedEntries = useMemo(
    () => [...category.entries].sort((a, b) => b.size - a.size || a.path.localeCompare(b.path)),
    [category.entries],
  );
  const isGroupedByApp = category.id === "appcache" || category.id === "browsers";
  const applicationGroups = useMemo(
    () =>
      isGroupedByApp
        ? Object.entries(sortedEntries.reduce<Record<string, typeof sortedEntries>>((groups, entry) => {
          const name = resolveAppGroupName(entry.path, t("otherApplication"), entry.owner);
          (groups[name] ??= []).push(entry);
          return groups;
        }, {})).sort(([, left], [, right]) => (
          right.reduce((sum, entry) => sum + entry.size, 0) - left.reduce((sum, entry) => sum + entry.size, 0)
        ))
        : [],
    [isGroupedByApp, sortedEntries, t],
  );
  const ungroupedLabels = useMemo(
    () =>
      isGroupedByApp
        ? new Map<string, string>()
        : disambiguateLabels(
          sortedEntries.map((entry) => ({
            id: entry.id,
            path: entry.path,
            label: formatEntryLabel(entry.path, t, { owner: entry.owner }),
          })),
        ),
    [isGroupedByApp, sortedEntries, t],
  );

  return (
    <article className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-16)] overflow-hidden rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-active)] p-[var(--vc-gap-16)]">
      <div className="grid w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-[var(--vc-gap-16)]">
        <div className="flex min-w-0 items-center gap-[var(--vc-gap-16)]">
          {checkable ? (
            <Checkbox
              aria-label={t("select", { path: categoryTitle })}
              checked={allSelected ? true : someSelected ? "indeterminate" : false}
              onCheckedChange={() => onToggleCategory(entryIds)}
            />
          ) : (
            <Icon className="size-4 shrink-0 text-[var(--vc-text-disabled)]" name="folder" />
          )}
          <div className="flex min-w-0 items-center gap-[var(--vc-gap-8)]">
            <button
              aria-expanded={isOpen}
              className="min-w-0 cursor-pointer text-left text-style-body font-medium tracking-[-0.02em] outline-none focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
              onClick={() => onToggleExpand(categoryKey)}
              type="button"
            >
              <span className="block truncate" style={{ lineHeight: "1.3" }}>{categoryTitle}</span>
            </button>
            {category.note ? (
              <Tooltip>
                <TooltipTrigger asChild>
                  <span className="inline-flex -translate-y-[0.5px] cursor-pointer" tabIndex={0}>
                    <Icon className="size-4 text-[var(--vc-text-secondary)]" name="info" />
                  </span>
                </TooltipTrigger>
                <TooltipContent>{category.note}</TooltipContent>
              </Tooltip>
            ) : null}
          </div>
        </div>
        <div className="flex shrink-0 items-center gap-[var(--vc-gap-16)]">
          <span className={cn(
            "min-w-[104px] shrink-0 text-right tabular-nums whitespace-nowrap tracking-[-0.02em]",
            hasUnknownSize ? "text-style-body" : "text-style-numeric-large",
          )}>
            {formatTotalSize(category.total, hasUnknownSize, t)}
          </span>
          <button
            aria-expanded={isOpen}
            aria-label={isOpen ? t("collapse") : t("expand")}
            className="flex w-6 shrink-0 cursor-pointer items-center justify-end outline-none focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
            onClick={() => onToggleExpand(categoryKey)}
            type="button"
          >
            <Icon className="size-4 text-[var(--vc-text-primary)]" name={isOpen ? "arrowUp" : "arrowDown"} />
          </button>
        </div>
      </div>

      {isOpen ? (
        <div className="flex w-full flex-col gap-[var(--vc-gap-8)]">
          {applicationGroups.length ? (
            <div className="flex flex-col gap-[var(--vc-gap-8)]">
              {applicationGroups.map(([name, entries]) => (
                <CleanupApplicationGroup
                  category={category}
                  entries={entries}
                  expanded={expanded}
                  groupId={`${categoryKey}:${name}`}
                  isMac={isMac}
                  key={name}
                  name={name}
                  onRevealCandidate={onRevealCandidate}
                  onToggleEntry={onToggleEntry}
                  onToggleExpand={onToggleExpand}
                  selected={selected}
                />
              ))}
            </div>
          ) : (
            <ul className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-16)]">
              {sortedEntries.map((entry) => (
                <CleanupEntryRow
                  checkable={checkable && entryTier(entry, category) !== "RED"}
                  entry={entry}
                  isMac={isMac}
                  key={entry.id}
                  label={ungroupedLabels.get(entry.id) ?? formatEntryLabel(entry.path, t, { owner: entry.owner })}
                  onReveal={onRevealCandidate ? () => onRevealCandidate(entry.id) : undefined}
                  onToggleEntry={onToggleEntry}
                  selected={selected.has(entry.id)}
                  stricterTier={entryTier(entry, category) !== category.tier ? entryTier(entry, category) : undefined}
                />
              ))}
            </ul>
          )}
        </div>
      ) : null}
    </article>
  );
}

function CleanupApplicationGroup({
  category,
  entries,
  expanded,
  groupId,
  isMac,
  name,
  onRevealCandidate,
  onToggleEntry,
  onToggleExpand,
  selected,
}: {
  category: Category;
  entries: readonly Category["entries"][number][];
  expanded: Set<string>;
  groupId: string;
  isMac: boolean;
  name: string;
  onRevealCandidate?: (candidateId: string) => void;
  onToggleEntry: (id: string) => void;
  onToggleExpand: (id: string) => void;
  selected: Set<string>;
}) {
  const { t } = useLocale();
  const isOpen = expanded.has(groupId);
  const checkableEntries = entries.filter((entry) => entryTier(entry, category) !== "RED");
  const checkable = category.tier !== "RED" && checkableEntries.length > 0;
  const allSelected = checkableEntries.length > 0 && checkableEntries.every((entry) => selected.has(entry.id));
  const someSelected = !allSelected && checkableEntries.some((entry) => selected.has(entry.id));
  const total = entries.reduce((sum, entry) => sum + entry.size, 0);
  const hasUnknownSize = entries.some((entry) => entry.size_known === false);
  const entryLabels = useMemo(
    () =>
      disambiguateLabels(
        entries.map((entry) => ({
          id: entry.id,
          path: entry.path,
          label: formatEntryLabel(entry.path, t, { owner: entry.owner, omitOwner: true }),
        })),
      ),
    [entries, t],
  );

  return (
    <section className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-16)]">
      <div className="grid w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-[var(--vc-gap-16)]">
        <div className="flex min-w-0 items-center gap-[var(--vc-gap-8)]">
          {checkable ? (
            <Checkbox
              aria-label={t("select", { path: name })}
              checked={allSelected ? true : someSelected ? "indeterminate" : false}
              onCheckedChange={() => checkableEntries.forEach((entry) => {
                if (allSelected === selected.has(entry.id)) onToggleEntry(entry.id);
              })}
            />
          ) : null}
          <button
            aria-expanded={isOpen}
            className="min-w-0 flex-1 cursor-pointer text-left text-style-body font-medium tracking-[-0.02em] outline-none focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
            onClick={() => onToggleExpand(groupId)}
            type="button"
          >
            <span className="block truncate" style={{ lineHeight: "1.3" }}>{name}</span>
          </button>
        </div>
        <div className="flex shrink-0 items-center gap-[var(--vc-gap-16)]">
          <span className="min-w-[104px] shrink-0 text-right text-style-body tabular-nums whitespace-nowrap tracking-[-0.02em]">
            {formatTotalSize(total, hasUnknownSize, t)}
          </span>
          <button
            aria-expanded={isOpen}
            aria-label={isOpen ? t("collapse") : t("expand")}
            className="flex w-6 shrink-0 cursor-pointer items-center justify-end outline-none focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
            onClick={() => onToggleExpand(groupId)}
            type="button"
          >
            <Icon className="size-4 text-[var(--vc-text-primary)]" name={isOpen ? "arrowUp" : "arrowDown"} />
          </button>
        </div>
      </div>
      {isOpen ? (
        <ul className="flex flex-col gap-[var(--vc-gap-8)]">
          {entries.map((entry) => (
            <CleanupEntryRow
              checkable={checkable && entryTier(entry, category) !== "RED"}
              entry={entry}
              isMac={isMac}
              key={entry.id}
              label={entryLabels.get(entry.id) ?? formatEntryLabel(entry.path, t, { owner: entry.owner, omitOwner: true })}
              nested
              onReveal={onRevealCandidate ? () => onRevealCandidate(entry.id) : undefined}
              onToggleEntry={onToggleEntry}
              selected={selected.has(entry.id)}
              stricterTier={entryTier(entry, category) !== category.tier ? entryTier(entry, category) : undefined}
            />
          ))}
        </ul>
      ) : null}
    </section>
  );
}

function CleanupEntryRow({
  checkable = true,
  entry,
  isMac,
  label,
  nested = false,
  onReveal,
  onToggleEntry,
  selected,
  stricterTier,
}: {
  checkable?: boolean;
  entry: Category["entries"][number];
  isMac: boolean;
  label: string;
  nested?: boolean;
  onReveal?: () => void;
  onToggleEntry: (id: string) => void;
  selected: boolean;
  /** Set when the entry's own tier differs from its category (e.g. YELLOW inside GREEN). */
  stricterTier?: Tier;
}) {
  const { t } = useLocale();
  const isManual = !checkable;
  const showDetail = (isManual || entry.size_known === false) && Boolean(entry.scope || entry.reason);
  return (
    <li className={cn(
      "flex w-full flex-col gap-[var(--vc-gap-2)]",
      nested && "pl-[var(--vc-gap-24)]",
    )}>
      <div className="grid w-full grid-cols-[minmax(0,1fr)_auto] items-center gap-[var(--vc-gap-16)]">
        <div className="flex min-w-0 items-center gap-[var(--vc-gap-8)]">
          {checkable ? (
            <Checkbox
              aria-label={t("select", { path: entry.path })}
              checked={selected}
              onCheckedChange={() => onToggleEntry(entry.id)}
            />
          ) : null}
          <PathLabel
            className={cn(
              "text-[var(--vc-text-secondary)] tracking-[-0.02em]",
              nested ? "text-style-body-small font-medium" : "text-style-body",
            )}
            label={label}
            path={entry.path}
          />
          {stricterTier && stricterTier !== "GREEN" ? (
            <Tooltip>
              <TooltipTrigger asChild>
                <button
                  aria-label={stricterTier === "YELLOW" ? t("questionable") : t("manualOnly")}
                  className="inline-flex size-4 shrink-0 cursor-pointer items-center justify-center rounded-full text-[var(--vc-warning)] outline-none focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)]"
                  type="button"
                >
                  <Icon className="size-3.5" name="info" />
                </button>
              </TooltipTrigger>
              <TooltipContent>{entry.reason || t("questionableEntryTooltip")}</TooltipContent>
            </Tooltip>
          ) : null}
        </div>
        <div className={cn("flex shrink-0 items-center", isManual ? "gap-[var(--vc-gap-8)]" : "gap-[var(--vc-gap-16)]")}>
          <span className="min-w-[104px] shrink-0 text-right text-style-body tabular-nums whitespace-nowrap tracking-[-0.02em]">
            {formatEntrySize(entry, t)}
          </span>
          {isManual ? (
            <div className="flex w-[52px] shrink-0 items-center justify-end">
              <PathActions isMac={isMac} onReveal={onReveal} path={entry.path} />
            </div>
          ) : (
            <span aria-hidden className="w-6 shrink-0" />
          )}
        </div>
      </div>
      {showDetail ? (
        <span className={cn("select-text break-words text-style-caption text-[var(--vc-text-secondary)]", checkable && "pl-6")}>
          {entry.reason || entry.scope}
        </span>
      ) : null}
    </li>
  );
}

function AppShell({ preferences, onPreferencesChange }: { preferences: AppPreferences; onPreferencesChange: (preferences: AppPreferences) => void }) {
  const { t } = useLocale();
  const isMac = navigator.userAgent.includes("Macintosh");
  const map = usePersistentMap(preferences, t);
  const [roots, setRoots] = useState<string[]>([]);
  const [disk, setDisk] = useState<DiskInfo | null>(null);
  const [breakdown, setBreakdown] = useState<CleanupBreakdownSnapshot | null>(null);
  const [cats, setCats] = useState<Category[]>([]);
  const [selected, setSelected] = useState<Set<string>>(new Set());
  const [expanded, setExpanded] = useState<Set<string>>(new Set());
  const [scanning, setScanning] = useState(false);
  const [cleaning, setCleaning] = useState(false);
  const [snapshotId, setSnapshotId] = useState<string | null>(null);
  const [preflight, setPreflight] = useState<Preflight | null>(null);
  const [exclusions, setExclusions] = useState<CleanupExclusion[]>([]);
  const [cleanResult, setCleanResult] = useState<CleanResult | null>(null);
  const [cleanContext, setCleanContext] = useState<CleanContext | null>(null);
  const [cleanPathOwners, setCleanPathOwners] = useState<Map<string, string>>(() => new Map());
  const [cleanSnapshotId, setCleanSnapshotId] = useState<string | null>(null);
  const [skippedRoots, setSkippedRoots] = useState<string[]>([]);
  const [fdaDenied, setFdaDenied] = useState(false);
  const [isProjectScan, setIsProjectScan] = useState(false);
  const lastScanScope = useRef<{ roots?: string[]; only?: string[] }>({});
  const [cleanRefreshFailed, setCleanRefreshFailed] = useState(false);
  const [error, setError] = useState<string>("");
  const [scanError, setScanError] = useState<string>("");
  const [scanJob, setScanJob] = useState<ScanJobStatus | null>(null);
  const [scannedOnce, setScannedOnce] = useState(false);
  const [view, setView] = useState<AppRoute>("clean");
  const [settingsReturnView, setSettingsReturnView] = useState<WorkspaceRoute>("clean");
  const [initializing, setInitializing] = useState(true);
  const [preflighting, setPreflighting] = useState(false);
  const [rechecking, setRechecking] = useState(false);
  const [excluding, setExcluding] = useState(false);
  const cleanInFlight = useRef(false);
  const recheckInFlight = useRef(false);
  const excludeInFlight = useRef(false);
  const activePreflightIdRef = useRef<string | null>(null);
  activePreflightIdRef.current = preflight?.id ?? null;
  const scanInFlight = useRef(false);
  const settingsReturnFocus = useRef<HTMLElement | null>(null);
  const preflightInitiator = useRef<HTMLElement | null>(null);

  function updatePreflight(next: Preflight | null) {
    activePreflightIdRef.current = next?.id ?? null;
    setPreflight(next);
  }

  function isPreflightBusy() {
    return cleanInFlight.current || recheckInFlight.current || excludeInFlight.current || cleaning || rechecking || excluding;
  }

  async function applyPreferences(patch: AppPreferencesPatch) {
    const previous = preferences;
    const optimistic = { ...preferences, ...patch } as AppPreferences;
    if (patch.rememberLastMapFolder === false) optimistic.lastMapFolder = null;
    onPreferencesChange(optimistic);
    try {
      onPreferencesChange(await api.updatePreferences(patch));
    } catch {
      onPreferencesChange(previous);
      toast(t("settingsSaveError"), "danger");
    }
  }

  function initialSelection(snapshot: ScanSnapshot) {
    // Per entry: an entry's own tier (when reported) wins over its category.
    // Filter noise entries first so hidden 0 B / tiny review items are never pre-selected.
    return computeInitialSelection(filterNoiseCategories<Entry, Category>(snapshot.categories), preferences.safeCandidateSelection);
  }

  async function runScan(scanRoots?: string[], only?: string[]): Promise<boolean> {
    // Claim synchronously so double activation during `defaultRoots` cannot
    // produce concurrent jobs.
    if (scanInFlight.current) return false;
    scanInFlight.current = true;
    setScanning(true);
    setError("");
    setScanError("");
    try {
      const r = scanRoots ?? (roots.length ? roots : await api.defaultRoots());
      if (!scanRoots && !roots.length) setRoots(r);
      const [d, started] = await Promise.all([api.diskInfo(), api.startScan(r, only)]);
      setDisk(d);
      setScanJob(started);
      let job = started;
      while (job.phase === "running" || job.phase === "cancelling") {
        await new Promise((resolve) => window.setTimeout(resolve, 180));
        job = await api.scanJobStatus(started.id);
        setScanJob(job);
      }
      setScanJob(job);
      if (job.phase === "cancelled") return false;
      if (job.phase !== "completed" || !job.snapshot) throw new Error(job.error ?? job.message);
      const snapshot = job.snapshot;
      setSnapshotId(snapshot.id);
      setCats(snapshot.categories);
      setBreakdown(snapshot.breakdown);
      setSkippedRoots(snapshot.skipped_roots ?? snapshot.breakdown?.skippedRoots ?? []);
      setFdaDenied(snapshot.full_disk_access === "denied");
      lastScanScope.current = { roots: scanRoots, only };
      setIsProjectScan(Boolean(only?.includes("project")));
      // Default selection is per-entry, never a whole category.
      setSelected(initialSelection(snapshot));
      setScannedOnce(true);
      return true;
    } catch (e) {
      const message = String(e);
      setError(message);
      setScanError(message);
      toast(message, "danger");
      return false;
    } finally {
      scanInFlight.current = false;
      setScanning(false);
      setScanJob(null);
    }
  }

  useEffect(() => {
    let mounted = true;
    Promise.all([api.defaultRoots(), api.diskInfo()])
      .then(([defaultRoots, diskInfo]) => {
        if (!mounted) return;
        setRoots(defaultRoots);
        setDisk(diskInfo);
      })
      .catch((e) => mounted && setError(String(e)))
      .finally(() => mounted && setInitializing(false));
    return () => {
      mounted = false;
    };
  }, []);

  useEffect(() => {
    void api.cleanupExclusions().then(setExclusions).catch(() => undefined);
  }, []);

  const visibleCats = useMemo(() => filterNoiseCategories<Entry, Category>(cats), [cats]);
  const selectable = useMemo(() => selectableEntries(visibleCats), [visibleCats]);
  const { selectedTotal, selectedHasUnknown } = useMemo(() => {
    let total = 0;
    let hasUnknown = false;
    for (const category of visibleCats) {
      for (const entry of category.entries) {
        if (selected.has(entry.id)) {
          total += entry.size;
          if (entry.size_known === false) hasUnknown = true;
        }
      }
    }
    return { selectedTotal: total, selectedHasUnknown: hasUnknown };
  }, [visibleCats, selected]);

  function dismissCleanResult() {
    setCleanResult(null);
    setCleanContext(null);
    setCleanPathOwners(new Map());
    setCleanSnapshotId(null);
    setCleanRefreshFailed(false);
  }

  function toggleEntry(id: string) {
    setSelected((prev) => {
      const next = new Set(prev);
      next.has(id) ? next.delete(id) : next.add(id);
      return next;
    });
  }
  function toggleCategory(entryIds: string[]) {
    if (!entryIds.length) return;
    setSelected((previous) => {
      const next = new Set(previous);
      const allSelected = entryIds.every((id) => next.has(id));
      entryIds.forEach((id) => allSelected ? next.delete(id) : next.add(id));
      return next;
    });
  }
  function toggleExpand(id: string) {
    setExpanded((prev) => {
      const next = new Set(prev);
      next.has(id) ? next.delete(id) : next.add(id);
      return next;
    });
  }

  async function requestClean(ids: string[]) {
    if (!snapshotId || !ids.length || isPreflightBusy()) return;
    preflightInitiator.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
    setPreflighting(true);
    setError("");
    try {
      updatePreflight(await api.preflight(snapshotId, ids));
    } catch (e) {
      setError(String(e));
    } finally {
      setPreflighting(false);
    }
  }

  async function recheckPreflight() {
    if (!preflight || isPreflightBusy()) return;
    const currentId = preflight.id;
    recheckInFlight.current = true;
    setRechecking(true);
    setError("");
    try {
      const next = await api.recheckPreflight(currentId);
      if (activePreflightIdRef.current === currentId) updatePreflight(next);
    } catch (e) {
      const message = String(e);
      setError(message);
      toast(message, "danger");
    } finally {
      recheckInFlight.current = false;
      setRechecking(false);
    }
  }

  async function scanProjects() {
    try {
      const defaultPath = await api.homeDir().catch(() => undefined);
      const chosen = await open({ directory: true, multiple: true, defaultPath, title: t("projectDialogTitle") });
      const selectedRoots = Array.isArray(chosen) ? chosen : chosen ? [chosen] : [];
      if (!selectedRoots.length) return;
      await runScan(selectedRoots, ["project"]);
    } catch (reason) {
      const message = String(reason);
      setError(message);
      toast(message, "danger");
    }
  }

  async function revealCandidate(targetSnapshotId: string, candidateId: string) {
    try {
      await api.revealCandidate(targetSnapshotId, candidateId);
    } catch {
      toast(t("mapRevealFailed"), "danger");
    }
  }

  async function excludeFromPreflight(entry: Preflight["entries"][number]) {
    if (!preflight || isPreflightBusy()) return;
    const currentId = preflight.id;
    const targetSnapshotId = preflight.snapshot_id;
    excludeInFlight.current = true;
    setExcluding(true);
    try {
      setExclusions(await api.addCleanupExclusion(targetSnapshotId, entry.id));
      setSelected((previous) => {
        const next = new Set(previous);
        next.delete(entry.id);
        return next;
      });
      if (activePreflightIdRef.current === currentId) updatePreflight(null);
      toast(t("excludeFromCleanup"), "success");
    } catch (reason) {
      setError(String(reason));
      toast(String(reason), "danger");
    } finally {
      excludeInFlight.current = false;
      setExcluding(false);
    }
  }

  async function removeExclusion(id: string) {
    try {
      setExclusions(await api.removeCleanupExclusion(id));
      toast(t("removeExclusion"), "success");
    } catch (reason) {
      setError(String(reason));
      toast(String(reason), "danger");
    }
  }
  async function confirmClean() {
    if (!preflight || isPreflightBusy()) return;
    const reviewedPreflight = preflight;
    cleanInFlight.current = true;
    setCleaning(true);
    setError("");
    let shouldRefresh = false;
    try {
      const reviewedSnapshotId = reviewedPreflight.snapshot_id;
      const blockedAll = reviewedPreflight.blocked_entries ?? [];
      const { blocked } = splitAdmissions(blockedAll);
      const readyHasUnknown = reviewedPreflight.entries.some((entry) => entry.size_known === false);
      const blockedHasUnknown = blocked.some((item) => item.sizeKnown === false);
      const requestedHasUnknown = readyHasUnknown || blockedAll.some((item) => item.sizeKnown === false);
      const nextCleanContext: CleanContext = {
        requestedCount: reviewedPreflight.requested_count ?? (reviewedPreflight.entries.length + blockedAll.length),
        requestedTotal: reviewedPreflight.requested_total ?? (reviewedPreflight.total + blockedAll.reduce((sum, item) => sum + (item.size ?? 0), 0)),
        requestedHasUnknown,
        blockedCount: blocked.length,
        blockedTotal: reviewedPreflight.blocked_total ?? blocked.reduce((sum, item) => sum + (item.size ?? 0), 0),
        blockedHasUnknown,
      };
      const nextPathOwners = new Map<string, string>();
      for (const category of cats) {
        for (const entry of category.entries) {
          if (entry.owner?.trim()) nextPathOwners.set(entry.path, entry.owner.trim());
        }
      }
      for (const admission of blockedAll) {
        if (admission.owner?.trim()) nextPathOwners.set(admission.path, admission.owner.trim());
      }
      for (const entry of reviewedPreflight.entries) {
        if (entry.owner?.trim()) nextPathOwners.set(entry.path, entry.owner.trim());
      }
      const r = await api.clean(reviewedPreflight.id, reviewedPreflight.requires_yellow_confirmation);
      if (activePreflightIdRef.current === reviewedPreflight.id) updatePreflight(null);
      setCleanResult(r);
      setCleanContext(nextCleanContext);
      setCleanPathOwners(nextPathOwners);
      setCleanSnapshotId(reviewedSnapshotId);
      setCleanRefreshFailed(false);
      const summary = summarizeCleanResult(r);
      const anyEffect = summary.succeeded > 0 || summary.partial > 0 || summary.recreated > 0;
      const removedLabel = summary.removedUnknown
        ? t("atLeastBytes", { bytes: human(summary.removedBytes) })
        : human(summary.removedBytes);
      const toastText = !anyEffect
        ? t("nothingRemoved")
        : summary.removedUnknown && summary.removedBytes === 0
          ? t("cleanupCompletedSizeUnknown")
          : summary.freeSpaceDelta === null
            ? t("toastRemovedDeltaUnknown", { bytes: removedLabel })
            : summary.freeSpaceDelta < 0
              ? t("toastRemovedWithNegativeDelta", { bytes: removedLabel, delta: human(Math.abs(summary.freeSpaceDelta)) })
              : t("toastRemovedWithDelta", { bytes: removedLabel, delta: human(summary.freeSpaceDelta) });
      toast(toastText, summary.hasIssues || !anyEffect ? "danger" : "success");
      shouldRefresh = true;
    } catch (e) {
      // A preflight is single-use once confirmation starts. Never leave a
      // stale dialog that can accidentally repeat a destructive operation.
      if (activePreflightIdRef.current === reviewedPreflight.id) updatePreflight(null);
      setError(String(e));
      toast(String(e), "danger");
    } finally {
      cleanInFlight.current = false;
      setCleaning(false);
    }
    // Refresh is a distinct, cancellable operation. It must never keep the
    // destructive-operation lock or re-run cleanup on retry.
    if (shouldRefresh) {
      const scope = lastScanScope.current;
      const refreshed = await runScan(scope.roots, scope.only);
      setCleanRefreshFailed(!refreshed);
    }
  }

  const scanCta = scanCtaFor({
    initializing,
    scanning,
    scannedOnce,
    resultCount: visibleCats.length,
    hasInitialScanError: !scannedOnce && scanError.length > 0,
  });
  const isScanningClean = view === "clean" && scanCta.location === "progress";

  async function cancelScan() {
    if (!scanJob) return;
    try {
      setScanJob(await api.cancelScan(scanJob.id));
    } catch (reason) {
      setError(String(reason));
      toast(String(reason), "danger");
    }
  }

  function openSettings() {
    if (view !== "settings") {
      settingsReturnFocus.current = document.activeElement instanceof HTMLElement ? document.activeElement : null;
      setSettingsReturnView(view);
    }
    setView("settings");
  }

  function closeSettings() {
    setView(settingsReturnView);
    window.requestAnimationFrame(() => {
      const previous = settingsReturnFocus.current;
      if (previous?.isConnected) previous.focus();
      else document.querySelector<HTMLElement>("[data-settings-trigger]")?.focus();
    });
  }

  useEffect(() => {
    const onKeyDown = (event: KeyboardEvent) => {
      if (preflight) {
        if ((event.metaKey || event.ctrlKey) && event.key === ",") event.preventDefault();
        return;
      }
      if ((isMac ? event.metaKey : event.ctrlKey) && event.key === ",") {
        event.preventDefault();
        openSettings();
      }
      if (event.key === "Escape" && view === "settings") {
        event.preventDefault();
        closeSettings();
      }
    };
    window.addEventListener("keydown", onKeyDown);
    return () => window.removeEventListener("keydown", onKeyDown);
  }, [isMac, preflight, view, settingsReturnView]);

  return (
    <TooltipProvider>
      <div
        ref={(element) => { if (element) element.inert = Boolean(preflight); }}
        aria-hidden={preflight ? true : undefined}
        className={cn("relative flex h-screen flex-col overflow-hidden bg-[var(--vc-surface-background)] text-[var(--vc-text-primary)]", preflight && "pointer-events-none")}
      >
        {/* Windows has its native title bar; only macOS needs this floating drag/traffic-light region. */}
        {isMac ? (
          <>
            <div aria-hidden className="pointer-events-none absolute inset-x-0 top-0 z-30 h-11 bg-gradient-to-b from-[var(--vc-surface-background)] via-[var(--vc-surface-background)]/85 to-transparent" />
            <div data-tauri-drag-region className="absolute inset-x-0 top-0 z-40 h-9" />
          </>
        ) : null}
        {isScanningClean ? (
          <ScanningWorkspace
            disk={disk}
            isMac={isMac}
            onCancel={cancelScan}
            onOpenSettings={openSettings}
            onViewChange={(nextView) => setView(nextView)}
            scanJob={scanJob}
          />
        ) : view === "clean" ? (
          <CleanupResultsWorkspace
            breakdown={breakdown}
            cats={cats}
            cleanContext={cleanContext}
            cleanPathOwners={cleanPathOwners}
            cleaning={cleaning}
            cleanResult={cleanResult}
            cleanSnapshotId={cleanSnapshotId}
            cleanRefreshFailed={cleanRefreshFailed}
            disk={disk}
            error={error}
            expanded={expanded}
            fdaDenied={fdaDenied}
            initializing={initializing}
            isMac={isMac}
            isProjectScan={isProjectScan}
            onBackToFullScan={() => void runScan(undefined, undefined)}
            onCancelScan={cancelScan}
            onDismissCleanResult={dismissCleanResult}
            onOpenSettings={openSettings}
            onRequestClean={requestClean}
            onRetryCleanRefresh={() => {
              const scope = lastScanScope.current;
              void runScan(scope.roots, scope.only).then((refreshed) => setCleanRefreshFailed(!refreshed));
            }}
            onRevealCandidate={(targetSnapshotId, candidateId) => void revealCandidate(targetSnapshotId, candidateId)}
            // Button callbacks receive a MouseEvent. Keep that event out of
            // the backend scan contract, which accepts only validated paths.
            onScan={() => {
              if (scanInFlight.current) return;
              dismissCleanResult();
              const scope = lastScanScope.current;
              void runScan(scope.roots, scope.only);
            }}
            onScanProjects={() => void scanProjects()}
            onToggleCategory={toggleCategory}
            onToggleEntry={toggleEntry}
            onToggleExpand={toggleExpand}
            onViewChange={(nextView) => setView(nextView)}
            preflighting={preflighting}
            scanCta={scanCta}
            scannedOnce={scannedOnce}
            scanJob={scanJob}
            scanning={scanning}
            selectable={selectable}
            selected={selected}
            selectedHasUnknown={selectedHasUnknown}
            selectedTotal={selectedTotal}
            skippedRoots={skippedRoots}
            snapshotId={snapshotId}
            visibleCats={visibleCats}
          />
        ) : view === "map" ? (
          <MapView
            disk={disk}
            isMac={isMac}
            map={map}
            onOpenSettings={openSettings}
            onViewChange={(nextView) => setView(nextView)}
          />
        ) : view === "automations" ? (
          <AutomationsView
            disk={disk}
            isMac={isMac}
            onOpenSettings={openSettings}
            onViewChange={(nextView) => setView(nextView)}
          />
        ) : view === "settings" ? (
          <SettingsView
            isMac={isMac}
            onBack={closeSettings}
            exclusions={exclusions}
            onRemoveExclusion={(id) => void removeExclusion(id)}
            onPreferencesUpdate={applyPreferences}
            preferences={preferences}
          />
        ) : <>
        <header className={cn("flex shrink-0 flex-col gap-3 px-5 pb-5", isMac ? "pt-[44px]" : "pt-[var(--vc-gap-24)]")}>
          <StorageBreakdownBar disk={disk} breakdown={breakdown} scanning={scanning} />

          <div className="flex flex-wrap items-center justify-between gap-[var(--vc-gap-16)]">
            <TabBar
              aria-label={t("workspace")}
              className="min-w-0 max-[980px]:flex-1"
              items={[
                { id: "clean", label: t("clean"), icon: "clean" },
                { id: "map", label: t("diskMap"), icon: "layers" },
                { id: "automations", label: t("automations"), icon: "time" },
                { id: "assistant", label: t("assistant"), icon: "chat" },
              ]}
              onValueChange={(next) => setView(next as WorkspaceRoute)}
              value={view}
            />
            <ButtonIcon icon="settings" label={t("settings")} onClick={openSettings} />
          </div>
        </header>

        {view === "assistant" && <AssistantView />}

        </>}
      </div>
      <ToastHost />
      {preflight && (
        <PreflightDialog
          preflight={preflight}
          cleaning={cleaning}
          rechecking={rechecking}
          excluding={excluding}
          isMac={isMac}
          returnFocus={preflightInitiator.current}
          onCancel={() => { if (!isPreflightBusy()) updatePreflight(null); }}
          onExclude={excludeFromPreflight}
          onRecheck={() => void recheckPreflight()}
          onRevealCandidate={(candidateId) => void revealCandidate(preflight.snapshot_id, candidateId)}
          onConfirm={confirmClean}
        />
      )}
    </TooltipProvider>
  );
}

function MapView({
  disk,
  isMac,
  map,
  onOpenSettings,
  onViewChange,
}: {
  disk: DiskInfo | null;
  isMac: boolean;
  map: PersistentMapController;
  onOpenSettings: () => void;
  onViewChange: (view: WorkspaceRoute) => void;
}) {
  const { t, locale } = useLocale();
  const { snapshot, loading, error, notice, treeJob, scanHome, cancelTreeScan } = map;

  const [now, setNow] = useState(Date.now);
  useEffect(() => {
    if (!snapshot) return;
    setNow(Date.now());
    const timer = window.setInterval(() => setNow(Date.now()), 30_000);
    return () => window.clearInterval(timer);
  }, [snapshot]);

  function snapshotAge() {
    if (!snapshot) return "";
    const seconds = Math.max(0, Math.floor(now / 1000 - snapshot.created_at));
    const relative = new Intl.RelativeTimeFormat(locale, { numeric: "auto" });
    const age = seconds < 60 ? relative.format(0, "second") : seconds < 3600 ? relative.format(-Math.floor(seconds / 60), "minute") : relative.format(-Math.floor(seconds / 3600), "hour");
    return t("lastScan", { age });
  }

  const used = disk ? Math.max(0, disk.total - disk.free) : 0;
  const screenState = mapScreenState({ hasSnapshot: Boolean(snapshot), scanning: loading });
  const isInitialMapScan = !snapshot && screenState.showsProgress;
  const scannedBytes = treeJob?.scanned_bytes ?? 0;
  const visitedNodes = treeJob?.visited_nodes ?? 0;
  const hasMapProgress = scannedBytes > 0 || visitedNodes > 0;
  const mapProgressText = scannedBytes > 0
    ? t("mapProgressStats", { bytes: human(scannedBytes), count: formatNumber(visitedNodes, locale) })
    : visitedNodes > 0
      ? t("mapProgressNodesOnly", { count: formatNumber(visitedNodes, locale) })
      : t("buildingDiskMapDetail");
  const mapFolderText = treeJob?.current_folder?.trim()
    ? t("mapProgressFolder", { folder: treeJob.current_folder.trim() })
    : null;

  return (
    <main className="relative min-h-0 w-full flex-1 overflow-hidden bg-[var(--vc-surface-background)] text-[var(--vc-text-primary)]">
      {isInitialMapScan ? <ScanningGlow /> : null}
      <div className={cn(
        "relative z-10 flex h-full min-h-0 flex-col items-start gap-[var(--vc-gap-32)] px-[var(--vc-gap-32)] pb-[var(--vc-gap-32)]",
        isMac ? "pt-[44px]" : "pt-[var(--vc-gap-24)]",
      )}>
        <Controls
          actionLabel={t("settings")}
          onActionClick={onOpenSettings}
          onValueChange={(value) => onViewChange(value as WorkspaceRoute)}
          tabs={[
            { id: "clean", label: t("clean"), icon: "clean" },
            { id: "map", label: t("diskMap"), icon: "layers" },
            { id: "automations", label: t("automations"), icon: "automation" },
          ]}
          value="map"
        />
        <DiskStats
          capacityLabel={disk?.total ? diskLabel(disk.total) : "—"}
          className="shrink-0"
          lastScanLabel={snapshot ? snapshotAge() : t("mapNotScanned")}
          state="compact"
          usedLabel={disk?.total ? diskLabel(used) : "—"}
        />

        <div className="relative flex min-h-0 w-full flex-1 flex-col gap-[var(--vc-gap-16)]">
          {error ? <Notice tone="danger">{error}</Notice> : null}
          {notice ? <Notice tone="neutral">{notice}</Notice> : null}
          {snapshot?.is_partial ? <Notice tone="warning">{t("mapPartial", { count: snapshot.skipped_nodes })}</Notice> : null}
          {snapshot ? (
            <div className="flex w-full shrink-0 items-center justify-end gap-[var(--vc-gap-16)]" role={loading ? "status" : undefined} aria-live="polite">
              {loading ? (
                <>
                  <span className="flex min-w-0 items-center gap-[var(--vc-gap-8)] text-style-caption tabular-nums text-[var(--vc-text-secondary)]">
                    <OrbitingCircles size={16} />
                    <span className="truncate">{hasMapProgress ? mapProgressText : t("diskMapLoading")}</span>
                  </span>
                  <Button disabled={!treeJob} icon="x" onClick={() => void cancelTreeScan()} variant="gray">
                    {t("cancelScanShort")}
                  </Button>
                </>
              ) : (
                <Button icon="refresh" onClick={() => void scanHome()} variant="gray">
                  {t("rescanShort")}
                </Button>
              )}
            </div>
          ) : null}
          {isInitialMapScan && (
            <section className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-[var(--vc-gap-24)] overflow-hidden text-center" role="status" aria-busy="true" aria-live="polite">
              <div className="vc-corner-smooth grid size-16 place-items-center overflow-hidden rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)]">
                <OrbitingCircles size={44} tone="aqua" />
              </div>
              <div className="flex max-w-md flex-col items-center gap-[var(--vc-gap-8)] px-2">
                <h1 className="text-style-heading font-medium tracking-[-0.02em]">{t("buildingDiskMap")}</h1>
                <p className="text-style-caption tabular-nums tracking-[-0.02em] text-[var(--vc-text-secondary)]">{mapProgressText}</p>
                {mapFolderText ? (
                  <p className="max-w-full truncate text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">{mapFolderText}</p>
                ) : null}
              </div>
              <Button disabled={!treeJob} icon="x" onClick={() => void cancelTreeScan()} variant="destructive">
                {t("cancelScanShort")}
              </Button>
            </section>
          )}
          {snapshot ? (
            <div className="min-h-0 w-full flex-1">
              <Treemap key={snapshot.id} root={snapshot.root} snapshotId={snapshot.id} onReveal={api.revealMapNode} />
            </div>
          ) : null}
          {!snapshot && !loading && (
            <section className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-[var(--vc-gap-24)] overflow-hidden text-center">
              <div className="vc-corner-smooth grid size-16 place-items-center overflow-hidden rounded-[var(--vc-radius-24)] bg-[var(--vc-color-dark-aqua)]">
                <Icon className="size-[42px] text-[var(--vc-color-aqua)]" name="layers" />
              </div>
              <div className="flex flex-col items-center gap-[var(--vc-gap-16)]">
                <h1 className="text-style-heading font-medium tracking-[-0.02em]">{t("diskMapEmptyTitle")}</h1>
                <div className="flex flex-col items-center gap-[var(--vc-gap-8)]">
                  <p className="max-w-[416px] whitespace-pre-line text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">
                    {t("diskMapEmptyBody")}
                  </p>
                  <p className="max-w-md text-center text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">
                    {t("mapSeparateFromCleanNote")}
                  </p>
                </div>
              </div>
              <Button icon="layers" onClick={() => void scanHome()}>
                {t("viewDiskMap")}
              </Button>
            </section>
          )}
        </div>
      </div>
    </main>
  );
}

function SettingsView({
  isMac,
  onBack,
  exclusions,
  onRemoveExclusion,
  preferences,
  onPreferencesUpdate,
}: {
  isMac: boolean;
  onBack: () => void;
  exclusions: CleanupExclusion[];
  onRemoveExclusion: (id: string) => void;
  preferences: AppPreferences;
  onPreferencesUpdate: (patch: AppPreferencesPatch) => Promise<void>;
}) {
  const { t } = useLocale();
  const [version, setVersion] = useState("");

  useEffect(() => {
    void api.appInfo().then((info) => setVersion(info.version)).catch(() => undefined);
  }, []);

  const openSettingsLink = (kind: ExternalLinkAvailability["kind"]) => {
    void api.openExternalLink(kind).catch(() => toast(t("settingsLinksUnavailable"), "danger"));
  };

  return (
    <main className="min-h-0 w-full flex-1 overflow-y-auto bg-[var(--vc-surface-background)] text-[var(--vc-text-primary)]" aria-label={t("settings")}>
      <div className={cn(
        "mx-auto flex w-full max-w-[720px] flex-col gap-[var(--vc-gap-24)] px-[var(--vc-gap-32)] pb-[var(--vc-gap-32)]",
        isMac ? "pt-[44px]" : "pt-[var(--vc-gap-24)]",
      )}>
        <header className="flex h-12 items-center gap-[var(--vc-gap-8)]">
          <button
            aria-label={t("back")}
            className="vc-corner-smooth inline-flex size-10 shrink-0 cursor-pointer items-center justify-center rounded-[var(--vc-radius-16)] text-[var(--vc-text-primary)] outline-none transition-[background-color,transform] duration-150 hover:bg-[var(--vc-surface-foreground)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)] active:scale-[0.96]"
            onClick={onBack}
            type="button"
          >
            <Icon aria-hidden className="size-6" name="arrowLeft" />
          </button>
          <h1 className="text-style-heading font-medium tracking-[-0.02em]">{t("settings")}</h1>
        </header>

        <section
          className="vc-corner-smooth flex flex-col gap-[var(--vc-gap-24)] rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-24)]"
          data-testid="settings-card"
        >
          <section className="flex flex-col gap-[var(--vc-gap-16)]" aria-labelledby="settings-general-title">
            <h2 className="text-style-body font-medium tracking-[-0.02em]" id="settings-general-title">{t("settingsGeneral")}</h2>
            <div className="vc-corner-smooth flex items-center justify-between gap-[var(--vc-gap-16)] overflow-hidden rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-active)] p-[var(--vc-gap-16)]">
              <span className="text-style-body font-medium tracking-[-0.02em]">{t("language")}</span>
              <div className="flex shrink-0 items-center gap-[var(--vc-gap-4)]" role="group" aria-label={t("language")}>
                <ButtonSmall active={preferences.locale === "ru"} onClick={() => void onPreferencesUpdate({ locale: "ru" })}>RU</ButtonSmall>
                <ButtonSmall active={preferences.locale === "en"} onClick={() => void onPreferencesUpdate({ locale: "en" })}>EN</ButtonSmall>
              </div>
            </div>
          </section>

          <section className="flex flex-col gap-[var(--vc-gap-16)]" aria-labelledby="settings-exclusions-title">
            <h2 className="text-style-body font-medium tracking-[-0.02em]" id="settings-exclusions-title">{t("exclusions")}</h2>
            {exclusions.length ? (
              <ul className="flex flex-col gap-[var(--vc-gap-8)]">
                {exclusions.map((exclusion) => (
                  <li className="vc-corner-smooth flex min-w-0 items-center justify-between gap-[var(--vc-gap-16)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-active)] p-[var(--vc-gap-16)]" key={exclusion.id}>
                    <span className="min-w-0 truncate text-style-caption text-[var(--vc-text-secondary)]" title={exclusion.path}>{exclusion.path}</span>
                    <Button icon="x" onClick={() => onRemoveExclusion(exclusion.id)} variant="gray">{t("removeExclusion")}</Button>
                  </li>
                ))}
              </ul>
            ) : <p className="text-style-caption text-[var(--vc-text-secondary)]">{t("noExclusions")}</p>}
          </section>

          <section className="flex flex-col gap-[var(--vc-gap-16)]" aria-labelledby="settings-about-title">
            <h2 className="text-style-body font-medium tracking-[-0.02em]" id="settings-about-title">{t("about")}</h2>
            <div className="flex flex-col gap-[var(--vc-gap-8)]">
              <div className="vc-corner-smooth flex h-12 items-center justify-between rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-active)] px-[var(--vc-gap-16)] text-style-body font-medium tracking-[-0.02em]">
                <span>{t("version")}</span>
                <span className="tabular-nums">{version}</span>
              </div>
              <div className="grid grid-cols-3 gap-[var(--vc-gap-8)]">
                <SettingsLink icon="github" label={t("github")} onClick={() => openSettingsLink("github_repository")} tone="purple" />
                <SettingsLink icon="telegram" label={t("telegramChannel")} onClick={() => openSettingsLink("telegram_channel")} tone="aqua" />
                <SettingsLink icon="chat" label={t("betaTestersChat")} onClick={() => openSettingsLink("beta_testers_chat")} tone="blue" />
              </div>
            </div>
          </section>
        </section>
      </div>
    </main>
  );
}

function SettingsLink({
  icon,
  label,
  onClick,
  tone,
}: {
  icon: "github" | "telegram" | "chat";
  label: string;
  onClick?: () => void;
  tone: "purple" | "aqua" | "blue";
}) {
  const toneClass = {
    purple: "text-[var(--vc-color-purple)]",
    aqua: "text-[var(--vc-color-aqua)]",
    blue: "text-[var(--vc-color-blue)]",
  }[tone];

  const content = <><Icon aria-hidden className="size-4" name={icon} /><span className="truncate" style={{ lineHeight: "1.3" }}>{label}</span></>;
  const className = cn(
    "vc-corner-smooth flex h-12 min-w-0 items-center justify-center gap-[var(--vc-gap-8)] overflow-hidden rounded-[var(--vc-radius-14)] bg-[var(--vc-surface-active)] px-[var(--vc-gap-16)] py-[var(--vc-gap-2)] text-style-body font-medium tracking-[-0.02em]",
    onClick && "cursor-pointer border border-transparent outline-none transition-[background-color,transform] duration-150 hover:bg-[var(--vc-surface-active-hover)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)] active:scale-[0.98]",
    toneClass,
  );

  return onClick ? <button className={className} onClick={onClick} type="button">{content}</button> : <div className={className}>{content}</div>;
}

function InformationCallout({ title, detail }: { title: string; detail: string }) {
  return <section className="vc-corner-smooth mt-[var(--vc-gap-16)] flex gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-foreground)] p-[var(--vc-gap-16)]"><Icon className="mt-[var(--vc-gap-2)] size-4 shrink-0 text-[var(--vc-text-primary)]" name="info" /><div className="min-w-0"><h2 className="text-style-body-small font-medium">{title}</h2><p className="mt-[var(--vc-gap-4)] text-style-caption text-pretty text-[var(--vc-text-secondary)]">{detail}</p></div></section>;
}

function AutomationsView({
  disk,
  isMac,
  onOpenSettings,
  onViewChange,
}: {
  disk: DiskInfo | null;
  isMac: boolean;
  onOpenSettings: () => void;
  onViewChange: (view: WorkspaceRoute) => void;
}) {
  const { t } = useLocale();
  const used = disk ? Math.max(0, disk.total - disk.free) : 0;

  return (
    <main className="relative min-h-0 w-full flex-1 overflow-hidden bg-[var(--vc-surface-background)] text-[var(--vc-text-primary)]">
      <div className={cn(
        "flex h-full min-h-0 flex-col items-start gap-[var(--vc-gap-32)] px-[var(--vc-gap-32)] pb-[var(--vc-gap-32)]",
        isMac ? "pt-[44px]" : "pt-[var(--vc-gap-24)]",
      )}>
        <Controls
          actionLabel={t("settings")}
          onActionClick={onOpenSettings}
          onValueChange={(value) => onViewChange(value as WorkspaceRoute)}
          tabs={[
            { id: "clean", label: t("clean"), icon: "clean" },
            { id: "map", label: t("diskMap"), icon: "layers" },
            { id: "automations", label: t("automations"), icon: "automation" },
          ]}
          value="automations"
        />
        <DiskStats
          capacityLabel={disk?.total ? diskLabel(disk.total) : "—"}
          className="shrink-0"
          state="compact"
          usedLabel={disk?.total ? diskLabel(used) : "—"}
        />

        <section className="flex min-h-0 w-full flex-1 flex-col items-center justify-center gap-[var(--vc-gap-24)] overflow-hidden text-center" aria-labelledby="automation-empty-title">
          <div className="vc-corner-smooth grid size-16 place-items-center overflow-hidden rounded-[var(--vc-radius-24)] bg-[var(--vc-color-dark-aqua)]">
            <img alt="" className="block" src={automationEmptyIcon} />
          </div>
          <div className="flex max-w-[416px] flex-col items-center gap-[var(--vc-gap-16)]">
            <Badge variant="secondary">{t("automationInDevelopment")}</Badge>
            <h1 className="text-style-heading font-medium tracking-[-0.02em]" id="automation-empty-title">{t("automationTitle")}</h1>
            <p className="text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">{t("automationUnavailable")}</p>
          </div>
        </section>
      </div>
    </main>
  );
}


type LocalProviderId = "codex" | "claude";
type ProviderConnectionState = "notConfigured" | "detecting" | "ready" | "authRequired" | "notInstalled" | "unsupportedVersion" | "unavailable";
type AgentProviderPreview = { id: LocalProviderId; nameKey: "codex" | "claudeCode"; state: ProviderConnectionState };

const PREVIEW_PROVIDERS: AgentProviderPreview[] = [
  { id: "codex", nameKey: "codex", state: "notConfigured" },
  { id: "claude", nameKey: "claudeCode", state: "notConfigured" },
];

function currentProviderConnectionState(): ProviderConnectionState {
  // A backend-owned adapter will replace this preview state in the next phase.
  return "notConfigured";
}

function AssistantView() {
  const connectionState = currentProviderConnectionState();
  if (connectionState === "ready") return <AssistantReadyForm provider="codex" />;
  return <AssistantConnectionView providers={PREVIEW_PROVIDERS} />;
}

function AssistantConnectionView({ providers }: { providers: AgentProviderPreview[] }) {
  const { t } = useLocale();
  return <main className="min-h-0 flex-1 overflow-y-auto px-5 pb-5"><section className="mx-auto max-w-3xl py-8"><h1 className="text-style-heading font-medium tracking-tight">{t("connectAgent")}</h1><p className="text-[var(--vc-text-secondary)] mt-1 max-w-2xl text-style-body-small leading-6 text-pretty">{t("assistantNoBuiltInModel")}</p><div className="mt-[var(--vc-gap-24)] divide-y divide-[var(--vc-border-subtle)] border-y border-[var(--vc-border-subtle)]">{providers.map((provider) => <div key={provider.id} className="flex min-h-16 flex-wrap items-center justify-between gap-3 py-3"><div className="min-w-0"><h2 className="text-style-body-small font-medium">{t(provider.nameKey)}</h2><p className="text-[var(--vc-text-secondary)] mt-0.5 text-style-caption">{t("notConnected")}</p></div><span className="text-[var(--vc-text-secondary)] text-style-caption font-medium">{t("comingSoon")}</span></div>)}</div><p className="text-[var(--vc-text-secondary)] mt-4 text-style-body-small text-pretty">{t("connectionNextPhase")}</p><div className="mt-8 grid gap-x-8 gap-y-5 sm:grid-cols-2"><BoundaryItem label={t("localOnMac")} /><BoundaryItem label={t("selectedFolderOnly")} /><BoundaryItem label={t("readOnlyAccess")} /><BoundaryItem label={t("metadataDefault")} /></div></section></main>;
}

function BoundaryItem({ label }: { label: string }) {
  return <div className="flex items-center gap-2 text-style-body-small font-medium text-pretty"><Icon className="size-4 text-[var(--vc-success)]" name="check" />{label}</div>;
}

function AssistantReadyForm({ provider }: { provider: LocalProviderId }) {
  const { t } = useLocale();
  const name = t(provider === "codex" ? "codex" : "claudeCode");
  return <main className="min-h-0 flex-1 overflow-y-auto px-5 pb-5"><section className="mx-auto max-w-3xl py-8"><h1 className="text-style-heading font-medium">{t("agentReadyHeader", { provider: name })}</h1><InformationCallout title={t("assistantConnectionNotImplemented")} detail={t("directAdapterUnavailable")} /><Button className="mt-5" disabled>{t("analyzeWith", { provider: name })}</Button></section></main>;
}

function EmptyState({ action, onScan }: { action: "Scan my Mac" | "Retry" | "Scan again"; onScan: () => void }) {
  const { t } = useLocale();
  const copy = action === "Retry"
    ? { title: t("scanFailedTitle"), body: t("noCleanupStarted") }
    : action === "Scan again"
      ? { title: t("noCandidatesTitle"), body: t("noCandidatesBody") }
      : { title: t("readyReview"), body: t("readyReviewBody") };
  const actionLabel = action === "Scan my Mac" ? t("startScan") : action === "Retry" ? t("retry") : t("scanAgain");
  const isReady = action === "Scan my Mac";
  const isRetry = action === "Retry";
  return (
    <div className="flex min-h-0 flex-1 flex-col items-center justify-center gap-[var(--vc-gap-24)] py-[var(--vc-gap-16)] text-center">
      <div className={cn(
        "vc-corner-smooth grid size-16 place-items-center rounded-[var(--vc-radius-24)]",
        isRetry ? "bg-[var(--vc-danger-foreground)]" : "bg-[var(--vc-success-foreground)]",
      )}>
        <Icon className={cn("size-[42px]", isRetry ? "text-[var(--vc-danger)]" : "text-[var(--vc-success)]")} name={isRetry ? "x24" : "check24"} />
      </div>
      <div className="flex flex-col items-center gap-[var(--vc-gap-16)]">
        <h2 className="text-style-heading font-medium tracking-[-0.02em]">{copy.title}</h2>
        <p className="max-w-[540px] text-style-caption tracking-[-0.02em] text-[var(--vc-text-secondary)]">
          {isReady
            ? t("readyReviewBody").split("\n").map((line, index, lines) => (
              <Fragment key={`${line}-${index}`}>
                {line}{index < lines.length - 1 ? <br /> : null}
              </Fragment>
            ))
            : copy.body}
        </p>
      </div>
      <Button aria-label={actionLabel} icon={isReady ? "scan" : "refresh"} onClick={onScan}>
        {actionLabel}
      </Button>
    </div>
  );
}

function LoadingState({ message, compact = false }: { message: string; compact?: boolean }) {
  return (
    <div
      className={cn(
        "flex flex-col items-center justify-center gap-[var(--vc-gap-16)] text-center text-style-body-small text-[var(--vc-text-secondary)]",
        compact ? "h-40" : "h-full min-h-40",
      )}
      role="status"
      aria-live="polite"
      aria-busy="true"
    >
      <OrbitingCircles size={compact ? 32 : 48} />
      <span>{message}</span>
    </div>
  );
}

type NoticeTone = "danger" | "warning" | "neutral";

const NOTICE_TONE: Record<NoticeTone, { surface: string; icon: string }> = {
  danger: { surface: "bg-[var(--vc-danger-foreground)]", icon: "text-[var(--vc-danger)]" },
  warning: { surface: "bg-[var(--vc-warning-foreground)]", icon: "text-[var(--vc-warning)]" },
  neutral: { surface: "border border-[var(--vc-border-subtle)] bg-[var(--vc-surface-foreground)]", icon: "text-[var(--vc-text-secondary)]" },
};

/**
 * Inline callout for errors, warnings and neutral status. Text stays
 * `--vc-text-primary` on the tinted semantic surface for contrast; the
 * semantic colour is carried only by the icon.
 */
function Notice({
  tone,
  children,
  action,
  className,
  role,
}: {
  tone: NoticeTone;
  children: ReactNode;
  action?: ReactNode;
  className?: string;
  role?: "alert" | "status";
}) {
  const palette = NOTICE_TONE[tone];
  return (
    <div
      className={cn(
        "vc-corner-smooth flex w-full items-start gap-[var(--vc-gap-8)] rounded-[var(--vc-radius-16)] p-[var(--vc-gap-16)] text-style-body-small text-[var(--vc-text-primary)]",
        palette.surface,
        className,
      )}
      role={role ?? (tone === "danger" ? "alert" : "status")}
    >
      <Icon className={cn("mt-[var(--vc-gap-2)] size-4", palette.icon)} name="info" />
      <div className="flex min-w-0 flex-1 flex-col gap-[var(--vc-gap-4)]">{children}</div>
      {action ? <div className="shrink-0">{action}</div> : null}
    </div>
  );
}

type PersistentMapState = {
  snapshot: MapSnapshot | null;
  loading: boolean;
  error: string;
  /** Neutral status such as a user-requested cancellation; not an error. */
  notice: string;
  treeJob: TreeJobStatus | null;
};

type PersistentMapController = PersistentMapState & {
  scanHome: () => Promise<void>;
  cancelTreeScan: () => Promise<void>;
};

/**
 * Map work belongs to AppShell rather than its route component: changing tabs
 * must neither discard an active backend job nor erase a completed snapshot.
 */
function usePersistentMap(preferences: AppPreferences, t: ReturnType<typeof useLocale>["t"]): PersistentMapController {
  const [snapshot, setSnapshot] = useState<MapSnapshot | null>(null);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState("");
  const [notice, setNotice] = useState("");
  const [treeJob, setTreeJob] = useState<TreeJobStatus | null>(null);
  const inFlight = useRef(false);
  const activeJobId = useRef<string | null>(null);
  const runToken = useRef(0);
  const cancellationRequested = useRef(new Set<string>());
  // Read through a ref so the callback identity does not change with every
  // completed snapshot and the cancellation copy reflects the current state.
  const hasSnapshot = useRef(false);
  hasSnapshot.current = snapshot !== null;

  useEffect(() => {
    let cancelled = false;
    const root = preferences.rememberLastMapFolder ? preferences.lastMapFolder : null;
    void api
      .cachedMapSnapshot(root)
      .catch(() => null)
      .then((cached) => {
        if (cancelled || !cached || inFlight.current || hasSnapshot.current) return;
        hasSnapshot.current = true;
        setSnapshot({ ...cached, root: normalizeMapTree(cached.root) });
      });
    return () => {
      cancelled = true;
    };
  }, [preferences.rememberLastMapFolder, preferences.lastMapFolder]);

  const scanHome = useCallback(async () => {
    // Claim the operation before the first await (including `homeDir`).
    if (inFlight.current) return;
    inFlight.current = true;
    const token = ++runToken.current;
    setError("");
    setNotice("");
    setLoading(true);
    try {
      const home = preferences.rememberLastMapFolder && preferences.lastMapFolder
        ? preferences.lastMapFolder
        : await api.homeDir();
      if (token !== runToken.current) return;
      const started = await api.startTreeScan(home, 6, 20 * 1024 * 1024);
      if (token !== runToken.current) return;
      activeJobId.current = started.id;
      setTreeJob(started);
      let job = started;
      while (job.phase === "running" || job.phase === "cancelling") {
        await new Promise((resolve) => window.setTimeout(resolve, 180));
        job = await api.treeJobStatus(started.id);
        if (token !== runToken.current) return;
        setTreeJob(job);
      }
      if (token !== runToken.current) return;
      if (job.phase === "cancelled" || cancellationRequested.current.has(started.id)) {
        setNotice(t(hasSnapshot.current ? "mapRefreshCancelled" : "mapInitialScanCancelled"));
        return;
      }
      if (job.phase !== "completed" || !job.snapshot) throw new Error(job.error ?? job.message);
      setSnapshot({ ...job.snapshot, root: normalizeMapTree(job.snapshot.root) });
    } catch (reason) {
      if (token === runToken.current) setError(String(reason));
    } finally {
      if (token === runToken.current) {
        if (activeJobId.current) cancellationRequested.current.delete(activeJobId.current);
        activeJobId.current = null;
        inFlight.current = false;
        setLoading(false);
        setTreeJob(null);
      }
    }
  }, [preferences.lastMapFolder, preferences.rememberLastMapFolder, t]);

  const cancelTreeScan = useCallback(async () => {
    const id = activeJobId.current;
    if (!id) return;
    try {
      const status = await api.cancelTreeScan(id);
      if (status.phase === "cancelling" || status.phase === "cancelled") {
        cancellationRequested.current.add(id);
      }
      if (activeJobId.current === id) setTreeJob(status);
    } catch (reason) {
      setError(String(reason));
      toast(String(reason), "danger");
    }
  }, []);

  return { snapshot, loading, error, notice, treeJob, scanHome, cancelTreeScan };
}


function PreflightStat({
  label,
  value,
  sublabel,
  valueClassName,
  isTextValue = false,
}: {
  label: string;
  value: string;
  sublabel?: string;
  valueClassName?: string;
  isTextValue?: boolean;
}) {
  return (
    <div className="vc-corner-smooth flex min-w-0 flex-col gap-[var(--vc-gap-4)] rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] px-[var(--vc-gap-16)] py-3">
      <dt className="truncate text-style-caption text-[var(--vc-text-secondary)]">{label}</dt>
      <dd
        className={cn(
          "truncate tabular-nums whitespace-nowrap tracking-[-0.02em] text-[var(--vc-text-primary)]",
          isTextValue ? "text-style-body-small font-medium" : "text-style-numeric-small",
          valueClassName,
        )}
        style={isTextValue ? { lineHeight: "1.3" } : undefined}
      >
        {value}
      </dd>
      {sublabel ? (
        <dd className="truncate text-style-caption text-[var(--vc-text-secondary)]">{sublabel}</dd>
      ) : null}
    </div>
  );
}

function PreflightDialog({
  preflight,
  cleaning,
  rechecking,
  excluding,
  isMac,
  onCancel,
  onConfirm,
  onExclude,
  onRecheck,
  onRevealCandidate,
  returnFocus,
}: {
  preflight: Preflight;
  cleaning: boolean;
  rechecking: boolean;
  excluding: boolean;
  isMac: boolean;
  onCancel: () => void;
  onConfirm: () => void;
  onExclude: (entry: Preflight["entries"][number]) => void;
  onRecheck: () => void;
  onRevealCandidate: (candidateId: string) => void;
  returnFocus: HTMLElement | null;
}) {
  const { t } = useLocale();
  const dialogRef = useRef<HTMLDivElement>(null);
  const returnFocusRef = useRef<HTMLElement | null>(returnFocus);
  const backdropMouseDown = useRef(false);
  const isBusy = cleaning || rechecking || excluding;
  const busyRef = useRef(isBusy);
  busyRef.current = isBusy;
  const onCancelRef = useRef(onCancel);
  onCancelRef.current = onCancel;

  const blockedEntries = useMemo(() => preflight.blocked_entries ?? [], [preflight.blocked_entries]);
  const { blocked, alreadyRemoved } = useMemo(
    () => splitAdmissions(blockedEntries),
    [blockedEntries],
  );
  const readyCount = preflight.entries.length;
  const readyTotal = preflight.total;
  const readyHasUnknown = preflight.entries.some((entry) => entry.size_known === false);
  const blockedCount = blocked.length;
  const blockedTotal = preflight.blocked_total ?? blocked.reduce((sum, item) => sum + (item.size ?? 0), 0);
  const blockedHasUnknown = blocked.some((item) => item.sizeKnown === false);
  const alreadyRemovedTotal = alreadyRemoved.reduce((sum, item) => sum + (item.size ?? 0), 0);
  const requestedCount = preflight.requested_count ?? (readyCount + blockedEntries.length);
  const requestedTotal = preflight.requested_total ?? (readyTotal + blockedEntries.reduce((sum, item) => sum + (item.size ?? 0), 0));
  const requestedHasUnknown = readyHasUnknown || blockedEntries.some((item) => item.sizeKnown === false);
  const canConfirm = readyCount > 0;
  const formattedReadyTotal = formatTotalSize(readyTotal, readyHasUnknown, t);

  const readyLabels = useMemo(
    () => disambiguateLabels(
      preflight.entries.map((entry) => ({
        id: entry.id,
        path: entry.path,
        label: formatEntryLabel(entry.path, t, { owner: entry.owner }),
      })),
    ),
    [preflight.entries, t],
  );
  const blockedLabels = useMemo(
    () => disambiguateLabels(
      blocked.map((entry) => ({
        id: entry.id,
        path: entry.path,
        label: formatEntryLabel(entry.path, t, { owner: entry.owner }),
      })),
    ),
    [blocked, t],
  );
  const alreadyRemovedLabels = useMemo(
    () => disambiguateLabels(
      alreadyRemoved.map((entry) => ({
        id: entry.id,
        path: entry.path,
        label: formatEntryLabel(entry.path, t, { owner: entry.owner }),
      })),
    ),
    [alreadyRemoved, t],
  );

  useEffect(() => {
    if (isBusy) dialogRef.current?.focus();
  }, [isBusy]);

  useEffect(() => {
    const dialog = dialogRef.current;
    const focusable = () => dialog
      ? [...dialog.querySelectorAll<HTMLElement>("button:not([disabled]), [href], input:not([disabled]), select:not([disabled]), textarea:not([disabled]), [tabindex]:not([tabindex='-1'])")]
        .filter((element) => !element.hasAttribute("hidden") && element.tabIndex >= 0)
      : [];
    const initial = dialog?.querySelector<HTMLElement>("[data-preflight-cancel]") ?? focusable()[0] ?? dialog;
    initial?.focus();
    const onKeyDown = (event: KeyboardEvent) => {
      if (event.key === "Escape") {
        if (event.defaultPrevented) return;
        event.preventDefault();
        if (!busyRef.current) onCancelRef.current();
        return;
      }
      if (event.key !== "Tab") return;
      const items = focusable();
      if (!items.length) {
        event.preventDefault();
        dialog?.focus();
        return;
      }
      const first = items[0];
      const last = items[items.length - 1];
      if (!dialog?.contains(document.activeElement)) {
        event.preventDefault();
        (event.shiftKey ? last : first).focus();
      } else if (event.shiftKey && document.activeElement === first) {
        event.preventDefault();
        last.focus();
      } else if (!event.shiftKey && document.activeElement === last) {
        event.preventDefault();
        first.focus();
      }
    };
    const onFocusIn = (event: FocusEvent) => {
      if (dialog && !dialog.contains(event.target as Node)) (focusable()[0] ?? dialog).focus();
    };
    document.addEventListener("keydown", onKeyDown);
    document.addEventListener("focusin", onFocusIn);
    return () => {
      document.removeEventListener("keydown", onKeyDown);
      document.removeEventListener("focusin", onFocusIn);
      window.requestAnimationFrame(() => {
        if (returnFocusRef.current?.isConnected) returnFocusRef.current.focus();
      });
    };
  }, []);

  const summaryLine = blockedCount > 0
    ? t("preflightSummaryWithBlocked", { allowed: readyCount, blocked: blockedCount, bytes: formattedReadyTotal })
    : alreadyRemoved.length > 0
      ? t("preflightRevalidateNote")
      : t("preflightSummary", { count: readyCount, bytes: formattedReadyTotal });

  return (
    <div
      aria-labelledby="preflight-title"
      aria-modal="true"
      className="fixed inset-0 z-50 flex items-center justify-center bg-[var(--vc-overlay)] p-[var(--vc-gap-24)]"
      onClick={(event) => {
        if (backdropMouseDown.current && event.target === event.currentTarget && !isBusy) {
          onCancel();
        }
        backdropMouseDown.current = false;
      }}
      onMouseDown={(event) => {
        backdropMouseDown.current = event.target === event.currentTarget;
      }}
      role="dialog"
    >
      <div
        ref={dialogRef}
        tabIndex={-1}
        className="vc-corner-smooth flex max-h-[calc(100vh-3rem)] w-full max-w-2xl flex-col overflow-hidden rounded-[var(--vc-radius-24)] bg-[var(--vc-surface-foreground)] shadow-[0_24px_64px_rgba(0,0,0,0.6)] outline-none"
      >
        <header className="flex shrink-0 flex-col gap-[var(--vc-gap-16)] p-[var(--vc-gap-24)] pb-[var(--vc-gap-16)]">
          <div className="flex items-start justify-between gap-[var(--vc-gap-16)]">
            <div className="flex min-w-0 items-start gap-[var(--vc-gap-16)]">
              <span className="vc-corner-smooth grid size-12 shrink-0 place-items-center rounded-[var(--vc-radius-16)] bg-[var(--vc-color-dark-aqua)] text-[var(--vc-color-aqua)]">
                <Icon className="size-6" name="clean" />
              </span>
              <div className="min-w-0">
                <h2 id="preflight-title" className="text-style-heading font-medium tracking-[-0.02em]" style={{ lineHeight: "1.2" }}>
                  {t("reviewScope")}
                </h2>
                <p className="mt-[var(--vc-gap-4)] text-style-caption text-[var(--vc-text-secondary)]">
                  {summaryLine}
                </p>
              </div>
            </div>
            <ButtonIcon
              disabled={isBusy}
              icon="x"
              label={t("close")}
              onClick={() => { if (!isBusy) onCancel(); }}
              size="small"
            />
          </div>

          <dl className="grid grid-cols-2 gap-[var(--vc-gap-8)] sm:grid-cols-[repeat(auto-fit,minmax(120px,1fr))]">
            <PreflightStat
              isTextValue={requestedHasUnknown && requestedTotal === 0}
              label={t("preflightStatSelected")}
              sublabel={t("preflightStatCount", { count: requestedCount })}
              value={formatTotalSize(requestedTotal, requestedHasUnknown, t)}
            />
            <PreflightStat
              isTextValue={readyHasUnknown && readyTotal === 0}
              label={t("preflightStatReady")}
              sublabel={t("preflightStatCount", { count: readyCount })}
              value={formattedReadyTotal}
              valueClassName="text-[var(--vc-color-aqua)]"
            />
            {blockedCount > 0 ? (
              <PreflightStat
                isTextValue={blockedHasUnknown && blockedTotal === 0}
                label={t("preflightStatBlocked")}
                sublabel={t("preflightStatCount", { count: blockedCount })}
                value={formatTotalSize(blockedTotal, blockedHasUnknown, t)}
                valueClassName="text-[var(--vc-warning)]"
              />
            ) : null}
            {alreadyRemoved.length > 0 ? (
              <PreflightStat
                isTextValue={alreadyRemovedTotal === 0}
                label={t("preflightStatAlreadyRemoved")}
                sublabel={alreadyRemovedTotal > 0 ? t("preflightStatCount", { count: alreadyRemoved.length }) : undefined}
                value={alreadyRemovedTotal > 0 ? human(alreadyRemovedTotal) : t("preflightStatCount", { count: alreadyRemoved.length })}
                valueClassName="text-[var(--vc-text-secondary)]"
              />
            ) : null}
          </dl>
        </header>

        <div className="flex min-h-0 flex-1 flex-col gap-[var(--vc-gap-16)] overflow-y-auto px-[var(--vc-gap-24)] pb-[var(--vc-gap-24)]">
          {preflight.requires_yellow_confirmation ? (
            <Notice tone="warning">
              <span>{t("preflightYellowBanner", { count: preflight.yellow_count })}</span>
            </Notice>
          ) : null}
          {preflight.running_apps.length > 0 && blockedCount === 0 ? (
            <Notice tone="warning">
              {t("runningAppsDetail", { apps: preflight.running_apps.join(", ") })}
            </Notice>
          ) : null}
          {blockedCount > 0 ? (
            <section
              aria-labelledby="preflight-blocked-title"
              className="vc-corner-smooth rounded-[var(--vc-radius-16)] bg-[var(--vc-warning-foreground)] p-[var(--vc-gap-16)]"
            >
              <h3 id="preflight-blocked-title" className="text-style-body-small font-medium tracking-[-0.02em]">
                {t("preflightBlockedTitle", { count: blockedCount })}
              </h3>
              <ul className="mt-[var(--vc-gap-16)] flex flex-col gap-[var(--vc-gap-16)]">
                {blocked.map((entry) => (
                  <AdmissionRow
                    admission={entry}
                    isMac={isMac}
                    key={entry.id}
                    label={blockedLabels.get(entry.id) ?? formatEntryLabel(entry.path, t, { owner: entry.owner })}
                    onReveal={() => onRevealCandidate(entry.id)}
                  />
                ))}
              </ul>
            </section>
          ) : null}
          {alreadyRemoved.length > 0 ? (
            <section
              aria-labelledby="preflight-already-removed-title"
              className="vc-corner-smooth rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-16)]"
            >
              <h3 id="preflight-already-removed-title" className="text-style-body-small font-medium tracking-[-0.02em] text-[var(--vc-text-primary)]">
                {t("preflightAlreadyRemovedTitle", { count: alreadyRemoved.length })}
              </h3>
              <p className="mt-[var(--vc-gap-4)] text-style-caption text-[var(--vc-text-secondary)]">
                {t("preflightAlreadyRemovedHint")}
              </p>
              <ul className="mt-[var(--vc-gap-8)] flex flex-col gap-[var(--vc-gap-8)]">
                {alreadyRemoved.map((entry) => (
                  <li className="flex min-w-0 items-center justify-between gap-[var(--vc-gap-8)]" data-reason-code={admissionReasonCode(entry)} key={entry.id}>
                    <PathLabel
                      className="text-style-body-small text-[var(--vc-text-secondary)]"
                      label={alreadyRemovedLabels.get(entry.id) ?? formatEntryLabel(entry.path, t, { owner: entry.owner })}
                      path={entry.path}
                      wrapperClassName="flex-1"
                    />
                    {entry.size != null && entry.size > 0 ? (
                      <span className="w-[104px] shrink-0 text-right text-style-caption tabular-nums whitespace-nowrap text-[var(--vc-text-secondary)]">
                        {formatTotalSize(entry.size, entry.sizeKnown === false, t)}
                      </span>
                    ) : null}
                  </li>
                ))}
              </ul>
            </section>
          ) : null}
          {!canConfirm ? (
            <p className="text-style-caption text-[var(--vc-text-secondary)]">{t("noSafeEntries")}</p>
          ) : null}
          {readyCount > 0 ? (
            <section aria-labelledby="preflight-ready-title" className="flex flex-col gap-[var(--vc-gap-8)]">
              <h3 id="preflight-ready-title" className="text-style-caption font-medium text-[var(--vc-text-secondary)]">
                {t("preflightReadyListTitle", { count: readyCount })}
              </h3>
              <ul className="flex flex-col gap-[var(--vc-gap-8)] text-style-caption">
                {preflight.entries.map((entry) => (
                  <li key={entry.id} className="vc-corner-smooth rounded-[var(--vc-radius-16)] bg-[var(--vc-surface-background)] p-[var(--vc-gap-16)]">
                    <div className="flex min-w-0 items-center justify-between gap-[var(--vc-gap-16)]">
                      <PathLabel
                        className="text-style-body-small font-medium text-[var(--vc-text-primary)]"
                        label={readyLabels.get(entry.id) ?? formatEntryLabel(entry.path, t, { owner: entry.owner })}
                        path={entry.path}
                        wrapperClassName="flex-1"
                      />
                      <span className="w-[104px] shrink-0 text-right text-style-caption tabular-nums whitespace-nowrap text-[var(--vc-text-primary)]">
                        {formatEntrySize(entry, t)}
                      </span>
                    </div>
                    {entry.scope ? (
                      <p className="mt-[var(--vc-gap-4)] text-[var(--vc-text-secondary)]">{entry.scope}</p>
                    ) : null}
                    {entry.restore ? (
                      <p className="mt-[var(--vc-gap-4)] text-[var(--vc-text-secondary)]">{t("restore", { value: entry.restore })}</p>
                    ) : null}
                    <button
                      className="vc-corner-smooth mt-[var(--vc-gap-8)] cursor-pointer rounded-[var(--vc-radius-4)] text-style-caption text-[var(--vc-text-secondary)] underline underline-offset-2 outline-none hover:text-[var(--vc-text-primary)] focus-visible:ring-2 focus-visible:ring-[var(--vc-focus-ring)] disabled:cursor-not-allowed disabled:opacity-45"
                      disabled={isBusy}
                      onClick={() => { if (!isBusy) onExclude(entry); }}
                      type="button"
                    >
                      {t("excludeFromCleanup")}
                    </button>
                  </li>
                ))}
              </ul>
            </section>
          ) : null}
        </div>

        <footer className="flex shrink-0 flex-wrap items-center justify-end gap-[var(--vc-gap-8)] border-t border-[var(--vc-surface-active)] px-[var(--vc-gap-24)] py-[var(--vc-gap-16)]">
          {blockedCount > 0 ? (
            <Button disabled={isBusy} icon={rechecking ? undefined : "refresh"} onClick={onRecheck} variant="gray">
              {rechecking ? <OrbitingCircles size={16} /> : null}
              {rechecking ? t("rechecking") : t("recheck")}
            </Button>
          ) : null}
          <Button data-preflight-cancel disabled={isBusy} onClick={() => { if (!isBusy) onCancel(); }} variant="gray">
            {canConfirm ? t("cancel") : t("doNotClean")}
          </Button>
          <Button disabled={isBusy || !canConfirm} icon={cleaning ? undefined : "delete"} onClick={onConfirm} variant="destructive">
            {cleaning ? <OrbitingCircles size={16} /> : null}
            {cleaning ? t("cleaning") : canConfirm ? t("confirmCleanWithSize", { bytes: formattedReadyTotal }) : t("confirmClean")}
          </Button>
        </footer>
      </div>
    </div>
  );
}
