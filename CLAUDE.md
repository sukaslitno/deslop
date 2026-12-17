# Claude Code — Deslop

Следуй правилам из [AGENTS.md](./AGENTS.md).

Ключевое правило для локальных сборок macOS: при тестировании новой версии всегда закрывай запущенный `Deslop`, удаляй предыдущие копии `Deslop.app` (`/Applications`, `~/Applications`, старые `.dmg`/`.app`), накатывай свежий бандл в `/Applications/Deslop.app` через `ditto`, а затем сразу снимай с регистрации (`lsregister -u`) и удаляй дубль из `app/src-tauri/target/**/bundle/macos/Deslop.app`, чтобы в системе оставалась ровно одна копия.

Трекер задач — **Linear** (`DESLOP`). В `krivo` ничего не писать.
