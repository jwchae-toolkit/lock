//! Use the .tk.lock of another machine over ssh.
//! A request is sent to `tk lock serve` on stdin, one item per line: the folder there, then
//! the command and its arguments. Output and exit code pass through ssh unchanged.
//! The key is used only for this. It has no passphrase, so agents can use it, and
//! authorized_keys limits it to `tk lock serve`.

use std::fs;
use std::io::{stdin, stderr, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};

use crate::{apply, cwd, fail, find_root, State, STATE};

/// Exit code of ssh when the connection itself fails.
const SSH_FAILED: i32 = 255;
/// ssh runs commands without the login PATH, so add the usual install folders.
const SERVE: &str = "PATH=$HOME/.local/bin:$HOME/.cargo/bin:$PATH tk lock serve";

fn key_path() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| fail("cannot find the home folder")).join(".ssh").join("tk_lock")
}

fn interactive() -> bool {
    stdin().is_terminal() && stderr().is_terminal()
}

fn ask(prompt: &str) -> String {
    eprint!("{prompt}");
    let mut line = String::new();
    match stdin().read_line(&mut line) {
        Ok(n) if n > 0 => line.trim().to_string(),
        _ => fail("cancelled"),
    }
}

fn send(host: &str, path: &str, args: &[&str], batch: bool, stdout: Stdio) -> i32 {
    let batch = if batch { "BatchMode=yes" } else { "BatchMode=no" };
    let mut child = Command::new("ssh")
        .arg("-T")
        .arg("-i")
        .arg(key_path())
        .args(["-o", "IdentitiesOnly=yes", "-o", "ConnectTimeout=10", "-o", batch])
        .args(["-o", "PasswordAuthentication=no", "-o", "KbdInteractiveAuthentication=no"])
        .args([host, SERVE])
        .stdin(Stdio::piped())
        .stdout(stdout)
        .spawn()
        .unwrap_or_else(|e| fail(&format!("cannot run ssh: {e}")));
    // If ssh fails early this write fails too; the exit code below reports it.
    let request = format!("{path}\n{}\n", args.join("\n"));
    let _ = child.stdin.take().map(|mut pipe| pipe.write_all(request.as_bytes()));
    child.wait().ok().and_then(|s| s.code()).unwrap_or(SSH_FAILED)
}

/// Run a command on the other machine and exit with its result.
pub fn forward(host: &str, path: &str, args: &[&str]) {
    if !key_path().exists() {
        fail(&format!(
            "no ssh key {}; ask the user to run this in a terminal: tk lock init --remote {host}:{path}",
            key_path().display()
        ));
    }
    match send(host, path, args, true, Stdio::inherit()) {
        SSH_FAILED => fail(&format!("cannot reach {host}; nothing was changed unless the connection was lost midway")),
        code => exit(code),
    }
}

fn create_key(key: &Path) {
    if !interactive() {
        fail(&format!("no ssh key {}; ask the user to run this command in a terminal", key.display()));
    }
    if !matches!(ask(&format!("Create an ssh key for tk lock at {}? [y/N] ", key.display())).as_str(), "y" | "Y") {
        fail("cancelled");
    }
    let mut dir = fs::DirBuilder::new();
    dir.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut dir, 0o700);
    key.parent().map_or(Ok(()), |p| dir.create(p)).unwrap_or_else(|e| fail(&format!("cannot create .ssh: {e}")));
    let made = Command::new("ssh-keygen")
        .args(["-q", "-t", "ed25519", "-N", "", "-C", "tk-lock", "-f"])
        .arg(key)
        .status()
        .unwrap_or_else(|e| fail(&format!("cannot run ssh-keygen: {e}")));
    if !made.success() {
        fail("ssh-keygen failed");
    }
}

fn not_connected(dir: &Path) -> String {
    format!("{} already exists and is not connected to another machine; \
         check tk lock list and ask the user before replacing it", dir.join(STATE).display())
}

/// Point the current folder at the .tk.lock of another machine, after checking that it works.
pub fn connect(target: &str) {
    let (host, path) = target
        .split_once(':')
        .filter(|(h, p)| !h.is_empty() && !h.starts_with('-') && !p.is_empty())
        .filter(|(h, p)| !h.contains(char::is_whitespace) && !p.contains(char::is_control))
        .unwrap_or_else(|| fail("the target must be <host>:<path>"));
    let dir = cwd();
    if let Some(root) = find_root(&dir) {
        let file = root.join(STATE);
        match State::open(&root, false).remote.clone() {
            None if root == dir => fail(&not_connected(&dir)),
            None => fail(&format!(
                "{} in a parent folder already covers this one and is not connected to another machine; \
                 keep using it, or connect a clone outside that folder",
                file.display()
            )),
            Some((host, path)) if root != dir => fail(&format!(
                "{} in a parent folder already connects this one to {host}:{path}",
                file.display()
            )),
            Some(_) => {}
        }
    }
    let key = key_path();
    let fresh = !key.exists();
    if fresh {
        create_key(&key);
    }
    let check = || send(host, path, &["list"], !interactive(), Stdio::null());
    let mut code = if fresh { SSH_FAILED } else { check() };
    if code == SSH_FAILED && interactive() {
        let public = fs::read_to_string(key.with_extension("pub"))
            .unwrap_or_else(|e| fail(&format!("cannot read {}.pub: {e}", key.display())));
        eprintln!("\nAdd this line to ~/.ssh/authorized_keys on {host}:\n");
        eprintln!("restrict,command=\"{SERVE}\" {}\n", public.trim());
        ask("Press Enter when done. ");
        code = check();
    }
    if code != 0 {
        fail(&format!("cannot use {target}; nothing was saved"));
    }
    let mut state = State::open(&dir, true);
    if !state.is_new && state.remote.is_none() {
        fail(&not_connected(&dir));
    }
    state.remote = Some((host.to_string(), path.to_string()));
    state.save();
    eprintln!("connected to {target}");
}

/// Answer one request. Only folders that already have their own .tk.lock are served.
pub fn serve() {
    let mut request = String::new();
    stdin().read_to_string(&mut request).unwrap_or_else(|e| fail(&format!("cannot read the request: {e}")));
    // A request cut off by a lost connection has no final newline.
    let lines: Vec<&str> = request.strip_suffix('\n').unwrap_or_else(|| fail("incomplete request")).split('\n').collect();
    let (path, args) = lines.split_first().unwrap_or_else(|| fail("empty request"));
    // ssh starts in the home folder, so a path without ~/ is relative to it.
    let root = fs::canonicalize(path.strip_prefix("~/").unwrap_or(path))
        .unwrap_or_else(|e| fail(&format!("cannot open {path}: {e}")));
    if !root.join(STATE).is_file() {
        fail(&format!("no {STATE} in {}; run tk lock init there first", root.display()));
    }
    let valid = |p: &&str| !p.contains(char::is_control) && p.split('/').all(|part| !matches!(part, "" | "." | ".."));
    if let Some(bad) = args.iter().skip(2).find(|p| !valid(p)) {
        fail(&format!("invalid path: {bad:?}"));
    }
    let state = State::open(&root, false);
    if state.remote.is_some() {
        fail(&format!("{} points to another machine", root.join(STATE).display()));
    }
    apply(state, args);
}
