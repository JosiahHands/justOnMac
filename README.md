# justOnMac

Sets up the Steam version of Just Cause 3 to run on Apple Silicon Macs with
macOS 26 or later. Then just press **Play** in Steam.

**New in v0.6.0:** justOnMac runs the game itself, with its own Windows code
written in Rust. It no longer downloads or uses Bridgeplay, Wine or Apple's Game
Porting Toolkit, and it doesn't change the Steam app. It's one program that uses
only what macOS has built in, plus Apple's Rosetta, which runs the game's Intel
code. See the [release notes](https://github.com/JosiahHands/justOnMac/releases/latest).

## Install

To update or repair, skip to step 2.

### 1. Install Steam

Install [Steam](https://store.steampowered.com/about/), open it, sign in, then
quit it with **Steam > Quit Steam**.

### 2. Install justOnMac

Finish any Steam downloads, quit your games and read the [risks](#risks). Then
choose one:

**Click:** [download justOnMac](https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac.zip),
unzip it if needed, and open it. If macOS blocks it and you trust it, click
**Open Anyway** in **System Settings > Privacy & Security**.

**Terminal:**

```bash
mkdir -p ~/justOnMac && cd ~/justOnMac && curl -fL --proto =https -o justOnMac.new https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac && chmod +x justOnMac.new && mv justOnMac.new justOnMac && ./justOnMac
```

Both ask before changing anything. Setup sets Steam to act like it's on
Windows, because Just Cause 3 only has a Windows version. It adds a copy of
justOnMac to Steam, and sets the game's launch options to start the game with
it. It also installs Rosetta if it's missing.

### 3. Play

Open Steam, install Just Cause 3 if it isn't installed yet, and press **Play**.
The app's **Play Now** button does the same.

For the best speed, plug in your Mac and turn off Low Power Mode.

### Updating from v0.5.0 or earlier

Those versions used Bridgeplay. Run the new version first, so Steam keeps the
Windows version of the game. Setup stops Steam from starting games with
Bridgeplay. The first time you play, justOnMac copies your saves and settings
from Bridgeplay's C: drive, `steamapps/compatdata/225540/pfx/drive_c`, to its
own. It doesn't delete them. If the copy replaces anything, that goes in a
`Saves backup` folder next to the game's `Saves` folder.

Bridgeplay's changes to the Steam app then aren't needed. To remove them, quit
Steam and reinstall the Steam app from
[Steam's website](https://store.steampowered.com/about/). Don't delete
`~/Library/Application Support/Steam`, because it has the game and its saves.
Then you can delete `~/Library/Application Support/bridgeplay`, the
`bridgeplay-proton-...` folder in
`~/Library/Application Support/Steam/compatibilitytools.d`, and `program/libs`.
Keep Bridgeplay's `pfx` folder until you've played and checked your saves.

## Risks

- Setup sets Steam to act like it's on Windows for all your games. Valve doesn't
  support this setting. While it's set, Mac games may not update, and Steam may
  not update itself.
- justOnMac's own Windows code is new, and has only been used with this game on
  one Mac. Some of the game may be drawn wrongly, run slowly or stop working. If
  the game gets stuck, press **Stop** in Steam and try again.
- The game's log is in Steam's
  `steamapps/compatdata/225540/justonmac-windows.log`. It doesn't include your
  sign-in details, but check it before sharing it.

## Supported Macs

| Mac | Can it run the game? |
|---|---|
| Apple Silicon, macOS 26 or later | Yes |
| Apple Silicon, macOS 12–15 | After a [free macOS update](https://support.apple.com/122867) |
| Intel | Not yet. justOnMac's Windows code has only been made to work on Apple Silicon |

### Other options

justOnMac doesn't set these up, and we haven't tested them:

- **[Boot Camp](https://support.apple.com/102622)** (many Intel Macs): runs the
  game in Windows 10, which no longer gets regular updates. Back up your Mac
  first.
- **[GeForce NOW](https://www.nvidia.com/geforce-now/):** streams your Steam
  copy. Availability varies by region, and the free plan limits session length.
- **[CrossOver](https://www.codeweavers.com/crossover)** (paid, with a free
  trial): we found no reports of this game working on Intel or macOS 15 or
  earlier.

## Files and backups

Backups are in `~/justOnMac/program/backups` (or `program/backups` if you built
it yourself). Before setup adds the Windows setting, it saves Steam's
`steam_dev.cfg` file as `steam_dev-before-windows.cfg`, which is empty if there
was no file. A `steam_dev.cfg` there is from v0.5.0 or earlier, which removed
the setting instead, so it isn't the file from before this setup.

The game's C: drive, where it keeps its settings, is
`steamapps/compatdata/225540/justonmac/drive_c` in the Steam library that has
the game. The copy of justOnMac that starts the game is in
`~/Library/Application Support/Steam/compatibilitytools.d/justonmac-proton`.

## Undo it

1. Setup changes the launch options of every Steam account on this Mac, so do
   this for each one you've used here. In Steam, open the game's
   **Properties > General**, and remove only `"...justonmac-proton/run"` from
   its launch options. Keep `%command%` and anything else. Then quit Steam and
   delete `justonmac-proton` from
   `~/Library/Application Support/Steam/compatibilitytools.d`.
2. If `program/backups/steam_dev-before-windows.cfg` exists, setup made Steam
   act like it's on Windows. To stop that, quit Steam, then remove the line
   `@sSteamCmdForcePlatformType windows` from
   `~/Library/Application Support/Steam/Steam.AppBundle/Steam/Contents/MacOS/steam_dev.cfg`,
   or delete that file if it has nothing else. Steam then removes the game,
   because it doesn't have a Mac version. If that backup doesn't exist, the
   line was there before setup, so setup didn't add it.

## Development

You need an Apple Silicon Mac with Xcode or its Command Line Tools.

```sh
tools/setup.sh      # install Rust in tools/rust
tools/check.sh      # run checks and tests (--ignored runs the internet and Steam tests)
tools/build.sh      # build the program and app in run/
tools/licenses.sh   # run after changing LICENSE or Rust
```

Merging program changes into `main` tests and publishes the next version. To
choose the version, change it in `program/Cargo.toml` and `program/Cargo.lock`,
or push a `vX.X.X` tag.

## License

[MIT](LICENSE). justOnMac includes Rust's standard library, whose notices are
in [licenses.html](program/licenses.html) and shown by `justOnMac --licenses`.
Apple's software, Steam and the game have their own licenses and aren't
included.

This unofficial project isn't affiliated with the owners of any software named
here.
