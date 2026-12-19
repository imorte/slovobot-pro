# Security Policy

## Supported Versions

| Version | Supported |
| --- | --- |
| `1.11.x` (`main`) | Yes |
| `< 1.11` | No |

## Reporting a Vulnerability

Please **do not** report security vulnerabilities through public GitHub issues.

Instead, use **GitHub Private Vulnerability Reporting** (`Security` -> `Advisories` -> `Report a vulnerability`) on this repository. Include:
- Affected component, command, or endpoint.
- Minimal reproduction steps or proof-of-concept.
- Estimated impact (e.g., authz bypass, OOM/DoS, secret exposure, supply-chain issue).

We aim to acknowledge reports within 72 hours and coordinate a fix before public disclosure.

## Security Architecture Notes

- **Least-privilege runtime:** Non-root container (`10001:10001`), read-only root filesystem, `cap_drop: [ALL]`, `no-new-privileges:true`, loopback-only `/healthz` and `/metrics` (`127.0.0.1:9095`).
- **Fail-closed admin authorization:** Group admin commands reject messages without verified administrator membership; `/qsettings` callbacks validate both origin chat and scope ownership.
- **Bounded parsing & rendering:** Telegram downloads (10 MiB), HTTP reads (512 KiB–2 MiB), image decoding (`4096x4096`, 64 MiB alloc cap on blocking pool), and quote canvas dimensions (`<= 8192px` height / `16M` pixels) are strictly bounded.
- **Supply chain:** All GitHub Actions are pinned to 40-character commit SHAs, base container images are pinned by SHA-256 digest, and CI gates releases with `BetterLeaks`, `cargo-audit`, `cargo-deny`, `OSV-Scanner`, `CodeQL` (`rust`, `actions`, `javascript-typescript`, `python`), `Semgrep`, `Bandit`, `Ruff`, `zizmor`, `Hadolint`, `actionlint`, `shellcheck`, `vnu`, `lychee`, `Trivy`, CycloneDX SBOM, and SLSA build provenance.
- **Static GitHub Pages site:** The documentation landing page (`site/`) enforces a strict `<meta http-equiv="Content-Security-Policy">` (`default-src 'self'; script-src 'self'; style-src 'self'; object-src 'none'; form-action 'none'`), hosts all fonts locally, and contains zero forms or user accounts. Because GitHub Pages does not allow custom HTTP response headers, `frame-ancestors` cannot be enforced via `<meta>`; clickjacking risk on a static read-only landing page with no authenticated actions is accepted.
