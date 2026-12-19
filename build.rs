//! Records the git revision the binary is built from, for `--version`.
//!
//! Only when the crate is built inside a git checkout and git answers: a
//! build from the crates.io package (no checkout) records nothing, and
//! `--version` then prints the package version alone. A tree with
//! uncommitted changes to tracked files under the crate is marked
//! `-dirty`. Nothing here can fail the build.

use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    let out = Command::new("git").args(args).output().ok()?;
    if !out.status.success() {
        return None;
    }
    let s = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!s.is_empty()).then_some(s)
}

fn main() {
    // Rerun when HEAD moves (a commit, a checkout), not only when a source
    // file changes.
    if let Some(head) = git(&["rev-parse", "--git-path", "HEAD"]) {
        println!("cargo:rerun-if-changed={head}");
    }
    if let Some(refname) = git(&["symbolic-ref", "-q", "HEAD"]) {
        if let Some(path) = git(&["rev-parse", "--git-path", &refname]) {
            println!("cargo:rerun-if-changed={path}");
        }
    }
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src");
    let rev = git(&["rev-parse", "--short=12", "HEAD"]);
    let dirty = git(&["status", "--porcelain", "--untracked-files=no", "--", "."]).is_some();
    if let Some(rev) = rev {
        let rev = if dirty { format!("{rev}-dirty") } else { rev };
        println!("cargo:rustc-env=BUCKETTE_CLI_GIT_REV={rev}");
    }
}
