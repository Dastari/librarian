"""Regression coverage for the #88 packaged-release validation harness and runbook.

Everything runs in isolated temporary directories with synthetic fixtures only:
nothing is installed, no real systemd/NAS/live services/secrets are touched, and
no external downloads occur.

    python3 -m unittest discover -s deploy/tests -v
"""

from __future__ import annotations

import hashlib
import importlib.machinery
import importlib.util
import io
import json
import os
import shutil
import subprocess
import sys
import tarfile
import tempfile
import textwrap
import unittest
from unittest import mock
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEPLOY = REPO / "deploy"
HARNESS = DEPLOY / "scripts" / "librarian-release-validate"
RELEASE_SCRIPT = DEPLOY / "scripts" / "librarian-release"
ROLLBACK_RUNBOOK = REPO / "docs" / "release-rollback-runbook.md"
VALIDATION_DOC = REPO / "docs" / "release-validation.md"


def load_harness_module():
    loader = importlib.machinery.SourceFileLoader("librarian_release_validate", str(HARNESS))
    spec = importlib.util.spec_from_loader(loader.name, loader)
    assert spec is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules[loader.name] = module
    loader.exec_module(module)
    return module


MOD = load_harness_module()


def make_tarball(path: Path, entries: list[tuple[str, bytes, str]]) -> Path:
    """Create a .tar.gz with (name, content, kind='file'|'symlink') entries."""
    with tarfile.open(path, "w:gz") as archive:
        for name, data, kind in entries:
            info = tarfile.TarInfo(name=name)
            if kind == "symlink":
                info.type = tarfile.SYMTYPE
                info.linkname = data.decode("utf-8")
                archive.addfile(info)
            else:
                info.size = len(data)
                info.mode = 0o755
                archive.addfile(info, io.BytesIO(data))
    return path


class ArtefactVerificationTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_valid_tarball_and_sha256sums_pass(self) -> None:
        tar = make_tarball(
            self.root / "librarian-0.6.0-linux-x86_64.tar.gz",
            [("librarian", b"#!/bin/sh\necho ok\n", "file")],
        )
        digest = hashlib.sha256(tar.read_bytes()).hexdigest()
        sums = self.root / "SHA256SUMS"
        sums.write_text(f"{digest}  {tar.name}\n", encoding="utf-8")

        result = MOD.verify_tarball_artefact(tar, sums)
        self.assertEqual(result["sha256"], digest)
        self.assertTrue(result["checksum_verified"])

    def test_checksum_mismatch_and_missing_entry_are_rejected(self) -> None:
        tar = make_tarball(
            self.root / "librarian-0.6.0-linux-x86_64.tar.gz",
            [("librarian", b"#!/bin/sh\necho ok\n", "file")],
        )
        bad_sums = self.root / "SHA256SUMS.bad"
        bad_sums.write_text(f"{'0' * 64}  {tar.name}\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "checksum mismatch"):
            MOD.verify_tarball_artefact(tar, bad_sums)

        missing_sums = self.root / "SHA256SUMS.missing"
        missing_sums.write_text(f"{'a' * 64}  other-file.tar.gz\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "missing from"):
            MOD.verify_tarball_artefact(tar, missing_sums)

    def test_malformed_or_duplicate_sha256sums_rejected(self) -> None:
        malformed = self.root / "SHA256SUMS.malformed"
        malformed.write_text("not-a-digest  librarian.tar.gz\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "malformed"):
            MOD.parse_sha256sums(malformed)

        duplicate = self.root / "SHA256SUMS.dup"
        duplicate.write_text(f"{'a' * 64}  dup.tar.gz\n{'b' * 64}  dup.tar.gz\n", encoding="utf-8")
        with self.assertRaisesRegex(ValueError, "duplicate entry"):
            MOD.parse_sha256sums(duplicate)

    def test_unsafe_tarball_members_are_rejected(self) -> None:
        traversal = make_tarball(
            self.root / "traversal.tar.gz",
            [("../escape", b"bad", "file"), ("librarian", b"ok", "file")],
        )
        with self.assertRaisesRegex(ValueError, "unsafe archive member path"):
            MOD.verify_tarball_artefact(traversal)

        symlink = make_tarball(
            self.root / "symlink.tar.gz",
            [("librarian", b"/bin/sh", "symlink")],
        )
        with self.assertRaisesRegex(ValueError, "must not be a link"):
            MOD.verify_tarball_artefact(symlink)

        empty = make_tarball(
            self.root / "empty.tar.gz",
            [("librarian", b"", "file")],
        )
        with self.assertRaisesRegex(ValueError, "empty"):
            MOD.verify_tarball_artefact(empty)

        wrong_name = make_tarball(
            self.root / "wrong.tar.gz",
            [("bin/librarian", b"ok", "file")],
        )
        with self.assertRaisesRegex(ValueError, "no top-level regular 'librarian' binary"):
            MOD.verify_tarball_artefact(wrong_name)


class SecretRedactionAndSafetyGuardTests(unittest.TestCase):
    def test_secret_scanner_detects_envelopes_keys_and_literals(self) -> None:
        self.assertEqual(MOD.scan_for_leaked_secrets("Restored copy ready: 2 encrypted value(s) readable."), [])
        self.assertTrue(MOD.scan_for_leaked_secrets("leaked v2:YWJjZGVmZ2hpamtsbW5vcA=="))
        self.assertTrue(MOD.scan_for_leaked_secrets("LIBRARIAN_JWT_SECRET=deadbeef"))
        self.assertTrue(MOD.scan_for_leaked_secrets("LIBRARIAN_SOURCE_CREDENTIAL_KEY=secretvalue"))
        self.assertTrue(MOD.scan_for_leaked_secrets("-----BEGIN PRIVATE KEY-----"))
        self.assertTrue(
            MOD.scan_for_leaked_secrets("output with SYNTH_KEY_123", extra_forbidden=("SYNTH_KEY_123",))
        )

    def test_mount_smoke_does_not_prove_scan_recovery_or_host_settings(self) -> None:
        args = MOD.build_parser().parse_args([
            "--mode", "host", "--confirm-host-changes", "--tarball", "fixture.tar.gz",
            "--version", "1", "--nas", "/synthetic",
        ])
        smoke = subprocess.CompletedProcess([], 0, stdout="", stderr="")
        with (
            mock.patch.object(MOD, "check_systemd_units"),
            mock.patch.object(MOD, "verify_tarball_artefact", return_value={"sha256": "a" * 64}),
            mock.patch.object(MOD, "git_head_sha", return_value="fixture"),
            mock.patch.object(MOD.subprocess, "run", return_value=smoke),
        ):
            checks, meta = MOD.run_host_suite(args)
        statuses = {c.check_id: c.status for c in checks}
        self.assertEqual(statuses["lifecycle.install_activate_smoke"], MOD.STATUS_PASS)
        self.assertEqual(statuses["nas.isolated_scan_auto_org_off"], MOD.STATUS_PENDING_CLEAN_HOST)
        self.assertEqual(statuses["safety.invariants"], MOD.STATUS_PENDING_CLEAN_HOST)
        self.assertEqual(meta["invariants"]["automatic_organisation"], "UNVERIFIED")
        self.assertEqual(meta["invariants"]["explorer_mode"], "UNVERIFIED")

    def test_host_mode_requires_explicit_confirmation(self) -> None:
        proc = subprocess.run(
            [str(HARNESS), "--mode", "host", "--tarball", "/nonexistent.tar.gz", "--version", "0.6.0"],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("--confirm-host-changes", proc.stderr)

    def test_auto_organisation_flag_is_always_refused(self) -> None:
        proc = subprocess.run(
            [str(HARNESS), "--mode", "fixture", "--no-transcode", "--enable-auto-organisation"],
            capture_output=True,
            text=True,
            check=False,
            timeout=30,
        )
        self.assertEqual(proc.returncode, 2)
        self.assertIn("automatic organisation must stay OFF", proc.stderr)


class AcceptanceFlowCompatibilityTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_playback_results_ingestion_pass_and_fail(self) -> None:
        good_json = self.root / "results-pass.json"
        good_json.write_text(
            json.dumps(
                {
                    "qualification": "Real Chromium media decode and API persistence; physical devices remain separate",
                    "results": [
                        {"name": "direct play decode and byte ranges", "passed": True, "elapsedMs": 1990},
                        {"name": "unknown-duration PGS burn-in", "passed": True, "elapsedMs": 16050},
                    ],
                }
            ),
            encoding="utf-8",
        )
        ok = MOD.evaluate_playback_results(good_json)
        self.assertEqual(ok.status, MOD.STATUS_PASS)
        self.assertEqual(ok.evidence["passed"], 2)
        self.assertEqual(ok.evidence["total"], 2)

        bad_json = self.root / "results-fail.json"
        bad_json.write_text(
            json.dumps(
                {
                    "results": [
                        {"name": "direct play", "passed": True, "elapsedMs": 100},
                        {"name": "slow seek 503 recovery", "passed": False, "elapsedMs": 5000},
                    ]
                }
            ),
            encoding="utf-8",
        )
        fail = MOD.evaluate_playback_results(bad_json)
        self.assertEqual(fail.status, MOD.STATUS_FAIL)
        self.assertIn("slow seek 503 recovery", fail.summary)

    def test_acquisition_log_ingestion_pass_and_incomplete(self) -> None:
        full_log = self.root / "acq-pass.log"
        full_log.write_text(
            "\n".join(f"test {name} ... ok" for name in MOD.ACQUISITION_TEST_NAMES) + "\n",
            encoding="utf-8",
        )
        ok = MOD.evaluate_acquisition_results(full_log)
        self.assertEqual(ok.status, MOD.STATUS_PASS)
        self.assertEqual(len(ok.evidence["passed"]), 5)

        partial_log = self.root / "acq-partial.log"
        partial_log.write_text(
            f"test {MOD.ACQUISITION_TEST_NAMES[0]} ... ok\n"
            f"test {MOD.ACQUISITION_TEST_NAMES[1]} ... FAILED\n",
            encoding="utf-8",
        )
        fail = MOD.evaluate_acquisition_results(partial_log)
        self.assertEqual(fail.status, MOD.STATUS_FAIL)
        self.assertIn("failed:", fail.summary)
        self.assertIn("missing:", fail.summary)


class FixtureHarnessEndToEndTests(unittest.TestCase):
    def setUp(self) -> None:
        self.tmp = tempfile.TemporaryDirectory()
        self.root = Path(self.tmp.name)

    def tearDown(self) -> None:
        self.tmp.cleanup()

    def test_fixture_harness_executes_and_writes_truthful_evidence_bundle(self) -> None:
        out_dir = self.root / "evidence"
        args = [str(HARNESS), "--mode", "fixture", "--output-dir", str(out_dir)]
        if shutil.which("ffmpeg") is None or shutil.which("ffprobe") is None:
            args.append("--no-transcode")
        proc = subprocess.run(args, capture_output=True, text=True, check=False, timeout=180)
        self.assertEqual(proc.returncode, 0, proc.stdout + "\n" + proc.stderr)

        evidence_json = out_dir / "evidence.json"
        evidence_md = out_dir / "evidence.md"
        self.assertTrue(evidence_json.is_file())
        self.assertTrue(evidence_md.is_file())

        data = json.loads(evidence_json.read_text(encoding="utf-8"))
        meta = data["meta"]
        self.assertEqual(meta["mode"], "fixture")
        self.assertEqual(meta["issue"], "Dastari/librarian#88")
        self.assertEqual(meta["invariants"]["automatic_organisation"], "OFF")
        self.assertEqual(meta["invariants"]["explorer_mode"], "READ_ONLY")
        self.assertFalse(meta["invariants"]["host_modified"])
        self.assertTrue(meta["invariants"]["synthetic_fixtures_only"])

        by_id = {entry["check_id"]: entry for entry in data["checks"]}
        # All synthetic-fixture checks must PASS.
        for cid in (
            "packaging.systemd_units",
            "artefact.checksum_and_tarball",
            "lifecycle.install_activate_smoke",
            "lifecycle.upgrade_and_auto_rollback",
            "lifecycle.manual_rollback",
            "backup.offline_restore_and_check",
            "safety.invariants",
        ):
            self.assertEqual(by_id[cid]["status"], MOD.STATUS_PASS, f"{cid}: {by_id[cid]}")

        # Unexecuted clean-host, unintegrated and hardware checks must NEVER be falsely marked PASS.
        self.assertEqual(by_id["host.clean_install_boot_crash_sigterm"]["status"], MOD.STATUS_PENDING_CLEAN_HOST)
        self.assertEqual(by_id["nas.isolated_scan_auto_org_off"]["status"], MOD.STATUS_PENDING_CLEAN_HOST)
        self.assertEqual(
            by_id["acquisition.scheduled_premiere_and_recovery"]["status"], MOD.STATUS_PENDING_INTEGRATION
        )
        self.assertEqual(by_id["playback.chromium_acceptance"]["status"], MOD.STATUS_PENDING_INTEGRATION)
        self.assertEqual(by_id["hardware.gpu_transcode_and_devices"]["status"], MOD.STATUS_UNVERIFIED_HARDWARE)

        # Ensure zero leaked secrets in either output format.
        combined = evidence_json.read_text(encoding="utf-8") + evidence_md.read_text(encoding="utf-8")
        self.assertEqual(MOD.scan_for_leaked_secrets(combined), [])
        self.assertNotIn("SYNTHETIC_FIXTURE_JWT_SECRET", combined)
        self.assertNotIn("SYNTHETIC_FIXTURE_CRED_KEY", combined)

    def test_strict_release_gate_blocks_while_clean_host_or_integration_checks_pending(self) -> None:
        proc = subprocess.run(
            [str(HARNESS), "--mode", "fixture", "--no-transcode", "--strict-release-gate"],
            capture_output=True,
            text=True,
            check=False,
            timeout=120,
        )
        self.assertEqual(proc.returncode, 1)
        self.assertIn("strict release gate blocked", proc.stderr)
        self.assertIn("host.clean_install_boot_crash_sigterm", proc.stderr)
        self.assertIn("playback.chromium_acceptance", proc.stderr)

    def test_schema_incompatible_rollback_fails_closed_with_restore_guidance(self) -> None:
        """If the older binary cannot start after a schema-changing upgrade, rollback fails with restore guidance."""
        prefix = self.root / "opt"
        fake_systemctl = self.root / "systemctl"
        fake_systemctl.write_text("#!/bin/sh\nexit 0\n", encoding="utf-8")
        fake_systemctl.chmod(0o755)

        v1_bin = self.root / "librarian-1.0.0"
        v1_bin.write_text("#!/bin/sh\n# SCHEMA_INCOMPATIBLE\n", encoding="utf-8")
        v2_bin = self.root / "librarian-1.1.0"
        v2_bin.write_text("#!/bin/sh\n# BROKEN\n", encoding="utf-8")

        env = {
            **os.environ,
            "LIBRARIAN_PREFIX": str(prefix),
            "SYSTEMCTL": str(fake_systemctl),
            "LIBRARIAN_BACKUP_UNIT": "",
            "LIBRARIAN_HEALTH_TIMEOUT": "3",
        }
        subprocess.run(
            [str(RELEASE_SCRIPT), "install", str(v1_bin), "1.0.0"], env=env, capture_output=True, check=True
        )
        subprocess.run(
            [str(RELEASE_SCRIPT), "install", str(v2_bin), "1.1.0"], env=env, capture_output=True, check=True
        )
        subprocess.run(
            [str(RELEASE_SCRIPT), "activate", "1.0.0"], env=env, capture_output=True, check=True
        )

        with MOD.FixtureHealthServer(prefix) as health:
            env["LIBRARIAN_HEALTH_URL"] = f"{health.url}/api/healthz"
            res = subprocess.run(
                [str(RELEASE_SCRIPT), "upgrade", "1.1.0"],
                capture_output=True,
                text=True,
                env=env,
                check=False,
                timeout=60,
            )
        self.assertNotEqual(res.returncode, 0)
        self.assertIn("restore the pre-upgrade backup", res.stderr)
        self.assertEqual(os.readlink(prefix / "current"), "releases/1.0.0")


class ReleaseValidationDocumentationTests(unittest.TestCase):
    def test_rollback_runbook_and_evidence_matrix_exist_and_cover_required_contracts(self) -> None:
        self.assertTrue(ROLLBACK_RUNBOOK.is_file(), "missing docs/release-rollback-runbook.md")
        self.assertTrue(VALIDATION_DOC.is_file(), "missing docs/release-validation.md")

        runbook = ROLLBACK_RUNBOOK.read_text(encoding="utf-8")
        for needle in (
            "librarian-release rollback",
            "backup restore",
            "backup check",
            "--record-for",
            "schema plan",
            "schema apply",
            "Automatic organisation",
            "Explorer",
        ):
            self.assertIn(needle, runbook, f"rollback runbook missing {needle!r}")

        doc = VALIDATION_DOC.read_text(encoding="utf-8")
        for needle in (
            "#88",
            "#89",
            "#100",
            "#104",
            "#108",
            "PENDING_CLEAN_HOST",
            "PENDING_INTEGRATION",
            "UNVERIFIED_HARDWARE",
            "Automatic organisation",
            "Explorer",
            "librarian-release-validate",
        ):
            self.assertIn(needle, doc, f"release validation doc missing {needle!r}")


if __name__ == "__main__":
    unittest.main()
