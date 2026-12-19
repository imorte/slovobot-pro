SHELL := /usr/bin/env bash
.DEFAULT_GOAL := help

PG_TEST_CONTAINER ?= slovobot-pro-pg-test
PG_TEST_NET ?= slovobot-pro-test-net

.PHONY: help fmt lint test test-unit docker-build compose-check secrets site-check clean-test

help: ## Show available targets
	@grep -E '^[a-zA-Z0-9_-]+:.*?## ' $(MAKEFILE_LIST) | awk 'BEGIN {FS = ":.*?## "}; {printf "  %-16s %s\n", $$1, $$2}'

fmt: ## Check Rust formatting (native cargo)
	cargo fmt --all -- --check

lint: ## Run strict clippy lints (native cargo)
	cargo clippy --all-targets --all-features -- -D warnings

test-unit: ## Run unit & renderer tests (no Postgres required)
	cargo test --lib --tests

test: ## Run full test suite (requires DATABASE_URL pointing to Postgres 19)
	cargo test --all-targets --locked

docker-build: ## Build production hardened Docker image
	docker build -t slovobot-pro:local .

compose-check: ## Validate docker-compose.yml, compose.prod.yml, compose.loadtest.yml, and Postgres digest parity
	POSTGRES_PASSWORD=dummy TELOXIDE_TOKEN=dummy docker compose -f docker-compose.yml config --quiet
	POSTGRES_PASSWORD=dummy TELOXIDE_TOKEN=dummy SLOVOBOT_IMAGE=ghcr.io/example/slovobot-pro:v0.1.0 docker compose -f compose.prod.yml config --quiet
	POSTGRES_PASSWORD=dummy TELOXIDE_TOKEN=dummy docker compose -f compose.loadtest.yml config --quiet
	@python3 -c 'import re; files = ["docker-compose.yml", "compose.prod.yml", "compose.loadtest.yml", ".github/workflows/ci.yml", ".github/workflows/release.yml"]; digests = {f: re.findall(r"postgres:19-alpine@sha256:[0-9a-f]{64}", open(f).read()) for f in files}; unique = {d for ds in digests.values() for d in ds}; assert all(len(ds) == 1 for ds in digests.values()) and len(unique) == 1, f"Postgres digest mismatch: {digests}"; print("Postgres digest parity OK:", next(iter(unique)))'

secrets: ## Scan tracked and unignored files, report filenames only
	@status=0; git grep --untracked -lE '(gh[pousr]_[A-Za-z0-9]{20,}|sk-[A-Za-z0-9]{20,}|[0-9]{8,10}:AA[A-Za-z0-9_-]{30,}|-----BEGIN [A-Z ]*PRIVATE KEY-----)' \
		|| status=$$?; test "$$status" -eq 1

site-check: ## Verify static landing parity, JS safety, Python lint/SAST, and HTML/CSS
	python3 scripts/build-site.py --check
	node --check site/app.js
	node --check site/theme-init.js
	@! grep -rnE '(innerHTML|outerHTML|insertAdjacentHTML|document\.write\(|setHTMLUnsafe|\beval\(|new Function\()' site/
	docker run --rm -v "$$PWD/site:/site:ro" ghcr.io/validator/validator@sha256:2dd4135ca29ec0ebf40d8cc34041214f43a516396384283ea92c98e67a3cd5e2 java -jar /vnu.jar --errors-only --skip-non-html /site
	docker run --rm -v "$$PWD/site:/site:ro" ghcr.io/validator/validator@sha256:2dd4135ca29ec0ebf40d8cc34041214f43a516396384283ea92c98e67a3cd5e2 java -jar /vnu.jar --errors-only --skip-non-css /site

clean-test: ## Clean up temporary test Postgres container and network
	-docker rm -f $(PG_TEST_CONTAINER) >/dev/null 2>&1 || true
	-docker network rm $(PG_TEST_NET) >/dev/null 2>&1 || true
