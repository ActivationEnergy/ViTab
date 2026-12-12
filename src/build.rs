use std::{env, path::Path, process::Command, time::SystemTime};

use chrono::{DateTime, SecondsFormat, Utc};

fn main() {
    for path in ["src", "Cargo.toml", "Cargo.lock"] {
        println!("cargo::rerun-if-changed={path}");
    }

    let built_at: DateTime<Utc> = SystemTime::now().into();
    println!(
        "cargo::rustc-env=VITAB_BUILD_TIME={}",
        built_at.to_rfc3339_opts(SecondsFormat::Millis, true),
    );
    println!(
        "cargo::rustc-env=VITAB_BUILD_GIT={}",
        git_revision().unwrap_or_else(|| "unknown".into()),
    );
    let profile = env::var("PROFILE").expect("Cargo sets PROFILE for build scripts");
    println!("cargo::rustc-env=VITAB_BUILD_PROFILE={profile}");
}

fn git_revision() -> Option<String> {
    // Source archives can be built inside an unrelated Git repository.
    if !Path::new(".git").exists() {
        return None;
    }

    // Ask Git for the metadata paths so linked worktrees track their own HEAD and index.
    let branch = git(&["symbolic-ref", "--quiet", "HEAD"]);
    let paths = ["HEAD", "index", "logs/HEAD", "packed-refs"]
        .into_iter()
        .chain(branch.as_deref());
    let args: Vec<_> = ["rev-parse"]
        .into_iter()
        .chain(paths.flat_map(|path| ["--git-path", path]))
        .collect();
    if let Some(paths) = git(&args) {
        for path in paths.lines().filter(|path| Path::new(path).is_file()) {
            println!("cargo::rerun-if-changed={path}");
        }
    }

    let mut revision = git(&["rev-parse", "--short=12", "HEAD"])?;
    if git(&["status", "--porcelain", "--untracked-files=no"])
        .is_some_and(|status| !status.is_empty())
    {
        revision.push_str("-dirty");
    }
    Some(revision)
}

fn git(args: &[&str]) -> Option<String> {
    let output = Command::new("git")
        .arg("--no-optional-locks")
        .args(args)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    String::from_utf8(output.stdout)
        .ok()
        .map(|value| value.trim_end().to_owned())
}
