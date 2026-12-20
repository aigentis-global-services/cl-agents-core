# Colmenis — development task runner

set dotenv-load := true

web_dir := "web"

# Opt-in OpenSearch message index. Off by default so Postgres-only work skips
# the extra JVM container. Turn on with `just search=1 relay` / `just search=1 dev`
# / `just search=1 setup`, or by uncommenting COLMENIS_OPENSEARCH_URL in .env.
search := ""

# List all available tasks
default:
    @just --list

# ─── Dev Environment ─────────────────────────────────────────────────────────

# Install required dev tools via Hermit and create .env (safe to re-run)
bootstrap:
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    # Hermit's bin/ symlinks auto-download pinned tool versions on first use.
    # Running each tool once triggers the download if not already cached.
    echo "Ensuring toolchain via Hermit..."
    cargo --version &
    node --version &
    pnpm --version &
    wait
    if ! command -v docker &>/dev/null; then
        echo "Error: Docker is required but not installed."
        echo "Install it from https://docs.docker.com/get-docker/"
        exit 1
    fi
    if [[ ! -f .env ]]; then
        cp .env.example .env
        echo "Created .env from .env.example — review it before running just dev."
    fi
    ./scripts/ensure-local-relay-key.sh .env

# Start Docker services and run migrations
setup: bootstrap
    COLMENIS_DEV_SEARCH="{{search}}" ./scripts/dev-setup.sh

# Install git hooks via lefthook (dispatches from the shared .git/hooks dir so all
# linked worktrees inherit the same hooks without a worktree-relative .hooks path)
hooks:
    #!/usr/bin/env bash
    set -euo pipefail
    # Use the Hermit-pinned lefthook (bin/lefthook self-downloads on first use):
    # works with no pre-installed lefthook and guarantees the pinned version
    # rather than whatever happens to be on PATH.
    export PATH="{{justfile_directory()}}/bin:$PATH"
    # --path-format=absolute guarantees an absolute path from every invocation context:
    # without it, --git-common-dir returns ".git" from the main checkout and a
    # relative hooksPath would break linked-worktree dispatch just like .hooks did.
    HOOKS_DIR="$(git rev-parse --path-format=absolute --git-common-dir)/hooks"
    git config --local core.hooksPath "$HOOKS_DIR"
    lefthook install --force

# Wipe development state and recreate a clean environment. Installed Colmenis is preserved.
[confirm("This will DELETE all development data and preserve installed Colmenis. Continue? (y/N)")]
reset:
    ./scripts/dev-reset.sh --yes

# Stop all dev services (keep data)
down:
    docker compose --profile '*' down

# Show dev service status
ps:
    docker compose --profile '*' ps

# Tail all service logs
logs *ARGS:
    docker compose --profile '*' logs -f {{ARGS}}

# ─── Build & Check ───────────────────────────────────────────────────────────

# Build the Rust workspace
build:
    cargo build --workspace

# Build the Rust workspace in release mode
build-release:
    cargo build --workspace --release

# Run repo lint, formatting, and repository policy checks
check: fmt-check clippy web-check file-size-check

# Run the repository-wide differential file-size ratchet and its policy tests.
# The ratchet inspects only files changed from the merge base, so this stays
# cheap enough to run unconditionally without duplicating path filters.
file-size-check:
    node --test scripts/check-file-sizes-core.test.mjs
    node web/scripts/check-file-sizes.mjs

# Format all Rust code
fmt:
    cargo fmt --all

# Check formatting without modifying files
fmt-check:
    cargo fmt --all -- --check

# Run clippy with warnings as errors
clippy:
    cargo clippy --workspace --all-targets -- -D warnings

# Format all code (Rust and web)
fmt-all: fmt

# Fix all formatting and lint issues
fix-all: fmt web-fix

# Ensure the opt-in OpenSearch dev container is running and healthy
_ensure-opensearch:
    #!/usr/bin/env bash
    set -euo pipefail
    os=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' colmenis-opensearch 2>/dev/null || echo "not_found")
    if [[ "$os" == "healthy" ]]; then
        echo "OpenSearch already healthy"
        exit 0
    fi
    echo "Starting OpenSearch..."
    docker compose --profile search up -d opensearch
    echo -n "Waiting for OpenSearch"
    for i in $(seq 1 60); do
        os=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' colmenis-opensearch 2>/dev/null || echo "not_found")
        if [[ "$os" == "healthy" ]]; then
            echo " ready"
            exit 0
        fi
        echo -n "."
        sleep 2
    done
    echo " timed out"
    docker logs colmenis-opensearch 2>&1 | tail -30 >&2 || true
    exit 1

# Ensure Docker dev services (Postgres, Redis, etc.) are running and healthy
_ensure-services:
    #!/usr/bin/env bash
    set -euo pipefail
    pg=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' colmenis-postgres 2>/dev/null || echo "not_found")
    redis=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' colmenis-redis 2>/dev/null || echo "not_found")
    if [[ "$pg" == "healthy" && "$redis" == "healthy" ]]; then
        echo "Services already healthy"
    else
        echo "Starting services..."
        docker compose up -d || true
        echo -n "Waiting for services"
        ready=false
        for i in $(seq 1 40); do
            pg=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' colmenis-postgres 2>/dev/null || echo "not_found")
            redis=$(docker inspect --format '{{"{{"}}.State.Health.Status{{"}}"}}' colmenis-redis 2>/dev/null || echo "not_found")
            if [[ "$pg" == "healthy" && "$redis" == "healthy" ]]; then
                echo " ready"
                ready=true
                break
            fi
            echo -n "."
            sleep 3
        done
        if [[ "$ready" != true ]]; then
            echo " timed out"
            exit 1
        fi
    fi
    want_opensearch=false
    if [[ -n "{{search}}" ]]; then
        want_opensearch=true
    else
        os_url="${COLMENIS_OPENSEARCH_URL:-}"
        if [[ -z "$os_url" && -f .env ]]; then
            os_url="$(bash -c 'set -a; source .env >/dev/null 2>&1; printf "%s" "${COLMENIS_OPENSEARCH_URL:-}"')"
        fi
        case "${os_url%/}" in
            http://localhost:9200|http://127.0.0.1:9200) want_opensearch=true ;;
        esac
    fi
    if [[ "$want_opensearch" == true ]]; then
        "{{justfile_directory()}}/bin/just" _ensure-opensearch
    fi

# Apply database migrations and seed the local dev community if the dev database is running
_ensure-migrations: _ensure-services
    cargo run -p colmenis-admin -- migrate
    ./scripts/seed-local-community.sh

# Run all checks suitable for CI / pre-push (no infra needed)
ci: check test-unit web-build

# ─── Test ─────────────────────────────────────────────────────────────────────

# Run all tests (unit + integration)
test:
    ./scripts/run-tests.sh all

# Run unit tests only (no infra needed)
test-unit:
    #!/usr/bin/env bash
    set -euo pipefail
    ./scripts/test-ensure-local-relay-key.sh
    # Shared Huddle transport, codec, and loopback authentication regressions.
    cargo test -p colmenis-audio-client
    if command -v cargo-nextest &>/dev/null; then
        cargo nextest run -p colmenis-core -p colmenis-auth --lib
        # Mesh JWKS proxy-bypass regression: infra-free loopback I/O with
        # child-process environment isolation. Its integration-test binary
        # is not selected by --lib above. Keep the Cargo fallback in step.
        cargo nextest run -p colmenis-auth --test mesh_jwks_proxy
        cargo nextest run -p colmenis-audit --lib
        # Cross-pod disconnect payload tests (NIP-FI and community archive
        # fence), the shared Redis connection's timeout bounds (loopback
        # fake peers), pub/sub keepalive against a scripted fake Redis, the
        # full-queue retain (no Redis dialed), and the NIP-FI deny-store key
        # and rounding tests; all infra-free. Keep the Cargo fallback in step.
        cargo nextest run -p colmenis-pubsub --lib -E 'test(/^conn_control::tests::/) + test(/^connection::tests::/) + test(/^keepalive::tests::/) + test(/^subscriber::tests::keepalive::/) + test(=cache_invalidation::tests::subscriber_drops_socket_when_pong_withheld) + test(=tests::queue_full_retain_does_not_wait_and_schedules_reconciliation) + test(/^nip_fi_command_replay::tests::/)'
        # colmenis-auth NIP-FI verifier doctests. The sealed-authority
        # `compile_fail` doctests prove the default-feature public API alone
        # cannot forge the issuer→JWKS authority; nextest does not run
        # doctests, hence this separate step. The verifier's regression suite
        # lives in the in-crate `#[cfg(test)] mod tests`, so `--lib` above
        # already runs it.
        cargo test -p colmenis-auth --doc
        cargo nextest run -p colmenis-voice --lib
        # Inter-relay mesh: membership, gossip, registry, and loopback-UDP
        # runtime tests. Infra-free (Redis-backed paths are unit-faked or
        # never dialed). Keep the Cargo fallback in step.
        cargo nextest run -p colmenis-relay-mesh
        cargo nextest run -p colmenis-cli
        cargo nextest run -p colmenis-ws-client
        cargo nextest run -p colmenis-pairing-cli
        # colmenis-sdk builder/validation unit tests: pure event-builder and input
        # validation (e.g. the canvas writer-discipline/skew guard and the
        # canvas_write_survived predicate), no infra. `--lib` runs all unit
        # tests without the rustdoc dependency-resolution flake the full-package
        # invocation hits. Enumerated explicitly because nothing in CI runs
        # `cargo test --workspace` — membership buys clippy/check, not tests.
        cargo nextest run -p colmenis-sdk --lib
        # colmenis-workflow parser, cron, condition and denial-logging unit tests
        # (infra-free). Its ignored Postgres cases run in the PostgreSQL lane.
        cargo nextest run -p colmenis-workflow --lib
        # Deletion workflow/unit tests; Postgres cases remain ignored here.
        # Keep the Cargo fallback in scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-deletion --lib
        # colmenis-acp owns the relay-to-agent trust boundary. Run its tests here so
        # forged relay events cannot regain a path into agent routing unnoticed.
        cargo nextest run -p colmenis-acp
        # Exercise the real MCP server for modern and legacy clients.
        cargo nextest run -p colmenis-dev-mcp
        # Colmenis: an agent in a container without its credentials.
        cargo nextest run -p agent-boundary -p sprig
        # colmenis-db migrator/lint tests: pure SQL-parsing unit tests (no infra).
        # They guard the embedded-migrator invariant (the complete checked-in
        # additive migration set; legacy cutover/backfill remains an operator
        # script, not startup state) and the tenant-scoping lints. The
        # Postgres-backed colmenis-db tests are
        # #[ignore]d, so --lib runs only the infra-free set. Without this gate a
        # stray file in migrations/ or a broken lint ships green.
        cargo nextest run -p colmenis-db --lib
        # colmenis-search unit tests: pure query-builder and cancel-outcome checks
        # (no infra). Its Postgres suite runs in the PostgreSQL lane. Keep
        # scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-search --lib
        # colmenis-db source-policy tests: infra-free scans of the crate sources
        # that enforce the event-write admission chokepoint, metric/provenance
        # contracts, and their fixtures. They live in an integration-test
        # binary, so `--lib` above does not run them.
        cargo nextest run -p colmenis-db --test observability_source
        # colmenis-db `AdmittedTx` doctests. The `compile_fail` cases prove code
        # outside the crate can neither construct an admitted transaction nor
        # pass a raw `sqlx::Transaction` to an event-write helper; nextest
        # does not run doctests, hence this separate step.
        cargo test -p colmenis-db --doc
        # Storage accounting crosses three crates whose focused regression
        # suites are otherwise absent from the infra-free unit lane.
        cargo nextest run -p colmenis-media --lib \
            -E 'test(=bucket_index::tests::bucket_snapshot_json_round_trip_preserves_community_keys)'
        # colmenis-admin: storage-snapshot worker, the community archive command
        # parser, validation, and propagation-evidence tests, and the partition
        # audit outcome contract, NIP-FI policy/backfill, and user-deletion intake.
        cargo nextest run -p colmenis-admin \
            -E 'test(storage_snapshot) + test(/^communities::tests::/) + test(/^tests::communities_/) + test(=tests::partition_audit_outcomes_keep_their_json_names_and_exit_codes) + test(/^nip_fi::tests::/) + test(/^nip_fi_policy::tests::/) + test(/^user_deletions::tests::/)'
        # Multi-tenant conformance gate (colmenis-conformance): the independent
        # replay checker + golden fixtures. No infra — pure in-process trace
        # replay — so it belongs in the unit job. Run all targets (lib + the
        # tests/replay_fixtures.rs integration test), not just --lib.
        cargo nextest run -p colmenis-conformance
        # Gateway unit and black-box HTTP tests are infra-free. Postgres-backed
        # contract/race tests run in the dedicated CI job below.
        cargo nextest run -p colmenis-push-gateway
        cargo nextest run -p colmenis-push-gateway --features personal-dev-app-attest
        # Kubernetes backend provider: the decision layers (state machine, GC
        # planner, env precedence, naming, wire) are pure functions with a fake
        # substrate, so they belong in the unit job. Enumerated explicitly
        # because nothing in CI runs `cargo test --workspace` — workspace
        # membership alone buys clippy/check, not a single executed test.
        cargo nextest run -p colmenis-backend-kubernetes
        # Feature-flag crate coverage: run once with LaunchDarkly enabled.
        # This includes all default tests plus the cfg(feature="launchdarkly")
        # tests, avoiding duplicate default-only execution in the unit lane.
        cargo nextest run -p colmenis-feature-flags --features launchdarkly
        # colmenis-agent: two infra-free concerns run together by executing the
        # whole crate (lib + integration tests), because nothing in CI runs
        # `cargo test --workspace`, so without this stanza neither the crate's
        # library tests nor its integration tests execute remotely.
        #   * model-capabilities corpus (lib): the Rust half of the
        #     cross-language drift guard. `model_capabilities.rs` embeds
        #     scripts/model-capabilities.json + scripts/normative-corpus.json via
        #     include_str! and replays the full locked corpus as pure in-process
        #     tests; without it a manifest edit that diverges Rust from the
        #     corpus ships green.
        #   * OAuth auth coordinator (lib concurrency matrix + databricks
        #     integration tests): lock single-flight, cooldown, cross-process
        #     crash recovery — infra-free via a stub OIDC provider and an
        #     injected browser opener, no network or Postgres.
        cargo nextest run -p colmenis-agent
        # Admin API auth-boundary tests (api::admin in colmenis-relay): the NIP-98
        # duplicate-tag rejections, the Host/Origin replay-ordering causal pair,
        # the admin.localhost origin/advertisement/canonical-URL pins, and the
        # host-oracle/credential-first checks. These are the regression guard for
        # the /api/admin/v1 moderation auth surface. Enumerated explicitly because
        # nothing in CI runs `cargo test --workspace`, `just test-unit` did not
        # enumerate `colmenis-relay --lib`, and Backend Integration selects only the
        # #[ignore]d Postgres suites — so these non-ignored tests ran in no lane
        # and a red one could ship green (exactly how a broken admin test slipped
        # past every gate once). Scoped to api::admin, not the whole colmenis-relay
        # --lib, because much of handlers::req has non-ignored tests that require
        # Postgres.
        # DB-backed api::admin tests are #[ignore]d and run in the PostgreSQL
        # lane; the non-ignored ones reject before touching the database. Any
        # new non-ignored test here must stay DB-free: without a database, a
        # DB fallthrough only "passes" by waiting out the ~30s sqlx acquire
        # timeout.
        # The second clause adds the relay's pure authorization-decision tests:
        # the NIP-29 channel membership grid (handlers::channel_authz), the
        # moderation capability grid (handlers::moderation_authz), and the pure
        # helpers in handlers::side_effects. They ran in NO lane before —
        # `test(/^api::admin::/)` never matched them, and the PostgreSQL lane
        # pairs `--run-ignored ignored-only` with a `postgres_tests::`
        # default-filter — so a red one shipped green, exactly the gap the
        # api::admin clause above was added to close.
        # Deliberately scoped to these three modules instead of all of
        # `handlers::`: the wider set is mostly Postgres-backed, and five of its
        # non-postgres_tests cases only "pass" without a database by waiting out
        # the ~30s sqlx acquire timeout, so they do not belong in the infra-free
        # unit job either. The REQ subscription-lifecycle tests are picked by
        # exact name for the same reason: the rest of handlers::req needs a DB.
        # The third clause adds the NIP-FI HTTP ingress and its router/config
        # neighbours: nip_fi_http, nip_fi_config, nip_fi_resolver (snapshot
        # resolver and its WS/HTTP/audio router tests), router, api::parse_query_tests, api::db_read_error_tests,
        # the profile search request bounds (api::profiles), the per-user
        # search cap (api::bridge::search_slots), the Git transport
        # off_mode_precedence_tests, and the git object-store
        # client and conformance-probe tests (api::git::store::tests and
        # ::fault_probe, which serves a fake S3 on loopback; the live-MinIO
        # ::probe module stays opt-in), and the git push publish decision
        # (api::git::cas_publish::tests and transport::track_c_tests, whose
        # Postgres/MinIO cases are #[ignore]d). All are infra-free
        # and finish in well under a second with no DATABASE_URL, so none wait
        # out the sqlx acquire timeout. `--bin colmenis-relay` adds main.rs's
        # `tests::` module (JWKS refresh cadence) and `composition_tests::`
        # (JWKS source + refresh-loop composition), which `--lib` cannot reach
        # because they live in the binary target; the nested
        # `tests::postgres_tests::` stays in the PostgreSQL lane.
        # The fourth clause adds the startup step timers (startup_steps), the
        # mesh boot wiring (mesh_boot; Redis and Postgres point at refused
        # ports), and the env- and log-capture tests in telemetry and config.
        # All four modules are infra-free; config parses env into a struct and
        # never connects.
        # `^config::` is anchored so it does not also select nip_fi_config.
        # subscription::tests covers the in-memory registry and its fan-out
        # indexes; it is infra-free. handlers::multinode_fanout::tests covers
        # cross-node fan-out ordering and drops; its hung-delivery case fakes a
        # database that never answers on loopback, and none use DATABASE_URL.
        cargo nextest run -p colmenis-relay --lib --bin colmenis-relay \
            -E 'test(/^api::media_access::tests::/) + test(/^handlers::media_access::tests::/) + test(/^subscription::tests::/) + test(/^handlers::multinode_fanout::tests::/) + test(/^api::admin::/) + test(/^access::tests::/) + test(/^api::git::transport::access_log_tests::/) + test(=api::bridge::postgres_tests::nip98_replay_check_logs_only_its_refusal) + test(=api::bridge::postgres_tests::warn_only_artifact_read_lines_keep_the_filter_summary) + test(=connection::tests::close_totals_count_frames_the_writer_flushed) + test(=connection::tests::dispatcher_counts_each_req_and_count_frame_once) + test(=handlers::req::tests::unqueued_eose_logs_aborted_not_served) + test(=api::bridge::postgres_tests::reject_code_keeps_only_a_known_prefix) + test(=api::bridge::postgres_tests::nip98_replay_check_fails_closed_when_guard_errors) + test(=api::bridge::postgres_tests::verify_bridge_auth_rejects_nip98_event_signed_for_wrong_communitys_host) + test(=api::bridge::postgres_tests::verify_bridge_auth_can_require_payload_tag_for_json_body_endpoints) + test(=api::bridge::postgres_tests::verify_bridge_auth_accepts_nip98_event_signed_for_matching_host) + test(=api::bridge::postgres_tests::moderation_read_query_bearing_nip98_event_verifies_with_matching_query) + test(=api::bridge::postgres_tests::moderation_read_query_bearing_nip98_event_rejected_against_bare_path) + test(=api::bridge::postgres_tests::moderation_read_audit_query_bearing_nip98_event_verifies) + test(=api::bridge::postgres_tests::moderation_read_restricted_no_query_still_verifies) + test(=connection::tests::aborting_lifecycle_owner_is_drop_safe) + test(=connection::tests::shutdown_terminalizes_auth_stalled_on_database_before_late_success) + test(=connection::terminal_close_delivery_tests::upgrade_would_deny_line_without_auth_logs_absent_at_close) + test(=handlers::event::tests::observer_owner_cache_is_scoped_to_community) + test(=state::tests::shared_counter_between_direct_and_fanout) + test(=connection::tests::startup_cancellation_writes_one_close_line) + test(=connection::tests::connection_limit_refusal_writes_one_close_line) + test(=connection::tests::dropped_authenticated_handler_writes_one_close_line) + test(=connection::tests::missed_pongs_close_with_their_reason_and_count) + test(=connection::tests::client_reply_to_a_jittered_restart_closes_as_shutdown) + test(=connection::tests::client_close_racing_a_policy_disconnect_keeps_the_policy_reason) + test(=connection::tests::server_close_reason_ranks_shutdown_policy_then_cancellation) + test(=connection::tests::auth_timeout_after_a_rejected_auth_closes_as_auth_failed) + test(=connection::tests::close_totals_count_a_batch_flushed_by_the_drain_after_cancellation) + test(=connection::tests::close_totals_skip_a_frame_the_socket_rejects) + test(=connection::tests::close_totals_skip_frames_stranded_by_a_failed_flush) + test(=connection::tests::read_before_login_logs_one_denial_from_the_handler) + test(=connection::tests::read_refused_by_a_full_handler_semaphore_logs_one_denial) + test(=connection::tests::saturated_handler_write_line_records_whether_its_ok_was_queued) + test(=connection::tests::read_refused_by_unavailable_admission_logs_one_denial) + test(=handlers::auth::tests::repeat_auth_after_a_terminal_logs_one_denial) + test(=nip_fi_upgrade::tests::deny_protected_logs_one_denied_auth_line) + test(=api::bridge::moderation_refusal_tests::moderation_lookup_failure_is_unavailable) + test(/^push_runtime::/) + test(/^operator_listener::tests::/) + test(/^handlers::channel_authz::/) + test(/^handlers::moderation_authz::/) + test(/^handlers::side_effects::tests::/) + test(/^handlers::coalesced_refresh::tests::/) + test(/^handlers::system_channels::tests::/) + test(/^nip11::tests::/) + test(/^storage_sweep::tests::/) + test(/^nip_fi_core::tests::/) + test(/^nip_fi_http::tests::/) + test(/^nip_fi_policy::tests::/) + test(/^nip_fi_config::tests::/) + test(/^nip_fi_resolver::tests::/) + test(/^readiness::tests::/) + test(/^router::tests::/) + test(/^api::parse_query_tests::/) + test(/^api::db_read_error_tests::/) + test(/^api::profiles::/) + test(/^api::bridge::search_slots::tests::/) + test(/^api::git::transport::off_mode_precedence_tests::/) + test(/^api::git::store::tests::/) + test(/^api::git::store::fault_probe::/) + test(/^api::git::cas_publish::tests::/) + test(/^api::git::transport::track_c_tests::/) + test(/^audio::join::tests::/) + test(/^audio::handler::tests::/) + test(/^nip_fi_gate::tests::/) + test(/^nip_fi_session::tests::/) + test(/^nip_fi_shadow::tests::/) + test(/^nip_fi_shadow_session::tests::/) + test(/^startup_steps::tests::/) + test(/^mesh_boot::tests::/) + test(/^telemetry::tests::/) + test(/^config::tests::/) + test(=state::tests::accessible_channel_invalidation_is_scoped_to_community) + test(=state::tests::accessible_channels_join_member_and_open_halves) + test(=state::tests::channel_deleted_invalidation_is_scoped_to_community) + test(=state::tests::neither_a_confirmed_inactive_community_nor_a_failed_lookup_admits_the_socket) + test(=state::tests::periodic_revalidation_disconnects_inside_the_fenced_callback) + test(=state::tests::bare_community_disconnect_fails_closed_when_the_fence_is_unavailable) + test(=connection::tests::send_loop_sends_policy_close_when_community_is_archived) + test(=state::tests::community_disconnect_then_nip_fi_keeps_community_deleted_reason) + test(=state::tests::disconnect_community_wins_reason_losing_nip_fi_does_not_enqueue_frame) + test(=handlers::req::tests::timed_out_historical_read_deregisters_before_closed) + test(=handlers::req::tests::superseded_timeout_leaves_replacement_intact) + test(=handlers::req::tests::search_claim_retires_live_and_yields_to_replacement) + test(=handlers::req::tests::failed_search_closes_without_eose_or_trying_later_filters) + test(=handlers::req::tests::concurrent_claims_and_stale_teardowns_keep_the_last_owner) + test(=handlers::req::tests::timeout_closed_is_emitted_before_a_replacement_can_claim) + test(=handlers::req::tests::revoke_then_replacement_keeps_replacement_whole) + test(=handlers::req::tests::revoke_of_a_replaced_holder_spares_the_pending_replacement) + test(=handlers::req::tests::superseded_or_closed_requests_cannot_claim) + test(=connection::tests::close_fences_a_req_whose_handler_has_not_run) + test(=connection::tests::only_the_newest_same_id_req_answers) + test(=handlers::req::tests::claims_after_connection_cleanup_are_refused) + test(=handlers::req::tests::dropped_terminal_frame_cancels_connection) + test(=handlers::req::tests::revoke_dropped_terminal_frame_cancels_connection) + test(=handlers::req::tests::count_fallback_covers_filters_that_can_match_private_deletions) + test(=handlers::req::tests::count_fallback_fetches_one_extra_candidate) + test(=handlers::req::tests::group_state_t_and_creator_tags_reach_sql_only_for_group_state_kinds) + test(=handlers::req::tests::empty_filter_sets_match_nothing_in_sql) + test(=api::bridge::postgres_tests::bridge_search_mode_extension_accepts_prefix_snake_or_camel_case) + test(=api::bridge::postgres_tests::bridge_search_sort_extension_selects_newest_only_when_named) + test(=api::invites::postgres_tests::restriction_tests::postgres_tests::destructive_fixture_rejects_shared_database_urls) + (kind(bin) & (test(/^tests::/) + test(/^composition_tests::/) + test(/^env_filter_tests::/)) - test(/^tests::postgres_tests::/))'
        # Note on audio::join::tests scope: the full suite is infra-free (no DB,
        # no Redis). The infra-free audio/FI regression witnesses — bootstrap
        # ordering barrier, CommitConfirmed arm, pending-close invisibility,
        # abnormal-stream-close fanout, and never-ready-sink writer witnesses —
        # are all selected by audio::join::tests and audio::handler::tests.
        # DB-backed audio join tests use #[ignore] and run in the postgres lane.
        # NIP-FI (S3/S4) relay witnesses: the wholly-new nip_fi_upgrade and
        # api::nip_fi modules,
        # the auth metrics contract module, the DB-free partition alert series
        # tests (their Postgres case is #[ignore]d and runs in the PostgreSQL
        # lane), plus the exact NIP-FI tests added,
        # or whose assertions changed, in mixed modules (audio::room,
        # connection, handlers::*, state). nip_fi_config and router are
        # selected whole by the command above. Mixed modules are listed by exact
        # name so main's unselected tests (several wait out the ~30s sqlx
        # acquire timeout) stay out. NIP-FI tests that need Postgres live in
        # postgres_tests and
        # run in the PostgreSQL lane. Keep scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-relay --lib -E '
                test(/^nip_fi_upgrade::/)
                + test(/^metrics::contract_tests::/)
                + test(/^metrics::partition_alert_tests::/)
                + test(=audio::room::tests::roster_revisions_are_ordered_and_snapshot_is_authoritative)
                + test(=connection::tests::auth_lifecycle_reconciles_every_terminal_and_never_leaks_gauge)
                + test(=audio::room::tests::b1_pending_peer_removed_before_commit_emits_no_delta)
                + test(=audio::room::tests::b2_commit_peer_emits_exactly_one_joined_delta_and_marks_visible)
                + test(=audio::room::tests::b3_commit_peer_revision_is_monotone_between_concurrent_events)
                + test(=audio::room::tests::f7a_pending_peer_excluded_from_snapshot_until_committed)
                + test(=connection::tests::b2_cancelled_connection_event_frame_not_dispatched)
                + test(=connection::tests::b3_expiry_denial_precedes_close_through_send_loop)
                + test(=connection::tests::b3_root_pairing_denial_precedes_close_through_send_loop)
                + test(=connection::tests::cancellation_during_select_with_fi_denial_routes_through_bounded_path)
                + test(=connection::tests::cancelled_never_ready_sink_with_queued_fi_denial_exits_within_timeout)
                + test(=connection::tests::deadline_exp_is_earliest_selects_exp)
                + test(=connection::tests::deadline_max_connection_lifetime_is_earliest_selects_partition)
                + test(=connection::tests::deadline_no_lifetime_returns_upstream_only)
                + test(=connection::tests::expiry_notice_queued_on_ctrl_before_cancel)
                + test(=connection::tests::f3_root_outer_wrapper_delivers_denial_on_bootstrap_cancellation)
                + test(=connection::tests::f3_root_pre_built_expired_gate_terminates_connection)
                + test(=connection::terminal_close_delivery_tests::key_pairing_mismatch_closes_with_1008_on_real_socket)
                + test(=connection::terminal_close_delivery_tests::session_expiry_denial_closes_with_1008_on_real_socket)
                + test(=connection::terminal_close_delivery_tests::server_holds_socket_for_client_close_reply)
                + test(=connection::terminal_close_delivery_tests::server_finishes_promptly_when_client_answers_close)
                + test(=connection::terminal_close_delivery_tests::stalled_cleanup_does_not_hold_socket_open)
                + test(=connection::terminal_close_delivery_tests::bootstrap_drain_holds_socket_for_client_close_reply)
                + test(=connection::terminal_close_delivery_tests::stalled_expiry_barrier_does_not_hold_socket_open)
                + test(=connection::terminal_close_delivery_tests::blocked_frame_handler_does_not_hold_socket_open)
                + test(=connection::terminal_close_delivery_tests::refused_bootstrap_holds_connection_slot_until_socket_ends)
                + test(=connection::terminal_close_delivery_tests::stalled_bootstrap_holds_connection_slot)
                + test(=connection::terminal_close_delivery_tests::bootstrap_admits_from_the_cached_community_answer)
                + test(=connection::terminal_close_delivery_tests::peer_wait_replies_to_client_initiated_close)
                + test(=handlers::auth::tests::b2_pre_cancelled_connection_never_becomes_authenticated)
                + test(=handlers::auth::tests::fi_ban_check_error_emits_terminal_authorization_unavailable)
                + test(=handlers::auth::tests::fi_root_authorization_denied_rows_emit_identical_frames)
                + test(=handlers::auth::tests::fi_invalid_nip42_proof_emits_terminal_evidence_rejected)
                + test(=handlers::auth::tests::handle_auth_pairing_mismatch_runs_full_root_denial_path)
                + test(=handlers::auth::tests::shadow_root_auth_records_pairing_denial)
                + test(=handlers::auth::tests::shadow_root_auth_records_unavailable_owner_read)
                + test(=handlers::ingest::postgres_tests::relay_admin_ban_maps_to_blocked_auth_failure)
                + test(=handlers::ingest::postgres_tests::relay_admin_internal_maps_to_error_not_client_fault)
                + test(=handlers::auth::tests::shadow_root_invalid_nip42_retires_without_record)
                + test(=handlers::auth::tests::nip42_denial_class_separates_internal_failure_from_bad_evidence)
                + test(=handlers::event::tests::fanout_access::owner_only_kinds_keep_only_the_owner)
                + test(=handlers::event::tests::pubsub_fanout::pubsub_owner_only_kinds_reach_only_the_owner)
                + test(=handlers::event::tests::pubsub_fanout::dispatch_owner_only_kinds_reach_only_the_owner)
                + test(=handlers::req::tests::p1a_huddle_liveness_req_barrier_expiry_blocks_query_and_emission)
                + test(=state::tests::f3_cancellation_during_check_terminates_socket_without_waiting_for_check)
                + test(=state::tests::on_not_run_runs_once_on_each_deny_arm_and_never_on_admit)
                + test(=state::tests::conn_manager_disconnect_nip_fi_ignores_unproven_connection)
                + test(=state::tests::conn_manager_disconnect_nip_fi_is_issuer_scoped)
                + test(=state::tests::conn_manager_disconnect_nip_fi_sets_authorization_denied_reason)
                + test(=state::tests::nip_fi_disconnect_audio_is_issuer_scoped)
                + test(=state::tests::nip_fi_owner_disconnect_closes_owned_agent_sockets_on_root_and_audio)
                + test(=state::tests::nip_fi_disconnect_closes_proven_audio_socket_and_sends_policy_close_reason)
                + test(=state::tests::nip_fi_disconnect_closes_target_audio_only_and_preserves_collocated_peer)
                + test(=state::tests::nip_fi_disconnect_does_not_close_different_pubkey_audio_socket)
                + test(=state::tests::nip_fi_disconnect_does_not_close_unproven_audio_socket)
                + test(=state::tests::community_disconnect_then_nip_fi_keeps_community_deleted_reason)
                + test(=state::tests::enforce_end_is_recorded_only_by_the_winning_terminal)
                + test(=state::tests::disconnect_community_wins_reason_losing_nip_fi_does_not_enqueue_frame)
                + test(=state::tests::manager_disconnect_sets_reason_enqueues_frame_then_cancels)
                + test(/^api::nip_fi::/)'
        # Public invite metadata and HTTP media delivery are infra-free.
        cargo nextest run -p colmenis-relay --lib -E 'test(/invite_preview/)'
        # Invitation drain/cutoff boundary contracts are infra-free.
        cargo nextest run -p colmenis-relay --lib -E 'test(/^invite_token::/) + test(/^config::invite_cutoff_tests::/)'
        # Runtime concurrency caps: the flag controller, provider selection and
        # the AUTH shed through handle_auth, whose stub database refuses at
        # once. Infra-free. Keep scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-relay --lib -E 'test(/^concurrency_limits::tests::/) + test(/^feature_flags::tests::/) + test(=handlers::auth::tests::auth_cap_sheds_a_verified_login_with_a_bare_close)'
        # Relay read caches: the admitted-connection index, the shared-read
        # gates (open set, restriction, tenant host), the community-active
        # cache, tenant host cache, the access caches' refill fences and
        # member snapshot age, the
        # overlong-host rejection and the ban disconnect's restriction-cache
        # drop. Infra-free; the
        # database URL refuses at once. Keep scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-relay --lib -E 'test(=state::tests::admitted_index_follows_every_key_change) + test(/^shared_reads::tests::/) + test(/^membership_cache::tests::/) + test(/^community_active::tests::/) + test(=state::tests::concurrent_open_channel_misses_share_the_in_flight_read) + test(/^state::tests::member_channel_invalidation_tests::/) + test(=state::tests::a_member_snapshot_ages_from_its_read_not_its_insert) + test(=state::tests::overlapping_member_reads_cache_the_first_to_finish) + test(=state::tests::an_open_read_that_straddles_an_invalidation_is_not_cached) + test(=state::tests::concurrent_restriction_and_host_misses_share_the_in_flight_read) + test(=tenant::tests::app_state_resolver_serves_fresh_cached_hosts_only) + test(=tenant::tests::an_overlong_host_fails_closed_before_the_resolver) + test(=state::tests::disconnect_drops_the_cached_restriction_row)'
        # Retain partially consumed mesh receives across housekeeping ticks.
        cargo nextest run -p colmenis-relay --lib -E 'test(=mesh_boot::tests::demo_echo_retains_pending_receive_across_housekeeping_ticks)'
        # boot_lifecycle spawns the real relay binary and asserts its startup
        # lifecycle, including that colmenis_startup_phase_* reaches /metrics. Its
        # non-ignored tests need no Postgres or Redis; the Postgres cases are
        # #[ignore]d and stay in the PostgreSQL lane. Keep
        # scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-relay --test boot_lifecycle
        # ACP author-gate and queue tests protect the trust boundary between
        # relay events and agent prompts. They are infra-free; ignored lifecycle
        # tests remain excluded and run in their dedicated integration lanes.
        cargo nextest run -p colmenis-acp --lib
        # Load generator and acceptance probe unit tests; all infra-free (the
        # probe's run against a scripted in-process relay). Keep
        # scripts/run-tests.sh in step.
        cargo nextest run -p colmenis-test-client --lib -E 'test(/^(loadgen|acceptance)::/)'
    else
        ./scripts/run-tests.sh unit
    fi

# Run integration tests only (starts services if needed)
test-integration:
    ./scripts/run-tests.sh integration

# Run PostgreSQL-backed tests (auto-starts Docker services, including OpenSearch,
# matching the CI PostgreSQL lane)
[positional-arguments]
test-postgres *ARGS: _ensure-services
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    export PGHOST="${PGHOST:-localhost}"
    export PGPORT="${PGPORT:-5432}"
    export PGUSER="${PGUSER:-colmenis}"
    export PGPASSWORD="${PGPASSWORD:-colmenis_dev}"
    export REDIS_URL="${REDIS_URL:-redis://localhost:6379}"
    export COLMENIS_POSTGRES_ADMIN_URL="${COLMENIS_POSTGRES_ADMIN_URL:-postgres://${PGUSER}:${PGPASSWORD}@${PGHOST}:${PGPORT}/postgres}"
    export COLMENIS_TEST_OPENSEARCH_URL="${COLMENIS_TEST_OPENSEARCH_URL:-http://localhost:9200}"
    case "${COLMENIS_TEST_OPENSEARCH_URL%/}" in
        http://localhost:9200|http://127.0.0.1:9200)
            "{{justfile_directory()}}/bin/just" _ensure-opensearch
            ;;
    esac
    ./scripts/postgres-test-run.sh "$@"

# Run search integration tests (Postgres FTS + OpenSearch; auto-starts Postgres and OpenSearch)
[positional-arguments]
test-search *ARGS:
    "{{justfile_directory()}}/bin/just" test-postgres -p colmenis-search --tests "$@"

# Enforce-mode upload/publication/read journey (requires PostgreSQL and Redis).
# Uses the isolated PostgreSQL runner, including CLI edits and the target index.
test-media-access:
    "{{justfile_directory()}}/bin/just" test-postgres -p colmenis-relay -p colmenis-db --lib -E 'test(/^api::media_access_postgres_tests::/) | test(effective_edit_uses_target_index) | test(historical_edit_preflight)'

# Regenerate the model-capability normative corpus from the production Rust
# resolver. The corpus is a golden snapshot, never hand-edited: this runs the
# `#[ignore]`d writer test in colmenis-agent, which serializes `resolve()` over the
# inputs-only question table to scripts/normative-corpus.json. Run this after
# any model-capabilities.json edit, then commit the regenerated file. The
# `corpus_matches_generated_snapshot` gate fails CI if the committed file drifts.
regen-model-corpus:
    cargo test -p colmenis-agent --lib model_capabilities::tests::regen_corpus_file -- --ignored --exact

# Real serve->client->inference on this machine (not CI).
mesh-e2e-hardware:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo run -p colmenis-mesh-smoke --example mesh_serve_client_smoke

# Three isolated node processes: trusted member joins and infers; stranger is rejected.
# Uses temp homes and explicit mesh owner keystores. Never reads the Colmenis Keychain.
mesh-e2e-admission:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo run -p colmenis-mesh-smoke --example mesh_admission_smoke

# Full hardware confidence suite: routing, owner admission, and real agent inference.
mesh-e2e-confidence:
    #!/usr/bin/env bash
    set -euo pipefail
    cargo build --release -p colmenis-agent -p colmenis-dev-mcp
    cargo run -p colmenis-mesh-smoke --example mesh_serve_client_smoke
    cargo run -p colmenis-mesh-smoke --example mesh_admission_smoke
    cargo run -p colmenis-mesh-smoke --example mesh_agent_e2e

# ─── Run ──────────────────────────────────────────────────────────────────────

# Start the relay server (auto-starts Docker services if needed)
relay: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    _caller_os_url="${COLMENIS_OPENSEARCH_URL-}"
    _caller_os_preview="${COLMENIS_OPENSEARCH_PREVIEW-}"
    set -o allexport
    source .env
    set +o allexport
    [[ -n "$_caller_os_url" ]] && export COLMENIS_OPENSEARCH_URL="$_caller_os_url"
    [[ -n "$_caller_os_preview" ]] && export COLMENIS_OPENSEARCH_PREVIEW="$_caller_os_preview"
    if [[ -n "{{search}}" ]]; then
        export COLMENIS_OPENSEARCH_URL="${COLMENIS_OPENSEARCH_URL:-http://localhost:9200}"
        export COLMENIS_OPENSEARCH_PREVIEW="${COLMENIS_OPENSEARCH_PREVIEW:-true}"
    fi
    cargo run -p colmenis-relay

# Post one root + N replies (and a few reactions) to the local dev relay, for eyeballing long threads
seed-long-thread replies="187":
    ./scripts/seed-long-thread.sh {{replies}}

# Start the relay with the built web UI served from it
relay-web: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    _caller_os_url="${COLMENIS_OPENSEARCH_URL-}"
    _caller_os_preview="${COLMENIS_OPENSEARCH_PREVIEW-}"
    set -o allexport
    source .env
    set +o allexport
    [[ -n "$_caller_os_url" ]] && export COLMENIS_OPENSEARCH_URL="$_caller_os_url"
    [[ -n "$_caller_os_preview" ]] && export COLMENIS_OPENSEARCH_PREVIEW="$_caller_os_preview"
    if [[ -n "{{search}}" ]]; then
        export COLMENIS_OPENSEARCH_URL="${COLMENIS_OPENSEARCH_URL:-http://localhost:9200}"
        export COLMENIS_OPENSEARCH_PREVIEW="${COLMENIS_OPENSEARCH_PREVIEW:-true}"
    fi
    [[ -d node_modules ]] || pnpm install
    pnpm -C web build
    COLMENIS_WEB_DIR=./web/dist cargo run -p colmenis-relay

# Build and run the private admin dashboard
admin: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    set -o allexport
    source .env
    set +o allexport
    [[ -d node_modules ]] || pnpm install
    pnpm -C admin-web build
    export COLMENIS_ADMIN_HOST="${COLMENIS_ADMIN_HOST:-admin.localhost:3000}"
    export COLMENIS_ADMIN_WEB_DIR="${COLMENIS_ADMIN_WEB_DIR:-{{justfile_directory()}}/admin-web/dist}"
    # Default to disabled auth locally: a NIP-07 signer extension can't be
    # assumed in dev. Disabled mode serves every moderation read (reports,
    # feedback, restrictions, community directory, member profiles, any stored
    # message by ID) to anyone who can reach the relay port and refuses writes
    # and staffing, so it binds the relay to 127.0.0.1 (port from .env)
    # unless the mode is exactly nip98: a padded or misspelled value stays
    # local. Override per run with COLMENIS_ADMIN_AUTH=nip98 (plus
    # RELAY_OPERATOR_PUBKEYS or RELAY_OWNER_PUBKEY) to exercise the
    # authenticated path; that keeps COLMENIS_BIND_ADDR as configured.
    export COLMENIS_ADMIN_AUTH="${COLMENIS_ADMIN_AUTH:-disabled}"
    if [[ "$COLMENIS_ADMIN_AUTH" != nip98 ]]; then
        bind_addr="${COLMENIS_BIND_ADDR:-0.0.0.0:3000}"
        relay_port="${bind_addr##*:}"; [[ -n "$relay_port" ]] || relay_port=3000
        export COLMENIS_BIND_ADDR="127.0.0.1:${relay_port}"
    fi
    echo "Admin dashboard: http://${COLMENIS_ADMIN_HOST}/reports"
    echo "Auth mode: ${COLMENIS_ADMIN_AUTH} (set COLMENIS_ADMIN_AUTH=nip98 to require a signed operator)"
    echo "Relay bind: ${COLMENIS_BIND_ADDR:-0.0.0.0:3000}"
    cargo run -p colmenis-relay

# Seed deterministic reports and product feedback for local admin dashboard review
admin-seed: _ensure-migrations
    ./scripts/seed-admin-dashboard.sh

# Run focused relay and browser checks for the admin dashboard
admin-check: fmt-check
    cargo check -p colmenis-relay --all-targets
    cargo test -p colmenis-relay api::admin
    cargo test -p colmenis-relay router::tests
    pnpm -C admin-web check
    pnpm -C admin-web test:e2e

# Start the relay server in release mode
relay-release: bootstrap _ensure-migrations
    #!/usr/bin/env bash
    set -euo pipefail
    _caller_os_url="${COLMENIS_OPENSEARCH_URL-}"
    _caller_os_preview="${COLMENIS_OPENSEARCH_PREVIEW-}"
    set -o allexport
    source .env
    set +o allexport
    [[ -n "$_caller_os_url" ]] && export COLMENIS_OPENSEARCH_URL="$_caller_os_url"
    [[ -n "$_caller_os_preview" ]] && export COLMENIS_OPENSEARCH_PREVIEW="$_caller_os_preview"
    if [[ -n "{{search}}" ]]; then
        export COLMENIS_OPENSEARCH_URL="${COLMENIS_OPENSEARCH_URL:-http://localhost:9200}"
        export COLMENIS_OPENSEARCH_PREVIEW="${COLMENIS_OPENSEARCH_PREVIEW:-true}"
    fi
    cargo run -p colmenis-relay --release

# ─── Web ─────────────────────────────────────────────────────────────────────

# Run the web frontend dev server (port derived from worktree to avoid collisions)
web:
    #!/usr/bin/env bash
    set -euo pipefail
    [[ -d node_modules ]] || pnpm install
    # Derive a stable port from the worktree root so parallel worktrees do not collide.
    WORKTREE_ROOT=$(git rev-parse --show-toplevel 2>/dev/null || pwd)
    BASE_PORT=$(python3 -c "import hashlib,sys; h=int(hashlib.sha256(sys.argv[1].encode()).hexdigest(), 16); print(10000 + h % 55000)" "$WORKTREE_ROOT")
    export VITE_PORT=$((BASE_PORT + 100))
    export VITE_RELAY_URL="${COLMENIS_RELAY_URL:-ws://localhost:3000}"
    echo "Starting web dev server on port ${VITE_PORT}, relay ${VITE_RELAY_URL}"
    cd {{web_dir}}
    pnpm exec vite --port "${VITE_PORT}" --strictPort

# Run web lint and format checks
web-check:
    cd {{web_dir}} && pnpm check

# Fix web lint and format issues
web-fix:
    cd {{web_dir}} && pnpm exec biome check --write .

# Run web TypeScript checks
web-typecheck:
    cd {{web_dir}} && pnpm typecheck

# Build web frontend assets
web-build:
    cd {{web_dir}} && pnpm build

# Run web browser smoke tests
web-e2e-smoke:
    cd {{web_dir}} && pnpm test:e2e:smoke

# ─── Database ─────────────────────────────────────────────────────────────────

# Apply database migrations
migrate: _ensure-migrations

# ─── Utilities ────────────────────────────────────────────────────────────────

# Remove build artifacts
clean:
    cargo clean

# Check the Rust workspace compiles without producing binaries
check-compile:
    cargo check --workspace --all-targets

# ─── Agent Harness ────────────────────────────────────────────────────────────

# Run a goose agent connected to a Colmenis relay (foreground)
goose relay="ws://localhost:3000" agents="1" heartbeat="0" prompt="" key="$COLMENIS_PRIVATE_KEY":
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    source ./scripts/_goose-env.sh "{{relay}}" "{{key}}" "{{agents}}" "{{heartbeat}}" "{{prompt}}"
    exec env "${env_args[@]}" ./target/release/colmenis-acp

# Run a goose agent in the background (screen session named 'goose-agent-N')
goose-bg relay="ws://localhost:3000" agents="1" heartbeat="0" prompt="" key="$COLMENIS_PRIVATE_KEY":
    #!/usr/bin/env bash
    set -euo pipefail
    export PATH="{{justfile_directory()}}/bin:$PATH"
    source ./scripts/_goose-env.sh "{{relay}}" "{{key}}" "{{agents}}" "{{heartbeat}}" "{{prompt}}"
    screen -dmS goose-agent-{{agents}} bash -c "$(printf '%q ' env "${env_args[@]}") ./target/release/colmenis-acp"
    echo "Agent running in screen session 'goose-agent-{{agents}}'. Attach with: screen -r goose-agent-{{agents}}"

