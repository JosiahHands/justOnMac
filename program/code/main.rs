use std::io::{self, IsTerminal, Write};
use std::process::ExitCode;

use just_on_mac::{Paths, Result, set_up, start_game};

fn main() -> ExitCode {
    println!("justOnMac: Just Cause 3\n");

    let result = Paths::for_this_mac().and_then(|paths| {
        set_up(&paths, confirm)?;
        start_game(&paths)
    });
    match result {
        Ok(()) => {
            println!("\nStarting Just Cause 3. The first start can take a few minutes.");
            println!("You can close this window.");
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("\nStopped: {error}");
            // Keeps the message on screen when opened from Finder.
            if io::stdin().is_terminal() {
                ask("\nPress Return to close.");
            }
            ExitCode::FAILURE
        }
    }
}

/// Explains what setup changes, and continues only if the user types "y".
fn confirm() -> Result<()> {
    if !io::stdin().is_terminal() {
        return Err("Setup needs your approval. Open justOnMac from Finder.".into());
    }
    println!(
        "
Before you continue, setup will:

- Close Steam. Finish any other Steam downloads and games first.
- Add Bridgeplay to your Steam app and re-sign it. This replaces Valve's
  signature and removes a macOS security protection. Valve doesn't support
  this, and it may break the Steam Subscriber Agreement.
- Download up to 610 MB, including Wine and Apple's Game Porting Toolkit.
  Apple's license allows developing, testing or evaluating games. It's
  unclear whether that covers playing them. By continuing, you accept it:
  https://github.com/raymondchins/Bridgeplay/blob/v0.7.71/docs/GPTK-LICENSE.md
- Back up the game and any Steam setting it changes, then start the game.

The README explains how to undo this.
"
    );
    match ask("Type y and press Return to continue: ").as_str() {
        "y" | "Y" => Ok(()),
        _ => Err("Nothing was changed.".into()),
    }
}

fn ask(question: &str) -> String {
    print!("{question}");
    let _ = io::stdout().flush();
    let mut answer = String::new();
    let _ = io::stdin().read_line(&mut answer);
    answer.trim().to_owned()
}
