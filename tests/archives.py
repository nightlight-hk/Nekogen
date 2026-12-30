"""Unix interactive tests. Run python3 tests/archives.py target/release/nekogen."""

from contextlib import contextmanager
import errno
import hashlib
import json
import os
from pathlib import Path
import pty
import select
import signal
import subprocess
import sys
import tempfile
import termios
import time
import unittest
import zipfile


CLEANUP = b"Select original datasets to delete"
MERGED_ONLY = b"Select files to delete"
DELETE = b"Delete original data and JSON pairs? [y/N]"
DELETE_FILES = b"Delete selected files? [y/N]"
UP, DOWN, ENTER, ESC = b"\x1b[A", b"\x1b[B", b"\r", b"\x1b"


class Archives(unittest.TestCase):
    def setUp(self):
        directory = tempfile.TemporaryDirectory()
        self.addCleanup(directory.cleanup)
        self.root = Path(directory.name)
        # Isolate the former receipt directory so we can check it stays unused.
        self.env = dict(os.environ, HOME=str(self.root), XDG_STATE_HOME=str(self.root / "state"))
        self.legacy_receipts = self.root / (
            "Library/Application Support/Nekogen/zip-checksums"
            if sys.platform == "darwin" else "state/nekogen/zip-checksums"
        )
        self.raw = self.root / "raw.data"
        self.raw.write_bytes(bytes(range(32)))

    def start(self, *args, pause_output=False, watch_tty=False):
        master, slave = pty.openpty()
        self.addCleanup(os.close, master)
        if watch_tty:
            # Keep a slave open to inspect its mode even after Nekogen exits.
            self.tty = os.dup(slave)
            self.addCleanup(os.close, self.tty)
            self.initial_mode = termios.tcgetattr(slave)
        if pause_output:
            self.slave = os.dup(slave)
            termios.tcflow(slave, termios.TCOOFF)
        try:
            self.proc = subprocess.Popen([binary, *args], cwd=self.root, env=self.env,
                                         stdin=slave, stdout=slave, stderr=slave)
        finally:
            os.close(slave)
        self.addCleanup(self.proc.wait, timeout=5)
        self.addCleanup(self.proc.kill)
        self.fd = master
        self.transcript = bytearray()

    def expect(self, text):
        deadline = time.monotonic() + 8
        while text not in self.transcript:
            if not select.select([self.fd], [], [], max(0, deadline - time.monotonic()))[0]:
                self.fail(f"Timed out waiting for {text!r}: {self.transcript!r}")
            try:
                block = os.read(self.fd, 8192)
            except OSError as exc:
                if exc.errno != errno.EIO:
                    raise
                block = b""
            if not block:
                self.fail(f"Exited before {text!r}: {self.transcript!r}")
            self.transcript.extend(block)

    def answer(self, text, reply):
        self.expect(text)
        os.write(self.fd, reply + b"\n")

    def press(self, prompt, keys):
        self.expect(prompt)
        os.write(self.fd, keys)

    def finish_menu(self):
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.assertEqual(termios.tcgetattr(self.tty), self.initial_mode)

    def run_args(self, name, score, contributor):
        mock = Path(__file__).resolve().with_name("terminal.py")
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
            args = {json.dumps([str(mock), "--mock", name, str(score)])}
        """)
        return ["run", "--config", "test.toml", "--threads", "1",
                "--run-name", name, "--contributor", contributor]

    def generate(self, name, score, contributor):
        args = self.run_args(name, score, contributor)
        subprocess.run([binary, *args, "--max-games", "1"], cwd=self.root, env=self.env,
                       stdin=subprocess.DEVNULL, capture_output=True, timeout=8, check=True)
        (data,) = (self.root / "output").glob(f"{name}_*.data")
        return data

    def check_archive(self, archive, *files):
        with zipfile.ZipFile(archive) as z:
            self.assertCountEqual(z.namelist(), [f.name for f in files])
            for f in files:
                self.assertEqual(z.read(f.name), f.read_bytes())

    def check_pair(self, data, exists):
        for path in [data, data.with_suffix(".meta.json")]:
            self.assertEqual(path.exists(), exists, path)

    def approve_cleanup(self):
        self.answer(b"Write merged JSON?", b"n")
        self.answer(b"Compress now? [y/N]", b"n")
        self.press(CLEANUP, b"A" + ENTER)
        self.answer(DELETE, b"yes")

    def check_metadata(self, data, sources, contributor):
        raw = data.read_bytes()
        self.assertEqual(raw, b"".join(f.read_bytes() for f in sources))
        meta = json.loads(data.with_suffix(".meta.json").read_text())
        self.assertEqual(meta["contributor"], contributor)
        self.assertEqual(meta["sha256"], hashlib.sha256(raw).hexdigest())
        self.assertEqual(meta["data_bytes"], len(raw))
        self.assertEqual(meta["total_positions"], len(raw) // 32)
        self.assertEqual(len(meta["sources"]), len(sources))
        runs = [json.loads(f.with_suffix(".meta.json").read_text()) for f in sources]
        for key in ("total_games", "white_wins", "draws", "black_wins"):
            self.assertEqual(meta[key], sum(run[key] for run in runs))

    def test_cli_merged_json_before_zip(self):
        files = [self.generate("z", 1, "  Zoe "), self.generate("a", 2, " Ari  "),
                 self.generate("b", 3, " Zoe")]
        out = self.root / "combined data.data"
        self.start("merge", out, *files)
        self.answer(b"Write merged JSON?", b"y")
        self.expect(b"Compress now?")
        self.check_metadata(out, files, "Zoe & Ari")
        os.write(self.fd, b"1\n")
        self.press(CLEANUP, b"A" + ENTER)
        self.expect(DELETE)
        self.check_archive(out.with_suffix(".zip"), out, out.with_suffix(".meta.json"))
        os.write(self.fd, b"\n")  # Deleting originals always requires explicit consent.
        self.assertEqual(self.proc.wait(timeout=5), 0)
        for source in files:
            self.check_pair(source, True)

    def test_shuffle_provenance_and_remerging_contributors(self):
        first = self.generate("first", 1, " Aria ")
        second = self.generate("second", 2, "Bo & Aria")
        source = first
        for budget in ("1", "16"):
            # The same inputs exercise both external and in-memory shuffle.
            with source.open("rb") as file:
                many = file.read() * 40000
            large = self.root / f"large{budget}.data"
            large.write_bytes(many)
            info = json.loads(source.with_suffix(".meta.json").read_text())
            info.update(data_file=large.name, run_id=large.stem, total_positions=len(many) // 32,
                        data_bytes=len(many), sha256=hashlib.sha256(many).hexdigest())
            large.with_suffix(".meta.json").write_text(json.dumps(info))
            out = self.root / f"mixed{budget}.data"
            self.start("merge", out, large, second, "--shuffle", "--seed", "9", "--mem-mb", budget)
            self.answer(b"Write merged JSON?", b"yes")
            self.answer(b"Compress now?", b"")
            self.press(CLEANUP, b"A" + ENTER)
            self.answer(DELETE, b"n")
            self.assertEqual(self.proc.wait(timeout=5), 0)
            meta = json.loads(out.with_suffix(".meta.json").read_text())
            self.assertEqual(meta["contributor"], "Aria & Bo")
            self.assertEqual(meta["sha256"], hashlib.sha256(out.read_bytes()).hexdigest())
            self.assertEqual([s["sha256"] for s in meta["sources"]],
                             [info["sha256"], hashlib.sha256(second.read_bytes()).hexdigest()])
            self.assertTrue(meta["shuffled"])
            self.assertEqual(meta["total_games"], 2)
        merged = self.root / "next.data"
        self.start("merge", merged, out, first)
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"n")
        self.press(CLEANUP, b"A" + ENTER)
        self.answer(DELETE, b"n")
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.check_metadata(merged, [out, first], "Aria & Bo")

    def test_delete_only_consumed_verified_pairs(self):
        source = self.generate("source", 1, "A")
        stale = self.generate("stale", 2, "B")
        stale.write_bytes(b"x" * 32)  # Correct length, wrong checksum.
        stale_meta = stale.with_suffix(".meta.json")
        untouched = {p: p.read_bytes() for p in (self.raw, stale, stale_meta)}
        out = self.root / "mixed.data"
        inputs = [source, self.raw, source, stale]
        expected = b"".join(p.read_bytes() for p in inputs)
        self.start("merge", out, *inputs)
        self.approve_cleanup()
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.check_pair(source, False)
        self.assertEqual(out.read_bytes(), expected)
        for path, original in untouched.items():
            self.assertEqual(path.read_bytes(), original)

    def test_noninteractive_and_interrupted_cleanup_keep_sources(self):
        source = self.generate("source", 1, "A")
        out = self.root / "out.data"
        # Piped answers cannot authorize removal, even for an eligible pair.
        cmd = [binary, "merge", out, source, self.raw]
        result = subprocess.run(cmd, input=b"n\nn\ny\n", capture_output=True,
                                timeout=5, check=True)
        self.assertNotIn(CLEANUP, result.stdout + result.stderr)
        self.assertNotIn(DELETE, result.stdout + result.stderr)
        self.check_pair(source, True)
        self.start(*cmd[1:], "--no-prompt")
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.check_pair(source, True)
        self.start(*cmd[1:])
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"1")
        self.press(CLEANUP, b"A" + ENTER)
        self.expect(DELETE)
        self.proc.send_signal(signal.SIGINT)
        self.assertIn(self.proc.wait(timeout=5), (0, 130))
        self.check_pair(source, True)
        self.check_archive(out.with_suffix(".zip"), out, out.with_suffix(".meta.json"))

    @contextmanager
    def paused_after_publication(self, out, *inputs):
        # Block the merge announcement before the optional export questions.
        self.start("merge", out, *inputs, pause_output=True)
        try:
            deadline = time.monotonic() + 5
            while not out.exists():
                self.assertTrue(self.proc.poll() is None and time.monotonic() < deadline)
                time.sleep(.01)
            yield
        finally:
            termios.tcflow(self.slave, termios.TCOON)
            os.close(self.slave)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Uses Linux PTY output flow control")
    def test_changed_output_before_json_prompt(self):
        out = self.root / "out.data"
        other = self.root / "other.data"
        other.write_bytes(b"z" * 32)
        with self.paused_after_publication(out, self.raw):
            subprocess.run([binary, "merge", out, other, "--no-prompt"], check=True,
                           capture_output=True, timeout=5)
        os.write(self.fd, b"y\nn\n")
        self.assertNotEqual(self.proc.wait(timeout=5), 0)
        self.assertEqual(out.read_bytes(), other.read_bytes())
        self.assertFalse(out.with_suffix(".meta.json").exists())
        self.assertFalse(list(self.root.glob(".tmp*")))

    @unittest.skipUnless(sys.platform.startswith("linux"), "Uses Linux PTY output flow control")
    def test_replaced_pair_before_json_prompt_is_excluded(self):
        first = self.generate("first", 1, "A")
        second = self.generate("second", 2, "B")
        original = first.read_bytes()
        expected = original + second.read_bytes()
        meta = first.with_suffix(".meta.json")
        updated = json.loads(meta.read_text())
        updated["contributor"] = "New contributor"
        out = self.root / "out.data"
        with self.paused_after_publication(out, first, second):
            # A different pair can have the same run ID and data checksum.
            peer = self.root / "replacement"
            peer.write_bytes(original)
            os.replace(peer, first)
            peer.write_text(json.dumps(updated))
            os.replace(peer, meta)
        self.approve_cleanup()
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.check_pair(first, True)
        self.assertEqual(first.read_bytes(), original)
        self.assertEqual(json.loads(meta.read_text()), updated)
        self.check_pair(second, False)
        self.assertEqual(out.read_bytes(), expected)

    def test_cleanup_of_two_hard_linked_inputs(self):
        first = self.generate("first", 1, "A")
        second = self.root / "second.data"
        os.link(first, second)
        info = json.loads(first.with_suffix(".meta.json").read_text())
        info.update(run_id=second.stem, data_file=second.name)
        second.with_suffix(".meta.json").write_text(json.dumps(info))
        expected = first.read_bytes() * 2
        out = self.root / "out.data"
        self.start("merge", out, first, second)
        self.approve_cleanup()
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.check_pair(first, False)
        self.check_pair(second, False)
        self.assertEqual(out.read_bytes(), expected)

    def many_pairs(self, folder):
        seed = self.generate("seed", 1, "A")
        info = json.loads(seed.with_suffix(".meta.json").read_text())
        paths = [folder / f"source{i}.data" for i in range(256)]
        for i, path in enumerate(paths):
            record = i.to_bytes(32, "little")
            path.write_bytes(record)
            info.update(run_id=path.stem, data_file=path.name,
                        sha256=hashlib.sha256(record).hexdigest())
            path.with_suffix(".meta.json").write_text(json.dumps(info))
        return paths

    def truncate_during_cleanup(self, current, out, interrupt=False):
        expected = out.read_bytes()
        with current.open("rb") as first:
            self.approve_cleanup()
            deadline = time.monotonic() + 8
            # A staging rename does not change the link count. Wait until
            # at least one source has actually been unlinked before truncating.
            while os.fstat(first.fileno()).st_nlink and self.proc.poll() is None:
                self.assertLess(time.monotonic(), deadline)
            self.assertEqual(os.fstat(first.fileno()).st_nlink, 0)
            if self.proc.poll() is None:
                out.write_bytes(b"new")
                if interrupt:
                    self.proc.send_signal(signal.SIGINT)
        status = self.proc.wait(timeout=8)
        backups = list(out.parent.glob(".nekogen-cleanup-*/merged.data"))
        if status == 0 and not backups:
            # Cleanup may have finished before the competing write landed.
            self.assertFalse(current.exists())
            return
        (backup,) = backups
        self.assertEqual(out.read_bytes(), b"new")
        self.assertEqual(backup.read_bytes(), expected)
        self.assertNotEqual(status, 0)
        self.expect(b"Recovery file retained")
        self.expect(os.fsencode(backup.parent.name + "/" + backup.name))

    @unittest.skipUnless(sys.platform.startswith("linux"), "Observe first unlink during cleanup")
    def test_cleanup_retains_recovery_copy_after_truncation(self):
        paths = self.many_pairs(self.root)
        out = self.root / "out.data"
        self.start("merge", out, *paths)
        self.expect(b"Write merged JSON?")
        self.truncate_during_cleanup(paths[0], out)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Observe first unlink during cleanup")
    def test_quit_interrupt_reports_recovery_file(self):
        folder = self.root / "output"
        self.many_pairs(folder)
        self.start(*self.run_args("current", 2, "B"))
        deadline = time.monotonic() + 8
        while not any(self.root.glob("current.*")):
            self.assertTrue(time.monotonic() < deadline and self.proc.poll() is None)
            time.sleep(.01)
        os.write(self.fd, b"q\n")
        self.answer(b"Merge this run", b"y")
        self.expect(b"Write merged JSON?")
        (current,) = folder.glob("current_*.data")
        (out,) = (folder / "exports").glob("*.data")
        self.truncate_during_cleanup(current, out, interrupt=True)

    def test_no_prompt_and_changed_result(self):
        out = self.root / "changed.data"
        self.start("merge", out, self.raw, "--no-prompt")
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.start("merge", out, self.raw)
        self.expect(b"Write merged JSON?")
        out.write_bytes(b"x" * 64)
        os.write(self.fd, b"y\n")
        self.assertNotEqual(self.proc.wait(timeout=5), 0)
        self.assertFalse(out.with_suffix(".meta.json").exists())
        self.assertFalse(out.with_suffix(".zip").exists())

    def test_changed_files_prevent_any_cleanup(self):
        first = self.generate("first", 1, "A")
        for case in ("data", "json", "result"):
            with self.subTest(case=case):
                last = self.generate("last" + case, 2, "B")
                out = self.root / f"{case}.data"
                self.start("merge", out, first, last)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now? [y/N]", b"n")
                self.press(CLEANUP, b"A" + ENTER)
                self.expect(DELETE)
                path = {"data": last, "json": last.with_suffix(".meta.json"), "result": out}[case]
                other = self.root / "external"
                replacement = b"x" * path.stat().st_size
                other.write_bytes(replacement)
                os.replace(other, path)
                os.write(self.fd, b"yes\n")
                self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(path.read_bytes(), replacement)
                self.check_pair(first, True)
                self.check_pair(last, True)
                self.assertFalse(list(self.root.rglob(".nekogen-cleanup-*")))

    def test_manual_quit(self):
        earlier = self.generate("first", 1, " Ari ")
        output = earlier.parent
        for merge in (False, True):
            name = "current" if merge else "alone"
            self.start(*self.run_args(name, 2, " Zoe "))
            deadline = time.monotonic() + 8
            while not any(self.root.glob(f"{name}.*")):
                self.assertTrue(time.monotonic() < deadline and self.proc.poll() is None)
                time.sleep(.01)
            os.write(self.fd, b"q\n")
            self.answer(b"Merge this run", b"y" if merge else b"n")
            (current,) = output.glob(f"{name}_*.data")
            if merge:
                self.answer(b"Write merged JSON?", b"y")
            self.answer(b"Compress now?", b"1")
            if merge:
                # "alone" has the same data as "current" and must be skipped.
                self.press(CLEANUP, b"A" + ENTER)
                self.expect(DELETE)
                data = output / "exports" / f"{current.stem}_merged.data"
                self.check_metadata(data, [current, earlier], "Zoe & Ari")
                os.write(self.fd, b"y\n")
            else:
                data = current
                self.assertNotIn(b"Write merged JSON?", self.transcript)
            self.assertEqual(self.proc.wait(timeout=5), 0)
            (skipped,) = output.glob("alone_*.data")
            self.check_pair(skipped, True)
            self.check_pair(earlier, not merge)
            self.check_pair(current, not merge)
            self.check_archive(output / "exports" / f"{data.stem}.zip",
                               data, data.with_suffix(".meta.json"))

    def quit_to_picker(self, name, interrupt=False, score=9):
        self.start(*self.run_args(name, score, "Zoe"), watch_tty=True)
        deadline = time.monotonic() + 8
        while not any(self.root.glob(f"{name}.*")):
            self.assertTrue(time.monotonic() < deadline and self.proc.poll() is None)
            time.sleep(.01)
        if interrupt:
            self.proc.send_signal(signal.SIGINT)
        else:
            os.write(self.fd, b"q\n")
        self.expect(b"Merge this run")
        (current,) = (self.root / "output").glob(f"{name}_*.data")
        return current

    def make_export(self, name, sources, *, shuffle=False, cleanup=False):
        dest = self.root / "output" / "exports" / f"{name}.data"
        flags = ["--shuffle", "--seed", "42"] if shuffle else []
        self.start("merge", dest, *sources, *flags, watch_tty=True)
        self.answer(b"Write merged JSON?", b"y")
        self.press(b"Compress now?", ENTER)
        if cleanup:
            self.press(CLEANUP, b"A" + ENTER)
            self.answer(DELETE, b"yes")
        else:
            self.press(CLEANUP, ENTER)
        self.finish_menu()
        self.check_pair(dest, True)
        return dest

    def check_quit_selection(self, current, keys, expected, contributor, *, cleanup=False):
        out = current.parent / "exports" / f"{current.stem}_merged.data"
        os.write(self.fd, keys + ENTER)
        self.answer(b"Write merged JSON?", b"y")
        self.expect(b"Compress now?")
        self.check_metadata(out, [current, *expected], contributor)
        info = json.loads(out.with_suffix(".meta.json").read_text())
        self.assertEqual([s["sha256"] for s in info["sources"]],
                         [hashlib.sha256(p.read_bytes()).hexdigest() for p in [current, *expected]])
        os.write(self.fd, ENTER)
        if cleanup:
            self.press(CLEANUP, b"A" + ENTER)
            self.answer(DELETE, b"yes")
        else:
            self.press(CLEANUP, ENTER)
        self.finish_menu()
        self.check_pair(out, True)
        for source in [current, *expected]:
            self.check_pair(source, not cleanup)

    def test_quit_retains_source_hashes_after_intermediate_cleanup(self):
        a = self.generate("a", 1, "A")
        b = self.generate("b", 2, "B")
        c = self.generate("c", 3, "C")
        ab = self.make_export("ab", [a, b], shuffle=True)
        abc = self.make_export("abc", [c, ab], cleanup=True)
        expected_hashes = {s["sha256"] for s in json.loads(
            abc.with_suffix(".meta.json").read_text())["sources"]}
        expected_hashes.update(hashlib.sha256(p.read_bytes()).hexdigest() for p in (a, b))
        self.check_pair(ab, False)
        # Both original runs are still on disk but the intermediate is gone.
        current = self.quit_to_picker("current")
        self.check_quit_selection(current, b"A", [abc], "Zoe & C & A & B")
        sidecar = abc.parent / f"{current.stem}_merged.meta.json"
        inherited = json.loads(sidecar.read_text())["sources"][1]
        (group,) = inherited["source_history"]
        self.assertIn(group["sha256"], inherited["source_hashes"])
        self.assertCountEqual(inherited["source_hashes"] + group["source_hashes"],
                              expected_hashes)

    def test_quit_resolves_legacy_nested_hashes_while_intermediate_exists(self):
        a = self.generate("a", 1, "A")
        b = self.generate("b", 2, "B")
        c = self.generate("c", 3, "C")
        ab = self.make_export("ab", [a, b])
        abc = self.make_export("abc", [ab, c])
        meta = abc.with_suffix(".meta.json")
        info = json.loads(meta.read_text())
        for source in info["sources"]:
            source.pop("source_hashes", None)
            source["sha256"] = source["sha256"].upper()
        meta.write_text(json.dumps(info))
        current = self.quit_to_picker("current")
        self.check_quit_selection(current, b"A", [abc], "Zoe & A & B & C")

    def test_quit_checks_independent_sources_after_legacy_merge_cleanup(self):
        a = self.generate("a", 1, "A")
        b = self.generate("b", 2, "B")
        c = self.generate("c", 3, "C")
        d = self.generate("d", 4, "D")
        ab = self.make_export("ab", [a, b])
        bc = self.make_export("bc", [b, c])
        # A legacy merge recorded only the two direct source hashes.
        x = self.make_export("x", [ab, bc], shuffle=True)
        meta = x.with_suffix(".meta.json")
        info = json.loads(meta.read_text())
        for source in info["sources"]:
            source.pop("source_hashes", None)
            source.pop("source_history", None)
        meta.write_text(json.dumps(info))
        final = self.make_export("final", [x, d], cleanup=True)
        self.check_pair(x, False)
        current = self.quit_to_picker("current")
        self.expect(b"Enter Continue")
        self.assertNotIn(b"exports/final", self.transcript.split(b"Merge this run")[-1])
        self.check_quit_selection(current, b"A", [c, ab], "Zoe & C & A & B")
        self.check_pair(final, True)

    def test_quit_follows_verified_copy_with_more_detailed_history(self):
        a = self.generate("a", 1, "A")
        b = self.generate("b", 2, "B")
        c = self.generate("c", 3, "C")
        d = self.generate("d", 4, "D")
        abc = self.make_export("abc", [a, b, c])
        raw = self.root / "raw-ab.data"
        raw.write_bytes(a.read_bytes() + b.read_bytes())
        other = self.make_export("other", [raw, c])
        self.assertEqual(abc.read_bytes(), other.read_bytes())
        # Both later exports use the less detailed copy. One repeats A.
        bad = self.make_export("bad", [other, a])
        good = self.make_export("good", [other, d], cleanup=True)
        self.check_pair(other, False)
        current = self.quit_to_picker("current")
        self.expect(b"Enter Continue")
        self.assertNotIn(b"exports/bad", self.transcript.split(b"Merge this run")[-1])
        self.press(b"Merge this run", b"A" + ENTER)
        self.answer(b"Write merged JSON?", b"y")
        self.press(b"Compress now?", ENTER)
        self.press(CLEANUP, ENTER)
        self.finish_menu()
        out = good.parent / f"{current.stem}_merged.data"
        self.assertEqual(out.read_bytes(), current.read_bytes() + good.read_bytes())
        self.check_pair(bad, True)

    def test_quit_reuses_shuffled_export_after_originals_removed(self):
        first = self.generate("a", 1, "A")
        second = self.generate("b", 2, "B")
        export = self.make_export("prior", [first, second], shuffle=True, cleanup=True)
        self.check_pair(first, False)
        self.check_pair(second, False)
        current = self.quit_to_picker("current", interrupt=True)
        self.expect(b"exports/prior.data")
        self.check_quit_selection(current, b" ", [export], "Zoe & A & B")

    def test_quit_all_prefers_export_and_cleanup_leaves_covered_runs(self):
        first = self.generate("a", 1, "A")
        second = self.generate("b", 2, "B")
        export = self.make_export("combined", [first, second])
        current = self.quit_to_picker("current")
        self.check_quit_selection(current, b"A", [export], "Zoe & A & B", cleanup=True)
        # Only the current run and export were direct inputs to this merge.
        self.check_pair(first, True)
        self.check_pair(second, True)

    def test_quit_manual_original_blocks_overlapping_export(self):
        first = self.generate("a", 1, "A")
        second = self.generate("b", 2, "B")
        export = self.make_export("combined", [first, second])
        current = self.quit_to_picker("current")
        self.expect(b"exports/combined.data")
        # Select A, wrap to the last row, and try to add A+B.
        self.check_quit_selection(current, b" " + UP + b" ", [first], "Zoe & A")
        self.check_pair(second, True)
        self.check_pair(export, True)

    def test_quit_overlapping_exports_and_yes_shortcut(self):
        first = self.generate("a", 1, "A")
        second = self.generate("b", 2, "B")
        third = self.generate("c", 3, "C")
        ab = self.make_export("ab", [first, second])
        bc = self.make_export("bc", [second, third])
        current = self.quit_to_picker("current")
        self.expect(b"exports/ab.data")
        self.expect(b"exports/bc.data")
        # The two exports share B. The tie goes to AB, leaving C available.
        self.check_quit_selection(current, b"yes", [third, ab], "Zoe & C & A & B")
        self.check_pair(bc, True)

    def test_quit_ignores_export_containing_current_and_bad_pairs(self):
        same = self.generate("same", 9, "Same")
        earlier = self.generate("earlier", 1, "A")
        self.make_export("overlap", [same, earlier])
        # No overlap with the current run, so these require independent
        # checks of the file bytes and source metadata.
        corrupt = self.make_export("corrupt", [earlier, self.raw])
        invalid = corrupt.parent / "invalid.data"
        invalid.write_bytes(corrupt.read_bytes())
        info = json.loads(corrupt.with_suffix(".meta.json").read_text())
        info.update(data_file=invalid.name, run_id=invalid.stem)
        info["sources"][0]["sha256"] = "bad"
        invalid.with_suffix(".meta.json").write_text(json.dumps(info))
        corrupt.write_bytes(b"x" * corrupt.stat().st_size)
        (corrupt.parent / "orphan.data").write_bytes(self.raw.read_bytes())
        current = self.quit_to_picker("current")
        self.assertEqual(same.read_bytes(), current.read_bytes())
        self.expect(b"Enter Continue")
        picker = self.transcript.split(b"Merge this run")[-1]
        self.assertNotIn(b"exports/", picker)
        self.check_quit_selection(current, b"A", [earlier], "Zoe & A")

    def test_quit_rejects_repeated_sources_and_incorrect_segment_hashes(self):
        a = self.generate("a", 1, "A")
        self.make_export("repeated", [a, a], shuffle=True)
        bad = self.make_export("bad", [a, self.raw])
        meta = bad.with_suffix(".meta.json")
        info = json.loads(meta.read_text())
        info["sources"][0]["sha256"] = "0" * 64
        meta.write_text(json.dumps(info))
        current = self.quit_to_picker("current")
        self.expect(b"Enter Continue")
        self.assertNotIn(b"exports/", self.transcript.split(b"Merge this run")[-1])
        self.check_quit_selection(current, b"A", [a], "Zoe & A")

    def test_cli_rejects_bad_history_before_it_can_reach_the_quit_picker(self):
        a = self.generate("a", 1, "A")
        b = self.generate("b", 2, "B")
        c = self.generate("c", 3, "C")
        ab = self.make_export("ab", [a, b])
        meta = ab.with_suffix(".meta.json")
        valid = meta.read_bytes()
        out = ab.parent / "abc.data"
        out.write_bytes(b"previous result")
        for bad_hash, flags in [("0" * 64, []), ("0" * 63, []),
                                ("0" * 64, ["--shuffle", "--seed", "42"])]:
            with self.subTest(length=len(bad_hash), flags=flags):
                info = json.loads(valid)
                info["sources"][0]["sha256"] = bad_hash
                meta.write_text(json.dumps(info))
                before = {p: p.read_bytes() for p in self.root.rglob("*.data")}
                before.update({p: p.read_bytes() for p in self.root.rglob("*.meta.json")})
                self.start("merge", out, ab, c, *flags)
                self.expect(b"Invalid merge history")
                self.assertEqual(self.proc.wait(timeout=5), 1)
                self.assertIn(b"ab.meta.json", self.transcript)
                self.assertNotIn(CLEANUP, self.transcript)
                self.assertFalse(out.with_suffix(".meta.json").exists())
                for path, content in before.items():
                    self.assertEqual(path.read_bytes(), content)

        # Repair only the sidecar, keep the same bytes, and clean the intermediate.
        meta.write_bytes(valid)
        abc = self.make_export("abc", [ab, c], cleanup=True)
        current = self.quit_to_picker("current")
        self.check_quit_selection(current, b"A", [abc], "Zoe & A & B & C")

    def test_cli_checks_segments_across_external_shuffle_buffers(self):
        first = self.generate("first", 1, "A")
        large = self.root / "large.data"
        large.write_bytes(self.raw.read_bytes() * 33000)
        plain = self.make_export("plain", [first, large, self.raw])
        meta = plain.with_suffix(".meta.json")
        info = json.loads(meta.read_text())
        info["sources"][1]["sha256"] = "0" * 64
        meta.write_text(json.dumps(info))
        out = self.root / "next.data"
        args = ("merge", out, plain, "--shuffle", "--mem-mb", "1", "--seed", "17")
        self.start(*args)
        self.expect(b"Invalid merge history")
        self.assertEqual(self.proc.wait(timeout=5), 1)
        self.assertFalse(out.exists())
        self.assertFalse(list(self.root.glob(".nekogen_merge_tmp_*")))
        self.check_pair(plain, True)
        info["sources"][1]["sha256"] = hashlib.sha256(large.read_bytes()).hexdigest()
        meta.write_text(json.dumps(info))
        self.start(*args, watch_tty=True)
        self.answer(b"Write merged JSON?", b"y")
        self.press(b"Compress now?", ENTER)
        self.press(CLEANUP, ENTER)
        self.finish_menu()
        merged = json.loads(out.with_suffix(".meta.json").read_text())
        self.assertEqual(merged["sources"][0]["source_hashes"],
                         [source["sha256"] for source in info["sources"]])

    def test_cli_checks_shuffled_digest_only_for_selected_export_inputs(self):
        a = self.generate("a", 1, "A")
        b = self.generate("b", 2, "B")
        ab = self.make_export("ab", [a, b], shuffle=True)
        meta = ab.with_suffix(".meta.json")
        info = json.loads(meta.read_bytes())
        info["sha256"] = "0" * 64
        meta.write_text(json.dumps(info))
        out = self.root / "selected.data"
        self.start("merge", out, ab)
        self.expect(b"Invalid merge history")
        self.assertEqual(self.proc.wait(timeout=5), 1)
        self.assertFalse(out.exists())

        self.start("merge", out, "--select", a, ab, watch_tty=True)
        self.press(b"Select datasets to merge", b" " + ENTER)
        self.answer(b"Write merged JSON?", b"y")
        self.press(b"Compress now?", ENTER)
        self.press(CLEANUP, ENTER)
        self.finish_menu()
        self.check_metadata(out, [a], "A")

        # Unattended merges take raw bytes and never inherit a sidecar.
        raw = self.root / "copy.data"
        self.start("merge", raw, ab, "--no-prompt")
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.assertEqual(raw.read_bytes(), ab.read_bytes())
        self.assertFalse(raw.with_suffix(".meta.json").exists())
        self.check_pair(ab, True)

    def test_cli_distinguishes_truncated_and_genuine_empty_merges(self):
        empty = self.root / "empty.data"
        empty.touch()
        out = self.root / "out.data"
        for original in (self.raw, empty):
            prior = self.root / f"prior-{original.name}"
            meta = prior.with_suffix(".meta.json")
            self.start("merge", prior, empty, original, watch_tty=True)
            self.answer(b"Write merged JSON?", b"y")
            self.press(b"Compress now?", ENTER)
            self.finish_menu()
            valid = meta.read_bytes()
            if original == empty:
                self.start("merge", out, prior, watch_tty=True)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now?", b"n")
                self.finish_menu()
                self.assertEqual(out.read_bytes(), b"")

            for case in ("empty segment", "empty file"):
                info = json.loads(valid)
                if case == "empty segment":
                    info["sources"][0]["sha256"] = "0" * 64
                elif original == empty:
                    info["sha256"] = "0" * 64
                else:
                    prior.write_bytes(b"")  # Intact JSON still declares one record.
                meta.write_text(json.dumps(info))
                for extra in ([], [self.raw, "--shuffle"]):
                    with self.subTest(original=original.name, case=case, extra=extra):
                        out.write_bytes(b"P" * 64)
                        self.start("merge", out, prior, *extra)
                        self.expect(b"Invalid merge history")
                        self.assertEqual(self.proc.wait(timeout=5), 1)
                        self.assertEqual(out.read_bytes(), b"P" * 64)
                        self.check_pair(prior, True)

    def test_keyboard_subset_merge_and_cleanup(self):
        untouched = self.generate("c", 3, "Cora")
        first = self.generate("a", 1, "Ari")
        second = self.generate("b", 2, "Bob")
        current = self.quit_to_picker("current")
        out = current.parent / "exports" / f"{current.stem}_merged.data"
        # Select B, then A. The merge still puts the current run first and
        # orders the selected files by name, independent of toggle order.
        os.write(self.fd, DOWN + b" " + UP + b" " + ENTER)
        self.press(b"Write merged JSON?", UP + ENTER)
        self.press(b"Compress now?", UP * 2 + ENTER)
        self.press(CLEANUP, b"A" + ENTER)
        self.expect(DELETE)
        self.check_metadata(out, [current, first, second], "Zoe & Ari & Bob")
        os.write(self.fd, UP + ENTER)
        self.finish_menu()
        self.check_archive(out.with_suffix(".zip"), out, out.with_suffix(".meta.json"))
        for source in (first, second, current):
            self.check_pair(source, False)
        self.check_pair(untouched, True)

    def test_interrupt_select_all_and_escape_cleanup(self):
        first = self.generate("a", 1, "Ari")
        second = self.generate("b", 2, "Bob")
        current = self.quit_to_picker("current", interrupt=True)
        out = current.parent / "exports" / f"{current.stem}_merged.data"
        os.write(self.fd, b"A" + ENTER)
        self.press(b"Write merged JSON?", UP + ENTER)
        self.press(b"Compress now?", UP + ENTER)
        self.press(CLEANUP, b"A" + ENTER)
        self.press(DELETE, UP + ESC)  # Highlighting Yes does not authorize deletion.
        self.finish_menu()
        for source in (first, second, current):
            self.check_pair(source, True)
        self.check_metadata(out, [current, first, second], "Zoe & Ari & Bob")
        self.check_archive(out.with_suffix(".zip"), out)

    def test_skip_picker_with_empty_selection_or_escape(self):
        earlier = self.generate("a", 1, "Ari")
        for name, keys in (("empty", ENTER), ("clear", b"AA" + ENTER), ("escape", b" " + ESC)):
            with self.subTest(name=name):
                current = self.quit_to_picker(name)
                os.write(self.fd, keys)
                self.press(b"Compress now?", ENTER)
                self.finish_menu()
                self.assertNotIn(b"Write merged JSON?", self.transcript)
                self.assertFalse((current.parent / "exports").exists())
                self.check_pair(current, True)
                self.check_pair(earlier, True)

    def test_keyboard_cli_skip_json_and_compress_data(self):
        source = self.generate("a", 1, "Ari")
        out = self.root / "merged.data"
        self.start("merge", out, source, watch_tty=True)
        self.press(b"Write merged JSON?", UP + ESC)
        self.press(b"Compress now? [y/N]", UP + ENTER)
        self.press(CLEANUP, b"A" + ENTER)
        self.press(DELETE, ENTER)
        self.finish_menu()
        self.check_pair(source, True)
        self.assertFalse(out.with_suffix(".meta.json").exists())
        self.check_archive(out.with_suffix(".zip"), out)

    def test_interrupt_picker_restores_terminal(self):
        earlier = self.generate("a", 1, "Ari")
        current = self.quit_to_picker("current")
        self.proc.send_signal(signal.SIGINT)  # No further input to unblock a reader.
        self.expect(b"Optional export cancelled")
        self.finish_menu()
        self.check_pair(current, True)
        self.check_pair(earlier, True)
        self.assertFalse((current.parent / "exports").exists())

    def test_select_cli_page_boundary_and_totals(self):
        files = [self.root / f"batch-{i:02}.data" for i in range(18)]
        for i, path in enumerate(files):
            path.write_bytes(bytes([i]) * (32 * (i + 1)))
        out = self.root / "mixed.data"
        self.start("merge", out, "--select", *files, watch_tty=True)
        self.expect(b"Select datasets to merge")
        os.write(self.fd, b" " + UP + b" ")
        self.expect(b"batch-17.data")
        self.expect(b"2 selected")
        self.expect(b"19 positions")
        self.expect(b"608 B")
        os.write(self.fd, ENTER)
        self.press(b"Write merged JSON?", ENTER)
        self.press(b"Compress now? [y/N]", ENTER)
        self.finish_menu()
        self.assertEqual(out.read_bytes(), files[0].read_bytes() + files[-1].read_bytes())

    def test_select_cli_never_merges_on_cancel_or_redirection(self):
        out = self.root / "existing.data"
        out.write_bytes(b"keep")
        args = ["merge", "--select", out, self.raw]
        for keys in (b" " + ESC, ENTER):
            self.start(*args, watch_tty=True)
            self.press(b"Select datasets to merge", keys)
            self.finish_menu()
            self.assertEqual(out.read_bytes(), b"keep")
        for extra in ([], ["--no-prompt"]):
            res = subprocess.run([binary, *args, *extra], input=b"A\n", capture_output=True, timeout=5)
            self.assertNotEqual(res.returncode, 0)
            self.assertEqual(out.read_bytes(), b"keep")

    def check_zip_receipt(self, archive, data, include_json=True):
        receipt = archive.with_suffix(".zip.sha256.json")
        self.assertTrue(receipt.is_file(), receipt)
        self.assertFalse(receipt.is_symlink())
        self.assertFalse(self.legacy_receipts.exists())
        record = json.loads(receipt.read_text())
        self.assertRegex(record["path_sha256"], r"^[0-9a-f]{64}$")
        self.assertEqual(record["zip_sha256"], hashlib.sha256(archive.read_bytes()).hexdigest())
        self.assertEqual(record["zip_bytes"], archive.stat().st_size)
        self.assertEqual(record["data_bytes"], data.stat().st_size)
        self.assertEqual(record["data_sha256"], hashlib.sha256(data.read_bytes()).hexdigest())
        meta = data.with_suffix(".meta.json")
        self.assertEqual(record["meta_sha256"],
                         hashlib.sha256(meta.read_bytes()).hexdigest() if include_json else None)
        return receipt

    def check_merged_confirmation(self, selected, kept):
        self.expect(DELETE_FILES)
        header = b"Only these files will be permanently deleted:"
        self.assertIn(header, self.transcript)
        listed = self.transcript.split(header)[-1]
        for path in selected:
            self.assertIn(b"MERGED JSON" if path.suffix == ".json" else b"MERGED DATA", listed)
            self.assertIn(os.fsencode(path.resolve()), listed)
        for path in kept:
            self.assertNotIn(os.fsencode(path.resolve()), listed)

    def test_merged_data_only_row_requires_space_and_fresh_consent(self):
        # Raw input has no metadata, so the merged file is the only choice.
        for i, (keys, reply) in enumerate(((ENTER, None), (b"A" + ENTER, None),
                                           (b" \ryes\r", ENTER), (b" " + ENTER, b"y\r"))):
            with self.subTest(keys=keys, reply=reply):
                out = self.root / f"merged{i}.data"
                self.start("merge", out.name, self.raw, watch_tty=True)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now?", b"y")
                self.expect(MERGED_ONLY)
                self.expect(b"0 selected")
                self.expect(b"MERGED DATA")
                self.assertNotIn(b"MERGED JSON", self.transcript)
                archive = out.with_suffix(".zip")
                receipt = self.check_zip_receipt(archive, out, include_json=False)
                kept = {p: p.read_bytes() for p in (archive, receipt, self.raw)}
                os.write(self.fd, keys)
                if reply is not None:
                    self.press(DELETE_FILES, reply)
                self.finish_menu()
                self.assertEqual(out.exists(), reply != b"y\r")
                self.assertFalse(out.with_suffix(".meta.json").exists())
                for path, expected in kept.items():
                    self.assertEqual(path.read_bytes(), expected)
                with zipfile.ZipFile(archive) as z:
                    self.assertEqual(z.read(out.name), self.raw.read_bytes())

    def test_merged_data_quit_keeps_json_and_unchecked_sources(self):
        earlier = self.generate("earlier", 1, "A")
        current = self.quit_to_picker("current", interrupt=True)
        out = current.parent / "exports" / f"{current.stem}_merged.data"
        os.write(self.fd, b"A" + ENTER)
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"2")
        self.expect(CLEANUP)
        self.press(b"MERGED DATA", UP + b" ")
        self.expect(f"1 selected · {out.stat().st_size} B to reclaim".encode())
        self.assertNotIn(b"MERGED JSON", self.transcript)
        self.check_metadata(out, [current, earlier], "Zoe & A")
        meta = out.with_suffix(".meta.json")
        archive = out.with_suffix(".zip")
        receipt = self.check_zip_receipt(archive, out, include_json=False)
        self.check_archive(archive, out)
        kept = {p: p.read_bytes() for p in (archive, receipt, meta)}
        os.write(self.fd, ENTER)
        self.check_merged_confirmation([out], kept)
        os.write(self.fd, b"y" + ENTER)
        self.finish_menu()
        self.assertFalse(out.exists())
        for path, expected in kept.items():
            self.assertEqual(path.read_bytes(), expected)
        for source in (current, earlier):
            self.check_pair(source, True)

    def test_merged_data_with_originals_keeps_bundled_files(self):
        source = self.generate("source", 1, "A")
        out = self.root / "merged.data"
        self.start("merge", out, source, self.raw, watch_tty=True)
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"1")
        self.expect(CLEANUP)
        # Explicitly select the last row, then add all originals.
        self.press(b"MERGED DATA", UP + b" A" + ENTER)
        self.expect(DELETE_FILES)
        meta = out.with_suffix(".meta.json")
        archive = out.with_suffix(".zip")
        receipt = self.check_zip_receipt(archive, out)
        self.check_archive(archive, out, meta)
        kept = {p: p.read_bytes() for p in (archive, receipt, meta, self.raw)}
        os.write(self.fd, b"yes" + ENTER)
        self.finish_menu()
        self.assertFalse(out.exists())
        self.check_pair(source, False)
        for path, expected in kept.items():
            self.assertEqual(path.read_bytes(), expected)

    def test_merged_data_skip_compression_ignores_existing_zip(self):
        # A new merge at the same path can reproduce the exact compressed data.
        # Only a ZIP written by this invocation can enable merged-data cleanup.
        out, archive, receipt = self.archived_source("previous")
        kept = {p: p.read_bytes() for p in (out, out.with_suffix(".meta.json"), archive, receipt)}
        self.start("merge", out, self.raw, watch_tty=True)
        self.answer(b"Write merged JSON?", b"n")
        self.answer(b"Compress now?", b"n")
        self.finish_menu()
        for path, expected in kept.items():
            self.assertEqual(path.read_bytes(), expected)

    def test_merged_data_changes_prevent_all_deletions(self):
        source = self.generate("source", 1, "A")
        for case in ("zip", "receipt", "merged", "replaced"):
            with self.subTest(case=case):
                out = self.root / f"{case}.data"
                self.start("merge", out, source, watch_tty=True)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now?", b"y")
                self.press(CLEANUP, b"A" + UP + b" " + ENTER)
                self.expect(DELETE_FILES)
                archive = out.with_suffix(".zip")
                receipt = self.check_zip_receipt(archive, out, include_json=False)
                if case == "replaced":
                    replacement = self.root / "replacement"
                    replacement.write_bytes(out.read_bytes())
                    os.replace(replacement, out)
                else:
                    path = {"zip": archive, "receipt": receipt, "merged": out}[case]
                    path.write_bytes(b"x" * path.stat().st_size)
                kept = {p: p.read_bytes() for p in
                        (out, archive, receipt, source, source.with_suffix(".meta.json"))}
                os.write(self.fd, b"y" + ENTER)
                self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(termios.tcgetattr(self.tty), self.initial_mode)
                for path, expected in kept.items():
                    self.assertEqual(path.read_bytes(), expected)
                self.assertFalse(list(self.root.rglob(".nekogen-cleanup-*")))

    def test_merged_json_cli_independent_choice(self):
        for consent in (False, True):
            with self.subTest(consent=consent):
                out = self.root / f"combined-{consent}.data"
                self.start("merge", out.name, self.raw, watch_tty=True)
                self.answer(b"Write merged JSON?", b"y")
                self.answer(b"Compress now?", b"1")
                self.expect(MERGED_ONLY)
                self.expect(b"MERGED DATA")
                self.assertIn(b"MERGED JSON", self.transcript)
                meta, archive = out.with_suffix(".meta.json"), out.with_suffix(".zip")
                receipt = self.check_zip_receipt(archive, out)
                self.check_archive(archive, out, meta)
                kept = {p: p.read_bytes() for p in (out, archive, receipt, self.raw)}
                # With no originals, Space on the first row selects JSON alone.
                os.write(self.fd, b" A")
                size = meta.stat().st_size
                total = f"{size} B" if size < 1024 else f"{size / 1024:.1f} KiB"
                self.expect(f"1 selected · {total} to reclaim".encode())
                os.write(self.fd, ENTER + (b"" if consent else b"yes\r"))
                self.check_merged_confirmation([meta], kept)
                os.write(self.fd, b"y\r" if consent else ENTER)
                self.finish_menu()
                self.assertEqual(meta.exists(), not consent)
                for path, expected in kept.items():
                    self.assertEqual(path.read_bytes(), expected)

    def test_merged_json_and_data_on_quit_preserve_both_archives(self):
        seed = self.generate("seed", 1, "A")
        previous = self.quit_to_picker("previous", score=2)
        os.write(self.fd, ENTER)
        self.answer(b"Compress now?", b"1")
        self.finish_menu()
        exports = previous.parent / "exports"
        old = exports / f"{previous.stem}.zip"
        old_record = self.check_zip_receipt(old, previous)
        current = self.quit_to_picker("current", interrupt=True)
        out = exports / f"{current.stem}_merged.data"
        os.write(self.fd, b"A" + ENTER)
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"1")
        self.expect(CLEANUP)
        # Last row is the merged data, the one above is its JSON.
        self.press(b"MERGED DATA", UP + b" " + UP + b" " + ENTER)
        meta, archive = out.with_suffix(".meta.json"), out.with_suffix(".zip")
        receipt = self.check_zip_receipt(archive, out)
        self.check_archive(archive, out, meta)
        sources = (seed, previous, current)
        originals = [p for f in sources for p in (f, f.with_suffix(".meta.json"))]
        kept = {p: p.read_bytes() for p in (archive, receipt, old, old_record, *originals)}
        self.check_merged_confirmation([out, meta], kept)
        os.write(self.fd, b"yes" + ENTER)
        self.finish_menu()
        self.check_pair(out, False)
        for path, expected in kept.items():
            self.assertEqual(path.read_bytes(), expected)

    def test_merged_json_changes_prevent_all_deletions(self):
        source = self.generate("source", 1, "A")
        for replace in (False, True):
            with self.subTest(replace=replace):
                out = self.root / f"merged-{replace}.data"
                self.start("merge", out, source, watch_tty=True)
                self.answer(b"Write merged JSON?", b"y")
                self.answer(b"Compress now?", b"1")
                self.press(CLEANUP, b"A" + UP * 2 + b" " + ENTER)
                self.expect(DELETE_FILES)
                meta, archive = out.with_suffix(".meta.json"), out.with_suffix(".zip")
                receipt = self.check_zip_receipt(archive, out)
                if replace:
                    peer = self.root / "identical"
                    peer.write_bytes(meta.read_bytes())
                    os.replace(peer, meta)
                else:
                    meta.write_bytes(b"x" * meta.stat().st_size)
                kept = {p: p.read_bytes() for p in
                        (out, meta, archive, receipt, source, source.with_suffix(".meta.json"))}
                os.write(self.fd, b"yes" + ENTER)
                self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(termios.tcgetattr(self.tty), self.initial_mode)
                for path, expected in kept.items():
                    self.assertEqual(path.read_bytes(), expected)
                self.assertFalse(list(self.root.rglob(".nekogen-cleanup-*")))

    def archived_source(self, name, include_json=True):
        data = self.root / name / f"{name}.data"
        archive = data.with_suffix(".zip")
        meta = data.with_suffix(".meta.json")
        self.start("merge", data, self.raw, watch_tty=True)
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"1" if include_json else b"2")
        self.press(MERGED_ONLY, ENTER)
        self.finish_menu()
        self.check_archive(archive, data, *([meta] if include_json else []))
        receipt = self.check_zip_receipt(archive, data, include_json)
        self.assertCountEqual(data.parent.iterdir(), [data, meta, archive, receipt])
        return data, archive, receipt

    def start_zip_cleanup(self, source):
        out = self.root / "next.data"
        self.start("merge", out, source, watch_tty=True)
        self.answer(b"Write merged JSON?", b"n")
        self.answer(b"Compress now?", b"n")
        self.expect(CLEANUP)
        return out

    def test_zip_only_requires_fresh_consent(self):
        source, archive, receipt = self.archived_source("data-only", include_json=False)
        for consent in (False, True):
            out = self.start_zip_cleanup(source)
            # Wrap to the last row. A pasted yes cannot confirm this selection.
            os.write(self.fd, UP + b" " + ENTER + (b"" if consent else b"yes\r"))
            self.press(DELETE_FILES, b"yes\r" if consent else ENTER)
            self.finish_menu()
            self.check_pair(source, True)
            self.assertEqual(out.read_bytes(), source.read_bytes())
            self.assertEqual(archive.exists(), not consent)
            self.assertEqual(receipt.exists(), not consent)

    def test_zip_unchecked_keeps_archive_and_receipt(self):
        source, archive, receipt = self.archived_source("keep")
        originals = {p: p.read_bytes() for p in (archive, receipt)}
        self.start_zip_cleanup(source)
        os.write(self.fd, b" " + ENTER)
        self.answer(DELETE, b"yes")
        self.finish_menu()
        self.check_pair(source, False)
        for path, expected in originals.items():
            self.assertEqual(path.read_bytes(), expected)

    def test_zip_checksum_collision_keeps_both_files(self):
        for symlink in (False, True):
            with self.subTest(symlink=symlink):
                data = self.root / ("link.data" if symlink else "existing.data")
                archive = data.with_suffix(".zip")
                receipt = archive.with_suffix(".zip.sha256.json")
                target = self.root / "unrelated.json" if symlink else receipt
                target.write_bytes(b"keep")
                if symlink:
                    receipt.symlink_to(target)
                self.start("merge", data, self.raw)
                self.answer(b"Write merged JSON?", b"y")
                self.answer(b"Compress now?", b"1")
                self.expect(b"Warning")
                self.assertEqual(self.proc.wait(timeout=5), 0)
                self.check_archive(archive, data, data.with_suffix(".meta.json"))
                self.assertFalse(self.legacy_receipts.exists())
                self.assertEqual(receipt.is_symlink(), symlink)
                self.assertEqual(receipt.read_bytes(), b"keep")
                original = archive.read_bytes()
                self.start_zip_cleanup(data)
                os.write(self.fd, b"A" + ENTER)
                self.answer(DELETE, b"yes")
                self.finish_menu()
                self.check_pair(data, False)
                self.assertEqual(archive.read_bytes(), original)
                self.assertEqual(receipt.is_symlink(), symlink)
                self.assertEqual(receipt.resolve(), target.resolve())
                self.assertEqual(target.read_bytes(), b"keep")

    def test_zip_moved_checksum_does_not_authorize_cleanup(self):
        data, archive, receipt = self.archived_source("moved")
        original = archive.read_bytes()
        checksum = receipt.read_bytes()
        key = json.loads(checksum)["path_sha256"]
        self.legacy_receipts.mkdir(parents=True, mode=0o700)
        legacy = receipt.rename(self.legacy_receipts / f"{key}.json")
        legacy.chmod(0o600)
        self.start_zip_cleanup(data)
        os.write(self.fd, b"A" + ENTER)
        self.answer(DELETE, b"yes")
        self.finish_menu()
        self.check_pair(data, False)
        self.assertEqual(archive.read_bytes(), original)
        self.assertEqual(legacy.read_bytes(), checksum)
        self.assertFalse(receipt.exists())

    def test_zip_without_source_json_can_be_removed_independently(self):
        for name in ("plain.data", "other.bin", "upper.DATA", "bare", "empty.data"):
            with self.subTest(name=name):
                data = self.root / name
                if name == "empty.data":
                    self.raw.write_bytes(b"")
                archive = (data.with_suffix(".zip") if data.suffix == ".data"
                           else data.with_name(data.name + ".zip"))
                self.start("merge", data, self.raw, watch_tty=True)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now?", b"y")
                self.press(MERGED_ONLY, ENTER)
                self.finish_menu()
                receipt = self.check_zip_receipt(archive, data, include_json=False)
                self.start_zip_cleanup(data)
                os.write(self.fd, b"A" + ENTER)
                self.answer(DELETE_FILES, b"y")
                self.finish_menu()
                self.assertFalse(archive.exists())
                self.assertFalse(receipt.exists())
                self.assertFalse(data.with_suffix(".meta.json").exists())
                self.assertEqual(data.read_bytes(), self.raw.read_bytes())

    def test_zip_shared_name_uses_matching_input_in_either_order(self):
        # Both "sample" and "sample.data" map to "sample.zip". Even identical
        # bytes must match the path recorded when the ZIP was created.
        for data_first in (False, True):
            with self.subTest(data_first=data_first):
                folder = self.root / str(data_first)
                data = folder / "sample.data"
                bare = folder / "sample"
                archive = folder / "sample.zip"
                self.start("merge", data, self.raw, watch_tty=True)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now?", b"y")
                self.press(MERGED_ONLY, ENTER)
                self.finish_menu()
                receipt = self.check_zip_receipt(archive, data, include_json=False)
                bare.write_bytes(data.read_bytes())
                sources = (data, bare) if data_first else (bare, data)
                out = folder / "next.data"
                self.start("merge", out, *sources)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now?", b"n")
                self.press(CLEANUP, b"A" + ENTER)
                self.answer(DELETE_FILES, b"y")
                self.assertEqual(self.proc.wait(timeout=5), 0)
                self.assertNotIn(b"Keeping unverified ZIP", self.transcript)
                self.assertFalse(archive.exists())
                self.assertFalse(receipt.exists())
                self.assertEqual(data.read_bytes(), self.raw.read_bytes())
                self.assertEqual(bare.read_bytes(), self.raw.read_bytes())
                self.assertEqual(out.read_bytes(), self.raw.read_bytes() * 2)

    def test_zip_cleanup_all_on_later_quit(self):
        seed = self.generate("seed", 1, "A")
        previous = self.quit_to_picker("previous", score=2)
        os.write(self.fd, ENTER)  # Skip merging on this run.
        self.answer(b"Compress now?", b"1")
        self.finish_menu()
        exports = previous.parent / "exports"
        archive = exports / f"{previous.stem}.zip"
        receipt = self.check_zip_receipt(archive, previous)
        self.assertCountEqual(exports.iterdir(), [archive, receipt])
        # A byte-identical copy at another path is unrelated to this merge.
        unrelated = exports / "unrelated.zip"
        original = archive.read_bytes()
        unrelated.write_bytes(original)
        current = self.quit_to_picker("current", score=3)
        merged = exports / f"{current.stem}_merged.data"
        expected = current.read_bytes() + previous.read_bytes() + seed.read_bytes()
        os.write(self.fd, b"A" + ENTER)
        self.answer(b"Write merged JSON?", b"y")
        self.answer(b"Compress now?", b"1")
        self.press(CLEANUP, b"A" + ENTER)
        self.answer(DELETE_FILES, b"yes")
        self.finish_menu()
        for path in (seed, previous, current):
            self.check_pair(path, False)
        self.assertFalse(archive.exists())
        self.assertFalse(receipt.exists())
        self.assertEqual(unrelated.read_bytes(), original)
        self.assertEqual(merged.read_bytes(), expected)
        self.check_archive(merged.with_suffix(".zip"), merged, merged.with_suffix(".meta.json"))
        self.check_zip_receipt(merged.with_suffix(".zip"), merged)

    def test_zip_unverified_archives_are_excluded(self):
        for case in ("missing_receipt", "bad_receipt", "archive", "data", "metadata"):
            with self.subTest(case=case):
                source, archive, receipt = self.archived_source(case, include_json=case != "data")
                if case == "missing_receipt":
                    receipt.unlink()
                elif case == "bad_receipt":
                    record = json.loads(receipt.read_text())
                    record["zip_sha256"] = "0" * 64
                    receipt.write_text(json.dumps(record))
                elif case == "archive":
                    stamp = archive.stat()
                    archive.write_bytes(b"x" * stamp.st_size)
                    os.utime(archive, ns=(stamp.st_atime_ns, stamp.st_mtime_ns))
                else:
                    # The pair is still valid for merging but the old ZIP no
                    # longer represents the source now at this path.
                    meta = source.with_suffix(".meta.json")
                    info = json.loads(meta.read_text())
                    if case == "data":
                        source.write_bytes(b"z" * source.stat().st_size)
                        info["sha256"] = hashlib.sha256(source.read_bytes()).hexdigest()
                        # This single-source merge still has valid history. Only the ZIP is stale.
                        info["sources"][0]["sha256"] = info["sha256"]
                    else:
                        info["contributor"] = "Changed contributor"
                    meta.write_text(json.dumps(info))
                original = archive.read_bytes()
                self.start_zip_cleanup(source)
                os.write(self.fd, b"A" + ENTER)
                self.answer(DELETE, b"yes")
                self.finish_menu()
                self.check_pair(source, False)
                self.assertEqual(archive.read_bytes(), original)

    def test_zip_changed_after_selection_blocks_cleanup(self):
        for case in ("archive", "receipt"):
            with self.subTest(case=case):
                source, archive, receipt = self.archived_source(case)
                out = self.start_zip_cleanup(source)
                os.write(self.fd, b"A" + ENTER)
                self.expect(DELETE_FILES)
                changed = archive if case == "archive" else receipt
                changed.write_bytes(b"x" * changed.stat().st_size)
                originals = {p: p.read_bytes() for p in (archive, receipt)}
                os.write(self.fd, b"yes\r")
                self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(termios.tcgetattr(self.tty), self.initial_mode)
                self.check_pair(source, True)
                self.assertEqual(out.read_bytes(), source.read_bytes())
                for path, expected in originals.items():
                    self.assertEqual(path.read_bytes(), expected)

    def test_cleanup_subset_and_pair_byte_total(self):
        first = self.generate("keep", 1, "A")
        other = self.root / "other"
        other.mkdir()
        second = other / "remove.data"
        second.write_bytes(b"b" * 32)
        sidecar = second.with_suffix(".meta.json")
        sidecar.write_text(json.dumps(dict(run_id=second.stem, data_file=second.name,
                                          data_bytes=32, record_bytes=32, total_positions=1,
                                          sha256=hashlib.sha256(second.read_bytes()).hexdigest(),
                                          contributor="B")))
        size = second.stat().st_size + sidecar.stat().st_size
        out = self.root / "out.data"
        # Selection indices refer to eligible, distinct pairs. The raw input
        # and the repeated path still contribute to the merged bytes.
        inputs = [self.raw, first, first, second]
        expected = b"".join(path.read_bytes() for path in inputs)
        self.start("merge", out, *inputs, watch_tty=True)
        self.answer(b"Write merged JSON?", b"n")
        self.answer(b"Compress now?", b"n")
        self.expect(CLEANUP)
        self.press(b"0 selected", DOWN + b" ")
        self.expect(f"1 selected · {size} B to reclaim".encode())
        os.write(self.fd, ENTER)
        self.expect(DELETE)
        self.assertIn(b"Only these original files", self.transcript)
        listed = self.transcript.split(b"Only these original files")[-1]
        self.assertIn(os.fsencode(second.name), listed)
        self.assertIn(os.fsencode(sidecar.name), listed)
        self.assertNotIn(os.fsencode(first.stem), listed)
        self.check_pair(second, True)
        os.write(self.fd, UP + ENTER)
        self.finish_menu()
        self.assertEqual(self.raw.read_bytes(), bytes(range(32)))
        self.check_pair(first, True)
        self.check_pair(second, False)
        self.assertEqual(out.read_bytes(), expected)

    def test_quit_cleanup_subset_can_keep_current_run(self):
        first = self.generate("a", 1, "A")
        second = self.generate("b", 2, "B")
        current = self.quit_to_picker("current")
        out = current.parent / "exports" / f"{current.stem}_merged.data"
        os.write(self.fd, b"A" + ENTER)
        self.press(b"Write merged JSON?", UP + ENTER)
        self.press(b"Compress now?", UP * 2 + ENTER)
        # Select all, then uncheck the current run at the top of the list.
        self.press(CLEANUP, b"A " + ENTER)
        self.expect(DELETE)
        self.check_metadata(out, [current, first, second], "Zoe & A & B")
        os.write(self.fd, b"yes" + ENTER)
        self.finish_menu()
        self.check_pair(current, True)
        for path in (first, second):
            self.check_pair(path, False)
        self.check_archive(out.with_suffix(".zip"), out, out.with_suffix(".meta.json"))

    def test_cleanup_picker_skip_and_interrupt(self):
        source = self.generate("keep", 1, "A")
        cases = (ENTER, b"AA" + ENTER, b" " + ESC, None)
        for i, keys in enumerate(cases):
            with self.subTest(keys=keys):
                out = self.root / f"out{i}.data"
                self.start("merge", out, source, watch_tty=True)
                # Type-ahead from earlier prompts must not select any files.
                self.press(b"Write merged JSON?", b"n\rn\rA")
                self.expect(CLEANUP)
                self.expect(b"0 selected")
                if keys is None:
                    self.proc.send_signal(signal.SIGINT)
                    self.assertEqual(self.proc.wait(timeout=5), 130)
                    self.assertEqual(termios.tcgetattr(self.tty), self.initial_mode)
                else:
                    os.write(self.fd, keys)
                    self.finish_menu()
                self.check_pair(source, True)
                self.assertEqual(out.read_bytes(), source.read_bytes())

    def test_cleanup_selection_requires_a_fresh_confirmation(self):
        source = self.generate("keep", 1, "A")
        self.start("merge", self.root / "out.data", source, watch_tty=True)
        self.press(b"Write merged JSON?", b"n\rn\r")
        self.press(CLEANUP, b" \ryes\r")
        self.press(DELETE, ENTER)  # A fresh Enter accepts the safe No default.
        self.finish_menu()
        self.check_pair(source, True)

    def test_cleanup_requires_explicit_yes(self):
        replies = (b"n ", b"no ", b"y\x7f", b" ", b"ay", b"n\t", b"y es",
                   b"y\x1b[3~", b"y\t", b"y\x1b[Z")
        for index, reply in enumerate(replies):
            with self.subTest(reply=reply):
                source = self.generate(f"keep{index}", 1, "A")
                out = self.root / "merged.data"
                self.start("merge", out, source)
                self.answer(b"Write merged JSON?", b"n")
                self.answer(b"Compress now? [y/N]", b"n")
                self.press(CLEANUP, b"A" + ENTER)
                self.answer(DELETE, reply)
                self.assertEqual(self.proc.wait(timeout=5), 0)
                self.check_pair(source, True)

    def test_select_protects_unselected_inputs(self):
        other = self.root / "other.data"
        other.write_bytes(b"z" * 32)
        alias = self.root / "alias.data"
        os.link(other, alias)
        for out in (other, alias, self.root / "missing" / ".." / other.name):
            with self.subTest(out=out):
                self.start("merge", out, "--select", self.raw, other)
                self.press(b"Select datasets to merge", b" \rn\r\r")
                self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(out.read_bytes(), b"z" * 32)

    def test_cleanup_requires_fresh_consent_after_paste(self):
        source = self.generate("keep", 1, "A")
        for i, paste in enumerate((b"n\r\ny\r\n", b"n\nn\ny\n")):
            with self.subTest(paste=paste):
                out = self.root / f"merged{i}.data"
                self.start("merge", out, source)
                self.press(b"Write merged JSON?", paste)
                # A queued affirmative answer must never confirm deletion.
                self.press(CLEANUP, b"A" + ENTER)
                self.answer(DELETE, b"n")
                self.assertEqual(self.proc.wait(timeout=5), 0)
                self.check_pair(source, True)

    @unittest.skipUnless(sys.platform.startswith("linux"), "Uses Linux PTY output flow control")
    def test_cleanup_ignores_answers_while_prompt_is_blocked(self):
        source = self.generate("keep", 1, "A")
        self.start("merge", self.root / "out.data", source, watch_tty=True)
        self.answer(b"Write merged JSON?", b"n")
        self.answer(b"Compress now?", b"n")
        self.press(CLEANUP, b"A" + ENTER)
        self.expect(b"Only these original files")
        termios.tcflow(self.tty, termios.TCOOFF)
        try:
            time.sleep(.1)
            while select.select([self.fd], [], [], 0)[0]:
                self.transcript.extend(os.read(self.fd, 8192))
            self.assertNotIn(DELETE, self.transcript)
            # Resume immediately. The reader may not have seen this yet.
            os.write(self.fd, b"y\r")
        finally:
            termios.tcflow(self.tty, termios.TCOON)
        self.answer(DELETE, b"n")
        self.finish_menu()
        self.check_pair(source, True)

    def test_invalid_reply_does_not_shift_following_answers(self):
        source = self.generate("keep", 1, "A")
        out = self.root / "out.data"
        self.start("merge", out, source)
        self.press(b"Write merged JSON?", b"x\rn\ry\rn\r")
        self.press(CLEANUP, b"A" + ENTER)
        self.answer(DELETE, b"n")
        self.assertEqual(self.proc.wait(timeout=5), 0)
        self.check_pair(source, True)
        self.check_archive(out.with_suffix(".zip"), out)

    def test_select_rejects_late_same_size_replacement(self):
        first = self.root / "first.data"
        with first.open("wb") as f:
            f.truncate(64 << 20)
        out = self.root / "out.data"
        out.write_bytes(b"keep")
        replacement = self.root / "new"
        replacement.write_bytes(b"z" * 32)
        self.start("merge", out, "--select", first, self.raw)
        self.press(b"Select datasets to merge", b"A\rn\rn\r")
        deadline = time.monotonic() + 5
        while not list(self.root.glob(".tmp*")):
            self.assertTrue(self.proc.poll() is None and time.monotonic() < deadline)
        os.replace(replacement, self.raw)
        self.assertNotEqual(self.proc.wait(timeout=6), 0)
        self.assertEqual(out.read_bytes(), b"keep")
        self.assertEqual(self.raw.read_bytes(), b"z" * 32)
        self.assertFalse(list(self.root.glob(".tmp*")))

    def test_select_rejects_pipe_substitution_without_waiting(self):
        out = self.root / "existing.data"
        out.write_bytes(b"keep")
        self.start("merge", out, "--select", self.raw, watch_tty=True)
        self.expect(b"Select datasets to merge")
        self.raw.unlink()
        os.mkfifo(self.raw)
        os.write(self.fd, b" \r")
        self.assertNotEqual(self.proc.wait(timeout=2), 0)
        self.assertEqual(out.read_bytes(), b"keep")
        self.assertEqual(termios.tcgetattr(self.tty), self.initial_mode)

    def test_select_rejects_replaced_input(self):
        out = self.root / "out.data"
        self.start("merge", out, "--select", self.raw)
        self.expect(b"Select datasets to merge")
        replacement = self.root / "replacement"
        replacement.write_bytes(b"b" * 64)
        os.replace(replacement, self.raw)
        os.write(self.fd, b" \rn\rn\r")
        self.assertNotEqual(self.proc.wait(timeout=5), 0)
        self.assertFalse(out.exists())
        self.assertEqual(self.raw.read_bytes(), b"b" * 64)

    def test_raw_inputs_and_choices(self):
        cases = [(b"n", b"y"), (b"y", b"2"), (b"n", b""), (b"y", b"y")]
        for i, (json_reply, choice) in enumerate(cases):
            with self.subTest(choice=choice):
                out = self.root / f"out{i}.data"
                self.start("merge", out, self.raw)
                self.answer(b"Write merged JSON?", json_reply)
                self.answer(b"Compress now? [y/N]" if json_reply == b"n" else b"Compress now?", choice)
                compressed = choice == b"2" or (json_reply == b"n" and choice == b"y")
                if compressed:
                    self.press(MERGED_ONLY, ENTER)
                self.assertEqual(self.proc.wait(timeout=5), 0)
                self.assertEqual(out.read_bytes(), self.raw.read_bytes())
                self.assertEqual(out.with_suffix(".meta.json").exists(), json_reply == b"y")
                if compressed:
                    self.check_archive(out.with_suffix(".zip"), out)
                else:
                    self.assertFalse(out.with_suffix(".zip").exists())

    def test_preserve_completed_files(self):
        for case in ("cancel", "existing", "changed"):
            with self.subTest(case=case):
                out = self.root / f"{case}.data"
                archive = out.with_suffix(".zip")
                self.start("merge", out, self.raw)
                self.answer(b"Write merged JSON?", b"y")
                self.expect(b"Compress now?")
                if case == "cancel":
                    self.proc.send_signal(signal.SIGINT)
                    self.assertIn(self.proc.wait(timeout=5), (0, 130))
                else:
                    if case == "existing":
                        archive.write_bytes(b"keep")
                    else:
                        out.write_bytes(b"x" * 32)
                    os.write(self.fd, b"1\n")
                    self.assertNotEqual(self.proc.wait(timeout=5), 0)
                self.assertTrue(out.with_suffix(".meta.json").is_file())
                expected = b"x" * 32 if case == "changed" else self.raw.read_bytes()
                self.assertEqual(out.read_bytes(), expected)
                if case == "existing":
                    self.assertEqual(archive.read_bytes(), b"keep")
                else:
                    self.assertFalse(archive.exists())
                self.assertFalse(list(self.root.glob(".tmp*")))


if __name__ == "__main__":
    binary = Path(sys.argv.pop(1)).resolve()
    unittest.main()
