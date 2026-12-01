mod window;

use std::env;
use std::io::{self, IsTerminal, Write};
use std::process::{self, ExitCode};

use just_on_mac::{Paths, Result, ask_for_approval, install, start_game};

/// The licenses for all the code in this program. They're built in because
/// they have to come with every copy. Created by tools/licenses.sh.
const LICENSES: &[u8] = include_bytes!("../licenses.html");

fn main() -> ExitCode {
    if env::args().nth(1).as_deref() == Some("--licenses") {
        return match io::stdout().write_all(LICENSES) {
            Ok(()) => ExitCode::SUCCESS,
            Err(_) => ExitCode::FAILURE,
        };
    }

    // The app and the Terminal version are the same program. Finder opens the
    // app without a terminal.
    let in_app = env::current_exe().is_ok_and(|exe| {
        exe.parent()
            .is_some_and(|folder| folder.ends_with("Contents/MacOS"))
    });
    if in_app && !io::stdin().is_terminal() {
        window::run(use_window);
    }
    use_terminal()
}

fn use_terminal() -> ExitCode {
    println!("justOnMac: Just Cause 3\n");

    let approve = |changes: &str| {
        let is_terminal = io::stdin().is_terminal();
        ask_for_approval(changes, is_terminal, &mut io::stdin().lock())
    };
    match Paths::for_this_mac().and_then(|paths| install(&paths, approve)) {
        Ok(()) => {
            println!("\nDone. To play, open Steam and press Play.");
            println!("The first start can take a few minutes.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("\nStopped: {error}");
            ExitCode::FAILURE
        }
    }
}

fn use_window() {
    while let Err(error) = install_in_window() {
        if !window::ask("Setup stopped", &error, "Close", "Try Again") {
            return;
        }
    }
}

fn install_in_window() -> Result<()> {
    let mut paths = Paths::for_this_mac()?;
    paths.window = Some(|message| window::show("Setting up Just Cause 3", message));
    install(&paths, |changes| {
        let text = format!(
            "Before you continue, setup will:\n\n{}\n\nThe README explains how to undo \
             this: https://github.com/JosiahHands/justOnMac#undo-it",
            // The window wraps long lines, so put each item on one line.
            changes.replace("\n  ", " ").replace("\n- ", "\n\n- ")
        );
        if !window::ask("Set up Just Cause 3?", &text, "Cancel", "Agree and Set Up") {
            process::exit(0);
        }
        Ok(())
    })?;

    let text = "To play, open Steam and press Play. The first start can take a few minutes.";
    if window::ask("Just Cause 3 is ready", text, "Close", "Play Now") {
        start_game(&paths)?;
    }
    Ok(())
}
