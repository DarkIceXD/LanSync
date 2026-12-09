"""Sync between independent CLI processes. Set LANSYNC_BIN to the executable under test."""
import contextlib
from concurrent.futures import ThreadPoolExecutor
import json
import os
from pathlib import Path
import select
import socket
import subprocess
import tempfile
import threading
import time
import unittest

BIN = os.environ.get("LANSYNC_BIN", str(Path(__file__).resolve().parents[1] / "target/debug/lansync"))


class SyncTests(unittest.TestCase):
    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.host = self.base / "host"
        self.guest = self.base / "guest"

    def args(self, side, *args):
        binary = os.environ.get("LANSYNC_GUEST_BIN", BIN) if side == "guest" else BIN
        return [binary, "--state", str(self.base / (side + "-state")), *map(str, args)]

    def cli(self, side, *args, code=None, status=0):
        result = subprocess.run(self.args(side, *args), input=code, capture_output=True,
                                text=True, timeout=20)
        self.assertEqual(result.returncode, status, result.stderr)
        return result

    def configure(self, host_rules=(), guest_rules=()):
        def flags(rules):
            return [arg for rule in rules for arg in ("--push", rule)]
        code = self.cli("host", "invite", self.host, *flags(host_rules)).stdout
        self.cli("guest", "join", self.guest, *flags(guest_rules), code=code)
        return code

    @contextlib.contextmanager
    def server(self, side="host", *flags):
        proc = subprocess.Popen(self.args(side, "run", "--port", 0, *flags),
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, text=True)
        try:
            readable, _, _ = select.select([proc.stderr], [], [], 5)
            self.assertTrue(readable, f"{side} did not start")
            line = proc.stderr.readline()
            self.assertTrue(line.startswith("Listening on TCP port"), line)
            yield int(line.split()[-1].strip("."))
        finally:
            proc.terminate()
            proc.communicate(timeout=5)

    def sync(self, port, status=0, side="guest"):
        return self.cli(side, "run", "--once", "--connect", f"127.0.0.1:{port}", status=status)

    def test_two_profiles_cannot_sync_the_same_folder_concurrently(self):
        code = self.cli("host", "invite", self.host).stdout
        self.cli("guest", "join", self.host, code=code)
        with self.server() as port:
            self.assertIn("another process is syncing this folder", self.sync(port, status=1).stderr)

    def test_gui_profile_and_reconfiguration(self):
        self.assertIsNone(json.loads(self.cli("host", "profile").stdout))
        code = self.configure()
        self.assertIsNone(json.loads(self.cli("host", "profile").stdout)["invitation"])
        pending = json.loads(self.cli("host", "profile", "--invitation").stdout)
        self.assertEqual(pending["invitation"], code.strip())
        self.assertEqual(set(pending), {"invitation", "paired", "role", "folder", "push"})
        (self.host / "preserved").write_text("data")
        with self.server() as port:
            self.sync(port)
            active = json.loads(self.cli("host", "profile", "--invitation").stdout)
            self.assertTrue(active["paired"])
            self.assertIsNone(active["invitation"])
            self.cli("host", "unpair", status=1)
        self.cli("host", "unpair")
        self.assertIsNone(json.loads(self.cli("host", "profile").stdout))
        self.assertEqual((self.host / "preserved").read_text(), "data")
        self.assertNotEqual(self.cli("host", "invite", self.host).stdout, code)

    def test_bidirectional_edits_deletes_empty_and_restart(self):
        self.configure()
        (self.host / "nested").mkdir()
        (self.host / "nested/telemetry.bin").write_bytes(os.urandom(180000))
        (self.guest / "empty").touch()
        with self.server() as port:
            self.sync(port)
        self.assertEqual((self.host / "nested/telemetry.bin").read_bytes(),
                         (self.guest / "nested/telemetry.bin").read_bytes())
        self.assertEqual((self.host / "empty").read_bytes(), b"")
        (self.guest / "nested/telemetry.bin").write_bytes(b"offline edit")
        (self.host / "empty").unlink()
        with self.server() as port:
            self.sync(port)
        self.assertFalse((self.guest / "empty").exists())
        self.assertEqual((self.host / "nested/telemetry.bin").read_bytes(), b"offline edit")

    def test_push_both_roles_collision_and_no_echo(self):
        self.configure(["export/**"], ["photos/**"])
        for folder, path in [(self.host, "export"), (self.guest, "photos")]:
            (folder / path).mkdir()
            (folder / path / "one").write_text(path)
        with self.server() as port:
            self.sync(port)
            self.sync(port)
            for src, dst, path in [(self.host, self.guest, "export"), (self.guest, self.host, "photos")]:
                self.assertFalse((src / path / "one").exists())
                self.assertEqual((dst / path / "one").read_text(), path)
            (self.guest / "photos/one").write_text("new photo")
            self.sync(port, status=2)
        self.assertEqual((self.guest / "photos/one").read_text(), "new photo")
        self.assertEqual((self.host / "photos/one").read_text(), "photos")

    def test_rule_changes_and_overlapping_outboxes(self):
        self.configure()
        (self.guest / "clip").write_text("movie")
        with self.server() as port:
            self.sync(port)
        self.cli("guest", "rules", "--add", "clip")
        self.cli("host", "rules", "--add", "clip")
        self.assertIn("clip", self.cli("guest", "rules").stdout)
        with self.server() as port:
            self.sync(port, status=2)
            self.assertTrue((self.host / "clip").exists())
            self.assertTrue((self.guest / "clip").exists())
        self.cli("host", "rules", "--remove", "clip")
        with self.server() as port:
            self.sync(port)
            self.assertFalse((self.guest / "clip").exists())
            self.cli("guest", "rules", "--remove", "clip")
            self.sync(port)
            self.assertEqual((self.guest / "clip").read_text(), "movie")

    def test_separate_edits_and_manual_resolution(self):
        self.configure()
        (self.guest / "notes").write_text("common")
        with self.server() as port:
            self.sync(port)
            (self.guest / "notes").write_text("phone")
            (self.host / "notes").write_text("laptop")
            (self.host / "other").write_text("still syncs")
            self.sync(port, status=2)
            self.assertEqual((self.guest / "notes").read_text(), "phone")
            self.assertEqual((self.host / "notes").read_text(), "laptop")
            self.assertEqual((self.guest / "other").read_text(), "still syncs")
            (self.guest / "notes").write_text("laptop")
            self.sync(port)
            (self.guest / "notes").write_text("resolved")
            self.sync(port)
        self.assertEqual((self.host / "notes").read_text(), "resolved")

    def test_wrong_code_and_reuse_after_pinning(self):
        code = self.configure()
        wrong = self.cli("other-host", "invite", self.base / "another-host").stdout
        self.cli("wrong", "join", self.base / "wrong", code=wrong)
        self.cli("intruder", "join", self.base / "intruder", code=code)
        (self.host / "private").write_text("content")
        with self.server() as port:
            self.sync(port, status=1, side="wrong")
            self.assertIsNone(json.loads((self.base / "host-state/config.json").read_text())["peer"])
            self.sync(port)
            self.sync(port, status=1, side="intruder")
            self.sync(port)
        self.assertFalse((self.base / "wrong/private").exists())
        self.assertFalse((self.base / "intruder/private").exists())

    def add_guest(self, side):
        code = self.cli("host", "add-device").stdout
        self.cli(side, "join", self.base / side, code=code)
        return code

    def test_group_invitations_and_discovery(self):
        first = self.configure()
        self.assertEqual(self.cli("host", "add-device").stdout, first)
        with self.server() as port:
            self.sync(port)
        second = self.add_guest("tablet")
        self.cli("tablet", "add-device", status=1)
        self.assertNotEqual(first, second)
        self.assertEqual(self.cli("host", "add-device").stdout, second)
        self.assertIsNone(json.loads(self.cli("host", "profile").stdout)["invitation"])
        self.cli("stranger", "join", self.base / "stranger", code=first)
        (self.host / "private").write_text("shared")
        with self.server() as port:
            self.sync(port, status=1, side="stranger")
            self.sync(port, side="guest")
            profile = json.loads(self.cli("host", "profile", "--invitation").stdout)
            self.assertEqual(profile["invitation"], second.strip())
            self.sync(port, side="tablet")
        third = self.add_guest("laptop")
        self.assertNotIn(third, (first, second))
        self.cli("duplicate", "join", self.base / "duplicate", code=second)
        with self.server() as port:
            self.sync(port, status=1, side="duplicate")
            with ThreadPoolExecutor(2) as pool:
                futures = [pool.submit(self.cli, name, "run", "--once") for name in ("tablet", "laptop")]
                for future in futures:
                    future.result()
            profile = json.loads(self.cli("host", "profile", "--invitation", "--peer-count").stdout)
            self.assertEqual(profile["peer_count"], 3)
            self.assertIsNone(profile["invitation"])
        for name in ("guest", "tablet", "laptop"):
            self.assertEqual((self.base / name / "private").read_text(), "shared")
        for name in ("stranger", "duplicate"):
            self.assertFalse((self.base / name / "private").exists())

    def test_offline_guests_relay_edits_deletes_and_preserve_conflicts(self):
        self.configure()
        (self.guest / "notes").write_text("original")
        (self.guest / "old").write_text("remove later")
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        tablet = self.base / "tablet"
        with self.server() as port:
            self.sync(port, side="tablet")
        self.assertEqual((tablet / "notes").read_text(), "original")
        (tablet / "notes").write_text("tablet edit")
        (tablet / "old").unlink()
        (tablet / "other").write_text("relayed")
        (self.guest / "notes").write_text("phone edit")
        with self.server() as port:
            self.sync(port, side="tablet")
            self.sync(port, status=2)
            self.assertEqual((self.guest / "notes").read_text(), "phone edit")
            self.assertEqual((self.host / "notes").read_text(), "tablet edit")
            self.assertEqual((self.guest / "other").read_text(), "relayed")
            self.assertFalse((self.guest / "old").exists())
            (self.guest / "notes").write_text("tablet edit")
            self.sync(port)
            (self.guest / "notes").write_text("resolved")
            self.sync(port)
        with self.server() as port:
            self.sync(port, side="tablet")
        self.assertEqual((tablet / "notes").read_text(), "resolved")

    def wait_for_files(self, folder, expected):
        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if all((folder / name).is_file() and (folder / name).read_text() == value
                   for name, value in expected.items()):
                return
            time.sleep(0.05)
        self.fail(f"{folder.name} did not receive {list(expected)}")

    def test_running_devices_elect_a_host_and_rejoin_the_creator(self):
        self.configure(host_rules=["outbox"], guest_rules=["upload"])
        for name in ("notes", "obsolete", "conflict"):
            (self.host / name).write_text("original")
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        tablet = self.base / "tablet"
        with self.server() as port:
            self.sync(port, side="tablet")

        with contextlib.ExitStack() as peers:
            with self.server() as port:
                (self.host / "online").write_text("creator online")
                # A keeps its previously configured address even after B stops.
                peers.enter_context(self.server("guest", "--interval", 1, "--connect", f"127.0.0.1:{port}"))
                peers.enter_context(self.server("tablet", "--interval", 1))
                for folder in (self.guest, tablet):
                    self.wait_for_files(folder, {"online": "creator online"})

            (self.guest / "upload").write_text("for creator")
            (self.guest / "outbox").write_text("previous delivery")
            (self.guest / "notes").write_text("edited while offline")
            (self.guest / "conflict").write_text("phone")
            (tablet / "conflict").write_text("tablet")
            (tablet / "obsolete").unlink()
            (tablet / "new").write_text("from tablet")
            self.wait_for_files(tablet, {"notes": "edited while offline"})
            self.wait_for_files(self.guest, {"new": "from tablet"})
            self.assertFalse((self.guest / "obsolete").exists())
            self.assertEqual((self.guest / "conflict").read_text(), "phone")
            self.assertEqual((tablet / "conflict").read_text(), "tablet")
            self.assertEqual((self.guest / "upload").read_text(), "for creator")
            self.assertFalse((tablet / "upload").exists())
            self.assertFalse((tablet / "outbox").exists())

            with self.server():
                self.wait_for_files(self.host, {"notes": "edited while offline", "new": "from tablet",
                                                "upload": "for creator"})
                self.assertFalse((self.host / "obsolete").exists())
                (self.host / "returned").write_text("creator back")
                for folder in (self.guest, tablet):
                    self.wait_for_files(folder, {"returned": "creator back"})

    def test_restarted_guests_keep_history_when_either_accepts_the_connection(self):
        self.configure()
        (self.host / "notes").write_text("base")
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        tablet = self.base / "tablet"
        with self.server() as port:
            self.sync(port, side="tablet")
        (self.guest / "notes").write_text("first edit")
        with self.server("guest") as port:
            self.sync(port, side="tablet")
        self.assertEqual((tablet / "notes").read_text(), "first edit")
        (tablet / "notes").unlink()
        with self.server("tablet") as port:
            self.sync(port)
        self.assertFalse((self.guest / "notes").exists())
        (self.host / "notes").write_text("independent creator edit")
        with self.server() as port:
            self.sync(port, status=2)
        self.assertFalse((self.guest / "notes").exists())
        self.assertEqual((self.host / "notes").read_text(), "independent creator edit")

    def test_new_guest_carries_deletions_to_a_previously_offline_guest(self):
        self.configure()
        (self.host / "retired").write_text("original")
        with self.server() as port:
            self.sync(port)
        (self.host / "retired").unlink()
        self.add_guest("tablet")
        with self.server() as port:
            self.sync(port, side="tablet")
        with self.server("tablet") as port:
            self.sync(port)
        self.assertFalse((self.guest / "retired").exists())
        self.assertFalse((self.base / "tablet/retired").exists())

    def test_fallback_listener_requires_group_membership(self):
        invitation = self.configure()
        with self.server() as port:
            self.sync(port)
        self.cli("unused", "join", self.base / "unused", code=invitation)
        other = self.cli("other", "invite", self.base / "other").stdout
        self.cli("visitor", "join", self.base / "visitor", code=other)
        with self.server("other") as port:
            self.sync(port, side="visitor")
        (self.guest / "private").write_text("this group only")
        with self.server("guest") as port:
            for profile in ("unused", "visitor"):
                self.sync(port, side=profile, status=1)
                self.assertFalse((self.base / profile / "private").exists())

    def test_host_push_waits_for_every_paired_guest(self):
        self.configure(host_rules=["out"], guest_rules=["upload"])
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        tablet = self.base / "tablet"
        with self.server() as port:
            self.sync(port, side="tablet")
            (self.host / "out").write_text("one")
            (self.guest / "upload").write_text("from phone")
            self.sync(port)
            self.assertEqual((self.host / "out").read_text(), "one")
            self.assertFalse((self.guest / "upload").exists())
            (self.guest / "out").unlink()  # The receiver has consumed this delivery.
        with self.server() as port:
            self.sync(port)
            self.assertFalse((self.guest / "out").exists())
            self.assertTrue((self.host / "out").exists())
            (tablet / "out").write_text("collision")
            self.sync(port, side="tablet", status=2)
            self.assertEqual((self.host / "out").read_text(), "one")
            self.assertEqual((tablet / "out").read_text(), "collision")
            self.assertEqual((tablet / "upload").read_text(), "from phone")
            (tablet / "out").unlink()
            self.sync(port, side="tablet")
            self.assertFalse((self.host / "out").exists())
            self.assertEqual((tablet / "out").read_text(), "one")
            (self.host / "out").write_text("one")  # New delivery of identical bytes.
            self.sync(port, side="tablet")
            self.assertTrue((self.host / "out").exists())
            self.sync(port)
            self.assertEqual((self.guest / "out").read_text(), "one")
            self.assertFalse((self.guest / "upload").exists())
            self.assertFalse((self.host / "out").exists())

    def test_discovery_and_periodic_changes(self):
        self.configure()
        with self.server():
            client = subprocess.Popen(self.args("guest", "run", "--interval", 1),
                                      stdout=subprocess.DEVNULL, stderr=subprocess.PIPE)
            try:
                for name in ("first", "second"):
                    (self.host / name).write_text(name)
                    deadline = time.monotonic() + 12
                    while time.monotonic() < deadline and not (self.guest / name).exists():
                        time.sleep(0.05)
                    self.assertEqual((self.guest / name).read_text(), name)
            finally:
                client.terminate()
                client.communicate(timeout=5)

    def intercept(self, port, stop, status=1):
        """Forward encrypted TCP bytes, with a hook to simulate a precise link failure."""
        trace = bytearray()
        errors = []
        with socket.socket() as proxy:
            proxy.bind(("127.0.0.1", 0))
            proxy.listen()

            def forward():
                try:
                    with proxy.accept()[0] as guest, socket.create_connection(("127.0.0.1", port)) as host:
                        while True:
                            ready, _, _ = select.select([guest, host], [], [], 5)
                            if not ready:
                                raise TimeoutError("no transfer at proxy")
                            for sock in ready:
                                data = sock.recv(65536)
                                if not data:
                                    return
                                trace.extend(data)
                                if stop(sock is guest, data):
                                    return
                                (host if sock is guest else guest).sendall(data)
                except (BrokenPipeError, ConnectionResetError):
                    return
                except Exception as exc:
                    errors.append(exc)

            worker = threading.Thread(target=forward, daemon=True)
            worker.start()
            self.sync(proxy.getsockname()[1], status=status)
            worker.join(6)
            self.assertFalse(worker.is_alive())
            self.assertFalse(errors, errors)
        return trace

    def test_lost_receipt_retains_source_and_retries(self):
        code = self.configure(guest_rules=["drop/**"])
        name = "conference-notes-private.txt"
        message = b"CONFIDENTIAL MEETING CONTENT"
        (self.guest / "drop").mkdir()
        src = self.guest / "drop" / name
        dst = self.host / "drop" / name
        src.write_bytes(message * 12000)
        with self.server() as port:
            trace = self.intercept(port, lambda to_host, _: not to_host and dst.exists())
            self.assertEqual(src.read_bytes(), dst.read_bytes())
            for clear in (name.encode(), message, code.strip().encode(), b"drop/**"):
                self.assertNotIn(clear, trace)
            self.sync(port)
            self.assertFalse(src.exists())
            self.sync(port)
            self.assertFalse(src.exists())
            self.assertEqual(dst.read_bytes(), message * 12000)

    def test_source_edited_before_receipt_is_kept(self):
        self.configure(guest_rules=["photo.jpg"])
        src = self.guest / "photo.jpg"
        dst = self.host / "photo.jpg"
        src.write_bytes(b"first version")

        def edit_before_receipt(to_host, _):
            if not to_host and dst.exists():
                replacement = self.guest / "replacement"
                replacement.write_bytes(b"new version")
                replacement.replace(src)
            return False

        with self.server() as port:
            self.intercept(port, edit_before_receipt)
            self.assertEqual(src.read_bytes(), b"new version")
            self.assertEqual(dst.read_bytes(), b"first version")
            self.sync(port, status=2)

    def test_interrupted_incoming_file_keeps_previous_content(self):
        self.configure()
        dest = self.host / "movie"
        source = self.guest / "movie"
        dest.write_bytes(b"old content")
        with self.server() as port:
            self.sync(port)
            source.write_bytes(os.urandom(250000))
            received = 0

            def break_connection(to_host, data):
                nonlocal received
                if to_host:
                    received += len(data)
                return received > 100000

            self.intercept(port, break_connection)
            self.assertEqual(dest.read_bytes(), b"old content")
            self.sync(port)
            self.assertEqual(dest.read_bytes(), source.read_bytes())

    def test_symlink_and_missing_mount_do_not_delete_data(self):
        self.configure()
        outside = self.base / "outside"
        outside.write_text("external")
        (self.guest / "link").symlink_to(outside)
        (self.host / "file").write_text("persist")
        with self.server() as port:
            self.sync(port)
        self.assertFalse((self.host / "link").exists())
        (self.guest / "file").unlink()
        (self.guest / "file").symlink_to(outside)
        with self.server() as port:
            self.sync(port, status=1)
        self.assertEqual((self.host / "file").read_text(), "persist")
        self.assertEqual(outside.read_text(), "external")
        self.host.rename(self.base / "unmounted")
        self.host.mkdir()
        failure = self.cli("host", "run", "--once", status=1)
        self.assertIn("marker is missing", failure.stderr)

    def test_missing_folder_is_recreated_and_recovers_files_from_each_peer(self):
        self.host = self.base / "parent" / "host"
        self.configure()
        (self.host / "notes").write_text("original")
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        tablet = self.base / "tablet"
        (tablet / "extra").write_text("from tablet")
        with self.server() as port:
            self.sync(port, side="tablet")

        self.host.parent.rename(self.base / "old-parent")
        (self.guest / "notes").write_text("offline edit")
        with self.server():
            self.assertTrue(self.host.is_dir())
        with self.server() as port:
            self.sync(port)
            self.assertEqual((self.host / "notes").read_text(), "offline edit")
            self.sync(port, side="tablet")
            self.assertEqual((tablet / "notes").read_text(), "offline edit")
            self.assertEqual((self.host / "extra").read_text(), "from tablet")

        (self.host / "notes").unlink()
        with self.server() as port:
            self.sync(port)
        self.assertFalse((self.guest / "notes").exists())


if __name__ == "__main__":
    unittest.main()
