export type BlockerHintKey =
  | "blockerHintMenuBar"
  | "blockerHintCli"
  | "blockerHintBrowser"
  | "blockerHintApp";

const BUSY_REASON_CODES = new Set([
  "owner_running",
  "singleton_lock_live",
  "sqlite_in_use",
]);

const MENU_BAR_APPS = new Set([
  "google drive",
  "dropbox",
  "onedrive",
  "raycast",
  "docker",
  "orbstack",
  "colima",
]);

const CLI_TOOLS = new Set([
  "uv",
  "playwright",
  "cargo",
  "pnpm",
  "npm",
  "yarn",
  "pip",
  "go",
  "rustup",
  "gradle",
  "package tools",
  "developer tools",
  "codex cli",
  "claude code",
  "pytorch",
  "prisma",
  "puppeteer",
  "whisper",
  "bun",
  "homebrew",
  "ruff",
  "mypy",
  "typescript",
  "vite",
  "eslint",
  "cocoapods",
  "poetry",
  "swiftpm",
  "node",
  "python",
  "deno",
]);

const CLI_TOOL_DETAIL_PATTERN =
  /\b(?:package tools|developer tools|codex cli|claude code|playwright|puppeteer|typescript|cocoapods|homebrew|pytorch|whisper|swiftpm|rustup|gradle|prisma|eslint|poetry|python|cargo|pnpm|yarn|ruff|mypy|vite|node|deno|npm|pip|bun|uv|go)\b/;

const BROWSERS = new Set([
  "safari",
  "arc",
  "dia",
  "google chrome",
  "google chrome beta",
  "google chrome canary",
  "google chrome dev",
  "brave browser",
  "brave browser beta",
  "brave browser nightly",
  "microsoft edge",
  "microsoft edge beta",
  "microsoft edge canary",
  "microsoft edge dev",
  "chromium",
  "vivaldi",
  "opera",
  "firefox",
  "zen",
  "orion",
]);

export function blockerHintKey(
  owner: string | null | undefined,
  reasonCode: string | null | undefined,
  detail?: string | null,
): BlockerHintKey | null {
  const code = (reasonCode ?? "").trim();
  if (!BUSY_REASON_CODES.has(code)) return null;

  const normalizedOwner = (owner ?? "").trim().toLowerCase();
  if (MENU_BAR_APPS.has(normalizedOwner)) return "blockerHintMenuBar";
  if (CLI_TOOLS.has(normalizedOwner)) return "blockerHintCli";
  if (BROWSERS.has(normalizedOwner)) return "blockerHintBrowser";

  const normalizedDetail = (detail ?? "").trim().toLowerCase();
  if (normalizedDetail && CLI_TOOL_DETAIL_PATTERN.test(normalizedDetail)) {
    return "blockerHintCli";
  }

  return "blockerHintApp";
}

function extractTrailingParen(text: string): string | null {
  if (!text.endsWith(")")) return null;
  let depth = 0;
  for (let index = text.length - 1; index >= 0; index -= 1) {
    const char = text[index];
    if (char === ")") {
      depth += 1;
    } else if (char === "(") {
      depth -= 1;
      if (depth === 0) {
        return text.slice(index + 1, -1);
      }
    }
  }
  return null;
}

function splitTopLevelCommas(text: string): string[] {
  const parts: string[] = [];
  let depth = 0;
  let start = 0;
  for (let index = 0; index < text.length; index += 1) {
    const char = text[index];
    if (char === "(") {
      depth += 1;
    } else if (char === ")" && depth > 0) {
      depth -= 1;
    } else if (char === "," && depth === 0) {
      parts.push(text.slice(start, index));
      start = index + 1;
    }
  }
  parts.push(text.slice(start));
  return parts;
}

const PREFIX_PATTERN = /\b(?:held by|open by|processes:)\s*/gi;

export function parseBlockerProcesses(
  detail: string | null | undefined,
  reasonCode?: string | null,
): string[] {
  const trimmed = (detail ?? "").trim();
  if (!trimmed) return [];

  let rawList: string | null = null;
  let lastEnd = -1;
  for (const match of trimmed.matchAll(PREFIX_PATTERN)) {
    lastEnd = (match.index ?? 0) + match[0].length;
  }
  if (lastEnd >= 0) {
    rawList = trimmed.slice(lastEnd).replace(/[.]+$/, "");
  } else if ((reasonCode ?? "").trim() === "sqlite_in_use") {
    if (/^SQLite database in\b/i.test(trimmed)) return [];
    // Rust emits `sqlite_in_use` details as a bare comma-separated list of
    // holder process names (which may themselves end in `(Renderer)` etc.).
    rawList = trimmed.replace(/[.]+$/, "");
  } else {
    rawList = extractTrailingParen(trimmed);
  }
  if (rawList === null) return [];

  const seen = new Set<string>();
  const processes: string[] = [];
  for (const part of splitTopLevelCommas(rawList)) {
    const name = part.trim();
    if (!name || seen.has(name)) continue;
    seen.add(name);
    processes.push(name);
  }
  return processes;
}

export function formatProcessPreview(
  processes: readonly string[],
  limit = 3,
): { visible: string[]; hiddenCount: number } {
  const safeLimit = Math.max(0, Math.floor(limit));
  const visible = processes.slice(0, safeLimit);
  return {
    visible,
    hiddenCount: Math.max(0, processes.length - visible.length),
  };
}

export function isAlreadyRemovedCode(code: string | null | undefined): boolean {
  return (code ?? "").trim() === "not_found";
}

export function splitAdmissions<T extends { reasonCode?: string; reason_code?: string }>(
  admissions: readonly T[],
): { blocked: T[]; alreadyRemoved: T[] } {
  const blocked: T[] = [];
  const alreadyRemoved: T[] = [];
  for (const admission of admissions) {
    const code = admission.reasonCode?.trim() || admission.reason_code?.trim();
    if (isAlreadyRemovedCode(code)) {
      alreadyRemoved.push(admission);
    } else {
      blocked.push(admission);
    }
  }
  return { blocked, alreadyRemoved };
}

const RAW_OS_DETAIL_PATTERN = /os error \d+|metadata failed:|no such file or directory/i;

export function isRawOsDetail(detail: string | null | undefined): boolean {
  return RAW_OS_DETAIL_PATTERN.test(detail ?? "");
}
