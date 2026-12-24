# slovobot-pro

Telegram-бот для групповых чатов. Хранит статистику, делает цитаты и вечерние сводки, ведет игры дня и открывает Mini App.

Стек проекта включает Rust edition 2024, PostgreSQL 19, `teloxide` 0.17, `tg-raw` v0.4.0 и Axum 0.8 для Mini App. Аллокатор `mimalloc`, образ рантайма `Distroless static-debian13`.

## Карта проекта

- `src/bot/telegram/` содержит обвязку Telegram API.
- `src/bot/handlers/commands/` содержит обработчики команд.
- `src/bot/quote_handler/` отвечает за обработку запросов на цитаты.
- `src/db/` содержит запросы и слой хранения PostgreSQL, `migrations/` содержит миграции.
- `src/features/` содержит логику функций бота, `src/render/` отвечает за рендер.
- `src/webapp/` содержит Mini App, `src/observability/` отвечает за метрики и трассировку.
- `tests/telegram_e2e/` содержит сквозные проверки Telegram-сценариев.
- `deploy/monitoring/` содержит конфигурацию мониторинга, `site/` содержит лендинг.

## Локальные проверки

- Форматирование `cargo fmt --all -- --check`
- Clippy со всеми фичами `cargo clippy --all-targets --all-features -- -D warnings`
- Матрица feature-флагов (`--no-default-features` и отдельные наборы `stats,reputation`, `daily`, `quotes`, `fun`, `challenges`, `miniapp`)
- Библиотечные тесты без сетевой загрузки Twemoji `TWEMOJI_OFFLINE=1 cargo test --lib`
- Проверка лендинга `python3 scripts/build-site.py --check`
- Поиск потенциальных секретов в репозитории `make secrets`

## Инварианты

- Секреты не попадают в Git и логи.
- Проверки прав работают по принципу fail-closed. Ошибка `getChatMember` не дает доступ и не кэшируется.
- В `src/` не используется `std::env::temp_dir()`.
- Деплой только через `deploy.yml` с обязательным гейтом окружения `production`.
- В текстах используй «е» и «Е» без точек и кавычки «». Не ставь длинное тире, двойной дефис в прозе и `U+202F`.

## Текущее состояние

Релиз v1.12.0 выпущен 2026-12-24. В него вошли явная запись в игры дня, превью стикеров и GIF в `/q`, публичные фото и Premium-статусы, исправления Mini App, миграция `0032`, оптимизации обработки команд и метрика `slovobot_command_e2e_duration_ms`. Обвязка Telegram, обработчики команд и сквозные тесты разнесены по `src/bot/telegram/`, `src/bot/handlers/commands/` и `tests/telegram_e2e/`.

## Планы на v1.13+

Широкий UX-аудит по всему боту, чатовые ачивки, визуальный редактор словарей категорий слов и новые режимы Mini App с интерактивными демо на лендинге.
