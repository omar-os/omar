#!/usr/bin/env python3
"""Unit tests for backend_versions.py: which releases are new, and how
results fold into the ledger and the declared range. No network."""
import json
import tempfile
import unittest
from pathlib import Path

import backend_versions as bv


def entry(*versions, broken=()):
    return {"package": "fake", "results": [
        {"version": v, "result": "incompatible" if v in broken else "compatible",
         "date": "d", "commit": "c", "run": "r"} for v in versions]}


class NewVersions(unittest.TestCase):
    def test_only_releases_after_the_newest_recorded_are_new(self):
        published = ["1.0.0", "1.1.0", "1.2.0", "1.3.0", "1.10.0"]
        self.assertEqual(bv.new_versions(published, entry("1.0.0", "1.2.0")),
                         ["1.3.0", "1.10.0"])

    def test_several_in_one_day_are_each_tested(self):
        self.assertEqual(bv.new_versions(["2.0.0", "2.0.1", "2.0.2", "2.0.3"], entry("2.0.0")),
                         ["2.0.1", "2.0.2", "2.0.3"])

    def test_a_recorded_release_is_never_rerun_even_if_incompatible(self):
        self.assertEqual(bv.new_versions(["1.0.0", "1.1.0"], entry("1.0.0", "1.1.0", broken={"1.1.0"})), [])

    def test_prereleases_are_skipped_and_order_is_numeric(self):
        self.assertEqual(bv.new_versions(["0.9.0", "0.10.0-beta.1", "0.10.0", "0.100.0"], entry("0.9.0")),
                         ["0.10.0", "0.100.0"])

    def test_a_backlog_is_worked_off_oldest_first(self):
        published = [f"1.{i}.0" for i in range(30)]
        first = bv.new_versions(published, entry("1.0.0"), limit=5)
        self.assertEqual(first, ["1.1.0", "1.2.0", "1.3.0", "1.4.0", "1.5.0"])
        second = bv.new_versions(published, entry("1.0.0", *first), limit=5)
        self.assertEqual(second[0], "1.6.0")


class Record(unittest.TestCase):
    def test_results_are_recorded_once_with_their_run_and_failures_returned(self):
        ledger = {"claude": entry("2.1.0")}
        results = [
            {"backend": "claude", "version": "2.1.2", "result": "incompatible", "failure": "boom"},
            {"backend": "claude", "version": "2.1.1", "result": "compatible"},
            {"backend": "claude", "version": "2.1.0", "result": "incompatible"},  # already recorded
        ]
        broken = bv.record(ledger, results, "abc123", "https://ci/run/1", "2026-12-21")
        self.assertEqual([b["version"] for b in broken], ["2.1.2"])
        rows = ledger["claude"]["results"]
        self.assertEqual([r["version"] for r in rows], ["2.1.0", "2.1.1", "2.1.2"])
        self.assertEqual(rows[0]["result"], "compatible")
        self.assertEqual(rows[2], {"version": "2.1.2", "result": "incompatible", "date": "2026-12-21",
                                   "commit": "abc123", "run": "https://ci/run/1", "failure": "boom"})
        # Max moves to the newest compatible, never onto a broken release.
        self.assertEqual(bv.newest_compatible(ledger["claude"]), "2.1.1")
        self.assertEqual(bv.newest_recorded(ledger["claude"]), "2.1.2")

    def test_the_declared_max_is_rewritten_in_place(self):
        with tempfile.TemporaryDirectory() as root:
            source = Path(root, "src/backend/claude")
            source.mkdir(parents=True)
            (source / "mod.rs").write_text(
                'Some(super::version::Tested {\n    min: "2.1.274",\n    max: "2.1.310",\n})\n')
            old = bv.ROOT
            bv.ROOT = Path(root)
            try:
                bv.declare_max("claude", "2.1.360")
                self.assertEqual(bv.declared("claude"), ("2.1.274", "2.1.360"))
            finally:
                bv.ROOT = old

    def test_a_backend_without_a_suite_is_not_planned(self):
        planned = {row["backend"] for row in bv.plan("bounds", bv.load())}
        self.assertEqual(planned, set(bv.SUITES))
        self.assertNotIn("opencode", planned)

    def test_the_committed_ledger_matches_each_declaration(self):
        for backend, entry_ in bv.load().items():
            low, high = bv.declared(backend)
            self.assertEqual(bv.newest_compatible(entry_), high, backend)
            self.assertIn(low, bv.recorded(entry_), backend)
            json.dumps(entry_)


if __name__ == "__main__":
    unittest.main()
