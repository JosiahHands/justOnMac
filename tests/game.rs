use std::fs;

use just_on_mac::Error;
use just_on_mac::game::{self, Game};

use crate::support::{FakeHome, game_dir, install_game, manifest_path, write_exe, write_manifest};

#[test]
fn finds_the_game_and_its_version() {
    let home = FakeHome::new();
    install_game(&home.steam());

    let expected = Game {
        install_dir: game_dir(&home.steam()),
        build_id: "20206564".into(),
    };
    assert_eq!(game::find(&home.steam()).unwrap(), expected);
}

#[test]
fn finds_the_game_in_another_library() {
    let home = FakeHome::new();
    let other = home.path().join("Other Drive");
    let unplugged = home.path().join("Unplugged Drive");
    home.list_libraries(&[&home.steam(), &unplugged, &other]);
    install_game(&other);

    let game = game::find(&home.steam()).unwrap();
    assert_eq!(game.install_dir, game_dir(&other));
}

#[test]
fn a_problem_in_one_library_does_not_hide_a_ready_copy() {
    let home = FakeHome::new();
    let other = home.path().join("Other Drive");
    home.list_libraries(&[&home.steam(), &other]);
    write_manifest(&home.steam(), 1042, "0");
    install_game(&other);

    let game = game::find(&home.steam()).unwrap();
    assert_eq!(game.install_dir, game_dir(&other));
}

#[test]
fn accepts_only_finished_installs() {
    let home = FakeHome::new();
    write_exe(&home.steam());

    // Installed, alone or with an optional update or the game running.
    for flags in [4, 4 | 16, 4 | 64] {
        write_manifest(&home.steam(), flags, "20206564");
        assert!(game::find(&home.steam()).is_ok(), "flags {flags}");
    }

    // 1042 is what Steam saved during a real first download. The rest are not
    // installed, need an update, have a problem, or include an unknown flag.
    for flags in [
        0,
        2,
        16,
        1042,
        4 | 2,
        4 | 32,
        4 | 128,
        4 | 1024,
        4 | 1 << 30,
    ] {
        write_manifest(&home.steam(), flags, "20206564");
        let result = game::find(&home.steam());
        assert!(
            matches!(result, Err(Error::GameNotReady)),
            "flags {flags}: {result:?}"
        );
    }
}

#[test]
fn rejects_an_install_without_a_build_number() {
    let home = FakeHome::new();
    write_manifest(&home.steam(), 4, "0");
    write_exe(&home.steam());

    let result = game::find(&home.steam());
    assert!(matches!(result, Err(Error::GameNotReady)), "{result:?}");
}

#[test]
fn reports_a_missing_game_file() {
    let home = FakeHome::new();
    write_manifest(&home.steam(), 4, "20206564");

    match game::find(&home.steam()) {
        Err(Error::GameFileMissing(path)) => {
            assert_eq!(path, game_dir(&home.steam()).join("JustCause3.exe"));
        }
        other => panic!("{other:?}"),
    }
}

#[test]
fn reports_when_steam_or_the_game_is_missing() {
    let home = FakeHome::new();

    let result = game::find(&home.steam());
    assert!(matches!(result, Err(Error::GameNotFound)), "{result:?}");

    let result = game::find(&home.path().join("No Steam"));
    assert!(matches!(result, Err(Error::SteamNotFound(_))), "{result:?}");
}

#[test]
fn reports_which_steam_file_is_damaged() {
    let home = FakeHome::new();
    let manifest = manifest_path(&home.steam());

    for text in [
        "",
        "\"AppState\" {",
        "\"AppState\" { }",
        "\"AppState\" { \"StateFlags\" \"abc\" \"buildid\" \"1\" }",
    ] {
        fs::write(&manifest, text).unwrap();
        match game::find(&home.steam()) {
            Err(Error::BadSteamFile { path, .. }) => assert_eq!(path, manifest),
            other => panic!("{text:?}: {other:?}"),
        }
    }
}
