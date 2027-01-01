"""Standalone file-transfer tests. No USB hardware or administrator access needed."""
from contextlib import contextmanager, suppress, redirect_stderr, redirect_stdout
import hashlib
import importlib.util
import io
import json
import os
from pathlib import Path
import shutil
import signal
import socket
import struct
import subprocess
import sys
import tempfile
import time
import unittest
import zipfile
from unittest.mock import Mock, call, patch

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "usb-file.py"
spec = importlib.util.spec_from_file_location("usb_file", SCRIPT)
usb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(usb)
SESSION = "1234567890abcdef" * 2
PEER = "fe80::100"
SHELL = os.environ.get("TEST_SHELL", "bash")


def marker(verb):
    tag = hashlib.sha256(SESSION.encode()).hexdigest() if verb == "READY" else SESSION
    return f"{verb} {tag}\n".encode()


def frame(*items):
    """Independent wire fixture. Use data=None for a directory."""
    records = []
    total = sum(len(data) for _, _, data in items if data is not None)
    header = struct.pack("!4sIQ", b"UDT2", len(items), total)
    tree = hashlib.sha256(header)
    for parent, name, data in items:
        name = name.encode() if isinstance(name, str) else name
        kind = b"D" if data is None else b"F"
        record = struct.pack("!cIBQ", kind, parent, len(name), len(data or b"")) + name
        records.append(record)
        tree.update(record)
        if data is not None:
            digest = hashlib.sha256(data).digest()
            records.extend((data, digest))
            tree.update(digest)
    return header + b"".join(records) + tree.digest() + marker("END")


def single(data, name="note.txt"):
    return frame((0, name, data))


def desktop_downloads(parent):
    """A previously interrupted desktop copy and an unrelated, similarly named folder."""
    folder = parent / "backup"
    stage = folder / ".usb-direct-transfer"
    partial = stage / ".damaged-example-1" / "0"
    partial.parent.mkdir(parents=True)
    (stage / "format").write_bytes(b"usb-direct-transfer staging v1\n")
    partial.write_bytes(b"unfinished")
    ordinary = folder / "archive" / stage.name / "format"
    ordinary.parent.mkdir(parents=True)
    ordinary.write_bytes(b"ordinary")
    return folder, stage, partial, ordinary


class ScriptedCable:
    def __init__(self, message):
        self.message = message
        self.sock = Mock()
        self.sock.sendall.return_value = None

    @contextmanager
    def connection(self, wait):
        yield self.sock, io.BytesIO(self.message)

    def check(self):
        pass

    def wait_for_enter(self):
        pass


class CopyTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)

    def test_folder_selection_excludes_only_the_desktop_pairing_store(self):
        home = self.folder / "fake-home"
        settings = home / ".local/share/usb-direct-transfer/pairing"
        settings.mkdir(parents=True, mode=0o700)
        marker = settings / "computer.json"
        marker.write_text("dummy marker only")
        marker.chmod(0o600)
        notes = home / "notes.txt"
        notes.write_text("send me")
        ordinary = home / "pairing/computer.json"
        ordinary.parent.mkdir()
        ordinary.write_text("ordinary file")
        files = [entry.path for entry in usb.prepare_sources([home]).entries
                 if entry.kind == b"F"]
        self.assertCountEqual(files, [notes, ordinary])
        alias = self.folder / "alias"
        alias.symlink_to(settings)
        for choice in (settings, marker, alias / marker.name):
            with self.assertRaisesRegex(ValueError, "private pairing"):
                usb.prepare_sources([choice])

    def test_ubuntu_skips_desktop_staging_only_with_its_marker(self):
        folder, stage, partial, ordinary = desktop_downloads(self.folder)
        selected = usb.prepare_sources([folder])
        self.assertEqual([e.path for e in selected.entries if e.kind == b"F"], [ordinary])
        for path in (stage, partial):
            with self.assertRaisesRegex(ValueError, "staging data"):
                usb.prepare_sources([path])

    def source(self, data):
        path = self.folder / "source.txt"
        path.write_bytes(data)
        return usb.prepare_sources([path])

    def receive(self, message, *, limit=usb.LIMIT, expected=None, check=lambda: None):
        self.sock = Mock()
        with redirect_stdout(io.StringIO()):
            return usb.receive_tree(self.sock, io.BytesIO(message), SESSION,
                                    self.folder, limit, check, expected)

    def save(self, filename, data):
        return self.receive(single(data, filename))

    def test_rejects_every_truncation_including_empty_file_and_final_receipt(self):
        message = frame((0, "café", None), (1, "empty", b""), (1, "notes", b"\0\xff"))
        for end in range(len(message)):
            with self.assertRaises(ValueError):
                self.receive(message[:end])
            self.assertNotIn(call(marker("SAVED")), self.sock.sendall.call_args_list)
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_file_and_tree_checksums_independently_reject_damage(self):
        message = frame((0, "album", None), (1, "photo.jpg", b"original"))
        for bad in (message.replace(b"original", b"modified"),
                    message.replace(b"album", b"other"),
                    message.replace(b"photo.jpg", b"photo.png")):
            with self.assertRaisesRegex(ValueError, "checksum"):
                self.receive(bad)
            self.assertNotIn(call(marker("SAVED")), self.sock.sendall.call_args_list)
            self.assertEqual(list(self.folder.iterdir()), [])

    def test_bounded_streaming_and_byte_sequences_across_chunks(self):
        data = b"a" * (usb.CHUNK - 1) + "😃".encode() + b"x" * usb.CHUNK
        stream = io.BytesIO(data + b"end")
        sizes = []

        def writer(chunk):
            self.assertLessEqual(len(chunk), usb.CHUNK)
            sizes.append(len(chunk))
            return len(chunk)

        actual = usb.stream_file(stream, len(data), writer, usb.Progress("Receiving", len(data), 1), 1)
        self.assertEqual(sizes, [usb.CHUNK, usb.CHUNK, 3])
        self.assertEqual(stream.read(), b"end")
        self.assertEqual(actual, hashlib.sha256(data).digest())
        raw = data + b"\xf0\x9f\xc3!\0\xff" + marker("END") + bytes(range(256))
        self.assertEqual(self.save("binary", raw).read_bytes(), raw)

    def test_rejects_unsafe_names_and_invalid_parents(self):
        names = ("", ".", "..", "../sibling", "/tmp/elsewhere", "dir/file",
                 r"..\file", "a\0b", "a\nb", "a\u2028b", "a\u2029b", "a\u202eb", b"\xff")
        bad = [single(b"a", name) for name in names]
        bad.extend((frame((1, "missing", b"bad")), frame((0, "file", b""), (1, "inner", b""))))
        for message in bad:
            with self.assertRaises(ValueError):
                self.receive(message)
            self.assertEqual(list(self.folder.iterdir()), [])

    def test_duplicate_paths_abort_the_entire_batch(self):
        for other in (b"bad", None):
            with self.assertRaises(FileExistsError):
                self.receive(frame((0, "same", b"first"), (0, "same", other)))
            self.assertEqual(list(self.folder.iterdir()), [])

    def test_invalid_header_and_size_do_not_allocate_file_bodies(self):
        for header in (usb.HEADER.pack(b"BAD!", 1, 0), usb.HEADER.pack(b"UDT2", 0, 0),
                       usb.HEADER.pack(b"UDT2", 1, usb.LIMIT + 1),
                       usb.HEADER.pack(b"UDT2", usb.MAX_ITEMS + 1, 0)):
            with self.assertRaises(ValueError):
                self.receive(header)
            self.sock.sendall.assert_not_called()
        for kind, size in ((b"L", 0), (b"D", 1), (b"F", 9)):
            header = usb.HEADER.pack(b"UDT2", 1, 1)
            with self.assertRaises(ValueError):
                self.receive(header + usb.RECORD.pack(kind, 0, 1, size) + b"a")
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_sum_checked_separately_from_individual_file_limit(self):
        content = frame((0, "a", b"123"), (0, "b", b"456"))
        saved = self.receive(content, limit=3)
        self.assertEqual((saved/"b").read_bytes(), b"456")
        with self.assertRaisesRegex(ValueError, "exceeds"):
            self.receive(frame((0, "a", b"1234"), (0, "b", b"")), limit=3)
        self.assertEqual(list(self.folder.iterdir()), [saved])

    def test_hidden_nested_names_and_visible_single_downloads(self):
        self.assertEqual(self.save(".profile", b"data").name, "received.profile")
        saved = self.receive(frame((0, "docs", None), (1, ".hidden", b"text"), (1, "empty", None)))
        self.assertTrue((saved/"docs"/"empty").is_dir())
        self.assertEqual((saved/"docs"/".hidden").read_bytes(), b"text")
        self.assertEqual(saved.stat().st_mode & 0o777, 0o700)

    def test_names_fit_even_with_collision_numbers(self):
        self.assertEqual(usb.copy_name("photo\n1.png"), "photo_1.png")
        self.assertEqual(usb.copy_name("weird\u202ename.pdf"), "weird_name.pdf")
        self.assertEqual(usb.copy_name("archive.tar.gz", "-returned"), "archive-returned.tar.gz")
        self.assertEqual(usb.copy_name("README", "-returned"), "README-returned")
        name = usb.copy_name(("東" * 100) + ".mkv")
        first = self.save(name, b"\0\x11")
        second = self.save(name, b"\xff\0")
        self.assertTrue(first.name.endswith(".mkv"))
        self.assertTrue(second.name.endswith("-1.mkv"))
        self.assertTrue(all(len(p.name.encode()) <= 255 for p in (first, second)))
        self.assertEqual(first.read_bytes(), b"\0\x11")

    def test_symlinks_and_special_files_are_never_followed(self):
        path = self.folder / "test"
        for create in (lambda p: p.symlink_to(self.folder), os.mkfifo):
            create(path)
            with self.assertRaisesRegex(ValueError, "unsupported"):
                usb.prepare_sources([self.folder])
            path.unlink()
        with self.assertRaises(ValueError):
            usb.prepare_sources([])

    def test_disk_full_mid_write_and_short_write(self):
        def fail(chunk):
            raise OSError("disk full")
        for writer in (fail, lambda chunk: len(chunk) - 1):
            with self.assertRaises(OSError):
                usb.stream_file(io.BytesIO(b"body"), 4, writer, usb.Progress("Receiving", 4, 1), 1)

    def test_configured_limit_applies_to_nested_files_before_reading(self):
        self.assertEqual(usb.LIMIT, 64 * usb.GIB)
        with (self.folder / "large.bin").open("wb") as out:
            out.truncate(usb.GIB + 1)
        with self.assertRaisesRegex(ValueError, "1 GiB"):
            usb.prepare_sources([self.folder], usb.GIB)
        self.assertEqual(usb.prepare_sources([self.folder]).size, usb.GIB + 1)

    def test_override_is_passed_to_mac_and_ubuntu(self):
        output = io.StringIO()
        args = ["usb-file.py", "--max-gib", "256", "receive", "--to", str(self.folder)]
        with patch.object(usb.sys, "argv", args), patch.object(usb, "Cable") as cable, \
             patch.object(usb, "transfer") as transfer, redirect_stdout(output):
            cable.return_value.mac = PEER
            usb.main()
        self.assertIn(f'receive {256 * usb.GIB} ', output.getvalue())
        self.assertEqual(transfer.call_args.args[-1], 256 * usb.GIB)
        for invalid in ("0", "-1", "0.5", str(2**33)):
            args[2] = invalid
            with patch.object(usb.sys, "argv", args), redirect_stderr(io.StringIO()), \
                 self.assertRaises(SystemExit) as exc:
                usb.main()
            self.assertEqual(exc.exception.code, 2)

    def test_active_terminal_shows_item_and_byte_progress(self):
        terminal = io.StringIO()
        terminal.isatty = lambda: True
        with redirect_stderr(terminal):
            self.receive(frame((0, "dir", None), (1, "file", b"y" * usb.MIB)))
        self.assertIn("Receiving 2/2 items", terminal.getvalue())
        self.assertIn("1.0 / 1.0 MiB (100.0%)", terminal.getvalue())

    def test_no_request_when_destination_lacks_space_for_entire_selection(self):
        with patch.object(usb.shutil, "disk_usage", return_value=Mock(free=usb.RESERVE + 4999)), \
             self.assertRaisesRegex(OSError, "free space"):
            self.receive(frame((0, "one", b"0"*2500), (0, "two", b"1"*2500)))
        self.sock.sendall.assert_not_called()
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_source_changed_before_sending(self):
        original = self.source(b"orig")
        replacement = self.folder / "other.bin"
        replacement.write_bytes(b"edit")
        replacement.replace(original.entries[0].path)
        sock = Mock()
        with self.assertRaisesRegex(ValueError, "changed"):
            usb.send_tree(sock, io.BytesIO(marker("GET")), SESSION, original)
        self.assertEqual(sock.sendall.call_count, 1)

    def test_change_during_read_prevents_end_marker(self):
        source = self.source(b"original")
        sock = Mock()
        def mutate(data):
            if data == b"original":
                source.entries[0].path.write_bytes(b"modified and longer")
        sock.sendall.side_effect = mutate
        with self.assertRaisesRegex(ValueError, "changed"):
            usb.send_tree(sock, io.BytesIO(marker("GET")), SESSION, source)
        self.assertNotIn(call(marker("END")), sock.sendall.call_args_list)

    def test_interrupted_multichunk_save_cleans_up_earlier_files(self):
        content = frame((0, "early", b"done"), (0, "clip.mp4", bytes(range(256)) * 24576))
        with self.assertRaisesRegex(ValueError, "ended before"):
            self.receive(content[:3*usb.MIB])
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_saved_selection_rejects_edits_and_unlisted_files(self):
        message = frame((0, "folder", None), (1, "earlier", b"first"), (1, "later", b"last"))
        for name in ("earlier", "extra"):
            with self.subTest(name=name):
                def edit():
                    stage = next(self.folder.glob(".usb-incoming-*"))
                    (stage / "folder" / name).write_bytes(b"wrong")
                with self.assertRaisesRegex(ValueError, "changed"):
                    self.receive(message, check=edit)
                self.assertNotIn(call(marker("SAVED")), self.sock.sendall.call_args_list)
                self.assertEqual(list(self.folder.iterdir()), [])

    def test_destination_alias_keeps_the_original_download_folder(self):
        storage = self.folder / "storage"
        storage.mkdir()
        alias = self.folder / "Downloads"
        alias.symlink_to(storage, target_is_directory=True)

        def redirect():
            alias.unlink()
            alias.symlink_to(self.folder, target_is_directory=True)

        sock = Mock()
        with redirect_stdout(io.StringIO()):
            saved = usb.receive_tree(sock, io.BytesIO(single(b"data")), SESSION,
                                     alias, usb.LIMIT, redirect)
        self.assertEqual(saved, storage.resolve() / "note.txt")
        self.assertEqual(saved.read_bytes(), b"data")
        self.assertFalse((alias / "note.txt").exists())
        self.assertIn(call(marker("SAVED")), sock.sendall.call_args_list)

    def test_saved_file_rejects_an_edit_between_chunks(self):
        body = b"x" * (usb.CHUNK + 1)
        update = usb.Progress.update

        def edit(progress, amount, index):
            update(progress, amount, index)
            if amount == usb.CHUNK:
                stage = next(self.folder.glob(".usb-incoming-*"))
                with (stage / "note.txt").open("r+b") as f:
                    f.write(b"changed")

        with patch.object(usb.Progress, "update", edit):
            with self.assertRaisesRegex(ValueError, "changed"):
                self.receive(single(body))
        self.assertNotIn(call(marker("SAVED")), self.sock.sendall.call_args_list)
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_disconnect_after_last_bytes_before_publish(self):
        with self.assertRaises(ConnectionError):
            self.receive(single(b"done"), check=Mock(side_effect=ConnectionError("unplugged")))
        self.assertNotIn(call(marker("SAVED")), self.sock.sendall.call_args_list)
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_publish_reservation_failure_cleans_up(self):
        with patch.object(usb.os, "replace", side_effect=OSError("failed")), self.assertRaises(OSError):
            self.receive(frame((0, "folder", None)))
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_lost_receipt_preserves_verified_copy(self):
        cable = ScriptedCable(marker("READY") + single(b"verified"))
        def drop(data):
            if data == marker("SAVED"):
                raise BrokenPipeError()
        cable.sock.sendall.side_effect = drop
        with redirect_stdout(io.StringIO()), self.assertRaises(BrokenPipeError):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        self.assertEqual((self.folder / "note.txt").read_bytes(), b"verified")
        self.assertEqual(len(list(self.folder.iterdir())), 1)

    def test_partial_or_stale_receipt_cannot_report_success(self):
        cable = ScriptedCable(marker("READY") + marker("GET") + marker("SAVED")[:-3])
        out = io.StringIO()
        with redirect_stdout(out), self.assertRaises(ValueError):
            usb.transfer(cable, SESSION, "send", self.source(b"test"), self.folder)
        self.assertNotIn("verified and saved", out.getvalue())

    def test_valid_but_different_return_is_rejected(self):
        for changed in (single(b"original", "other.txt"), single(b"modified", "source.txt")):
            cable = ScriptedCable(marker("READY") + marker("GET") + marker("SAVED") + changed)
            with redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "differ"):
                usb.transfer(cable, SESSION, "roundtrip", self.source(b"original"), self.folder)
        self.assertEqual(list(self.folder.iterdir()), [self.folder/"source.txt"])

    def test_exclusive_publish_preserves_existing_files_and_symlinks(self):
        original = self.folder / "note.txt"
        original.write_bytes(b"keep this")
        alias = self.folder / "note-1.txt"
        alias.symlink_to(original)
        with self.assertRaises(ValueError):
            usb.prepare_sources([alias])
        copy = self.save("note.txt", b"new")
        self.assertEqual(original.read_bytes(), b"keep this")
        self.assertTrue(alias.is_symlink())
        self.assertEqual(copy.name, "note-2.txt")
        self.assertEqual(copy.read_bytes(), b"new")
        self.assertEqual(copy.stat().st_mode & 0o777, 0o600)
        self.assertEqual(sorted(self.folder.iterdir()), sorted([original, alias, copy]))

    def test_disk_error_or_cancel_before_publication(self):
        for error in (OSError("disk full"), KeyboardInterrupt()):
            with patch.object(usb.os, "fsync", side_effect=error):
                with self.assertRaises(type(error)):
                    self.save("new.txt", b"data")
            self.assertEqual(list(self.folder.iterdir()), [])

    def test_periodic_sync_and_disk_failure_during_copy(self):
        payload = b"y" * (usb.CHUNK * 3 + 1)
        with patch.object(usb, "SYNC_INTERVAL", usb.CHUNK), \
             patch.object(usb.os, "fdatasync", side_effect=[None, OSError("disk full")]) as sync:
            with self.assertRaisesRegex(OSError, "disk full"):
                self.save("new.txt", payload)
            self.assertEqual(sync.call_count, 2)
        self.assertEqual(list(self.folder.iterdir()), [])
        with patch.object(usb, "SYNC_INTERVAL", usb.CHUNK), \
             patch.object(usb.os, "fdatasync") as sync:
            self.assertEqual(self.save("new.txt", payload).read_bytes(), payload)
            self.assertEqual(sync.call_count, 3)

    def test_already_verified_copy_survives_directory_sync_error(self):
        with patch.object(usb.os, "fsync", side_effect=[None, None, OSError("sync error")]):
            with self.assertRaisesRegex(OSError, "directory sync failed"):
                self.save("new.txt", b"data")
        self.assertEqual((self.folder / "new.txt").read_bytes(), b"data")

    def test_port_checks_also_apply_to_existing_helpers(self):
        device = self.folder / "3-4"
        port = device / "port"
        (port / "peer").mkdir(parents=True)
        (device / "authorized").write_text("1\n")
        usb.check_usb_port(device)
        for path in (port, port / "peer"):
            counter = path / "over_current_count"
            for value in ("2\n", "invalid"):
                counter.write_text(value)
                with self.assertRaisesRegex(ConnectionError, "overcurrent"):
                    usb.check_usb_port(device)
            counter.write_text("0\n")
        (port / "connector").mkdir()
        role = port / "connector" / "data_role"
        role.write_text("[host] device")
        usb.check_usb_port(device)
        role.write_text("host [device]")
        with self.assertRaisesRegex(ConnectionError, "data host"):
            usb.check_usb_port(device)
        with self.assertRaisesRegex(ConnectionError, "hub"):
            usb.check_usb_port(self.folder / "3-4.2")

    def test_refuses_unrelated_or_replaced_adapters(self):
        for name in ("lo", "wlan0", "en0", "../udtusb0", "udtusb0/.."):
            with self.assertRaises(ValueError):
                usb.usb_identity(name)
        with patch.object(usb, "usb_identity", return_value=("tag", 2)) as identity, \
             patch.object(usb, "discover", return_value=("fe80::2", PEER)):
            cable = usb.Cable("udtusb0")
            identity.return_value = ("tag", 3)
            with patch.object(usb.socket, "socket") as opener:
                with self.assertRaises(ConnectionError):
                    cable.connect(1)
                opener.assert_not_called()

    def test_disappearing_link_wakes_a_blocked_read(self):
        with patch.object(usb, "usb_identity", return_value=("tag", 2)) as identity, \
             patch.object(usb, "discover", return_value=("fe80::2", PEER)):
            cable = usb.Cable("udtusb0")
            reader, writer = socket.socketpair()
            reader.settimeout(4)
            with reader, writer, patch.object(cable, "connect", return_value=reader):
                start = time.monotonic()
                with self.assertRaisesRegex(ConnectionError, "disconnected"):
                    with cable.connection(1) as (_, stream):
                        identity.side_effect = FileNotFoundError()
                        stream.read(1)
                self.assertLess(time.monotonic() - start, 3)
                self.assertEqual(reader.fileno(), -1)

    def test_replug_wakes_a_blocked_writer(self):
        with patch.object(usb, "usb_identity", return_value=("tag", 2)) as identity, \
             patch.object(usb, "discover", return_value=("fe80::2", PEER)):
            cable = usb.Cable("udtusb0")
            reader, writer = socket.socketpair()
            writer.settimeout(4)
            writer.setsockopt(socket.SOL_SOCKET, socket.SO_SNDBUF, 4096)
            with reader, writer, patch.object(cable, "connect", return_value=writer):
                start = time.monotonic()
                with self.assertRaisesRegex(ConnectionError, "adapter changed"):
                    with cable.connection(1) as (sock, _):
                        identity.return_value = ("new", 3)
                        sock.sendall(b"X" * (1024 * 1024))
                self.assertLess(time.monotonic() - start, 3)
                self.assertEqual(writer.fileno(), -1)


class LocalCable(usb.Cable):
    """Test the actual TCP code with both endpoints confined to IPv6 loopback."""
    def __init__(self):
        self.name = "lo0" if sys.platform == "darwin" else "lo"
        self.identity = ("test", 0)
        self.local = self.mac = "::1"
        self.max_wait = 4

    def wait_for_enter(self):
        pass

    def check(self):
        pass

    def bind_interface(self, sock):
        # The Mac tests use ::1 at both ends without Linux's SO_BINDTODEVICE.
        if sys.platform != "darwin":
            super().bind_interface(sock)

    def connect(self, wait):
        return super().connect(min(self.max_wait, wait))


@unittest.skipUnless(Path("/usr/bin/perl").exists() and shutil.which("shasum"), "needs Perl and shasum")
class ShellTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)
        self.downloads = self.folder / "Downloads"
        self.downloads.mkdir()
        self.inbox = self.folder / "Ubuntu"
        self.inbox.mkdir()
        self.file = self.folder / "a b'c $(touch POISON).txt"
        self.file.write_bytes("Hello, Mac! ☕ 東京\n".encode())
        self.cable = LocalCable()
        with socket.socket(socket.AF_INET6, socket.SOCK_STREAM) as sock:
            sock.bind(("::1", 0))
            self.port = sock.getsockname()[1]
        port = patch.object(usb, "PORT", self.port)
        port.start()
        self.addCleanup(port.stop)

        self.bin = self.folder / "tools"
        self.bin.mkdir()
        self.tool("osascript", 'test "$1 $2" = "-l JavaScript" || exit 64\nprintf "%s\\n" "$CHOSEN"')
        self.tool("open", 'test "$1" = "-R" && test -e "$2" && echo "Revealed $2"')

    def tool(self, name, content):
        path = self.bin / name
        path.write_text("#!/bin/sh\n" + content + "\n")
        path.chmod(0o700)

    @contextmanager
    def mac(self, mode, session=SESSION, *, choices=None, limit=usb.LIMIT, installed=False, command=None):
        if choices is None:
            choices = [self.file]
        cmd = command or usb.mac_block(self.cable.mac, session, mode, limit, installed=installed)
        stubs = r'''
ifconfig() {
    echo " inet6 ::10%bad prefixlen 128"
    echo " inet6 ::1%$LOOPBACK_INDEX prefixlen 128"
}
'''
        env = dict(os.environ, HOME=str(self.folder), CHOSEN=json.dumps(list(map(str, choices))),
                   PATH=str(self.bin) + os.pathsep + os.environ["PATH"],
                   LOOPBACK_INDEX=str(socket.if_nametoindex(self.cable.name)))
        with subprocess.Popen([SHELL, "-c", stubs + cmd], cwd=self.folder, env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, start_new_session=True) as proc:
            try:
                yield proc
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGTERM)
                    proc.wait(timeout=4)
        self.assertFalse((self.folder / "POISON").exists())
        self.assertEqual(list(self.folder.rglob(".usb-incoming-*")), [])

    def batch(self, mode, paths, *, installed=False, limit=usb.LIMIT):
        selection = None if mode == "receive" else usb.prepare_sources(paths, limit)
        with self.mac(mode, choices=paths, installed=installed, limit=limit) as proc:
            with redirect_stdout(io.StringIO()):
                saved = usb.transfer(self.cable, SESSION, mode, selection, self.inbox, limit)
            output, _ = proc.communicate(timeout=5)
            self.assertEqual(proc.returncode, 0, output)
        if mode != "receive":
            self.assertIn("Verified on Mac", output)
            self.assertIn("Revealed ", output)
        if mode != "send":
            self.assertIn("Ubuntu verified and saved", output)
        return saved

    def mixed(self):
        docs = self.folder / "Docs ☕"
        (docs / "empty" / "deep").mkdir(parents=True)
        (docs / "0").mkdir()
        (docs / "0" / "0").write_bytes(b"zero")
        (docs / "inner").mkdir()
        (docs / "inner" / ".hidden").write_bytes(b"hidden")
        (docs / "inner" / "binary.mp4").write_bytes(bytes(range(256)) * 5000)
        (docs / "inner" / "zero").touch()
        other = self.folder / "Other"
        other.mkdir()
        (other / "binary.mp4").write_bytes(b"independent")
        return [self.file, docs, other]

    def snapshot(self, roots):
        result = {}
        for root in roots:
            for path in [root, *root.rglob("*")]:
                key = str(path.relative_to(root.parent))
                result[key] = None if path.is_dir() else path.read_bytes()
        return result

    def verify_batch(self, mode, *, installed=False):
        paths = self.mixed()
        before = self.snapshot(paths)
        saved = self.batch(mode, paths, installed=installed)
        self.assertEqual(before, self.snapshot(paths))
        targets = []
        if mode != "receive":
            targets.extend(self.downloads.glob("USB-*"))
        if mode != "send":
            targets.append(saved)
        self.assertEqual(len(targets), 2 if mode == "roundtrip" else 1)
        for target in targets:
            self.assertEqual(self.snapshot(target.iterdir()), before)
            self.assertEqual(target.stat().st_mode & 0o777, 0o700)
            for p in target.rglob("*"):
                self.assertEqual(p.stat().st_mode & 0o777, 0o700 if p.is_dir() else 0o600)

    def test_mixed_selection_both_ways(self):
        self.verify_batch("roundtrip")

    def test_mac_omits_pairing_data_and_rejects_direct_selection(self):
        folder = self.folder / "backup"
        settings = folder / "Library/Application Support/usb-direct-transfer/pairing"
        settings.mkdir(parents=True)
        marker = settings / "computer.json"
        marker.write_text("dummy marker")
        (folder / "computer.json").write_text("ordinary")
        saved = self.batch("receive", [folder])
        self.assertFalse((saved / settings.relative_to(self.folder)).exists())
        self.assertEqual((saved / "backup/computer.json").read_text(), "ordinary")
        alias = self.folder / "alias"
        alias.symlink_to(settings)
        for choice in (settings, marker, alias / marker.name):
            with self.mac("receive", choices=[choice]) as proc:
                output, _ = proc.communicate(timeout=5)
                self.assertNotEqual(proc.returncode, 0, output)
                self.assertIn("private pairing", output)

    def test_mac_skips_desktop_staging_only_with_its_marker(self):
        folder, stage, partial, ordinary = desktop_downloads(self.folder)
        saved = self.batch("receive", [folder])
        self.assertFalse((saved / stage.relative_to(self.folder)).exists())
        self.assertEqual((saved / ordinary.relative_to(self.folder)).read_bytes(), b"ordinary")
        for path in (stage, partial):
            with self.mac("receive", choices=[path]) as proc:
                output, _ = proc.communicate(timeout=5)
                self.assertNotEqual(proc.returncode, 0, output)
                self.assertIn("staging data", output)

    def test_receive_mixed_selection(self):
        self.verify_batch("receive")

    def test_cli_multiple_paths_and_return_destination(self):
        paths = self.mixed()
        argv = ["usb-file.py", "roundtrip", *map(str, paths), "--to", str(self.inbox)]
        output = io.StringIO()
        transfer = usb.transfer

        def run_printed_command(*args):
            printed = output.getvalue().split("Paste this block into Mac Terminal:\n\n")[1]
            with self.mac("roundtrip", command=printed) as proc:
                result = transfer(*args)
                log, _ = proc.communicate(timeout=5)
                self.assertEqual(proc.returncode, 0, log)
            return result

        with redirect_stdout(output), patch.object(usb.sys, "argv", argv), \
             patch.object(usb, "Cable", return_value=self.cable), \
             patch.object(usb, "transfer", side_effect=run_printed_command):
            usb.main()
        saved = next(self.inbox.glob("USB-returned-*"))
        self.assertEqual(self.snapshot(saved.iterdir()), self.snapshot(paths))
        self.assertIn(str(saved), output.getvalue())

    def test_send_mixed_selection_with_local_mac_helper(self):
        shutil.copyfile(SCRIPT.with_name("usb-mac.pl"), self.downloads/"usb-mac.pl")
        self.verify_batch("send", installed=True)

    def test_wrong_local_mac_helper_is_not_run(self):
        (self.downloads/"usb-mac.pl").write_text('open my $f, ">", "POISON";')
        with self.mac("receive", installed=True) as proc:
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Check the version", output)

    def test_receive_single_empty_folder(self):
        empty = self.folder / "empty"
        empty.mkdir()
        saved = self.batch("receive", [empty])
        self.assertEqual(list(saved.iterdir()), [saved/"empty"])
        self.assertTrue((saved/"empty").is_dir())

    def test_two_matching_root_names_are_kept_in_both_directions(self):
        paths = []
        for name in ["left", "right"]:
            folder = self.folder/name
            folder.mkdir()
            item = folder/"document.pdf"
            item.write_text(name)
            paths.append(item)
        for mode in ("receive", "roundtrip"):
            saved = self.batch(mode, paths)
            self.assertEqual((saved/"document.pdf").read_text(), "left")
            self.assertEqual((saved/"document-1.pdf").read_text(), "right")

    def test_mac_long_duplicate_names_fit_on_ubuntu(self):
        name = "東" * 83 + ".jpeg"
        files = []
        for label in ("a", "b"):
            directory = self.folder / label
            directory.mkdir()
            path = directory / name
            path.write_text(label)
            files.append(path)
        saved = self.batch("receive", files)
        self.assertEqual((saved / name).read_text(), "a")
        self.assertEqual((saved / usb.copy_name(name, "-1")).read_text(), "b")

    def test_batch_limit_is_per_file_not_sum(self):
        a, b = self.folder/"a", self.folder/"b"
        a.write_bytes(b"a" * usb.MIB)
        b.write_bytes(b"b" * usb.MIB)
        for mode in ("receive", "roundtrip"):
            saved = self.batch(mode, [a, b], limit=usb.MIB)
            self.assertEqual(self.snapshot(saved.iterdir()), self.snapshot([a, b]))

    def test_mac_chooser_rejects_cancel_and_links_inside_a_folder(self):
        folder = self.folder / "links"
        folder.mkdir()
        (folder/"alias").symlink_to(self.file)
        for choices, message in (([], "No files"), ([folder], "Symbolic link")):
            with self.mac("receive", choices=choices) as proc:
                output, _ = proc.communicate(timeout=5)
                self.assertNotEqual(proc.returncode, 0, output)
                self.assertIn(message, output)

    def test_mac_rejects_changes_after_selection(self):
        with self.mac("receive") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                self.file.write_bytes(b"changed")
                usb.request(sock, "RECEIVE", SESSION)
                usb.exact(stream, usb.HEADER.size)
                usb.request(sock, "GET", SESSION)
                self.assertEqual(stream.read(1), b"")
            output, _ = proc.communicate(timeout=5)
            self.assertIn("Source changed", output)
            self.assertNotEqual(proc.returncode, 0)

    def copy(self, mode, payload, *, expected_name=None, returned_name=None):
        self.file.write_bytes(payload)
        expected_name = expected_name or self.file.name
        destination = self.inbox if mode == "receive" else self.file.parent
        with self.mac(mode) as proc:
            with redirect_stdout(io.StringIO()):
                usb.transfer(self.cable, SESSION, mode,
                             None if mode == "receive" else usb.prepare_sources([self.file]),
                             destination)
            output, _ = proc.communicate(timeout=5)
            self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(self.file.read_bytes(), payload)
        if mode != "receive":
            copies = list(self.downloads.glob("USB-*/*"))
            self.assertEqual(len(copies), 1)
            self.assertEqual(copies[0].name, expected_name)
            self.assertEqual(copies[0].read_bytes(), payload)
            self.assertEqual(copies[0].stat().st_mode & 0o777, 0o600)
            self.assertIn("Verified on Mac", output)
        if mode != "send":
            if mode == "roundtrip":
                expected_name = returned_name or self.file.stem + "-returned" + self.file.suffix
            saved = destination / expected_name
            self.assertEqual(saved.read_bytes(), payload)
            self.assertEqual(saved.stat().st_mode & 0o777, 0o600)
            self.assertIn("Ubuntu verified and saved", output)

    def test_send(self):
        self.copy("send", self.file.read_bytes())

    def test_receive(self):
        self.copy("receive", self.file.read_bytes())

    def test_binary_roundtrip_ignores_embedded_markers(self):
        self.file = self.folder / "sample.tar.gz"
        payload = (bytes(range(256)) * 1024 + marker("END") + marker("SAVED")
                   + b"\0\r\n\xff" * 70000 + marker("DATA") + b"\x80")
        self.copy("roundtrip", payload, returned_name="sample-returned.tar.gz")

    def test_extensionless_file_roundtrip(self):
        self.file = self.folder / "README"
        self.copy("roundtrip", b"\0first\n\xfflast\0")

    def test_send_archive_and_read_back_members(self):
        self.file = self.folder / "東京 'quoted' $(touch POISON).zip"
        data = io.BytesIO()
        with zipfile.ZipFile(data, "w") as archive:
            archive.writestr("folder/sample.bin", bytes(range(256)) * 400)
            archive.writestr("notes.txt", "Café")
        self.copy("send", data.getvalue())
        with zipfile.ZipFile(next(self.downloads.glob("USB-*/*"))) as archive:
            self.assertIsNone(archive.testzip())
            self.assertEqual(archive.read("folder/sample.bin"), bytes(range(256)) * 400)

    def test_receive_binary_preserves_unicode_and_never_overwrites(self):
        self.file = self.folder / "-café 東京's photo.HEIC"
        existing = self.inbox / self.file.name
        existing.write_bytes(b"keep")
        self.copy("receive", bytes(range(256)) * 3000, expected_name="-café 東京's photo-1.HEIC")
        self.assertEqual(existing.read_bytes(), b"keep")

    def test_unicode_spaces_survive_mac_send_and_roundtrip(self):
        folder = self.folder / "Project\u00a0A"
        folder.mkdir()
        (folder / "Screenshot 5.30\u202fPM.png").write_bytes(b"picture")
        (folder / "東京\u3000旅行.txt").write_bytes(b"notes")
        for mode in ("receive", "roundtrip"):
            with self.subTest(mode=mode):
                saved = self.batch(mode, [folder])
                self.assertEqual(self.snapshot(saved.iterdir()), self.snapshot([folder]))

    def test_receive_no_extension_preserves_trailing_bytes(self):
        self.file = self.folder / "LICENSE"
        self.copy("receive", b"\xff\xfeABC\0\0\x1a\r\n\n")

    def test_receive_newline_in_filename_reads_the_chosen_file(self):
        neighbor = self.folder / "selected"
        neighbor.write_bytes(b"wrong file")
        self.file = self.folder / "selected\n"
        self.copy("receive", b"correct\0", expected_name="selected_")
        self.assertEqual(neighbor.read_bytes(), b"wrong file")

    def test_line_and_direction_controls_are_replaced_in_both_directions(self):
        path = self.folder / "line\u2028break\u2029and\u202edirection.txt"
        path.write_bytes(b"one line")
        for mode in ("receive", "roundtrip"):
            with self.subTest(mode=mode):
                saved = self.batch(mode, [path])
                suffix = "-returned" if mode == "roundtrip" else ""
                self.assertEqual(saved.name, f"line_break_and_direction{suffix}.txt")
                self.assertEqual(saved.read_bytes(), path.read_bytes())

    def test_receipt_for_executable_does_not_run_or_mark_it_executable(self):
        self.file = self.folder / "example.command"
        self.file.write_bytes(b"")
        self.file.chmod(0o700)
        self.copy("roundtrip", b"#!/bin/sh\ntouch POISON\n")
        self.assertEqual(self.file.stat().st_mode & 0o777, 0o700)

    def test_receive_above_old_limit(self):
        self.copy("receive", b"a" * (9 * usb.MIB + 9))

    def test_mac_timeout_without_a_connection_cleans_up(self):
        with patch.object(usb, "WAIT", 1), self.mac("send") as proc:
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("USB timeout", output)
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_mac_refuses_oversize_selection_before_offer(self):
        with self.file.open("wb") as out:
            out.truncate(usb.GIB + 1)
        with self.mac("receive", limit=usb.GIB) as proc:
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("exceeds the 1 GiB limit", output)
            self.assertNotIn("Sending", output)

    def test_roundtrip_above_old_limit(self):
        self.copy("roundtrip", b"F" * (10 * 1024 * 1024 - 1) + "☕".encode())

    @unittest.skipUnless(os.environ.get("USB_TEST_LARGE") == "1", "opt-in 4 GiB round trip")
    def test_four_gib_roundtrip(self):
        """Cross the unsigned 32-bit boundary without allocating file-sized buffers."""
        self.cable.max_wait = 180
        size = 4 * usb.GIB + 1
        usb.check_space(self.folder, 3 * size)
        folder = self.folder / "large group"
        folder.mkdir()
        (folder / "empty").mkdir()
        large = folder / "large.bin"
        block = bytes(range(256)) * (usb.MIB // 256)
        with large.open("wb") as out:
            for _ in range(4096):
                out.write(block)
            out.write(b"!")
        source = usb.prepare_sources([self.file, folder])
        expected = hashlib.sha256()
        for _ in range(4096):
            expected.update(block)
        expected.update(b"!")
        self.assertEqual(source.size, size + self.file.stat().st_size)
        with self.mac("roundtrip") as proc:
            saved = usb.transfer(self.cable, SESSION, "roundtrip", source, self.inbox)
            output, _ = proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 0, output)
            self.assertIn("Ubuntu verified and saved", output)
        copies = list(self.downloads.glob("USB-*"))
        self.assertEqual(len(copies), 1)
        for target in (copies[0], saved):
            self.assertEqual((target / self.file.name).read_bytes(), self.file.read_bytes())
            self.assertTrue((target / folder.name / "empty").is_dir())
            path = target / folder.name / large.name
            self.assertEqual(path.stat().st_size, size)
            with path.open("rb") as inp:
                digest = hashlib.sha256()
                while chunk := inp.read(usb.MIB):
                    digest.update(chunk)
            self.assertEqual(digest.hexdigest(), expected.hexdigest())

    def test_empty_roundtrip(self):
        self.copy("roundtrip", b"")

    def deliver_to_mac(self, message, *, cancel=False):
        with self.mac("send") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "SEND", SESSION)
                sock.sendall(message[:usb.HEADER.size])
                usb.expect(stream, "GET", SESSION)
                sock.sendall(message[usb.HEADER.size:])
                if cancel:
                    os.killpg(proc.pid, signal.SIGINT)
                else:
                    with suppress(OSError):
                        sock.shutdown(socket.SHUT_WR)
                output, _ = proc.communicate(timeout=5)
                self.assertNotEqual(proc.returncode, 0, output)
                self.assertNotIn("Verified on Mac", output)
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_mac_keeps_the_original_download_folder(self):
        storage = self.folder / "storage"
        self.downloads.rename(storage)
        self.downloads.symlink_to(storage, target_is_directory=True)
        contents = single(b"data")
        with self.mac("send") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "SEND", SESSION)
                sock.sendall(contents[:usb.HEADER.size])
                usb.expect(stream, "GET", SESSION)
                self.downloads.unlink()
                self.downloads.symlink_to(self.inbox, target_is_directory=True)
                sock.sendall(contents[usb.HEADER.size:])
                usb.expect(stream, "SAVED", SESSION)
                output, _ = proc.communicate(timeout=5)
                self.assertEqual(proc.returncode, 0, output)
        self.assertEqual(next(storage.glob("USB-*/note.txt")).read_bytes(), b"data")
        self.assertEqual(list(self.inbox.iterdir()), [])

    def test_mac_rejects_an_edited_staged_selection(self):
        contents = frame((0, "folder", None), (1, "first", b"first"),
                         (1, "later", b"x" * usb.CHUNK + b"last"))
        split = contents.index(b"last")
        for name in ("first", "extra", "later"):
            with self.subTest(name=name), self.mac("send") as proc:
                with self.cable.connection(4) as (sock, stream):
                    usb.expect(stream, "READY", SESSION)
                    usb.request(sock, "SEND", SESSION)
                    sock.sendall(contents[:usb.HEADER.size])
                    usb.expect(stream, "GET", SESSION)
                    sock.sendall(contents[usb.HEADER.size:split])
                    # Hold back the final bytes until the second file is in progress.
                    deadline = time.monotonic() + 3
                    while True:
                        later = next(self.downloads.glob(".usb-incoming-*/folder/later"), None)
                        if later and later.stat().st_size == usb.CHUNK:
                            break
                        self.assertLess(time.monotonic(), deadline)
                        time.sleep(0.01)
                    with (later.parent / name).open("xb" if name == "extra" else "r+b") as f:
                        f.write(b"wrong")
                    sock.sendall(contents[split:])
                    output, _ = proc.communicate(timeout=5)
                    self.assertNotEqual(proc.returncode, 0, output)
                    self.assertIn("changed", output)
                    self.assertNotIn("Verified on Mac", output)
            self.assertEqual(list(self.downloads.iterdir()), [])

    def test_mac_rejects_bad_name_parent_and_duplicate(self):
        for bad in (single(b"bad", "../outside"), frame((1, "missing", None)),
                    frame((0, "name", b"first"), (0, "name", b"second"))):
            self.deliver_to_mac(bad)

    def test_mac_discard_of_oversized_or_corrupt_body(self):
        data = single(b"original")
        for bad in (data.replace(b"original", b"toolong!!"), data.replace(b"original", b"modified"),
                    data.replace(b"note.txt", b"evil.txt")):
            self.deliver_to_mac(bad)

    def test_mac_requires_space_for_entire_batch(self):
        self.tool("df", 'echo "disk 500 499 1 99% /"')
        with self.mac("send") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "SEND", SESSION)
                sock.sendall(usb.HEADER.pack(b"UDT2", 8, 10000))
                self.assertEqual(stream.read(1), b"")
            output, _ = proc.communicate(timeout=5)
            self.assertIn("Not enough free space", output)
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_cut_connection_during_later_file_on_mac(self):
        message = frame((0, "early.txt", b"completed"), (0, "later.raw", bytes(range(256))*40960))
        self.deliver_to_mac(message[:5*usb.MIB])

    def test_ctrl_c_during_mac_write_cleans_staging(self):
        self.deliver_to_mac(frame((0, "folder", None), (1, "child", b"x"*100000))[:200], cancel=True)

    def test_cut_during_return_preserves_complete_mac_copy(self):
        paths = self.mixed()
        selection = usb.prepare_sources(paths)
        with self.mac("roundtrip") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "ROUNDTRIP", SESSION)
                usb.send_tree(sock, stream, SESSION, selection)
                usb.exact(stream, usb.HEADER.size)
                # Simulate disconnect before the return was accepted.
            output, _ = proc.communicate(timeout=5)
            self.assertIn("Verified on Mac", output)
            self.assertNotIn("Ubuntu verified and saved", output)
            self.assertNotEqual(proc.returncode, 0)
        published = next(self.downloads.iterdir())
        self.assertEqual(self.snapshot(published.iterdir()), self.snapshot(paths))

    def test_existing_mac_folder_is_never_merged_or_overwritten(self):
        prior = self.downloads/"USB-existing"
        prior.mkdir()
        (prior/self.file.name).write_bytes(b"keep")
        self.batch("send", [self.file])
        self.assertEqual((prior/self.file.name).read_bytes(), b"keep")
        self.assertEqual(len(list(self.downloads.iterdir())), 2)

    def test_stale_command_gets_no_file(self):
        with self.mac("send", "0" * 32) as proc:
            with self.assertRaises(ValueError):
                usb.transfer(self.cable, SESSION, "send", usb.prepare_sources([self.file]), self.folder)
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0, output)
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_wrong_attempt_cannot_request_the_mac_selection(self):
        with self.mac("receive") as proc:
            with self.cable.connection(4) as (sock, stream):
                ready = stream.readline(80)
                self.assertEqual(ready, marker("READY"))
                self.assertNotIn(SESSION.encode(), ready)
                usb.request(sock, "RECEIVE", "0" * 32)
                self.assertEqual(stream.read(1), b"")
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("stale transfer", output)


if __name__ == "__main__":
    unittest.main()
