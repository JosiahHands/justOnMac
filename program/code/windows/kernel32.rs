//! Placeholder: kernel32, ntdll and advapi32. See mod.rs for the shared
//! contract.

use std::path::PathBuf;

use super::Export;

pub fn exports() -> Vec<Export> {
    Vec::new()
}

/// The Mac path for a Windows path, such as `C:\Users\...`.
pub fn mac_path(windows: &str) -> PathBuf {
    let _ = windows;
    todo!()
}

/// The Windows path for a Mac path.
pub fn windows_path(mac: &std::path::Path) -> String {
    let _ = mac;
    todo!()
}

/// Kernel object handles shared by every DLL.
pub mod handles {}
