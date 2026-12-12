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

// What the other files use from the loader. The loader also exports these
// Windows functions itself, so nobody else should: GetLastError,
// SetLastError, the Tls*/Fls* functions, RaiseException, the Rtl*
// unwinding and exception functions, SetUnhandledExceptionFilter,
// AddVectoredExceptionHandler, ExitProcess and ExitThread.

/// Starts a Windows thread at `start(parameter)` with its own Windows thread
/// environment, like `CreateThread`. Returns its thread ID and the macOS
/// thread. `stack_size` 0 means the default.
pub fn new_thread(
    start: usize,
    parameter: usize,
    stack_size: usize,
) -> std::io::Result<(u32, std::thread::JoinHandle<u32>)> {
    let _ = (start, parameter, stack_size);
    todo!()
}

/// The ID of the Windows thread this runs on.
pub fn thread_id() -> u32 {
    todo!()
}

/// Loads a DLL, such as "fmod_studio_F.dll", from the game's folder or ours.
/// Returns its base address, which is also its module handle.
pub fn load_library(name: &str) -> Option<usize> {
    let _ = name;
    todo!()
}

/// A loaded module's handle. `None` means the game's .exe.
pub fn module_handle(name: Option<&str>) -> Option<usize> {
    let _ = name;
    todo!()
}

/// A function or data that a loaded module exports, by name or "#ordinal".
pub fn proc_address(module: usize, name: &str) -> Option<usize> {
    let _ = (module, name);
    todo!()
}

/// The Mac path of a loaded module's file.
pub fn module_path(module: usize) -> Option<std::path::PathBuf> {
    let _ = module;
    todo!()
}

/// Frees a module loaded with `load_library`.
pub fn free_library(module: usize) -> bool {
    let _ = module;
    todo!()
}
