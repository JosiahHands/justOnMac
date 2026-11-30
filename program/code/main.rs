use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use just_on_mac::{Paths, set_up};

fn main() -> ExitCode {
    println!("justOnMac: Just Cause 3 setup\n");

    let code = match Paths::for_this_mac().and_then(|paths| set_up(&paths)) {
        Ok(()) => {
            println!("\nDone. Quit Steam if it's open, then open it again and press Play.");
            println!("If the lighting looks wrong, turn off global illumination in the game.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("\nSetup stopped: {error}");
            ExitCode::FAILURE
        }
    };

    // Keeps the Terminal window readable when the program is opened from Finder.
    if io::stdin().is_terminal() {
        print!("\nPress Enter to close.");
        let _ = io::stdout().flush();
        let _ = io::stdin().read_line(&mut String::new());
    }
    code
}
