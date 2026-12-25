//! Manage which session owns which file, so parallel sessions do not edit the same one.
//! `init` issues a session id; `acquire` and `release` take it as the first argument.
//! State is .tk.lock, found by walking up from each path, one tab-separated record per line:
//!   session <id> <issued>
//!   lock <path relative to .tk.lock> <id> <acquired>
//! Times are unix seconds. Every command holds flock on the directory of .tk.lock while it
//! reads and writes, and replaces the file by rename.

use std::collections::{BTreeMap, BTreeSet};
use std::fs::{self, File};
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

const STATE: &str = ".tk.lock";
const USAGE: &str = "usage: tk lock <command>
  init                    print a new session id; creates .tk.lock here if no parent folder has one
  acquire <id> <path>...  own files before editing them; they may not exist yet
  release <id> <path>...  give up owned files
  list                    print owned files: <path> <id> <minutes since acquired>
  acquire and release change nothing unless every path succeeds
  exit code: 0 ok, 1 owned by another session or not owned, 2 other errors";

fn fail(msg: &str) -> ! {
    eprintln!("tk lock: {msg}");
    exit(2);
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Contents of .tk.lock, with the directory lock held until dropped.
struct State {
    root: PathBuf,
    sessions: BTreeMap<String, u64>,
    locks: BTreeMap<String, (String, u64)>,
    _guard: File,
}

impl State {
    /// Lock root and read its .tk.lock. The flag is false if the file does not exist.
    fn open(root: &Path) -> (State, bool) {
        let guard = File::open(root).unwrap_or_else(|e| fail(&format!("cannot open {}: {e}", root.display())));
        guard.lock().unwrap_or_else(|e| fail(&format!("cannot lock {}: {e}", root.display())));
        let mut state =
            State { root: root.into(), sessions: BTreeMap::new(), locks: BTreeMap::new(), _guard: guard };
        let file = root.join(STATE);
        let text = match fs::read_to_string(&file) {
            Ok(t) => t,
            Err(e) if e.kind() == ErrorKind::NotFound => return (state, false),
            Err(e) => fail(&format!("cannot read {}: {e}", file.display())),
        };
        for (i, line) in text.lines().enumerate() {
            let bad = || -> ! { fail(&format!("invalid record at {}:{}", file.display(), i + 1)) };
            let time = |t: &str| t.parse::<u64>().unwrap_or_else(|_| bad());
            match line.split('\t').collect::<Vec<_>>().as_slice() {
                ["session", id, t] => {
                    state.sessions.insert(id.to_string(), time(t));
                }
                ["lock", path, id, t] => {
                    state.locks.insert(path.to_string(), (id.to_string(), time(t)));
                }
                _ => bad(),
            }
        }
        (state, true)
    }

    fn save(&self) {
        let mut text = String::new();
        for (id, t) in &self.sessions {
            text += &format!("session\t{id}\t{t}\n");
        }
        for (path, (id, t)) in &self.locks {
            text += &format!("lock\t{path}\t{id}\t{t}\n");
        }
        let file = self.root.join(STATE);
        let tmp = self.root.join(format!("{STATE}.tmp"));
        fs::write(&tmp, text)
            .and_then(|_| fs::rename(&tmp, &file))
            .unwrap_or_else(|e| fail(&format!("cannot write {}: {e}", file.display())));
    }
}

/// Nearest folder at or above dir that has .tk.lock.
fn find_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors().find(|d| d.join(STATE).is_file()).map(Path::to_path_buf)
}

fn cwd() -> PathBuf {
    std::env::current_dir()
        .and_then(fs::canonicalize)
        .unwrap_or_else(|e| fail(&format!("cannot read current folder: {e}")))
}

/// Absolute path without symlinks or `..`. Trailing parts may not exist yet.
fn resolve(arg: &str) -> PathBuf {
    let path = cwd().join(arg);
    let mut base = path.as_path();
    let mut missing = Vec::new();
    loop {
        match fs::canonicalize(base) {
            Ok(real) => return missing.iter().rev().fold(real, |p, name| p.join(name)),
            Err(e) if e.kind() == ErrorKind::NotFound && !base.is_symlink() => {}
            Err(e) => fail(&format!("cannot resolve {arg}: {e}")),
        }
        match (base.file_name(), base.parent()) {
            (Some(name), Some(parent)) => {
                missing.push(name);
                base = parent;
            }
            _ => fail(&format!("cannot resolve {arg}")),
        }
    }
}

/// Open the .tk.lock that covers args, and return the args as its record paths.
fn open_for(id: &str, args: &[&str]) -> (State, BTreeSet<String>) {
    let mut root: Option<PathBuf> = None;
    let mut paths = BTreeSet::new();
    for arg in args {
        let path = resolve(arg);
        let dir = path.parent().unwrap_or(&path);
        let found =
            find_root(dir).unwrap_or_else(|| fail(&format!("no {STATE} above {arg}; run tk lock init first")));
        let name = path.strip_prefix(&found).ok().and_then(Path::to_str).unwrap_or_else(|| fail(&format!("invalid path: {arg}")));
        if name.contains(['\t', '\n', '\r']) {
            fail(&format!("path has a tab or newline: {arg:?}"));
        }
        paths.insert(name.to_string());
        if root.get_or_insert_with(|| found.clone()) != &found {
            fail(&format!("paths belong to different {STATE} files; run once for each"));
        }
    }
    let root = root.unwrap_or_else(|| fail("no paths"));
    let (state, _) = State::open(&root);
    if !state.sessions.contains_key(id) {
        fail(&format!("unknown session id {id} in {}; run tk lock init there", root.join(STATE).display()));
    }
    (state, paths)
}

fn init() {
    let dir = cwd();
    let (mut state, exists) = State::open(&find_root(&dir).unwrap_or(dir));
    let id = fs::read_to_string("/proc/sys/kernel/random/uuid")
        .unwrap_or_else(|e| fail(&format!("cannot generate an id: {e}")))
        .trim()
        .to_string();
    state.sessions.insert(id.clone(), now());
    state.save();
    if !exists {
        eprintln!("created {}", state.root.join(STATE).display());
    }
    println!("{id}");
}

fn acquire(id: &str, args: &[&str]) {
    if let Some(dir) = args.iter().find(|a| Path::new(a).is_dir()) {
        fail(&format!("{dir} is a folder; acquire files"));
    }
    let (mut state, paths) = open_for(id, args);
    let mut conflict = false;
    for path in &paths {
        if let Some((owner, _)) = state.locks.get(path).filter(|(owner, _)| owner != id) {
            eprintln!("tk lock: {path} is owned by {owner}");
            conflict = true;
        }
    }
    if conflict {
        exit(1);
    }
    for path in paths {
        state.locks.entry(path).or_insert_with(|| (id.to_string(), now()));
    }
    state.save();
}

fn release(id: &str, args: &[&str]) {
    let (mut state, paths) = open_for(id, args);
    let mut conflict = false;
    for path in &paths {
        match state.locks.get(path) {
            Some((owner, _)) if owner == id => continue,
            Some((owner, _)) => eprintln!("tk lock: {path} is owned by {owner}"),
            None => eprintln!("tk lock: {path} is not owned"),
        }
        conflict = true;
    }
    if conflict {
        exit(1);
    }
    state.locks.retain(|path, _| !paths.contains(path));
    state.save();
}

fn list() {
    let root = find_root(&cwd()).unwrap_or_else(|| fail(&format!("no {STATE} here or above; run tk lock init first")));
    let (state, _) = State::open(&root);
    for (path, (id, t)) in &state.locks {
        println!("{path}\t{id}\t{}m", now().saturating_sub(*t) / 60);
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["init"] => init(),
        ["acquire", id, paths @ ..] if !paths.is_empty() => acquire(id, paths),
        ["release", id, paths @ ..] if !paths.is_empty() => release(id, paths),
        ["list"] => list(),
        _ => {
            eprintln!("{USAGE}");
            exit(2);
        }
    }
}
