use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use just_on_mac::{Result, game};

fn main() -> ExitCode {
    let code = match set_up() {
        Ok(()) => {
            println!("\nDone. Launch Just Cause 3 from Steam or Applications.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("\nSetup stopped: {error}");
            ExitCode::FAILURE
        }
    };

    wait_for_enter();
    code
}

fn set_up() -> Result<()> {
    just_on_mac::run(&mut io::stdout(), &game::default_steam_dir()?)
}

/// Keeps the Terminal window readable when the program is opened from Finder.
fn wait_for_enter() {
    if !io::stdin().is_terminal() {
        return;
    }
    print!("\nPress Enter to close.");
    let _ = io::stdout().flush();
    let _ = io::stdin().read_line(&mut String::new());
}
