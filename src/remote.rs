//! Use the .tk.lock of another machine over ssh.
//! A request is sent to `tk lock serve` on stdin, one item per line: the folder there, then
//! the command and its arguments. Output and exit code pass through ssh unchanged.
//! The key is used only for this. It has no passphrase, so agents can use it, and
//! authorized_keys limits it to `tk lock serve`.

use std::fs;
use std::io::{stdin, stderr, IsTerminal, Read, Write};
use std::path::{Path, PathBuf};
use std::process::{exit, Command, Stdio};
use std::thread::sleep;
use std::time::Duration;

use crate::{apply, cwd, fail, find_root, State, STATE};

/// Exit code of ssh when the connection itself fails.
const SSH_FAILED: i32 = 255;
/// What ssh prints when it reached the host but the key is not registered.
const KEY_REFUSED: &str = "Permission denied";
const CHECK_INTERVAL: Duration = Duration::from_secs(5);
/// 10 minutes.
const MAX_CHECKS: u32 = 120;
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

/// Exit code of the command, and its messages if stderr is piped.
fn send(host: &str, path: &str, args: &[&str], batch: bool, stdout: Stdio, stderr: Stdio) -> (i32, String) {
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
        .stderr(stderr)
        .spawn()
        .unwrap_or_else(|e| fail(&format!("cannot run ssh: {e}")));
    // If ssh fails early this write fails too; the exit code below reports it.
    let request = format!("{path}\n{}\n", args.join("\n"));
    let _ = child.stdin.take().map(|mut pipe| pipe.write_all(request.as_bytes()));
    match child.wait_with_output() {
        Ok(out) => (out.status.code().unwrap_or(SSH_FAILED), String::from_utf8_lossy(&out.stderr).trim().to_string()),
        Err(e) => (SSH_FAILED, e.to_string()),
    }
}

/// Run a command on the other machine and exit with its result.
pub fn forward(host: &str, path: &str, args: &[&str]) {
    if !key_path().exists() {
        fail(&format!(
            "no ssh key {}; ask the user to run this in a terminal: tk lock init --remote {host}:{path}",
            key_path().display()
        ));
    }
    match send(host, path, args, true, Stdio::inherit(), Stdio::inherit()).0 {
        SSH_FAILED => fail(&format!("cannot reach {host}; nothing was changed unless the connection was lost midway")),
        code => exit(code),
    }
}

/// Repeated checks under a name that the host does not have look like an attack, and tools such
/// as fail2ban block them. ssh does not tell a wrong name from a missing key, so ask first.
fn confirm_user(host: &str) {
    // -G prints the settings ssh would use, without connecting.
    let settings = Command::new("ssh").args(["-G", host]).output().map(|o| o.stdout).unwrap_or_default();
    let settings = String::from_utf8_lossy(&settings);
    let user = settings.lines().find_map(|l| l.strip_prefix("user ")).unwrap_or("unknown").trim();
    if !matches!(ask(&format!("Log in to {host} as user \"{user}\"? [y/N] ")).as_str(), "y" | "Y") {
        fail("cancelled; give the user name as <user>@<host>:<path>");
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

/// Show how to register the key, and check until the host accepts it.
fn wait_for_key(host: &str, path: &str, key: &Path) -> i32 {
    let check = || send(host, path, &["list"], true, Stdio::null(), Stdio::piped());
    let (mut code, mut error) = check();
    if code == SSH_FAILED && error.contains(KEY_REFUSED) {
        let public = fs::read_to_string(key.with_extension("pub"))
            .unwrap_or_else(|e| fail(&format!("cannot read {}.pub: {e}", key.display())));
        // A whole command, because single quotes keep the shell from changing the line. It starts
        // with a newline in case the file does not end with one.
        eprintln!("\nThe key is not registered on {host} yet. Run this there, in your own terminal:\n");
        eprintln!(
            "printf '\\n%s\\n' 'restrict,command=\"{SERVE}\" {}' >> ~/.ssh/authorized_keys\n",
            public.trim()
        );
        eprintln!("Waiting for it, up to 10 minutes; Ctrl+C to stop.");
        for _ in 0..MAX_CHECKS {
            sleep(CHECK_INTERVAL);
            (code, error) = check();
            if code != SSH_FAILED || !error.contains(KEY_REFUSED) {
                break;
            }
        }
    }
    if code != 0 {
        eprintln!("{error}");
    }
    code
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
    if interactive() {
        confirm_user(host);
    }
    let key = key_path();
    if !key.exists() {
        create_key(&key);
    }
    // The first check may ask the user to trust the host.
    let mut code = send(host, path, &["list"], !interactive(), Stdio::null(), Stdio::inherit()).0;
    if code == SSH_FAILED && interactive() {
        code = wait_for_key(host, path, &key);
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
