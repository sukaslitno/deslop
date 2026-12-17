const KNOWN_APPLICATIONS: ReadonlyArray<readonly [string, readonly string[]]> = [
  ["Figma", ["figma", "com.figma.desktop", "com.figma.desktop.shipit"]],
  ["Slack", ["slack", "com.tinyspeck.slackmacgap"]],
  // Match Dia before Arc: both live under `company.thebrowser.*`.
  ["Dia", ["dia", "company.thebrowser.dia", "company.thebrowser.dia.helper"]],
  ["Arc", ["arc", "company.thebrowser.browser"]],
  ["Claude", ["claude", "com.anthropic.claudefordesktop"]],
  ["Codex", ["codex", "com.openai.codex"]],
  ["ChatGPT", ["chatgpt", "com.openai.chat"]],
  ["Lark", ["lark", "larkinternational"]],
  ["Telegram", ["telegram", "telegram desktop", "ru.keepcoder.telegram", "6n38vws5bx.ru.keepcoder.telegram"]],
  ["Google Drive", ["com.google.googledrive", "drivefs"]],
  ["Notion", ["notion", "notion.id"]],
  ["Obsidian", ["obsidian", "md.obsidian"]],
  ["Discord", ["discord"]],
  ["Zoom", ["us.zoom.xos"]],
  ["Spotify", ["spotify", "com.spotify.client"]],
  ["Linear", ["linear", "com.linear"]],
  ["Raycast", ["com.raycast.macos"]],
  ["Steam", ["steam"]],
  ["Microsoft Teams", ["com.microsoft.teams2", "ubf8t346g9.com.microsoft.teams"]],
  ["Adobe", ["adobe"]],
  ["Dropbox", ["com.getdropbox.dropbox"]],
  ["OneDrive", ["com.microsoft.onedrive"]],
  ["Safari", ["com.apple.safari"]],
  ["Google Chrome", ["com.google.chrome"]],
];

const GENERIC_OWNERS = new Set([
  "application",
  "browser",
  "developer data",
  "package tools",
  "developer tools",
  "editor",
  "local models",
]);

/**
 * Group an app-cache candidate only by known application path components below
 * the user's Library, never by an arbitrary account name or parent directory.
 */
export function appCacheName(path: string, fallback: string) {
  const components = path
    .replace(/^\\\\\?\\/, "")
    .split(/[\\/]+/)
    .filter(Boolean)
    .map((component) => component.toLowerCase());
  const searchStart =
    components[0] === "users" && components.length > 2
      ? 2
      : components[1] === "users" && /^[a-z]:$/.test(components[0] ?? "") && components.length > 3
        ? 3
        : 0;
  const library = components.indexOf("library", searchStart);
  const platformRoot = library >= 0 ? library : components.indexOf("appdata", searchStart);
  const appComponents = platformRoot >= 0 ? components.slice(platformRoot + 1) : [];
  for (const [name, identifiers] of KNOWN_APPLICATIONS) {
    if (appComponents.some((component) => identifiers.includes(component))) return name;
  }
  return fallback;
}

export function resolveAppGroupName(path: string, fallback: string, owner?: string | null): string {
  const trimmed = owner?.trim() ?? "";
  if (trimmed && !GENERIC_OWNERS.has(trimmed.toLowerCase())) {
    return trimmed;
  }
  return appCacheName(path, fallback);
}
