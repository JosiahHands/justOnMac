"""Tests for the tools that measure load times and frame rates. They never use
the real Steam or game, and don't open anything."""

import importlib.util
import json
import os
import sys
import tempfile
import unittest
from contextlib import redirect_stdout
from datetime import datetime
from io import StringIO
from pathlib import Path
from unittest import mock

sys.dont_write_bytecode = True
TOOLS = Path(__file__).resolve().parent.parent / "tools"
sys.path.insert(0, str(TOOLS))

import game  # noqa: E402


def load(name):
    # Python can't import names with dashes the usual way.
    spec = importlib.util.spec_from_file_location(name.replace("-", "_"), TOOLS / f"{name}.py")
    module = importlib.util.module_from_spec(spec)
    spec.loader.exec_module(module)
    return module


load_times = load("load-times")
fps = load("fps")

RUN_LOG = """=== bridgeplay run Mon Nov 30 20:58:52 CST 2026 ===
verb=run
time: prefix seed at 0.350s
=== bridgeplay run Mon Nov 30 20:58:56 CST 2026 ===
time: steps are seconds since this run started (clock: date-ns)
verb=waitforexitandrun
time: game start at 5.499s
time: game exited at 53.378s
time: first window 3.629s after the game started
time: first frame 5.681s after the game started
=== bridgeplay run Mon Nov 30 21:28:37 CST 2026 ===
verb=waitforexitandrun
time: game start at 5.000s
"""
# The first launch was cancelled, so it must not be used.
COMPAT_LOG = """[2026-11-30 20:58:26] StartSession: appID 225540 session 1
[2026-11-30 20:58:52] StartSession: appID 225540 session 2
[2026-11-30 20:58:52] StartSession: appID 225540 added secondary session 3 to session 2
[2026-11-30 20:58:54] StartSession: appID 999 session 4
"""
CONTENT_LOG = """[2026-11-30 20:58:24] AppID 225540 state changed : Fully Installed,
[2026-11-30 20:58:56] AppID 225540 state changed : Fully Installed,App Running,
[2026-11-30 20:59:00] AppID 999 state changed : Fully Installed,App Running,Terminating,
[2026-11-30 20:59:48] AppID 225540 state changed : Fully Installed,App Running,Terminating,
[2026-11-30 20:59:51] AppID 225540 state changed : Fully Installed,
"""


class LoadTimes(unittest.TestCase):
    def test_reads_only_finished_launches(self):
        launches = load_times.past_launches(RUN_LOG, COMPAT_LOG, CONTENT_LOG)
        self.assertEqual(len(launches), 1)
        launch = launches[0]
        self.assertAlmostEqual(launch["steam"], 4)
        self.assertAlmostEqual(launch["bridgeplay"], 5.499)
        self.assertAlmostEqual(launch["window"], 3.629)
        self.assertAlmostEqual(launch["frame"], 5.681 - 3.629)
        self.assertAlmostEqual(launch["start"], 4 + 5.499 + 5.681)
        self.assertEqual(launch["close"], 3)

    def test_only_measures_closing_when_steam_stopped_the_game(self):
        quit_in_game = CONTENT_LOG.replace(",Terminating", "")
        launch = load_times.past_launches(RUN_LOG, COMPAT_LOG, quit_in_game)[0]
        self.assertIsNone(launch["close"])

    def test_never_borrows_times_from_other_launches(self):
        block = RUN_LOG[RUN_LOG.index("=== bridgeplay run Mon Nov 30 20:58:56"):]
        block = block[: block.index("=== bridgeplay run Mon Nov 30 21:28:37")]
        first = block.replace("20:58:56", "19:00:00")
        # The first launch has no request or close. The second has both.
        launches = load_times.past_launches(first + block, COMPAT_LOG, CONTENT_LOG)
        self.assertNotIn("start", launches[0])
        self.assertIsNone(launches[0]["close"])
        self.assertEqual((launches[1]["steam"], launches[1]["close"]), (4, 3))

        # A request from the day before is too old.
        old = COMPAT_LOG.replace("11-30", "11-29")
        self.assertNotIn("start", load_times.past_launches(block, old, CONTENT_LOG)[0])

    def test_reads_numeric_time_zones_and_missing_windows(self):
        log = RUN_LOG.replace("CST", "-03").replace("time: first window", "no window")
        launch = load_times.past_launches(log, COMPAT_LOG, CONTENT_LOG)[0]
        self.assertAlmostEqual(launch["start"], 4 + 5.499 + 5.681)
        self.assertNotIn("window", launch)

    def test_tail_returns_each_complete_new_line_once(self):
        with tempfile.TemporaryDirectory() as folder:
            path = Path(folder) / "log"
            path.write_text("old\n")
            tail = load_times.Tail(path)
            self.assertEqual(tail.new_lines(), [])
            with open(path, "a") as log:
                log.write("one\ntw")
            self.assertEqual(tail.new_lines(), ["one"])
            with open(path, "a") as log:
                log.write("o\n")
            self.assertEqual(tail.new_lines(), ["two"])
            # The log was replaced by a shorter one.
            path.write_text("new\n")
            self.assertEqual(tail.new_lines(), ["new"])
            # A different file took its place, and it's longer.
            other = Path(folder) / "other"
            other.write_text("first line of a longer file\nsecond\n")
            other.replace(path)
            self.assertEqual(tail.new_lines(), ["first line of a longer file", "second"])
            path.unlink()
            self.assertEqual(tail.new_lines(), [])

    def test_compares_with_half_of_the_baseline(self):
        before = {"median": {"start": 16.0, "close": 3.0}, "fair": True}
        output = StringIO()
        with redirect_stdout(output):
            middle = load_times.show(
                [{"start": 7.0}, {"start": 8.0, "close": 2.0}, {"start": 30.0}], before
            )
        self.assertEqual(middle, {"start": 8.0, "close": 2.0})
        self.assertIn("start: -50% compared with the baseline, goal met", output.getvalue())
        self.assertIn("close: -33% compared with the baseline, goal not met", output.getvalue())

        # It can't say the goal was met if the comparison isn't fair, or if
        # there's nothing to compare.
        for before in (
            {"median": {"start": 16.0, "close": 0}, "fair": True},
            {"median": {"start": 16.0}, "fair": False},
        ):
            output = StringIO()
            with redirect_stdout(output):
                load_times.show([{"start": 1.0, "close": 1.0}], before)
            self.assertIn("close: not measured in both results", output.getvalue())
        self.assertNotIn("goal met", output.getvalue())

    def follow(self, *lines):
        """Follows a launch that Steam was asked to start at 100 seconds."""
        launch = load_times.Launch(100.0)
        with redirect_stdout(StringIO()):
            for when, log, line in lines:
                if log == "process":
                    launch.read_process(line)
                else:
                    getattr(launch, f"read_{log}")(line, when)
        return launch

    def test_follows_a_launch_without_bridgeplays_steps(self):
        launch = load_times.Launch(100.0)
        with redirect_stdout(StringIO()):
            # These are from the last launch, or aren't steps.
            launch.read_launcher("99000 start")
            launch.read_launcher("100500 ended")
            launch.read_launcher("101000 skipped install check")
            self.assertEqual(launch.times, {"play": 100.0})
            launch.read_launcher("101200 start")
            launch.read_files("", "hook_next_drawable: layer=L drawable=yes t=104200")
            launch.read_launcher("120000 stopping")
            launch.read_launcher("120100 ended")
        steps = launch.steps()
        self.assertAlmostEqual(steps["steam"], 1.2)
        self.assertEqual(steps["bridgeplay"], 0)
        self.assertAlmostEqual(steps["start"], 4.2)
        self.assertEqual(launch.times["exited"], 120.1)
        self.assertNotIn("stop", launch.times)

    def test_accepts_a_launcher_start_seen_with_play(self):
        launch = load_times.Launch(100.0)
        with redirect_stdout(StringIO()):
            launch.read_launcher("99980 start")
            launch.read_files("", "hook_next_drawable: layer=L drawable=yes t=103000")
        self.assertEqual(launch.times["play"], 99.98)
        self.assertAlmostEqual(launch.steps()["start"], 3.02)

    def test_never_reports_a_negative_step(self):
        launch = load_times.Launch(100.0)
        launch.times.update({"game": 103.0, "window": 102.95, "frame": 104.0})
        self.assertEqual(launch.steps()["window"], 0.0)

    def test_ignores_a_frame_from_before_the_game_started(self):
        launch = load_times.Launch(100.0)
        with redirect_stdout(StringIO()):
            launch.read_launcher("101200 start")
            launch.read_files("", "hook_next_drawable: layer=L drawable=yes t=100500")
            self.assertNotIn("frame", launch.times)
            launch.read_files("", "hook_next_drawable: layer=L drawable=yes t=101150\n"
                              "hook_next_drawable: layer=L drawable=yes t=104200")
        self.assertEqual(launch.times["frame"], 104.2)

    def test_follows_a_whole_launch(self):
        launch = self.follow(
            # Steam's check runs first, and its steps don't count.
            (100.1, "run", "verb=run"),
            (101.0, "run", "time: game start at 1s"),
            # Steam can say the game isn't running before it starts.
            (101.5, "state", "AppID 225540 state changed : Fully Installed,"),
            (103.0, "run", "=== bridgeplay run Mon Nov 30 20:58:56 CST 2026 ==="),
            (103.0, "run", "verb=waitforexitandrun"),
            (103.1, "state", "AppID 225540 state changed : Fully Installed,App Running,"),
            (103.2, "process", "AppID 225540 adding PID 42 as a tracked process "
                               "\"'/tool'/run waitforexitandrun  '/JustCause3.exe'\""),
            (103.3, "process", "AppID 225540 adding PID 43 as a tracked process"),
            (107.0, "run", "time: game start at 4s"),
        )
        self.assertEqual(launch.launcher, 42)
        drawn = "overlay_shim hook_next_drawable: x drawable=yes t="
        with redirect_stdout(StringIO()):
            # Ignore a window and frame left by an earlier launch.
            launch.read_files("99000\n", f"{drawn}99000\n")
            self.assertNotIn("frame", launch.times)
            launch.read_files("109000\n", f"{drawn}99000\n{drawn}110000\n{drawn}111000\n")
            self.assertFalse(launch.should_stop(129.9, 20))
            self.assertTrue(launch.should_stop(130.0, 20))
            self.assertFalse(launch.should_stop(130.0, None))
            launch.read_state(
                "AppID 225540 state changed : Fully Installed,App Running,Terminating,", 130)
            launch.read_state("AppID 225540 state changed : Fully Installed,", 132.5)
        self.assertEqual(launch.steps(), {
            "steam": 3, "bridgeplay": 4, "window": 2, "frame": 1, "start": 10, "close": 2.5,
        })

    def test_never_stops_a_game_that_is_closing_or_has_closed(self):
        for ended in ("stop", "exited", "closed"):
            launch = load_times.Launch(100.0)
            launch.times.update({"frame": 110.0, ended: 111.0})
            self.assertFalse(launch.should_stop(200.0, 20))

    def test_only_signals_the_launcher_it_followed(self):
        launcher = "/bin/sh /Steam/compatibilitytools.d/tool/./run waitforexitandrun "
        for pid, command, safe in (
            (42, f"{launcher} /Just Cause 3/JustCause3.exe", True),
            (42, f"{launcher} /Other/Other.exe", False),
            (42, "/usr/bin/vim JustCause3.exe", False),
            (42, "", False),
            (None, "", False),
        ):
            launch = load_times.Launch(100.0)
            launch.launcher = pid
            with mock.patch.object(game, "run", return_value=command), \
                    mock.patch.object(load_times.os, "kill") as kill, \
                    redirect_stdout(StringIO()):
                if safe:
                    load_times.stop_game(launch)
                    kill.assert_called_once_with(42, load_times.signal.SIGTERM)
                else:
                    with self.assertRaises(SystemExit):
                        load_times.stop_game(launch)
                    kill.assert_not_called()

    def test_a_cancelled_launch_starts_again(self):
        launch = self.follow((103.0, "run", "verb=waitforexitandrun"))
        with redirect_stdout(StringIO()):
            launch.played(200.0)
            self.assertEqual(launch.times, {"play": 200.0})
            # Once the game has started, another request doesn't count.
            launch.times["game"] = 205.0
            launch.played(300.0)
        self.assertEqual(launch.times["play"], 200.0)

    def test_never_closes_a_game_it_did_not_start(self):
        for arguments in (
            ["measure", "--stop-after", "5"],
            ["measure", "--start", "--runs", "2"],
            ["measure", "--start", "--stop-after", "-1"],
            ["measure", "--start", "--stop-after", "nan"],
            ["measure", "--start", "--stop-after", "inf"],
            ["past", "--start"],
        ):
            with mock.patch.object(sys, "argv", ["load-times.py", *arguments]), \
                    mock.patch("sys.stderr", StringIO()), \
                    mock.patch.object(load_times, "measure") as measure:
                with self.assertRaises(SystemExit):
                    load_times.main()
                measure.assert_not_called()


class Fps(unittest.TestCase):
    def test_one_percent_low_is_the_average_of_the_slowest_frames(self):
        # The slowest 1% of 1000 frames is 10 frames: 5 at 50 ms and 5 at 30 ms.
        result = fps.summarise([10.0] * 990 + [50.0] * 5 + [30.0] * 5)
        self.assertAlmostEqual(result["low_1_percent_fps"], 1000 / 40)
        self.assertAlmostEqual(result["low_0_1_percent_fps"], 1000 / 50)
        self.assertAlmostEqual(result["average_fps"], 1000 * 1000 / 10300)
        # Exactly 990 of the 1000 frames took 10 ms.
        self.assertEqual(result["frame_time_99_percent_ms"], 10)
        self.assertEqual(result["slowest_frame_ms"], 50)
        # With one more slow frame, 99% of them aren't that quick any more.
        result = fps.summarise([10.0] * 989 + [50.0] * 5 + [30.0] * 6)
        self.assertEqual(result["frame_time_99_percent_ms"], 30)

    def test_rounds_the_slowest_frames_up(self):
        for count, slowest in ((1, 1), (100, 1), (101, 2), (200, 2)):
            frames = [10.0] * (count - slowest) + [50.0] * slowest
            self.assertAlmostEqual(fps.summarise(frames)["low_1_percent_fps"], 20)

    def test_a_good_average_cannot_hide_stutter(self):
        result = fps.summarise([8.0] * 980 + [100.0] * 20)
        self.assertGreater(result["average_fps"], 90)
        self.assertEqual(result["low_1_percent_fps"], 10)
        self.assertEqual(result["stutters_over_50_ms"], 20)

    def test_reports_gaps_without_counting_them(self):
        result = fps.summarise([20.0] * 100 + [999.0, 1000.0, 5000.0], lost=7)
        self.assertEqual(result["frames"], 101)
        self.assertEqual(result["slowest_frame_ms"], 999)
        self.assertEqual(result["gaps_not_counted"], 2)
        self.assertEqual(result["longest_gap_seconds"], 5)
        self.assertEqual(result["frames_lost_by_recorder"], 7)
        with self.assertRaises(SystemExit):
            fps.summarise([2000.0])

    def test_reads_recordings(self):
        frames, lost, header = fps.read_frames(
            "# bridgeplay-bench 1\n# fps_limit=none\n# frame_ms\n16.5\n"
            "# layer\n# lost=2\nbad\nnan\n-1\n0\n20.0\n# lost=3\n# lost=\n30"
        )
        # The last line isn't finished, so it doesn't count.
        self.assertEqual(frames, [16.5, 20.0])
        self.assertEqual(lost, 5)
        self.assertEqual(header["fps_limit"], "none")

    def test_measures_only_new_complete_frames(self):
        before = b"# fps_limit=60\n100.0\n"
        for start, data, expected in (
            (len(before), before + b"10.0\n20.0\n30", [10.0, 20.0]),
            # It started partway through a line, so that line doesn't count.
            (len(before) + 2, before + b"99.0\n10.0\n20.0\n", [10.0, 20.0]),
            (0, b"10.0\n20.0\n", [10.0, 20.0]),
        ):
            self.assertEqual(fps.new_frames(data, start)[0], expected)

    def test_never_measures_old_frames_or_an_ended_recording(self):
        before = b"# fps_limit=60\n100.0\n"
        for start, data in (
            (len(before), before),
            (len(before), before + b"10"),
            (len(before) + 1, before + b"10"),
            (len(before), before + b"10.0\n# end\n"),
            (len(before), before + b"10.0\n# end"),
            (len(before), before + b"10.0\n# stopped=size limit\n"),
            (len(before), before + b"10.0\n# layer\n20.0\n"),
        ):
            with self.assertRaises(SystemExit, msg=data):
                fps.new_frames(data, start)

    def test_only_measures_one_live_recording(self):
        with tempfile.TemporaryDirectory() as folder, \
                mock.patch.object(fps, "RECORDINGS", Path(folder)), \
                mock.patch.object(fps, "is_on", return_value=True), \
                redirect_stdout(StringIO()):
            self.assertIsNone(fps.newest_recording())
            first, second = Path(folder) / "1-9.csv", Path(folder) / "1-10.csv"
            first.write_text("# fps_limit=60\n100.0\n")

            def play(_):
                with open(first, "a") as recording:
                    recording.write("10.0\n")

            with mock.patch.object(fps.time, "sleep", play):
                frames, _, header = fps.measure(1)
            self.assertEqual((frames, header["fps_limit"]), ([10.0], "60"))

            second.write_text("")
            self.assertIsNone(fps.live_recording())
            # An old recording isn't live, whatever its name.
            os.utime(first, (1, 1))
            self.assertEqual(fps.live_recording(), second)
            self.assertEqual(fps.newest_recording(), second)
            second.unlink()
            first.write_text("100.0\n# end\n")
            with self.assertRaisesRegex(SystemExit, "has ended"):
                fps.measure(1)

    def test_knows_whether_steam_is_recording(self):
        for details, expected in (
            ("steam HOME=/me BRIDGEPLAY_BENCH=1", True),
            ("steam HOME=/me NOTPROTON_BENCH=yes", True),
            ("steam HOME=/me BRIDGEPLAY_BENCH=0", False),
            ("steam HOME=/me BRIDGEPLAY_BENCH=OFF", False),
            ("steam HOME=/me OTHER=BRIDGEPLAY_BENCH=1", False),
            ("steam HOME=/me", False),
        ):
            with mock.patch.object(game, "steam_pid", return_value="1"), \
                    mock.patch.object(game, "run", return_value=details):
                self.assertEqual(fps.is_on(), expected, details)
        # If it can't read the details, it doesn't guess.
        for details in ("", "steam"):
            with mock.patch.object(game, "steam_pid", return_value="1"), \
                    mock.patch.object(game, "run", return_value=details), \
                    self.assertRaises(SystemExit):
                fps.is_on()

    def test_does_not_claim_the_goal_is_met_with_poor_data(self):
        for frames, lost, expected in (
            ([10.0] * 6000, 0, "45 FPS, met."),
            ([10.0] * 6000, 1, "might be met"),
            ([10.0] * 6000 + [1500.0], 0, "might be met"),
            ([10.0] * 100, 0, "might be met"),
            ([30.0] * 6000, 0, "not met"),
        ):
            output = StringIO()
            with redirect_stdout(output):
                fps.show(fps.summarise(frames, lost), None)
            self.assertIn(expected, output.getvalue())


class Game(unittest.TestCase):
    def test_finds_running_games_from_their_latest_state(self):
        log = (
            "AppID 1 state changed : Fully Installed,App Running,\n"
            "AppID 2 state changed : Fully Installed,App Running,\n"
            "AppID 1 state changed : Fully Installed,\n"
            "AppID 2 state changed : Fully Installed,App Running,Terminating,\n"
        )
        self.assertEqual(game.running_games(log), ["2"])

    def test_lists_conditions_that_do_not_match(self):
        before = {"power": "battery", "mac": "M5", "game_settings": {"AA": 4, "GI": 1}}
        now = {"power": "charger", "mac": "M5", "game_settings": {"AA": 4, "GI": 0}}
        self.assertEqual(
            game.differences(before, now),
            {"game setting GI": "1 -> 0", "power": "battery -> charger"},
        )
        self.assertEqual(game.differences(now, now), {})

    def test_comparisons_are_fair_only_on_the_same_mac(self):
        before = {"power": "charger", "bridgeplay_settings": {"NVAPI": "1"}}
        for now, fair in (
            (before, True),
            # This is what's being tested.
            ({**before, "bridgeplay_settings": {"NVAPI": "0"}}, True),
            ({**before, "power": "battery"}, False),
            ({**before, "method": "different"}, False),
        ):
            with mock.patch.object(game, "read", return_value=json.dumps({"conditions": before})), \
                    redirect_stdout(StringIO()):
                self.assertEqual(game.baseline("load", now)["fair"], fair, now)

    def test_never_restarts_steam_if_a_game_could_be_running(self):
        launcher = "/bin/sh /Steam/compatibilitytools.d/tool/./run waitforexitandrun  '/a.exe'"
        idle = "AppID 1 state changed : Fully Installed,\n"
        running = "AppID 1 state changed : Fully Installed,App Running,\n"
        # This test is process 50. Process 40, which started it, can have the
        # game's name in its command.
        us = f"    1     0 launchd\n   40     1 zsh -c '{launcher}'\n   50    40 python3\n"
        for processes, log, safe in (
            (us + "   60     1 steam_osx", idle, True),
            (us + "   60     1 steam_osx", running, False),
            (us, "", False),  # The log is missing
            ("", idle, False),  # It can't check what's running
            ("    1     0 launchd\n", idle, False),
            (us + f"   60     1 {launcher}", idle, False),
            (us + f"   60    40 {launcher}", idle, False),
            (us + "   60     1 C:\\Just Cause 3\\JustCause3.exe", idle, False),
        ):
            with mock.patch.object(game, "run", return_value=processes), \
                    mock.patch.object(game.os, "getpid", return_value=50), \
                    mock.patch.object(game, "read", return_value=log), \
                    mock.patch.object(game, "steam_pid", return_value="1"):
                if safe:
                    game.require_no_running_games()
                else:
                    with self.assertRaises(SystemExit):
                        game.require_no_running_games()

    def test_rejects_results_if_conditions_change(self):
        before = {"power": "battery", "game_settings": {"GI": 1}}
        for now, changed in (
            (before, False),
            ({**before, "power": "charger"}, True),
            ({**before, "game_settings": {"GI": 0}}, True),
        ):
            with mock.patch.object(game, "conditions", return_value=now):
                if changed:
                    with self.assertRaisesRegex(SystemExit, "NOT SAVED"):
                        game.require_same_conditions(before)
                else:
                    game.require_same_conditions(before)

    def test_never_replaces_a_saved_result(self):
        with tempfile.TemporaryDirectory() as folder:
            results = Path(folder) / "tools/results"
            results.parent.mkdir()
            with mock.patch.object(game, "RESULTS", results), redirect_stdout(StringIO()):
                game.save("fps", "baseline", {"conditions": {"power": "battery"}})
                for name in ("baseline", "../outside"):
                    with self.assertRaises(SystemExit):
                        game.save("fps", name, {"conditions": {}})
                saved = json.loads((results / "fps-baseline.json").read_text())
                self.assertEqual(saved["conditions"], {"power": "battery"})
                datetime.strptime(saved["saved"], "%Y-%m-%d %H:%M:%S")
                self.assertIsNone(game.baseline("load", {}))


if __name__ == "__main__":
    unittest.main()
