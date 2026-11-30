# justOnMac

Sets up the Steam version of Just Cause 3 on an Apple Silicon Mac with macOS 26
or later, then starts it. After that, you can start the game with justOnMac,
Steam's Play button or its shortcut in `~/Applications`.

**Status:** the program is finished, but the full setup and the game itself
haven't been tested yet.

## Use it

1. Let Steam finish downloading the game and anything else, and quit any games.
2. Double-click `run/justOnMac` in Finder.
3. Read what it will change, then type `y` and press Return.
4. If macOS needs your permission, the right settings page opens. Turn on
   Bridgeplay under **App Management**, and setup continues by itself.

It does everything else, then starts the game. Next time, double-clicking it
just starts the game. If something needs repairing, such as after a Steam
update, it asks before changing anything. macOS or Steam may also ask you for
permissions or to sign in.

## What it does

1. Finds the game in any Steam library. Before the first setup, it also checks
   that the game has finished downloading.
2. Downloads what's missing and checks it before using it:
   - [Bridgeplay](https://github.com/raymondchins/Bridgeplay) v0.7.71: checks
     its checksum, developer signature and Apple notarization.
   - Apple's Game Porting Toolkit: checks Bridgeplay's signature on the whole
     download, then Apple's signatures on its Mac files.
   - Wine: Bridgeplay downloads and checks this itself.
3. Closes Steam, adds Bridgeplay to it, and sets up Wine as Steam's default way
   to run Windows games.
4. If `steam_dev.cfg` contains `@sSteamCmdForcePlatformType windows`, removes
   that line. Without Bridgeplay, Steam needs it to keep the Windows version of
   the game, so the program only removes it if the game is backed up,
   Bridgeplay is working and Steam is closed.
5. Starts the game through Steam.

It doesn't change the game's files or settings. If the lighting looks wrong,
turn off global illumination in the game. If the screen is black, try adding
`/borderless /windowed` to the game's launch options in Steam. Players reported
these fixes with CrossOver; they haven't been tested with Bridgeplay.

## Before you run it

- **Steam:** Bridgeplay modifies and re-signs your Steam app. This replaces
  Valve's signature and removes a macOS security protection (hardened runtime).
  Valve doesn't support it, and it may break the Steam Subscriber Agreement.
  Read [what Bridgeplay changes][changes] first.
- **Apple's license:** it allows "developing, testing, or evaluating" games.
  It's unclear whether that covers playing them. Read
  [Bridgeplay's notes][license] first. After the download, Apple's license is in
  `program/libs/gptk/License.rtf`.
- **Steam updates:** a Steam update can remove Bridgeplay. Run justOnMac to put
  it back. If Steam has changed too much for v0.7.71, open
  `program/libs/Bridgeplay.app` to update Bridgeplay. Don't turn on its "Block
  Steam client updates" option, because it also blocks security fixes.

[changes]: https://github.com/raymondchins/Bridgeplay#what-bridgeplay-changes-in-steam
[license]: https://github.com/raymondchins/Bridgeplay/blob/v0.7.71/docs/GPTK-LICENSE.md

## Where files are stored

Everything justOnMac downloads or saves stays in `program/`, including Apple's
graphics. Bridgeplay needs the graphics in its own folder, so that folder has a
link to them. If you move the project, run justOnMac again to fix the link.

Some files can't be kept there:

- Bridgeplay's own data, including Wine, is in
  `~/Library/Application Support/bridgeplay` and a few other fixed places in
  your home folder. It has no setting to change this.
- Bridgeplay's changes to Steam have to be in Steam's own folders.
- The game and its Windows files stay in your Steam library.

## Backups

Before removing the Windows setting, the program saves these in
`program/backups/`:

- **`steam_dev.cfg`:** the original file.
- **`game-<build>`:** an instant copy of the game and Steam's record of it. It
  uses almost no space at first, but can grow to the size of the game as the
  game is updated. You can delete it once the game works. The project must be on
  the same drive as the game.

If Steam removes the game, you may be able to restore it without downloading it
again. This hasn't been tested. Quit Steam, then copy these from `game-<build>`
back to your Steam library:

- `Just Cause 3` goes in `steamapps/common/`
- `appmanifest_225540.acf` goes in `steamapps/`

Before you reopen Steam, make sure Bridgeplay is working or `steam_dev.cfg` has
been put back. Otherwise, Steam may remove the game again.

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
| `program/libs/rust/` | Rust libraries for checking signatures |
| `program/libs/` (everything else) | Bridgeplay and Apple's graphics (not stored in git) |
| `program/backups/`, `program/logs/` | Backups and Bridgeplay's setup messages (not stored in git) |
| `run/` | The built program (not stored in git) |
| `tests/` | Tests |
| `tools/` | Development tools; Rust is installed in `tools/rust/` (not stored in git) |

## Development

Requires an Apple Silicon Mac with Xcode or its Command Line Tools. After setup,
building doesn't need internet.

```sh
tools/setup.sh             # install Rust (first time only)
tools/check.sh             # check formatting, lint and test
tools/check.sh --ignored   # same, but run only the real download tests
tools/build.sh             # build run/justOnMac
```

The tests never open Bridgeplay or change the real Steam.
