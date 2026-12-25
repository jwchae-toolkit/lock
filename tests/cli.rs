use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn temp(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn command(dir: &Path, args: &[&str]) -> Command {
    let mut c = Command::new(env!("CARGO_BIN_EXE_lock"));
    c.args(args).current_dir(dir).stderr(Stdio::null());
    c
}

fn code(dir: &Path, args: &[&str]) -> i32 {
    command(dir, args).stdout(Stdio::null()).status().unwrap().code().unwrap()
}

fn out(dir: &Path, args: &[&str]) -> String {
    let o = command(dir, args).output().unwrap();
    assert!(o.status.success());
    String::from_utf8(o.stdout).unwrap().trim().to_string()
}

#[test]
fn ownership() {
    let d = temp("ownership");
    let (a, b) = (out(&d, &["init"]), out(&d, &["init"]));
    assert_ne!(a, b);
    assert_eq!(code(&d, &["acquire", &a, "x"]), 0);
    assert_eq!(code(&d, &["acquire", &a, "x"]), 0);
    assert_eq!(code(&d, &["acquire", &b, "x"]), 1);
    assert_eq!(code(&d, &["release", &b, "x"]), 1);
    assert_eq!(code(&d, &["release", &a, "x"]), 0);
    assert_eq!(code(&d, &["release", &a, "x"]), 1);
    assert_eq!(code(&d, &["acquire", &b, "x"]), 0);
    assert_eq!(code(&d, &["acquire", "unknown", "y"]), 2);
}

#[test]
fn all_or_nothing() {
    let d = temp("all_or_nothing");
    let (a, b) = (out(&d, &["init"]), out(&d, &["init"]));
    assert_eq!(code(&d, &["acquire", &a, "y"]), 0);
    let before = out(&d, &["list"]);
    assert_eq!(code(&d, &["acquire", &b, "x", "y", "z"]), 1);
    assert_eq!(code(&d, &["release", &a, "y", "x"]), 1);
    assert_eq!(out(&d, &["list"]), before);
}

#[test]
fn same_file_by_any_path() {
    let d = temp("same_file");
    fs::create_dir(d.join("sub")).unwrap();
    fs::write(d.join("sub/list"), "").unwrap();
    std::os::unix::fs::symlink("sub/list", d.join("link")).unwrap();
    let a = out(&d, &["init"]);
    let b = out(&d.join("sub"), &["init"]);
    assert!(!d.join("sub/.tk.lock").exists());
    assert_eq!(code(&d.join("sub"), &["acquire", &a, "list"]), 0);
    let abs = d.join("sub/list");
    for p in ["sub/list", "./sub/../sub/list", "link", abs.to_str().unwrap()] {
        assert_eq!(code(&d, &["acquire", &b, p]), 1, "{p}");
    }
    assert_eq!(code(&d, &["acquire", &a, "new/dir/file"]), 0);
    assert_eq!(code(&d, &["acquire", &b, "./new/dir/file"]), 1);
    assert_eq!(code(&d, &["acquire", &a, "sub"]), 2);
}

#[test]
fn parallel_sessions() {
    let d = temp("parallel");
    let spawn = |args: &[&str]| command(&d, args).stdout(Stdio::piped()).spawn().unwrap();
    let inits: Vec<_> = (0..40).map(|_| spawn(&["init"])).collect();
    let ids: Vec<String> = inits
        .into_iter()
        .map(|c| String::from_utf8(c.wait_with_output().unwrap().stdout).unwrap().trim().to_string())
        .collect();
    for round in 0..10 {
        let shared = format!("shared{round}");
        let runs: Vec<_> = ids.iter().map(|id| spawn(&["acquire", id, &shared])).collect();
        let own: Vec<_> = ids.iter().map(|id| spawn(&["acquire", id, &format!("{round}-{id}")])).collect();
        let wins = runs.into_iter().filter_map(|mut c| c.wait().unwrap().success().then_some(())).count();
        assert_eq!(wins, 1);
        assert!(own.into_iter().all(|mut c| c.wait().unwrap().success()));
    }
    assert_eq!(out(&d, &["list"]).lines().count(), 10 + 40 * 10);
}
