import { appCacheName } from "./app-cache-name.js";

export type RestoreMessageKey =
  | "restoreAppRecreate"
  | "restoreAppRecreateNamed"
  | "restoreBrowserRecreate"
  | "restoreBrowserRecreateNamed"
  | "restoreToolRebuild"
  | "restoreToolRebuildNamed"
  | "restoreCodex"
  | "restoreHf"
  | "restoreXcodeDerived"
  | "restoreXcodeDevice"
  | "restoreXcodeSim"
  | "restoreXcodePreview"
  | "restoreXcodeCoreDevice"
  | "restoreBrowserModels"
  | "restoreSafari"
  | "restoreAdobe"
  | "restoreSyncClient"
  | "restoreTelegram"
  | "restoreSteam"
  | "restoreSpotify"
  | "restorePnpm"
  | "restoreCargo"
  | "restoreRustup"
  | "restoreGo"
  | "restoreGradle"
  | "restoreToolAssets"
  | "restorePasteboard"
  | "restoreCrashReports"
  | "restorePlaywright"
  | "restoreJetbrains"
  | "restorePackageTool"
  | "restoreProjectNode"
  | "restoreProjectCargo"
  | "restoreProjectNext"
  | "restoreManual"
  | "restoreManualModels";

interface RestoreMapping {
  kind: "project" | "other";
  key: RestoreMessageKey;
  namedKey?: RestoreMessageKey;
}

const RESTORE_MAPPINGS: Record<string, RestoreMapping> = {
  "Run your package install command in this project.": {
    kind: "project",
    key: "restoreProjectNode",
  },
  "Run cargo build in this project.": {
    kind: "project",
    key: "restoreProjectCargo",
  },
  "Run the project's Next.js build command.": {
    kind: "project",
    key: "restoreProjectNext",
  },
  "Open the owning application after cleanup; it may recreate cache data.": {
    kind: "other",
    key: "restoreAppRecreate",
    namedKey: "restoreAppRecreateNamed",
  },
  "Reopen the browser; it recreates its caches while you browse.": {
    kind: "other",
    key: "restoreBrowserRecreate",
    namedKey: "restoreBrowserRecreateNamed",
  },
  "The tool rebuilds its cache on the next run.": {
    kind: "other",
    key: "restoreToolRebuild",
    namedKey: "restoreToolRebuildNamed",
  },
  "Run Codex again to download required runtimes.": {
    kind: "other",
    key: "restoreCodex",
  },
  "Re-run the model or dataset download.": {
    kind: "other",
    key: "restoreHf",
  },
  "Xcode rebuilds derived data on next build": {
    kind: "other",
    key: "restoreXcodeDerived",
  },
  "Reconnect the device; Xcode downloads the symbols again.": {
    kind: "other",
    key: "restoreXcodeDevice",
  },
  "Recreate needed simulators in Xcode → Devices and Simulators.": {
    kind: "other",
    key: "restoreXcodeSim",
  },
  "Open a SwiftUI preview in Xcode to recreate its simulator.": {
    kind: "other",
    key: "restoreXcodePreview",
  },
  "Reconnect the device in Xcode to rebuild CoreDevice caches.": {
    kind: "other",
    key: "restoreXcodeCoreDevice",
  },
  "The browser downloads the models again on demand.": {
    kind: "other",
    key: "restoreBrowserModels",
  },
  "Safari rebuilds its cache while you browse.": {
    kind: "other",
    key: "restoreSafari",
  },
  "Adobe apps rebuild the media cache on next open; large projects take time.": {
    kind: "other",
    key: "restoreAdobe",
  },
  "Open the sync client; it rebuilds its cache.": {
    kind: "other",
    key: "restoreSyncClient",
  },
  "Open Telegram; cloud media is downloaded again as you view chats.": {
    kind: "other",
    key: "restoreTelegram",
  },
  "Launch Steam; missing shader caches are downloaded or compiled again.": {
    kind: "other",
    key: "restoreSteam",
  },
  "Open Spotify to re-download any offline playlists.": {
    kind: "other",
    key: "restoreSpotify",
  },
  "Run pnpm install in a project to repopulate needed packages.": {
    kind: "other",
    key: "restorePnpm",
  },
  "Run cargo build; crates are downloaded again.": {
    kind: "other",
    key: "restoreCargo",
  },
  "Run rustup update if you need to resume an interrupted install.": {
    kind: "other",
    key: "restoreRustup",
  },
  "Run go mod download or go build to restore modules.": {
    kind: "other",
    key: "restoreGo",
  },
  "Run your Gradle build; it repopulates the cache.": {
    kind: "other",
    key: "restoreGradle",
  },
  "Run the tool again to re-download its cached assets.": {
    kind: "other",
    key: "restoreToolAssets",
  },
  "macOS recreates the shared pasteboard automatically when you copy again.": {
    kind: "other",
    key: "restorePasteboard",
  },
  "New crash reports are written automatically when an app crashes.": {
    kind: "other",
    key: "restoreCrashReports",
  },
  "npx playwright install": {
    kind: "other",
    key: "restorePlaywright",
  },
  "Reopen the JetBrains IDE; it rebuilds its indexes.": {
    kind: "other",
    key: "restoreJetbrains",
  },
  "Run the package tool again to download any pruned data.": {
    kind: "other",
    key: "restorePackageTool",
  },
  "Review and remove them yourself in Finder or the owning application.": {
    kind: "other",
    key: "restoreManual",
  },
  "Remove models yourself with the owning app (for example `ollama rm`).": {
    kind: "other",
    key: "restoreManualModels",
  },
};

const GENERIC_RESTORE_OWNERS = new Set([
  "application",
  "browser",
  "package tools",
  "developer tools",
  "macos",
]);

export interface RestoreGroup {
  id: string;
  kind: "project" | "other";
  key: RestoreMessageKey | null;
  rawText: string;
  owners: string[];
  count: number;
  paths: string[];
}

interface MutableRestoreGroup {
  id: string;
  kind: "project" | "other";
  key: RestoreMessageKey | null;
  namedKey?: RestoreMessageKey;
  rawText: string;
  ownerSet: Set<string>;
  pathSet: Set<string>;
  paths: string[];
}

function resolveRestoreOwner(
  path: string,
  pathToOwner?: ReadonlyMap<string, string>,
): string | null {
  const mapped = pathToOwner?.get(path)?.trim() ?? "";
  if (mapped && !GENERIC_RESTORE_OWNERS.has(mapped.toLowerCase())) {
    return mapped;
  }
  const inferred = appCacheName(path, "").trim();
  if (inferred && !GENERIC_RESTORE_OWNERS.has(inferred.toLowerCase())) {
    return inferred;
  }
  return null;
}

function finalizeGroup(group: MutableRestoreGroup): RestoreGroup {
  const owners = Array.from(group.ownerSet).sort((a, b) =>
    a.localeCompare(b, "en", { sensitivity: "base" }),
  );
  const key = group.namedKey && owners.length > 0 ? group.namedKey : group.key;
  return {
    id: group.id,
    kind: group.kind,
    key,
    rawText: group.rawText,
    owners,
    count: group.paths.length,
    paths: group.paths,
  };
}

export function groupRestoreInstructions(
  reinstall: readonly (readonly [string, string])[],
  pathToOwner?: ReadonlyMap<string, string>,
): { project: RestoreGroup[]; other: RestoreGroup[]; totalCount: number } {
  const projectGroups = new Map<string, MutableRestoreGroup>();
  const otherGroups = new Map<string, MutableRestoreGroup>();

  for (const [path, instruction] of reinstall) {
    const rawText = instruction.trim();
    const mapping = RESTORE_MAPPINGS[rawText];
    const kind: "project" | "other" = mapping?.kind ?? "other";
    const key = mapping?.key ?? null;
    const owner = resolveRestoreOwner(path, pathToOwner);

    const targetMap = kind === "project" ? projectGroups : otherGroups;
    const groupId =
      kind === "project"
        ? `project:${path}:${key ?? rawText}`
        : key
          ? `other:${key}`
          : `other:raw:${rawText}`;

    let group = targetMap.get(groupId);
    if (!group) {
      group = {
        id: groupId,
        kind,
        key,
        namedKey: mapping?.namedKey,
        rawText,
        ownerSet: new Set(),
        pathSet: new Set(),
        paths: [],
      };
      targetMap.set(groupId, group);
    }

    if (owner) {
      group.ownerSet.add(owner);
    }
    if (!group.pathSet.has(path)) {
      group.pathSet.add(path);
      group.paths.push(path);
    }
  }

  const project = Array.from(projectGroups.values(), finalizeGroup);
  const other = Array.from(otherGroups.values(), finalizeGroup);
  return {
    project,
    other,
    totalCount: project.length + other.length,
  };
}
