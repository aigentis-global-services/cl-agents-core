# Changelog

All notable changes to Colmenis are recorded here. Entries before the fork are
not carried over; see NOTICE for the project's origin.

## Unreleased

### Changed

- Renamed the product to Colmenis: crates `colmenis-*` (libraries `colmenis_*`),
  binaries, images, Helm charts, environment variables `COLMENIS_*`, the
  `colmenis://` URL scheme and the relay's NIP-11 name "Colmenis Relay".
- Push gateway App Attest audiences default to `https://push.colmenis.ai` and
  follow `COLMENIS_PUSH_AUDIENCE_ORIGIN`.
- The accessory API is served at `/colmenis/v1` and advertised as `colmenis_v1`.

### Removed

- The legacy desktop and mobile clients, the upstream benchmarks and the
  upstream-only release and CI workflows.
- The `BUZZ_*` environment variable fallback (crate `colmenis-env-compat`) and
  the former binary names in images (`buzz-acp`, `buzz-agent`, `buzz-dev-mcp`,
  `buzz`, `buzz-relay`, `buzz-admin`, `buzz-pair-relay`, `buzz-acceptance`) and
  in the developer MCP's utility shim (`buzz`).

### Compatibility

- The `buzz://` scheme, the `/buzz/v1` paths, the `buzz_v1` NIP-11 key, the
  `Buzz-Credential-Provider` header, the `~/.buzz-foundation` advertisements,
  the `buzz-cli` keychain entry, the `buzz_*` PNG snapshot keywords and the
  `buzz` persona runtime key keep working.
- Nostr tag names, Redis keys, database names and other stored wire values are
  unchanged.
