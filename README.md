# justOnMac

Sets up the Steam version of Just Cause 3 on an Apple Silicon Mac with macOS 26
or later, then starts it. After that, you can start the game with justOnMac,
Steam's Play button or its shortcut in `~/Applications`.

**Status:** v0.1.0. The program is finished, but the full setup and the game
itself haven't been tested yet.

## How to use it

1. Let Steam finish downloading the game and anything else, and quit any games.
2. [Download justOnMac](#download), then double-click it in Finder.
3. Read what it will change, then type `y` and press Return.
4. If macOS needs your permission, the right settings page opens. Turn on
   Bridgeplay under **App Management**, and setup continues by itself.

It does everything else, then starts the game. From then on, press **Play** in
Steam. If a Steam update removes Bridgeplay, quit Steam and double-click
justOnMac to put it back. It asks before changing anything. macOS or Steam may
also ask you for permissions or to sign in.

Read [Before you run it](#before-you-run-it) first.

### Download

**With Terminal (easiest):** this command downloads the latest version to a
`justOnMac` folder in your home folder, makes it ready to open, and shows it in
Finder:

```bash
mkdir -p ~/justOnMac && curl -fL https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac -o ~/justOnMac/justOnMac.new && chmod +x ~/justOnMac/justOnMac.new && mv -f ~/justOnMac/justOnMac.new ~/justOnMac/justOnMac && open ~/justOnMac
```

Run it again to update justOnMac. It keeps your other files.

**With your browser:**
**[Download the latest justOnMac](https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac)**.
Browsers don't make downloaded programs ready to open, so when it's in your
Downloads folder, run this:

```bash
mkdir -p ~/justOnMac && mv ~/Downloads/justOnMac ~/justOnMac/ && chmod +x ~/justOnMac/justOnMac && open ~/justOnMac
```

The program isn't notarized by Apple, so macOS may block the browser version
the first time. If you trust it, go to **System Settings > Privacy & Security**
and click **Open Anyway**.

Keep the `justOnMac` folder, because the game uses files in it. If you move it,
quit Steam and run justOnMac again.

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
graphics. A downloaded copy creates this folder next to itself. In the project,
it's the `program/` folder next to `run/`. The paths below are the same for both.

Bridgeplay needs the graphics in its own folder, so that folder has a link to
them. If you move justOnMac or the project, run justOnMac again to fix the link.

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
  game is updated. You can delete it once the game works. justOnMac must be on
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
tools/check.sh             # check licenses and formatting, lint and test
tools/check.sh --ignored   # same, but run only the real download tests
tools/build.sh             # build run/justOnMac
tools/licenses.sh          # update the built-in licenses (see below)
```

The tests never open Bridgeplay or change the real Steam.

### Releases

[GitHub Actions](.github/workflows/release.yml) checks and builds the program,
then publishes the `justOnMac` binary as a release:

- **Automatically:** merging program changes into `main` publishes the next
  version. The first is `v0.1.0`, then `v0.1.1`, and so on. Changes to only the
  README or tests don't publish a release.
- **With a version you choose:** push a tag in the form `vX.X.X`. Later automatic
  releases continue from the highest version.

  ```sh
  git switch main && git pull
  git tag v0.2.0 && git push origin v0.2.0
  ```

If a check fails, nothing is published. Pull requests that change the workflow
run the same checks and build, but never publish. The release tag is the
version, so you don't need to change the one in `Cargo.toml`.

## Licenses

justOnMac is available under the [MIT License](LICENSE).

The program also contains code from these projects:

| Project | License |
|---|---|
| [ed25519-compact](https://github.com/jedisct1/rust-ed25519-compact) and [ct-codecs](https://github.com/jedisct1/rust-ct-codecs) by Frank Denis | MIT |
| [Rust's standard library](https://github.com/rust-lang/rust) | MIT or Apache 2.0, with some parts under other licenses |

All their notices are in [`program/licenses.html`](program/licenses.html) and
built into the program. To save a copy from a downloaded version:

```sh
~/justOnMac/justOnMac --licenses > licenses.html
```

After changing `LICENSE`, Rust or a library, run `tools/licenses.sh`. The checks
fail if this file is out of date.

This repository and its releases don't include the software below. justOnMac or
Bridgeplay downloads it to your Mac, or you already have it. The MIT License
doesn't cover it:

- **[Bridgeplay](https://github.com/raymondchins/Bridgeplay):** GPL-3.0, with
  [parts under other licenses](https://github.com/raymondchins/Bridgeplay/blob/v0.7.71/NOTICE).
- **Wine:** LGPL-2.1 or later. Bridgeplay's version also includes parts under
  other licenses.
- **Apple's Game Porting Toolkit and Rosetta:** Apple's licenses. See
  [Before you run it](#before-you-run-it).
- **Steam and Just Cause 3:** their owners' terms. You need your own copy of the
  game.

This is an unofficial project. It isn't affiliated with or endorsed by Apple,
Valve, Bridgeplay, CodeWeavers, or the makers or publisher of Just Cause 3.
Their names and trademarks belong to them.
