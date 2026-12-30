"""Unix storage tests. Run python3 tests/space.py target/release/nekogen."""

from pathlib import Path
import resource
import shutil
import subprocess
import sys
import tempfile
import unittest


def limit_writes():
    # Bound each output and bucket even if preflight regresses.
    resource.setrlimit(resource.RLIMIT_FSIZE, (1024, 1024))


class MergeSpace(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        self.output = self.root / "out.data"
        self.output.write_bytes(b"keep")
        # Repeat a modest sparse fixture instead of creating a giant file.
        self.size = 256 * 1024 * 1024
        self.source = self.root / "src.data"
        with self.source.open("wb") as f:
            f.truncate(self.size)
        self.free = shutil.disk_usage(self.root).free
        if not 2 * self.size < self.free < 4000 * self.size:
            self.skipTest("Temporary volume outside bounded fixture range")

    def fails_before_writing(self, count, copies, *options):
        proc = subprocess.run(
            [binary, "merge", *options, self.output.name, *([self.source.name] * count)],
            cwd=self.root, stdin=subprocess.DEVNULL, capture_output=True, text=True,
            timeout=8, preexec_fn=limit_writes,
        )
        self.assertNotEqual(proc.returncode, 0)
        self.assertIn("Insufficient disk space", proc.stderr)
        self.assertIn(f"{self.size * count * copies} bytes required", proc.stderr)
        self.assertIn("bytes available", proc.stderr)
        self.assertIn(str(self.root.resolve()), proc.stderr)
        self.assertEqual(self.output.read_bytes(), b"keep")
        self.assertEqual(self.source.stat().st_size, self.size)
        self.assertCountEqual(self.root.iterdir(), [self.source, self.output])

    def test_plain_merge(self):
        self.fails_before_writing(self.free // self.size + 2, 1)

    def test_external_shuffle_needs_room_for_buckets_on_same_volume(self):
        self.fails_before_writing(self.free // (2 * self.size) + 1, 2,
                                  "--shuffle", "--mem-mb", "1", "--temp-dir", "new/tmp")


if __name__ == "__main__":
    binary = Path(sys.argv.pop(1)).resolve()
    unittest.main()
