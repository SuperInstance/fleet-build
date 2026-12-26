//! Runs the real binary against a throw-away HOME.
use std::fs;
use std::path::Path;
use std::process::{Command, Output};

fn put(p: &Path, text: &str) {
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    fs::write(p, text).unwrap();
}

fn run(home: &Path, args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_fleet-build"))
        .args(args)
        .env("HOME", home)
        .output()
        .unwrap()
}

fn git(dir: &Path, args: &[&str]) -> String {
    let out = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@t"])
        .args(args)
        .current_dir(dir)
        .output()
        .unwrap();
    assert!(out.status.success(), "{args:?}");
    String::from_utf8(out.stdout).unwrap()
}

#[test]
fn deep_clean_keeps_lockfiles_git_does_not_ignore() {
    let h = tempfile::tempdir().unwrap();
    let repos = h.path().join("repos");
    for name in ["app", "lib", "notes"] {
        put(&repos.join(name).join("Cargo.lock"), "x");
        put(&repos.join(name).join("target/f"), "x");
    }
    for name in ["app", "lib"] {
        put(&repos.join(name).join("Cargo.toml"), "x");
        git(&repos.join(name), &["init", "-q"]);
    }
    put(&repos.join("lib/.gitignore"), "Cargo.lock\n");
    assert!(run(h.path(), &["clean", "--deep"]).status.success());
    assert!(repos.join("app/Cargo.lock").exists());
    assert!(!repos.join("lib/Cargo.lock").exists());
    assert!(!repos.join("app/target").exists());
    assert!(repos.join("notes/target/f").exists());
}

#[test]
fn push_commits_only_the_files_named() {
    let h = tempfile::tempdir().unwrap();
    let remote = h.path().join("remote.git");
    let repo = h.path().join("work");
    fs::create_dir_all(&remote).unwrap();
    fs::create_dir_all(&repo).unwrap();
    git(&remote, &["init", "-q", "--bare"]);
    git(&repo, &["init", "-q"]);
    git(&repo, &["config", "user.name", "t"]);
    git(&repo, &["config", "user.email", "t@t"]);
    put(&repo.join("a"), "1");
    git(&repo, &["add", "a"]);
    git(&repo, &["commit", "-qm", "a"]);
    git(
        &repo,
        &["remote", "add", "origin", remote.to_str().unwrap()],
    );
    git(&repo, &["push", "-qu", "origin", "HEAD"]);
    put(&repo.join("a"), "2");
    put(&repo.join("private.txt"), "mine");
    let at = repo.to_str().unwrap();
    assert!(run(h.path(), &["push", at]).status.success());
    assert!(!git(&repo, &["ls-files"]).contains("private"));
    assert!(!run(h.path(), &["push", at, "."]).status.success());
    assert!(run(h.path(), &["push", at, "a"]).status.success());
    assert_eq!(git(&remote, &["show", "HEAD:a"]), "2");
    assert!(!git(&repo, &["ls-files"]).contains("private"));
}

#[test]
fn dot_names_and_zero_jobs_are_errors() {
    let h = tempfile::tempdir().unwrap();
    put(&h.path().join("Cargo.toml"), "x");
    put(&h.path().join("target/f"), "x");
    fs::create_dir_all(h.path().join("repos")).unwrap();
    for name in ["..", "", "."] {
        assert!(
            !run(h.path(), &["build", name]).status.success(),
            "{name:?}"
        );
    }
    assert!(h.path().join("target/f").exists());
    let out = run(h.path(), &["batch", "-j", "0", "x"]);
    assert_eq!(out.status.code(), Some(2));
}
