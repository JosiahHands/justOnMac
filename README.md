# justOnMac

Sets up the Steam version of Just Cause 3 to run on an Apple Silicon Mac,
launched from Steam's Play button or the app shortcut.

**Status:** step 1 works. Steps 2 and 3 aren't built yet, so the program only
reads Steam's files and doesn't change anything on your Mac.

## Plan

1. Find the game in any Steam library, check that its download is finished and
   show its version (Steam's build number).
2. Set up [Bridgeplay](https://github.com/raymondchins/Bridgeplay), which lets
   Mac Steam run Windows games. Bridgeplay modifies and re-signs Steam.app.
3. Apply the Just Cause 3 settings.

## Folders

| Folder | Contents |
|---|---|
| `program/code/` | The program's code |
| `program/libs/` | Third-party libraries (none so far) |
| `run/` | The built program (not stored in git) |
| `tests/` | Tests |
| `tools/` | Development tools; Rust is installed in `tools/rust/` (not stored in git) |

## Development

Requires an Apple Silicon Mac with Xcode or its Command Line Tools.

```sh
tools/setup.sh   # install Rust (first time only)
tools/check.sh   # check formatting, lint and test
tools/build.sh   # build run/justOnMac
```

Then double-click `run/justOnMac` in Finder.
