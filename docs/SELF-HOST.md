# Self-hosting Vozen Rust

Vozen is now a Rust workspace. The Discord runtime, SQLite store, TTS engines,
games, Premium/OAuth API, Stripe and Top.gg integrations live under `crates/`.
The Node/TypeScript bot and its old compose files were removed from `main`.

## Prerequisites

- Linux VPS (x86_64 or ARM64) with Docker Engine and Compose v2;
- a Discord application token and client ID;
- Piper models and optional Kokoro/Whisper assets for the features you enable.

## Production compose

```sh
git clone https://github.com/Rexy40407/vozen.git
cd vozen
cp .env.rust.prod.example .env.rust.prod
# fill secrets and integration settings
docker compose -f docker-compose.rust.prod.yml up -d --build
docker compose -f docker-compose.rust.prod.yml logs -f vozen
```

The compose file mounts `./rust-data:/data` for SQLite and caches, `/models` for
voices and `/opt/piper` for the Piper binary. Keep `/data` persistent and back
up `rust-data/tts.db` before upgrades. The deploy script creates an online
SQLite backup, waits for health/gateway readiness and rolls back if the canary
fails.

## A voice from Portugal

Google reads all Portuguese with a Brazilian accent. For a voice from Portugal, install the
Piper model `pt_PT-tugão-medium` from
[rhasspy/piper-voices](https://huggingface.co/rhasspy/piper-voices) (CC0 recordings):

1. Put the files in the models folder without the tilde, first `pt_PT-tugao-medium.onnx.json`
   and then `pt_PT-tugao-medium.onnx`. Replace an older `pt_PT-tugao-medium` if there is one.
2. Use the Rust image. The model needs Piper 1.5 or newer, and `docker/piper-router.sh` sends
   it to the newer of the two Pipers in the image.
3. Restart Vozen. The people and servers that had the Google voice for Portugal are moved to
   this one, and the Google voice is no longer offered.

Piper speaks this voice even when Google is the default engine. Google reads the message only
if Piper fails.

## Configuration and integrations

Use `.env.rust.prod.example` as the variable inventory. Keep existing names for
`DISCORD_TOKEN`, `CLIENT_ID`, `TOPGG_TOKEN`, `TOPGG_WEBHOOK_SECRET`,
`VOTE_REDEMPTION_SECRET`, `PREMIUM_API_*`, `STRIPE_*`,
`DISCORD_OAUTH_*`, `RUST_TTS_INSTALL_OAUTH_*`, the optional
`CLOUDFLARE_WEB_ANALYTICS_*` server-only proxy values, and the TTS/voice paths. Rust validates the same command,
database, voice/i18n and game contracts before starting.

For the ordered production rollout, Top.gg diagnostics, vote-reward migration
and browser-install checks, use [the growth operations runbook](GROWTH-OPERATIONS.md).

The public website remains a static Pages site (`site/`), while the dashboard/API
is served by the Rust API crates. Top.gg, Stripe, OAuth and Premium routes and
compatibility tests run in the Rust CI.

## Verification

```sh
docker compose -f docker-compose.rust.prod.yml ps
docker compose -f docker-compose.rust.prod.yml logs --tail 100 vozen
curl -fsS http://127.0.0.1:3001/health
```

Look for `healthy: Ready` and a successful health response. Also check
`https://api.vozen.org/health` and `https://vozen.org` on the public deployment.

## Development checks

```sh
npm ci --ignore-scripts
# Vitest loads esbuild. Rebuild only that audited binary after blocking all
# dependency install scripts; do not enable install scripts globally.
npm rebuild esbuild
npm run check:site
node tools/check-rust-contracts.mjs
node tools/check-rust-canaries.mjs
cargo fmt --check
cargo check --workspace --all-targets --locked
cargo clippy --workspace --all-targets --locked -- -D warnings
cargo test --workspace --locked
```

The `legacy-typescript` branch is retained as a recovery snapshot; it is not
part of the production build.


## Required Cloudflare operator-tool configuration

`tools/cf-security-headers.mjs` and, where present, `tools/cf-web-analytics.mjs`
require explicit `CF_ZONE_NAME` and `CF_PUBLIC_API_ORIGIN`. Missing or blank
values stop the tool before any API request; no deployment values are inferred. Origins must be HTTPS without credentials, paths, queries,
fragments or wildcards. These operator variables do not change bot OAuth/CORS
policies or the active VPS environment. Review each tool before running it.

```dotenv
CF_ZONE_NAME=example.com
CF_PUBLIC_API_ORIGIN=https://api.example.com
```


## Public website build configuration

`npm run build:site` reads only `VOZEN_PUBLIC_CLIENT_ID` and
`VOZEN_PUBLIC_API_ORIGIN` for public identity/API configuration. Both are required;
missing or blank values stop the build before output is removed. IDs must be valid Discord
snowflakes; API URLs must be exact HTTPS origins. The build updates API endpoints,
status URLs, HTML invite fallbacks and CSP references consistently. Other
environment fields, including tokens, are not embedded. The site identity and API
must match your backend configuration; this does not relax backend OAuth/CORS
pins. Public website URLs/branding and provider identities are unchanged.

```dotenv
VOZEN_PUBLIC_CLIENT_ID=<YOUR_PUBLIC_DISCORD_APPLICATION_ID>
VOZEN_PUBLIC_API_ORIGIN=https://api.example.com
```

The source uses `__VOZEN_PUBLIC_CLIENT_ID__` and `__VOZEN_PUBLIC_API_ORIGIN__`
placeholders. Serve `site-dist/` after building, not the unconfigured source tree.
Export these two variables when building locally (the build does not load `.env`
automatically). CI reads repository Actions variables with the same names; set
them before enabling the workflows. Keep existing effective values during upgrades.
