#!/usr/bin/env python3
"""Decide which CI lanes a change needs (.github/workflows/ci.yml).

Usage in CI: python3 scripts/ci_changes.py BASE HEAD. The event comes from
EVENT_NAME and the result is appended to GITHUB_OUTPUT as key=true|false.

Lanes:
  rust      fmt, clippy and the infra-free unit tests (`just test-unit`).
            Every change except documentation and files no Rust build reads.
  deps      cargo-deny. Dependency manifests, the lock file and deny.toml.
  postgres  the isolated PostgreSQL lane (scripts/postgres-test-run.sh).
            Changes to a crate that a package with PostgreSQL tests depends
            on, to the schema or migrations, or to the lane's own tooling.
  relay     the relay integration lane (Postgres, Redis and MinIO from
            docker-compose.yml, a running relay, the ignored external-infra
            and end-to-end tests). Changes to a crate the relay, the test
            client or the tested backend crates depend on, or to its tooling.
  full      every lane: the merge queue and manual runs.

The two integration lanes are the expensive ones: pull requests and the merge
queue run them when selected, pushes to main never do, and the nightly run
(only when main moved in the last 26 hours) runs them together with cargo-deny,
which also catches advisories published after a merge.

Anything it cannot classify (a failed diff) selects every lane. Crate
dependencies are read from the workspace manifests, so a new crate or a new
path dependency needs no change here.
"""

from __future__ import annotations

import os
import re
import subprocess
import sys
import tomllib
from pathlib import Path

FULL_EVENTS = {"merge_group", "workflow_dispatch"}

# Packages whose tests the relay integration lane runs.
RELAY_PACKAGES = {
    "colmenis-relay",
    "colmenis-test-client",
    "git-credential-nostr",
    "colmenis-pubsub",
    "colmenis-relay-mesh",
}

DOCS = re.compile(
    r"^(docs/|PLANS/|\.github/ISSUE_TEMPLATE/|\.vscode/|LICENSE|NOTICE|CODEOWNERS)"
    r"|^[^/]+\.md$"
)

# Files no Rust build, test or test script reads: container images and charts
# (colmenis-images.yml builds them), the web clients, other workflows.
NOT_RUST = re.compile(
    r"^(web/|admin-web/|deploy/|perf/|previews/|examples/|patches/|\.intersect/)"
    r"|^Dockerfile|^\.dockerignore$|^docker-compose\.harness\.yml$"
    r"|^(package\.json|pnpm-lock\.yaml|pnpm-workspace\.yaml|biome\.json|lefthook\.yml"
    r"|renovate\.json|ct\.yaml|prometheus\.yml|preview-features\.json)$"
    r"|^\.github/workflows/(?!ci\.yml$)"
    r"|^scripts/(sprig-entrypoint\.sh|test-sprig[a-z-]*\.sh|build-sprig\.sh"
    r"|ci-mesh-lifecycle-smoke\.sh|check-pr-image-urls\.sh)$"
)

# Inputs every build lane shares: toolchain, workspace manifest and lock,
# cargo and nextest configuration, Hermit pins, this selector and the workflow.
SHARED = re.compile(
    r"^(Cargo\.toml|Cargo\.lock|rust-toolchain\.toml|\.cargo/|\.config/|bin/"
    r"|\.github/workflows/ci\.yml$|scripts/ci_changes\.py$|scripts/test_ci_changes\.py$)"
)

DEPS = re.compile(r"(^|/)Cargo\.(toml|lock)$|^deny\.toml$|^bin/\.cargo-deny")

SCHEMA = re.compile(
    r"^(migrations/|schema/|\.pgschemaignore$|bin/\.pgschema|scripts/[^/]+\.sql$)"
)

POSTGRES_TOOLING = re.compile(
    r"^scripts/(postgres-test-[a-z-]+\.sh|check-postgres-test-discovery\.py"
    r"|test-postgres-test-[a-z-]+\.sh)$"
)

RELAY_TOOLING = re.compile(
    r"^(docker-compose\.yml$|scripts/start-relay-for-tests\.sh$|test-fixtures/)"
)


def workspace_crates(root: Path) -> dict[str, tuple[str, set[str]]]:
    """Map each workspace package to (its directory, its workspace dependencies)."""
    manifests = sorted(root.glob("crates/*/Cargo.toml"))
    names = {}
    for manifest in manifests:
        package = tomllib.loads(manifest.read_text())["package"]["name"]
        names[package] = manifest.parent.relative_to(root).as_posix() + "/"
    crates = {}
    for package, directory in names.items():
        data = tomllib.loads((root / directory / "Cargo.toml").read_text())
        deps = set()
        tables = [data]
        tables += [t for t in data.get("target", {}).values() if isinstance(t, dict)]
        for table in tables:
            for section in ("dependencies", "dev-dependencies", "build-dependencies"):
                for key, value in table.get(section, {}).items():
                    name = value.get("package", key) if isinstance(value, dict) else key
                    if name in names:
                        deps.add(name)
        crates[package] = (directory, deps)
    return crates


def closure(crates: dict[str, tuple[str, set[str]]], roots: set[str]) -> set[str]:
    """Directories of the given packages and every workspace crate they depend on."""
    seen: set[str] = set()
    stack = [r for r in roots if r in crates]
    while stack:
        package = stack.pop()
        if package in seen:
            continue
        seen.add(package)
        stack.extend(crates[package][1] - seen)
    return {crates[p][0] for p in seen}


def postgres_packages(root: Path) -> set[str]:
    result = subprocess.run(
        [sys.executable, "scripts/check-postgres-test-discovery.py", "--print-packages", "crates"],
        cwd=root,
        capture_output=True,
        text=True,
    )
    if result.returncode != 0:
        # The PostgreSQL lane validates discovery itself and reports the error;
        # select it so the failure is not skipped.
        print(result.stdout + result.stderr, file=sys.stderr)
        return set()
    return set(result.stdout.split())


def classify(
    files: list[str],
    event: str,
    postgres_dirs: set[str] | None,
    relay_dirs: set[str],
    idle: bool = False,
) -> dict[str, bool]:
    """postgres_dirs is None when discovery failed: then any Rust change selects it."""
    if event == "schedule":
        nightly = not idle
        return {"rust": False, "deps": nightly, "postgres": nightly, "relay": nightly,
                "full": False}
    if event in FULL_EVENTS or not files:
        return {"rust": True, "deps": True, "postgres": True, "relay": True, "full": True}
    changed = [f for f in files if not DOCS.search(f)]
    rust = [f for f in changed if not NOT_RUST.search(f)]

    def touches(dirs: set[str]) -> bool:
        return any(f.startswith(tuple(dirs)) for f in rust) if dirs else False

    shared = any(SHARED.search(f) or SCHEMA.search(f) for f in rust)
    postgres = (
        shared
        or any(POSTGRES_TOOLING.search(f) for f in rust)
        or (bool(rust) if postgres_dirs is None else touches(postgres_dirs))
    )
    relay = shared or any(RELAY_TOOLING.search(f) for f in rust) or touches(relay_dirs)
    if event == "push":
        postgres = relay = False
    return {
        "rust": bool(rust),
        "deps": any(DEPS.search(f) for f in changed),
        "postgres": bool(rust) and postgres,
        "relay": bool(rust) and relay,
        "full": False,
    }


def main() -> int:
    base, head = sys.argv[1:3]
    root = Path(__file__).resolve().parent.parent
    event = os.environ.get("EVENT_NAME", "")
    files: list[str] = []
    if event not in FULL_EVENTS and event != "schedule":
        diff = subprocess.run(
            ["git", "diff", "--name-only", base, head], cwd=root, capture_output=True, text=True
        )
        if diff.returncode == 0:
            files = [f for f in diff.stdout.splitlines() if f]
        else:
            print(diff.stderr, file=sys.stderr)
    crates = workspace_crates(root)
    packages = postgres_packages(root)
    postgres_dirs = closure(crates, packages) if packages else None
    lanes = classify(
        files,
        event,
        postgres_dirs,
        closure(crates, RELAY_PACKAGES),
        idle=os.environ.get("MAIN_IDLE") == "true",
    )
    print("\n".join(files))
    lines = [f"{key}={str(value).lower()}" for key, value in lanes.items()]
    print("\n".join(lines))
    output = os.environ.get("GITHUB_OUTPUT")
    if output:
        with open(output, "a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    return 0


if __name__ == "__main__":
    sys.exit(main())
