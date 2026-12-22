use std::path::{Path, PathBuf};

pub fn path() -> PathBuf {
    let executable = std::env::current_exe().expect("test executable");
    resolve(
        std::env::var_os("TINYCLIENT_TEST_MEDIAD"),
        executable.clone(),
        || {
            let cargo = std::env::var_os("CARGO").unwrap_or_else(|| "cargo".into());
            let mut command = std::process::Command::new(cargo);
            command.args(["build", "-p", "mediad", "--bin", "mediad"]);
            if release_profile(&executable) {
                command.arg("--release");
            }
            assert!(
                command.status().expect("cargo runs").success(),
                "mediad builds"
            );
        },
    )
}

/// The folder cargo built the test program in, `<target>/<profile>`: the first folder up from
/// the program that holds a `deps` folder. How deep the program sits does not matter, so it is
/// found in `deps/` and in the `out/` of its build folder alike, where Rust 1.100.1 puts a test
/// program (#1143).
fn profile_of(executable: &Path) -> Option<&Path> {
    executable
        .ancestors()
        .skip(1)
        .find(|folder| folder.join("deps").is_dir())
}

/// Whether the test program was built for release, so that `mediad` is built that way too.
fn release_profile(executable: &Path) -> bool {
    profile_of(executable).is_some_and(|profile| profile.ends_with("release"))
}

fn resolve(
    prebuilt: Option<std::ffi::OsString>,
    executable: PathBuf,
    build: impl FnOnce(),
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
    let profile = profile_of(&executable).unwrap_or_else(|| {
        panic!(
            "the test program is not in a folder cargo built: {}",
            executable.display()
        )
    });
    build();
    profile.join(format!("mediad{}", std::env::consts::EXE_SUFFIX))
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
                executable.clone(),
                || panic!("must not build")
            ),
            executable
        );
    }

    /// Where cargo puts a test program inside a profile folder.
    #[derive(Debug, Clone, Copy)]
    enum Spot {
        /// `deps/`: where cargo put them until Rust 1.100.0.
        Deps,
        /// `build/<crate>/<hash>/out/`: where it puts them since (#1143).
        Out,
    }

    /// A cargo target folder with one profile in it, as a build leaves it, and the path of a test
    /// program cargo put at `spot`. The folder lives as long as the first thing given.
    fn target(profile: &str, spot: Spot) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let folder = dir.path().join("target").join(profile);
        let deps = folder.join("deps");
        std::fs::create_dir_all(&deps).unwrap();
        let out = folder.join("build").join("chatd-1a2b3c4d").join("out");
        std::fs::create_dir_all(&out).unwrap();
        let executable = match spot {
            Spot::Deps => deps.join("test"),
            Spot::Out => out.join("test"),
        };
        (dir, folder, executable)
    }

    /// Where `mediad` is built for a profile.
    fn engine(profile: &Path) -> PathBuf {
        profile.join(format!("mediad{}", std::env::consts::EXE_SUFFIX))
    }

    #[test]
    fn a_release_program_builds_a_release_engine_in_its_profile_folder() {
        for spot in [Spot::Deps, Spot::Out] {
            let (_target, profile, executable) = target("release", spot);
            let mut built = false;
            let result = resolve(None, executable.clone(), || built = true);
            assert!(built);
            assert_eq!(
                result,
                engine(&profile),
                "in the profile folder, wherever the program itself sits ({spot:?})"
            );
            assert!(release_profile(&executable), "built for release ({spot:?})");
        }
    }

    #[test]
    fn a_debug_program_builds_a_debug_engine_in_its_profile_folder() {
        for spot in [Spot::Deps, Spot::Out] {
            let (_target, profile, executable) = target("debug", spot);
            let result = resolve(None, executable.clone(), || {});
            assert_eq!(result, engine(&profile), "{spot:?}");
            assert!(!release_profile(&executable), "{spot:?}");
        }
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
            PathBuf::new(),
            || panic!("must not build"),
        );
    }
}
