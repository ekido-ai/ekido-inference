<img src="https://raw.githubusercontent.com/ekido-ai/.github/main/profile/banner.svg" alt="Ekido: train on spare GPUs, pay only for what works" width="100%">

# ekido-inference

**Serves finished models behind API keys, with limits per key. Written in Rust on top of llama.cpp.**

[![CI](https://github.com/ekido-ai/ekido-inference/actions/workflows/ci.yml/badge.svg)](https://github.com/ekido-ai/ekido-inference/actions/workflows/ci.yml)
![Licence](https://img.shields.io/badge/licence-all%20rights%20reserved-131E29)
![Language](https://img.shields.io/badge/language-Rust-FE5000)

Status: prototype. Serving is non-streaming and backed by test-mode accounts in `ekido-platform`.

## What it does

- Exposes `POST /v1/models/{model_id}/predict` (batch inputs) and `POST /v1/chat/completions` (non-streaming).
- Exposes `GET /healthz` for liveness and `GET /readyz` for readiness (requires authority configuration and a healthy local engine).
- Authorizes keys, reserves rate limits, and records batch usage through `ekido-platform`.
- Avoids logging request and response text.
- Listens on `127.0.0.1:8020` by default.

## How it fits in Ekido

```mermaid
flowchart LR
  web[ekido-web] --> platform[ekido-platform]
  platform --> coord[ekido-coordinator]
  workers[ekido-workers] <--> coord
  coord --> contracts[ekido-contracts]
  coord --> core[ekido-core]
  inference[ekido-inference] --> platform
  platform -.-> devices[ekido-devices]
  infra[ekido-infra] -.-> coord
  style inference fill:#FE5000,stroke:#131E29,color:#FFFFFF
```

| Repository | Role |
| --- | --- |
| [ekido-core](https://github.com/ekido-ai/ekido-core) | Shared Python library, API specs, schemas, and experiment records |
| [ekido-platform](https://github.com/ekido-ai/ekido-platform) | Accounts, teams, API keys, quotes, and test-mode payments (Python) |
| [ekido-coordinator](https://github.com/ekido-ai/ekido-coordinator) | Job scheduling, recovery, checkpoints, and settlement (Python) |
| [ekido-workers](https://github.com/ekido-ai/ekido-workers) | Provider agent, training runtime, verifier, and provider kit (Python) |
| [ekido-contracts](https://github.com/ekido-ai/ekido-contracts) | Escrow, provider registry, and proof anchor contracts (Solidity) |
| [ekido-devices](https://github.com/ekido-ai/ekido-devices) | Small pieces of AI work on phones, and the Windows app; early stage (Rust, Kotlin) |
| [ekido-web](https://github.com/ekido-ai/ekido-web) | Web app and in-browser PII remover (TypeScript, Rust/Wasm) |
| [ekido-infra](https://github.com/ekido-ai/ekido-infra) | Deployment configs, end-to-end tests, and operations runbook |
| [.github](https://github.com/ekido-ai/.github) | Organisation profile |

## Quick start

```bash
cargo run --locked
```

Without authority settings, `/healthz` returns `200` and `/readyz` returns `503`. Set the variables under Configuration to enable model routes.

## Tests

Matches `.github/workflows/ci.yml`:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## Layout

| Path | Contents |
| --- | --- |
| `src/` | Rust router, authority client, engine forwarding, and tests |
| `Cargo.toml` / `Cargo.lock` | Crate manifest and locked dependencies |
| `Dockerfile` | Container build running on port `8020` |

## Configuration

| Variable | Purpose |
| --- | --- |
| `EKIDO_INFERENCE_ADDR` | Bind address (default `127.0.0.1:8020`) |
| `EKIDO_INFERENCE_AUTHORITY_URL` | HTTP origin for `ekido-platform` with explicit port |
| `EKIDO_INFERENCE_ALLOWED_HOSTS` | Comma-separated lowercase DNS names allowed for platform and engines (empty allows numeric loopback) |
| `EKIDO_INFERENCE_INTERNAL_TOKEN` | Shared operator secret matching `ekido-platform` (never commit) |

## Contributing

Open a pull request using `.github/pull_request_template.md`. The Gate workflow checks pull request reports before merge.

Merging to `main` builds `ghcr.io/ekido-ai/ekido-inference` and does not deploy to live. Promotions are managed in [ekido-infra](https://github.com/ekido-ai/ekido-infra).

## Licence

All rights reserved. See [`LICENSE`](LICENSE).
