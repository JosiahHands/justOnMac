## justOnMac v0.5.0: one program, all our own code

justOnMac is now one program, written in Rust, that contains only our own code and Rust's standard library. It no longer uses other people's libraries or runs macOS's command-line tools. It uses macOS's built-in system libraries instead.

| | v0.4.0 | v0.5.0 |
|---|---|---|
| Other people's Rust libraries | 2 (signature checking) | **0** |
| Command-line programs setup runs | 13, such as curl, ditto, codesign and open | **1**: Apple's installer, only to add Rosetta |
| Files to download | program, app and install script | **program or app** |

- **Downloads:** uses macOS's own networking, HTTPS only, and continues interrupted downloads.
- **Checks:** our own SHA-256 and Ed25519 code checks Bridgeplay and Apple's graphics, and macOS's Security library checks their signatures.
- **Unzipping:** our own zip reader gives the same files as `ditto`, refuses anything that would write outside its folder, and is faster.
- **Terminal install:** the install script is gone, so the old command no longer works. Use the new command in the README, which downloads the program and runs it.

Bridgeplay and Wine still run the game. They aren't part of justOnMac, and setup downloads them as before.
