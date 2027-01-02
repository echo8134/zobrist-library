//! Whether a save can lose a game.
//!
//! Each test lets a program of its own save something and records every call that it makes. From
//! these it builds the disks that a crash at any moment can leave (see [`disk`]), opens the files
//! on them with the library and compares every game with what the player had. All earlier games
//! have to be there at any time, and the new ones as soon as the library has reported the save.
//! Then the same save runs again and again, and each time the system refuses another call.
//!
//! `scripts/crash-tests.py COMMIT` runs all of it for any commit. The tests of every pull request
//! try fewer states. `expected.tsv` says how many there have to be at least. To show that these
//! tests notice a mistake, `scripts/crash-tests.py COMMIT 'fault/*'` puts those in `faults/` into
//! the library one at a time.
#![cfg(unix)]

mod crashes;
mod damaged;
mod disk;
mod killed;
mod plan;
mod refused;
mod stopped;
mod trace;

use std::collections::BTreeMap;
use std::error::Error;
use std::fmt::Display;
use std::fs::{self, OpenOptions};
use std::io::{Read as _, Write as _};
use std::os::unix::fs::FileExt as _;
use std::os::unix::process::{CommandExt as _, ExitStatusExt as _};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::{env, process};

use plan::{Action, Files, Plan, Saved};

type Result<T, E = Box<dyn Error>> = std::result::Result<T, E>;

/// Says to the program that is recorded or killed what it has to do.
const PLAN: &str = "ZOBRIST_CRASH_PLAN";
const ROOT: &str = "ZOBRIST_CRASH_ROOT";
const REPORT: &str = "ZOBRIST_CRASH_REPORT";
/// So many calls of each kind does a saving program make before it starts to save.
const UNCOUNTED: u64 = 200;
/// The file for the counts of each test.
const RESULTS: &str = "ZOBRIST_CRASH_RESULTS";
/// Set for the full run.
const FULL: &str = "ZOBRIST_CRASH_FULL";
/// The commit of the library that the full run has built this from.
const COMMIT: Option<&str> = option_env!("ZOBRIST_CRASH_COMMIT");

/// A small random number generator whose numbers are the same on every run.
struct Random(u64);

impl Random {
    fn new(seed: u64) -> Self {
        Self(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) ^ 0x5851_f42d_4c95_7f2d)
    }

    /// A number below this one, which is not zero.
    fn below(&mut self, end: usize) -> usize {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut mixed = self.0;
        mixed = (mixed ^ mixed >> 30).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        mixed = (mixed ^ mixed >> 27).wrapping_mul(0x94d0_49bb_1331_11eb);
        mixed ^= mixed >> 31;
        usize::try_from(mixed % end as u64).unwrap_or_default()
    }
}

/// A folder of its own, and one beside it for what is not the player's. Another program removes it
/// as soon as this one ends, also when somebody stops it.
struct Directory(PathBuf, Child);

impl Directory {
    fn new(test: &str) -> Result<Self> {
        let name = format!("zobrist-crash-{}-{}", test.replace('/', "-"), process::id());
        // The files of the large tests would fill a temporary folder that lies in memory. What a
        // saving program only prepares must not be a part of its recording.
        let parent = if test.ends_with("large") || test.starts_with("earlier") {
            PathBuf::from(env!("CARGO_TARGET_TMPDIR"))
        } else {
            env::temp_dir()
        };
        let path = parent.join(name);
        fs::create_dir(&path)?;
        let path = path.canonicalize()?;
        // Its input ends with this program.
        let cleaner = Command::new("sh")
            .args(["-c", "read -r _; rm -rf -- \"$1\"", "sh"])
            .arg(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            // A signal for all programs of this test must not reach it.
            .process_group(0)
            .spawn()?;
        fs::create_dir(path.join("root"))?;
        Ok(Self(path, cleaner))
    }

    /// Where the player's files lie.
    fn root(&self) -> PathBuf {
        self.0.join("root")
    }

    fn beside(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Directory {
    fn drop(&mut self) {
        drop(self.1.stdin.take());
        self.1.wait().ok();
    }
}

/// The bytes of all files below a folder by their path. Folders have none and come first.
type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn read_tree(root: &Path) -> Result<Tree> {
    fn read(folder: &Path, path: &str, tree: &mut Tree) -> Result<()> {
        for entry in fs::read_dir(folder)? {
            let entry = entry?;
            let name = entry.file_name().into_string().map_err(|_| "a name")?;
            let path = format!("{path}{name}");
            if entry.file_type()?.is_dir() {
                tree.insert(path.clone(), None);
                read(&entry.path(), &format!("{path}/"), tree)?;
            } else {
                tree.insert(path, Some(fs::read(entry.path())?));
            }
        }
        Ok(())
    }
    let mut tree = Tree::new();
    read(root, "", &mut tree)?;
    Ok(tree)
}

/// Lets the folder hold exactly these files.
fn write_tree(root: &Path, tree: &Tree) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?;
        if entry.file_type()?.is_dir() {
            fs::remove_dir_all(entry.path())?;
        } else {
            fs::remove_file(entry.path())?;
        }
    }
    for (path, bytes) in tree {
        match bytes {
            Some(bytes) => fs::write(root.join(path), bytes)?,
            None => fs::create_dir(root.join(path))?,
        }
    }
    Ok(())
}

/// The program that saves, as another process.
fn saver(plan: &str, root: &Path, report: &Path) -> Result<Command> {
    let mut command = Command::new(env::current_exe()?);
    command
        .args(["--exact", "saves", "--ignored", "--nocapture"])
        .env(PLAN, plan)
        .env(ROOT, root)
        .env(REPORT, report)
        // Some files wait there before they are copied beside the player's.
        .env("TMPDIR", root.join("tmp"));
    Ok(command)
}

/// From here on this program can neither exchange two files nor give one a name that is free only, as
/// in the simplest network folders. `strace` would slow several programs down that save at once.
#[cfg(target_os = "linux")]
fn refuse_exchanges() -> Result<()> {
    use seccompiler::{
        BpfProgram, SeccompAction, SeccompCmpArgLen, SeccompCmpOp, SeccompCondition, SeccompFilter,
        SeccompRule,
    };

    let with_flags = SeccompCondition::new(4, SeccompCmpArgLen::Dword, SeccompCmpOp::Ne, 0)?;
    let with_flags = SeccompRule::new(vec![with_flags])?;
    let filter = SeccompFilter::new(
        [
            (libc::SYS_linkat, vec![]),
            (libc::SYS_renameat2, vec![with_flags]),
        ]
        .into(),
        SeccompAction::Allow,
        SeccompAction::Errno(libc::EINVAL.unsigned_abs()),
        env::consts::ARCH.try_into()?,
    )?;
    seccompiler::apply_filter(&BpfProgram::try_from(filter)?)?;
    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn refuse_exchanges() -> Result<()> {
    Err("only Linux can refuse a call".into())
}

/// Adds a line for the test that waits for this program.
fn report(line: &str) -> Result<()> {
    let path = env::var_os(REPORT).ok_or("no report")?;
    // One write, so that the line is there whole or not at all.
    let mut file = OpenOptions::new().append(true).open(path)?;
    file.write_all(format!("{line}\n").as_bytes())?;
    Ok(())
}

/// Not a test. The others run this as a program of its own.
#[test]
#[ignore = "the other tests run it"]
fn saves() -> Result<()> {
    let name = env::var(PLAN)?;
    let root = PathBuf::from(env::var_os(ROOT).ok_or("no folder")?);
    if let Some(name) = name.strip_prefix("killed ") {
        return killed::save_endlessly(name, &root);
    }
    let plan = Plan::named(&name)?;
    let expected = plan.expected()?;
    // A refusal names a call by its number in any thread. The first ones of the main thread belong
    // to the start of the program, so this thread leaves their numbers behind.
    for _ in 0..UNCOUNTED {
        let mut nothing = OpenOptions::new()
            .read(true)
            .write(true)
            .open("/dev/null")?;
        nothing.write_all(b"0")?;
        nothing.read_to_end(&mut Vec::new())?;
        nothing.read_at(&mut [0], 0)?;
    }
    // The files were written one by one for this run, so these two are not the same yet. Or another
    // program was halted, and the player gives its file a second name.
    if let Some(Action::Link(name, other)) = plan.prepare.last() {
        fs::remove_file(root.join(other)).ok();
        fs::hard_link(root.join(name), root.join(other))?;
    }
    report("start")?;
    for (step, files) in plan.steps.iter().zip(&expected) {
        if save(step, &root, files)? {
            continue;
        }
        if let Some(instead) = &plan.instead
            && plan::is_unchanged(&root, files)
        {
            save(instead, &root, files)?;
        }
        break;
    }
    Ok(())
}

/// Saves and reports what the library says. Returns false if the save has failed.
fn save(step: &Action, root: &Path, files: &Files) -> Result<bool> {
    let saved = step.run(root, files);
    let said = match &saved {
        Ok(Saved::Done) => "done".to_owned(),
        Ok(Saved::Warned(why)) => {
            let report = env::var_os(REPORT).ok_or("no report")?;
            fs::write(Path::new(&report).with_extension("warning"), why)?;
            "warned".to_owned()
        }
        // The player sees the game and goes on.
        Ok(Saved::Unsynced(why)) => format!("unsynced {why}"),
        Err(error) => format!("failed {error}"),
    };
    report(&said.replace('\n', " "))?;
    Ok(saved.is_ok())
}

/// The library has lost or changed a game, or could do so. Every other error means that a test
/// could not tell.
fn fault(problem: impl Display) -> Box<dyn Error> {
    format!("{FAULT} {problem}").into()
}
const FAULT: &str = "FAULT:";

/// Why a program that should have gone on has ended. Nobody can tell what it would have done if
/// somebody else has ended it, as the system does when memory runs out, or if `strace` itself has
/// failed. Everything else is its own doing, also the signal of an abort.
fn gave_up(status: ExitStatus) -> Box<dyn Error> {
    /// SIGHUP, SIGINT, SIGKILL and SIGTERM on every system.
    const FROM_OUTSIDE: [i32; 4] = [1, 2, 9, 15];
    let was_ended = (status.signal()).is_some_and(|signal| FROM_OUTSIDE.contains(&signal));
    if was_ended || status.code() == Some(1) {
        return format!("somebody else has ended the program with {status}").into();
    }
    fault(format!("the program ended by itself with {status}"))
}

/// How many of each thing a test has tried.
type Counts = BTreeMap<&'static str, u64>;

/// Ends a test. It fails as well if it has tried less than `expected.tsv` says. The full run also
/// gets a line with the commit, the test, how it ended and its counts or its problem.
fn conclude(test: &str, tried: Result<Counts>) -> Result<()> {
    let ended = tried.and_then(|counts| enough(test, &counts).map(|()| counts));
    if let Some(path) = env::var_os(RESULTS) {
        let commit = COMMIT.unwrap_or("unknown");
        let line = match &ended {
            Ok(counts) => {
                let counts = counts.iter().map(|(what, count)| format!("{what}={count}"));
                let counts: Vec<_> = counts.collect();
                format!("{commit}\t{test}\tpassed\t{}\n", counts.join(" "))
            }
            Err(problem) => {
                let problem = problem.to_string().replace(['\n', '\t'], " ");
                let how = problem.strip_prefix(FAULT).map_or("failed", |_| "fault");
                format!("{commit}\t{test}\t{how}\t{problem}\n")
            }
        };
        let mut file = OpenOptions::new().append(true).create(true).open(path)?;
        file.write_all(line.as_bytes())?;
    }
    ended.map(|_| ())
}

fn enough(test: &str, counts: &Counts) -> Result<()> {
    let column = if is_full() { 2 } else { 1 };
    let mut lines = include_str!("expected.tsv").lines();
    let line = lines.find(|line| line.split('\t').next() == Some(test));
    let least = line.and_then(|line| line.split('\t').nth(column));
    for least in least.ok_or("expected.tsv lacks this test")?.split(' ') {
        let (what, least) = least.split_once('=').ok_or("expected.tsv lacks a number")?;
        let found = counts.get(what).copied().unwrap_or_default();
        if found < least.parse()? || found == 0 {
            return Err(format!("only {found} {what} instead of {least}: {counts:?}").into());
        }
    }
    Ok(())
}

fn is_full() -> bool {
    env::var_os(FULL).is_some()
}

macro_rules! tests {
    ($(#$attribute:tt $run:path { $($test:ident $name:literal)* })*) => {
        $($(
            #[test]
            #$attribute
            fn $test() -> Result<()> {
                conclude($name, $run($name))
            }
        )*)*

        /// A test that is missing here or there would be skipped in silence.
        #[test]
        fn every_expected_test_is_there() {
            let expected = include_str!("expected.tsv").lines().skip(1);
            let expected: Vec<_> = expected.filter_map(|line| line.split('\t').next()).collect();
            assert_eq!(expected, [$($($name),*),*]);
            $($(assert_eq!(stringify!($test), $name.replace(['/', '-'], "_"));)*)*
        }
    };
}

tests! {
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    crashes::explore {
        create_small "create/small"
        create_index "create/index"
        create_no_links "create/no-links"
        import_small "import/small"
        import_index "import/index"
        append_small "append/small"
        append_index "append/index"
        append_after_crash "append/after-crash"
        append_after_failure "append/after-failure"
        two_names_small "two-names/small"
        batch_small "batch/small"
        batch_new "batch/new"
        batch_index "batch/index"
        copy_games_small "copy-games/small"
        replace_small "replace/small"
        replace_index "replace/index"
        replace_no_exchange "replace/no-exchange"
        replace_after_failure "replace/after-failure"
        copy_small "copy/small"
        copy_index "copy/index"
        merge_small "merge/small"
        backup_small "backup/small"
        backup_index "backup/index"
        upgrade_1 "upgrade/1"
        upgrade_2 "upgrade/2"
        upgrade_3 "upgrade/3"
        upgrade_4 "upgrade/4"
        upgrade_5 "upgrade/5"
        upgrade_index "upgrade/index"
        export_small "export/small"
        pgn_create_small "pgn-create/small"
        pgn_create_no_links "pgn-create/no-links"
        pgn_add_small "pgn-add/small"
        pgn_add_no_exchange "pgn-add/no-exchange"
        pgn_add_after_failure "pgn-add/after-failure"
        pgn_add_many_small "pgn-add-many/small"
        pgn_batch_small "pgn-batch/small"
        pgn_replace_small "pgn-replace/small"
        pgn_delete_small "pgn-delete/small"
        pgn_restore_small "pgn-restore/small"
    }
    #[ignore = "only in the full run"]
    crashes::explore {
        create_large "create/large"
        import_large "import/large"
        append_large "append/large"
        batch_large "batch/large"
        replace_large "replace/large"
        copy_large "copy/large"
        backup_large "backup/large"
        upgrade_large "upgrade/large"
        pgn_add_large "pgn-add/large"
        pgn_replace_large "pgn-replace/large"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    crashes::interrupt {
        interrupted_create "interrupted/create"
        interrupted_upgrade "interrupted/upgrade"
        interrupted_replace "interrupted/replace"
        interrupted_import "interrupted/import"
        interrupted_import_again "interrupted/import-again"
        interrupted_copy_games_again "interrupted/copy-games-again"
        interrupted_added_again "interrupted/added-again"
        interrupted_rewritten_again "interrupted/rewritten-again"
        interrupted_second_name_again "interrupted/second-name-again"
        interrupted_linked "interrupted/linked"
        interrupted_pgn_add "interrupted/pgn-add"
        interrupted_pgn_replace_again "interrupted/pgn-replace-again"
        interrupted_pgn_restore_again "interrupted/pgn-restore-again"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    refused::refuse_folder_sync {
        unsynced_folder_all "unsynced-folder/all"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    refused::refuse_history_sync {
        unsynced_folder_history "unsynced-folder/history"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::save_other_histories {
        unsynced_folder_others "unsynced-folder/others"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::save_with_the_same_key {
        unsynced_folder_same_key "unsynced-folder/same-key"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::stop_at_each_call {
        stopped_create "stopped/create"
        stopped_append "stopped/append"
        stopped_replace "stopped/replace"
        stopped_replace_no_exchange "stopped/replace-no-exchange"
        stopped_copy "stopped/copy"
        stopped_open "stopped/open"
        stopped_open_torn "stopped/open-torn"
        stopped_pgn_create "stopped/pgn-create"
        stopped_pgn_add "stopped/pgn-add"
        stopped_pgn_no_exchange "stopped/pgn-no-exchange"
        stopped_pgn_replace "stopped/pgn-replace"
        stopped_pgn_delete "stopped/pgn-delete"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::save_at_the_last_moment {
        stopped_last_moment "stopped/last-moment"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::stop_without_locks {
        stopped_pgn_no_locks "stopped/pgn-no-locks"
        stopped_pgn_locks_for_first "stopped/pgn-locks-for-first"
        stopped_pgn_locks_for_other "stopped/pgn-locks-for-other"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::export_meanwhile {
        stopped_pgn_export "stopped/pgn-export"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::kill_without_locks {
        killed_pgn_no_locks "killed/pgn-no-locks"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::kill_many_in_a_row {
        killed_pgn_in_a_row "killed/pgn-in-a-row"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "needs strace")]
    stopped::refuse_locks {
        failed_lock_all "failed-lock/all"
    }
    #[cfg(unix)]
    killed::kill {
        killed_database "killed/database"
        killed_pgn "killed/pgn"
    }
    #[ignore = "only in the full run"]
    killed::kill {
        killed_large "killed/large"
    }
    #[cfg(unix)]
    killed::kill_one_of_several {
        several_database "several/database"
        several_pgn "several/pgn"
    }
    #[cfg_attr(not(target_os = "linux"), ignore = "refuses calls as only Linux can")]
    killed::kill_one_of_several {
        several_pgn_no_exchange "several/pgn-no-exchange"
    }
    #[ignore = "only in the full run"]
    killed::fill_disk {
        full_disk_all "full-disk/all"
    }
    #[cfg(unix)]
    damaged::change_every_byte {
        changed_byte_small "changed-byte/small"
        changed_byte_unindexed "changed-byte/unindexed"
        changed_byte_index "changed-byte/index"
        changed_byte_version_1 "changed-byte/version-1"
        changed_byte_version_2 "changed-byte/version-2"
        changed_byte_version_3 "changed-byte/version-3"
        changed_byte_version_4 "changed-byte/version-4"
        changed_byte_version_5 "changed-byte/version-5"
    }
}
