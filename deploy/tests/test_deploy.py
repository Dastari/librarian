"""Tests for the production service packaging in deploy/.

Everything runs in temporary directories with stand-ins for systemctl, systemd-run and the
Librarian binary: nothing is installed, no unit is loaded and no host setting changes.

    python3 -m unittest discover -s deploy/tests -v
"""

from __future__ import annotations

import fcntl
import hashlib
import http.server
import json
import os
import re
import shutil
import socket
import stat
import subprocess
import tarfile
import tempfile
import textwrap
import threading
import unittest
from pathlib import Path

REPO = Path(__file__).resolve().parents[2]
DEPLOY = REPO / "deploy"
UNIT = DEPLOY / "systemd" / "librarian.service"
BACKUP_UNIT = DEPLOY / "systemd" / "librarian-backup.service"
UPDATER_UNIT = DEPLOY / "systemd" / "librarian-updater.service"
UPDATER_PATH = DEPLOY / "systemd" / "librarian-updater.path"
ENV_EXAMPLE = DEPLOY / "systemd" / "librarian.env.example"
DROP_INS = DEPLOY / "systemd" / "librarian.service.d.examples"
RELEASE = DEPLOY / "scripts" / "librarian-release"
UPDATER = DEPLOY / "scripts" / "librarian-updater"
SMOKE = DEPLOY / "scripts" / "librarian-smoke"
BACKEND_SRC = REPO / "backend" / "src"


def parse_unit(path: Path) -> dict[str, dict[str, list[str]]]:
    """Section -> key -> every value, in order (systemd keys may repeat)."""
    sections: dict[str, dict[str, list[str]]] = {}
    current = None
    for raw in path.read_text().splitlines():
        line = raw.strip()
        if not line or line.startswith(("#", ";")):
            continue
        if line.startswith("[") and line.endswith("]"):
            current = sections.setdefault(line[1:-1], {})
            continue
        assert current is not None, f"{path}: key outside a section: {line}"
        key, _, value = line.partition("=")
        current.setdefault(key.strip(), []).append(value.strip())
    return sections


def one(section: dict[str, list[str]], key: str) -> str:
    values = section.get(key)
    assert values, f"{key} is not set"
    return values[-1]


def backend_env_vars() -> set[str]:
    names: set[str] = set()
    pattern = re.compile(r'(?:env::var|env_var|env_bool)\(\s*"([A-Z][A-Z0-9_]*)"')
    # Backup verification tries a list of key names in priority order.
    fallback = re.compile(
        r'for\s+(\w+)\s+in\s+\[([\s"A-Z0-9_,]+)\]\s*\{\s*'
        r'if let Ok\(\w+\) = std::env::var\(\1\)'
    )
    for path in BACKEND_SRC.rglob("*.rs"):
        source = path.read_text(errors="replace")
        names.update(pattern.findall(source))
        for _, keys in fallback.findall(source):
            names.update(re.findall(r'"([A-Z][A-Z0-9_]*)"', keys))
    return names


# ---------------------------------------------------------------------------------------------
# Unit configuration
# ---------------------------------------------------------------------------------------------


class UnitHardeningTests(unittest.TestCase):
    def setUp(self) -> None:
        self.unit = parse_unit(UNIT)
        self.service = self.unit["Service"]

    def test_runs_as_a_dedicated_non_root_identity(self) -> None:
        self.assertEqual(one(self.service, "User"), "librarian")
        self.assertEqual(one(self.service, "Group"), "librarian")
        self.assertNotIn("DynamicUser", self.service)
        sysusers = (DEPLOY / "sysusers.d" / "librarian.conf").read_text()
        self.assertRegex(sysusers, r"(?m)^u\s+librarian\s+-\s+.*\s/usr/sbin/nologin$")

    def test_holds_no_privileges(self) -> None:
        self.assertEqual(one(self.service, "NoNewPrivileges"), "yes")
        self.assertEqual(one(self.service, "CapabilityBoundingSet"), "")
        self.assertEqual(one(self.service, "AmbientCapabilities"), "")
        for key in ("RestrictSUIDSGID", "LockPersonality", "RestrictRealtime", "RestrictNamespaces"):
            self.assertEqual(one(self.service, key), "yes", key)

    def test_only_state_and_cache_directories_are_writable(self) -> None:
        self.assertEqual(one(self.service, "ProtectSystem"), "strict")
        self.assertEqual(one(self.service, "ProtectHome"), "yes")
        self.assertEqual(one(self.service, "PrivateTmp"), "yes")
        self.assertEqual(one(self.service, "PrivateDevices"), "yes")
        self.assertEqual(one(self.service, "StateDirectory"), "librarian")
        self.assertEqual(one(self.service, "CacheDirectory"), "librarian")
        self.assertNotIn("ReadWritePaths", self.service, "extra writable paths belong in host drop-ins")
        self.assertEqual(one(self.service, "WorkingDirectory"), "/var/lib/librarian")
        self.assertEqual(one(self.service, "UMask"), "0027")

    def test_kernel_and_system_call_surface_is_limited(self) -> None:
        for key in (
            "ProtectKernelTunables",
            "ProtectKernelModules",
            "ProtectKernelLogs",
            "ProtectControlGroups",
            "ProtectClock",
            "ProtectHostname",
        ):
            self.assertEqual(one(self.service, key), "yes", key)
        self.assertEqual(one(self.service, "SystemCallFilter"), "@system-service")
        self.assertEqual(one(self.service, "SystemCallArchitectures"), "native")
        families = set(one(self.service, "RestrictAddressFamilies").split())
        self.assertEqual(families, {"AF_INET", "AF_INET6", "AF_UNIX", "AF_NETLINK"})

    def test_starts_at_boot_after_the_network(self) -> None:
        self.assertEqual(one(self.unit["Install"], "WantedBy"), "multi-user.target")
        self.assertIn("network-online.target", one(self.unit["Unit"], "Wants"))
        self.assertIn("network-online.target", one(self.unit["Unit"], "After"))

    def test_recovers_from_crashes_and_the_upgrade_restart_exit_code(self) -> None:
        # on-failure covers signals, watchdog and any non-zero exit, including EXIT_RESTART (75).
        self.assertEqual(one(self.service, "Restart"), "on-failure")
        self.assertRegex(one(self.service, "RestartSec"), r"^\d+s$")
        install_rs = (BACKEND_SRC / "services" / "updates" / "install.rs").read_text()
        self.assertIn("pub const EXIT_RESTART: i32 = 75;", install_rs)
        burst = int(one(self.unit["Unit"], "StartLimitBurst"))
        self.assertGreaterEqual(burst, 3)

    def test_stops_gracefully(self) -> None:
        self.assertEqual(one(self.service, "KillSignal"), "SIGTERM")
        self.assertEqual(one(self.service, "KillMode"), "mixed")
        self.assertRegex(one(self.service, "TimeoutStopSec"), r"^\d+s$")
        lib_rs = (BACKEND_SRC / "lib.rs").read_text()
        self.assertIn("SignalKind::terminate()", lib_rs, "the server must drain on SIGTERM")

    def test_runs_the_switched_release_headless(self) -> None:
        exec_start = one(self.service, "ExecStart")
        self.assertTrue(exec_start.startswith("/opt/librarian/current/librarian "))
        self.assertEqual(one(self.service, "Type"), "simple")
        environment = self.service["Environment"]
        self.assertIn("LIBRARIAN_HEADLESS=1", environment)

    def test_secrets_come_from_root_owned_files(self) -> None:
        self.assertEqual(one(self.service, "EnvironmentFile"), "/etc/librarian/librarian.env")
        credential = one(self.service, "LoadCredential")
        self.assertEqual(
            credential,
            "source-credential-key:/etc/librarian/credentials/source-credential-key",
        )
        self.assertIn(
            "LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE=/run/librarian-key-%n/source-credential-key",
            self.service["Environment"],
        )
        self.assertEqual(one(self.service, "RuntimeDirectory"), "librarian-key-%n")
        self.assertEqual(one(self.service, "RuntimeDirectoryMode"), "0700")
        self.assertEqual(
            one(self.service, "ExecStartPre"),
            "/usr/bin/install -m 0400 ${CREDENTIALS_DIRECTORY}/source-credential-key "
            "${RUNTIME_DIRECTORY}/source-credential-key",
        )
        tmpfiles = (DEPLOY / "tmpfiles.d" / "librarian.conf").read_text()
        self.assertRegex(tmpfiles, r"(?m)^d\s+/etc/librarian/credentials\s+0700\s+root\s+root")
        self.assertRegex(tmpfiles, r"(?m)^d\s+/opt/librarian/releases\s+0755\s+root\s+root")
        self.assertRegex(tmpfiles, r"(?m)^d\s+/opt/librarian/trust\s+0755\s+root\s+root")
        self.assertRegex(tmpfiles, r"(?m)^d\s+/var/lib/librarian-updater\s+0700\s+root\s+root")
        self.assertRegex(tmpfiles, r"(?m)^d\s+/var/lib/librarian/updates\s+0750\s+librarian\s+librarian")

    def test_updater_units_enforce_least_privilege_boundary(self) -> None:
        updater = parse_unit(UPDATER_UNIT)
        service = updater["Service"]
        self.assertEqual(one(service, "Type"), "oneshot")
        self.assertEqual(one(service, "ExecStart"), "/usr/local/sbin/librarian-updater process")
        self.assertEqual(one(service, "IPAddressDeny"), "any")
        self.assertEqual(one(service, "IPAddressAllow"), "localhost")
        self.assertEqual(one(service, "ProtectSystem"), "strict")
        self.assertEqual(one(service, "ProtectHome"), "yes")
        self.assertEqual(one(service, "PrivateTmp"), "yes")
        self.assertEqual(one(service, "PrivateDevices"), "yes")
        self.assertEqual(one(service, "RestrictSUIDSGID"), "yes")
        rw = set(one(service, "ReadWritePaths").split())
        self.assertEqual(rw, {"/opt/librarian", "/var/lib/librarian/updates", "/var/lib/librarian-updater"})
        self.assertNotIn("/etc/librarian", rw, "updater must never write config or credentials")
        self.assertNotIn("Install", updater, "updater service runs only via its path unit")

        path_unit = parse_unit(UPDATER_PATH)
        self.assertEqual(one(path_unit["Path"], "PathExists"), "/var/lib/librarian/updates/handoff/request.json")
        self.assertEqual(one(path_unit["Path"], "Unit"), "librarian-updater.service")
        self.assertEqual(one(path_unit["Install"], "WantedBy"), "multi-user.target")

    def test_backup_unit_shares_the_sandbox(self) -> None:
        backup = parse_unit(BACKUP_UNIT)
        service = backup["Service"]
        self.assertEqual(one(service, "Type"), "oneshot")
        self.assertEqual(one(service, "ExecStart"), "/opt/librarian/current/librarian backup create")
        self.assertEqual(one(backup["Unit"], "Conflicts"), "librarian.service")
        self.assertNotIn("Install", backup, "the backup unit is started on demand only")
        shared = {
            key: values
            for key, values in self.service.items()
            if key
            not in {
                "Type",
                "ExecStart",
                "Restart",
                "RestartSec",
                "KillMode",
                "KillSignal",
                "TimeoutStartSec",
                "TimeoutStopSec",
            }
        }
        for key, values in shared.items():
            self.assertEqual(service.get(key), values, f"librarian-backup.service {key} differs")

    def test_systemd_accepts_the_units(self) -> None:
        analyze = shutil.which("systemd-analyze")
        if analyze is None:
            self.skipTest("systemd-analyze is not installed")
        with tempfile.TemporaryDirectory() as temporary:
            root = Path(temporary)
            binary = root / "librarian"
            binary.write_text("#!/bin/sh\nexit 0\n")
            binary.chmod(0o755)
            for source in (UNIT, BACKUP_UNIT, UPDATER_UNIT, UPDATER_PATH):
                text = (
                    source.read_text()
                    .replace("/opt/librarian/current/librarian", str(binary))
                    .replace("/usr/local/sbin/librarian-updater", str(UPDATER))
                )
                (root / source.name).write_text(text)
            result = subprocess.run(
                [
                    analyze,
                    "verify",
                    "--man=no",
                    str(root / UNIT.name),
                    str(root / BACKUP_UNIT.name),
                    str(root / UPDATER_UNIT.name),
                    str(root / UPDATER_PATH.name),
                ],
                capture_output=True,
                text=True,
                check=False,
            )
            # Problems in other units on this machine are not ours; only report lines about these files.
            unit_names = {UNIT.name, BACKUP_UNIT.name, UPDATER_UNIT.name, UPDATER_PATH.name}
            ours = [
                line
                for line in (result.stdout + result.stderr).splitlines()
                if any(name in line for name in unit_names)
            ]
            unknown = [line for line in ours if "Unknown" in line or "Invalid" in line or "Failed" in line]
            self.assertEqual(unknown, [], "\n".join(ours))


class DropInExampleTests(unittest.TestCase):
    def test_nas_drop_in_waits_for_the_mount_and_grants_it(self) -> None:
        nas = parse_unit(DROP_INS / "nas-mount.conf")
        mount = one(nas["Unit"], "RequiresMountsFor")
        self.assertEqual(one(nas["Service"], "ReadWritePaths"), mount)

    def test_media_device_drop_in_adds_only_render_nodes(self) -> None:
        devices = parse_unit(DROP_INS / "media-devices.conf")["Service"]
        self.assertEqual(one(devices, "DevicePolicy"), "closed")
        self.assertEqual(devices["DeviceAllow"], ["char-drm rw"])
        self.assertEqual(one(devices, "SupplementaryGroups").split(), ["render", "video"])
        self.assertNotIn("CapabilityBoundingSet", devices)
        self.assertNotIn("User", devices)

    def test_media_path_drop_in_only_adds_paths(self) -> None:
        paths = parse_unit(DROP_INS / "media-paths.conf")["Service"]
        self.assertEqual(set(paths), {"ReadWritePaths", "ReadOnlyPaths"})


class EnvironmentExampleTests(unittest.TestCase):
    def setUp(self) -> None:
        self.settings = {}
        for line in ENV_EXAMPLE.read_text().splitlines():
            line = line.strip()
            if line and not line.startswith("#"):
                key, _, value = line.partition("=")
                self.settings[key] = value

    def test_every_setting_is_one_the_server_reads(self) -> None:
        known = backend_env_vars() | {
            "RUST_LOG",
            "LIBRARIAN_PUBLIC_WEB_URL",
            "LIBRARIAN_LAN_ADVERTISE",
            # Read via an array loop in backend/src/services/backup.rs.
            "LIBRARIAN_BACKUP_MANIFEST_KEY",
        }
        unknown = sorted(set(self.settings) - known)
        self.assertEqual(unknown, [], "settings the backend never reads")

    def test_paths_are_inside_the_writable_directories(self) -> None:
        for key in (
            "DATABASE_PATH",
            "SESSION_PATH",
            "STORAGE_PATH",
            "DOWNLOADS_PATH",
            "MEDIA_PATH",
            "CACHE_PATH",
            "BACKUP_PATH",
        ):
            value = self.settings[key]
            self.assertTrue(
                value.startswith(("/var/lib/librarian", "/var/cache/librarian")),
                f"{key}={value} is outside StateDirectory/CacheDirectory",
            )

    def test_no_secret_is_filled_in_and_the_key_comes_from_a_credential(self) -> None:
        self.assertEqual(self.settings["LIBRARIAN_JWT_SECRET"], "")
        self.assertNotIn("LIBRARIAN_SOURCE_CREDENTIAL_KEY", self.settings)
        self.assertNotIn("LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE", self.settings)
        self.assertEqual(self.settings["PORT"], "3000")


# ---------------------------------------------------------------------------------------------
# Release switching, upgrade and rollback
# ---------------------------------------------------------------------------------------------


class HealthServer:
    """A /api/healthz that reports healthy only while the fake binary marked as current is good."""

    def __init__(self, prefix: Path) -> None:
        self.prefix = prefix
        prefix_ref = prefix

        class Handler(http.server.BaseHTTPRequestHandler):
            def do_GET(self) -> None:  # noqa: N802
                current = prefix_ref / "current" / "librarian"
                healthy = current.exists() and "BROKEN" not in current.read_text()
                if self.path == "/api/healthz" and healthy:
                    body = b'{"status":"healthy","version":"test"}'
                    self.send_response(200)
                elif self.path == "/api/readyz":
                    body = b'{"ready":true,"database":true}'
                    self.send_response(200)
                else:
                    body = b"down"
                    self.send_response(503)
                self.send_header("Content-Type", "application/json")
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *args) -> None:
                pass

        self.server = http.server.ThreadingHTTPServer(("127.0.0.1", 0), Handler)
        self.thread = threading.Thread(target=self.server.serve_forever, daemon=True)

    @property
    def url(self) -> str:
        return f"http://127.0.0.1:{self.server.server_address[1]}"

    def __enter__(self) -> "HealthServer":
        self.thread.start()
        return self

    def __exit__(self, *exc) -> None:
        self.server.shutdown()
        self.server.server_close()


class ReleaseScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.prefix = self.root / "opt"
        self.calls = self.root / "systemctl.log"
        self.etc = self.root / "etc" / "librarian.env"
        self.etc.parent.mkdir()
        self.etc.write_text("LIBRARIAN_JWT_SECRET=kept-as-is\n")
        fake_bin = self.root / "bin"
        fake_bin.mkdir()
        self.systemctl = fake_bin / "systemctl"
        self.systemctl.write_text(
            textwrap.dedent(
                f"""\
                #!/bin/sh
                echo "$*" >> {self.calls}
                case "$1 $2" in
                  "start librarian-backup.service") [ -e {self.root}/backup-fails ] && exit 1 ;;
                esac
                exit 0
                """
            )
        )
        self.systemctl.chmod(0o755)
        self.systemd_run = fake_bin / "systemd-run"
        self.systemd_run.write_text(f'#!/bin/sh\nprintf "%s\\n" "$@" > {self.root}/systemd-run.args\n')
        self.systemd_run.chmod(0o755)

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def binary(self, version: str, broken: bool = False) -> Path:
        path = self.root / f"librarian-{version}"
        path.write_text(f"#!/bin/sh\n# librarian {version}{' BROKEN' if broken else ''}\n")
        return path

    def run_release(self, *args: str, health_url: str = "http://127.0.0.1:9/api/healthz", timeout: str = "4"):
        env = {
            **os.environ,
            "LIBRARIAN_PREFIX": str(self.prefix),
            "SYSTEMCTL": str(self.systemctl),
            "SYSTEMD_RUN": str(self.systemd_run),
            "LIBRARIAN_HEALTH_URL": health_url,
            "LIBRARIAN_HEALTH_TIMEOUT": timeout,
        }
        return subprocess.run(
            [str(RELEASE), *args], capture_output=True, text=True, env=env, check=False, timeout=120
        )

    def current(self) -> str:
        return os.readlink(self.prefix / "current")

    def previous(self) -> str:
        return os.readlink(self.prefix / "previous")

    def systemctl_calls(self) -> list[str]:
        return self.calls.read_text().splitlines() if self.calls.exists() else []

    def test_install_creates_an_immutable_release_directory(self) -> None:
        result = self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.assertEqual(result.returncode, 0, result.stderr)
        installed = self.prefix / "releases" / "1.0.0" / "librarian"
        self.assertEqual(stat.S_IMODE(installed.stat().st_mode), 0o755)
        again = self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.assertNotEqual(again.returncode, 0)
        self.assertIn("never overwritten", again.stderr)
        leftovers = [p.name for p in (self.prefix / "releases").iterdir() if p.name.startswith(".")]
        self.assertEqual(leftovers, [])

    def test_install_takes_the_binary_from_a_release_archive_and_checks_its_digest(self) -> None:
        archive = self.root / "librarian-1.1.0-linux-x86_64.tar.gz"
        with tarfile.open(archive, "w:gz") as tar:
            tar.add(self.binary("1.1.0"), arcname="librarian")
        digest = hashlib.sha256(archive.read_bytes()).hexdigest()
        bad = self.run_release("install", str(archive), "1.1.0", "--sha256", "0" * 64)
        self.assertNotEqual(bad.returncode, 0)
        self.assertIn("checksum mismatch", bad.stderr)
        self.assertFalse((self.prefix / "releases" / "1.1.0").exists())
        good = self.run_release("install", str(archive), "1.1.0", "--sha256", digest.upper())
        self.assertEqual(good.returncode, 0, good.stderr)
        self.assertIn("librarian 1.1.0", (self.prefix / "releases" / "1.1.0" / "librarian").read_text())

    def test_install_rejects_versions_that_are_not_release_names(self) -> None:
        for version in ("../etc", "latest", "1.0", "1.0.0/x"):
            result = self.run_release("install", str(self.binary("x")), version)
            self.assertNotEqual(result.returncode, 0, version)
        self.assertFalse((self.root / "etc" / "librarian").exists())

    def test_upgrade_backs_up_switches_and_keeps_configuration(self) -> None:
        self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.run_release("install", str(self.binary("1.1.0")), "1.1.0")
        self.run_release("activate", "1.0.0")
        with HealthServer(self.prefix) as health:
            result = self.run_release("upgrade", "1.1.0", health_url=f"{health.url}/api/healthz")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(self.current(), "releases/1.1.0")
        self.assertEqual(self.previous(), "releases/1.0.0")
        calls = self.systemctl_calls()
        self.assertEqual(
            [c for c in calls if not c.startswith("is-active")],
            ["stop librarian.service", "start librarian-backup.service", "start librarian.service"],
        )
        self.assertEqual(self.etc.read_text(), "LIBRARIAN_JWT_SECRET=kept-as-is\n")

    def test_a_failed_backup_leaves_the_running_release_in_place(self) -> None:
        self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.run_release("install", str(self.binary("1.1.0")), "1.1.0")
        self.run_release("activate", "1.0.0")
        (self.root / "backup-fails").touch()
        result = self.run_release("upgrade", "1.1.0")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("nothing was switched", result.stderr)
        self.assertEqual(self.current(), "releases/1.0.0")

    def test_an_unhealthy_upgrade_is_rolled_back_automatically(self) -> None:
        self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.run_release("install", str(self.binary("1.1.0", broken=True)), "1.1.0")
        self.run_release("activate", "1.0.0")
        with HealthServer(self.prefix) as health:
            result = self.run_release("upgrade", "1.1.0", health_url=f"{health.url}/api/healthz", timeout="3")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("rolled back to 1.0.0, which is healthy", result.stderr)
        self.assertEqual(self.current(), "releases/1.0.0")
        self.assertEqual(self.previous(), "releases/1.1.0")
        self.assertIn("reset-failed librarian.service", self.systemctl_calls())

    def test_rollback_swaps_current_and_previous_and_restarts(self) -> None:
        self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.run_release("install", str(self.binary("1.1.0")), "1.1.0")
        self.run_release("activate", "1.0.0")
        self.run_release("activate", "1.1.0")
        with HealthServer(self.prefix) as health:
            result = self.run_release("rollback", health_url=f"{health.url}/api/healthz")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(self.current(), "releases/1.0.0")
        self.assertEqual(self.previous(), "releases/1.1.0")
        calls = [c for c in self.systemctl_calls() if not c.startswith("is-active")]
        self.assertEqual(calls[0], "stop librarian.service")
        self.assertEqual(calls[-1], "start librarian.service")
        listing = self.run_release("list").stdout.splitlines()
        self.assertEqual(listing, ["1.0.0 (current)", "1.1.0 (previous)"])

    def test_rollback_without_a_previous_release_changes_nothing(self) -> None:
        self.run_release("install", str(self.binary("1.0.0")), "1.0.0")
        self.run_release("activate", "1.0.0")
        result = self.run_release("rollback")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(self.current(), "releases/1.0.0")
        self.assertEqual(self.systemctl_calls(), [])

    def test_run_uses_the_service_identity_and_credential(self) -> None:
        result = self.run_release("run", "--", "schema", "plan")
        self.assertEqual(result.returncode, 0, result.stderr)
        args = (self.root / "systemd-run.args").read_text().splitlines()
        self.assertIn("--property=User=librarian", args)
        self.assertIn("--property=EnvironmentFile=/etc/librarian/librarian.env", args)
        self.assertIn("--property=NoNewPrivileges=yes", args)
        self.assertIn("--property=RuntimeDirectoryMode=0700", args)
        self.assertIn("/usr/bin/install -m 0400", args[-4])
        self.assertIn('LIBRARIAN_SOURCE_CREDENTIAL_KEY_FILE="$RUNTIME_DIRECTORY/source-credential-key"', args[-4])
        self.assertEqual(args[-3:], [str(self.prefix / "current" / "librarian"), "schema", "plan"])


# ---------------------------------------------------------------------------------------------
# Smoke checks
# ---------------------------------------------------------------------------------------------


class SmokeScriptTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.prefix = self.root / "opt"
        (self.prefix / "releases" / "1.0.0").mkdir(parents=True)
        (self.prefix / "releases" / "1.0.0" / "librarian").write_text("ok")
        os.symlink("releases/1.0.0", self.prefix / "current")
        self.systemctl = self.root / "systemctl"
        self.systemctl.write_text(
            textwrap.dedent(
                """\
                #!/bin/sh
                case "$1" in
                  is-enabled) echo enabled ;;
                  is-active) echo active ;;
                  show) case "$3" in User) echo librarian ;; Restart) echo on-failure ;; NRestarts) echo 0 ;; esac ;;
                esac
                """
            )
        )
        self.systemctl.chmod(0o755)

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def smoke(self, *args: str):
        env = {**os.environ, "SYSTEMCTL": str(self.systemctl)}
        return subprocess.run([str(SMOKE), *args], capture_output=True, text=True, env=env, check=False, timeout=120)

    def test_health_unit_and_path_checks_pass_against_a_healthy_service(self) -> None:
        media = self.root / "media"
        media.mkdir()
        (media / "Show").mkdir()
        with HealthServer(self.prefix) as health:
            result = self.smoke("--url", health.url, "--no-transcode", "--nas", str(media), "--nas-write-probe")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertIn("PASS  health:", result.stdout)
        self.assertIn("PASS  unit: runs as 'librarian', not root", result.stdout)
        self.assertIn("is readable (1 entries)", result.stdout)
        self.assertIn("is writable", result.stdout)
        self.assertEqual([p.name for p in media.iterdir()], ["Show"], "the write probe must clean up")

    def test_failures_are_reported_and_fail_the_run(self) -> None:
        port = free_port()
        result = self.smoke(
            "--url", f"http://127.0.0.1:{port}", "--no-unit", "--no-transcode",
            "--nas", str(self.root / "missing"), "--nas", str(self.root), "--require-mount",
        )
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL  health:", result.stdout)
        self.assertIn("missing is not a directory", result.stdout)

    def test_a_root_service_fails_the_identity_check(self) -> None:
        self.systemctl.write_text(self.systemctl.read_text().replace("echo librarian", "echo root"))
        with HealthServer(self.prefix) as health:
            result = self.smoke("--url", health.url, "--no-transcode")
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL  unit: runs as 'root'", result.stdout)

    def test_transcode_check_encodes_hls_with_ffmpeg(self) -> None:
        if shutil.which("ffmpeg") is None or shutil.which("ffprobe") is None:
            self.skipTest("ffmpeg/ffprobe are not installed")
        with HealthServer(self.prefix) as health:
            result = self.smoke("--url", health.url, "--no-unit")
        self.assertEqual(result.returncode, 0, result.stdout)
        self.assertRegex(result.stdout, r"PASS  transcode: .* encoded H\.264/AAC HLS")

    def test_a_missing_ffmpeg_fails_the_transcode_check(self) -> None:
        with HealthServer(self.prefix) as health:
            result = self.smoke("--url", health.url, "--no-unit", "--ffmpeg", str(self.root / "no-ffmpeg"))
        self.assertEqual(result.returncode, 1)
        self.assertIn("FAIL  transcode:", result.stdout)


# ---------------------------------------------------------------------------------------------
# Managed systemd updater boundary (issues #116 and #117)
# ---------------------------------------------------------------------------------------------


class ManagedUpdaterTests(unittest.TestCase):
    def setUp(self) -> None:
        self.temporary = tempfile.TemporaryDirectory()
        self.root = Path(self.temporary.name)
        self.prefix = self.root / "opt"
        self.handoff_root = self.root / "var-updates"
        self.handoff_dir = self.handoff_root / "handoff"
        self.state_dir = self.root / "updater-state"
        self.trust_file = self.root / "trust" / "update-signing-keys.json"
        self.etc_file = self.root / "etc" / "librarian.env"
        self.calls = self.root / "systemctl.log"
        self.verify_calls = self.root / "verify.log"

        self.handoff_dir.mkdir(parents=True)
        self.state_dir.mkdir(parents=True)
        self.trust_file.parent.mkdir(parents=True)
        self.etc_file.parent.mkdir(parents=True)
        self.trust_file.write_text('{"schemaVersion":1,"keys":[]}\n')
        self.etc_file.write_text("LIBRARIAN_JWT_SECRET=preserved\n")

        fake_bin = self.root / "bin"
        fake_bin.mkdir()
        self.systemctl = fake_bin / "systemctl"
        self.systemctl.write_text(
            textwrap.dedent(
                f"""\
                #!/bin/sh
                echo "$*" >> {self.calls}
                case "$1 $2" in
                  "start librarian-backup.service") [ -e {self.root}/backup-fails ] && exit 1 ;;
                esac
                exit 0
                """
            )
        )
        self.systemctl.chmod(0o755)

        # Install 1.0.0 as current release with a fake binary that supports --version and
        # `update verify-manifest` (verifying archive digest, manifest digest, and optional fail switch).
        self.install_fake_release("1.0.0")
        os.symlink("releases/1.0.0", self.prefix / "current")

    def tearDown(self) -> None:
        self.temporary.cleanup()

    def make_fake_binary(self, version: str, broken: bool = False) -> Path:
        path = self.root / f"bin-src-{version}{'-broken' if broken else ''}"
        marker = "# BROKEN" if broken else "# HEALTHY"
        path.write_text(
            textwrap.dedent(
                f"""\
                #!/usr/bin/env python3
                {marker}
                import hashlib, json, os, sys
                from pathlib import Path
                if "--version" in sys.argv:
                    print("librarian {version}")
                    sys.exit(0)
                if len(sys.argv) >= 3 and sys.argv[1] == "update" and sys.argv[2] == "verify-manifest":
                    with open({str(self.verify_calls)!r}, "a") as log:
                        log.write(" ".join(sys.argv[1:]) + "\\n")
                    if Path({str(self.root / "verify-fails")!r}).exists():
                        print("signature rejected by fixture", file=sys.stderr)
                        sys.exit(1)
                    args = {{}}
                    i = 3
                    record = False
                    while i < len(sys.argv):
                        if sys.argv[i] in ("--require-newer", "--record-state"):
                            if sys.argv[i] == "--record-state":
                                record = True
                            i += 1
                            continue
                        args[sys.argv[i]] = sys.argv[i + 1]
                        i += 2
                    m_bytes = Path(args["--manifest"]).read_bytes()
                    m = json.loads(m_bytes)
                    m_sha = hashlib.sha256(m_bytes).hexdigest()
                    if m_sha != args.get("--expected-manifest-sha256"):
                        print("manifest sha mismatch", file=sys.stderr)
                        sys.exit(1)
                    if m["version"] != args.get("--expected-version"):
                        print("version mismatch", file=sys.stderr)
                        sys.exit(1)
                    if m["repository"] != args.get("--repository"):
                        print("repo mismatch", file=sys.stderr)
                        sys.exit(1)
                    art = m["artifacts"][0]
                    a_bytes = Path(args["--archive"]).read_bytes()
                    a_sha = hashlib.sha256(a_bytes).hexdigest()
                    if len(a_bytes) != art["size"] or a_sha != art["sha256"]:
                        print("archive bytes mismatch", file=sys.stderr)
                        sys.exit(1)
                    if record and "--state-file" in args:
                        Path(args["--state-file"]).write_text(json.dumps({{"highestVersion": m["version"]}}))
                    print(json.dumps({{
                        "repository": m["repository"],
                        "tag": m["tag"],
                        "version": m["version"],
                        "channel": m["channel"],
                        "sequence": m["sequence"],
                        "issuedAt": m["issuedAt"],
                        "expiresAt": m["expiresAt"],
                        "manifestSha256": m_sha,
                        "signingKeyId": "fixture-key-1",
                        "platform": art["platform"],
                        "artifactName": art["name"],
                        "artifactSize": art["size"],
                        "artifactSha256": art["sha256"],
                        "archiveVerified": True,
                    }}))
                    sys.exit(0)
                sys.exit(1)
                """
            )
        )
        path.chmod(0o755)
        return path

    def install_fake_release(self, version: str, broken: bool = False) -> None:
        rel_dir = self.prefix / "releases" / version
        rel_dir.mkdir(parents=True, exist_ok=True)
        shutil.copy2(self.make_fake_binary(version, broken=broken), rel_dir / "librarian")

    def stage_upgrade(
        self,
        version: str,
        *,
        broken: bool = False,
        request_id: str = "req-fixture-0001",
        tamper_archive: bool = False,
        extra_request_fields: dict | None = None,
    ) -> dict:
        binary = self.make_fake_binary(version, broken=broken)
        archive_name = f"librarian-{version}-linux-x86_64.tar.gz"
        archive_path = self.handoff_dir / "archive.tar.gz"
        with tarfile.open(archive_path, "w:gz") as tar:
            tar.add(binary, arcname="librarian")
        archive_bytes = archive_path.read_bytes()
        archive_sha = hashlib.sha256(archive_bytes).hexdigest()

        manifest = {
            "schemaVersion": 1,
            "repository": "Dastari/librarian",
            "tag": f"v{version}",
            "version": version,
            "channel": "stable",
            "sequence": 110,
            "issuedAt": "2026-12-17T00:00:00Z",
            "expiresAt": "2027-01-17T00:00:00Z",
            "artifacts": [
                {
                    "platform": "linux-x86_64",
                    "name": archive_name,
                    "size": len(archive_bytes),
                    "sha256": archive_sha,
                }
            ],
        }
        manifest_bytes = json.dumps(manifest).encode("utf-8")
        manifest_sha = hashlib.sha256(manifest_bytes).hexdigest()
        (self.handoff_dir / "manifest.json").write_bytes(manifest_bytes)
        (self.handoff_dir / "manifest.json.sig").write_text(
            json.dumps({"schemaVersion": 1, "manifestSha256": manifest_sha, "signatures": []})
        )
        if tamper_archive:
            archive_path.write_bytes(archive_bytes[:-1] + bytes([archive_bytes[-1] ^ 0xFF]))

        req = {
            "schemaVersion": 1,
            "requestId": request_id,
            "operation": "upgrade",
            "targetVersion": version,
            "requestedBy": "admin",
            "requestedAt": "2026-12-17T00:01:00Z",
            "channel": "stable",
            "manifestSha256": manifest_sha,
            "artifactName": archive_name,
            "artifactSha256": archive_sha,
            "artifactSize": len(archive_bytes),
        }
        if extra_request_fields:
            req.update(extra_request_fields)
        (self.handoff_dir / "request.json").write_text(json.dumps(req))
        return req

    def run_updater(self, command: str = "process", health_url: str = "http://127.0.0.1:9/api/healthz"):
        env = {
            **os.environ,
            "LIBRARIAN_PREFIX": str(self.prefix),
            "LIBRARIAN_UPDATE_HANDOFF_DIR": str(self.handoff_root),
            "LIBRARIAN_UPDATE_STATE_DIR": str(self.state_dir),
            "LIBRARIAN_UPDATE_TRUST_KEYS_FILE": str(self.trust_file),
            "LIBRARIAN_RELEASE_BIN": str(RELEASE),
            "LIBRARIAN_HEALTH_URL": health_url,
            "LIBRARIAN_HEALTH_TIMEOUT": "3",
            "SYSTEMCTL": str(self.systemctl),
        }
        return subprocess.run(
            [str(UPDATER), command], capture_output=True, text=True, env=env, check=False, timeout=60
        )

    def read_status(self) -> dict:
        return json.loads((self.handoff_root / "status.json").read_text())

    def test_verified_upgrade_backs_up_switches_checks_health_and_records_state(self) -> None:
        self.stage_upgrade("1.1.0")
        with HealthServer(self.prefix) as health:
            result = self.run_updater(health_url=f"{health.url}/api/healthz")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.1.0")
        self.assertEqual(os.readlink(self.prefix / "previous"), "releases/1.0.0")
        st = self.read_status()
        self.assertEqual(st["stage"], "completed")
        self.assertFalse(st["inProgress"])
        self.assertTrue((self.state_dir / "rollback-state.json").is_file())
        self.assertFalse((self.handoff_dir / "request.json").exists())
        self.assertEqual(self.etc_file.read_text(), "LIBRARIAN_JWT_SECRET=preserved\n")
        calls = [c for c in self.calls.read_text().splitlines() if not c.startswith("is-active")]
        self.assertEqual(calls, ["stop librarian.service", "start librarian-backup.service", "start librarian.service"])

    def test_retry_reuses_identical_verified_release(self) -> None:
        self.stage_upgrade("1.1.0")
        self.install_fake_release("1.1.0")
        with HealthServer(self.prefix) as health:
            result = self.run_updater(health_url=f"{health.url}/api/healthz")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.1.0")

    def test_preinstalled_version_must_match_verified_archive_before_execution(self) -> None:
        self.stage_upgrade("1.1.0")
        self.install_fake_release("1.1.0")
        binary = self.prefix / "releases/1.1.0/librarian"
        marker = self.root / "unexpected-execution"
        binary.write_text(f"#!/bin/sh\ntouch {marker}\necho librarian 1.1.0\n")
        result = self.run_updater()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("differs from the signed archive", self.read_status()["message"])
        self.assertFalse(marker.exists())
        self.assertFalse((self.state_dir / "in-flight.json").exists())
        self.assertTrue(binary.exists())
        self.assertFalse(self.calls.exists())

    def test_substituted_archive_is_rejected_before_touching_service_or_releases(self) -> None:
        self.stage_upgrade("1.1.0", tamper_archive=True)
        result = self.run_updater()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.0.0")
        self.assertFalse((self.prefix / "releases" / "1.1.0").exists())
        self.assertFalse(self.calls.exists(), "systemctl must never be called on substituted artifact")
        st = self.read_status()
        self.assertEqual(st["stage"], "failed")
        self.assertIn("substituted", st["message"].lower())

    def test_symlink_and_unexpected_fields_in_handoff_are_rejected(self) -> None:
        self.stage_upgrade("1.1.0", extra_request_fields={"shellCommand": "id", "url": "https://evil.test"})
        result = self.run_updater()
        self.assertNotEqual(result.returncode, 0)
        st = self.read_status()
        self.assertEqual(st["stage"], "failed")
        self.assertIn("unexpected fields", st["message"])
        self.assertFalse(self.calls.exists())

        # Symlink attack on archive.tar.gz must be rejected via O_NOFOLLOW.
        self.stage_upgrade("1.1.0", request_id="req-symlink-0002")
        (self.handoff_dir / "archive.tar.gz").unlink()
        os.symlink(self.etc_file, self.handoff_dir / "archive.tar.gz")
        result = self.run_updater()
        self.assertNotEqual(result.returncode, 0)
        st = self.read_status()
        self.assertEqual(st["stage"], "failed")
        self.assertFalse(self.calls.exists())

    def test_missing_trust_keys_fails_closed(self) -> None:
        self.trust_file.unlink()
        self.stage_upgrade("1.1.0")
        result = self.run_updater()
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.0.0")
        self.assertFalse(self.calls.exists())
        st = self.read_status()
        self.assertEqual(st["stage"], "failed")
        self.assertIn("trust keys", st["message"].lower())

    def test_unhealthy_startup_rolls_back_automatically_with_recovery_hint(self) -> None:
        self.stage_upgrade("1.1.0", broken=True)
        with HealthServer(self.prefix) as health:
            result = self.run_updater(health_url=f"{health.url}/api/healthz")
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.0.0")
        self.assertEqual(os.readlink(self.prefix / "previous"), "releases/1.1.0")
        st = self.read_status()
        self.assertEqual(st["stage"], "rolled_back")
        self.assertIn("automatically rolled back", st["message"])
        self.assertTrue(st["recoveryHint"])

    def test_cancellation_before_switch_aborts_cleanly(self) -> None:
        self.stage_upgrade("1.1.0", request_id="req-cancel-0001")
        (self.handoff_dir / "cancel.req-cancel-0001").write_text("2026-12-17T00:02:00Z\n")
        result = self.run_updater()
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.0.0")
        self.assertFalse(self.calls.exists())
        st = self.read_status()
        self.assertEqual(st["stage"], "cancelled")

    def test_concurrent_execution_is_refused_by_exclusive_lock(self) -> None:
        self.stage_upgrade("1.1.0")
        lock_fd = os.open(self.state_dir / "updater.lock", os.O_CREAT | os.O_RDWR, 0o600)
        try:
            fcntl.flock(lock_fd, fcntl.LOCK_EX | fcntl.LOCK_NB)
            result = self.run_updater()
            self.assertEqual(result.returncode, 2)
            self.assertIn("already running", result.stderr)
            self.assertTrue((self.handoff_dir / "request.json").exists())
        finally:
            fcntl.flock(lock_fd, fcntl.LOCK_UN)
            os.close(lock_fd)

    def test_interrupted_update_is_reconciled_and_leftover_staging_cleaned(self) -> None:
        leftover = self.prefix / "releases" / ".install-1.1.0.abc"
        leftover.mkdir(parents=True)
        (self.state_dir / "in-flight.json").write_text(
            json.dumps(
                {
                    "requestId": "req-crash-0001",
                    "operation": "upgrade",
                    "fromVersion": "1.0.0",
                    "targetVersion": "1.1.0",
                    "requestedBy": "admin",
                    "startedAt": "2026-12-17T00:00:00Z",
                }
            )
        )
        result = self.run_updater("reconcile")
        self.assertEqual(result.returncode, 0, result.stderr)
        self.assertFalse(leftover.exists())
        self.assertFalse((self.state_dir / "in-flight.json").exists())
        st = self.read_status()
        self.assertEqual(st["stage"], "interrupted")
        self.assertTrue(st["failed"])
        self.assertTrue(st["recoveryHint"])

    def test_explicit_rollback_switches_to_previous_and_checks_health(self) -> None:
        self.install_fake_release("1.1.0")
        (self.prefix / "current").unlink()
        os.symlink("releases/1.1.0", self.prefix / "current")
        os.symlink("releases/1.0.0", self.prefix / "previous")
        req = {
            "schemaVersion": 1,
            "requestId": "req-rollback-0001",
            "operation": "rollback",
            "targetVersion": "1.0.0",
            "requestedBy": "admin",
            "requestedAt": "2026-12-17T00:05:00Z",
        }
        (self.handoff_dir / "request.json").write_text(json.dumps(req))
        with HealthServer(self.prefix) as health:
            result = self.run_updater(health_url=f"{health.url}/api/healthz")
        self.assertEqual(result.returncode, 0, result.stdout + result.stderr)
        self.assertEqual(os.readlink(self.prefix / "current"), "releases/1.0.0")
        self.assertEqual(os.readlink(self.prefix / "previous"), "releases/1.1.0")
        st = self.read_status()
        self.assertEqual(st["stage"], "rolled_back")
        self.assertEqual(st["operation"], "rollback")


def free_port() -> int:
    with socket.socket() as sock:
        sock.bind(("127.0.0.1", 0))
        return sock.getsockname()[1]


if __name__ == "__main__":
    unittest.main()
