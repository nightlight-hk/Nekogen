"""Unix file publication regressions. Run python3 tests/output.py target/release/nekogen."""

import json
import os
from pathlib import Path
import stat
import subprocess
import sys
import tempfile
import time
import unittest


def mode(path):
    return stat.S_IMODE(path.stat().st_mode)


class OutputTests(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.source = self.root / "input.data"
        self.dest = self.root / "out.data"
        self.source.write_bytes(b"a" * 32)
        self.cmd = [binary, "merge", self.dest, self.source]

    def test_read_only(self):
        self.dest.write_bytes(b"b" * 64)
        self.dest.chmod(0o444)
        result = subprocess.run(self.cmd, capture_output=True, timeout=5)
        self.assertEqual(self.dest.read_bytes(), b"b" * 64)
        self.assertNotEqual(result.returncode, 0)
        self.assertEqual(mode(self.dest), 0o444)

    def test_replace_modes(self):
        for original in (0o640, 0o660, 0o200, 0o600):
            with self.subTest(original=oct(original)):
                self.dest.touch()
                self.dest.chmod(original)
                result = subprocess.run(self.cmd, umask=0o077, capture_output=True, timeout=5)
                self.assertEqual(result.returncode, 0, result.stderr)
                self.assertEqual(mode(self.dest), original)
                self.dest.chmod(0o600)
                self.assertEqual(self.dest.read_bytes(), self.source.read_bytes())

    def test_new_merge_modes(self):
        for mask in (0o022, 0o027, 0o077):
            with self.subTest(mask=oct(mask)):
                self.dest.unlink(missing_ok=True)
                subprocess.run(self.cmd, umask=mask, capture_output=True, timeout=5, check=True)
                self.assertEqual(mode(self.dest), 0o666 & ~mask)

    def test_metadata_matches_raw_data(self):
        mock = Path(__file__).resolve().with_name("game_limits.py")
        (self.root / "test.toml").write_text(f"""
            [game]
            variant = "standard"
            random_plies = 0
            [filter]
            min_ply = 0
            [adjudication]
            max_plies = 1
            [[engines]]
            name = "Mock"
            path = {json.dumps(sys.executable)}
            args = {json.dumps([str(mock), "--mock", "play"])}
        """)
        for mask in (0o022, 0o027, 0o077):
            with self.subTest(mask=oct(mask)):
                name = f"mask{mask}"
                cmd = [binary, "run", "--config", "test.toml", "--run-name", name,
                       "--threads", "1", "--max-games", "1"]
                subprocess.run(cmd, cwd=self.root, stdin=subprocess.DEVNULL, umask=mask,
                               capture_output=True, timeout=10, check=True)
                (meta,) = (self.root / "output").glob(f"{name}_*.meta.json")
                data = self.root / json.loads(meta.read_text())["data_file"]
                self.assertEqual(mode(data), 0o666 & ~mask)
                self.assertEqual(mode(meta), mode(data))

    def test_path_needs_a_file_name(self):
        for suffix in ("/", "/.", "/./"):
            for exists in (False, True):
                with self.subTest(suffix=suffix, exists=exists):
                    self.dest.unlink(missing_ok=True)
                    if exists:
                        self.dest.write_bytes(b"b" * 64)
                    arg = str(self.dest) + suffix  # pathlib normalizes the suffix away
                    result = subprocess.run([binary, "merge", arg, self.source],
                                            capture_output=True, timeout=5)
                    self.assertNotEqual(result.returncode, 0)
                    if exists:
                        self.assertEqual(self.dest.read_bytes(), b"b" * 64)
                    else:
                        self.assertFalse(self.dest.exists())
        nested = self.root / "nested" / "out.data"
        subprocess.run([binary, "merge", nested, self.source], check=True,
                       capture_output=True, timeout=5)
        self.dest.unlink()
        self.dest.symlink_to(nested)
        self.source.write_bytes(b"c" * 32)
        subprocess.run(self.cmd, check=True, capture_output=True, timeout=5)
        self.assertTrue(self.dest.is_symlink())
        self.assertEqual(nested.read_bytes(), self.source.read_bytes())

    def test_pipe_recreated_before_reader_connects(self):
        os.mkfifo(self.dest)
        with subprocess.Popen(self.cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                time.sleep(.25)
                self.assertIsNone(proc.poll())
                self.dest.unlink()
                os.mkfifo(self.dest)  # The filesystem can reuse the original inode number.
                fd = os.open(self.dest, os.O_RDONLY | os.O_NONBLOCK)
                self.addCleanup(os.close, fd)
                _, error = proc.communicate(timeout=5)
            finally:
                if proc.poll() is None:
                    proc.kill()
        self.assertEqual(os.read(fd, 32), b"")
        self.assertNotEqual(proc.returncode, 0, error)

    def test_output_changed_while_waiting_for_pipe_reader(self):
        for alias in (False, True):
            with self.subTest(alias=alias):
                other = self.root / "other.data"
                other.write_bytes(b"b" * 32)
                peer = self.root / "peer.data"
                self.dest.unlink(missing_ok=True)
                os.mkfifo(self.dest)
                if alias:
                    os.link(other, peer)
                else:
                    peer.write_bytes(b"c" * 96)
                with subprocess.Popen([*self.cmd, other], stdout=subprocess.PIPE,
                                      stderr=subprocess.PIPE) as proc:
                    try:
                        # Let the writer wait for a reader, then substitute the peer.
                        time.sleep(.25)
                        self.assertIsNone(proc.poll())
                        os.replace(peer, self.dest)
                        _, error = proc.communicate(timeout=5)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                self.assertEqual(self.source.read_bytes(), b"a" * 32)
                self.assertEqual(other.read_bytes(), b"b" * 32)
                self.assertEqual(self.dest.read_bytes(), b"b" * 32 if alias else b"c" * 96)
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn(b"changed", error)

    def test_late_input_becomes_a_pipe(self):
        with self.source.open("wb") as src:
            src.truncate(32 * 1024 * 1024)
        for options in ([], ["--shuffle", "--mem-mb", "1"], ["--shuffle", "--mem-mb", "64"]):
            with self.subTest(options=options), tempfile.TemporaryDirectory() as folder:
                root = Path(folder)
                dest, later, pipe = root / "out", root / "later", root / "pipe"
                dest.write_bytes(b"original")
                later.write_bytes(b"d" * 32)
                os.mkfifo(pipe)
                cmd = [binary, "merge", dest, self.source, later, *options]
                with subprocess.Popen(cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
                    try:
                        deadline = time.monotonic() + 5
                        while not any(root.glob(".tmp*")):
                            self.assertTrue(proc.poll() is None and time.monotonic() < deadline)
                        os.replace(pipe, later)  # There will never be a writer.
                        _, error = proc.communicate(timeout=8)
                    finally:
                        if proc.poll() is None:
                            proc.kill()
                self.assertNotEqual(proc.returncode, 0)
                self.assertIn(b"regular file", error)
                self.assertEqual(dest.read_bytes(), b"original")
                self.assertCountEqual(root.iterdir(), [dest, later])

    def test_replacement_during_merge(self):
        # Wait until the merge has staged its output, then replace the destination
        # with a different inode of the same size and modification time.
        self.dest.write_bytes(b"b" * 96)
        peer = self.root / "peer.data"
        peer.write_bytes(b"c" * 96)
        stamp = self.dest.stat().st_mtime_ns
        os.utime(peer, ns=(stamp, stamp))
        with self.source.open("wb") as src:
            src.truncate(64 * 1024 * 1024)
        with subprocess.Popen(self.cmd, stdout=subprocess.PIPE, stderr=subprocess.PIPE) as proc:
            try:
                deadline = time.monotonic() + 5
                while not any(self.root.glob(".tmp*")):
                    self.assertTrue(proc.poll() is None and time.monotonic() < deadline)
                os.replace(peer, self.dest)
                _, error = proc.communicate(timeout=15)
            finally:
                if proc.poll() is None:
                    proc.kill()
        self.assertEqual(self.dest.stat().st_size, 96)
        self.assertEqual(self.dest.read_bytes(), b"c" * 96)
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn(b"changed", error)
        self.assertCountEqual(self.root.iterdir(), [self.source, self.dest])


if __name__ == "__main__":
    binary = Path(sys.argv.pop(1)).resolve()
    unittest.main()
