"""Unix smoke tests. Run python3 tests/terminal.py target/release/nekogen."""

import errno
import fcntl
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
import time
import zipfile


def launch_engine(name, score):
    launcher = os.getpid()
    if not name.startswith("wrapped"):
        return mock_engine(name, score, launcher)
    child = os.fork()
    if child:
        if name not in ("wrapped-early", "wrapped-cooperative"):
            os.waitpid(child, 0)
        return

    # Unlike kill(pid, 0), this lock distinguishes a live grandchild from a
    # zombie awaiting reaping.
    with Path(f"{name}-engine").open("w") as engine:
        fcntl.flock(engine, fcntl.LOCK_EX)
        print(os.getpid(), file=engine, flush=True)
        mock_engine(name, score, launcher)


def mock_engine(name, score, launcher):
    """Finish a one-ply game, then wait for UCI stop during game two."""
    first = True
    for line in sys.stdin:
        cmd = line.strip()
        if cmd == "uci":
            if name == "startup":
                Path(f"{name}.{os.getpid()}").touch()
                time.sleep(20)  # No uciok. The first interrupt must still work.
            print("uciok", flush=True)
        elif cmd == "isready":
            print("readyok", flush=True)
        elif cmd.startswith("go "):
            if first:
                print(f"info depth 1 score cp {score}\nbestmove e2e4", flush=True)
                first = False
            else:
                Path(f"{name}.{launcher}").touch()
                if name in ("force", "wrapped", "wrapped-force"):
                    time.sleep(20)  # Ignores stop, quit and EOF.
        elif cmd == "stop":
            print("bestmove e2e4", flush=True)
        elif cmd == "quit":
            if name == "wrapped-early":
                time.sleep(20)  # Launcher already exited, but the engine ignored quit.
            if name == "manual":  # The engine still needs time to clean up after EOF.
                os.close(1)
                os.close(2)
            if name in ("manual", "wrapped-cooperative"):
                time.sleep(.05)
                Path(f"{name}-quit").touch()
            return


def check_wrapped_engine(marker):
    with marker.open("r+") as engine:
        # A group signal can reach the launcher before its engine.
        deadline = time.monotonic() + 1
        while True:
            try:
                fcntl.flock(engine, fcntl.LOCK_EX | fcntl.LOCK_NB)
                return
            except BlockingIOError:
                if time.monotonic() >= deadline:
                    pid = int(engine.read())
                    os.kill(pid, signal.SIGKILL)
                    raise AssertionError(f"Wrapped engine {pid} survived exit")
                time.sleep(.01)


def run(binary, root, name, score):
    wrapped = name.startswith("wrapped")
    force = name in ("force", "wrapped-force")
    workers = 2 if name == "force" else 1
    engine_args = [str(Path(__file__).resolve()), "--mock", name, str(score)]
    (root / "test.toml").write_text(f"""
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
        args = {json.dumps(engine_args)}
    """)
    args = ["run", "--config", "test.toml", "--threads", str(workers), "--run-name", name]
    if name == "bypass" or wrapped:
        args.append("--no-prompt")
    pid, fd = pty.fork()
    if pid == 0:
        os.chdir(root)
        os.execv(binary, [str(binary), *args])

    transcript = bytearray()
    deadline = time.monotonic() + 8

    def receive():
        if time.monotonic() >= deadline:
            raise AssertionError(transcript)
        if not select.select([fd], [], [], .02)[0]:
            return True
        try:
            data = os.read(fd, 8192)
        except OSError as exc:
            if exc.errno != errno.EIO:
                raise
            return False
        transcript.extend(data)
        return bool(data)

    def expect(text):
        while text not in transcript:
            if not receive():
                raise AssertionError(transcript)

    try:
        while len(list(root.glob(f"{name}.*"))) < workers:
            if not receive():
                raise AssertionError(transcript)
        if name == "startup":
            os.write(fd, b"\x03")
            expect(b"Ctrl+C received")
        elif name in ("rapid", "cancel", "force") or wrapped:
            os.write(fd, b"s\n")
            expect(f"pos={workers} ".encode())
            os.write(fd, b"\x03")
            expect(b"Ctrl+C received")
            if force:
                os.write(fd, b"\x03")
                expect(b"Force quit requested")
            elif name == "cancel":
                expect(b"Merge this run")
                os.write(fd, b"\x03")
                expect(b"Optional export cancelled")
            elif name == "rapid":
                # Both answers may arrive while the monitor is waiting for input.
                os.write(fd, b"n\n2\n")
                expect(b"Merge this run")
                expect(b"Compress now?")
                assert b"Merging " not in transcript, transcript
        else:
            os.write(fd, b"q\n")
            if name == "manual":
                expect(b"Compress now?")
                os.write(fd, b"n\n")
        while receive():
            pass
        status = os.waitpid(pid, 0)[1]
        pid = None
        assert os.waitstatus_to_exitcode(status) == (130 if force else 0), transcript
        for marker in root.glob(f"{name}.*"):
            try:
                os.kill(int(marker.suffix[1:]), 0)
            except ProcessLookupError:
                continue
            raise AssertionError(f"Engine {marker} survived exit")
    finally:
        os.close(fd)
        if pid is not None:
            try:
                os.kill(pid, signal.SIGKILL)
            except ProcessLookupError:
                pass
            os.waitpid(pid, 0)
        if wrapped and (root / f"{name}-engine").exists():
            check_wrapped_engine(root / f"{name}-engine")

    if wrapped:
        assert (root / f"{name}-engine").exists()
    if force:
        return
    if name in ("manual", "wrapped-cooperative"):
        assert (root / f"{name}-quit").exists(), "Interrupted graceful UCI quit"
    output = root / "output"
    (metadata,) = output.glob(f"{name}_*.meta.json")
    meta = json.loads(metadata.read_text())
    raw = (root / meta["data_file"]).read_bytes()
    interrupted = name in ("rapid", "cancel", "startup") or wrapped
    assert meta["stop_reason"] == ("ctrl_c" if interrupted else "user_command")
    assert meta["crashed_games"] == 0
    assert len(raw) == (0 if name == "startup" else 32)
    assert hashlib.sha256(raw).hexdigest() == meta["sha256"]
    if name == "rapid":
        (archive,) = (output / "exports").glob("*.zip")
        checksum = json.loads(archive.with_suffix(".zip.sha256.json").read_text())
        assert checksum["zip_sha256"] == hashlib.sha256(archive.read_bytes()).hexdigest()
        with zipfile.ZipFile(archive) as z:
            assert z.namelist() == [Path(meta["data_file"]).name]
            assert z.read(z.namelist()[0]) == raw
    if name == "bypass":
        assert b"[y/N]" not in transcript and b"Checking " not in transcript


def fifo_test(binary, root):
    source, dest = root / "rows.data", root / "out.fifo"
    os.mkfifo(dest)
    source.write_bytes(bytes(range(32)))
    with subprocess.Popen([binary, "merge", dest, source], stdout=subprocess.PIPE) as process:
        # Keep a reader open while waiting for the writer to connect.
        fd = os.open(dest, os.O_RDONLY | os.O_NONBLOCK)
        try:
            assert select.select([fd], [], [], 5)[0]
            assert os.read(fd, 32) == source.read_bytes()
            assert process.wait(timeout=5) == 0
        finally:
            os.close(fd)
            # Popen.__exit__ would otherwise wait forever for a blocked open.
            if process.poll() is None:
                process.kill()

    # Leave the reader connected but do not drain the full pipe.
    with source.open("wb") as file:
        file.truncate(8 * 1024 * 1024)
    fd = os.open(dest, os.O_RDONLY | os.O_NONBLOCK)
    with subprocess.Popen([binary, "merge", dest, source], stderr=subprocess.PIPE) as process:
        try:
            assert select.select([fd], [], [], 5)[0]
            assert len(os.read(fd, 32)) == 32
            process.send_signal(signal.SIGINT)
            assert process.wait(timeout=5) == 130
            assert b"Force quit" not in process.stderr.read()
        finally:
            os.close(fd)
            if process.poll() is None:
                process.kill()
    print("PASS fifo")


if __name__ == "__main__":
    if sys.argv[1:2] == ["--mock"]:
        launch_engine(*sys.argv[2:])
    else:
        binary = Path(sys.argv[1] if len(sys.argv) > 1 else "target/release/nekogen").resolve()
        with tempfile.TemporaryDirectory() as directory:
            fifo_test(binary, Path(directory))
            cases = ("manual", "rapid", "cancel", "bypass", "startup", "force",
                     "wrapped", "wrapped-force", "wrapped-early", "wrapped-cooperative")
            for i, case in enumerate(cases):
                run(binary, Path(directory), case, i)
                print(f"PASS {case}")
