// The product's version, `protocol::VERSION`, from the workspace's Cargo.toml. The crates
// themselves stay at 0.0.0: a package's version is part of its compiled name, so bumping it for
// every release threw away all earlier compiles and turned a two minute build into a twelve
// minute one.
fn main() {
    let manifest = std::path::Path::new(&std::env::var_os("CARGO_MANIFEST_DIR").unwrap()).join("../../Cargo.toml");
    println!("cargo:rerun-if-changed={}", manifest.display());
    println!("cargo:rerun-if-changed=build.rs");
    let text = std::fs::read_to_string(&manifest).expect("the workspace's Cargo.toml");
    let version = text
        .lines()
        .find_map(|line| line.strip_prefix("version = \"")?.strip_suffix('"'))
        .expect("no `version = \"X.Y.Z\"` line in the workspace's Cargo.toml");
    println!("cargo:rustc-env=TINYCLIENT_VERSION={version}");
}
