# ekido-inference

## What it is

Rust (`actix-web`) service that serves customers' finished models behind scoped API keys. It listens on `127.0.0.1:8020` by default (`EKIDO_INFERENCE_ADDR`) and forwards requests to local `llama.cpp` HTTP engines.

- `POST /v1/models/{model_id}/predict` accepts up to 32 inputs (each up to 8,000 bytes).
- `POST /v1/chat/completions` supports non-streaming chat.
- `GET /healthz` reports process liveness. `GET /readyz` succeeds only when the authority is configured and reports at least one healthy local engine.

Each router holds at most 8 concurrent requests total and 2 per API key. Request and response text are not logged. Streaming and automatic billing reconciliation are not implemented.

## How it fits with the other repos

- [ekido-platform](https://github.com/ekido-ai/ekido-platform) (Python, port 8010) is the inference authority: it checks key ownership, reserves rate limits, and records batch usage in one transaction.
- [ekido-core](https://github.com/ekido-ai/ekido-core) holds the shared library, API contract, design docs, and evidence.
- [ekido-infra](https://github.com/ekido-ai/ekido-infra) routes `/sepolia/v1/chat/completions` and `/sepolia/v1/models/*/predict` to port 8020 via Caddy and manages the server unit and deployment.

## How to run it on your own computer

```bash
cargo run --locked
```

Without authority settings, `/healthz` returns 200 and `/readyz` returns 503. To enable routes, set:

- `EKIDO_INFERENCE_AUTHORITY_URL`: HTTP origin for Platform with an explicit port (for example `http://127.0.0.1:8010`).
- `EKIDO_INFERENCE_ALLOWED_HOSTS` accepts comma-separated exact lowercase DNS names for Platform and engines (no ports or wildcards). Empty allows only numeric loopback.
- `EKIDO_INFERENCE_INTERNAL_TOKEN`: the same operator-managed secret set in Platform (at least 32 ASCII non-control characters). Do not commit it or expose it to customers.
- `EKIDO_INFERENCE_ADDR` (optional): bind address, default `127.0.0.1:8020`.

If any reservation or generation in a batch fails, earlier reservations are cancelled or finalized as errors with no partial output. After all generations succeed, the router sends one idempotent batch usage request to Platform and retries once on an ambiguous failure. A router crash or failed usage write can leave pending reservations that need reconciliation; a lost response after commit can still return an error even though usage was recorded.

## How to test it

Matches `.github/workflows/ci.yml`:

```bash
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
```

## How it is built and deployed

- `Dockerfile` builds a static-layout release binary on `rust:1.95-bookworm` and runs it in `debian:12-slim` on `0.0.0.0:8020` as UID `10001`.
- Pull requests run a smoke build. Pushes to `main` build, test and publish `ghcr.io/ekido-ai/ekido-inference:<full-commit-sha>` via `.github/workflows/image.yml`.
- **Live is not on Kubernetes yet.** The live server at `https://ekido.xyz` runs systemd services (`ekido-inference`), built from source by `ekido-infra/server/ops/ekido-autodeploy.sh` from the exact commit in `ekido-infra/deploy.live.json`. A merge to `main` does not reach live; use `python tools/promote.py` in `ekido-infra` to prepare a promotion pull request, and revert it to roll back. `ekido-infra/k8s` holds the Kubernetes manifests.

## Where to read more

- [ekido-core](https://github.com/ekido-ai/ekido-core): architecture, system design, security, and evidence.
- [ekido-infra/RUNBOOK.md](https://github.com/ekido-ai/ekido-infra/blob/main/RUNBOOK.md): gateway setup and publishing finished models.
- [ekido-infra/k8s/README.md](https://github.com/ekido-ai/ekido-infra/blob/main/k8s/README.md): Kubernetes manifests and open items.

Every change is a squash-merged pull request using the PR template; the **Gate** check enforces it. Test networks only (Base Sepolia, Razorpay test mode). Licence: all rights reserved (see [LICENSE](LICENSE)).
