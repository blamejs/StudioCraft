//! Workspace tooling: `cargo xtask <command>`.
//!
//! Pure Rust (std and serde_json). `cargo` is run through `std::process::Command`.

mod layers;
mod licenses;
mod release_ready;
mod scan;
mod test_lint;
mod unsafe_code;
mod version;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode};

const USAGE: &str = "\
usage: cargo xtask <command>

commands:
  fmt        cargo fmt --all --check
  clippy     cargo clippy --workspace --all-targets -D warnings
  test       cargo test --workspace
  layers     check that each crate depends only on crates in lower layers (docs/architecture.md)
  licenses   check that every dependency has an MIT, Apache-2.0, BSD, Zlib, ISC or similar license
  unsafe     check that only the native hardware crates may use `unsafe` (AGENTS.md › Never crash)
  assets     check that every picture, sound, font or video file is listed in ASSETS.md
  brands     check that the app's text and docs name no other vendor's products
  test-lint [--base <rev>] [--all]
             weak tests in the lines changed since the base: self-compares, reasonless #[ignore],
             sleeps, reads of Rust source, tests no CI target runs, only is_ok/is_some checks,
             unguarded .all(), no assertion, early returns, unset env gates, constant echoes,
             exact pixels... (xtask/src/test_lint.rs); --all lists every hit by crate, and the
             hits do not make it fail
  wasm       cargo check --target wasm32-unknown-unknown for the crates that build for the web
  ci         all of the above, stopping at the first failure
  version    print the workspace version; `version set <version>` changes it and Cargo.lock
  release-ready
             count the pull requests merged into main since the previous alpha tag; exits 0 at 50
             or more, 1 below that and 2 on an error (docs/releasing.md, Alpha releases)
";

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let rest: Vec<&str> = args.iter().skip(1).map(String::as_str).collect();
    let result = match args.first().map(String::as_str) {
        Some("fmt") => fmt(),
        Some("clippy") => clippy(),
        Some("test") => test(),
        Some("layers") => layers::run(),
        Some("licenses") => licenses::run(),
        Some("unsafe") => unsafe_code::run(&root()),
        Some("assets") => scan::assets(&root()),
        Some("brands") => scan::brands(&root()),
        Some("test-lint") => test_lint::run(&root(), &rest),
        Some("wasm") => wasm(),
        Some("ci") => ci(),
        Some("version") => version::run_command(args.get(1..).unwrap_or(&[])),
        Some("release-ready") => return release_ready::main(args.get(1..).unwrap_or(&[])),
        Some("-h" | "--help" | "help") | None => {
            print!("{USAGE}");
            Ok(())
        }
        Some(other) => Err(format!("unknown command `{other}`\n\n{USAGE}")),
    };
    match result {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("error: {e}");
            ExitCode::FAILURE
        }
    }
}

/// The workspace root (the parent of the xtask crate).
pub fn root() -> PathBuf {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"));
    manifest.parent().unwrap_or(manifest).to_path_buf()
}

/// Tracked and untracked (not ignored) files that exist, relative to `root`.
pub fn repo_files(root: &Path) -> Result<Vec<String>, String> {
    let out = Command::new("git")
        .current_dir(root)
        .args(["ls-files", "-z", "--cached", "--others", "--exclude-standard"])
        .output()
        .map_err(|e| format!("git ls-files: {e}"))?;
    if !out.status.success() {
        return Err(format!("git ls-files failed: {}", String::from_utf8_lossy(&out.stderr).trim()));
    }
    Ok(String::from_utf8_lossy(&out.stdout).split('\0').filter(|l| !l.is_empty() && root.join(l).exists()).map(str::to_owned).collect())
}

/// A `cargo` command (the one running xtask, else `cargo` on the PATH) in the workspace root.
pub fn cargo() -> Command {
    let mut c = Command::new(std::env::var("CARGO").unwrap_or_else(|_| "cargo".into()));
    c.current_dir(root());
    c
}

/// Print `what` and run `cmd`, which must exit successfully.
fn run(mut cmd: Command, what: &str) -> Result<(), String> {
    eprintln!("$ {what}");
    let status = cmd.status().map_err(|e| format!("{what}: could not start: {e}"))?;
    if status.success() { Ok(()) } else { Err(format!("{what}: exited with {status}")) }
}

fn fmt() -> Result<(), String> {
    let mut c = cargo();
    c.args(["fmt", "--all", "--check"]);
    run(c, "cargo fmt --all --check")
}

fn clippy() -> Result<(), String> {
    let mut c = cargo();
    c.args(["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"]);
    run(c, "cargo clippy --workspace --all-targets -- -D warnings")
}

fn test() -> Result<(), String> {
    let mut c = cargo();
    c.args(["test", "--workspace"]);
    run(c, "cargo test --workspace")
}

/// Crates with no operating-system or GPU dependency, which the web build will use.
const WASM_CRATES: &[&str] = &[
    "studiocraft-model",
    "studiocraft-plugin",
    "craft-flv",
    "craft-rtp",
    "craft-scopes",
    "craft-ease",
    "craft-transitions",
    "craft-closed-captions",
    "craft-avatar",
];

fn wasm() -> Result<(), String> {
    let packages: Vec<&str> = WASM_CRATES.iter().chain(WASM_APPS).copied().collect();
    let mut c = cargo();
    c.args(["check", "--target", "wasm32-unknown-unknown"]);
    for k in &packages {
        c.args(["-p", k]);
    }
    run(c, &format!("cargo check --target wasm32-unknown-unknown -p {}", packages.join(" -p ")))
        .map_err(|e| format!("{e} (add the target with `rustup target add wasm32-unknown-unknown`)"))
}

/// The apps that run in the browser, checked with the crates above.
const WASM_APPS: &[&str] = &["studiocraft-web"];

fn ci() -> Result<(), String> {
    fmt()?;
    clippy()?;
    test()?;
    layers::run()?;
    licenses::run()?;
    unsafe_code::run(&root())?;
    scan::assets(&root())?;
    scan::brands(&root())?;
    test_lint::run(&root(), &[])?;
    wasm()?;
    eprintln!("ci: every check passed");
    Ok(())
}

/// The packaging scripts run on Linux and macOS.
#[cfg(test)]
#[cfg(any(target_os = "linux", target_os = "macos"))]
mod packaging_tests {
    use super::*;

    /// Runs `script` with bash in a folder that holds copies of the packaging scripts and a
    /// `Cargo.toml` at version 1.2.3, with CDPATH naming another folder that has the same
    /// subfolders. Returns the first folder and what the script printed.
    fn run_with_cdpath(name: &str, script: &str) -> (String, String) {
        let dir = std::env::temp_dir().join(format!("studiocraft-xtask-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        for tree in ["repo", "other"] {
            std::fs::create_dir_all(dir.join(tree).join("packaging/linux")).unwrap();
            std::fs::create_dir_all(dir.join(tree).join("dist")).unwrap();
        }
        // `pwd` prints the folder without the symbolic links macOS has in the path of its
        // temporary folder.
        let dir = dir.canonicalize().unwrap();
        let repo = dir.join("repo");
        for file in ["packaging/env.sh", "packaging/linux/pipewire-headers.sh"] {
            std::fs::copy(root().join(file), repo.join(file)).unwrap();
        }
        std::fs::write(repo.join("Cargo.toml"), "[workspace.package]\nversion = \"1.2.3\"\n").unwrap();
        let mut bash = Command::new("bash");
        for var in ["BASH_ENV", "CARGO_TARGET_DIR", "PKG_CONFIG_PATH", "STUDIOCRAFT_VERSION"] {
            bash.env_remove(var);
        }
        let out =
            bash.current_dir(&repo).env("CDPATH", dir.join("other")).env("DIST", "dist").args(["-euo", "pipefail", "-c", script]).output().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(out.status.success(), "{}: {}", out.status, String::from_utf8_lossy(&out.stderr));
        (repo.to_str().unwrap().to_owned(), String::from_utf8(out.stdout).unwrap())
    }

    #[test]
    fn env_sh_finds_the_workspace_with_cdpath_set() {
        // package.sh turns a relative DIST into an absolute folder the same way.
        let script = r#". packaging/env.sh; printf '%s\n' "$ROOT" "$VERSION" "$(cd "$DIST" && pwd)""#;
        let (repo, out) = run_with_cdpath("env", script);
        assert_eq!(out, format!("{repo}\n1.2.3\n{repo}/dist\n"));
    }

    #[test]
    fn pipewire_headers_go_to_the_workspace_with_cdpath_set() {
        // The functions stand in for a system with PipeWire 0.3 and for the download. The caller's
        // CDPATH stays as it was.
        let script = r#"
            pkg-config() { case "$1" in --atleast-version=*) return 1 ;; --modversion) echo 0.3.48 ;; esac; }
            curl() { while [[ "$1" != -o ]]; do shift; done; : >"$2"; }
            sha256sum() { cat >/dev/null; }
            tar() { :; }
            before="$CDPATH"
            . packaging/linux/pipewire-headers.sh >/dev/null
            [[ -f "$PKG_CONFIG_PATH/libspa-0.2.pc" ]]
            [[ "$CDPATH" = "$before" ]]
            printf '%s\n' "${PKG_CONFIG_PATH%/pipewire-headers/*}"
        "#;
        let (repo, out) = run_with_cdpath("pipewire", script);
        assert_eq!(out, format!("{repo}/target\n"));
    }
}
