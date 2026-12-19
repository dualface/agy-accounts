use std::process::Command;

fn git(args: &[&str]) -> Option<String> {
    // A source archive may be unpacked inside an unrelated repository.
    let output = Command::new("git")
        .arg("--git-dir=.git")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let text = String::from_utf8(output.stdout).ok()?;
    let line = text.trim_end();
    (!line.is_empty() && !line.contains(['\n', '\r'])).then(|| line.to_owned())
}

fn revision() -> Option<String> {
    // HEAD changes on checkout, but commits normally update only the branch
    // ref. Git resolves their different locations in linked worktrees.
    let head = git(&["rev-parse", "--git-path", "HEAD"])?;
    println!("cargo:rerun-if-changed={head}");
    if let Some(branch) = git(&["symbolic-ref", "-q", "HEAD"]) {
        let path = git(&["rev-parse", "--git-path", &branch])?;
        println!("cargo:rerun-if-changed={path}");
    }

    let commit = git(&[
        "log",
        "-1",
        "--no-show-signature",
        "--format=%cs %H",
        "HEAD",
    ])?;
    let (date, hash) = commit.split_once(' ')?;
    Some(format!("{date} {}", hash.get(..7)?))
}

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    let mut version = env!("CARGO_PKG_VERSION").to_owned();
    if let Some(revision) = revision() {
        version.push_str(&format!(" ({revision})"));
    }
    println!("cargo:rustc-env=AGY_VERSION={version}");
}
