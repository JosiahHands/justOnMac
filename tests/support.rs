use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::{env, fs, process};

/// A temporary home folder containing a fake Steam. Deleted when dropped.
pub struct FakeHome(PathBuf);

impl FakeHome {
    pub fn new() -> Self {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let id = NEXT.fetch_add(1, Ordering::Relaxed);
        let home = Self(env::temp_dir().join(format!("just-on-mac-{}-{id}", process::id())));
        fs::create_dir_all(home.steam().join("steamapps")).unwrap();
        home
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    pub fn steam(&self) -> PathBuf {
        self.0.join("Library/Application Support/Steam")
    }

    /// Lists extra libraries in Steam's library file.
    pub fn list_libraries(&self, libraries: &[&Path]) {
        let mut text = String::from("\"libraryfolders\"\n{\n");
        for (i, path) in libraries.iter().enumerate() {
            text += &format!("\t\"{i}\"\n\t{{\n\t\t\"path\"\t\t\"{}\"\n", path.display());
            text += "\t\t\"apps\"\n\t\t{\n\t\t}\n\t}\n";
        }
        text += "}\n";
        fs::write(self.steam().join("steamapps/libraryfolders.vdf"), text).unwrap();
    }
}

impl Drop for FakeHome {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}

pub fn manifest_path(library: &Path) -> PathBuf {
    library.join("steamapps/appmanifest_225540.acf")
}

pub fn game_dir(library: &Path) -> PathBuf {
    library.join("steamapps/common/Just Cause 3")
}

pub fn write_manifest(library: &Path, flags: u32, build_id: &str) {
    let text = format!(
        "\"AppState\"\n{{\n\t\"appid\"\t\t\"225540\"\n\t\"StateFlags\"\t\t\"{flags}\"\n\
         \t\"installdir\"\t\t\"Just Cause 3\"\n\t\"buildid\"\t\t\"{build_id}\"\n\
         \t\"InstalledDepots\"\n\t{{\n\t}}\n}}\n"
    );
    fs::create_dir_all(library.join("steamapps")).unwrap();
    fs::write(manifest_path(library), text).unwrap();
}

pub fn write_exe(library: &Path) {
    fs::create_dir_all(game_dir(library)).unwrap();
    fs::write(game_dir(library).join("JustCause3.exe"), "").unwrap();
}

pub fn install_game(library: &Path) {
    write_manifest(library, 4, "20206564");
    write_exe(library);
}
