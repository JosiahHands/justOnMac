use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use just_on_mac::{Paths, ask_for_approval, play};

fn main() -> ExitCode {
    println!("justOnMac: Just Cause 3\n");

    let approve = || ask_for_approval(io::stdin().is_terminal(), &mut io::stdin().lock());
    match Paths::for_this_mac().and_then(|paths| play(&paths, approve)) {
        Ok(()) => {
            println!("\nStarting Just Cause 3. The first start can take a few minutes.");
            println!("You can close this window.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("\nStopped: {error}");
            // Keeps the message on screen when opened from Finder.
            if io::stdin().is_terminal() {
                print!("\nPress Return to close.");
                let _ = io::stdout().flush();
                let _ = io::stdin().read_line(&mut String::new());
            }
            ExitCode::FAILURE
        }
    }
}
