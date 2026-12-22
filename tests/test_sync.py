"""Sync between independent CLI processes. Set LANSYNC_BIN to the executable under test."""
import contextlib
from concurrent.futures import ThreadPoolExecutor
import hashlib
import json
import os
from pathlib import Path
import select
import shutil
import socket
import subprocess
import tempfile
import threading
import time
import unittest

BIN = os.environ.get("LANSYNC_BIN", str(Path(__file__).resolve().parents[1] / "target/debug/lansync"))


def digest(text):
    return hashlib.sha256(text.encode()).hexdigest()


def kept_versions(name, *edits):
    first, *others = sorted(edits, key=digest)
    path = Path(name)
    return {name: first, **{f"{path.stem} (conflict-{digest(edit)[:12]}){path.suffix}": edit
                            for edit in others}}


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

    def configure(self):
        code = self.cli("host", "invite", self.host).stdout
        self.cli("guest", "join", self.guest, code=code)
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
        self.assertEqual(set(pending), {"invitation", "paired", "role", "folder"})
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

    def test_versioned_events_follow_durable_pairing_and_transfer(self):
        code = self.configure()
        (self.host / "notes").write_text("first")
        with self.server() as port:
            def events(status):
                result = self.cli("guest", "run", "--once", "--events=jsonl",
                                  "--connect", f"127.0.0.1:{port}", status=status)
                self.assertNotIn(code.strip(), result.stdout)
                rows = [json.loads(row) for row in result.stdout.splitlines()]
                self.assertTrue(all(row["version"] == 1 for row in rows))
                return rows

            first = events(0)
            self.assertEqual([row["event"] for row in first],
                             ["peer_pinned", "received", "round_completed"])
            self.assertEqual(first[1]["path"], "notes")
            self.assertEqual(first[-1]["conflicts"], 0)
            (self.host / "notes").write_text("second")
            (self.guest / "notes").write_text("third")
            conflict = events(0)
            self.assertEqual([row["event"] for row in conflict],
                             ["received", "conflict_resolved", "round_completed"])
            self.assertEqual(conflict[1]["path"], "notes")
            self.assertEqual(set(kept_versions("notes", "second", "third")),
                             {"notes", conflict[1]["copy"]})
            self.assertEqual(conflict[-1]["conflicts"], 0)
            (self.host / "notes").unlink()
            (self.guest / "notes").write_text("another edit")
            restored = events(0)
            self.assertEqual(restored[0]["event"], "conflict_resolved")
            self.assertIsNone(restored[0]["copy"])
            self.assertEqual((self.host / "notes").read_text(), "another edit")

    @unittest.skipUnless(os.environ.get("LANSYNC_LARGE_TESTS"), "release-scale history test")
    def test_disjoint_tombstones_rejected_before_transfer_and_retry_at_limit(self):
        self.configure()
        (self.host / "sample").write_text("sample")
        with self.server() as port:
            self.sync(port)
            (self.host / "sample").unlink()
            self.sync(port)
        indexes = [self.base / (side + "-state/group-index.json") for side in ("host", "guest")]
        for path, prefix in zip(indexes, ("a", "b")):
            deleted = json.loads(path.read_bytes())["sample"]
            self.assertIsNone(deleted["hash"])
            path.write_text(json.dumps({f"{prefix}{i}": deleted for i in range(50000)}))
        (self.host / "new").write_text("pending")
        with self.server() as port:
            failure = self.sync(port, status=1)
            self.assertIn("100001 history paths", failure.stderr)
            self.assertFalse((self.guest / "new").exists())
            self.assertEqual([len(json.loads(p.read_bytes())) for p in indexes], [50001, 50000])
        # Make one synthetic tombstone common to both peers to reach exactly 100,000.
        data = json.loads(indexes[1].read_bytes())
        data["a0"] = data.pop("b0")
        indexes[1].write_text(json.dumps(data))
        with self.server() as port:
            self.sync(port)
            self.sync(port)
        self.assertEqual((self.guest / "new").read_text(), "pending")
        self.assertEqual([len(json.loads(p.read_bytes())) for p in indexes], [100000, 100000])
        (self.host / "new").write_text("edit one")
        (self.guest / "new").write_text("edit two")
        with self.server() as port:
            self.assertIn("100001 history paths", self.sync(port, status=1).stderr)
        self.assert_versions([self.host], "new", "edit one")
        self.assert_versions([self.guest], "new", "edit two")

    @unittest.skipUnless(os.environ.get("LANSYNC_LARGE_TESTS"), "release-scale enrollment test")
    def test_new_guest_respects_creator_history_capacity(self):
        self.configure()
        (self.host / "sample").write_text("sample")
        with self.server() as port:
            self.sync(port)
            (self.host / "sample").unlink()
            self.sync(port)
        index = self.base / "host-state/group-index.json"
        deleted = json.loads(index.read_bytes())["sample"]
        index.write_text(json.dumps({f"old{i}": deleted for i in range(100000)}))
        self.add_guest("tablet")
        tablet = self.base / "tablet"
        (tablet / "new").write_text("pending")
        with self.server() as port:
            failure = self.sync(port, side="tablet", status=1)
            self.assertIn("100001 history paths", failure.stderr)
            self.assertFalse((self.host / "new").exists())
            self.assertEqual(len(json.loads(index.read_bytes())), 100000)

    def test_manifest_batches_cover_newlines_and_multiple_records(self):
        self.configure()
        for folder in (self.host, self.guest):
            for i in range(900):
                (folder / f"line\n{i}").write_text("same")
        with self.server() as port:
            self.sync(port)
            result = self.cli("guest", "run", "--stats", "--once",
                              "--connect", f"127.0.0.1:{port}")
            stats = json.loads(next(line[6:] for line in result.stderr.splitlines()
                                    if line.startswith("stats ")))
            self.assertEqual(stats["scanned_bytes"], 3600)
            self.assertGreater(stats["manifest_records"], 1)
            self.assertLess(stats["manifest_records"], 10)
            (self.guest / "line\n899").write_text("changed")
            self.sync(port)
            self.assertEqual((self.host / "line\n899").read_text(), "changed")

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

    def test_legacy_settings_are_ignored_and_former_delivery_paths_sync_both_ways(self):
        self.configure()
        for side in ("host", "guest"):
            config = self.base / f"{side}-state/config.json"
            profile = json.loads(config.read_bytes())
            self.assertNotIn("push", profile)
            profile["push"] = ["Outbox/**"] if side == "host" else []
            profile["creator_push"] = ["Outbox/**"]
            config.write_text(json.dumps(profile))
        (self.host / "Outbox").mkdir()
        source = self.host / "Outbox/note"
        copy = self.guest / "Outbox/note"
        source.write_text("first")
        with self.server() as port:
            self.sync(port)
            self.assertEqual(source.read_text(), "first")
            self.assertEqual(copy.read_text(), "first")
            copy.write_text("edited")
            self.sync(port)
            self.assertEqual(source.read_text(), "edited")
            self.assertEqual(copy.read_text(), "edited")
            copy.unlink()
            self.sync(port)
            self.assertFalse(source.exists())
        for side in ("host", "guest"):
            state = self.base / f"{side}-state"
            config = json.loads((state / "config.json").read_bytes())
            self.assertNotIn("push", config)
            self.assertNotIn("creator_push", config)
            self.assertFalse(list(state.glob("deliveries.*")))

    def test_no_one_way_commands(self):
        self.cli("host", "rules", status=2)
        for command in ("invite", "join"):
            self.cli("host", command, self.host, "--push", "files/**", status=2)
        self.assertFalse(self.host.exists())

    def assert_versions(self, folders, name, *edits):
        expected = kept_versions(name, *edits)
        for folder in folders:
            actual = {file.name: file.read_text() for file in folder.iterdir()
                      if file.name == name or file.name.startswith(Path(name).stem + " (conflict-")}
            self.assertEqual(actual, expected)

    def test_separate_edits_keep_both_and_allow_normal_cleanup(self):
        self.configure()
        (self.guest / "notes.txt").write_text("common")
        with self.server() as port:
            self.sync(port)
            (self.guest / "notes.txt").write_text("phone")
            (self.host / "notes.txt").write_text("laptop")
            (self.host / "other").write_text("still syncs")
            result = self.sync(port)
            self.assertIn("Kept both versions", result.stderr)
            self.assert_versions([self.host, self.guest], "notes.txt", "phone", "laptop")
            self.assertEqual((self.guest / "other").read_text(), "still syncs")
        with self.server() as port:
            self.sync(port)
            self.assert_versions([self.host, self.guest], "notes.txt", "phone", "laptop")
            next(self.guest.glob("* (conflict-*.txt")).unlink()
            (self.guest / "notes.txt").write_text("resolved")
            self.sync(port)
        self.assert_versions([self.host, self.guest], "notes.txt", "resolved")

    def test_pairing_conflict_skips_occupied_names_and_symlinks(self):
        self.configure()
        versions = kept_versions("猫.txt", "one", "two")
        original, copy = versions
        blocked = copy.replace(").txt", "-2).txt")
        link = copy.replace(").txt", "-3).txt")
        chosen = copy.replace(").txt", "-4).txt")
        host, guest = (folder / "nested" for folder in (self.host, self.guest))
        for folder, edit in [(host, "two"), (guest, "one")]:
            folder.mkdir()
            (folder / original).write_text(edit)
        (host / copy).write_text("unrelated")
        (guest / blocked).mkdir()
        (host / link).symlink_to(self.base / "outside")
        with self.server() as port:
            self.sync(port)
            self.sync(port)
        for folder in host, guest:
            self.assertEqual((folder / original).read_text(), versions[original])
            self.assertEqual((folder / chosen).read_text(), versions[copy])
            self.assertEqual((folder / copy).read_text(), "unrelated")
        self.assertTrue((guest / blocked).is_dir())
        self.assertTrue((host / link).is_symlink())
        self.assertFalse((self.base / "outside").exists())

    def test_conflict_retry_reuses_copy_after_dropped_receipt(self):
        self.configure()
        first, second = sorted(["one", "two"], key=digest)
        with self.server() as port:
            self.sync(port)
            (self.host / "entry").write_text(first)
            (self.guest / "entry").write_text(second)
            self.intercept(port, lambda to_host, _: not to_host and any(self.host.glob("*conflict*")))
            self.assert_versions([self.host], "entry", first, second)
            self.assert_versions([self.guest], "entry", second)
        with self.server() as port:
            self.sync(port)
            self.sync(port)
        self.assert_versions([self.host, self.guest], "entry", first, second)

    def test_edit_during_conflict_transfer_survives_retry(self):
        self.configure()
        first, second = sorted(["one", "two"], key=digest)
        with self.server() as port:
            self.sync(port)
            (self.host / "entry").write_text(first)
            (self.guest / "entry").write_text(second)

            def edit_after_copy(to_host, _):
                if not to_host and any(self.host.glob("*conflict*")):
                    (self.guest / "entry").write_text("newer edit")
                return False

            self.intercept(port, edit_after_copy)
            self.assert_versions([self.guest], "entry", "newer edit")
            self.assert_versions([self.host], "entry", first, second)
            self.sync(port)
            for folder in self.host, self.guest:
                self.assertCountEqual([p.read_text() for p in folder.glob("entry*")],
                                      [first, second, "newer edit"])

    def test_exhausted_names_leave_originals_and_sync_other_files(self):
        self.configure()
        with self.server() as port:
            self.sync(port)
            (self.host / "entry").write_text("one")
            (self.guest / "entry").write_text("two")
            (self.guest / "other").write_text("still syncs")
            _, copy = kept_versions("entry", "one", "two")
            for attempt in range(1, 101):
                name = copy if attempt == 1 else copy.replace(")", f"-{attempt})")
                (self.host / name).mkdir()
            self.assertIn("no safe name", self.sync(port, status=2).stderr)
            self.assertEqual((self.host / "entry").read_text(), "one")
            self.assertEqual((self.guest / "entry").read_text(), "two")
            self.assertEqual((self.host / "other").read_text(), "still syncs")
            (self.host / copy).rmdir()
            self.sync(port)
            self.assertEqual((self.host / copy).read_text(), (self.guest / copy).read_text())

    def test_three_independent_edits_converge(self):
        self.configure()
        (self.host / "notes").write_text("base")
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        with self.server() as port:
            self.sync(port, side="tablet")
        folders = [self.host, self.guest, self.base / "tablet"]
        edits = ["desktop", "phone", "tablet"]
        for folder, edit in zip(folders, edits):
            (folder / "notes").write_text(edit)
        with self.server("guest") as port:
            self.sync(port, side="tablet")
        with self.server() as port:
            self.sync(port)
            self.sync(port, side="tablet")
        with self.server("tablet") as port:
            self.sync(port)
        self.assert_versions(folders, "notes", *edits)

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
            self.sync(port)
            self.assert_versions([self.host, self.guest], "notes", "phone edit", "tablet edit")
            self.sync(port, side="tablet")
            self.assert_versions([tablet], "notes", "phone edit", "tablet edit")
            self.assertEqual((self.guest / "other").read_text(), "relayed")
            self.assertFalse((self.guest / "old").exists())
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
        self.configure()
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

            (self.guest / "upload").write_text("from phone")
            (self.guest / "notes").write_text("edited while offline")
            (self.guest / "conflict").write_text("phone")
            (tablet / "conflict").write_text("tablet")
            (tablet / "obsolete").unlink()
            (tablet / "new").write_text("from tablet")
            self.wait_for_files(tablet, {"notes": "edited while offline"})
            self.wait_for_files(self.guest, {"new": "from tablet"})
            self.assertFalse((self.guest / "obsolete").exists())
            for folder in (self.guest, tablet):
                self.wait_for_files(folder, kept_versions("conflict", "phone", "tablet"))
            self.assertEqual((self.guest / "upload").read_text(), "from phone")
            self.wait_for_files(tablet, {"upload": "from phone"})

            with self.server():
                self.wait_for_files(self.host, {"notes": "edited while offline", "new": "from tablet",
                                                "upload": "from phone"})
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
            self.sync(port)
            self.sync(port, side="tablet")
        for folder in (self.guest, tablet):
            self.assert_versions([folder], "notes", "independent creator edit")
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

    def test_interrupted_two_way_receipt_replays_history_after_restart(self):
        self.configure()
        with self.server() as port:
            self.sync(port)
            (self.guest / "entry").write_text("delivered")
            # Leave a second transfer pending so the receiver cannot checkpoint
            # the first row before the proxy drops its receipt.
            (self.guest / "later").write_text("pending")
            journal = self.base / "host-state/group-index.log"
            self.intercept(port, lambda to_host, _: not to_host and journal.is_file())
            self.assertTrue(journal.is_file())
            self.assertFalse((self.host / "later").exists())
            self.assertEqual((self.host / "entry").read_text(), "delivered")
        (self.host / "entry").write_text("edited after restart")
        with self.server() as port:
            self.sync(port)
        self.assertEqual((self.guest / "entry").read_text(), "edited after restart")
        self.assertEqual((self.host / "later").read_text(), "pending")
        self.assertFalse(journal.exists())

    def test_lost_enrollment_acknowledgment_rejoins_with_group_history(self):
        self.configure()
        (self.host / "entry").write_text("before enrollment")
        dropped = False

        def lose_ack(to_host, _):
            nonlocal dropped
            if to_host and "membership" in json.loads((self.base / "guest-state/config.json").read_bytes()):
                dropped = True
                return True
            return False

        with self.server() as port:
            self.intercept(port, lose_ack, status=0)
        self.assertTrue(dropped)
        (self.guest / "entry").unlink()
        with self.server() as port:
            self.sync(port)
        self.assertFalse((self.host / "entry").exists())

    def test_lost_receipt_retains_source_and_retries(self):
        code = self.configure()
        name = "conference-notes-private.txt"
        message = b"CONFIDENTIAL MEETING CONTENT"
        (self.guest / "drop").mkdir()
        src = self.guest / "drop" / name
        dst = self.host / "drop" / name
        src.write_bytes(message * 12000)
        with self.server() as port:
            trace = self.intercept(port, lambda to_host, _: not to_host and dst.exists())
            self.assertEqual(src.read_bytes(), dst.read_bytes())
            for clear in (name.encode(), message, code.strip().encode()):
                self.assertNotIn(clear, trace)
            self.sync(port)
            self.assertEqual(src.read_bytes(), dst.read_bytes())
            self.sync(port)
            self.assertEqual(src.read_bytes(), dst.read_bytes())
            self.assertEqual(dst.read_bytes(), message * 12000)

    def test_source_edited_before_receipt_is_kept(self):
        self.configure()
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
            self.intercept(port, edit_before_receipt, status=0)
            self.assertEqual(src.read_bytes(), b"new version")
            self.assertEqual(dst.read_bytes(), b"first version")
            self.sync(port)
            self.assertEqual(dst.read_bytes(), b"new version")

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

    def test_file_replaced_by_folder_syncs_and_blocked_names_explain_recovery(self):
        self.configure()
        (self.host / "item").write_text("file")
        with self.server() as port:
            self.sync(port)
            (self.host / "item").unlink()
            (self.host / "item").mkdir()
            (self.host / "item/inner").write_text("nested")
            self.sync(port)
            self.assertEqual((self.guest / "item/inner").read_text(), "nested")
            shutil.rmtree(self.host / "item")
            (self.host / "item").write_text("file again")
            failure = self.sync(port, status=1)
            self.assertIn('a folder named "item" is in the way', failure.stderr)
            self.assertEqual((self.guest / "item/inner").read_text(), "nested")
            shutil.rmtree(self.guest / "item")
            self.sync(port)
        self.assertEqual((self.guest / "item").read_text(), "file again")

    def test_interrupted_work_directory_setup_is_completed(self):
        self.configure()
        (self.host / "photos").mkdir()
        (self.host / "photos/one").write_text("one")
        # Pausing sends SIGTERM, which can land before the marker is written.
        for owner in (None, b"", b"lansync-dir-v1\nhalf"):
            work = self.guest / "photos/.lansync-work"
            work.mkdir(parents=True)
            if owner is not None:
                (work / "owner").write_bytes(owner)
            with self.server() as port:
                self.sync(port)
                self.assertEqual((self.guest / "photos/one").read_text(), "one")
                shutil.rmtree(self.guest / "photos")
                self.sync(port)
                (self.host / "photos").mkdir(exist_ok=True)
                (self.host / "photos/one").write_text("one")
        # Anything else under the reserved name is not ours to adopt.
        work = self.guest / "foreign/.lansync-work"
        work.mkdir(parents=True)
        (work / "data").write_text("keep")
        with self.server() as port:
            self.assertIn("unrecognized .lansync-work", self.sync(port, status=1).stderr)
        self.assertEqual((work / "data").read_text(), "keep")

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
