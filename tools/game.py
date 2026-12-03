"""Shared by load-times.py and fps.py: where the game's files are, what could
affect the results, and how results are saved and compared."""

import json
import os
import re
import subprocess
import time
from pathlib import Path

GAME_ID = "225540"
SUPPORT = Path.home() / "Library/Application Support"
STEAM = SUPPORT / "Steam"
STEAM_APP = "/Applications/Steam.app"
BRIDGEPLAY = SUPPORT / "bridgeplay"
LAUNCHER = BRIDGEPLAY / "launchers" / GAME_ID
RESULTS = Path(__file__).resolve().parent / "results"


def run(*command):
    """Returns what a command prints, even if it fails."""
    return subprocess.run(command, capture_output=True, text=True).stdout


def read(path):
    try:
        return path.read_text(errors="replace")
    except FileNotFoundError:
        return ""


def game_data():
    """The folder with Bridgeplay's files for this game, in any Steam library."""
    libraries = re.findall(r'"path"\s+"([^"]+)"', read(STEAM / "steamapps/libraryfolders.vdf"))
    for library in [STEAM, *map(Path, libraries)]:
        if (library / f"steamapps/appmanifest_{GAME_ID}.acf").exists():
            return library / "steamapps/compatdata" / GAME_ID
    raise SystemExit("Just Cause 3 was not found in Steam.")


def steam_pid():
    pids = run("/usr/bin/pgrep", "-x", "steam_osx").split()
    return pids[0] if pids else None


def running_games(content_log):
    """The IDs of games that Steam's log says are running."""
    states = re.findall(r"AppID (\d+) state changed : (.*)", content_log)
    # Later lines replace earlier ones.
    return sorted(game for game, state in dict(states).items() if "App Running" in state)


def is_launcher(command):
    """Whether this command is Bridgeplay's launcher, which runs until its game
    has closed."""
    return "/compatibilitytools.d/" in command and "/run waitforexitandrun " in command


def require_no_running_games():
    """Checks Steam's log and what's running now, because either can miss a
    game. Stops if it can't tell."""
    processes = {
        int(pid): (int(parent), command)
        for pid, parent, command in re.findall(
            r"^ *(\d+) +(\d+) +(.*)$", run("/bin/ps", "-axww", "-o", "pid=,ppid=,command="), re.M
        )
    }
    if os.getpid() not in processes:
        raise SystemExit("Could not check whether a game is running.")
    # Leave out this tool and whatever started it. Their commands can include
    # the game's name, but none of them can be the game.
    pid = os.getpid()
    while pid in processes:
        pid, _ = processes.pop(pid)
    if any(is_launcher(command) or "JustCause3.exe" in command for _, command in processes.values()):
        raise SystemExit("Quit your game first.")
    if steam_pid():
        log = read(STEAM / "logs/content_log.txt")
        if not log:
            raise SystemExit("Steam's log is missing, so it's unclear if a game is running.")
        games = running_games(log)
        if games:
            raise SystemExit(f"Quit your games first (running: {', '.join(games)}).")


def conditions():
    """Anything that could change the results. Compare only matching results."""
    power = run("/usr/bin/pmset", "-g")
    mode = re.search(r"^\s*(?:lowpowermode|powermode)\s+(\d)", power, re.M)
    modes = {"0": "normal", "1": "low power", "2": "high power"}
    thermal = run("/usr/bin/pmset", "-g", "therm")
    limit = re.search(r"CPU_Speed_Limit\s*=\s*(\d+)", thermal)
    settings = {}
    saves = game_data() / "pfx/drive_c/users/steamuser/Documents/Square Enix/Just Cause 3/Saves"
    files = sorted(saves.glob("*/settings.json"), key=lambda file: file.stat().st_mtime)
    if files:
        # Keep only graphics settings, so nothing private can be saved.
        settings = {
            key: value
            for key, value in json.loads(read(files[-1])).items()
            if re.match("Display|Graphics", key) and isinstance(value, (int, float))
        }
    launch = read(game_data() / "bridgeplay-last-launch")
    engine = re.search(r"^engine=(.*)", launch, re.M)
    backend = re.search(r"^backend=(.*)", launch, re.M)
    # Later files replace settings in earlier ones.
    bridgeplay = {}
    # Bridgeplay reads both default.conf files before either game file.
    for file in ("default.conf", f"{GAME_ID}.conf"):
        for folder in ("gamefixes-default", "gamefixes"):
            text = read(BRIDGEPLAY / folder / file)
            bridgeplay.update(re.findall(r"^\s*([A-Z][A-Z0-9_]*)=(.*?)\s*$", text, re.M))
    return {
        "mac": run("/usr/sbin/sysctl", "-n", "machdep.cpu.brand_string").strip(),
        "macos": run("/usr/bin/sw_vers", "-productVersion").strip(),
        "power": "charger" if "AC Power" in run("/usr/bin/pmset", "-g", "batt") else "battery",
        "power_mode": modes.get(mode.group(1), "unknown") if mode else "unknown",
        "cpu_limit": int(limit.group(1)) if limit else 100,
        "engine": engine.group(1) if engine else "unknown",
        "backend": backend.group(1) if backend else "unknown",
        "launcher": read(STEAM / "compatibilitytools.d/justonmac-proton/version") or "none",
        "game_settings": settings,
        "bridgeplay_settings": bridgeplay,
    }


def show_conditions(now):
    print(f"{now['mac']}, macOS {now['macos']}, {now['power']}, {now['power_mode']} mode")
    if now["power_mode"] == "low power":
        print("WARNING: Low Power Mode is on, which slows the game down.")
    if now["cpu_limit"] < 100:
        print(f"WARNING: macOS is limiting the CPU to {now['cpu_limit']}% because of heat.")


# If any of these change, the comparison isn't fair. Anything else that's
# different, such as a setting, may be what's being tested.
SAME_MAC = {"mac", "macos", "power", "power_mode", "cpu_limit", "method"}


def differences(before, now):
    """Returns the conditions that don't match, including each setting."""
    def flatten(values):
        values = dict(values)
        for group in ("game_settings", "bridgeplay_settings"):
            settings = values.pop(group, {})
            label = group.replace("_settings", "").replace("_", " ")
            values.update((f"{label} setting {key}", value) for key, value in settings.items())
        return values

    before, now = flatten(before), flatten(now)
    return {
        key: f"{before.get(key)} -> {now.get(key)}"
        for key in sorted(before.keys() | now.keys())
        if before.get(key) != now.get(key)
    }


def require_same_conditions(before):
    """Stops a result that mixes different conditions from being saved."""
    changed = differences(before, conditions())
    if changed:
        raise SystemExit(
            "\nNOT SAVED: these changed while measuring, so measure again:\n  "
            + "\n  ".join(f"{key}: {change}" for key, change in changed.items())
        )


def save(kind, name, result):
    if not re.fullmatch(r"[a-z0-9-]+", name):
        raise SystemExit("Names can only use lowercase letters, numbers and dashes.")
    path = RESULTS / f"{kind}-{name}.json"
    RESULTS.mkdir(exist_ok=True)
    result = {"saved": time.strftime("%Y-%m-%d %H:%M:%S"), **result}
    try:
        # "x" never replaces a file, even if two tools save at the same time.
        with open(path, "x") as file:
            file.write(json.dumps(result, indent=2) + "\n")
    except FileExistsError:
        raise SystemExit(f"{path} already exists. Choose another name, or delete it first.")
    print(f"\nSaved {path.relative_to(RESULTS.parent.parent)}")


def baseline(kind, now):
    """Returns the saved baseline, if there is one. Its "fair" value says
    whether the Mac and how it was measured are still the same."""
    text = read(RESULTS / f"{kind}-baseline.json")
    if not text:
        return None
    before = json.loads(text)
    changed = differences(before["conditions"], now)
    before["fair"] = not SAME_MAC & changed.keys()
    if changed:
        print("\nDifferent from the baseline:")
        for key, change in changed.items():
            print(f"  {key}: {change}")
    if not before["fair"]:
        print("WARNING: the Mac or how this was measured changed, so it's not a fair comparison.")
    return before
