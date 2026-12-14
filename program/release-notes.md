## justOnMac v0.5.0: one program that runs the game itself, without Bridgeplay or Wine

justOnMac is now one program, written in Rust, that runs Just Cause 3 itself. Its own code loads the Windows game and gives it the Windows parts it needs, built on macOS's own libraries. Bridgeplay, Wine and Apple's Game Porting Toolkit are no longer used or downloaded, and justOnMac uses no one else's libraries.

| | v0.4.0 | v0.5.0 |
|---|---|---|
| What runs the game | Bridgeplay, Wine and D3DMetal | **justOnMac** |
| Files setup downloads | Bridgeplay and Apple's graphics | **none** |
| Other people's code | Bridgeplay, Wine, D3DMetal and 2 Rust libraries | **none**, only macOS and Rosetta |
| Files to download | program, app and install script | **program or app** |

- **Graphics:** Direct3D 11 runs on Metal, and the game's shaders are translated to Metal's and saved, so later starts are faster.
- **Sound, controls and network:** run on CoreAudio, AppKit, GameController and macOS's networking.
- **Steam:** the game talks to Mac Steam directly. Setup makes Steam act like it's on Windows, so it can download, update and start the Windows version, and sets the game's launch options to start it with justOnMac.
- **Saves:** your progress and settings from Bridgeplay are copied over the first time the game starts. Bridgeplay's copy isn't changed.
- **Updating from v0.4.0:** see the README. Bridgeplay's changes to Steam stay until you reinstall Steam.
- **Terminal install:** the install script is gone, so the old command no longer works. Use the new command in the README, which downloads the program and runs it.

### Graphics and speed

| On highest settings, this MacBook Pro (M5 Pro) | Before | Now |
|---|---|---|
| Average fps | 48 | about 120 |
| Slowest 1% of frames | 32 fps | about 80 fps |
| Picture | 1512x982, stretched | full 3024x1964, upscaled with MetalFX |

- **Terrain no longer pops up and down.** A shader array that was read past its end now reads 0, as on Windows.
- **Sharper and truer colours:** MetalFX upscaling with light sharpening, sRGB colour, and Windows' rules for NaN and exact maths in shaders.
- **Faster:** Metal work is encoded on its own thread, pipelines are saved and warmed up in the background, and frames keep to the game's latency.
- **Sound:** no more gaps.
- **Full screen:** switching away and back with Cmd-Tab now works.
- **Fixed:**
  - clicks in a window;
  - a false LOW MEMORY warning;
  - Exit to Windows;
  - resolution changes;
  - save writes;
  - quitting from Steam now also ends the game.
- **Only tested on an M5 Pro.** Other Apple Silicon Macs should work. Intel Macs haven't been tried.
