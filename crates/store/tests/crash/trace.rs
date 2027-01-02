//! Records with `strace` what a program does to its files, and repeats it on a [`Disk`].

use std::collections::{BTreeMap, HashMap};
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead as _, BufReader};
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Command, Stdio};
use std::thread;
use std::time::{Duration, Instant};

use crate::disk::{Disk, Id, ROOT};
use crate::plan::{DATABASE, LINK};
use crate::{Result, fault, gave_up};

/// The calls that change files, read them, lock them or say which file another call means. One that
/// changes a file and is missing here shows when the disk of the model differs from the real folder in
/// the end.
const CALLS: &str = "open,openat,openat2,creat,close,dup,dup2,dup3,fcntl,lseek,\
    read,readv,pread64,write,writev,pwrite64,pwritev,pwritev2,copy_file_range,sendfile,splice,\
    truncate,ftruncate,fallocate,fsync,fdatasync,sync,syncfs,flock,\
    link,linkat,rename,renameat,renameat2,unlink,unlinkat,rmdir,mkdir,mkdirat,symlink,symlinkat,\
    mmap,io_uring_setup";

/// An error that the system returns instead of doing a call.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Refusal {
    pub call: String,
    /// Only the call with this number in its thread, counted from one, or each of them. A drive that
    /// does not know a lock does not know the later ones either.
    pub number: Option<u64>,
    pub error: &'static str,
}

/// Instead of an error: the program ends before the call.
pub const KILLED: &str = "EIO:signal=SIGKILL";

/// Writes these calls of a program to the log.
fn strace(log: &Path, calls: &str, signal: &str) -> Command {
    let mut strace = Command::new("strace");
    strace
        .args(["-f", "-qq", "-xx", "-a", "1", "-s", "67108864"])
        .args(["-e", signal, "-e", "raw=read,readv,pread64"])
        .args(["-e", &format!("trace={calls}"), "-o"])
        .arg(log);
    strace
}

/// Runs a command and writes its calls to the log.
pub fn record(log: &Path, refusals: &[Refusal], command: &Command) -> Result<()> {
    let mut strace = strace(log, CALLS, "signal=none");
    // That is faster, but then strace does not send the signal that kills a program.
    if !refusals.iter().any(|refusal| refusal.error == KILLED) {
        strace.arg("--seccomp-bpf");
    }
    for refusal in refusals {
        strace.args(["-e", &format!("inject={}", injection(refusal))]);
    }
    // If `strace` does not start, the log of an earlier program must not stand for this one.
    fs::write(log, "")?;
    // The command can fail because of a refusal. What it reports about its saves counts.
    let output = wrap(strace, command)
        .output()
        .map_err(|error| format!("These tests need strace: {error}"))?;
    if log.metadata()?.len() == 0 {
        return Err(format!("no log: {}", String::from_utf8_lossy(&output.stderr)).into());
    }
    // A save may fail because of a refused call, but it must not panic.
    let said = String::from_utf8_lossy(&output.stderr);
    if let Some(panic) = said.lines().find(|line| line.contains("panicked at")) {
        return Err(fault(panic));
    }
    // `strace` ends as the command has ended.
    let status = output.status;
    let mut numbered = refusals.iter().filter(|refusal| refusal.number.is_some());
    let as_wanted = match status.signal() {
        Some(signal) => signal == 9 && numbered.any(|refusal| refusal.error == KILLED),
        None => status.success() || numbered.any(|refusal| refusal.error != KILLED),
    };
    as_wanted.then_some(()).ok_or_else(|| gave_up(status))
}

/// A program that stands still after some of its calls.
pub struct Stopped<'a> {
    log: &'a Path,
    strace: Child,
    /// How many of its stops have ended.
    woken: usize,
}

impl<'a> Stopped<'a> {
    /// None if the program has ended without this call. No call with this name may be refused.
    pub fn after(
        log: &'a Path,
        refusals: &[Refusal],
        call: &str,
        number: u64,
        command: &Command,
    ) -> Result<Option<Self>> {
        let mut calls: Vec<_> = refusals.iter().map(injection).collect();
        calls.push(format!("{call}:signal=SIGSTOP:when={number}"));
        Self::after_any(log, &calls, command)
    }

    /// Stands still after each of these calls, or refuses them. They are written as `strace` wants
    /// them.
    pub fn after_any(log: &'a Path, calls: &[String], command: &Command) -> Result<Option<Self>> {
        fs::write(log, "")?;
        let names = calls.iter().filter_map(|call| call.split(':').next());
        let traced = [CALLS].into_iter().chain(names).collect::<Vec<_>>();
        // With `--seccomp-bpf` strace does not send the signal.
        let mut strace = strace(log, &traced.join(","), "signal=SIGSTOP");
        for call in calls {
            strace.args(["-e", &format!("inject={call}")]);
        }
        let strace = wrap(strace, command).stdout(Stdio::null()).spawn()?;
        let mut stopped = Self {
            log,
            strace,
            woken: 0,
        };
        Ok(stopped.go_on_to(1)?.then_some(stopped))
    }

    /// Ends the program where it stands.
    pub fn kill(mut self) -> Result<()> {
        let log = fs::read_to_string(self.log)?;
        let thread = stops(&log).pop().ok_or("no stop")?;
        if !signal("KILL", thread)? {
            return Err("the program had already ended".into());
        }
        self.strace.wait()?;
        Ok(())
    }

    /// Lets the program go on until it stands still for this time, counted from one. False if it
    /// has ended before.
    pub fn go_on_to(&mut self, stop: usize) -> Result<bool> {
        let start = Instant::now();
        loop {
            let ended = self.strace.try_wait()?;
            let log = fs::read_to_string(self.log)?;
            if let Some(status) = ended {
                // Without a line `strace` has not even started the program.
                if log.is_empty() {
                    return Err("no log, strace did not start".into());
                }
                if !status.success() {
                    return Err(gave_up(status));
                }
            }
            let stops = stops(&log);
            if stops.len() >= stop {
                return Ok(true);
            }
            if ended.is_some() {
                return Ok(false);
            }
            // Once for each stop: a second signal could take back the next stop before it begins.
            if let Some(thread) = stops.last()
                && stops.len() > self.woken
            {
                self.woken = stops.len();
                signal("CONT", thread)?;
            }
            if start.elapsed() > Duration::from_secs(120) {
                return Err("the program stands still for good".into());
            }
            thread::sleep(Duration::from_micros(500));
        }
    }

    /// Lets the program go on, and waits until it has ended. Each of its threads counts its own
    /// calls and can stop all of them again.
    pub fn go_on(mut self) -> Result<()> {
        self.go_on_to(usize::MAX).map(|_| ())
    }
}

impl Drop for Stopped<'_> {
    /// A test that fails leaves no program behind that stands still for good.
    fn drop(&mut self) {
        if let Ok(None) = self.strace.try_wait() {
            let log = fs::read_to_string(self.log).unwrap_or_default();
            if let Some(thread) = stops(&log).last() {
                signal("KILL", thread).ok();
            }
            self.strace.kill().ok();
            self.strace.wait().ok();
        }
    }
}

/// No signal reaches the one that stopped first once it has ended.
#[test]
#[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
fn wakes_the_one_that_stopped_last() -> Result<()> {
    let folder = crate::Directory::new("wakes")?;
    let (log, root) = (folder.beside("log"), folder.root());
    let mut command = Command::new("sh");
    let two = "(echo > \"$1/one\"); (echo > \"$1/two\")";
    command.args(["-c", two, "sh"]).arg(&root);
    let stopped = Stopped::after(&log, &[], "write", 1, &command)?;
    stopped.ok_or("no stop")?.go_on()?;
    let log = fs::read_to_string(log)?;
    let stops = log.lines();
    let stops = stops.filter_map(|line| line.strip_suffix(" --- stopped by SIGSTOP ---"));
    let stops: Vec<_> = stops.collect();
    assert!(stops.len() == 2 && stops[0] != stops[1], "{log}");
    assert!(root.join("two").try_exists()?);
    Ok(())
}

/// False if the program has already ended.
fn signal(name: &str, thread: &str) -> Result<bool> {
    let status = Command::new("sh")
        .args(["-c", "kill -\"$1\" \"$2\"", "sh", name, thread])
        .stderr(Stdio::null())
        .status()?;
    Ok(status.success())
}

/// The thread of each call after which the whole program stood still.
fn stops(log: &str) -> Vec<&str> {
    let (mut stops, mut signalled) = (Vec::new(), None);
    for line in log.lines() {
        let Some((thread, text)) = line.split_once(" --- ") else {
            continue;
        };
        if text.starts_with("SIGSTOP {") {
            signalled = Some(thread);
        } else if text == "stopped by SIGSTOP ---" && signalled == Some(thread) {
            stops.extend(signalled.take());
        }
    }
    stops
}

/// How `strace` wants a refusal.
fn injection(refusal: &Refusal) -> String {
    let Refusal {
        call,
        number,
        error,
    } = refusal;
    let has_no_locks = call == "flock" && *error == "EOPNOTSUPP";
    let later = if has_no_locks { "+" } else { "" };
    let when = number.map_or(String::new(), |number| format!(":when={number}{later}"));
    format!("{call}:error={error}{when}")
}

/// Lets `strace` run a command.
fn wrap(mut strace: Command, command: &Command) -> Command {
    strace.arg(command.get_program()).args(command.get_args());
    for (name, value) in command.get_envs() {
        if let Some(value) = value {
            strace.env(name, value);
        }
    }
    strace
}

/// A call that had something to do with the folder.
#[derive(Clone, Debug, Default)]
pub struct Call {
    pub name: String,
    /// Which call of this name it is in its thread, counted from one.
    pub number: u64,
    /// Whether it changed something or made something safe.
    pub changes: bool,
    pub refused: bool,
    /// For the report of a fault.
    pub text: String,
}

/// Where the next byte of an open file goes. Copies of a descriptor share it.
struct Opened {
    file: Id,
    position: usize,
}

pub struct Replay<'a> {
    root: &'a str,
    /// The file where the program reports its saves.
    report: &'a str,
    pub disk: Disk,
    descriptors: HashMap<i64, usize>,
    opened: Vec<Opened>,
    reports: Vec<i64>,
    counts: HashMap<(String, String), u64>,
    /// From the start of the first program on, a crash can undo what is not synced.
    started: bool,
}

/// What a line of the log meant.
pub enum Step {
    Call(Call),
    /// The program has said something about its save.
    Report(String),
}

impl<'a> Replay<'a> {
    pub fn new(
        root: &'a str,
        report: &'a str,
        tree: &BTreeMap<String, Option<Vec<u8>>>,
    ) -> Result<Self> {
        Ok(Self {
            root,
            report,
            disk: Disk::new(tree)?,
            descriptors: HashMap::new(),
            opened: Vec::new(),
            reports: Vec::new(),
            counts: HashMap::new(),
            started: false,
        })
    }

    /// Repeats all calls of a program and lets `each` look at the disk after every one of them.
    pub fn run(
        &mut self,
        log: &Path,
        mut each: impl FnMut(&Disk, Step) -> Result<()>,
    ) -> Result<()> {
        // An earlier program has ended, and its files are closed.
        self.descriptors.clear();
        self.reports.clear();
        self.counts.clear();
        let mut unfinished = HashMap::new();
        for line in BufReader::new(File::open(log)?).split(b'\n') {
            let line = String::from_utf8(line?)?;
            let (thread, line) = line.split_once(' ').ok_or("a line without a thread")?;
            let line = line.trim_start();
            if line.starts_with("+++") || line.starts_with("---") {
                continue;
            }
            if let Some(start) = line.strip_suffix(" <unfinished ...>") {
                unfinished.insert(thread.to_owned(), start.to_owned());
                continue;
            }
            let line = match line.strip_prefix("<... ") {
                Some(rest) => {
                    let (_, rest) = rest
                        .split_once(" resumed>")
                        .ok_or("a line without a call")?;
                    unfinished.remove(thread).ok_or("a call without a start")? + rest
                }
                None => line.to_owned(),
            };
            let step = self
                .step(thread, &line)
                .map_err(|error| -> Box<dyn Error> {
                    let start: String = line.chars().take(300).collect();
                    format!("{error} in {start}").into()
                })?;
            if !self.started && matches!(&step, Some(Step::Report(text)) if text == "start") {
                self.started = true;
                self.disk.settle();
            }
            if let Some(step) = step {
                each(&self.disk, step)?;
            }
        }
        Ok(())
    }

    fn step(&mut self, thread: &str, line: &str) -> Result<Option<Step>> {
        let (name, rest) = line.split_once('(').ok_or("no call")?;
        let (arguments, result) = rest.rsplit_once(") = ").ok_or_else(|| {
            // The program ended in this call.
            format!("{name} without a result")
        })?;
        let number = self.counts.entry((thread.to_owned(), name.to_owned()));
        let number = number.and_modify(|count| *count += 1).or_insert(1);
        let number = *number;
        if result.starts_with('?') {
            // The program was killed before this call, or a signal has ended the call early and the
            // system repeats it later. Should it have changed something after all, then the real
            // folder differs from that of the model. A sync without a result promises nothing.
            return Ok(None);
        }
        let refused = result.ends_with("(INJECTED)");
        let value = result.split(' ').next().unwrap_or_default();
        let arguments = split(arguments);
        let done = integer(value)?;
        let Some((changes, text)) = self.apply(name, &arguments, done)? else {
            return Ok(None);
        };
        if let Some(report) = text.strip_prefix("report ") {
            return Ok(Some(Step::Report(report.to_owned())));
        }
        let failed = if done < 0 {
            let error = result.split(' ').nth(1).unwrap_or("error");
            format!(" fails with {error}")
        } else {
            String::new()
        };
        Ok(Some(Step::Call(Call {
            name: name.to_owned(),
            number,
            changes: changes && done >= 0,
            refused,
            text: format!("{name} {text}{failed}"),
        })))
    }

    /// Does a call that returned `done`. Returns whether it changes files and its description, or
    /// nothing if it has nothing to do with the folder.
    #[expect(clippy::too_many_lines, reason = "one arm for each call")]
    fn apply(
        &mut self,
        name: &str,
        arguments: &[&str],
        done: i64,
    ) -> Result<Option<(bool, String)>> {
        let ok = done >= 0;
        let argument = |place: usize| arguments.get(place).copied().ok_or("too few arguments");
        let descriptor = |place: usize| integer(argument(place)?);
        let size = |place: usize| Ok::<_, Box<dyn Error>>(usize::try_from(descriptor(place)?)?);
        Ok(match name {
            "open" | "openat" | "creat" => {
                let (path, flags) = match name {
                    "openat" => (self.path(Some(argument(0)?), argument(1)?)?, argument(2)?),
                    "open" => (self.path(None, argument(0)?)?, argument(1)?),
                    _ => (self.path(None, argument(0)?)?, "O_WRONLY|O_CREAT|O_TRUNC"),
                };
                if ok {
                    self.descriptors.remove(&done);
                    self.reports.retain(|report| *report != done);
                }
                let path = match path {
                    Place::Inside(path) => path,
                    Place::Report => {
                        if ok {
                            self.reports.push(done);
                        }
                        return Ok(None);
                    }
                    Place::Outside => return Ok(None),
                };
                let has = |flag: &str| flags.split('|').any(|own| own == flag);
                if has("O_TMPFILE") || has("O_APPEND") {
                    return Err("unknown flag".into());
                }
                let mut changes = has("O_CREAT") || has("O_TRUNC");
                if ok {
                    let found = self.disk.find(&path);
                    changes &= found.is_none() || has("O_TRUNC");
                    let file = match found {
                        Some(file) => file,
                        None if has("O_CREAT") => self.disk.create(&path, false)?,
                        None => return Err("opens an unknown file".into()),
                    };
                    if has("O_TRUNC") {
                        self.disk.set_length(file, 0);
                    }
                    self.descriptors.insert(done, self.opened.len());
                    self.opened.push(Opened { file, position: 0 });
                }
                let new = if has("O_CREAT") { " new" } else { "" };
                Some((changes, format!("{path}{new}")))
            }
            "close" => {
                let closed = descriptor(0)?;
                self.reports.retain(|report| *report != closed);
                let opened = self.descriptors.remove(&closed);
                opened.map(|opened| (false, self.name_of(self.opened[opened].file)))
            }
            "dup" | "dup2" | "dup3" | "fcntl" => {
                if name == "fcntl" && !argument(1)?.starts_with("F_DUPFD") || !ok {
                    return Ok(None);
                }
                match self.descriptors.get(&descriptor(0)?).copied() {
                    Some(opened) => self.descriptors.insert(done, opened),
                    None => self.descriptors.remove(&done),
                };
                None
            }
            "lseek" | "read" | "readv" | "pread64" => {
                let Some(opened) = self.descriptors.get(&descriptor(0)?).copied() else {
                    return Ok(None);
                };
                if ok {
                    match name {
                        "lseek" => self.opened[opened].position = usize::try_from(done)?,
                        "pread64" => {}
                        _ => self.opened[opened].position += usize::try_from(done)?,
                    }
                }
                Some((false, self.name_of(self.opened[opened].file)))
            }
            "write" | "pwrite64" => {
                if self.reports.contains(&descriptor(0)?) {
                    if !ok {
                        return Ok(None);
                    }
                    let text = String::from_utf8(string(argument(1)?)?)?;
                    return Ok(Some((false, format!("report {}", text.trim()))));
                }
                let Some(opened) = self.descriptors.get(&descriptor(0)?).copied() else {
                    return Ok(None);
                };
                let file = self.opened[opened].file;
                let mut start = self.opened[opened].position;
                if name == "pwrite64" {
                    start = size(3)?;
                }
                let mut count = 0;
                if ok {
                    let bytes = string(argument(1)?)?;
                    count = usize::try_from(done)?;
                    let written = bytes.get(..count).ok_or("the log lacks bytes")?;
                    self.disk.write(file, start, written);
                    if name == "write" {
                        self.opened[opened].position += count;
                    }
                }
                let text = format!("{} {count} bytes at {start}", self.name_of(file));
                Some((true, text))
            }
            "copy_file_range" | "sendfile" => {
                let (from, to, place) = if name == "sendfile" {
                    (descriptor(1)?, descriptor(0)?, 2)
                } else {
                    (descriptor(0)?, descriptor(2)?, 1)
                };
                let from = self.descriptors.get(&from).copied();
                let Some(to) = self.descriptors.get(&to).copied() else {
                    return match (from, ok) {
                        (Some(_), true) => Err("a copy to an unknown place".into()),
                        _ => Ok(None),
                    };
                };
                let file = self.opened[to].file;
                let count = usize::try_from(done).unwrap_or_default();
                let start = self.opened[to].position;
                if ok {
                    let from = from.ok_or("a copy from an unknown file")?;
                    if argument(place)? != "NULL"
                        || name == "copy_file_range" && argument(3)? != "NULL"
                    {
                        return Err("a copy with places".into());
                    }
                    let first = self.opened[from].position;
                    let source = &self.disk.files[self.opened[from].file].live;
                    let bytes = source[first..first + count].to_vec();
                    self.disk.write(file, start, &bytes);
                    self.opened[from].position += count;
                    self.opened[to].position += count;
                }
                let text = format!("{} {count} bytes at {start}", self.name_of(file));
                Some((count > 0, text))
            }
            "flock" => {
                let Some(opened) = self.descriptors.get(&descriptor(0)?).copied() else {
                    return Ok(None);
                };
                let name = self.name_of(self.opened[opened].file);
                Some((false, format!("{name} {}", argument(1)?)))
            }
            "ftruncate" | "fsync" | "fdatasync" => {
                let Some(opened) = self.descriptors.get(&descriptor(0)?).copied() else {
                    return Ok(None);
                };
                let file = self.opened[opened].file;
                let mut text = self.name_of(file);
                if name == "ftruncate" {
                    text = format!("{text} to {} bytes", size(1)?);
                }
                match (name, ok) {
                    ("ftruncate", true) => self.disk.set_length(file, size(1)?),
                    ("ftruncate", false) => {}
                    (_, true) => self.disk.sync(file),
                    (_, false) => self.disk.fail_sync(file),
                }
                Some((true, text))
            }
            "link" | "linkat" | "rename" | "renameat" | "renameat2" => {
                let (from, to) = if matches!(name, "link" | "rename") {
                    (
                        self.path(None, argument(0)?)?,
                        self.path(None, argument(1)?)?,
                    )
                } else {
                    (
                        self.path(Some(argument(0)?), argument(1)?)?,
                        self.path(Some(argument(2)?), argument(3)?)?,
                    )
                };
                let (from, to) = match (from, to) {
                    (Place::Inside(from), Place::Inside(to)) => (from, to),
                    (Place::Outside, Place::Outside) => return Ok(None),
                    _ => return Err("a name that leaves the folder".into()),
                };
                let exchange = name == "renameat2" && argument(4)?.contains("RENAME_EXCHANGE");
                if ok && name.starts_with("link") {
                    self.disk.link(&from, &to)?;
                } else if ok {
                    self.disk.rename(&from, &to, exchange)?;
                }
                let arrow = if exchange { "<->" } else { "->" };
                Some((true, format!("{from} {arrow} {to}")))
            }
            "unlink" | "rmdir" | "unlinkat" | "mkdir" | "mkdirat" => {
                let path = if name.ends_with("at") {
                    self.path(Some(argument(0)?), argument(1)?)?
                } else {
                    self.path(None, argument(0)?)?
                };
                let Place::Inside(path) = path else {
                    return Ok(None);
                };
                if ok && name.starts_with("mkdir") {
                    self.disk.create(&path, true)?;
                } else if ok {
                    self.disk.remove(&path)?;
                }
                Some((true, path))
            }
            "mmap" => {
                let writes = argument(2)?.contains("PROT_WRITE");
                let file = integer(argument(4)?).unwrap_or(-1);
                if ok
                    && writes
                    && !argument(3)?.contains("MAP_PRIVATE")
                    && self.descriptors.contains_key(&file)
                {
                    return Err("the model does not know writes through memory".into());
                }
                None
            }
            // A kernel without them lets the program take another way.
            _ if !ok => None,
            // These write to another program or to the terminal.
            "writev" | "pwritev" | "pwritev2" | "fallocate"
                if !self.descriptors.contains_key(&descriptor(0)?) =>
            {
                None
            }
            _ => return Err("the model does not know this call".into()),
        })
    }

    fn path(&self, folder: Option<&str>, path: &str) -> Result<Place> {
        if !path.starts_with('"') {
            return Ok(Place::Outside);
        }
        let path = String::from_utf8(string(path)?)?;
        if path == self.report {
            return Ok(Place::Report);
        }
        if Path::new(&path) == Path::new(self.root).with_file_name(LINK) {
            return Ok(Place::Inside(DATABASE.to_owned()));
        }
        if path.starts_with('/') {
            return Ok(match path.strip_prefix(self.root) {
                Some("") => Place::Inside(String::new()),
                Some(rest) if rest.starts_with('/') => Place::Inside(rest[1..].to_owned()),
                _ => Place::Outside,
            });
        }
        let folder = folder.and_then(|folder| integer(folder).ok());
        Ok(
            match folder.and_then(|folder| self.descriptors.get(&folder)) {
                Some(opened) => {
                    let folder = self.name_of(self.opened[*opened].file);
                    Place::Inside(
                        format!("{folder}/{path}")
                            .trim_start_matches('/')
                            .to_owned(),
                    )
                }
                None => Place::Outside,
            },
        )
    }

    /// A name that the file has now.
    fn name_of(&self, file: Id) -> String {
        let (mut file, mut path) = (file, String::new());
        while file != ROOT {
            let found = self.disk.names.iter().find(|(_, own)| **own == file);
            let Some(((folder, name), _)) = found else {
                return format!("(deleted)/{path}");
            };
            path = if path.is_empty() {
                name.clone()
            } else {
                format!("{name}/{path}")
            };
            file = *folder;
        }
        path
    }
}

enum Place {
    Inside(String),
    Report,
    Outside,
}

/// A number as strace writes it, also in front of a comment.
fn integer(text: &str) -> Result<i64> {
    let text = text.split(' ').next().unwrap_or_default();
    Ok(match text.strip_prefix("0x") {
        Some(digits) => u64::from_str_radix(digits, 16)?.cast_signed(),
        None => text.parse()?,
    })
}

/// The arguments of a call. Their strings hold only the digits of their bytes.
fn split(arguments: &str) -> Vec<&str> {
    let (mut depth, mut start, mut found) = (0, 0, Vec::new());
    for (place, byte) in arguments.bytes().enumerate() {
        match byte {
            b'[' | b'{' | b'(' => depth += 1,
            b']' | b'}' | b')' => depth -= 1,
            b',' if depth == 0 => {
                found.push(arguments[start..place].trim());
                start = place + 1;
            }
            _ => {}
        }
    }
    found.push(arguments[start..].trim());
    found
}

/// The bytes of a string like `"\x2f\x74"`.
fn string(text: &str) -> Result<Vec<u8>> {
    let digits = text
        .strip_prefix('"')
        .and_then(|text| text.strip_suffix('"'))
        .ok_or("no whole string")?;
    let digit = |byte: u8| char::from(byte).to_digit(16).ok_or("no digit");
    digits
        .as_bytes()
        .chunks(4)
        .map(|byte| match *byte {
            [b'\\', b'x', high, low] => Ok(u8::try_from(digit(high)? * 16 + digit(low)?)?),
            _ => Err("no byte".into()),
        })
        .collect()
}
