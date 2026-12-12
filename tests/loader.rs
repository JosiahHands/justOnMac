//! Tests for running Windows programs without Wine: the launcher option that
//! chooses it, and the loader in program/code/windows/loader.rs.
//!
//! The loader tests run Windows programs from tests/windows/, which are
//! built here with Rust's Windows target and its own linker, so they don't
//! need Windows or its SDK. They only use the functions the loader itself
//! provides. The loader is Intel code, so those tests only run with
//! `--target x86_64-apple-darwin`, which Rosetta runs on Apple Silicon.

use std::collections::BTreeMap;
use std::ffi::OsString;
use std::path::{Path, PathBuf};

use just_on_mac::launcher::{WithoutWine, steam_library, without_wine};

fn steam_env(extra: &[(&str, &str)]) -> BTreeMap<OsString, OsString> {
    let mut env = BTreeMap::new();
    for (name, value) in [
        ("STEAM_COMPAT_APP_ID", "225540"),
        ("STEAM_COMPAT_DATA_PATH", "/steam/compatdata/225540"),
    ]
    .iter()
    .chain(extra)
    {
        env.insert(name.into(), value.into());
    }
    env
}

fn args(items: &[&str]) -> Vec<OsString> {
    items.iter().map(OsString::from).collect()
}

const GAME: &str = "/lib/steamapps/common/Just Cause 3/JustCause3.exe";

#[test]
fn bridgeplay_runs_the_game_unless_the_launch_option_is_set() {
    let tool = Path::new("/tool");
    let start = args(&["waitforexitandrun", GAME]);
    assert_eq!(without_wine(tool, &start, &steam_env(&[])), None);
    let off = steam_env(&[("JUSTONMAC_WITHOUT_WINE", "0")]);
    assert_eq!(without_wine(tool, &start, &off), None);
    // Only for this game.
    let mut other = steam_env(&[("JUSTONMAC_WITHOUT_WINE", "1")]);
    other.insert("STEAM_COMPAT_APP_ID".into(), "10".into());
    assert_eq!(without_wine(tool, &start, &other), None);
}

#[test]
fn the_launch_option_runs_the_game_without_wine() {
    let tool = Path::new("/tool");
    let env = steam_env(&[("JUSTONMAC_WITHOUT_WINE", "1")]);
    let start = args(&["waitforexitandrun", GAME, "-windowed"]);
    assert_eq!(
        without_wine(tool, &start, &env),
        Some(WithoutWine::Start {
            program: GAME.into(),
            args: args(&["-windowed"]),
            drive_c: "/steam/compatdata/225540/justonmac/drive_c".into(),
            log: "/steam/compatdata/225540/justonmac-windows.log".into(),
        })
    );
    // Steam's install check has nothing to do.
    let check = args(&[
        "run",
        "/steam/legacycompat/iscriptevaluator.exe",
        "--get-current-step",
    ]);
    assert_eq!(
        without_wine(tool, &check, &env),
        Some(WithoutWine::SkipInstalls)
    );
    // Other requests, such as for paths, still go to Bridgeplay.
    let path = args(&["getcompatpath", GAME]);
    assert_eq!(without_wine(tool, &path, &env), None);
}

#[test]
fn the_steam_library_is_the_games_s_drive() {
    assert_eq!(steam_library(Path::new(GAME)), PathBuf::from("/lib"));
    assert_eq!(
        steam_library(Path::new("/games/x.exe")),
        PathBuf::from("/games")
    );
}

#[cfg(target_arch = "x86_64")]
mod loader {
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::sync::OnceLock;
    use std::{env, fs, mem};

    use just_on_mac::windows::{Drives, loader};

    const TARGET: &str = "x86_64-pc-windows-msvc";

    /// Builds the Windows test programs once, and returns their folder.
    fn programs() -> &'static Path {
        static FOLDER: OnceLock<PathBuf> = OnceLock::new();
        FOLDER.get_or_init(|| {
            let folder = Path::new(env!("CARGO_TARGET_TMPDIR")).join("windows-programs");
            fs::create_dir_all(folder.join("c")).unwrap();
            let sources = Path::new(env!("CARGO_MANIFEST_DIR")).join("../tests/windows");
            // Cargo says where it is, and rustc is next to it.
            let rustc = env::var_os("CARGO")
                .map(PathBuf::from)
                .and_then(|cargo| Some(cargo.parent()?.join("rustc")))
                .filter(|rustc| rustc.exists())
                .unwrap_or_else(|| "rustc".into());
            let installed = Command::new(&rustc)
                .args(["--print", "target-libdir", "--target", TARGET])
                .output()
                .ok()
                .map(|output| PathBuf::from(String::from_utf8_lossy(&output.stdout).trim()))
                .is_some_and(|libraries| {
                    libraries.join("libcore.rlib").exists() || has_core(&libraries)
                });
            assert!(
                installed,
                "Rust's {TARGET} target is missing. Run tools/setup.sh."
            );
            let build = |source: &str, output: &str, extra: &[&str]| {
                let result = Command::new(&rustc)
                    .args(["--edition", "2024", "--target", TARGET])
                    .args([
                        "-C",
                        "panic=abort",
                        "-C",
                        "opt-level=1",
                        "-C",
                        "debuginfo=0",
                    ])
                    .args(["-C", "linker=rust-lld", "-C", "link-arg=/nodefaultlib"])
                    .args(["-C", "link-arg=/debug:none"])
                    .args(extra)
                    .arg("-o")
                    .arg(folder.join(output))
                    .arg(sources.join(source))
                    .output()
                    .unwrap();
                assert!(
                    result.status.success(),
                    "building {source} failed:\n{}",
                    String::from_utf8_lossy(&result.stderr)
                );
            };
            // The DLL asks for the programs' address, so the loader moves it.
            build(
                "helper.rs",
                "helper.dll",
                &[
                    "--crate-type=cdylib",
                    "-Clink-arg=/entry:DllMain",
                    "-Clink-arg=/base:0x140000000",
                    "-Clink-arg=/export:helper_forwarded=kernel32.GetLastError",
                ],
            );
            for program in ["basics", "exceptions"] {
                build(
                    &format!("{program}.rs"),
                    &format!("{program}.exe"),
                    &[
                        "--crate-type=bin",
                        "-Clink-arg=/entry:start",
                        "-Clink-arg=/subsystem:console",
                    ],
                );
            }
            folder
        })
    }

    fn has_core(libraries: &Path) -> bool {
        fs::read_dir(libraries).is_ok_and(|files| {
            files
                .filter_map(|file| file.ok())
                .any(|file| file.file_name().to_string_lossy().starts_with("libcore-"))
        })
    }

    /// Runs a test program with the loader, with `mode` as its argument.
    fn run(program: &str, mode: &str) -> Output {
        let folder = programs();
        Command::new(env!("CARGO_BIN_EXE_just-on-mac"))
            .arg("--windows")
            .arg(folder.join(program))
            .arg(mode)
            .env("JUSTONMAC_DRIVE_C", folder.join("c"))
            .env_remove("JUSTONMAC_LOG")
            .output()
            .unwrap()
    }

    fn assert_exits(output: &Output, code: i32) {
        assert_eq!(
            output.status.code(),
            Some(code),
            "stderr: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }

    fn stderr(output: &Output) -> String {
        String::from_utf8_lossy(&output.stderr).into_owned()
    }

    #[test]
    fn programs_get_their_windows_environment_and_dlls() {
        // The program checks its TEB, PEB, module lists, TLS, FLS, its moved
        // DLL and a forwarded export, and exits with the first that's wrong.
        assert_exits(&run("basics.exe", "basics"), 0);
    }

    #[test]
    fn a_program_ends_with_its_exit_code() {
        assert_exits(&run("basics.exe", "return"), 42);
        assert_exits(&run("basics.exe", "exit-thread"), 43);
    }

    #[test]
    fn a_missing_function_stops_the_program_and_says_what_it_was() {
        let output = run("basics.exe", "missing");
        assert_exits(&output, loader::MISSING_EXIT_CODE);
        assert!(stderr(&output).contains("missing kernel32.dll!JustOnMacMissingFunction"));
        let output = run("basics.exe", "missing-dll");
        assert_exits(&output, loader::MISSING_EXIT_CODE);
        assert!(
            stderr(&output).contains("missing justonmac_no_such_dll.dll!FromADllThatIsntThere")
        );
    }

    #[test]
    fn exceptions_reach_the_programs_handlers() {
        // RaiseException, crashes, frame and vectored handlers, unwinding
        // and stack walks. The program exits with the first check that fails.
        assert_exits(&run("exceptions.exe", "seh"), 0);
    }

    #[test]
    fn the_unhandled_exception_filter_gets_the_last_chance() {
        // The filter ends the program with 77 when it sees the exception.
        assert_exits(&run("exceptions.exe", "unhandled"), 77);
        // Or it continues after RaiseException, and the program exits with 78.
        assert_exits(&run("exceptions.exe", "unhandled-continue"), 78);
    }

    #[test]
    fn an_unhandled_crash_says_where_it_was() {
        let output = run("exceptions.exe", "crash");
        // Windows' exit code is the exception's, 0xc0000005, which macOS
        // shortens to its last byte.
        assert_exits(&output, 5);
        let text = stderr(&output);
        assert!(text.contains("access violation reading 0x8"), "{text}");
        assert!(text.contains("at exceptions.exe+0x"), "{text}");
    }

    type ThreadFunction = unsafe extern "win64" fn(usize) -> u32;

    #[test]
    fn dlls_and_threads_work_in_this_process() {
        let folder = programs();
        loader::start(Drives {
            c: folder.join("c"),
            s: folder.to_path_buf(),
        });
        // This thread now has a Windows environment too.
        let id = loader::thread_id();
        assert_ne!(id, 0);
        assert_eq!(loader::thread_id(), id);
        loader::set_last_error(17);
        assert_eq!(loader::last_error(), 17);

        let helper = loader::load_library("S:\\helper.dll").expect("helper.dll loads");
        assert_eq!(loader::module_handle(Some("HELPER.DLL")), Some(helper));
        assert_eq!(loader::load_library("helper"), Some(helper));
        assert_eq!(
            loader::module_path(helper).map(|path| fs::canonicalize(path).unwrap()),
            Some(fs::canonicalize(folder.join("helper.dll")).unwrap())
        );
        let get =
            |name: &str| loader::proc_address(helper, name).unwrap_or_else(|| panic!("{name}"));
        // SAFETY: these are the helper's functions, with these types.
        unsafe {
            let add: unsafe extern "win64" fn(u64, u64) -> u64 = mem::transmute(get("helper_add"));
            assert_eq!(add(2, 3), 108);
        }
        assert_eq!(loader::proc_address(helper, "#1"), Some(get("DllMain")));
        assert_eq!(loader::proc_address(helper, "no_such_function"), None);
        let kernel32 = loader::module_handle(Some("kernel32.dll")).expect("kernel32 is loaded");
        assert!(loader::proc_address(kernel32, "TlsAlloc").is_some());
        // A forwarded export leads to the function it names.
        assert_eq!(
            loader::proc_address(helper, "helper_forwarded"),
            loader::proc_address(kernel32, "GetLastError")
        );

        // SAFETY: these are the helper's thread functions, with these types.
        let call = |name: &str| unsafe { mem::transmute::<usize, ThreadFunction>(get(name)) };
        // SAFETY: helper_prepare takes no arguments.
        unsafe { call("helper_prepare")(0) };
        let thread = |name: &str, parameter: usize| {
            loader::new_thread(get(name), parameter, 0).expect("the thread starts")
        };
        // Two threads at once, which each check their own TEB, TLS and FLS.
        let (first_id, first) = thread("helper_thread", 11);
        let (second_id, second) = thread("helper_thread", 22);
        assert_ne!(first_id, second_id);
        assert_eq!(first.join().unwrap(), 0);
        assert_eq!(second.join().unwrap(), 0);
        // FLS callbacks run when a thread ends.
        // SAFETY: it takes no arguments.
        assert_eq!(unsafe { call("helper_fls_freed")(0) }, 33);
        let (id, handle) = thread("helper_thread_id", 0);
        assert_eq!(handle.join().unwrap(), id);
        assert_eq!(thread("helper_exit_thread", 5).1.join().unwrap(), 6);
        assert_eq!(thread("helper_crash_and_continue", 0).1.join().unwrap(), 77);

        // The DLL heard about each thread starting and ending.
        let event = |index: usize| -> u32 {
            // SAFETY: helper_event takes an index.
            unsafe { call("helper_event")(index) }
        };
        // SAFETY: it takes no arguments.
        let count = unsafe { call("helper_event_count")(0) } as usize;
        let events: Vec<u32> = (0..count).map(event).collect();
        assert_eq!(&events[..2], &[101, 1]);
        assert_eq!(events.iter().filter(|&&event| event == 2).count(), 5);
        assert_eq!(events.iter().filter(|&&event| event == 3).count(), 5);

        // Loaded twice, so it needs freeing twice.
        assert!(loader::free_library(helper));
        assert_eq!(loader::module_handle(Some("helper.dll")), Some(helper));
        assert!(loader::free_library(helper));
        assert_eq!(loader::module_handle(Some("helper.dll")), None);
        assert!(!loader::free_library(helper));
    }
}
