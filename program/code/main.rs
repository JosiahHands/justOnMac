mod window;

use std::env;
use std::ffi::{OsStr, OsString};
use std::io::{self, IsTerminal, Write};
use std::process::{self, ExitCode};

use just_on_mac::{
    Paths, Result, ask_for_approval, check_mac, install, launcher, mac, ready_message, start_game,
};

/// The licenses for all the code in this program. They're built in because
/// they have to come with every copy. Created by tools/licenses.sh.
const LICENSES: &[u8] = include_bytes!("../licenses.html");

fn main() -> ExitCode {
    // The Intel copy that runs a Windows program, which the launcher starts.
    if env::args_os().nth(1).as_deref() == Some(OsStr::new("--windows")) {
        let args: Vec<OsString> = env::args_os().skip(2).collect();
        // SAFETY: this is the first thing it does, so there are no other
        // threads yet.
        return match unsafe { launcher::run_windows_program(&args) } {
            Ok(code) => process::exit(code),
            Err(error) => {
                eprintln!("justOnMac: {error}");
                ExitCode::FAILURE
            }
        };
    }
    // Steam starts the game with a copy of this program.
    if let Some(tool) = env::current_exe()
        .ok()
        .and_then(|exe| launcher::tool_folder(&exe))
    {
        return match launcher::main(&tool) {
            Ok(code) => process::exit(code),
            Err(error) => {
                eprintln!("justOnMac: {error}");
                ExitCode::FAILURE
            }
        };
    }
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
            println!("\nDone. {}", ready_message(mac::low_power_mode()));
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
    if let Err(reason) = check_mac(&paths) {
        // Trying again won't help, so this only has a Close button.
        window::tell("This Mac isn't supported", &one_line_each(&reason), "Close");
        return Ok(());
    }
    paths.window = Some(|message| window::show("Setting up Just Cause 3", message));
    install(&paths, |changes| {
        let text = format!(
            "Before you continue, setup will:\n\n{}\n\nThe README explains how to undo \
             this: https://github.com/JosiahHands/justOnMac#undo-it",
            one_line_each(changes)
        );
        if !window::ask("Set up Just Cause 3?", &text, "Cancel", "Agree and Set Up") {
            process::exit(0);
        }
        Ok(())
    })?;

    let text = ready_message(mac::low_power_mode());
    if window::ask("Just Cause 3 is ready", &text, "Close", "Play Now") {
        start_game(&paths)?;
    }
    Ok(())
}

/// Removes Terminal's line breaks, because the window wraps long lines itself.
/// Keeps each paragraph and list item separate, with space between them.
fn one_line_each(text: &str) -> String {
    text.replace("\n- ", "\n\n- ")
        .split("\n\n")
        .map(|part| part.split_whitespace().collect::<Vec<_>>().join(" "))
        .collect::<Vec<_>>()
        .join("\n\n")
}
