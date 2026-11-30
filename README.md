# justOnMac

Sets up the Steam version of Just Cause 3 to run on an Apple Silicon Mac with
macOS 26 or later. You can then start it with Steam's Play button or its
shortcut in `~/Applications`.

**Status:** all the steps are built, but the full setup and the game itself
haven't been tested yet.

## Use it

1. Let Steam finish downloading the game and anything else.
2. Double-click `run/justOnMac` in Finder.
3. Follow Bridgeplay's Setup Assistant when it opens.
4. When justOnMac says it's done, quit Steam, open it again and press Play.

You can run it again at any time, such as after a Steam update. It skips
anything that's already done.

## What it does

1. Finds the game in any Steam library and checks that it's ready to play.
2. Downloads a fixed version of
   [Bridgeplay](https://github.com/raymondchins/Bridgeplay) and checks its
   checksum, developer signature and Apple notarization. Then it opens
   Bridgeplay's Setup Assistant and waits for you to finish. Bridgeplay updates
   itself after that.
3. Removes `@sSteamCmdForcePlatformType windows` from Steam's `steam_dev.cfg`,
   if it's there, and checks the shortcut. This has to come after Bridgeplay:
   until then, Steam needs that line to keep the Windows version of the game.

It doesn't change the game's files or settings. If the lighting looks wrong,
turn off global illumination in the game. If the screen is black, try adding
`/borderless /windowed` to the game's launch options in Steam. Players reported
these fixes with CrossOver; they haven't been tested with Bridgeplay.

## Before you run it

**Bridgeplay modifies and re-signs your Steam app.** This replaces Valve's
signature and removes a macOS security protection (hardened runtime). Valve
doesn't support it, and it may break the Steam Subscriber Agreement. Read
[what Bridgeplay changes](https://github.com/raymondchins/Bridgeplay#what-bridgeplay-changes-in-steam)
first. Leave its "Block Steam client updates" option off, because it also blocks
security fixes.

## Where files are stored

Everything justOnMac downloads or saves stays in `program/`. You can move the
whole project, but then open `program/libs/Bridgeplay.app` once so Bridgeplay
knows its new location.

Some files can't be kept there:

- Bridgeplay's own data, including Wine, is in
  `~/Library/Application Support/bridgeplay` and a few other fixed places in
  your home folder. It has no setting to change this.
- Bridgeplay's changes to Steam have to be in Steam's own folders.
- The game and its Windows files stay in your Steam library.

## Undo it

1. Quit Steam. Open `program/libs/Bridgeplay.app` and choose **Remove
   Everything** on the Status page.
2. If `program/backups/steam_dev.cfg` exists, copy it to
   `~/Library/Application Support/Steam/Steam.AppBundle/Steam/Contents/MacOS/`
   **before you open Steam**. Otherwise, Steam may remove the Windows version of
   the game.
3. Reinstall the Steam app from Valve if its signature wasn't restored. Don't
   delete `~/Library/Application Support/Steam`, because the game is in there.

## Folders

| Folder | Contents |
|---|---|
| `program/code/` | The program's code |
| `program/libs/` | Bridgeplay and any other third-party software (not stored in git) |
| `program/backups/` | Files saved before they're changed (not stored in git) |
| `run/` | The built program (not stored in git) |
| `tests/` | Tests |
| `tools/` | Development tools; Rust is installed in `tools/rust/` (not stored in git) |

## Development

Requires an Apple Silicon Mac with Xcode or its Command Line Tools.

```sh
tools/setup.sh             # install Rust (first time only)
tools/check.sh             # check formatting, lint and test
tools/check.sh --ignored   # same, but run only the Bridgeplay download test
tools/build.sh             # build run/justOnMac
```

The tests never open Bridgeplay or change the real Steam.
