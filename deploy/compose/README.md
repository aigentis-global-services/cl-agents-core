# Colmenis Docker Compose deployment

This is the single-node/VPS deployment bundle. It is intentionally separate from
the root `docker-compose.yml`, which remains local development infrastructure.

## Quick start

```bash
cd deploy/compose
cp .env.example .env
$EDITOR .env       # replace every CHANGE_ME value
./run.sh start
```

For a public VPS with automatic Let's Encrypt certificates:

```bash
cd deploy/compose
COLMENIS_COMPOSE_TLS=true ./run.sh start
```

The bootstrap script should eventually replace manual `.env` editing for normal
users. It is responsible for generating stable secrets and, optionally, an owner
keypair.

## Upgrade

Compose defaults to the exact relay release `ghcr.io/aigentis-global-services/cl-agents-core:0.3.0`.
A `COLMENIS_IMAGE` already set in `.env` takes precedence over that default.
To upgrade to a newer release, set `COLMENIS_IMAGE` in `.env` to its exact relay
image tag, then run `./run.sh upgrade`. For rolling test builds, set
`COLMENIS_IMAGE=ghcr.io/aigentis-global-services/cl-agents-core:main`.

## Production notes

- Requires Docker Compose v2.24.4 or newer; the TLS override uses Compose's
  `!reset` tag to remove the direct relay port when Caddy terminates HTTPS.
- Keep `COLMENIS_RELAY_PRIVATE_KEY`, `COLMENIS_GIT_HOOK_HMAC_SECRET`, database/Redis,
  and S3 secrets stable across restarts.
- `RELAY_OWNER_PUBKEY` is intentionally not prefixed with `COLMENIS_`; it must be a
  64-character hex Nostr pubkey when closed relay mode is enabled.
- `COLMENIS_AUTO_MIGRATE` is opt-in. Set `COLMENIS_AUTO_MIGRATE=true` or run
  `colmenis-admin migrate` before starting the relay when bootstrapping a fresh
  database. Auto-migration requires an image that includes embedded SQLx
  migrations.
- The stack uses Postgres, Redis, MinIO, and a git data volume because
  those are real Colmenis dependencies today. Minimal mode can simplify this later.
- Mobile push remains off by default. To use the public gateway, keep the
  template's explicit `COLMENIS_PUSH_GATEWAY_DELIVERY_URL` and set
  `COLMENIS_PUSH_ENABLED=true`. To use another gateway, replace the exact HTTPS
  `/v1/deliveries/apns` URL before enabling push. Newer gateways and relays
  also accept the platform-neutral `/v1/deliveries` route; the template stays on
  `/v1/deliveries/apns` until the public gateway and a relay release both
  support it.
- The bundled Compose stack fixes the relay endpoint to `http://minio:9000` and
  `COLMENIS_S3_ADDRESSING_STYLE=path`: Docker DNS resolves `minio`, not
  `<bucket>.minio`. It is not configurable for an external S3 provider through
  `.env`; use the Helm chart or a custom Compose configuration for providers
  such as new Railway Storage Buckets that require `virtual` addressing.

Run `./run.sh backup-hint` for the backup checklist.

Bundled object storage uses [Silo](https://silo.pgsty.com/download/), a maintained
MinIO fork, with matching `pgsty/silo` and `pgsty/mc` release images pinned by
multi-platform digest. Both images allow anonymous pulls and support Linux
amd64 and arm64; the upstream Quay MinIO images no longer allow anonymous pulls.
The existing `minio` names and `MINIO_*` settings remain compatible. Keep the
Helm and Compose pins aligned when upgrading, and run Colmenis's
[object-store conformance probe](../../docs/git-on-object-storage.md#conformance-admitting-a-backend-for-a3)
against the new release before deploying it.

For an existing MinIO data volume, follow Silo's
[migration guide](https://silo.pgsty.com/compatibility/migration/) and take a
backup before upgrading. Replacing the container image upgrades the storage
server as well as changing its registry.

## Validation

Before sharing an install link publicly, verify a fresh install with:

```bash
cd deploy/compose
cp .env.example .env
$EDITOR .env
./run.sh config
./run.sh start
curl -fsS "http://127.0.0.1:$(grep -E '^COLMENIS_HTTP_PORT=' .env | cut -d= -f2-)/_liveness"
./run.sh status
```
