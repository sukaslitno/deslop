import assert from "node:assert/strict";
import test from "node:test";
import { resolve } from "node:path";
import { pathToFileURL } from "node:url";

const output = process.env.DESLOP_APP_CACHE_TEST_OUTPUT;
if (!output) throw new Error("DESLOP_APP_CACHE_TEST_OUTPUT is required");
const { appCacheName, resolveAppGroupName } = await import(pathToFileURL(resolve(output, "app-cache-name.js")).href);

test("application names come from known Library cache components, never account names", () => {
  assert.equal(appCacheName("/Users/marcus/Library/Caches/com.openai.chat", "Other application"), "ChatGPT");
  assert.equal(appCacheName("/Users/marcus/Library/Caches/com.figma.Desktop.ShipIt", "Other application"), "Figma");
  assert.equal(appCacheName("/Users/marcus/Library/Caches/company.thebrowser.dia", "Other application"), "Dia");
  assert.equal(appCacheName("/Users/marcus/Library/Caches/company.thebrowser.Browser", "Other application"), "Arc");
  assert.equal(appCacheName("/Users/marcus/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/appstore/account-1/postbox/media", "Other application"), "Telegram");
  assert.equal(appCacheName("/Users/marcus/Library/Application Support/Google/DriveFS/Logs", "Other application"), "Google Drive");
  assert.equal(appCacheName("C:\\Users\\marcus\\AppData\\Roaming\\Slack\\Cache", "Other application"), "Slack");
  assert.equal(appCacheName("/Users/clark/Library/Caches/unlisted-app", "Other application"), "Other application");
  assert.equal(appCacheName("C:\\Users\\lark\\Library\\Caches\\unlisted-app", "Другое приложение"), "Другое приложение");
});

test("sandboxed containers and group containers resolve via the user Library, not nested Data/Library or username", () => {
  assert.equal(appCacheName("/Users/alice/Library/Containers/ru.keepcoder.Telegram/Data/Library/Caches", "Other application"), "Telegram");
  assert.equal(appCacheName("/Users/alice/Library/Group Containers/6N38VWS5BX.ru.keepcoder.Telegram/Library/Caches", "Other application"), "Telegram");
  assert.equal(appCacheName("/Users/alice/Library/Containers/com.microsoft.teams2/Data/Library/Caches", "Other application"), "Microsoft Teams");
  assert.equal(appCacheName("/Users/alice/Library/Group Containers/UBF8T346G9.com.microsoft.teams/Library/Caches", "Other application"), "Microsoft Teams");
  assert.equal(appCacheName("/Users/library/Library/Containers/ru.keepcoder.Telegram/Data/Library/Caches", "Other application"), "Telegram");
  assert.equal(appCacheName("/Users/telegram/Library/Caches/com.unknown.app", "Other application"), "Other application");
  assert.equal(appCacheName("C:\\Users\\library\\AppData\\Roaming\\Slack\\Cache", "Other application"), "Slack");
  assert.equal(appCacheName("\\\\?\\C:\\Users\\library\\AppData\\Roaming\\Slack\\Cache", "Other application"), "Slack");
  assert.equal(appCacheName("/Users/alice/Library/Caches/com.apple.Safari", "Other application"), "Safari");
  assert.equal(appCacheName("/Users/alice/Library/Caches/com.google.Chrome", "Other application"), "Google Chrome");
});

test("resolveAppGroupName prefers explicit owner and ignores generic placeholders", () => {
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Linear"), "Linear");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.openai.chat", "Other", "  Custom App  "), "Custom App");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.openai.chat", "Other", "Application"), "ChatGPT");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "application"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Browser"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Developer data"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Package tools"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Developer tools"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Editor"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.unknown.app", "Other", "Local models"), "Other");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.openai.chat", "Other", "   "), "ChatGPT");
  assert.equal(resolveAppGroupName("/Users/alice/Library/Caches/com.openai.chat", "Other", null), "ChatGPT");
});
