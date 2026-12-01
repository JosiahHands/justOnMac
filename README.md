# justOnMac

Sets up the Steam version of Just Cause 3 to run on an Apple Silicon Mac with
macOS 26 or later. After that, start the game with Steam's Play button or its
shortcut in `~/Applications`. On other Macs, it explains why it can't set up the
game and lists other options. See [Which Macs work](#which-macs-work).

**Status:** v0.1.0's full setup has worked on one Mac, and Steam starts the game
there. v0.3.0 does the same setup, but the window added in v0.2.0 hasn't been
used for a full setup yet.

## Which Macs work

justOnMac itself opens on any Mac with macOS 12 or later. The game depends on
Bridgeplay, which supports fewer Macs:

| Your Mac | Can justOnMac set up the game? |
|---|---|
| Apple Silicon, macOS 26 or later | **Yes** |
| Apple Silicon, macOS 12 to 15 | **After a free update to macOS 26 or later.** [Apple's list][tahoe] goes back to the first Apple Silicon Macs. |
| Intel, any macOS | **No.** Updating macOS won't help. See [Other options](#other-options). |

To check, choose **Apple menu > About This Mac**. "Chip" means Apple Silicon,
and "Processor" means Intel. You can also just run justOnMac. If your Mac isn't
supported, it says why and stops before changing Steam, the game or your
settings.

[tahoe]: https://support.apple.com/122867

### Other options

justOnMac can't set these up, and we haven't tested them. We found no reports of
this game running directly in macOS on an Intel Mac, or on macOS 15 or earlier.

- **[Boot Camp](https://support.apple.com/102622) (Intel only):** Apple's way to
  install Windows 10 on many Intel Macs from 2012 to 2020. The game then runs
  directly in Windows, if your Mac meets its
  [Windows requirements](https://store.steampowered.com/app/225540/Just_Cause_3/).
  Back up your Mac first, because this changes how its storage is divided.
  Microsoft ended regular Windows 10 support in October 2025.
- **[GeForce NOW](https://www.nvidia.com/geforce-now/):** plays your Steam copy
  on NVIDIA's servers and streams it to your Mac. The game was in its US catalog
  on November 30, 2026, but that can change and varies by region. NVIDIA says
  its [Mac app](https://www.nvidia.com/en-us/geforce-now/system-reqs/) needs
  macOS 10.15 or later. You also need an NVIDIA account and good internet. The
  free plan limits how long you can play at a time.
- **[CrossOver](https://www.codeweavers.com/crossover):** a paid app with a free
  trial that supports Intel and Apple Silicon. Its
  [reports for this game](https://www.applegamingwiki.com/wiki/Just_Cause_3) are
  from Apple Silicon Macs. The successful ones that give a version used macOS 26.
  Use the trial first.
- **[Whisky's community version](https://github.com/frankea/Whisky) (Apple
  Silicon, macOS 15 or later):** a free app that runs Windows programs. You'd
  need to install the Windows version of Steam in it.

**Why not Intel?** [Bridgeplay's team decided not to support it for now][intel].
They said it would need a second version of Wine, data for the Intel version of
Steam, and Intel Macs to test on. [DXMT][dxmt], another way to run DirectX 11
games, doesn't support Intel either. If Bridgeplay adds Intel support, justOnMac
can too.

[intel]: https://github.com/raymondchins/Bridgeplay/issues/1852
[dxmt]: https://github.com/3Shain/dxmt/issues/81

## How to use it

Let Steam finish downloading the game and anything else, and quit any games.
Read [Before you run it](#before-you-run-it), then choose one option.

### Option 1: click to install

1. **[Download justOnMac](https://github.com/JosiahHands/justOnMac/releases/latest/download/justOnMac.zip)**.
   If your browser doesn't unzip it, double-click it in your Downloads folder.
2. Double-click **justOnMac**. The first time, macOS will block it, because it
   isn't notarized by Apple. If you trust it, go to **System Settings > Privacy
   & Security**, click **Open Anyway** and confirm. On macOS 12, it's in
   **System Preferences > Security & Privacy > General**.
3. Read what it will change, then click **Agree and Set Up**.

Everything happens in one window. When it's done, click **Play Now** or
**Close**.

### Option 2: use Terminal

```bash
/bin/bash -c "$(curl -fsSL https://github.com/JosiahHands/justOnMac/releases/latest/download/install.sh)"
```

Read what it will change, then type `y` and press Return. Everything runs in the
same Terminal window, and you get your prompt back when it's done. macOS doesn't
block this version. To read [the script](program/install.sh) first, open it here
or download it with the address above.

### With either option

- **One permission:** changing Steam needs your permission. If you haven't
  already given it, the right settings page opens. Turn on Bridgeplay under
  **App Management**, and setup continues by itself.
- **Other windows:** justOnMac doesn't open Steam or the game unless you click
  **Play Now**. Bridgeplay's icon may appear in the Dock during setup. macOS may
  also show its own messages.
- **Update justOnMac:** download it again, or run the same command again. If
  everything is already set up, it changes nothing else.
- **Fix the game after a Steam update:** quit Steam, then open justOnMac or run
  the same command again. It always asks before changing Steam.

Keep the `justOnMac` folder in your home folder, because the game uses files in
it. You can delete the download.

## What it does

1. Checks that your Mac is supported, then finds the game in any Steam library.
   Before the first setup, it also checks that the game has finished
   downloading.
2. Downloads what's missing and checks it before using it:
   - [Bridgeplay](https://github.com/raymondchins/Bridgeplay) v0.7.71: checks
     its checksum, developer signature and Apple notarization.
   - Apple's Game Porting Toolkit: checks Bridgeplay's signature on the whole
     download, then Apple's signatures on its Mac files.
   - Wine: Bridgeplay downloads and checks this itself.
   - Rosetta: if it's missing, installs it with macOS's own tool.
3. Closes Steam, adds Bridgeplay to it, and sets up Wine as Steam's default way
   to run Windows games.
4. If `steam_dev.cfg` contains `@sSteamCmdForcePlatformType windows`, removes
   that line. Without Bridgeplay, Steam needs it to keep the Windows version of
   the game, so the program only removes it if the game is backed up,
   Bridgeplay is working and Steam is closed.

If setup closes Steam, it stays closed until you open it or click **Play Now**.

justOnMac doesn't change the game's files or settings. If the lighting looks
wrong, turn off global illumination in the game. If the screen is black, try
adding `/borderless /windowed` to the game's launch options in Steam. Players
reported these fixes with CrossOver; they haven't been tested with Bridgeplay.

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

Everything justOnMac downloads or saves stays in one `program/` folder, including
Apple's graphics. Both options use `~/justOnMac/program/`, so you can switch
between them. Option 2 also puts the program in `~/justOnMac`. Copies built in
the project use the project's `program/` folder. In this README, `program/`
means whichever one you're using.

This folder can't be next to the app, because macOS can run a downloaded app
from a temporary folder that can't be changed.

Bridgeplay needs the graphics in its own folder, so that folder has a link to
them. If you move `program/`, the link breaks. Only move it
[for a game on another drive](#if-the-game-is-on-another-drive).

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
  game is updated. You can delete it once the game works. It must be on the
  same drive as the game.

If Steam removes the game, you may be able to restore it without downloading it
again. This hasn't been tested. Quit Steam, then copy these from `game-<build>`
back to your Steam library:

- `Just Cause 3` goes in `steamapps/common/`
- `appmanifest_225540.acf` goes in `steamapps/`

Before you reopen Steam, make sure Bridgeplay is working or `steam_dev.cfg` has
been put back. Otherwise, Steam may remove the game again.

### If the game is on another drive

This only matters if setup stops because it can't back up the game. Use option 2
first, so the program is in `~/justOnMac`. Then move that whole folder to the
game's drive and run the `justOnMac` program inside it. From then on, use that
copy, because the download and the command use `~/justOnMac`.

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
| `program/install.sh` | The script that option 2 runs |
| `program/Info.plist` | The app's settings |
| `run/` | The built program and app (not stored in git) |
| `tests/` | Tests |
| `tools/` | Development tools; Rust is installed in `tools/rust/` (not stored in git) |

## Development

Requires an Apple Silicon Mac with Xcode or its Command Line Tools. After setup,
building doesn't need internet.

```sh
tools/setup.sh             # install Rust (first time only)
tools/check.sh             # check licenses and formatting, lint and test
tools/check.sh --ignored   # same, but run only the real download tests
tools/build.sh             # build the program, app and zip file in run/,
                           # for both Apple Silicon and Intel
tools/licenses.sh          # update the built-in licenses (see below)
```

The app and the Terminal version are the same program. It contains code for both
Apple Silicon and Intel, and macOS chooses the right one. In Finder, double-click
`run/justOnMac.app` to use the window, or `run/justOnMac` to use Terminal.

The tests never open Bridgeplay or change the real Steam. They don't cover the
window, which is in `program/code/window.rs`.

### Releases

[GitHub Actions](.github/workflows/release.yml) checks and builds the program. It
runs the finished program and app on Apple Silicon and Intel Macs, with macOS 15
and 26. Those Macs don't have Steam, so this doesn't test setup. If everything
passes, it publishes a release with `justOnMac.zip` (the app), `justOnMac` (the
Terminal version) and `install.sh`:

- **Automatically:** merging program changes into `main` publishes the next
  version, such as `v0.2.1` after `v0.2.0`. Changes to only the README or tests
  don't publish a release.
- **With a version you choose:** before merging, set a higher version for
  `just-on-mac` in both `program/Cargo.toml` and `program/Cargo.lock`. Or push a
  tag in the form `vX.X.X`:

  ```sh
  git switch main && git pull
  git tag v0.4.0 && git push origin v0.4.0
  ```

Later automatic releases continue from the highest version.

If a check fails, nothing is published. Pull requests that change the workflow
run the same checks, build and Mac tests, but never publish.

## Licenses

justOnMac is available under the [MIT License](LICENSE).

The program also contains code from these projects:

| Project | License |
|---|---|
| [ed25519-compact](https://github.com/jedisct1/rust-ed25519-compact) and [ct-codecs](https://github.com/jedisct1/rust-ct-codecs) by Frank Denis | MIT |
| [Rust's standard library](https://github.com/rust-lang/rust) | MIT or Apache 2.0, with some parts under other licenses |

All their notices are in [`program/licenses.html`](program/licenses.html) and
built into the program. To save a copy from a downloaded version, use the
command for your option:

```sh
~/Downloads/justOnMac.app/Contents/MacOS/justOnMac --licenses > licenses.html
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
