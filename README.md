# justOnMac

Sets up the Steam version of Just Cause 3 to run on an Apple Silicon Mac,
launched from Steam's Play button or the app shortcut.

**Status:** boilerplate only. The setup steps aren't built yet, so the program
doesn't change anything on your Mac.

## Plan

1. Find the game and check that its download is finished.
2. Set up [Bridgeplay](https://github.com/raymondchins/Bridgeplay), which lets
   Mac Steam run Windows games. Bridgeplay modifies and re-signs Steam.app.
3. Apply the Just Cause 3 settings.

## Folders

| Folder | Contents |
|---|---|
| `program/code/` | Program entry point |
| `program/libs/` | Setup steps |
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
