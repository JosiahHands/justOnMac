#!/bin/bash
# Measures Just Cause 3's frame rate in real gameplay, the same way each time.
#
#   tools/fps.sh <drive_c> [seconds] [name]
#
# Starts the game with C: at <drive_c>, which needs a save in it, as the
# game's own C: drive has. It presses Return until the main menu shows,
# which closes the offline message, then Return again for CONTINUE, and
# waits for the save to load. Then it logs frames for [seconds] (default
# 60), turning the camera slowly so the game draws new things, quits the
# game, and prints the average frame rate and the 1% low. Leave the Mac
# alone while it runs: the key presses and mouse moves go to whatever app
# is in front.
#
# What it makes goes in run/fps/<name>/ (default: the time): the frame log
# (see program/code/frames.rs), the game's log, and screenshots.
#
# Settings, from the environment:
#   JUSTONMAC_BIN   the program to run (default: the Intel release build)
#   FPS_LOAD        seconds from CONTINUE to measuring (30)
#   FPS_TURN        how far the camera turns each frame, 0 to stand still (3)
#   FPS_LOCK        a folder that only one game at a time may hold
#                   (/private/tmp/justonmac-game.lock)
#
# Never use the game's own C: drive: it holds your saves.
set -euo pipefail
# The braces make bash read the whole script before it runs, so editing
# it while a run waits doesn't break that run.
{
ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"

drive_c="${1:?use tools/fps.sh <drive_c> [seconds] [name]}"
seconds="${2:-60}"
name="${3:-$(date +%Y-%m-%d_%H.%M.%S)}"
bin="${JUSTONMAC_BIN:-$ROOT/program/target/x86_64-apple-darwin/release/just-on-mac}"
load="${FPS_LOAD:-30}"
turn="${FPS_TURN:-3}"
lock="${FPS_LOCK:-/private/tmp/justonmac-game.lock}"
game="$HOME/Library/Application Support/Steam/steamapps/common/Just Cause 3"
out="$ROOT/run/fps/$name"

[[ -x "$bin" ]] || { echo "no program at $bin; build it first" >&2; exit 1; }
[[ -d "$drive_c" ]] || { echo "no C: drive at $drive_c" >&2; exit 1; }
# Full paths, as it runs the game from the game's folder.
bin="$(cd "$(dirname "$bin")" && pwd)/$(basename "$bin")"
drive_c="$(cd "$drive_c" && pwd)"
mkdir -p "$out"
frames="$out/frames.csv"

# Presses a key, by its Mac key code, as a real keyboard would.
press() {
  osascript -l JavaScript -e "ObjC.import('CoreGraphics');
    \$.CGEventPost(0, \$.CGEventCreateKeyboardEvent(null, $1, true)); delay(0.12);
    \$.CGEventPost(0, \$.CGEventCreateKeyboardEvent(null, $1, false));" > /dev/null
}

# Moves the mouse right by $1 points a frame for $2 seconds, which turns
# the game's camera.
turn_camera() {
  osascript -l JavaScript -e "ObjC.import('CoreGraphics');
    var end = Date.now() + $2 * 1000;
    while (Date.now() < end) {
      var e = \$.CGEventCreateMouseEvent(null, 5, \$.CGPointMake(700, 500), 0);
      \$.CGEventSetIntegerValueField(e, 4, $1);
      \$.CGEventPost(0, e);
      delay(0.016);
    }" > /dev/null
}

# The time in the frame log's last line, in seconds.
log_time() {
  tail -n 1 "$frames" 2> /dev/null | cut -d, -f1
}

# The draws in the frame log's last line. The splash screen and the
# offline message draw a few, the main menu over a thousand.
log_draws() {
  local draws
  draws="$(tail -n 1 "$frames" 2> /dev/null | cut -d, -f4)"
  [[ "$draws" =~ ^[0-9]+$ ]] && echo "$draws" || echo 0
}

# The lock says who holds it. One whose holder has gone is taken over,
# through a rename, so only one script can take it. A lock without a
# number, as other tools take it, is waited for.
until mkdir "$lock" 2> /dev/null; do
  holder="$(cat "$lock/pid" 2> /dev/null || true)"
  if [[ -n "$holder" ]] && ! kill -0 "$holder" 2> /dev/null; then
    stale="$lock.stale.$$"
    if mv "$lock" "$stale" 2> /dev/null; then
      if [[ "$(cat "$stale/pid" 2> /dev/null || true)" == "$holder" ]]; then
        echo "took over $lock from $holder, which has gone"
        rm -rf "$stale"
      else
        # Another script took it over first. Its lock goes back.
        mv "$stale" "$lock" 2> /dev/null || rm -rf "$stale"
      fi
    fi
    sleep 1
    continue
  fi
  echo "waiting for another game to finish ($lock)"
  sleep 15
done
echo $$ > "$lock/pid"
pid=""
# Whether the game ends within $1 quarter seconds.
ends_within() {
  for _ in $(seq "$1"); do
    kill -0 "$pid" 2> /dev/null || return 0
    sleep 0.25
  done
  ! kill -0 "$pid" 2> /dev/null
}
# Stops the game, which isn't this script's child, and waits for it: TERM,
# then KILL if it hasn't ended 10 seconds later. It forgets the game only
# once it has ended.
stop_game() {
  [[ -n "$pid" ]] || return 0
  kill "$pid" 2> /dev/null || true
  if ! ends_within 40; then
    kill -KILL "$pid" 2> /dev/null || true
    ends_within 20 || return 1
  fi
  pid=""
}

# The game starts through LaunchServices, from a small app made for the
# run, which brings it to the front: macOS may not let a program started
# from a shell come forward while another app, such as Finder, is. Each
# run has its own app and token, so a late start from another run can't
# take this one's.
run="$$-$RANDOM"
app="$out/launch-$run.app"
go="$out/go-$run"
# The app's number, from its claim on the token.
claimant() {
  local claim
  for claim in "$out/claim-$run."*; do
    [[ -e "$claim" ]] && echo "${claim##*.}" && return
  done
  return 0
}
# Takes the token back if the app hasn't claimed it, or else waits for
# the app's number, so a start can't run without the lock.
cancel_launch() {
  [[ -n "$pid" || -e "$out/cancelled-$run" ]] && return
  mv "$go" "$out/cancelled-$run" 2> /dev/null && return
  for _ in {1..40}; do
    pid="$(claimant)"
    [[ -n "$pid" ]] && return
    sleep 0.25
  done
}
# The lock stays held while a game it can't stop may still run, and says
# so with the game's number.
launched=""
finish() {
  [[ -n "$launched" ]] && cancel_launch
  if stop_game; then
    rm -f "$lock/pid"
    rmdir "$lock" 2> /dev/null || true
  else
    echo "$pid" > "$lock/pid"
    echo "the game ($pid) didn't stop, so $lock stays" >&2
  fi
}
trap finish EXIT

rm -rf "$out"/launch*.app "$out/pid" "$out"/go* "$out"/claim-* "$out"/cancelled*
mkdir -p "$app/Contents/MacOS"
cat > "$app/Contents/Info.plist" << PLIST
<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>CFBundleExecutable</key><string>launch</string>
  <key>CFBundleIdentifier</key><string>dev.justonmac.fps.r$run</string>
  <key>CFBundlePackageType</key><string>APPL</string>
</dict>
</plist>
PLIST
# LaunchServices passes on neither this shell's environment nor its limits.
files="$(ulimit -n)"
most="$(sysctl -n kern.maxfilesperproc)"
[[ "$files" == unlimited || "$files" -gt "$most" ]] && files="$most"
# The app starts the game only if it claims the token, naming itself,
# before this script takes it back.
{
  echo '#!/bin/bash'
  printf 'mv %q %q.$$ 2> /dev/null || exit 0\n' "$go" "$out/claim-$run"
  printf 'exec > %q 2>&1\n' "$out/game.log"
  printf 'ulimit -n %q\n' "$files"
  printf 'cd %q || exit 1\n' "$game"
  while IFS= read -r variable; do
    printf 'export %s=%q\n' "$variable" "${!variable}"
  done < <(compgen -e | grep -E '^(JUSTONMAC|MTL|RUST)_' || true)
  printf 'export JUSTONMAC_LOG=1 SteamAppId=225540 JUSTONMAC_DRIVE_C=%q JUSTONMAC_FRAMES=%q\n' \
    "$drive_c" "$frames"
  printf 'exec %q --windows %q\n' "$bin" "$game/JustCause3.exe"
} > "$app/Contents/MacOS/launch"
chmod +x "$app/Contents/MacOS/launch"
touch "$go"
launched=1
open -n "$app"
# Waits for the app for up to a minute, then takes the token back.
for _ in {1..240}; do
  pid="$(claimant)"
  [[ -n "$pid" ]] && break
  sleep 0.25
done
[[ -n "$pid" ]] || cancel_launch
[[ -n "$pid" ]] || { echo "the game didn't start" >&2; exit 1; }

echo "waiting for the first frame"
until [[ -n "$(log_time)" && "$(log_time)" != seconds* ]]; do
  kill -0 "$pid" 2> /dev/null || { echo "the game stopped; see $out/game.log" >&2; exit 1; }
  sleep 1
done
echo "waiting for the main menu"
tries=0
until (($(log_draws) > 500)); do
  kill -0 "$pid" 2> /dev/null || { echo "the game stopped; see $out/game.log" >&2; exit 1; }
  ((++tries < 30)) || { echo "the main menu didn't show" >&2; exit 1; }
  sleep 6
  press 36 # Return closes the offline message once it shows.
done
sleep 8
screencapture -x "$out/menu.png"
press 36 # Return chooses CONTINUE.
echo "loading the save"
sleep "$load"
# The screenshot first, as taking one can hold a frame up. The log is a
# fraction of a second behind, so this starts measuring a little early.
screencapture -x "$out/start.png"
start="$(log_time)"
echo "measuring for $seconds seconds"
if [[ "$turn" != 0 ]]; then
  turn_camera "$turn" "$seconds"
else
  sleep "$seconds"
fi
screencapture -x "$out/end.png"
# Gives the game time to write the last frames before it's stopped.
sleep 2
stop_game

"$bin" --frames "$frames" --skip "$start" --length "$seconds" | tee "$out/stats.txt"
echo "saved in $out"
exit
}
