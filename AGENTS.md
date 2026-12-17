# Правила проекта Deslop

## Локальные сборки и установка на macOS

На машине разработчика всегда должна оставаться **ровно одна** копия приложения — `/Applications/Deslop.app`. Когда собираем и тестируем новую версию, старые копии сносим сразу и накатываем свежую поверх:

1. **Закрыть запущенный процесс:**
   ```sh
   pkill -ix deslop || true
   ```
2. **Освободить место (если мало свободного места на диске):** перед релизной сборкой удалить `app/src-tauri/target/debug`.
3. **Собрать бандл:**
   ```sh
   cd app
   DESLOP_BUILD="$(git rev-parse --short HEAD)-local" \
     pnpm tauri build --bundles app --target aarch64-apple-darwin -- --locked
   ```
   (для Intel — `--target x86_64-apple-darwin`).
4. **Проверить собранный бандл до замены:** `codesign --verify --deep --strict <SRC>`.
5. **Снести старые копии и установить свежую:**
   ```sh
   LSR="/System/Library/Frameworks/CoreServices.framework/Frameworks/LaunchServices.framework/Support/lsregister"
   SRC="app/src-tauri/target/aarch64-apple-darwin/release/bundle/macos/Deslop.app"
   DST="/Applications/Deslop.app"

   "$LSR" -u "$HOME/Applications/Deslop.app" 2>/dev/null || true
   rm -rf "$HOME/Applications/Deslop.app"
   rm -rf "$DST"
   ditto "$SRC" "$DST"

   # Удалить дубль из target/ и снять его с регистрации, чтобы Spotlight,
   # LaunchServices и «Доступ ко всему диску» не показывали два Deslop.app.
   "$LSR" -u "$SRC" 2>/dev/null || true
   rm -rf "$SRC"

   "$LSR" -f "$DST"
   codesign --verify --deep --strict "$DST"
   ```
6. **Не трогать пользовательские данные** в `~/Library/Application Support/Deslop` (настройки, исключения, `runs/`) без явного запроса пользователя.
7. **Не накапливать старые установщики:** после установки/теста не оставлять лишние `Deslop*.app` и `Deslop*.dmg` в `~/Applications`, `~/Downloads`, `/tmp` и `target/**/bundle/`.

> Примечание: локальные сборки подписываются ad-hoc (`-`). После переустановки меняется CDHash, поэтому macOS может один раз попросить подтвердить запуск («Открыть всё равно») и заново выдать **Доступ ко всему диску**.

## Сборка и зависимости

- `Cargo.toml` использует vendored-крейт `app/vendor/time` (обход `E0119` на Rust 1.88 / `tauri-utils`). Не обновлять и не менять `Cargo.lock` без явной необходимости; все команды `cargo` и `tauri build` запускать с `--locked`.
- Не коммитить и не пушить в GitHub без явного запроса пользователя.
- Перед сдачей изменений запускать профильные проверки: `cargo fmt --check`, `cargo clippy --locked --lib --tests -- -D warnings`, `cargo test --locked --lib`, `pnpm --dir app typecheck`, `pnpm --dir app test:state`, `pnpm --dir app build` (и `pnpm --dir app test:ui`, если доступен Chromium).

## Трекер задач

- Задачи по этому проекту ведутся в **Linear** (проект `Deslop`, команда `DESLOP`).
- В `krivo` по этому проекту ничего не писать.
