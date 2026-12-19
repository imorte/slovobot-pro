#!/usr/bin/env python3
"""Экспортер метрик slovobot-pro для Zabbix agent (UserParameter).

Опрашивает loopback http://127.0.0.1:9095/healthz и /metrics (timeout 3s,
лимит 128 KiB), фильтрует строки строгим allowlist regex и выводит результат
для Zabbix.
"""

import http.client
import json
import re
import sys

HOST = "127.0.0.1"
PORT = 9095
TIMEOUT_S = 3
MAX_BYTES = 512 * 1024

ALLOWLIST = re.compile(
    r"^(?:slovobot|bot)_[a-z0-9_]+"
    r"(?:\{[a-z_]+=\"[A-Za-z0-9_.+\-]+\"(?:,[a-z_]+=\"[A-Za-z0-9_.+\-]+\")*\})?"
    r" [-+0-9.eE]+$"
)


def fetch(path):
    """GET к loopback-порту бота с таймаутом и лимитом 128 KiB."""
    conn = http.client.HTTPConnection(HOST, PORT, timeout=TIMEOUT_S)
    try:
        conn.request("GET", path, headers={"User-Agent": "slovobot-metrics/1.0"})
        with conn.getresponse() as resp:
            status = resp.status
            raw = resp.read(MAX_BYTES + 1)
    finally:
        conn.close()
    if len(raw) > MAX_BYTES:
        raise ValueError("Oversized loopback response")
    return status, raw


def scrape():
    h_status, h_raw = fetch("/readyz")
    healthz_ok = 0
    if h_status == 200:
        data = json.loads(h_raw.decode("utf-8"))
        if isinstance(data, dict) and data.get("status") in ("ok", "ready"):
            healthz_ok = 1

    m_status, m_raw = fetch("/metrics")
    if m_status != 200:
        raise ValueError("Unexpected /metrics status")
    metrics = [
        line
        for line in m_raw.decode("ascii", errors="ignore").splitlines()
        if ALLOWLIST.fullmatch(line)
    ]
    if not any(line.startswith("slovobot_updates_total ") for line in metrics):
        raise ValueError("Missing slovobot metrics")

    return [
        "fleet_slovobot_exporter_up 1",
        f"fleet_slovobot_healthz_ok {healthz_ok}",
        *metrics,
    ]


if __name__ == "__main__":
    try:
        sys.stdout.write("\n".join(scrape()) + "\n")
    except Exception:
        sys.stdout.write("fleet_slovobot_exporter_up 0\nfleet_slovobot_healthz_ok 0\n")
