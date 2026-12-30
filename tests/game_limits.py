"""Run python3 tests/game_limits.py target/release/nekogen."""

import hashlib
import json
from pathlib import Path
import subprocess
import sys
import tempfile
import unittest


def mock_engine(mode):
    for line in sys.stdin:
        cmd = line.strip()
        if cmd == "uci":
            print("uciok", flush=True)
        elif cmd == "isready":
            print("readyok", flush=True)
        elif cmd.startswith("position "):
            move = "e7e5" if cmd.endswith(" e2e4") else "e2e4"
        elif cmd.startswith("go "):
            if mode == "crash":
                return
            if mode == "stop":
                # Keep the last reserved game in progress until the monitor stops it.
                Path("STOP").touch()
                continue
            score = 700 if mode == "discard" else 0
            print(f"info depth 1 score cp {score}\nbestmove {move}", flush=True)
        elif cmd == "stop":
            print("bestmove e2e4", flush=True)
        elif cmd == "quit":
            return


class GameLimits(unittest.TestCase):
    def check_run(self, threads, limit, mode="play", reason="max_games", positions=None,
                  plies=1, from_toml=False):
        with tempfile.TemporaryDirectory() as directory:
            root = Path(directory)
            engine_args = [str(Path(__file__).resolve()), "--mock", mode]
            (root / "test.toml").write_text(f"""
                [general]
                {f"max_positions = {positions}" if from_toml else ""}
                [output]
                write_pgn = true
                [game]
                variant = "standard"
                random_plies = 0
                random_balance_max_cp = 600
                [filter]
                min_ply = 0
                [adjudication]
                max_plies = {plies}
                [[engines]]
                name = "Mock"
                path = {json.dumps(sys.executable)}
                args = {json.dumps(engine_args)}
            """)
            args = [binary, "run", "--config", "test.toml", "--threads", str(threads),
                    "--max-games", str(limit), "--stop-file", "STOP"]
            if positions is not None and not from_toml:
                args.extend(["--max-positions", str(positions)])
            process = subprocess.run(args, cwd=root, stdin=subprocess.DEVNULL,
                                     capture_output=True, timeout=10)
            self.assertEqual(process.returncode, 0, process.stderr)
            (metadata,) = (root / "output").glob("*.meta.json")
            meta = json.loads(metadata.read_text())
            self.assertEqual(meta["stop_reason"], reason)
            count = limit * plies if mode == "play" else 0
            if reason == "max_positions":
                count = positions
            games = (count + plies - 1) // plies
            self.assertEqual(meta["total_positions"], count)
            self.assertEqual(meta["total_games"], games)
            data = (root / meta["data_file"]).read_bytes()
            self.assertEqual(len(data), 32 * count)
            self.assertEqual(meta["data_bytes"], len(data))
            self.assertEqual(meta["sha256"], hashlib.sha256(data).hexdigest())
            self.assertEqual((meta["white_wins"], meta["draws"], meta["black_wins"]),
                             (0, games, 0))
            stats = dict(games=games, positions=count, white_wins=0, draws=games, black_wins=0)
            self.assertEqual(meta["matchups"], {"Mock": stats} if games else {})
            pgn = (root / meta["pgn_file"]).read_text()
            moves = "1. e2e4 e7e5" if plies == 2 else "1. e2e4"
            self.assertEqual(pgn.count('[Event "Nekogen"]'), games)
            self.assertEqual(pgn.count(f"{moves} 1/2-1/2"), games)
            self.assertEqual(meta["crashed_games"], limit if mode == "crash" else 0)
            self.assertEqual(meta["discarded_unbalanced"], limit if mode == "discard" else 0)
            return data

    def test_position_limits(self):
        full_game = self.check_run(1, 1, plies=2)
        for threads in (1, 4):
            for cap in (1, 2, 3):
                with self.subTest(threads=threads, cap=cap):
                    data = self.check_run(threads, 0, reason="max_positions",
                                          positions=cap, plies=2)
                    self.assertEqual(data, (full_game * 2)[:32 * cap])

    def test_position_and_game_limits(self):
        self.check_run(4, 2, positions=5, plies=2)
        self.check_run(4, 2, positions=3, plies=2, from_toml=True, reason="max_positions")
        self.check_run(4, 2, positions=4, plies=2, reason="max_positions")

    def test_game_limits(self):
        for threads, limit in [(1, 1), (2, 1), (2, 2), (2, 5)]:
            with self.subTest(threads=threads, limit=limit):
                self.check_run(threads, limit)

    def test_failed_attempts_consume_slots(self):
        for mode in ["discard", "crash"]:
            with self.subTest(mode=mode):
                self.check_run(2, 3, mode)

    def test_stop_file_during_last_game(self):
        self.check_run(2, 1, mode="stop", reason="stop_file")

    def test_zero_means_unlimited(self):
        self.check_run(1, 0, reason="max_positions", positions=3)
        self.check_run(2, 2, positions=0, plies=2)
        self.check_run(2, 2, positions=0, plies=2, from_toml=True)


if __name__ == "__main__":
    if sys.argv[1:2] == ["--mock"]:
        mock_engine(sys.argv[2])
    else:
        binary = Path(sys.argv.pop(1) if len(sys.argv) > 1 else "target/release/nekogen").resolve()
        unittest.main()
