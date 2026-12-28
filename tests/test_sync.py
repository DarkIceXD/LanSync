"""Sync between independent CLI processes. Set LANSYNC_BIN to the executable under test.

To sync with another system, set LANSYNC_GUEST_BIN as well. Wine runs lansync.exe on Linux.
"""
import base64
import contextlib
from concurrent.futures import ThreadPoolExecutor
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

from xxhash import xxh3_128_hexdigest

BIN = os.environ.get("LANSYNC_BIN", str(Path(__file__).resolve().parents[1] / "target/debug/lansync"))
GUEST_BIN = os.environ.get("LANSYNC_GUEST_BIN", BIN)
WINDOWS = [os.name == "nt" or binary.endswith(".exe") for binary in (BIN, GUEST_BIN)]


def digest(data):
    return xxh3_128_hexdigest(data.encode() if isinstance(data, str) else data)


def kept_versions(name, *edits):
    """Return the content of each file after a conflict between edits by (device, content)."""
    first, *others = sorted(edits, key=lambda edit: digest(edit[1]))
    path = Path(name)
    return {name: first[1], **{f"{path.stem} (conflict from {device}, {digest(edit)[:4]}){path.suffix}": edit
                               for device, edit in others}}


class SyncTests(unittest.TestCase):
    patience = 20

    def setUp(self):
        temp = tempfile.TemporaryDirectory()
        self.addCleanup(temp.cleanup)
        self.base = Path(temp.name)
        self.host = self.base / "host"
        self.guest = self.base / "guest"

    def args(self, side, *args):
        return [GUEST_BIN if side == "guest" else BIN, "--state", str(self.base / (side + "-state")), *map(str, args)]

    def cli(self, side, *args, code=None, status=0):
        result = subprocess.run(self.args(side, *args), input=code, capture_output=True,
                                encoding="utf-8", timeout=self.patience)
        self.assertEqual(result.returncode, status, result.stderr)
        return result

    def configure(self):
        code = self.cli("host", "invite", self.host, "--name", "host").stdout
        self.cli("guest", "join", self.guest, "--name", "guest", code=code)
        return code

    @contextlib.contextmanager
    def server(self, side="host", *flags):
        proc = subprocess.Popen(self.args(side, "run", "--port", 0, *flags),
                                stdout=subprocess.DEVNULL, stderr=subprocess.PIPE, encoding="utf-8")
        try:
            late = threading.Timer(5, proc.kill)
            late.start()
            line = proc.stderr.readline()
            late.cancel()
            self.assertTrue(line.startswith("Listening on TCP port"), line)
            # A process waits for someone to read what it has to say.
            lines = []
            reader = threading.Thread(target=lambda: lines.extend(proc.stderr), daemon=True)
            reader.start()
            yield int(line.split()[-1].strip("."))
        finally:
            proc.terminate()
            proc.wait(timeout=5)
        reader.join(5)
        proc.stderr.close()
        self.served = "".join(lines)

    def sync(self, port, status=0, side="guest"):
        return self.cli(side, "run", "--once", "--connect", f"127.0.0.1:{port}", status=status)

    def test_two_profiles_cannot_sync_the_same_folder_concurrently(self):
        code = self.cli("host", "invite", self.host).stdout
        self.cli("guest", "join", self.host, code=code)
        with self.server() as port:
            self.assertIn("another process is syncing this folder", self.sync(port, status=1).stderr)

    def config(self, side):
        return json.loads((self.base / f"{side}-state/config.json").read_bytes())

    def pairings(self, side):
        """Return the unused invitations and the number of paired devices."""
        codes = [base64.b32encode(bytes(invitation["secret"])).decode().rstrip("=")
                 for invitation in self.config(side)["invitations"] if invitation["device"] is None]
        return codes, len(self.devices(side)) - 1

    def devices(self, side):
        """Return the IDs of the devices by name, as this one lists them."""
        lines = self.cli(side, "devices").stdout.splitlines()
        self.assertTrue(lines[0].endswith(" (this device)"), lines)
        rows = [line.removesuffix(" (this device)").split("  ") for line in lines]
        return {name: id for id, name in rows}

    def test_unpairing_and_reconfiguration(self):
        code = self.configure()
        self.assertEqual(self.pairings("host"), ([code.strip().replace("-", "")], 0))
        self.cli("host", "invite", self.host, status=1)
        (self.host / "preserved").write_text("data")
        with self.server() as port:
            self.sync(port)
            self.assertEqual(self.pairings("host"), ([], 1))
            self.cli("host", "unpair", status=1)
        self.cli("host", "unpair")
        self.assertEqual([file.name for file in (self.base / "host-state").iterdir()], ["lock"])
        self.cli("host", "run", "--once", status=1)
        self.assertEqual((self.host / "preserved").read_text(), "data")
        self.assertNotEqual(self.cli("host", "invite", self.host).stdout, code)

    def test_changing_the_folder_keeps_the_pairing_and_every_version(self):
        self.configure()
        moved, state = self.base / "moved", self.base / "guest-state"
        for name in ("same", "edited", "elsewhere"):
            (self.guest / name).write_text("first")
        with self.server() as port:
            self.sync(port)
            # The guest made the only and latest version of every file.
            for name in ("same", "edited", "elsewhere"):
                (self.guest / name).write_text("shared")
            self.assertIn('Sent "edited".', self.sync(port).stderr)
            ids = self.devices("guest")
            for folder in (self.guest / "inside", self.base, state / "folder"):
                self.cli("guest", "change-folder", folder, status=1)
            self.cli("guest", "change-folder", self.guest)
            self.assertIsNone(self.config("guest")["author"])
            moved.mkdir()
            (moved / "same").write_text("shared")
            (moved / "edited").write_text("other")
            (moved / "extra").write_text("extra")
            before = {p.name: p.read_text() for p in self.guest.iterdir() if p.is_file()}
            self.cli("guest", "change-folder", moved)
            self.sync(port)
            expected = {"same": "shared", "elsewhere": "shared", "extra": "extra",
                        **kept_versions("edited", ("guest", "shared"), ("guest", "other"))}
            for folder in (self.host, moved):
                self.wait_for_files(folder, expected)
            self.assertEqual({p.name: p.read_text() for p in self.guest.iterdir() if p.is_file()}, before)
            self.assertEqual(self.devices("guest"), ids)
            # From here on, changes and deletions spread as usual.
            (moved / "same").write_text("again")
            (moved / "extra").unlink()
            (self.host / "elsewhere").unlink()
            self.assertIn('Removed "extra" on the other device.', self.sync(port).stderr)
            self.assertEqual((self.host / "same").read_text(), "again")
            self.assertFalse((self.host / "extra").exists())
            self.assertFalse((moved / "elsewhere").exists())

    def test_an_interrupted_folder_change_loses_nothing(self):
        for forgotten in (False, True):
            with self.subTest(forgotten=forgotten):
                self.setUp()
                self.configure()
                for name in ("notes", "kept"):
                    (self.guest / name).write_text("first")
                with self.server() as port:
                    self.sync(port)
                    (self.guest / "notes").write_text("second")
                    self.sync(port)
                    # The author changes first, then the history goes, then the folder changes.
                    path = self.base / "guest-state/config.json"
                    path.write_text(json.dumps({**self.config("guest"), "author": [7] * 32}))
                    if forgotten:
                        self.save_index("guest", {})
                    (self.guest / "notes").write_text("offline")
                    self.sync(port)
                    expected = {"notes": "offline"}
                    if forgotten:
                        expected = kept_versions("notes", ("guest", "second"), ("guest", "offline"))
                    for folder in (self.host, self.guest):
                        self.wait_for_files(folder, {"kept": "first", **expected})

    def test_messages_follow_durable_pairing_and_transfer(self):
        code = self.configure()
        (self.host / "notes").write_text("first")
        with self.server() as port:
            def messages():
                result = self.cli("guest", "run", "--once", "--report",
                                  "--connect", f"127.0.0.1:{port}")
                self.assertEqual(result.stdout, "")
                self.assertNotIn(code.strip(), result.stderr)
                return result.stderr.splitlines()

            paired, received, completed = messages()
            self.assertEqual(paired, "Paired with host.")
            self.assertEqual([received, completed], ['Received "notes".', "Sync complete."])
            (self.host / "notes").write_text("second")
            (self.guest / "notes").write_text("third")
            _, copy = kept_versions("notes", ("host", "second"), ("guest", "third"))
            self.assertEqual(messages(), [
                f'Kept both versions of "notes". Saved the other edit as "{copy}".', "Sync complete."])
            (self.host / "notes").unlink()
            (self.guest / "notes").write_text("another edit")
            self.assertEqual(messages(), [
                'Restored "notes" because it was edited on one device and deleted on another.',
                "Sync complete."])
            self.assertEqual((self.host / "notes").read_text(), "another edit")

    def index(self, side):
        """Return the saved index with the changes that are only in the log so far."""
        state = self.base / f"{side}-state"
        index = json.loads((state / "group-index.json").read_bytes())
        log = state / "group-index.log"
        for row in log.read_bytes().splitlines() if log.exists() else ():
            happened, name, entry = json.loads(row)
            if happened:
                index.pop(name, None)
                if entry["clock"]:
                    index[name] = entry
        return index

    def save_index(self, side, index):
        state = self.base / f"{side}-state"
        (state / "group-index.json").write_text(json.dumps(index))
        (state / "group-index.log").unlink(missing_ok=True)

    def stats(self, port):
        lines = self.cli("guest", "run", "--stats", "--once", "--connect", f"127.0.0.1:{port}").stderr.splitlines()
        return json.loads(next(line[6:] for line in lines if line.startswith("stats ")))

    @unittest.skipUnless(os.environ.get("LANSYNC_LARGE_TESTS"), "release-scale history test")
    def test_old_deletions_are_forgotten_instead_of_ending_sync(self):
        self.configure()
        for name in "new", "other":
            (self.host / name).write_text("sample")
        with self.server() as port:
            self.sync(port)
            (self.host / "other").unlink()
            self.sync(port)
        for side, prefix in ("host", "a"), ("guest", "b"):
            index = self.index(side)
            deleted = index.pop("other")
            self.assertNotIn("file", deleted)
            for i in range(90000):
                index[f"{prefix}{i}"] = {**deleted, "deleted": deleted["deleted"] - i}
            self.save_index(side, index)
        (self.host / "new").write_text("edited")
        with self.server() as port:
            for _ in range(3):
                self.sync(port)
        self.assertEqual((self.guest / "new").read_text(), "edited")
        for side in "host", "guest":
            index = self.index(side)
            self.assertEqual(index.pop("new")["file"]["size"], 6)
            self.assertEqual(sorted(index), sorted(f"{prefix}{i}" for prefix in "ab" for i in range(50000)))

    @unittest.skipUnless(os.environ.get("LANSYNC_LARGE_TESTS"), "release-scale capacity test")
    def test_too_many_files_are_rejected_before_transfer(self):
        self.patience = 120
        self.configure()
        for folder, own in (self.host, "h"), (self.guest, "g"):
            for part in range(200):
                (folder / str(part)).mkdir()
                for i in range(1000):
                    (folder / str(part) / str(i)).touch()
            (folder / "0/0").rename(folder / own)
        with self.server() as port:
            failure = self.sync(port, status=1)
            self.assertIn("together, the devices have 200001 files", failure.stderr)
            self.assertFalse((self.guest / "h").exists() or (self.host / "g").exists())
            (self.guest / "g").unlink()
            self.sync(port)
            self.assertTrue((self.guest / "h").exists())
            (self.guest / "one more").touch()
            (self.guest / "and another").touch()
            self.assertIn("more than 200000 files", self.sync(port, status=1).stderr)

    def test_devices_only_exchange_what_differs(self):
        self.configure()
        line = "line " if any(WINDOWS) else "line\n"
        for folder in (self.host, self.guest):
            for i in range(900):
                (folder / f"{line}{i}").write_text("same")
        with self.server() as port:
            first = self.stats(port)
            self.assertEqual(first["scanned_bytes"], 3600)
            self.assertGreater(first["manifest_records"], 1)
            self.assertLess(first["manifest_records"], 10)
            idle = self.stats(port)
            self.assertEqual((idle["manifest_records"], idle["manifest_bytes"]), (0, 4096))
            (self.guest / f"{line}899").write_text("changed")
            changed = self.stats(port)
            self.assertEqual(changed["manifest_records"], 1)
            self.assertLess(changed["manifest_bytes"], first["manifest_bytes"] / 10)
            self.assertEqual((self.host / f"{line}899").read_text(), "changed")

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

    def assert_versions(self, folders, name, *edits):
        prefix = Path(name).stem + " (conflict from "
        for folder in folders:
            copies = [file.read_text() for file in folder.iterdir() if file.name.startswith(prefix)]
            self.assertEqual([(folder / name).read_text(), *sorted(copies, key=digest)],
                             sorted(edits, key=digest))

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
            next(self.guest.glob("* (conflict from *.txt")).unlink()
            (self.guest / "notes.txt").write_text("resolved")
            self.sync(port)
        self.assert_versions([self.host, self.guest], "notes.txt", "resolved")

    def test_pairing_conflict_skips_occupied_names_and_symlinks(self):
        self.configure()
        versions = kept_versions("猫.txt", ("guest", "one"), ("host", "two"))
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
        self.link(host / link, self.base / "outside")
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

            self.intercept(port, edit_after_copy, status=0)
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
            _, copy = kept_versions("entry", ("host", "one"), ("guest", "two"))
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
            self.assertEqual(self.pairings("host"), ([code.strip().replace("-", "")], 0))
            self.sync(port)
            self.sync(port, status=1, side="intruder")
            self.sync(port)
        self.assertFalse((self.base / "wrong/private").exists())
        self.assertFalse((self.base / "intruder/private").exists())

    def add_guest(self, side, inviter="host"):
        code = self.cli(inviter, "add-device").stdout
        self.cli(side, "join", self.base / side, "--name", side, code=code)
        return code

    def test_every_device_can_invite_after_the_first_one_is_lost(self):
        self.configure()
        (self.host / "notes").write_text("shared")
        with self.server() as port:
            self.sync(port)
        # Each device only ever met the one that invited it.
        for inviter, side in ("guest", "tablet"), ("tablet", "laptop"):
            self.add_guest(side, inviter)
            with self.server(inviter) as port:
                self.sync(port, side=side)
            self.assertEqual((self.base / side / "notes").read_text(), "shared")
        self.assertEqual(list(self.devices("laptop")), ["laptop", "host", "guest", "tablet"])
        (self.base / "laptop/notes").write_text("edited")
        with self.server("guest") as port:
            result = self.sync(port, side="laptop")
            self.assertNotIn("joined", result.stderr)
        self.assertEqual((self.guest / "notes").read_text(), "edited")
        self.assertEqual(len(self.devices("guest")), 4)
        # Nobody who knows the laptop is around once the first device returns.
        with self.server() as port:
            self.sync(port, side="laptop")
        self.assertEqual((self.host / "notes").read_text(), "edited")
        self.assertEqual(self.devices("host").keys(), self.devices("laptop").keys())
        for side in ("host", "guest", "tablet", "laptop"):
            self.assertEqual(self.pairings(side), ([], 3))

    def test_removed_devices_are_refused_everywhere_until_invited_again(self):
        self.configure()
        with self.server() as port:
            self.sync(port)
        for side in ("tablet", "laptop"):
            self.add_guest(side)
            with self.server() as port:
                self.sync(port, side=side)
        with self.server() as port:
            self.sync(port)
        ids = self.devices("guest")
        self.assertIn("remove this device on another one",
                      self.cli("guest", "remove-device", ids["guest"], status=1).stderr)
        self.cli("guest", "remove-device", "unknown", status=1)
        # Even the first device can go.
        self.cli("guest", "remove-device", ids["host"])
        self.cli("guest", "remove-device", ids["host"], status=1)
        self.cli("guest", "remove-device", ids["laptop"])
        self.assertEqual(self.devices("guest"), {side: ids[side] for side in ("guest", "tablet")})
        # Only their identities remain.
        group = self.config("guest")["group"]
        self.assertEqual([member["name"] for member in group["members"]], ["guest", "tablet"])
        self.assertEqual(sorted(id[:8] for id in group["removed"]), sorted([ids["host"], ids["laptop"]]))
        (self.guest / "private").write_text("not for everyone")
        # The tablet learns of it from the guest, and the host from the tablet.
        with self.server("guest") as port:
            self.assertIn("host was removed on another device.", self.sync(port, side="tablet").stderr)
        self.assertEqual(list(self.devices("tablet")), ["tablet", "guest"])
        (self.host / "late").write_text("from a removed device")
        # What it invites afterwards does not get in either.
        self.add_guest("stranger")
        with self.server() as port:
            self.sync(port, side="stranger")
        with self.server("tablet") as port:
            self.assertIn("this device was removed", self.sync(port, side="stranger", status=1).stderr)
            for side in ("host", "laptop"):
                for _ in range(2):
                    self.assertIn("this device was removed", self.sync(port, side=side, status=1).stderr)
        self.cli("host", "add-device", status=1)
        self.cli("host", "remove-device", ids["guest"], status=1)
        for side in ("host", "laptop", "stranger"):
            self.assertFalse((self.base / side / "private").exists())
        for folder in (self.guest, self.base / "tablet"):
            self.assertFalse((folder / "late").exists())
        self.cli("host", "unpair")
        code = self.cli("tablet", "add-device").stdout
        self.cli("host", "join", self.host, "--name", "host", code=code)
        with self.server("tablet") as port:
            self.sync(port, side="host")
        self.assertEqual((self.host / "private").read_text(), "not for everyone")
        self.assertEqual((self.base / "tablet/late").read_text(), "from a removed device")
        self.assertNotEqual(self.devices("tablet")["host"], ids["host"])

    def test_a_removed_device_cannot_let_others_in_through_one_that_has_not_heard(self):
        self.configure()
        with self.server() as port:
            self.sync(port)
            # The laptop only ever met the guest, but the host heard of it in time.
            self.add_guest("laptop", "guest")
            with self.server("guest") as invited:
                self.sync(invited, side="laptop")
            self.sync(port)
        self.add_guest("tablet")
        with self.server() as port:
            self.sync(port, side="tablet")
        self.cli("host", "remove-device", self.devices("host")["guest"])
        (self.host / "private").write_text("not for everyone")
        self.add_guest("stranger", "guest")
        with self.server("guest") as port:
            self.sync(port, side="stranger")
        with self.server("tablet") as port:
            self.sync(port, side="stranger")
        self.assertIn("stranger", self.devices("tablet"))
        with self.server() as port:
            heard = self.sync(port, side="tablet").stderr
            for name in ("guest", "stranger"):
                self.assertIn(f"{name} was removed on another device.", heard)
            self.sync(port, side="laptop")
            self.assertIn("this device was removed", self.sync(port, side="stranger", status=1).stderr)
        for side in ("host", "laptop", "tablet"):
            self.assertEqual(sorted(self.devices(side)), ["host", "laptop", "tablet"])
            self.assertTrue((self.base / side / "private").exists())
        self.assertFalse((self.base / "stranger/private").exists())

    def test_a_running_device_stops_once_it_was_removed(self):
        self.configure()
        with self.server() as port:
            self.sync(port)
        ids = self.devices("host")
        # Whichever ranks lower waits for calls, but either way learns of it.
        for remover, removed in ("host", "guest"), ("guest", "host"):
            with self.subTest(removed=removed):
                states = [self.base / f"{side}-state" for side in ("host", "guest")]
                saved = [shutil.copytree(state, self.base / f"saved-{state.name}") for state in states]
                self.cli(remover, "remove-device", ids[removed])
                with self.server(remover):
                    result = self.cli(removed, "run", "--port", 0, status=1)
                self.assertIn("this device was removed", result.stderr)
                for state, copy in zip(states, saved):
                    shutil.rmtree(state)
                    copy.rename(state)

    def test_group_invitations_and_discovery(self):
        first = self.configure()
        self.assertEqual(self.cli("host", "add-device").stdout, first)
        with self.server() as port:
            self.sync(port)
        second = self.add_guest("tablet")
        self.cli("tablet", "add-device", status=1)
        self.assertNotEqual(first, second)
        self.assertEqual(self.cli("host", "add-device").stdout, second)
        self.cli("stranger", "join", self.base / "stranger", code=first)
        (self.host / "private").write_text("shared")
        with self.server() as port:
            self.sync(port, status=1, side="stranger")
            self.sync(port, side="guest")
            self.assertEqual(self.pairings("host"), ([second.strip().replace("-", "")], 1))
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
            self.assertEqual(self.pairings("host"), ([], 3))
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
            # The host only relayed the edit of the tablet.
            expected = kept_versions("notes", ("guest", "phone edit"), ("tablet", "tablet edit"))
            for folder in (self.host, self.guest, tablet):
                self.wait_for_files(folder, expected)
            self.assertEqual((self.guest / "other").read_text(), "relayed")
            self.assertFalse((self.guest / "old").exists())
            (self.guest / "notes").write_text("resolved")
            self.sync(port)
        with self.server() as port:
            self.sync(port, side="tablet")
        self.assertEqual((tablet / "notes").read_text(), "resolved")

    def wait_for_files(self, folder, expected):
        """Wait until the files have this content, or are gone if it is None."""
        def content(name):
            try:
                return (folder / name).read_text()
            except (FileNotFoundError, PermissionError):  # Windows denies access while a file is replaced.
                return None

        deadline = time.monotonic() + 15
        while time.monotonic() < deadline:
            if all(content(name) == value for name, value in expected.items()):
                return
            time.sleep(0.05)
        self.fail(f"{folder.name} did not receive {list(expected)}")

    def test_running_devices_go_on_without_one_and_take_it_back(self):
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
                (self.host / "online").write_text("host online")
                # A keeps its previously configured address even after B stops.
                peers.enter_context(self.server("guest", "--interval", 1, "--connect", f"127.0.0.1:{port}"))
                peers.enter_context(self.server("tablet", "--interval", 1))
                for folder in (self.guest, tablet):
                    self.wait_for_files(folder, {"online": "host online"})

            (self.guest / "upload").write_text("from phone")
            (self.guest / "notes").write_text("edited while offline")
            (self.guest / "conflict").write_text("phone")
            (tablet / "conflict").write_text("tablet")
            (tablet / "obsolete").unlink()
            (tablet / "new").write_text("from tablet")
            self.wait_for_files(tablet, {"notes": "edited while offline"})
            self.wait_for_files(self.guest, {"new": "from tablet", "obsolete": None})
            for folder in (self.guest, tablet):
                self.wait_for_files(folder, kept_versions("conflict", ("guest", "phone"), ("tablet", "tablet")))
            self.assertEqual((self.guest / "upload").read_text(), "from phone")
            self.wait_for_files(tablet, {"upload": "from phone"})

            with self.server():
                self.wait_for_files(self.host, {"notes": "edited while offline", "new": "from tablet",
                                                "upload": "from phone", "obsolete": None})
                (self.host / "returned").write_text("host back")
                for folder in (self.guest, tablet):
                    self.wait_for_files(folder, {"returned": "host back"})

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
        (self.host / "notes").write_text("independent host edit")
        with self.server() as port:
            self.sync(port)
            self.sync(port, side="tablet")
        for folder in (self.guest, tablet):
            self.assert_versions([folder], "notes", "independent host edit")
        self.assertEqual((self.host / "notes").read_text(), "independent host edit")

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
                except ConnectionError:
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
            # A large file has a receipt of its own. The other one stays pending, so
            # the receiver cannot checkpoint before the proxy drops that receipt.
            (self.guest / "entry").write_bytes(bytes(4 << 20))
            (self.guest / "later").write_text("pending")
            journal = self.base / "host-state/group-index.log"
            self.intercept(port, lambda to_host, _: not to_host and journal.is_file())
            self.assertTrue(journal.is_file())
            self.assertFalse((self.host / "later").exists())
            self.assertEqual((self.host / "entry").stat().st_size, 4 << 20)
        (self.host / "entry").write_text("edited after restart")
        with self.server() as port:
            self.sync(port)
        self.assertEqual((self.guest / "entry").read_text(), "edited after restart")
        self.assertEqual((self.host / "later").read_text(), "pending")
        self.assertEqual(self.index("host"), self.index("guest"))

    def test_a_crash_does_not_turn_received_changes_into_edits(self):
        for planned in (True, False):
            with self.subTest(planned=planned):
                self.setUp()
                self.configure()
                for name in "edited", "deleted":
                    (self.guest / name).write_text("first")
                state = self.base / "host-state"
                with self.server() as port:
                    self.sync(port)
                before = self.index("host")
                (self.guest / "edited").write_text("second")
                (self.guest / "deleted").unlink()
                with self.server() as port:
                    self.sync(port)
                # As if the host had ended once the files were in place, but not on record.
                rows = [[False, name, self.index("host")[name]] for name in ("edited", "deleted") if planned]
                self.save_index("host", before)
                (state / "group-index.log").write_text("".join(json.dumps(row) + "\n" for row in rows))
                for name in "edited", "deleted":
                    (self.guest / name).write_text("third")
                with self.server() as port:
                    self.sync(port)
                conflicts = [] if planned else ["edited (conflict from host, %s)" % digest("second")[:4]]
                if not planned and digest("second") < digest("third"):
                    conflicts = ["edited (conflict from guest, %s)" % digest("third")[:4]]
                for folder in self.host, self.guest:
                    self.assertEqual(sorted(self.files(folder)), sorted(["deleted", "edited", *conflicts]))
                    self.assertEqual((folder / "deleted").read_text(), "third")

    def test_pairing_survives_a_link_lost_before_or_after_the_group_arrives(self):
        self.configure()
        (self.host / "entry").write_text("from host")

        with self.server() as port:
            self.intercept(port, lambda to_host, _: not to_host and self.config("host")["invitations"][0]["device"])
            self.assertIsNone(self.config("guest")["group"])
            self.intercept(port, lambda to_host, _: to_host and self.config("guest")["group"])
            self.assertEqual(self.config("guest")["invitations"], [])
            self.assertFalse((self.guest / "entry").exists())
            self.sync(port)
            self.assertEqual((self.guest / "entry").read_text(), "from host")
            (self.guest / "entry").unlink()
            self.sync(port)
            self.assertEqual(self.pairings("host"), ([], 1))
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

    @contextlib.contextmanager
    def writing(self, path):
        """Keep appending to a file that takes a moment to read."""
        done = threading.Event()
        with open(path, "ab", buffering=0) as file:
            file.write(bytes(4 << 20))

            def write():
                while not done.is_set():
                    file.write(b"more")

            worker = threading.Thread(target=write, daemon=True)
            worker.start()
            try:
                yield
            finally:
                done.set()
                worker.join()

    def test_files_still_being_written_do_not_hold_up_the_others(self):
        self.configure()
        (self.guest / "b").write_text("known version")
        with self.server() as port:
            self.sync(port)
            for name in "ad":
                (self.guest / name).write_text(name)
            with self.writing(self.guest / "b"), self.writing(self.guest / "c"):
                result = self.sync(port)
            self.assertIn('Skipped 2 files that are still changing or in use, such as "b"', result.stderr)
            self.assertEqual({p.name: p.read_text() for p in self.host.iterdir() if p.is_file()},
                             {"a": "a", "b": "known version", "d": "d"})
            self.sync(port)
            for name in "bc":
                self.assertEqual((self.host / name).read_bytes(), (self.guest / name).read_bytes())

    def test_files_changed_after_the_scan_are_skipped_until_the_next_round(self):
        self.configure()
        first, second = sorted(["one", "two"], key=digest)
        with self.server() as port:
            first_batch = [f"{i:03}" for i in range(128)]
            for name in "edited", "removed", *first_batch:
                (self.host / name).write_text("old")
            self.sync(port)
            for name in "a", "edited", "gone", "new here", "z":
                (self.guest / name).write_text("from guest")
            for name in "removed", *first_batch:
                (self.guest / name).unlink()
            (self.host / "conflict").write_text(first)
            (self.guest / "conflict").write_text(second)
            changed = False

            def change(to_host, _):
                nonlocal changed
                if not changed and not (self.host / first_batch[0]).exists():
                    changed = True
                    (self.guest / "conflict").write_text("newer edit")
                    (self.guest / "gone").unlink()
                    for name in "edited", "new here", "removed":
                        (self.host / name).write_text("from host")
                return False

            trace = self.intercept(port, change, status=0)
            self.assertTrue(changed and trace)
            self.assertEqual({p.name: p.read_text() for p in self.host.iterdir() if p.is_file()},
                             {"a": "from guest", "conflict": first, "edited": "from host",
                              "new here": "from host", "removed": "from host", "z": "from guest"})
            self.assertEqual((self.guest / "conflict").read_text(), "newer edit")
            self.sync(port)
            self.sync(port)
        folders = [self.host, self.guest]
        self.assert_versions(folders, "conflict", first, "newer edit")
        self.assert_versions(folders, "edited", "from guest", "from host")
        self.assert_versions(folders, "new here", "from guest", "from host")
        for folder in folders:
            self.assertEqual((folder / "removed").read_text(), "from host")
            self.assertFalse((folder / "gone").exists())

    def link(self, link, target):
        try:
            link.symlink_to(target)
        except OSError as exc:
            self.skipTest(f"links need more rights on Windows: {exc}")

    def files(self, folder):
        """Return the content of every file by its path, as the folder lists it."""
        return {path.relative_to(folder).as_posix(): path.read_text() for path in folder.rglob("*")
                if path.is_file() and ".lansync-work" not in path.parts}

    def test_names_that_change_only_in_case_reach_the_other_device(self):
        self.configure()
        (self.guest / "album").mkdir()
        (self.guest / "album/photo").write_text("photo")
        (self.guest / "notes").write_text("notes")
        with self.server() as port:
            self.sync(port)
            for side, old, new in (self.guest, "album", "Album"), (self.host, "Album", "album"):
                with self.subTest(new=new):
                    notes = "notes" if new == "album" else "NOTES"
                    # Wine takes a direct move for one to the same name.
                    for before, after in (old, new), (notes.swapcase(), notes):
                        (side / before).rename(side / "between")
                        (side / "between").rename(side / after)
                    # Windows can only take the new name once the old one is gone.
                    self.sync(port)
                    self.sync(port)
                    for folder in self.host, self.guest:
                        self.assertEqual(self.files(folder), {f"{new}/photo": "photo", notes: "notes"})

    @unittest.skipUnless(WINDOWS == [False, True], "syncs from another system to Windows")
    def test_names_that_windows_cannot_store_stay_on_the_other_device(self):
        self.configure()
        fine = {"Album/one": "1", "Readme": "upper", "fine": "fine"}
        refused = {"a:b": "stream", "nul.txt": "device", "dot.": "dot", "..\\up": "escape",
                   "album/two": "2", "readme": "lower"}
        for path, content in {**fine, **refused}.items():
            (self.host / path).parent.mkdir(exist_ok=True)
            (self.host / path).write_text(content)
        with self.server() as port:
            self.assertIn(f"Skipped {len(refused)} file(s)", self.sync(port).stderr)
            (self.guest / "fine").write_text("still syncs")
            result = self.sync(port).stderr
            self.assertIn(f"Skipped {len(refused)} file(s)", result)
            self.assertNotIn("Received", result)
            fine["fine"] = "still syncs"
            self.assertEqual(self.files(self.guest), fine)
            self.assertEqual(self.files(self.host), {**fine, **refused})
            # They follow once nothing is in their way.
            shutil.rmtree(self.host / "album")
            for name in "Readme", "a:b", "nul.txt", "dot.", "..\\up":
                (self.host / name).unlink()
            self.sync(port)
            self.assertNotIn("Skipped", self.sync(port).stderr)
        expected = {"Album/one": "1", "readme": "lower", "fine": "still syncs"}
        for folder in self.host, self.guest:
            self.assertEqual(self.files(folder), expected)

    def test_stored_digests_match_the_reference_for_every_size_class(self):
        self.configure()
        contents = {str(size): os.urandom(size)
                    for size in (0, 1, 3, 4, 8, 9, 16, 17, 128, 129, 240, 241, 1024, 65536, 300001)}
        for name, data in contents.items():
            (self.guest / name).write_bytes(data)
        with self.server() as port:
            self.sync(port)
        expected = {name: digest(data) for name, data in contents.items()}
        for side in "host", "guest":
            index = self.index(side)
            self.assertEqual({name: entry["file"]["hash"] for name, entry in index.items()}, expected)
            self.assertEqual([index[name]["file"]["size"] for name in contents], [*map(int, contents)])

    @contextlib.contextmanager
    def denied(self, path, mode=0):
        """Take away the rights to a file or folder."""
        before = path.stat().st_mode
        path.chmod(mode)
        try:
            if os.name == "nt" or os.geteuid() == 0:
                self.skipTest("rights do not apply here")
            yield
        finally:
            path.chmod(before)

    @unittest.skipIf(any(WINDOWS), "needs rights and names of Unix")
    def test_what_cannot_sync_is_reported_once_and_leaves_the_rest_alone(self):
        self.configure()
        for path in "secret", "closed/file", "locked/old":
            (self.guest / path).parent.mkdir(exist_ok=True)
            (self.guest / path).write_text("shared")
        with self.server() as port:
            self.sync(port)
        Path(os.fsdecode(bytes(self.guest) + b"/bad\xff")).write_text("no name")
        (self.guest / "new").write_text("new")
        (self.host / "locked/new").write_text("new")
        (self.host / "locked/old").write_text("edited")
        (self.host / "fine").write_text("fine")
        with self.denied(self.guest / "secret"), self.denied(self.guest / "closed"), \
                self.denied(self.guest / "locked", 0o555):
            with self.server() as port:
                for _ in range(3):
                    message = self.sync(port, status=2).stderr
                self.assertNotIn("Sent", message)
            for text in ('Could not sync 4 files, such as "closed": access was denied',
                         "its name is not Unicode; rename it", "5 file(s) did not sync."):
                self.assertIn(text, message)
            # The other device hears why its files do not arrive, and only once.
            self.assertEqual(self.served.count("on guest, access was denied"), 1, self.served)
            self.assertEqual((self.guest / "fine").read_text(), "fine")
            self.assertEqual((self.guest / "locked/old").read_text(), "shared")
        # A file that cannot be read was not deleted.
        self.assertEqual(self.files(self.host), {
            "secret": "shared", "closed/file": "shared", "locked/old": "edited", "locked/new": "new",
            "new": "new", "fine": "fine"})
        with self.server() as port:
            self.sync(port, status=2)
        self.assertEqual((self.guest / "locked/new").read_text(), "new")

    @unittest.skipIf(any(WINDOWS), "needs rights of Unix")
    def test_edits_from_another_device_keep_the_permissions(self):
        self.configure()
        (self.host / "script").write_text("one")
        (self.host / "script").chmod(0o755)
        with self.server() as port:
            self.sync(port)
            (self.guest / "script").write_text("two")
            self.sync(port)
        self.assertEqual((self.host / "script").read_text(), "two")
        self.assertEqual((self.host / "script").stat().st_mode & 0o777, 0o755)

    def test_a_large_file_continues_after_an_interruption(self):
        self.configure()
        content = os.urandom(24 << 20)
        with self.server() as port:
            self.sync(port)
            (self.guest / "movie").write_bytes(content)
            sent = 0

            def break_connection(to_host, data):
                nonlocal sent
                sent += len(data)
                return sent > 16 << 20

            self.intercept(port, break_connection)
        # Neither device needs to remember the interruption. Only one file can use what arrived.
        (self.guest / "twin").write_bytes(content)
        with self.server() as port:
            trace = self.intercept(port, lambda *_: False, status=0)
            self.assertLess(len(trace), (12 + 24) << 20)
        for name in "movie", "twin":
            self.assertEqual((self.host / name).read_bytes(), content)

    def test_devices_that_stall_do_not_keep_others_from_syncing(self):
        self.configure()
        (self.host / "large").write_bytes(os.urandom(8 << 20))
        with self.server() as port:
            self.sync(port)
        self.add_guest("tablet")
        (self.host / "large").write_bytes(os.urandom(8 << 20))
        with self.server() as port, contextlib.ExitStack() as strangers:
            for _ in range(6):
                stranger = socket.create_connection(("127.0.0.1", port), source_address=("127.0.0.2", 0))
                strangers.enter_context(stranger).sendall(b"\0")
            self.sync(port, side="tablet")
            # A device that vanishes during a transfer only holds up the others for a moment.
            with socket.socket() as proxy:
                proxy.bind(("127.0.0.1", 0))
                proxy.listen()
                guest = subprocess.Popen(
                    self.args("guest", "run", "--once", "--connect", "127.0.0.1:%d" % proxy.getsockname()[1]),
                    stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
                self.addCleanup(guest.wait)
                self.addCleanup(guest.kill)
                with proxy.accept()[0] as caller, socket.create_connection(("127.0.0.1", port)) as host:
                    passed = 0
                    while passed < 1 << 20:
                        for sock in select.select([caller, host], [], [], 5)[0]:
                            data = sock.recv(65536)
                            passed += len(data)
                            (host if sock is caller else caller).sendall(data)
                    started = time.monotonic()
                    self.assertIn("syncing with another one", self.sync(port, side="tablet", status=1).stderr)
                    while self.run_once("tablet", port).returncode:
                        self.assertLess(time.monotonic() - started, 40)

    @unittest.skipIf(any(WINDOWS), "Windows has no such limit")
    def test_many_folders_do_not_need_as_many_open_files(self):
        import resource
        self.patience = 60
        limits = resource.getrlimit(resource.RLIMIT_NOFILE)
        self.addCleanup(resource.setrlimit, resource.RLIMIT_NOFILE, limits)
        resource.setrlimit(resource.RLIMIT_NOFILE, (1024, limits[1]))
        self.configure()
        folders = [f"{i}/a/b/c/d/e/f/g" for i in range(1100)]
        for folder in folders:
            (self.host / folder).mkdir(parents=True)
            (self.host / folder / "kept").touch()
            (self.host / folder / "deleted").touch()
        with self.server() as port:
            self.sync(port)
            for folder in folders:
                (self.host / folder / "deleted").unlink()
            self.sync(port)
        self.assertEqual(sorted(self.files(self.guest)), sorted(f"{folder}/kept" for folder in folders))

    def run_once(self, side, port):
        return subprocess.run(self.args(side, "run", "--once", "--connect", f"127.0.0.1:{port}"),
                              capture_output=True, timeout=30)

    def test_pairing_codes_run_out_and_can_be_cancelled(self):
        self.configure()
        with self.server() as port:
            self.sync(port)
        first = self.add_guest("tablet")
        self.cli("host", "cancel-code")
        self.assertIn("no unused pairing code", self.cli("host", "cancel-code", status=1).stderr)
        with self.server() as port:
            self.sync(port, side="tablet", status=1)
        self.assertIn("no longer valid", self.served)
        self.assertNotEqual(self.add_guest("laptop"), first)
        path = self.base / "host-state/config.json"
        config = self.config("host")
        self.assertAlmostEqual(config["invitations"][-1]["expires"], time.time() + 86400, delta=60)
        config["invitations"][-1]["expires"] = int(time.time()) - 1
        path.write_text(json.dumps(config))
        with self.server() as port:
            self.sync(port, side="laptop", status=1)
            self.sync(port)
        self.assertEqual(len(self.devices("host")), 2)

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
            (self.host / "other").write_text("still syncs")
            (self.guest / "item/mine").write_text("local")
            failure = self.sync(port, status=2).stderr
            self.assertIn('a folder named "item" is in the way', failure)
            self.assertIn('on host, a file named "item" is in the way', failure)
            self.assertIn("2 file(s) did not sync.", failure)
            self.assertEqual(self.files(self.guest), {"item/mine": "local", "other": "still syncs"})
            (self.guest / "item/mine").unlink()
            # The emptied folder makes way by itself.
            self.sync(port)
        self.assertEqual((self.guest / "item").read_text(), "file again")

    def test_interrupted_work_directory_setup_is_completed(self):
        # A process can end before the marker is written.
        for owner in (None, b"", b"lansync-dir-v1\nhalf"):
            with self.subTest(owner=owner):
                self.setUp()
                work = self.guest / ".lansync-work"
                work.mkdir(parents=True)
                if owner is not None:
                    (work / "owner").write_bytes(owner)
                self.configure()
                (self.host / "photos").mkdir()
                (self.host / "photos/one").write_text("one")
                with self.server() as port:
                    self.sync(port)
                self.assertEqual((self.guest / "photos/one").read_text(), "one")
                self.assertEqual([*self.guest.rglob(".lansync-work")], [work])
        # Anything else under the reserved name is not ours to adopt.
        for name in "foreign", "gone":
            work = self.guest / name / ".lansync-work"
            work.mkdir(parents=True)
            (work / "data").write_text("keep")
        (self.guest / "other").write_text("still syncs")
        with self.server() as port:
            self.assertIn("is not from LANSync", self.sync(port, status=2).stderr)
        self.assertEqual((work / "data").read_text(), "keep")
        self.assertEqual((self.host / "other").read_text(), "still syncs")

    def test_symlink_and_missing_mount_do_not_delete_data(self):
        self.configure()
        outside = self.base / "outside"
        outside.write_text("external")
        self.link(self.guest / "link", outside)
        (self.host / "file").write_text("persist")
        with self.server() as port:
            self.sync(port)
        self.assertFalse((self.host / "link").exists())
        (self.guest / "file").unlink()
        self.link(self.guest / "file", outside)
        (self.guest / "other").write_text("still syncs")
        with self.server() as port:
            self.assertIn("replaced by a link", self.sync(port, status=2).stderr)
        self.assertEqual((self.host / "other").read_text(), "still syncs")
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

    def test_an_older_folder_that_comes_back_replaces_no_newer_edits(self):
        self.configure()
        for name in "same", "edited", "deleted":
            (self.host / name).write_text("old")
        with self.server() as port:
            self.sync(port)
        # As if the drive with the folder was not mounted for a while.
        self.host.rename(self.base / "drive")
        (self.guest / "edited").write_text("new")
        (self.guest / "deleted").unlink()
        with self.server() as port:
            self.sync(port)
        self.assertEqual((self.host / "edited").read_text(), "new")
        shutil.rmtree(self.host)
        (self.base / "drive").rename(self.host)
        with self.server() as port:
            self.sync(port)
            # What is only in the older folder can be all that is left of it.
            expected = {"same": "old", "deleted": "old",
                        **kept_versions("edited", ("host", "old"), ("guest", "new"))}
            for folder in self.host, self.guest:
                self.assertEqual({name: (folder / name).read_text() for name in self.files(folder)}, expected)
            (self.host / "same").write_text("again")
            self.sync(port)
        self.assertEqual((self.guest / "same").read_text(), "again")


if __name__ == "__main__":
    unittest.main()
