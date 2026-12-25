use std::fs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

fn temp(name: &str) -> PathBuf {
    let dir = Path::new(env!("CARGO_TARGET_TMPDIR")).join(name);
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    dir
}

fn touch(dir: &Path, names: &[&str]) {
    for name in names {
        fs::write(dir.join(name), "").unwrap();
    }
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

fn err(dir: &Path, args: &[&str]) -> String {
    String::from_utf8(command(dir, args).stderr(Stdio::piped()).output().unwrap().stderr).unwrap()
}

/// Messages that tell an agent what to do next.
#[test]
fn messages() {
    let d = temp("messages");
    touch(&d, &["x", "y"]);
    fs::create_dir(d.join("sub")).unwrap();
    assert!(err(&d, &["list"]).contains("--remote <host>:<path>"));
    assert!(err(&d, &["acquire", "zzzz", "x"]).contains("--remote <host>:<path>"));
    let (a, b) = (out(&d, &["init"]), out(&d, &["init"]));
    assert_eq!(code(&d, &["acquire", &a, "x"]), 0);
    assert_eq!(
        err(&d, &["acquire", &b, "x", "y"]),
        format!("tk lock: x is owned by {a}, acquired 0m ago\ntk lock: nothing new was acquired\n")
    );
    assert_eq!(err(&d, &["release", &a, "x", "y"]), "tk lock: y is not owned\ntk lock: nothing was released\n");
    assert!(err(&d, &["acquire", &a, "new"]).contains("create it first"));
    assert!(err(&d, &["init", "--remote", "host:path"]).contains("already exists and is not connected"));
    assert!(err(&d.join("sub"), &["init", "--remote", "host:path"]).contains("in a parent folder already covers"));
    fs::write(d.join(".tk.lock"), "remote\thost\tpath\n\n").unwrap();
    assert!(err(&d.join("sub"), &["init", "--remote", "host:path"]).contains("already connects this one to host:path"));
}

#[test]
fn ownership() {
    let d = temp("ownership");
    touch(&d, &["x", "y"]);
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
    touch(&d, &["x", "y", "z"]);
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
    #[cfg(unix)]
    std::os::unix::fs::symlink("sub/list", d.join("link")).unwrap();
    let a = out(&d, &["init"]);
    let b = out(&d.join("sub"), &["init"]);
    assert!(!d.join("sub/.tk.lock").exists());
    assert_eq!(code(&d.join("sub"), &["acquire", &a, "list"]), 0);
    let abs = d.join("sub/list");
    let link = if cfg!(unix) { "link" } else { r"sub\list" };
    for p in ["sub/list", "./sub/../sub/list", link, abs.to_str().unwrap()] {
        assert_eq!(code(&d, &["acquire", &b, p]), 1, "{p}");
    }
    // Another case is another file, which exists only if the file system ignores case.
    assert_eq!(code(&d, &["acquire", &b, "sub/LIST"]), if cfg!(windows) { 1 } else { 2 });
    // Two forms of one name, as macOS may decompose it.
    touch(&d, &["\u{ac00}.md", "\u{1100}\u{1161}.md"]);
    assert_eq!(code(&d, &["acquire", &a, "\u{ac00}.md"]), 0);
    assert_eq!(code(&d, &["acquire", &b, "\u{1100}\u{1161}.md"]), 1);
}

#[test]
fn missing_files() {
    let d = temp("missing");
    fs::create_dir(d.join("sub")).unwrap();
    touch(&d, &["x", "y", "sub/z"]);
    let a = out(&d, &["init"]);
    assert_eq!(code(&d, &["acquire", &a, "x", "typo"]), 2);
    assert_eq!(code(&d, &["acquire", &a, "sub"]), 2);
    assert_eq!(out(&d, &["list"]), "");
    assert_eq!(code(&d, &["acquire", &a, "x", "y", "sub/z"]), 0);
    fs::remove_file(d.join("x")).unwrap();
    fs::rename(d.join("y"), d.join("renamed")).unwrap();
    fs::remove_dir_all(d.join("sub")).unwrap();
    assert_eq!(code(&d, &["release", &a, "x", "y", "sub/z"]), 0);
    assert_eq!(out(&d, &["list"]), "");
}

#[test]
fn release_all() {
    let d = temp("release_all");
    touch(&d, &["x", "y", "z"]);
    let (a, b) = (out(&d, &["init"]), out(&d, &["init"]));
    assert_eq!(code(&d, &["acquire", &a, "x", "y"]), 0);
    assert_eq!(code(&d, &["acquire", &b, "z"]), 0);
    // Works whatever became of the files.
    fs::remove_file(d.join("x")).unwrap();
    fs::create_dir(d.join("x")).unwrap();
    assert_eq!(code(&d, &["release", "unknown"]), 2);
    assert_eq!(code(&d, &["release", &a]), 0);
    assert_eq!(out(&d, &["list"]), format!("z\t{b}\t0m"));
    assert_eq!(code(&d, &["release", &a]), 0);
}

#[test]
fn list_times() {
    let d = temp("list_times");
    touch(&d, &["x", "y"]);
    let (a, b) = (out(&d, &["init"]), out(&d, &["init"]));
    assert_eq!(code(&d, &["acquire", &a, "x", "y"]), 0);
    assert_eq!(code(&d, &["release", &a, "x"]), 0);
    let rows = |text: String| text.lines().skip(1).map(str::to_string).collect::<Vec<_>>();
    let before = rows(out(&d, &["list", "-l"]));
    // <id> <date> <time> <date> <time> <path>, or - while owned.
    let columns = |row: &str| row.split_whitespace().count();
    assert_eq!((before.len(), columns(&before[0]), columns(&before[1])), (2, 6, 5));
    assert_eq!(out(&d, &["list"]).lines().count(), 1);
    // A new owner replaces the released record.
    assert_eq!(code(&d, &["acquire", &b, "x"]), 0);
    let after = rows(out(&d, &["list", "-l"]));
    assert!(after.len() == 2 && after[0].starts_with(&b) && columns(&after[0]) == 5);
}

#[test]
fn interrupted_write() {
    let d = temp("interrupted");
    touch(&d, &["x"]);
    let a = out(&d, &["init"]);
    assert_eq!(code(&d, &["acquire", &a, "x"]), 0);
    let (file, before) = (d.join(".tk.lock"), out(&d, &["list"]));
    let text = fs::read_to_string(&file).unwrap();
    // Killed before the old, longer records were cut off.
    fs::write(&file, format!("{text}ck\told\t{a}\t1\n\n")).unwrap();
    assert_eq!(out(&d, &["list"]), before);
    assert_eq!(code(&d, &["acquire", &a, "x"]), 0);
    assert_eq!(fs::read_to_string(&file).unwrap(), text);
    // Cut short, as after a full disk.
    fs::write(&file, &text[..text.len() - 3]).unwrap();
    assert_eq!(code(&d, &["list"]), 2);
    assert_eq!(fs::read_dir(&d).unwrap().count(), 2);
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
        touch(&d, &[&shared]);
        ids.iter().for_each(|id| touch(&d, &[&format!("{round}-{id}")]));
        let runs: Vec<_> = ids.iter().map(|id| spawn(&["acquire", id, &shared])).collect();
        let own: Vec<_> = ids.iter().map(|id| spawn(&["acquire", id, &format!("{round}-{id}")])).collect();
        let wins = runs.into_iter().filter_map(|mut c| c.wait().unwrap().success().then_some(())).count();
        assert_eq!(wins, 1);
        assert!(own.into_iter().all(|mut c| c.wait().unwrap().success()));
    }
    assert_eq!(out(&d, &["list"]).lines().count(), 10 + 40 * 10);
}

/// Two clones share one .tk.lock. A fake ssh runs `serve` directly, or fails if `down` exists.
#[cfg(unix)]
#[test]
fn remote() {
    use std::os::unix::fs::PermissionsExt;
    let d = temp("remote");
    for sub in ["bin", "home/.ssh", "server/src", "clone/src"] {
        fs::create_dir_all(d.join(sub)).unwrap();
    }
    touch(&d, &["server/src/x", "clone/src/x", "server/src/it's $HOME y", "clone/src/it's $HOME y"]);
    let ssh = d.join("bin/ssh");
    let script = "[ -e \"$HOME/down\" ] && exit 255\ncd \"$HOME\" && exec \"$LOCK\" serve";
    fs::write(&ssh, format!("#!/bin/sh\n{script}\n")).unwrap();
    fs::set_permissions(&ssh, fs::Permissions::from_mode(0o755)).unwrap();
    let (server, clone) = (d.join("server"), d.join("clone"));
    let target = format!("host:{}", server.display());
    let local = |dir: &Path, args: &[&str]| {
        let mut c = command(dir, args);
        c.env("HOME", d.join("home")).env("LOCK", env!("CARGO_BIN_EXE_lock"));
        c.env("PATH", format!("{}:{}", d.join("bin").display(), std::env::var("PATH").unwrap()));
        let o = c.stdin(Stdio::null()).output().unwrap();
        (o.status.code().unwrap(), String::from_utf8(o.stdout).unwrap().trim().to_string())
    };
    // No key, and no terminal to ask in.
    assert_eq!(local(&clone, &["init", "--remote", &target]).0, 2);
    fs::write(d.join("home/.ssh/tk_lock"), "").unwrap();
    // The server folder has no .tk.lock yet.
    assert_eq!(local(&clone, &["init", "--remote", &target]).0, 2);
    assert!(!clone.join(".tk.lock").exists());

    let a = out(&server, &["init"]);
    assert_eq!(local(&clone, &["init", "--remote", &target]).0, 0);
    let (status, b) = local(&clone.join("src"), &["init"]);
    assert_eq!((status, b.len()), (0, 4));
    assert_eq!(code(&server, &["acquire", &a, "src/x"]), 0);
    assert_eq!(local(&clone.join("src"), &["acquire", &b, "x"]).0, 1);
    assert_eq!(local(&clone.join("src"), &["acquire", &b, "it's $HOME y"]).0, 0);
    assert_eq!(code(&server, &["acquire", &a, "src/it's $HOME y"]), 1);
    assert_eq!(local(&clone, &["list"]).1, out(&server, &["list"]));
    assert_eq!(local(&clone, &["list", "-l"]).1, out(&server, &["list", "-l"]));
    assert_eq!(local(&clone, &["release", &b]).0, 0);
    assert_eq!(out(&server, &["list"]).lines().count(), 1);
    fs::write(d.join("home/down"), "").unwrap();
    assert_eq!(local(&clone, &["acquire", &b, "src/x"]).0, 2);
}
