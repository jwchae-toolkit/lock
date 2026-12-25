//! Manage which session owns which file, so parallel sessions do not edit the same one.
//! `init` issues a session id; `acquire` and `release` take it as the first argument.
//! State is .tk.lock, found by walking up from each path, one tab-separated record per line:
//!   session <id> <issued>
//!   lock <path relative to .tk.lock, with /> <id> <acquired> [<released>]
//!       only the last one of each path; owned until released
//! or a single record that hands every command to another machine over ssh, see remote.rs:
//!   remote <host> <path>
//! Times are unix seconds. An empty line ends the records; anything after it is ignored.
//! Every command locks .tk.lock while it reads and writes. The file is rewritten in place,
//! because replacing it would let another session lock the old one.
//! Paths that differ only in Unicode form are the same file, since macOS may decompose names.

mod remote;

use std::collections::BTreeMap;
use std::fs::{self, File, OpenOptions};
use std::hash::{BuildHasher, Hasher, RandomState};
use std::io::{ErrorKind, Read, Seek, Write};
use std::path::{Path, PathBuf};
use std::process::exit;
use std::time::{SystemTime, UNIX_EPOCH};

use unicode_normalization::UnicodeNormalization;

const STATE: &str = ".tk.lock";
const USAGE: &str = "usage: tk lock <command>
  init                    print a new session id; creates .tk.lock here if no parent folder has one
  init --remote <host>:<path>
                          use the .tk.lock in that folder of an ssh host; run by the user, once per clone,
                          before any init there
  acquire <id> <path>...  own existing files before editing them
  release <id> <path>...  give up owned files, even if they were deleted
  release <id>            give up every file the session owns
  list                    print owned files: <path> <id> <minutes since acquired>
  list -l                 also print released files, with the times of the last acquire and release
  serve                   answer one request from another machine; run by ssh
  acquire and release change nothing unless every path succeeds
  with several clones, pull after acquire and push before release
  exit code: 0 ok, 1 owned by another session or not owned, 2 other errors";

/// What to do without a .tk.lock. A plain init in a clone of a shared project would start a
/// second one, and two sessions could then own the same file.
const NO_STATE_HINT: &str = "run tk lock init, or if another machine has it, \
    ask the user to run tk lock init --remote <host>:<path>";

fn fail(msg: &str) -> ! {
    eprintln!("tk lock: {msg}");
    exit(2);
}

fn now() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

/// Last owner of one file.
struct Lock {
    owner: String,
    acquired: u64,
    released: Option<u64>,
}

/// Contents of .tk.lock, which stays locked until this is dropped.
struct State {
    root: PathBuf,
    is_new: bool,
    remote: Option<(String, String)>,
    sessions: BTreeMap<String, u64>,
    locks: BTreeMap<String, Lock>,
    file: File,
}

impl State {
    /// Lock and read .tk.lock in root. With create, make it if it is missing.
    fn open(root: &Path, create: bool) -> State {
        let path = root.join(STATE);
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(create)
            .open(&path)
            .and_then(|f| f.lock().map(|_| f))
            .unwrap_or_else(|e| fail(&format!("cannot lock {}: {e}", path.display())));
        let mut text = String::new();
        file.read_to_string(&mut text).unwrap_or_else(|e| fail(&format!("cannot read {}: {e}", path.display())));
        let mut state = State {
            root: root.into(),
            is_new: text.is_empty(),
            remote: None,
            sessions: BTreeMap::new(),
            locks: BTreeMap::new(),
            file,
        };
        if state.is_new {
            return state;
        }
        let (text, _) =
            text.split_once("\n\n").unwrap_or_else(|| fail(&format!("{} is incomplete", path.display())));
        for (i, line) in text.lines().enumerate() {
            let bad = || -> ! { fail(&format!("invalid record at {}:{}", path.display(), i + 1)) };
            let time = |t: &str| t.parse::<u64>().unwrap_or_else(|_| bad());
            match line.split('\t').collect::<Vec<_>>().as_slice() {
                ["session", id, t] => {
                    state.sessions.insert(id.to_string(), time(t));
                }
                ["lock", path, id, acquired, released @ ..] if released.len() < 2 => {
                    let released = released.first().map(|t| time(t));
                    let lock = Lock { owner: id.to_string(), acquired: time(acquired), released };
                    state.locks.insert(path.to_string(), lock);
                }
                ["remote", host, path] => state.remote = Some((host.to_string(), path.to_string())),
                _ => bad(),
            }
        }
        state
    }

    /// Current owner of a path.
    fn owner(&self, path: &str) -> Option<&str> {
        self.locks.get(path).filter(|l| l.released.is_none()).map(|l| l.owner.as_str())
    }

    fn save(&mut self) {
        let mut text = String::new();
        if let Some((host, path)) = &self.remote {
            text += &format!("remote\t{host}\t{path}\n");
        }
        for (id, t) in &self.sessions {
            text += &format!("session\t{id}\t{t}\n");
        }
        for (path, Lock { owner, acquired, released }) in &self.locks {
            let released = released.map_or(String::new(), |t| format!("\t{t}"));
            text += &format!("lock\t{path}\t{owner}\t{acquired}{released}\n");
        }
        text.push('\n');
        // One write, then drop the old tail, so a kill at any point leaves readable records.
        self.file
            .rewind()
            .and_then(|_| self.file.write_all(text.as_bytes()))
            .and_then(|_| self.file.set_len(text.len() as u64))
            .unwrap_or_else(|e| fail(&format!("cannot write {}: {e}", self.root.join(STATE).display())));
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

/// Absolute path without symlinks or `..`. Trailing parts may be missing, so deleted files can be released.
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

/// Folder of the .tk.lock that covers args, and args relative to it.
fn locate(args: &[&str]) -> (PathBuf, Vec<String>) {
    let mut root: Option<PathBuf> = None;
    let mut paths = Vec::new();
    for arg in args {
        let path = resolve(arg);
        let found = path
            .parent()
            .and_then(find_root)
            .unwrap_or_else(|| fail(&format!("no {STATE} above {arg}; {NO_STATE_HINT}")));
        let name = path
            .strip_prefix(&found)
            .ok()
            .and_then(|p| p.iter().map(|part| part.to_str()).collect::<Option<Vec<_>>>())
            .unwrap_or_else(|| fail(&format!("path is not valid Unicode: {arg}")))
            .join("/")
            .nfc()
            .collect::<String>();
        if name.contains(['\t', '\n', '\r']) {
            fail(&format!("path has a tab or newline: {arg:?}"));
        }
        paths.push(name);
        if root.get_or_insert_with(|| found.clone()) != &found {
            fail(&format!("paths belong to different {STATE} files; run once for each"));
        }
    }
    (root.unwrap_or_else(|| fail("no paths")), paths)
}

/// Run a command on the .tk.lock in root, here or on the machine it points to.
fn run(root: &Path, args: &[&str]) {
    let state = State::open(root, args == ["init"]);
    match state.remote.clone() {
        Some((host, path)) => {
            drop(state);
            if args == ["init"] {
                eprintln!("using the {STATE} of {host}:{path}");
            }
            remote::forward(&host, &path, args);
        }
        None => apply(state, args),
    }
}

/// Run a command on local state. Paths are relative to its folder.
fn apply(state: State, args: &[&str]) {
    match args {
        ["init"] => init(state),
        ["acquire", id, paths @ ..] if !paths.is_empty() => acquire(state, id, paths),
        ["release", id] => release_all(state, id),
        ["release", id, paths @ ..] => release(state, id, paths),
        ["list"] => list(state),
        ["list", "-l"] => list_times(state),
        _ => fail("invalid request"),
    }
}

fn check_session(state: &State, id: &str) {
    if !state.sessions.contains_key(id) {
        fail(&format!("unknown session id {id} in {}; run tk lock init in that project to get one", state.root.join(STATE).display()));
    }
}

fn init(mut state: State) {
    // Short, since agents retype it in every command. RandomState is seeded by the OS.
    let id = loop {
        let id = format!("{:04x}", RandomState::new().build_hasher().finish() as u16);
        if !state.sessions.contains_key(&id) {
            break id;
        }
    };
    state.sessions.insert(id.clone(), now());
    state.save();
    if state.is_new {
        eprintln!("created {}; no other machine shares it yet", state.root.join(STATE).display());
    }
    // Only the id goes to stdout, so scripts can capture it.
    println!("{id}");
    eprintln!(
        "this is your session id; use it as follows:
  tk lock acquire {id} <path>...  own existing files before editing them
  tk lock release {id} <path>...  give them up when done
  tk lock release {id}            give up all of them
  tk lock list [-l]               show owned files; -l adds times and released files
with several clones, pull after acquire and push before release"
    );
}

fn acquire(mut state: State, id: &str, paths: &[&str]) {
    check_session(&state, id);
    let mut conflict = false;
    for path in paths {
        if let Some(owner) = state.owner(path).filter(|owner| *owner != id) {
            let minutes = now().saturating_sub(state.locks[*path].acquired) / 60;
            eprintln!("tk lock: {path} is owned by {owner}, acquired {minutes}m ago");
            conflict = true;
        }
    }
    if conflict {
        eprintln!("tk lock: nothing new was acquired");
        exit(1);
    }
    for path in paths {
        if state.owner(path).is_none() {
            let lock = Lock { owner: id.to_string(), acquired: now(), released: None };
            state.locks.insert(path.to_string(), lock);
        }
    }
    state.save();
}

fn release(mut state: State, id: &str, paths: &[&str]) {
    check_session(&state, id);
    let mut conflict = false;
    for path in paths {
        match state.owner(path) {
            Some(owner) if owner == id => continue,
            Some(owner) => eprintln!("tk lock: {path} is owned by {owner}"),
            None => eprintln!("tk lock: {path} is not owned"),
        }
        conflict = true;
    }
    if conflict {
        eprintln!("tk lock: nothing was released");
        exit(1);
    }
    for path in paths {
        if let Some(lock) = state.locks.get_mut(*path) {
            lock.released = Some(now());
        }
    }
    state.save();
}

fn release_all(mut state: State, id: &str) {
    check_session(&state, id);
    for lock in state.locks.values_mut().filter(|l| l.owner == id && l.released.is_none()) {
        lock.released = Some(now());
    }
    state.save();
}

fn list(state: State) {
    for (path, lock) in state.locks.iter().filter(|(_, l)| l.released.is_none()) {
        println!("{path}\t{}\t{}m", lock.owner, now().saturating_sub(lock.acquired) / 60);
    }
}

/// Paths come last, so the other columns stay aligned.
fn list_times(state: State) {
    let local = |t: u64| {
        let time = chrono::DateTime::from_timestamp(t as i64, 0).map(|t| t.with_timezone(&chrono::Local));
        time.map_or("?".to_string(), |t| t.format("%Y-%m-%d %H:%M:%S").to_string())
    };
    println!("{:<4}  {:<19}  {:<19}  PATH", "ID", "ACQUIRED", "RELEASED");
    for (path, Lock { owner, acquired, released }) in &state.locks {
        let released = released.map_or("-".to_string(), local);
        println!("{owner:<4}  {}  {released:<19}  {path}", local(*acquired));
    }
}

fn main() {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    match args.as_slice() {
        ["init"] => {
            let dir = cwd();
            run(&find_root(&dir).unwrap_or(dir), &args);
        }
        ["init", "--remote", target] => remote::connect(target),
        [cmd @ ("acquire" | "release"), id, paths @ ..] if !paths.is_empty() => {
            if let Some(path) = paths.iter().find(|p| *cmd == "acquire" && !Path::new(p).is_file()) {
                fail(&format!("{path} is not an existing file; if it is new, create it first"));
            }
            let (root, paths) = locate(paths);
            let mut request = vec![*cmd, *id];
            request.extend(paths.iter().map(String::as_str));
            run(&root, &request);
        }
        ["list"] | ["list", "-l"] | ["release", _] => {
            let root = find_root(&cwd());
            run(&root.unwrap_or_else(|| fail(&format!("no {STATE} here or above; {NO_STATE_HINT}"))), &args);
        }
        ["serve"] => remote::serve(),
        _ => {
            eprintln!("{USAGE}");
            exit(2);
        }
    }
}
