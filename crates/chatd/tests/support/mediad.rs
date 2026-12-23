use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where `mediad` is for a test that starts the call engine: the one `TINYCLIENT_TEST_MEDIAD`
/// names, or one built here the way the test program was. Cargo is asked where it put that one,
/// so it does not matter where cargo put the test program (#1143).
pub fn path() -> PathBuf {
    let executable = std::env::current_exe().expect("test executable");
    resolve(std::env::var_os("TINYCLIENT_TEST_MEDIAD"), &executable, build)
}

fn resolve(
    prebuilt: Option<OsString>,
    executable: &Path,
    build: impl FnOnce(bool) -> Option<PathBuf>,
) -> PathBuf {
    if let Some(prebuilt) = prebuilt {
        let path = PathBuf::from(prebuilt);
        assert!(
            path.is_absolute() && path.is_file(),
            "TINYCLIENT_TEST_MEDIAD must name an existing absolute file: {}",
            path.display()
        );
        return path;
    }
    build(release_program(executable)).unwrap_or_else(|| {
        panic!(
            "cargo built mediad and named no executable for the test program {}. Set \
             TINYCLIENT_TEST_MEDIAD to one built the way the tests were.",
            executable.display()
        )
    })
}

/// Whether the test program was built for release, read from where cargo put it: under a folder
/// named `release`, the profile folder of cargo's layouts old and new. The five folders above the
/// program are looked at: `deps/`, and the `out/` of a build folder, are the deepest it lies.
fn release_program(executable: &Path) -> bool {
    executable
        .ancestors()
        .skip(1)
        .take(5)
        .any(|folder| folder.ends_with("release"))
}

/// The command that builds `mediad` the way the test program was built, and has cargo say what
/// it made: with `--message-format=json` cargo prints the path of each executable, wherever the
/// layout of the target folder puts it.
fn cargo_build(release: bool) -> Command {
    let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
    let mut command = Command::new(cargo);
    command.args(["build", "-p", "mediad", "--bin", "mediad", "--message-format=json"]);
    if release {
        command.arg("--release");
    }
    command
}

/// Builds `mediad`, and gives the executable cargo says it made.
fn build(release: bool) -> Option<PathBuf> {
    let output = cargo_build(release).output().expect("cargo runs");
    assert!(
        output.status.success(),
        "mediad builds:\n{}",
        why_it_failed(&output.stdout, &output.stderr)
    );
    executable_of(&String::from_utf8_lossy(&output.stdout))
}

/// What to say when cargo did not build `mediad`: what the compiler said, then what cargo said.
fn why_it_failed(_stdout: &[u8], stderr: &[u8]) -> String {
    String::from_utf8_lossy(stderr).into_owned()
}

/// The executable cargo names for the `bin` it built, in its JSON messages, one object a line. A
/// build script is an executable too, so only a `bin` counts.
fn executable_of(messages: &str) -> Option<PathBuf> {
    messages
        .lines()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .filter(|message| {
            message
                .pointer("/target/kind")
                .and_then(serde_json::Value::as_array)
                .is_some_and(|kinds| kinds.iter().any(|kind| kind.as_str() == Some("bin")))
        })
        .find_map(|message| {
            message
                .get("executable")
                .and_then(serde_json::Value::as_str)
                .map(PathBuf::from)
        })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prebuilt_engine_never_invokes_cargo() {
        let executable = std::env::current_exe().unwrap();
        assert_eq!(
            resolve(
                Some(executable.clone().into_os_string()),
                &executable,
                |_| panic!("must not build")
            ),
            executable
        );
    }

    /// Where cargo put a test program: in `deps/`, or in the `out/` of its build folder, where
    /// Rust 1.100 puts it (#1143).
    #[derive(Debug, Clone, Copy)]
    enum Spot {
        Deps,
        Out,
    }

    /// The path of a test program under a target folder made in a temporary directory, with
    /// nothing in it but the program's own folder, as deep as cargo puts it: a target folder that
    /// only Rust 1.100 wrote has no `deps` folder. The folder lives as long as the first thing
    /// given.
    fn program(profile: &str, spot: Spot) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("a target folder of any name").join(profile);
        let executable = match spot {
            Spot::Deps => folder.join("deps").join("test"),
            Spot::Out => folder.join("build").join("chatd").join("1a2b3c4d").join("out").join("test"),
        };
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        (dir, executable)
    }

    #[test]
    fn only_a_program_cargo_built_for_release_makes_cargo_build_a_release_engine() {
        for spot in [Spot::Deps, Spot::Out] {
            let (_dir, executable) = program("release", spot);
            let mut asked = None;
            let engine = resolve(None, &executable, |release| {
                asked = Some(release);
                Some(PathBuf::from("engine"))
            });
            assert_eq!(engine, PathBuf::from("engine"), "{spot:?}");
            assert_eq!(asked, Some(true), "a program built for release ({spot:?})");
        }
        for spot in [Spot::Deps, Spot::Out] {
            let (_dir, executable) = program("debug", spot);
            let mut asked = None;
            resolve(None, &executable, |release| {
                asked = Some(release);
                Some(PathBuf::from("engine"))
            });
            assert_eq!(asked, Some(false), "a program built for debug ({spot:?})");
        }
    }

    #[test]
    fn a_debug_program_under_a_target_folder_named_release_is_still_a_debug_program() {
        let dir = tempfile::tempdir().unwrap();
        let executable = dir.path().join("release").join("debug").join("deps").join("test");
        std::fs::create_dir_all(executable.parent().unwrap()).unwrap();
        let mut asked = None;
        resolve(None, &executable, |release| {
            asked = Some(release);
            Some(PathBuf::from("engine"))
        });
        assert_eq!(
            asked,
            Some(false),
            "the folder named release is the target folder here, not the profile"
        );
    }

    #[test]
    fn cargo_is_asked_where_the_engine_is_and_told_to_build_it_as_the_tests_were() {
        let said = |release: bool| {
            cargo_build(release)
                .get_args()
                .map(|arg| arg.to_string_lossy().into_owned())
                .collect::<Vec<_>>()
        };
        assert!(said(false).contains(&"--message-format=json".to_owned()), "cargo says what it built");
        assert!(!said(false).contains(&"--release".to_owned()), "a debug build");
        assert!(said(true).contains(&"--release".to_owned()), "a release build");
    }

    #[test]
    fn the_engine_is_the_executable_cargo_names_for_the_binary_and_not_for_a_build_script() {
        // What cargo prints with `--message-format=json`: one JSON object a line. The compiler's
        // words about the binary come first and name no executable; a library names none either;
        // a build script names its own.
        let messages = concat!(
            r#"{"reason":"compiler-message","package_id":"mediad","target":{"kind":["bin"],"name":"mediad"},"message":{"rendered":"warning: unused variable: `x`\n"}}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"chatd","target":{"kind":["lib"]},"executable":null}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"ring","target":{"kind":["custom-build"]},"executable":"/t/debug/build/ring-1/build-script-build"}"#,
            "\n",
            r#"{"reason":"compiler-artifact","package_id":"mediad","target":{"kind":["bin"],"name":"mediad"},"profile":{"test":false},"executable":"D:\\t\\debug\\mediad.exe"}"#,
            "\n",
            r#"{"reason":"build-finished","success":true}"#,
            "\n",
        );
        assert_eq!(
            executable_of(messages),
            Some(PathBuf::from(r"D:\t\debug\mediad.exe")),
            "the binary, with its path as JSON wrote it"
        );
        assert!(executable_of(r#"{"reason":"build-finished","success":true}"#).is_none());
    }

    #[test]
    fn a_failed_build_says_what_the_compiler_said() {
        // With `--message-format=json` the compiler's words are objects on stdout; stderr has
        // cargo's summary only.
        let said = why_it_failed(
            concat!(
                r#"{"reason":"compiler-message","package_id":"mediad","target":{"kind":["bin"],"name":"mediad"},"message":{"rendered":"error[E0433]: failed to resolve: use of undeclared crate or module `nope`\n"}}"#,
                "\n",
                r#"{"reason":"build-finished","success":false}"#,
                "\n",
            )
            .as_bytes(),
            b"error: could not compile `mediad` (bin \"mediad\") due to 1 previous error\n",
        );
        assert!(
            said.contains("error[E0433]: failed to resolve"),
            "the compiler's words are in it:\n{said}"
        );
        assert!(said.contains("could not compile `mediad`"), "and cargo's:\n{said}");
    }

    #[test]
    #[should_panic(expected = "TINYCLIENT_TEST_MEDIAD")]
    fn an_engine_cargo_did_not_name_fails_and_says_how_to_name_one() {
        resolve(None, Path::new("/nowhere/test"), |_| None);
    }

    #[test]
    #[should_panic(expected = "must name an existing absolute file")]
    fn missing_prebuilt_engine_fails_instead_of_building() {
        resolve(
            Some(
                std::env::current_dir()
                    .unwrap()
                    .join("does-not-exist/mediad")
                    .into_os_string(),
            ),
            Path::new(""),
            |_| panic!("must not build"),
        );
    }

    #[test]
    #[ignore = "builds mediad with cargo: run it by hand, with TINYCLIENT_TEST_MEDIAD unset"]
    fn cargo_builds_the_engine_and_names_it() {
        let engine = build(false).expect("cargo names the engine it built");
        assert!(engine.is_file(), "{}", engine.display());
    }
}
