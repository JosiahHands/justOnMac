//! Placeholder: loads the game's .exe and .dll files and starts it. See
//! mod.rs for the shared contract.

use super::{Drives, Export};

pub fn exports() -> Vec<Export> {
    Vec::new()
}

pub fn drives() -> &'static Drives {
    todo!()
}

pub fn logging() -> bool {
    false
}

pub fn write_log(line: &str) {
    let _ = line;
}

pub fn last_error() -> u32 {
    0
}

pub fn set_last_error(code: u32) {
    let _ = code;
}
