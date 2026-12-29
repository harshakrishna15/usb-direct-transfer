"""Standalone file-transfer tests. No USB hardware or administrator access needed."""
from contextlib import contextmanager, redirect_stderr, redirect_stdout
import hashlib
import importlib.util
import io
import os
from pathlib import Path
import shutil
import signal
import socket
import subprocess
import tempfile
import time
import unittest
import zipfile
from unittest.mock import Mock, patch

SCRIPT = Path(__file__).resolve().parents[1] / "scripts" / "usb-file.py"
spec = importlib.util.spec_from_file_location("usb_file", SCRIPT)
usb = importlib.util.module_from_spec(spec)
spec.loader.exec_module(usb)
SESSION = "1234567890abcdef" * 2
PEER = "fe80::100"
SHELL = os.environ.get("TEST_SHELL", "bash")


def frame(data):
    return b"%8d\n%s\n%s" % (len(data), hashlib.sha256(data).hexdigest().encode(), data) + marker("END")


def offer(size, name="note.txt"):
    return marker("OFFER") + f"{size}\n{name.encode().hex()}\n".encode()


class ScriptedCable:
    """Provide exact peer messages and capture each write, including receipts."""
    def __init__(self, *messages):
        self.messages = iter(messages)
        self.sockets = []

    @contextmanager
    def connection(self, wait):
        message = next(self.messages)
        sock = Mock()
        sock.sendall.return_value = None
        self.sockets.append(sock)
        if isinstance(message, BaseException):
            sock.sendall.side_effect = message
            message = self.final
        yield sock, io.BufferedReader(io.BytesIO(message))

    def check(self):
        pass

    def wait_for_enter(self):
        pass


def marker(verb):
    return f"{verb} {SESSION}\n".encode()


class CopyTests(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.folder = Path(tmp.name)

    def source(self, data):
        path = self.folder / "source.txt"
        path.write_bytes(data)
        return usb.prepare_source(path)

    def save(self, filename, data):
        path, digest = usb.save_new(self.folder, filename, io.BytesIO(frame(data)), SESSION,
                                    len(data), None, lambda: None)
        self.assertEqual(digest, hashlib.sha256(data).hexdigest())
        return path

    def test_rejects_every_truncation_and_damage(self):
        text = "Café 東京\n".encode()
        message = frame(text)
        self.assertEqual(self.save("good.txt", text).read_bytes(), text)

        def read_bad(content):
            with self.assertRaises(ValueError):
                usb.save_new(self.folder, "bad", io.BytesIO(content), SESSION,
                             len(text), None, lambda: None)

        for end in range(len(message)):
            read_bad(message[:end])
        for bad in (message.replace(text, b"!"*len(text)), message.replace(text, b"\0"*len(text)),
                    message.replace(text, b"\xff"*len(text)), b"-1\n" + message, b"1"*32 + message):
            read_bad(bad)
        self.assertEqual(list(self.folder.iterdir()), [self.folder / "good.txt"])

    def test_bounded_streaming_and_byte_sequences_across_chunks(self):
        data = b"a" * (usb.CHUNK - 1) + "😃".encode() + b"x" * usb.CHUNK
        stream = io.BytesIO(data + b"end")
        sizes = []

        def writer(chunk):
            self.assertLessEqual(len(chunk), usb.CHUNK)
            sizes.append(len(chunk))
            return len(chunk)

        actual = usb.stream_file(stream, len(data), "Receiving", writer)
        self.assertEqual(sizes, [usb.CHUNK, usb.CHUNK, 3])
        self.assertEqual(stream.read(), b"end")
        self.assertEqual(actual, hashlib.sha256(data).hexdigest())
        raw = data + b"\xf0\x9f\xc3!\0\xff" + marker("END") + bytes(range(256))
        self.assertEqual(self.save("binary", raw).read_bytes(), raw)

    def test_rejects_paths_and_malformed_names_before_requesting_data(self):
        bad_names = ("", ".", "..", "../sibling", "/tmp/elsewhere", "dir/file", r"..\file", "a\0b")
        bad = [offer(1, name) for name in bad_names]
        bad += [marker("OFFER") + b"1\n" + line for line in
                (b"ff\n", b"xyz\n", b"6\n", b"61", b"61" * 1025 + b"\n")]
        for message in bad:
            cable = ScriptedCable(message)
            with redirect_stdout(io.StringIO()), self.assertRaises(ValueError):
                usb.transfer(cable, SESSION, "receive", None, self.folder)
            cable.sockets[0].sendall.assert_not_called()
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_names_are_visible_and_fit_with_collision_numbers(self):
        self.assertEqual(usb.copy_name(".profile"), "received.profile")
        self.assertEqual(usb.copy_name("photo\n1.png"), "photo_1.png")
        self.assertEqual(usb.copy_name("weird\u202ename.pdf"), "weird_name.pdf")
        self.assertEqual(usb.copy_name("archive.tar.gz", "-returned"), "archive-returned.tar.gz")
        self.assertEqual(usb.copy_name("README", "-returned"), "README-returned")
        name = ("東" * 100) + ".mkv"
        first = self.save(name, b"\0\x11")
        second = self.save(name, b"\xff\0")
        self.assertTrue(first.name.endswith(".mkv"))
        self.assertTrue(second.name.endswith("-1.mkv"))
        self.assertTrue(all(len(p.name.encode()) <= 255 for p in (first, second)))
        self.assertEqual(first.read_bytes(), b"\0\x11")
        self.assertEqual(second.read_bytes(), b"\xff\0")

    def test_only_regular_ubuntu_sources(self):
        fifo = self.folder / "pipe"
        os.mkfifo(fifo)
        for path in (self.folder, fifo, self.folder / "missing"):
            with self.assertRaisesRegex(ValueError, "regular file"):
                usb.prepare_source(path)

    def test_disk_full_mid_write_and_short_write(self):
        def fail(chunk):
            raise OSError("disk full")

        for writer in (fail, lambda chunk: len(chunk) - 1):
            with self.assertRaises(OSError):
                usb.stream_file(io.BytesIO(b"body"), 4, "Receiving", writer)

    def test_declared_size_is_checked_before_request_and_before_writing(self):
        for size in (usb.LIMIT + 1, 2**63, 10**33):
            cable = ScriptedCable(offer(size))
            with redirect_stdout(io.StringIO()), self.assertRaises(ValueError):
                usb.transfer(cable, SESSION, "receive", None, self.folder)
            cable.sockets[0].sendall.assert_not_called()
        cable = ScriptedCable(offer(4), marker("DATA") + frame(b"changed"))
        with redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "size changed"):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        cable.sockets[1].sendall.assert_not_called()
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_configured_and_default_limit_before_reading(self):
        self.assertEqual(usb.LIMIT, 64 * usb.GIB)
        usb.check_size(usb.LIMIT, usb.LIMIT)
        usb.check_size(128 * usb.GIB, 128 * usb.GIB)
        path = self.folder / "large.txt"
        with path.open("wb") as out:
            out.truncate(usb.GIB + 1)  # sparse, discarded before any content is read
        with patch.object(usb, "stream_file") as read, self.assertRaisesRegex(ValueError, "1 GiB"):
            usb.prepare_source(path, usb.GIB)
        read.assert_not_called()

    def test_override_is_passed_to_mac_and_ubuntu(self):
        output = io.StringIO()
        args = ["usb-file.py", "--max-gib", "256", "receive", "--to", str(self.folder)]
        with patch.object(usb.sys, "argv", args), patch.object(usb, "Cable") as cable, \
             patch.object(usb, "transfer") as transfer, redirect_stdout(output):
            cable.return_value.mac = PEER
            usb.main()
        self.assertIn(f'-le {256 * usb.GIB} ]', output.getvalue())
        self.assertEqual(transfer.call_args.args[-1], 256 * usb.GIB)
        for invalid in ("0", "-1", "0.5", str(2**33)):
            args[2] = invalid
            with patch.object(usb.sys, "argv", args), redirect_stderr(io.StringIO()), \
                 self.assertRaises(SystemExit) as exc:
                usb.main()
            self.assertEqual(exc.exception.code, 2)

    def test_active_terminal_shows_progress(self):
        terminal = io.StringIO()
        terminal.isatty = lambda: True
        with redirect_stderr(terminal):
            usb.stream_file(io.BytesIO(b"y" * usb.MIB), usb.MIB, "Receiving")
        self.assertIn("Receiving 1.0 / 1.0 MiB (100.0%)", terminal.getvalue())

    def test_no_request_when_destination_lacks_space(self):
        cable = ScriptedCable(offer(5000))
        with patch.object(usb.shutil, "disk_usage", return_value=Mock(free=usb.RESERVE + 4999)), \
             redirect_stdout(io.StringIO()), self.assertRaisesRegex(OSError, "free space"):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        cable.sockets[0].sendall.assert_not_called()
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_source_replacement_or_edit_is_detected(self):
        original = self.source(b"orig")
        replacement = self.folder / "other.txt"
        replacement.write_bytes(b"edit")
        replacement.replace(original.path)
        write = Mock()
        with self.assertRaisesRegex(ValueError, "changed"):
            usb.prepare_source(original.path, expected=original, write=write)
        write.assert_not_called()
        current = usb.prepare_source(original.path)
        with self.assertRaisesRegex(ValueError, "changed"):
            usb.prepare_source(current.path, expected=current,
                               write=lambda chunk: current.path.write_bytes(b"more"))

    def test_interrupted_multichunk_save_cleans_up(self):
        data = bytes(range(256)) * (6 * usb.MIB // 256)
        partial = frame(data)[:3 * usb.MIB]
        cable = ScriptedCable(offer(len(data), "clip.mp4"), marker("DATA") + partial)
        with redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "ended before"):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        cable.sockets[1].sendall.assert_not_called()
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_disconnect_after_last_bytes_before_publish(self):
        cable = ScriptedCable(offer(4), marker("DATA") + frame(b"done"))
        cable.check = Mock(side_effect=ConnectionError("unplugged"))
        with redirect_stdout(io.StringIO()), self.assertRaises(ConnectionError):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        cable.sockets[1].sendall.assert_not_called()
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_progress_is_never_a_receipt_on_checksum_failure(self):
        message = frame(b"original").replace(b"original", b"modified")
        cable = ScriptedCable(offer(8), marker("DATA") + message)
        with patch.object(usb, "PROGRESS_INTERVAL", 0), redirect_stdout(io.StringIO()), \
             self.assertRaisesRegex(ValueError, "checksum"):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        cable.sockets[1].sendall.assert_called_once_with(b".")
        self.assertEqual(list(self.folder.iterdir()), [])

    def test_exclusive_publish_preserves_existing_files_and_symlinks(self):
        original = self.folder / "note.txt"
        original.write_bytes(b"keep this")
        alias = self.folder / "note-1.txt"
        alias.symlink_to(original)
        with self.assertRaises(ValueError):
            usb.prepare_source(alias)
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
        with patch.object(usb.os, "fsync", side_effect=[None, OSError("sync error")]):
            with self.assertRaisesRegex(OSError, "directory sync failed"):
                self.save("new.txt", b"data")
        self.assertEqual((self.folder / "new.txt").read_bytes(), b"data")

    def test_no_partial_copy_or_success_after_interrupted_upload_or_return(self):
        payload = b"test data without a trailing newline"
        message = marker("DATA") + frame(payload)
        source = self.source(payload)
        saved = self.folder / "existing.txt"
        saved.write_bytes(b"original")
        for mode, initial in [("receive", offer(len(payload), saved.name)), ("roundtrip", marker("READY"))]:
            for cut in (1, 38, 54, len(message) - 45, len(message) - 1):
                cable = ScriptedCable(initial, message[:cut])
                out = io.StringIO()
                with redirect_stdout(out), self.assertRaises(ValueError):
                    usb.transfer(cable, SESSION, mode, source if mode == "roundtrip" else None,
                                 self.folder)
                self.assertNotIn("Saved", out.getvalue())
                self.assertEqual(len(cable.sockets), 2)
                cable.sockets[1].sendall.assert_not_called()
                self.assertEqual(saved.read_bytes(), b"original")
                self.assertEqual(set(self.folder.iterdir()), {source.path, saved})

    def test_lost_receipt_preserves_verified_copy(self):
        data = b"verified"
        cable = ScriptedCable(offer(len(data)), BrokenPipeError())
        cable.final = marker("DATA") + frame(data)
        with redirect_stdout(io.StringIO()), self.assertRaises(BrokenPipeError):
            usb.transfer(cable, SESSION, "receive", None, self.folder)
        self.assertEqual((self.folder / "note.txt").read_bytes(), data)
        self.assertEqual(len(list(self.folder.iterdir())), 1)
        cable.sockets[1].sendall.assert_called_once_with(marker("SAVED"))

    def test_retries_an_empty_receipt_connection_without_resending(self):
        cable = ScriptedCable(marker("READY"), b"", marker("SAVED"))
        with patch.object(usb.time, "sleep"), redirect_stdout(io.StringIO()):
            usb.transfer(cable, SESSION, "send", self.source(b"test"), self.folder)
        self.assertEqual(len(cable.sockets), 3)
        self.assertEqual([call.args[0] for call in cable.sockets[0].sendall.call_args_list],
                         [marker("FILE"), b"test"])
        for sock in cable.sockets[1:]:
            sock.sendall.assert_not_called()

    def test_partial_or_stale_receipt_cannot_report_success(self):
        cable = ScriptedCable(marker("READY"), marker("SAVED")[:-3], marker("SAVED"))
        out = io.StringIO()
        with redirect_stdout(out), self.assertRaises(ValueError):
            usb.transfer(cable, SESSION, "send", self.source(b"test"), self.folder)
        self.assertNotIn("verified and saved", out.getvalue())
        self.assertEqual(len(cable.sockets), 2)

    def test_verified_but_wrong_return_is_rejected(self):
        cable = ScriptedCable(marker("READY"), marker("DATA") + frame(b"modified"))
        source = self.source(b"original")
        with redirect_stdout(io.StringIO()), self.assertRaisesRegex(ValueError, "differ"):
            usb.transfer(cable, SESSION, "roundtrip", source, self.folder)
        self.assertEqual(list(self.folder.iterdir()), [source.path])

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
        self.name = "lo"
        self.identity = ("test", 0)
        self.local = self.mac = "::1"
        self.max_wait = 4

    def wait_for_enter(self):
        pass

    def check(self):
        pass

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

    @contextmanager
    def mac(self, mode, session=SESSION, *, info=None, limit=usb.LIMIT, setup=""):
        if mode != "receive" and info is None:
            info = usb.prepare_source(self.file, limit)
        cmd = usb.mac_block(self.cable.mac, session, info, return_copy=mode == "roundtrip", limit=limit)
        # Use the real generated listener, scoped to the local loopback interface.
        stubs = r'''
ifconfig() {
    echo " inet6 ::10%bad prefixlen 128"
    echo " inet6 ::1%$LOOPBACK_INDEX prefixlen 128"
}
osascript() { printf '%s/\n' "$CHOSEN"; }
open() { [ "$1" = "-R" ] && test -f "$2"; }
'''
        env = dict(os.environ, HOME=str(self.folder), CHOSEN=str(self.file),
                   LOOPBACK_INDEX=str(socket.if_nametoindex("lo")))
        with subprocess.Popen([SHELL, "-c", stubs + setup + "\n" + cmd], cwd=self.folder, env=env,
                              stdout=subprocess.PIPE, stderr=subprocess.STDOUT,
                              text=True, start_new_session=True) as proc:
            try:
                yield proc
            finally:
                if proc.poll() is None:
                    os.killpg(proc.pid, signal.SIGTERM)
                    proc.wait(timeout=4)
        self.assertFalse((self.folder / "POISON").exists())
        self.assertEqual(list(self.downloads.rglob(".incoming-*")), [])
        self.assertEqual(list(self.folder.rglob(".usb-file-*.part")), [])

    def copy(self, mode, payload, *, expected_name=None, returned_name=None):
        self.file.write_bytes(payload)
        expected_name = expected_name or self.file.name
        destination = self.inbox if mode == "receive" else self.file.parent
        with self.mac(mode) as proc:
            with redirect_stdout(io.StringIO()):
                usb.transfer(self.cable, SESSION, mode,
                             None if mode == "receive" else usb.prepare_source(self.file),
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

    def test_receive_no_extension_preserves_trailing_bytes(self):
        self.file = self.folder / "LICENSE"
        self.copy("receive", b"\xff\xfeABC\0\0\x1a\r\n\n")

    def test_receive_newline_in_filename_reads_the_chosen_file(self):
        neighbor = self.folder / "selected"
        neighbor.write_bytes(b"wrong file")
        self.file = self.folder / "selected\n"
        self.copy("receive", b"correct\0", expected_name="selected_")
        self.assertEqual(neighbor.read_bytes(), b"wrong file")

    def test_receipt_for_executable_does_not_run_or_mark_it_executable(self):
        self.file = self.folder / "example.command"
        self.file.write_bytes(b"")
        self.file.chmod(0o700)
        self.copy("roundtrip", b"#!/bin/sh\ntouch POISON\n")
        self.assertEqual(self.file.stat().st_mode & 0o777, 0o700)

    def test_mac_chooser_rejects_directories_and_symlinks(self):
        link = self.folder / "shortcut"
        link.symlink_to(self.file)
        for selection in (link, self.downloads):
            self.file = selection
            with self.mac("receive") as proc:
                output, _ = proc.communicate(timeout=5)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn("regular file", output)

    def test_receive_above_old_limit(self):
        self.copy("receive", b"a" * (9 * usb.MIB + 9))

    def test_receipt_after_many_progress_reports(self):
        # More than 80 progress bytes must not crowd out the actual receipt.
        with patch.object(usb, "PROGRESS_INTERVAL", 0), patch.object(usb, "CHUNK", 1024):
            self.copy("receive", b"y" * (128 * 1024))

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

    def test_mac_requires_space_before_listening(self):
        with self.mac("send", setup='df() { echo "disk 500 499 1 99% /"; }') as proc:
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0)
            self.assertIn("Not enough free space", output)
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_mac_discard_of_oversized_or_corrupt_body(self):
        data = self.file.read_bytes()
        for bad in (data + b"x", b"!" * len(data)):
            with self.mac("send") as proc:
                with self.cable.connection(4) as (sock, stream):
                    usb.expect(stream, "READY", SESSION)
                    usb.request(sock, "FILE", SESSION)
                    sock.sendall(bad)
                    sock.shutdown(socket.SHUT_WR)
                output, _ = proc.communicate(timeout=5)
                self.assertNotEqual(proc.returncode, 0)
                self.assertNotIn("Verified on Mac", output)
            self.assertEqual(list(self.downloads.iterdir()), [])

    def test_roundtrip_above_old_limit(self):
        self.copy("roundtrip", b"F" * (10 * 1024 * 1024 - 1) + "☕".encode())

    @unittest.skipUnless(os.environ.get("USB_TEST_LARGE") == "1", "opt-in 4 GiB round trip")
    def test_four_gib_roundtrip(self):
        """Cross the unsigned 32-bit boundary without allocating file-sized buffers."""
        self.cable.max_wait = 180
        size = 4 * usb.GIB + 1
        usb.check_space(self.folder, 3 * size)
        self.file = self.folder / "large.bin"
        block = bytes(range(256)) * (usb.MIB // 256)
        with self.file.open("wb") as out:
            for _ in range(4096):
                out.write(block)
            out.write(b"!")
        source = usb.prepare_source(self.file)
        self.assertEqual(source.size, size)
        with self.mac("roundtrip", info=source) as proc:
            usb.transfer(self.cable, SESSION, "roundtrip", source, self.folder)
            output, _ = proc.communicate(timeout=10)
            self.assertEqual(proc.returncode, 0, output)
            self.assertIn("Ubuntu verified and saved", output)
        copies = list(self.downloads.glob("USB-*/*"))
        self.assertEqual(len(copies), 1)
        for path in (copies[0], self.folder / "large-returned.bin"):
            self.assertEqual(path.stat().st_size, size)
            with path.open("rb") as inp:
                digest = hashlib.sha256()
                while chunk := inp.read(usb.MIB):
                    digest.update(chunk)
            self.assertEqual(digest.hexdigest(), source.digest)

    def test_empty_roundtrip(self):
        self.copy("roundtrip", b"")

    def test_cut_connection_during_mac_write(self):
        self.file = self.folder / "camera.raw"
        block = bytes(range(256)) * (usb.MIB // 256)
        self.file.write_bytes(block * 10)
        with self.mac("send") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "FILE", SESSION)
                for _ in range(5):
                    sock.sendall(block)
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0, output)
            self.assertNotIn("Verified on Mac", output)
        self.assertEqual(list(self.downloads.iterdir()), [])

    def test_ctrl_c_during_mac_write_cleans_staging(self):
        original = self.file.read_bytes()
        with self.mac("send") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "FILE", SESSION)
                sock.sendall(original[:4])
                os.killpg(proc.pid, signal.SIGINT)
                output, _ = proc.communicate(timeout=5)
                self.assertNotIn("Verified on Mac", output)
                self.assertNotEqual(proc.returncode, 0, output)
        self.assertEqual(list(self.downloads.iterdir()), [])
        self.assertEqual(self.file.read_bytes(), original)

    def test_cut_during_return_preserves_published_mac_copy(self):
        payload = self.file.read_bytes()
        with self.mac("roundtrip") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                usb.request(sock, "FILE", SESSION)
                sock.sendall(payload)
                sock.shutdown(socket.SHUT_WR)
            with usb.followup(self.cable) as (_, stream):
                usb.expect(stream, "DATA", SESSION)
                # Drop the return stream without an Ubuntu receipt.
            output, _ = proc.communicate(timeout=5)
            self.assertIn("Verified on Mac", output)
            self.assertNotIn("Ubuntu verified and saved", output)
        copies = list(self.downloads.glob("USB-*/*"))
        self.assertEqual(len(copies), 1)
        self.assertEqual(copies[0].read_bytes(), payload)

    def test_existing_mac_file_is_never_overwritten(self):
        with self.mac("send") as proc:
            with self.cable.connection(4) as (sock, stream):
                usb.expect(stream, "READY", SESSION)
                existing = next(self.downloads.iterdir()) / self.file.name
                existing.write_bytes(b"keep")
                usb.request(sock, "FILE", SESSION)
                sock.sendall(self.file.read_bytes())
                sock.shutdown(socket.SHUT_WR)
            output, _ = proc.communicate(timeout=5)
            self.assertNotIn("Verified on Mac", output)
            self.assertNotEqual(proc.returncode, 0, output)
        self.assertEqual(existing.read_bytes(), b"keep")

    def test_stale_command_gets_no_file(self):
        with self.mac("send", "0" * 32) as proc:
            with self.assertRaises(ValueError):
                usb.transfer(self.cable, SESSION, "send", usb.prepare_source(self.file),
                             self.folder)
            output, _ = proc.communicate(timeout=5)
            self.assertNotEqual(proc.returncode, 0, output)
        self.assertEqual(list(self.downloads.iterdir()), [])


if __name__ == "__main__":
    unittest.main()
