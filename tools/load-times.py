#!/usr/bin/python3
"""Measures how long Just Cause 3 takes to start and close.

  tools/load-times.py                  show past launches, from existing logs
  tools/load-times.py measure          wait for you to start the game, then
                                       time it until it closes
  tools/load-times.py measure --start --stop-after 20
                                       start the game, then close it 20 seconds
                                       after its first frame. Don't load a save:
                                       stopping the game could interrupt saving

Add "--save NAME" to keep the result. Save the first one as "baseline". Later
results are compared with it. The goal is half of the baseline.

"Start" is from asking Steam to start the game until its first frame, which is
before its menu. It can't see when the menu or a saved game has loaded.

"Close" is from asking the game to stop until Steam says it has closed. Nothing
records when you choose Quit inside the game, so use Stop in Steam instead.

Past launches use Steam's logs, which only record whole seconds, so their
starts and closes can be off by about a second. "measure" is more accurate.
"""

import argparse
import math
import os
import re
import signal
import statistics
import subprocess
import time
from datetime import datetime

import game

ID = game.GAME_ID
STATE = rf"AppID {ID} state changed : (.*)"
PLAY = rf"StartSession: appID {ID} session"
LONGEST_WAIT = 600  # Seconds. The first launch can take a few minutes.
LONGEST_AUTOMATIC_WAIT = 120
LONGEST_CLOSE = 60
STEPS = [
    ("steam", "Steam gets ready"),
    ("bridgeplay", "Bridgeplay gets ready"),
    ("window", "Game opens its window"),
    ("frame", "Window to first frame"),
    ("start", "START (total)"),
    ("close", "CLOSE (total)"),
]


def steam_lines(log, pattern):
    """Yields the time and match for each matching line in a Steam log."""
    for line in log.splitlines():
        found = re.match(r"\[([\d-]+ [\d:]+)\] (.*)", line)
        match = found and re.search(pattern, found.group(2))
        if match:
            yield datetime.strptime(found.group(1), "%Y-%m-%d %H:%M:%S").timestamp(), match


def past_launches(run_log, compat_log, content_log):
    """Reads launches from Bridgeplay's and Steam's logs, oldest first."""
    plays = [when for when, _ in steam_lines(compat_log, PLAY)]
    states = [(when, match.group(1)) for when, match in steam_lines(content_log, STATE)]
    blocks = []
    # The first item is whatever was before the first launch.
    for block in re.split(r"^=== bridgeplay run ", run_log, flags=re.M)[1:]:
        # Before the game, Steam also runs "verb=run" to check what it needs.
        if "\nverb=waitforexitandrun" not in block:
            continue
        # Some time zones are numbers, such as -03.
        header = re.match(r"\w+ (\w+ +\d+ [\d:]+) \S+ (\d+) ===", block)
        if header:
            began = datetime.strptime(" ".join(header.groups()), "%b %d %H:%M:%S %Y")
            blocks.append((began.timestamp(), block))

    launches = []
    for number, (began, block) in enumerate(blocks):
        # Match each launch only with lines from around the same time.
        previous = blocks[number - 1][0] if number else 0
        following = blocks[number + 1][0] if number + 1 < len(blocks) else math.inf
        found = {}
        for name in ("game start at", "first window", "first frame"):
            match = re.search(rf"^time: {name} ([\d.]+)s", block, re.M)
            found[name] = float(match.group(1)) if match else None
        game_start, window, frame = found.values()
        if game_start is None or frame is None:
            continue
        launch = {
            "when": datetime.fromtimestamp(began).strftime("%b %d %H:%M"),
            "bridgeplay": game_start,
        }
        if window is not None and window <= frame:
            launch["window"] = window
            launch["frame"] = frame - window
        earliest = max(previous, began - LONGEST_WAIT)
        play = max((when for when in plays if earliest < when <= began), default=None)
        if play is not None:
            launch["steam"] = began - play
            launch["start"] = began - play + game_start + frame
        launch["close"] = close_time(states, began, following)
        launches.append(launch)
    return launches


def close_time(states, began, following):
    """How long the game that began then took to stop, if Steam stopped it.
    Ignores anything from the next launch."""
    running, stopping = False, None
    for when, state in states:
        # Steam can log this a second before Bridgeplay's launcher starts.
        if not began - 2 <= when < following - 2:
            continue
        if "App Running" in state:
            running = True
            if "Terminating" in state:
                stopping = stopping or when
        elif running:
            return when - stopping if stopping else None
    return None


class Tail:
    """Returns only the text added to a file since the last look."""

    def __init__(self, path):
        self.path = path
        details = path.stat() if path.exists() else None
        self.file = details.st_ino if details else None
        self.position = details.st_size if details else 0
        self.partial = b""

    def new_lines(self):
        try:
            with open(self.path, "rb") as file:
                details = os.fstat(file.fileno())
                # The log was replaced, or emptied to start again.
                if details.st_ino != self.file or details.st_size < self.position:
                    self.file, self.position, self.partial = details.st_ino, 0, b""
                file.seek(self.position)
                added = file.read()
        except FileNotFoundError:
            return []
        self.position += len(added)
        # Keep an unfinished line until the rest of it has been written.
        *lines, self.partial = (self.partial + added).split(b"\n")
        return [line.decode(errors="replace") for line in lines]


class Launch:
    """Follows one launch. Each line of a log is used only once, and only if it
    can belong to this launch."""

    def __init__(self, play=None):
        self.times = {} if play is None else {"play": play}
        self.launcher = None
        self.exact_game = False
        self.main_run = False
        self.running = False

    def note(self, name, when):
        if name not in self.times:
            self.times[name] = when
            print(f"  {when - self.times['play']:7.2f}s  {name}", flush=True)

    def played(self, when):
        """Steam was asked to start the game."""
        # Start again if the last try was cancelled before the game started.
        if not self.running and "game" not in self.times:
            self.__init__(when)
            print("Timing...", flush=True)

    def read_process(self, line):
        found = re.search(rf"AppID {ID} adding PID (\d+) .*run waitforexitandrun", line)
        if found and "play" in self.times and self.launcher is None:
            self.launcher = int(found.group(1))

    def read_run(self, line, now):
        if "play" not in self.times:
            return
        if line.startswith("=== bridgeplay run "):
            self.main_run = False
        elif line == "verb=waitforexitandrun":
            self.main_run = True
            self.note("bridgeplay", now)
        elif self.main_run and line.startswith("time: game start at"):
            self.note("game", now)
        elif self.main_run and line.startswith("=== game exited"):
            self.note("exited", now)

    def read_launcher(self, line):
        """Our launcher saves exact times. Unless it starts the game directly,
        it only logs that it skipped the install check."""
        found = re.fullmatch(r"(\d+) (start|ended)", line)
        if not found or "play" not in self.times:
            return
        if found.group(2) == "ended":
            if "game" in self.times:
                self.read_exact("exited", found.group(1))
            return
        # Watching for Play only notices it at the next check, so the
        # launcher's exact time can be slightly earlier.
        when = int(found.group(1)) / 1000
        if self.times["play"] - 0.5 <= when < self.times["play"]:
            self.times["play"] = when
        # There are no Bridgeplay steps before the game.
        self.read_exact("bridgeplay", found.group(1))
        self.read_exact("game", found.group(1))
        self.exact_game = "game" in self.times and self.times["game"] == when

    def read_state(self, line, now):
        state = re.search(STATE, line)
        if not state or "play" not in self.times:
            return
        if "App Running" in state.group(1):
            self.running = True
            if "Terminating" in state.group(1):
                self.note("stop", now)
        elif self.running:
            # Before this, Steam can also say the game isn't running yet.
            self.note("closed", now)

    def read_files(self, first_window, wine_log):
        """Bridgeplay saves the exact times of the first window and frame."""
        if "game" not in self.times:
            return
        # Earlier times could be from an old launch. Bridgeplay's start is only
        # noticed at the next check, so allow a little before it. The
        # launcher's start is exact.
        after = self.times["game"] - (0 if self.exact_game else 0.1)
        if first_window.strip().isdigit():
            self.read_exact("window", first_window, after)
        for drawn in re.finditer(r"hook_next_drawable: .* drawable=yes t=(\d+)", wine_log):
            self.read_exact("frame", drawn.group(1), after)

    def read_exact(self, name, milliseconds, after=None):
        when = int(milliseconds) / 1000
        if when >= max(self.times["play"], after or 0):
            self.note(name, when)

    def should_stop(self, now, stop_after):
        """Never stops a game that has already closed or is closing."""
        ended = {"stop", "exited", "closed"} & self.times.keys()
        return (
            stop_after is not None
            and not ended
            and "frame" in self.times
            and now - self.times["frame"] >= stop_after
        )

    def steps(self):
        result = {}
        for step, first, last in [
            ("steam", "play", "bridgeplay"),
            ("bridgeplay", "bridgeplay", "game"),
            ("window", "game", "window"),
            ("frame", "window", "frame"),
            ("start", "play", "frame"),
            ("close", "stop", "closed"),
        ]:
            if first in self.times and last in self.times:
                # Some times are only noticed at the next check, so a step can
                # look slightly negative. It can't really be.
                result[step] = max(0.0, self.times[last] - self.times[first])
        return result


def stop_game(launch):
    """Asks Bridgeplay's launcher to close the game, as Steam's Stop button
    does. First makes sure the process is still that launcher, because macOS
    can reuse an old process's number."""
    command = game.run("/bin/ps", "-ww", "-o", "command=", "-p", str(launch.launcher or 0))
    if not (game.is_launcher(command) and "JustCause3.exe" in command):
        raise SystemExit("Could not be sure which game to close. Close it yourself.")
    launch.note("stop", time.time())
    os.kill(launch.launcher, signal.SIGTERM)


def measure(start, stop_after):
    """Times one launch as it happens. Returns each step, in seconds."""
    game.require_no_running_games()
    if start and not game.steam_pid():
        raise SystemExit("Open Steam and sign in first, so that isn't measured too.")
    data, logs = game.game_data(), game.STEAM / "logs"
    run_log = Tail(data / "bridgeplay-run.log")
    launcher_log = Tail(data / "justonmac-launch.log")
    compat_log = Tail(logs / "compat_log.txt")
    content_log = Tail(logs / "content_log.txt")
    process_log = Tail(logs / "gameprocess_log.txt")

    if start:
        print("Starting the game...", flush=True)
        launch = Launch(time.time())
        subprocess.run(
            ["/usr/bin/open", "-a", game.STEAM_APP, f"steam://run/{ID}"], check=True
        )
    else:
        print("Start the game from Steam. Use Stop in Steam to close it.", flush=True)
        launch = Launch()

    while "closed" not in launch.times:
        # Steam asks Bridgeplay to start the game after writing to this log, so
        # read it first.
        lines = compat_log.new_lines()
        now = time.time()
        if not start and any(re.search(PLAY, line) for line in lines):
            launch.played(now)
        for line in process_log.new_lines():
            launch.read_process(line)
        for line in run_log.new_lines():
            launch.read_run(line, now)
        for line in launcher_log.new_lines():
            launch.read_launcher(line)
        if "frame" not in launch.times or "window" not in launch.times:
            launch.read_files(
                game.read(data / "bridgeplay-first-window"),
                game.read(game.LAUNCHER / "bridgeplay-wine.log"),
            )
        for line in content_log.new_lines():
            launch.read_state(line, now)

        times = launch.times
        if "closed" in times:
            break
        automatic = start and stop_after is not None
        longest = LONGEST_AUTOMATIC_WAIT if automatic else LONGEST_WAIT
        if "play" in times and "frame" not in times and now - times["play"] > longest:
            # Nobody could have played yet, so it's safe to close a stuck game
            # that this started.
            if automatic and not {"stop", "exited"} & times.keys():
                print(f"FAILED: there was no first frame after {longest} seconds.", flush=True)
                stop_game(launch)
                raise SystemExit("Closed the game. Nothing was measured or saved.")
            raise SystemExit("The game took too long to start. Check Steam.")
        stopped = times.get("stop", times.get("exited"))
        if stopped is not None and now - stopped > LONGEST_CLOSE:
            raise SystemExit("The game took too long to close. Check Steam.")
        if start and launch.should_stop(now, stop_after):
            stop_game(launch)
        time.sleep(0.02)

    result = launch.steps()
    if "start" not in result:
        raise SystemExit("The game closed before its first frame, so this wasn't measured.")
    if any(seconds < 0 for seconds in result.values()):
        raise SystemExit("The steps were in the wrong order, so this wasn't measured.")
    return result


def medians(launches):
    result = {}
    for step, _ in STEPS:
        values = [launch[step] for launch in launches if launch.get(step) is not None]
        if values:
            result[step] = statistics.median(values)
    return result


def show(launches, before):
    middle = medians(launches)
    names = [launch.get("when", f"run {number}") for number, launch in enumerate(launches, 1)]
    if len(launches) > 1:
        names.append("median")
    columns = [*launches, middle] if len(launches) > 1 else launches
    if before:
        names += ["baseline", "goal"]
    print(f"\n{'Seconds':<24}" + "".join(f"{name:>14}" for name in names))
    for step, label in STEPS:
        cells = [column.get(step) for column in columns]
        if before:
            old = before["median"].get(step)
            goal = old / 2 if old is not None and step in ("start", "close") else None
            cells += [old, goal]
        row = "".join(f"{'-' if cell is None else format(cell, '.2f'):>14}" for cell in cells)
        print(f"{label:<24}{row}")
    if before:
        for step in ("start", "close"):
            new, old = middle.get(step), before["median"].get(step)
            if not new or not old:
                print(f"{step}: not measured in both results")
                continue
            met = "goal met" if new <= old / 2 else "goal not met"
            if not before["fair"]:
                met = "can't tell if the goal is met, because it's not a fair comparison"
            print(f"{step}: {(new / old - 1) * 100:+.0f}% compared with the baseline, {met}")
    return middle


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", nargs="?", choices=["past", "measure"], default="past")
    parser.add_argument("--start", action="store_true", help="start the game too")
    parser.add_argument("--stop-after", type=float, metavar="SECONDS",
                        help="close the game this long after its first frame; needs --start")
    parser.add_argument("--runs", type=int, default=1,
                        help="how many times to do this; more than one needs --stop-after")
    parser.add_argument("--save", metavar="NAME", help="keep the result; needs measure")
    options = parser.parse_args()
    if options.stop_after is not None and not options.start:
        parser.error("--stop-after needs --start, so it can't close a game you started")
    if options.stop_after is not None and not 0 <= options.stop_after <= 600:
        parser.error("--stop-after must be from 0 to 600")
    if options.runs < 1 or (options.runs > 1 and options.stop_after is None):
        parser.error("--runs must be 1 or more, and more than 1 needs --stop-after")
    if options.command == "past" and (options.start or options.save):
        parser.error("--start and --save need measure")

    if options.command == "past":
        logs = game.STEAM / "logs"
        launches = past_launches(
            game.read(game.game_data() / "bridgeplay-run.log"),
            game.read(logs / "compat_log.txt"),
            game.read(logs / "content_log.txt"),
        )
        if not launches:
            raise SystemExit("No past launches were found. Start the game first.")
        print("Past launches. START and CLOSE can be off by about a second.")
        show(launches[-6:], None)
        # Faster launches skip Bridgeplay's own log, so they aren't listed.
        last = (game.game_data() / "bridgeplay-run.log").stat().st_mtime
        faster = [line for line in game.read(game.game_data() / "justonmac-launch.log").splitlines()
                  if line.endswith(" start") and int(line.split()[0]) / 1000 > last]
        if faster:
            print(f"\n{len(faster)} later launches used justOnMac's faster launcher, which "
                  "only `measure` can time.")
        return

    started = game.conditions()
    game.show_conditions(started)
    launches = []
    for number in range(options.runs):
        if number:
            # Bridgeplay can reuse Wine for 30 seconds. Wait until that's over,
            # so every run starts the same way.
            print("Waiting 45 seconds before the next run...", flush=True)
            time.sleep(45)
        launches.append(measure(options.start, options.stop_after))
    # A game started or stopped a different way can't be compared fairly.
    method = f"start={options.start}, stop after={options.stop_after}"
    now = {**started, "method": method}
    before = None if options.save == "baseline" else game.baseline("load", now)
    middle = show(launches, before)
    game.require_same_conditions(started)
    if options.save:
        if any("close" not in launch for launch in launches):
            raise SystemExit("\nNOT SAVED: at least one close wasn't measured.")
        game.save("load", options.save,
                  {"conditions": now, "median": middle, "runs": launches})


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        raise SystemExit("\nStopped. If the game is open, it's still running.")
