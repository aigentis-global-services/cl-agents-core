"""Tests for scripts/ci_changes.py (run by the Rust lint lane of ci.yml)."""

import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))

from ci_changes import closure, classify, workspace_crates  # noqa: E402

ROOT = Path(__file__).resolve().parent.parent
POSTGRES = {"crates/colmenis-db/", "crates/colmenis-core/"}
RELAY = {"crates/colmenis-relay/", "crates/colmenis-db/", "crates/colmenis-core/"}
NONE = {"rust": False, "deps": False, "postgres": False, "relay": False, "full": False}
ALL = {"rust": True, "deps": True, "postgres": True, "relay": True, "full": True}


def lanes(*files, event="pull_request", postgres=POSTGRES, idle=False):
    return classify(list(files), event, postgres, RELAY, idle=idle)


class ClassifyTest(unittest.TestCase):
    def test_documentation_alone_runs_nothing(self):
        self.assertEqual(lanes("README.md", "docs/a.md", "PLANS/x.md", "LICENSE"), NONE)

    def test_images_charts_and_web_run_nothing(self):
        self.assertEqual(
            lanes("Dockerfile.sprig", "deploy/charts/x.yaml", "web/src/a.ts",
                  ".github/workflows/colmenis-images.yml"),
            NONE,
        )

    def test_a_crate_outside_both_closures_runs_only_the_rust_lane(self):
        self.assertEqual(
            lanes("crates/colmenis-agent/src/lib.rs"),
            {**NONE, "rust": True},
        )

    def test_a_relay_crate_runs_the_relay_lane(self):
        self.assertEqual(
            lanes("crates/colmenis-relay/src/lib.rs"),
            {**NONE, "rust": True, "relay": True},
        )

    def test_a_database_crate_runs_both_integration_lanes(self):
        self.assertEqual(
            lanes("crates/colmenis-db/src/lib.rs"),
            {**NONE, "rust": True, "postgres": True, "relay": True},
        )

    def test_schema_lock_and_workflow_run_every_build_lane(self):
        for file in ("schema/schema.sql", "migrations/0001.sql", "Cargo.lock",
                     ".github/workflows/ci.yml", "rust-toolchain.toml"):
            result = lanes(file)
            self.assertTrue(result["rust"] and result["postgres"] and result["relay"], file)

    def test_manifests_select_cargo_deny(self):
        self.assertTrue(lanes("crates/colmenis-agent/Cargo.toml")["deps"])
        self.assertTrue(lanes("deny.toml")["deps"])
        self.assertFalse(lanes("crates/colmenis-agent/src/lib.rs")["deps"])

    def test_lane_tooling_selects_its_lane(self):
        self.assertTrue(lanes("scripts/postgres-test-wrapper.sh")["postgres"])
        self.assertTrue(lanes("docker-compose.yml")["relay"])
        self.assertFalse(lanes("docker-compose.yml")["postgres"])

    def test_failed_discovery_selects_postgres_for_any_rust_change(self):
        self.assertTrue(lanes("crates/colmenis-agent/src/lib.rs", postgres=None)["postgres"])

    def test_pushes_to_main_skip_the_integration_lanes(self):
        self.assertEqual(
            lanes("crates/colmenis-db/src/lib.rs", "Cargo.lock", event="push"),
            {**NONE, "rust": True, "deps": True},
        )

    def test_the_nightly_run_covers_the_integration_lanes_when_main_moved(self):
        self.assertEqual(
            lanes(event="schedule"),
            {**NONE, "deps": True, "postgres": True, "relay": True},
        )
        self.assertEqual(lanes(event="schedule", idle=True), NONE)

    def test_merge_queue_manual_runs_and_empty_diffs_select_everything(self):
        self.assertEqual(lanes("README.md", event="merge_group"), ALL)
        self.assertEqual(lanes("README.md", event="workflow_dispatch"), ALL)
        self.assertEqual(lanes(), ALL)


class WorkspaceTest(unittest.TestCase):
    def test_the_relay_closure_follows_workspace_dependencies(self):
        crates = workspace_crates(ROOT)
        dirs = closure(crates, {"colmenis-relay"})
        self.assertIn("crates/colmenis-relay/", dirs)
        self.assertIn("crates/colmenis-db/", dirs)
        self.assertIn("crates/colmenis-core/", dirs)
        self.assertNotIn("crates/sprig/", dirs)


if __name__ == "__main__":
    unittest.main()
