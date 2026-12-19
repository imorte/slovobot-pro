# Мониторинг slovobot-pro (Zabbix + Grafana + Loki + Tempo)

Готовый комплект для подключения `slovobot-pro` к стеку наблюдаемости:

- `slovobot-metrics.py`: скрипт-экспортер для `zabbix_agent2` (`UserParameter=fleet.slovobot.exporter,/usr/bin/python3 /opt/fleet-telemetry/slovobot-metrics.py`). Опрашивает локальные `http://127.0.0.1:9095/readyz` и `/metrics` со строгим allowlist (`slovobot_*` и `bot_*`).
- `setup-grafana-ro.sql`: идемпотентный скрипт создания read-only роли `grafana_ro` (`CONNECTION LIMIT 3`, `statement_timeout = 5s`, `default_transaction_read_only = on`) с доступом строго к схеме `analytics` (без доступа к сырым текстам `public.messages`).
- `grafana-slovobot-dashboard.json`: базовый операционный дашборд Grafana (Zabbix + Tempo + Loki).
- `grafana-slovobot-product-dashboard.json`: продуктовый дашборд (PostgreSQL `grafana_ro` + Zabbix, 0 PromQL): активные/спящие чаты, DAU, топ участников за 7 дней, adoption модулей, использование фич, телеметрия `/ia` и запуски ИИ-саммари дня.
- `grafana-slovobot-performance-dashboard.json`: дашборд производительности и надежности (Zabbix + Tempo TraceQL + Loki LogQL + PostgreSQL `analytics.slow_queries_v`, 0 PromQL): OAuth TTL/статус, Telegram 429, пул БД и очередь, медленные операции >2 с, p50/p95/p99 спанов Tempo и топ медленных SQL.

## Новые метрики для Zabbix dependent items (без бакетов гистограмм)

- `slovobot_ai_requests_total{provider="openai|zai|gemini|custom",result="ok|error|ratelimit|timeout"}` (counter, Change per second)
- `slovobot_ai_tokens_total{provider="openai|zai|gemini|custom",dir="in|out"}` (counter, Change per second)
- `slovobot_ai_feature_runs_total{feature="ia|summary",outcome="ok|fallback|quota|error"}` (counter, раздельно по `/ia` и ИИ-саммари: успех, фолбэк, попадание в квоту, ошибка)
- `slovobot_ai_oauth_ok` (gauge: `1` OK / `0` требуется перелогин или ошибка)
- `slovobot_ai_oauth_expires_in_seconds` (gauge)
- `slovobot_summary_last_run_timestamp_seconds` (gauge, триггер при `now() - last > 93600`)
- `slovobot_summary_last_status` (gauge: `0` primary OK, `1` Z.AI fallback, `2` local fallback/quota, `3` fail)
- `slovobot_handler_duration_ms_sum{op="update|command|ia|summary|db"}` / `_count` (calculated avg: `change(sum)/change(count)`)
- `slovobot_handler_slow_total{op="update|command|ia|summary|db"}` (counter, операции >2 с)
- `slovobot_ai_request_duration_ms{provider="openai|zai|gemini|custom"}` (histogram, латентность AI-вызовов в мс)
- `slovobot_job_last_success_timestamp_seconds{job="cleanup|daily_summary|weekly_digest|daily_games|weekly_mat_quiz"}` (gauge, свежесть фоновых джоб)
- `slovobot_runtime_tick_lag_ms` (histogram, джиттер планировщика Tokio на тике 250 мс)
- `slovobot_db_pool_max` (gauge, потолок пула PostgreSQL для расчета saturation `in_use / max`)
- `slovobot_ai_oauth_expiry_timestamp_seconds` (gauge, абсолютный unix-timestamp истечения OAuth access-токена)

## Подключение PostgreSQL `grafana_ro` в Grafana

```bash
psql "$DATABASE_URL" -v grafana_ro_password='<strong-password>' -f deploy/monitoring/setup-grafana-ro.sql
```

После этого добавьте в Grafana датасорс PostgreSQL от имени `grafana_ro` (`sslmode=require`) и импортируйте `grafana-slovobot-product-dashboard.json` и `grafana-slovobot-performance-dashboard.json`.

## Быстрый старт

1. Включите в `.env` бота сервер метрик (`METRICS_BIND=127.0.0.1:9095`) и при необходимости экспорт трассировок (`OTEL_EXPORTER_OTLP_ENDPOINT=http://<alloy-host>:4318` или `OTEL_EXPORTER_OTLP_TRACES_ENDPOINT=http://<alloy-host>:4318/v1/traces`; заголовки авторизации при необходимости через `OTEL_EXPORTER_OTLP_HEADERS`).
2. Разместите `slovobot-metrics.py` на хосте бота (`chmod 0755`) и добавьте `UserParameter` в `/etc/zabbix/zabbix_agent2.d/slovobot.conf`:
   ```ini
   UserParameter=fleet.slovobot.exporter,/usr/bin/python3 /opt/fleet-telemetry/slovobot-metrics.py
   ```
3. Создайте в Zabbix master item `fleet.slovobot.exporter` (Zabbix agent active, Text, `60s`, history `2d`) и dependent items по шаблону Prometheus pattern (для gauge: `Prometheus pattern`, для counter: `Prometheus pattern` -> `Change per second`).
4. Импортируйте `grafana-slovobot-dashboard.json` в Grafana (`Dashboards -> Import`) и выберите ваши датасорсы `Zabbix`, `Loki` и `Tempo`.
