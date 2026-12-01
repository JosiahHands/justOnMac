#!/usr/bin/python3
"""Measures Just Cause 3's frame rate, including its 1% low. The goal is a 1%
low of at least 45 FPS.

  tools/fps.py on                      restart Steam with recording on
  tools/fps.py measure --seconds 180   measure the game while you play
  tools/fps.py report [FILE]           show a whole recording (newest if no file)
  tools/fps.py off                     restart Steam with recording off

Add "--save NAME" to measure to keep the result. Save the first one as
"baseline". Later results are compared with it. For a fair comparison, play
the same route in the same way each time, for at least 3 minutes. Only measure
while playing, because menus and loading screens don't count as gameplay.

Bridgeplay records the time between every frame the game draws. This isn't
always exactly when the frame appears on screen. Frame generation is off while
recording, so every frame counted is a real one. Recording turns off by itself
the next time Steam is opened normally. It doesn't change Steam's settings.

The 1% low is the frame rate over the slowest 1% of frames: how many there
are, divided by how long they took. It shows stutter that the overall average
hides. The recording is updated once a second, so "measure" can start and end
up to about a second late. Gaps of a second or longer aren't
counted, because they're usually loading or the game being in the background.
They could also be long freezes, so check how many there were.
"""

import argparse
import math
import re
import subprocess
import time
from pathlib import Path

import game

GOAL = 45.0
GAP_MS = 1000.0
STUTTER_MS = 50.0
MIN_SECONDS = 60
RECORDINGS = game.LAUNCHER / "bench"
VARIABLE = "BRIDGEPLAY_BENCH=1"
# Bridgeplay accepts either name, and these all mean off.
ANY_VARIABLE = r"(?:^|\s)(?:BRIDGEPLAY|NOTPROTON)_BENCH=(\S*)"
OFF = {"", "0", "off", "false", "no"}


def read_frames(text):
    """Returns the frame times, how many frames were lost, and the header."""
    frames, lost, header = [], 0, {}
    # The last line may still be being written, unless it's complete.
    for line in text[: text.rfind("\n") + 1].splitlines():
        if line.startswith("#"):
            key, _, value = line[1:].strip().partition("=")
            if key == "lost" and value.isdigit():
                lost += int(value)
            elif value:
                header[key] = value
            continue
        try:
            milliseconds = float(line)
        except ValueError:
            continue
        if math.isfinite(milliseconds) and milliseconds > 0:
            frames.append(milliseconds)
    return frames, lost, header


def summarise(frames, lost=0):
    counted = sorted((frame for frame in frames if frame < GAP_MS), reverse=True)
    if not counted:
        raise SystemExit("There are no frames to measure.")

    def low(one_in):
        # Rounds up, using only whole numbers so it's exact.
        slowest = counted[: (len(counted) + one_in - 1) // one_in]
        return 1000 * len(slowest) / sum(slowest)

    return {
        "seconds": sum(counted) / 1000,
        "frames": len(counted),
        "average_fps": 1000 * len(counted) / sum(counted),
        "low_1_percent_fps": low(100),
        "low_0_1_percent_fps": low(1000),
        # At least 99% of frames were this quick or quicker.
        "frame_time_99_percent_ms": counted[len(counted) - (99 * len(counted) + 99) // 100],
        "slowest_frame_ms": counted[0],
        "stutters_over_50_ms": sum(frame > STUTTER_MS for frame in counted),
        "gaps_not_counted": len(frames) - len(counted),
        "longest_gap_seconds": max((frame for frame in frames if frame >= GAP_MS), default=0)
        / 1000,
        "frames_lost_by_recorder": lost,
    }


def newest_recording():
    recordings = list(RECORDINGS.glob("[0-9]*.csv"))
    return max(recordings, key=lambda path: path.stat().st_mtime, default=None)


def live_recording():
    """The recording that's being updated, if there's exactly one."""
    # It's updated every second while the game draws.
    live = [
        path for path in RECORDINGS.glob("[0-9]*.csv")
        if time.time() - path.stat().st_mtime < 5
    ]
    return live[0] if len(live) == 1 else None


def restart_steam(recording):
    game.require_no_running_games()
    if game.steam_pid():
        print("Closing Steam...", flush=True)
        subprocess.run(["/usr/bin/open", "-g", "steam://exit"], check=True)
        for _ in range(60):
            if not game.steam_pid():
                break
            time.sleep(1)
        else:
            raise SystemExit("Steam did not close. Nothing else was changed.")
    print("Opening Steam...", flush=True)
    # This only affects this run of Steam, and the games it starts.
    command = ["/usr/bin/open", "-g"]
    if recording:
        command += ["--env", VARIABLE]
    subprocess.run([*command, "-a", game.STEAM_APP], check=True)
    for _ in range(60):
        if game.steam_pid():
            break
        time.sleep(1)
    else:
        raise SystemExit("Steam did not open.")
    time.sleep(3)
    if is_on() != recording:
        raise SystemExit("Steam opened, but the recording setting didn't change.")
    print(f"Recording is {'on' if recording else 'off'}.")


def is_on():
    """Whether Steam was opened with recording on. Prints nothing, because
    these details can include private information."""
    pid = game.steam_pid()
    details = game.run("/bin/ps", "-E", "-ww", "-o", "command=", "-p", pid) if pid else ""
    # Every app has HOME, so without it, the details weren't readable.
    if not re.search(r"\sHOME=", details):
        raise SystemExit("Could not check whether recording is on.")
    return any(value.lower() not in OFF for value in re.findall(ANY_VARIABLE, details))


def new_frames(data, start):
    """Returns the complete frames added after `start`. Stops if they can't all
    be from the same play session."""
    # If `start` is partway through a line, that line doesn't count.
    if start and data[start - 1 : start] != b"\n":
        line_end = data.find(b"\n", start)
        start = len(data) if line_end < 0 else line_end + 1
    added = data[start:].decode(errors="replace")
    for marker, problem in [
        ("# end", "the game closed"),
        ("# stopped", "the recording got too big"),
        ("# layer", "the game changed its window"),
    ]:
        # An unfinished line at the end could be one of these too.
        if re.search(rf"^{marker}", added, re.M):
            raise SystemExit(f"This wasn't measured, because {problem}.")
    frames, lost, _ = read_frames(added)
    if not frames:
        raise SystemExit("This wasn't measured, because no new frames were recorded.")
    return frames, lost


def measure(seconds):
    if not is_on():
        raise SystemExit('Recording is off. Quit the game, then run "tools/fps.py on".')
    path = live_recording()
    if not path:
        raise SystemExit("The game isn't recording. Start it and begin playing first.")
    before = path.read_bytes()
    if re.search(rb"^# (end|stopped)", before, re.M):
        raise SystemExit("That recording has ended. Start the game again.")
    print(f"Measuring for {seconds} seconds. Keep playing...", flush=True)
    time.sleep(seconds)
    if live_recording() != path:
        raise SystemExit("The game closed or stopped drawing, so this wasn't measured.")
    frames, lost = new_frames(path.read_bytes(), len(before))
    _, _, header = read_frames(before.decode(errors="replace"))
    return frames, lost, header


def show(result, before):
    old = before["result"] if before else {}
    print(f"\n{'':<28}{'now':>10}" + (f"{'baseline':>12}" if old else ""))
    for key, value in result.items():
        label = key.replace("_", " ")
        row = f"{label:<28}{value:>10.1f}"
        if key in old:
            row += f"{old[key]:>12.1f}"
        print(row)
    low = result["low_1_percent_fps"]
    met = "met" if low >= GOAL else "not met"
    if (
        low >= GOAL
        and (result["seconds"] < MIN_SECONDS
             or result["gaps_not_counted"]
             or result["frames_lost_by_recorder"])
    ):
        met = "might be met, but see the warnings"
    print(f"\n1% low: {low:.1f} FPS. Goal: {GOAL:.0f} FPS, {met}.")
    if result["seconds"] < MIN_SECONDS:
        print(f"WARNING: this is shorter than {MIN_SECONDS} seconds, so don't rely on it.")
    if result["gaps_not_counted"]:
        print("WARNING: gaps of a second or longer weren't counted. If they happened")
        print("while you were playing, they were freezes, so the real result is worse.")
    if result["frames_lost_by_recorder"]:
        print("WARNING: the recorder missed some frames.")


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("command", choices=["on", "off", "measure", "report"])
    parser.add_argument("file", nargs="?", type=Path, help="a recording, for report")
    parser.add_argument("--seconds", type=int, default=180, help="for measure")
    parser.add_argument("--save", metavar="NAME")
    options = parser.parse_args()
    if options.seconds < 1:
        parser.error("--seconds must be at least 1")
    if options.file and options.command != "report":
        parser.error("a file only works with report")
    # A report doesn't know the power, heat or settings from when it was
    # recorded, so it can't be compared fairly.
    if options.save and options.command != "measure":
        parser.error("--save only works with measure")

    if options.command in ("on", "off"):
        restart_steam(options.command == "on")
        return
    if options.command == "report":
        path = options.file or newest_recording()
        if not path or not path.is_file():
            raise SystemExit('No recording was found. Run "tools/fps.py on" first.')
        print(f"{path.name}: all of it, including menus and loading screens.")
        frames, lost, header = read_frames(path.read_text(errors="replace"))
        for name in ("chip", "macos", "fps_limit"):
            print(f"{name.replace('_', ' ')}: {header.get(name, 'unknown')}")
        show(summarise(frames, lost), None)
        return

    started = game.conditions()
    game.show_conditions(started)
    frames, lost, header = measure(options.seconds)
    now = {
        **started,
        "fps_limit": header.get("fps_limit", "unknown"),
        "method": f"{options.seconds} seconds",
    }
    print(f"Bridgeplay frame rate limit: {now['fps_limit']}")
    result = summarise(frames, lost)
    before = None if options.save == "baseline" else game.baseline("fps", now)
    show(result, before)
    game.require_same_conditions(started)
    if options.save:
        game.save("fps", options.save, {"conditions": now, "result": result})


if __name__ == "__main__":
    try:
        main()
    except KeyboardInterrupt:
        raise SystemExit("\nStopped.")
