//! Real processes: one that is killed while it saves, several that save at once, and one whose
//! disk is full.

use std::collections::{BTreeMap, BTreeSet};
use std::num::NonZeroU64;
use std::os::unix::process::ExitStatusExt as _;
use std::path::Path;
use std::process::{Child, Command, ExitStatus, Stdio};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use zobrist_core::game::Game;
use zobrist_store::{
    Database, add_pgn_game, append_database_game, replace_database_game, replace_pgn_game,
};

use crate::crashes::{Verdict, read_file};
use crate::plan::{self, Action, DATABASE, Files, PGN, Plan, Saved, game};
use crate::{
    Counts, Directory, PLAN, REPORT, ROOT, Random, Result, fault, gave_up, is_full,
    refuse_exchanges, report, saver, write_tree,
};

/// The saves of one folder before the next one starts with few games again.
const STEPS: u64 = 60;

/// The file of a test, and how it starts.
fn first(kind: &str) -> Result<(&'static str, Action)> {
    let few = |noise| {
        (0..4)
            .map(|number| game(number, 0, noise))
            .collect::<Result<_>>()
    };
    Ok(match kind {
        "pgn" | "pgn-no-exchange" => (PGN, Action::PgnAddMany(PGN, few(0)?)),
        "large" => (DATABASE, Action::Create(DATABASE, few(4_000_000)?)),
        _ => (DATABASE, Action::Create(DATABASE, few(0)?)),
    })
}

/// What the player has after so many steps of this round.
fn files_after(kind: &str, round: u64, steps: u64) -> Result<Files> {
    let (name, action) = first(kind)?;
    let mut files = Files::new();
    action.expect(&mut files)?;
    for step in 0..steps {
        plan::random_action(name, round * 1000 + step, &files)?.expect(&mut files)?;
    }
    Ok(files)
}

/// The program that somebody kills. It saves until then.
pub fn save_endlessly(task: &str, root: &Path) -> Result<()> {
    let task: Vec<_> = task.split(' ').collect();
    let [kind, round, from] = task[..] else {
        return Err("no task".into());
    };
    let (round, from) = (round.parse()?, from.parse()?);
    if let Some(kind) = kind.strip_prefix("both-") {
        return save_beside_others(kind, round, from, root);
    }
    let (name, _) = first(kind)?;
    let mut files = files_after(kind, round, from)?;
    report("start")?;
    for step in from.. {
        let action = plan::random_action(name, round * 1000 + step, &files)?;
        match action.run(root, &files) {
            Ok(Saved::Done) => report("done")?,
            other => return report(&format!("failed {other:?}")),
        }
        action.expect(&mut files)?;
    }
    Ok(())
}

/// A program that dies with this test.
struct Running(Child);

impl Running {
    fn start(task: &str, root: &Path, report: &Path) -> Result<Self> {
        fs::write(report, "")?;
        let mut command = saver(&format!("killed {task}"), root, report)?;
        command.stdout(Stdio::null()).stderr(Stdio::null());
        let mut running = Self(command.spawn()?);
        loop {
            let ended = running.0.try_wait()?;
            // Read after that, so that nothing is missing that a program said before it ended.
            if fs::read_to_string(report)?.starts_with("start\n") {
                return Ok(running);
            }
            if let Some(status) = ended {
                let problem = format!("the program ended before its first save with {status}");
                return Err(problem.into());
            }
            thread::sleep(Duration::from_micros(200));
        }
    }

    /// Fails if the program has given up, because then it has found something wrong.
    fn still_runs(&mut self) -> Result<()> {
        // While Linux writes down the memory of a program after an abort, it still counts as running.
        let state = fs::read_to_string(format!("/proc/{}/status", self.0.id())).unwrap_or_default();
        if state.contains("CoreDumping:\t1") {
            return Err(gave_up(self.0.wait()?));
        }
        match self.0.try_wait()? {
            Some(status) => Err(gave_up(status)),
            None => Ok(()),
        }
    }

    /// Ends the program at once, whatever it does.
    fn kill(mut self) -> Result<()> {
        self.still_runs()?;
        self.0.kill()?;
        self.0.wait()?;
        Ok(())
    }
}

impl Drop for Running {
    fn drop(&mut self) {
        self.0.kill().ok();
        self.0.wait().ok();
    }
}

/// The file that keeps other saves of this PGN file away.
pub fn lock_of(name: &str) -> String {
    format!(".{name}.zobrist-lock")
}

/// Fails if the folder holds a file that nobody asked for. An unfinished save may still have its
/// own folder and the lock of a PGN file.
fn check_folder(root: &Path, name: &str) -> Result<()> {
    for entry in fs::read_dir(root)? {
        let entry = entry?.file_name().into_string().map_err(|_| "a name")?;
        let unfinished = entry.starts_with(".zobrist-") || name == PGN && entry == lock_of(PGN);
        if ![name, "data", "tmp"].contains(&entry.as_str()) && !unfinished {
            return Err(format!("nobody asked for {entry}").into());
        }
    }
    Ok(())
}

fn read(root: &Path, name: &str) -> Result<Vec<Game>> {
    let path = root.join(name);
    if name == PGN {
        return plan::read_pgn(&fs::read(path)?);
    }
    Ok(plan::read_database(&path)?)
}

/// Whether a test kills more programs. On a busy computer most of them can end before their first
/// save, so it goes on until it has seen enough. After ten times as many it gives up and fails.
fn goes_on(name: &str, counts: &Counts, kills: u64) -> bool {
    let killed = counts.get("kills").copied().unwrap_or_default();
    killed < kills || killed < 10 * kills && crate::enough(name, counts).is_err()
}

/// The longest time in microseconds before a program is killed. It is long enough for several saves,
/// and most kills still hit one. On a slow disk, or while the computer is busy, saves take longer
/// than usual.
fn time_to_save(name: &str, kind: &str, task: &str, usual: usize) -> Result<usize> {
    const SAVES: usize = 4;
    let folder = Directory::new(name)?;
    let (root, reports) = (folder.root(), folder.beside("report"));
    fs::create_dir(root.join("tmp"))?;
    first(kind)?.1.run(&root, &Files::new())?;
    let mut running = Running::start(task, &root, &reports)?;
    let start = Instant::now();
    loop {
        let text = fs::read_to_string(&reports)?;
        if text.lines().filter(|line| line.starts_with("done")).count() >= SAVES {
            break;
        }
        running
            .still_runs()
            .map_err(|problem| format!("{problem}, {name}, {text}"))?;
        thread::sleep(Duration::from_micros(200));
    }
    Ok(usize::try_from(start.elapsed().as_micros())?.max(usual))
}

/// Kills a program while it saves, and compares all games each time.
pub fn kill(name: &str) -> Result<Counts> {
    let (_, kind) = name.split_once('/').ok_or("no kind")?;
    let kills = match (is_full(), kind) {
        (true, "large") => 1000,
        (true, _) => 10_000,
        (false, _) => 40,
    };
    let usual = if kind == "large" { 500_000 } else { 20_000 };
    let mut random = Random::new(7);
    let mut counts = Counts::new();
    let mut round = 0;
    while goes_on(name, &counts, kills) {
        let longest = time_to_save(name, kind, &format!("{kind} 0 0"), usual)?;
        let folder = Directory::new(name)?;
        let (root, reports) = (folder.root(), folder.beside("report"));
        fs::create_dir(root.join("tmp"))?;
        let (file, action) = first(kind)?;
        action.run(&root, &Files::new())?;
        let mut step = 0;
        while step < STEPS && goes_on(name, &counts, kills) {
            let running = Running::start(&format!("{kind} {round} {step}"), &root, &reports)?;
            thread::sleep(Duration::from_micros(random.below(longest) as u64));
            let killed = running.kill();
            let text = fs::read_to_string(&reports)?;
            let context = |problem: String| {
                let (from, done) = (step, text.lines().filter(|line| *line == "done").count());
                fault(format!(
                    "{name}, round {round}, step {from} and {done} saves: {problem}"
                ))
            };
            killed.map_err(|problem| {
                format!("{problem}, {name}, round {round} from step {step}, {text}")
            })?;
            // The kill can come before a program that gave up has ended by itself.
            if let Some(failure) = text.lines().find(|line| !["start", "done"].contains(line)) {
                return Err(context(failure.to_owned()));
            }
            let done = step + text.lines().filter(|line| *line == "done").count() as u64;
            let games = read(&root, file).map_err(|error| context(error.to_string()))?;
            let fits = |steps| -> Result<bool> {
                Ok(files_after(kind, round, steps)?[file].games() == games)
            };
            let now = if fits(done)? {
                done
            } else if fits(done + 1)? {
                *counts.entry("saves-without-report").or_default() += 1;
                done + 1
            } else {
                return Err(context(format!(
                    "{} games that nobody saved so",
                    games.len()
                )));
            };
            check_folder(&root, file).map_err(|error| context(error.to_string()))?;
            if file == PGN {
                let expected = files_after(kind, round, now)?;
                plan::check_history(&root, file, &expected[file])
                    .map_err(|error| context(error.to_string()))?;
            }
            *counts.entry("kills").or_default() += 1;
            *counts.entry("saves").or_default() += now - step;
            step = now;
        }
        round += 1;
    }
    Ok(counts)
}

/// The version of a game after it was added, and after it was replaced.
const VERSIONS: [u64; 2] = [1, 2];

fn own_game(writer: u64, number: u64, version: u64) -> Result<Game> {
    game(writer * 100_000 + number, version, 30)
}

/// Adds games and replaces each of them once, while others do the same in this file. After every
/// save it looks for its game in the file that it named.
fn save_beside_others(kind: &str, writer: u64, from: u64, root: &Path) -> Result<()> {
    let (name, _) = first(kind)?;
    let path = root.join(name);
    if kind.ends_with("no-exchange") {
        refuse_exchanges()?;
    }
    report("start")?;
    for number in from.. {
        let mut place = NonZeroU64::MIN;
        for version in VERSIONS {
            let new = own_game(writer, number, version)?;
            let old = own_game(writer, number, VERSIONS[0])?;
            // Another save at the same time is refused. A player would try again.
            loop {
                report(&format!("try {number} {version}"))?;
                let saved = match (name == PGN, version == VERSIONS[0]) {
                    (true, true) => add_pgn_game(&path, &new, None).map(|(number, _)| number),
                    (true, false) => {
                        replace_pgn_game(&path, place, &new, Some(&old), None).map(|_| place)
                    }
                    (false, true) => append_database_game(&path, &new)
                        .map(|stored| NonZeroU64::new(stored.number).unwrap_or(NonZeroU64::MIN)),
                    (false, false) => {
                        let id = Database::open(&path)?.id();
                        replace_database_game(&path, id, place, &new, &old).map(|_| place)
                    }
                };
                match saved {
                    Ok(number) => place = number,
                    Err(error) => {
                        report(&format!("refused {error}"))?;
                        continue;
                    }
                }
                break;
            }
            report(&format!("done {number} {version}"))?;
            let found = read(root, name)?;
            let at = usize::try_from(place.get() - 1)?;
            if found.get(at) != Some(&new) {
                return report(&format!("missing {number} {version}"));
            }
            if let Err(error) = check_folder(root, name) {
                return report(&format!("stray {error}"));
            }
        }
    }
    Ok(())
}

/// Lets several programs save in the same file and kills them one after the other.
pub fn kill_one_of_several(name: &str) -> Result<Counts> {
    let (_, kind) = name.split_once('/').ok_or("no kind")?;
    let kills: u64 = if is_full() { 10_000 } else { 30 };
    let mut random = Random::new(11);
    let mut counts = Counts::new();
    // Only once, because each folder here sees no more than three kills.
    let longest = time_to_save(name, kind, &format!("both-{kind} 1 0"), 25_000)?;
    while goes_on(name, &counts, kills) {
        let folder = Directory::new(name)?;
        let root = folder.root();
        fs::create_dir(root.join("tmp"))?;
        let (file, action) = first(kind)?;
        // Every other time the programs create the PGN file at once too.
        let start = if file == PGN && random.below(2) == 0 {
            Vec::new()
        } else {
            action.run(&root, &Files::new())?;
            read(&root, file).map_err(|error| fault(format!("{name}: the first games: {error}")))?
        };
        let writers = 2 + random.below(2) as u64;
        let mut running = BTreeMap::new();
        for writer in 1..=writers {
            let reports = folder.beside(&format!("report-{writer}"));
            let task = format!("both-{kind} {writer} 0");
            running.insert(writer, Running::start(&task, &root, &reports)?);
        }
        for (_, program) in running {
            let end = Instant::now() + Duration::from_micros(random.below(longest) as u64);
            while Instant::now() < end {
                // Meanwhile the player opens the database.
                if file == DATABASE {
                    Database::open(&root.join(file))
                        .map_err(|error| fault(format!("{name}: opened during a save: {error}")))?;
                    *counts.entry("openings").or_default() += 1;
                } else {
                    thread::sleep(Duration::from_micros(100));
                }
            }
            program.kill().map_err(|error| {
                let all: Vec<_> = (1..=writers)
                    .filter_map(|writer| {
                        let path = folder.beside(&format!("report-{writer}"));
                        fs::read_to_string(path)
                            .ok()?
                            .lines()
                            .last()
                            .map(str::to_owned)
                    })
                    .collect();
                format!("{error}, {name}, {all:?}")
            })?;
            *counts.entry("kills").or_default() += 1;
        }

        let games = if start.is_empty() && !root.join(file).try_exists()? {
            Vec::new()
        } else {
            read(&root, file).map_err(|error| fault(format!("{name}: {error}")))?
        };
        if games.get(..start.len()) != Some(&start[..]) {
            return Err(fault(format!("{name}: the first games have changed")));
        }
        check_folder(&root, file).map_err(|error| fault(format!("{name}: {error}")))?;
        let mut others = games[start.len()..].to_vec();
        for writer in 1..=writers {
            let text = fs::read_to_string(folder.beside(&format!("report-{writer}")))?;
            take_games_of(writer, &text, &mut others, &mut counts)
                .map_err(|problem| fault(format!("{name}: {problem}. {text}")))?;
        }
        if !others.is_empty() {
            return Err(fault(format!(
                "{name}: {} games that nobody saved so",
                others.len()
            )));
        }
        // The next save works and removes what the killed programs left.
        let extra = own_game(9, 0, 1)?;
        let path = root.join(file);
        let saved = if file == PGN {
            add_pgn_game(&path, &extra, None).map(|_| ())
        } else {
            append_database_game(&path, &extra).map(|_| ())
        };
        let found = saved.map_err(Into::into).and_then(|()| read(&root, file));
        let found = found.map_err(|error| fault(format!("{name}: the next save: {error}")))?;
        if found != [games, vec![extra]].concat() {
            return Err(fault(format!(
                "{name}: the next save has changed other games"
            )));
        }
        if root.join(lock_of(file)).try_exists()? {
            return Err(fault(format!("{name}: the next save has left a lock")));
        }
    }
    Ok(counts)
}

/// Takes the games out that this program has saved. Each has to be there once as it was reported, or
/// as the program was saving it when it ended. What the program itself found wrong after a save
/// counts even if the file is right by now.
fn take_games_of(
    writer: u64,
    text: &str,
    others: &mut Vec<Game>,
    counts: &mut Counts,
) -> Result<()> {
    // For each game the version that was reported last, and the one that was tried last.
    let mut told: BTreeMap<u64, [u64; 2]> = BTreeMap::new();
    for line in text.lines() {
        let words: Vec<_> = line.split(' ').collect();
        match words[..] {
            ["done", number, version] => {
                told.entry(number.parse()?).or_default()[0] = version.parse()?;
                *counts.entry("saves").or_default() += 1;
            }
            ["try", number, version] => {
                told.entry(number.parse()?).or_default()[1] = version.parse()?;
            }
            ["refused", ..] => *counts.entry("refused-saves").or_default() += 1,
            ["start"] => {}
            _ => return Err(format!("program {writer} reported: {line}").into()),
        }
    }
    for (number, versions) in told {
        let mut held = 0;
        for version in BTreeSet::from(versions)
            .into_iter()
            .filter(|version| *version > 0)
        {
            let wanted = own_game(writer, number, version)?;
            let before = others.len();
            others.retain(|game| *game != wanted);
            held += before - others.len();
        }
        if held > 1 || held == 0 && versions[0] > 0 {
            return Err(format!("game {number} of program {writer} is there {held} times").into());
        }
    }
    Ok(())
}

/// Saves on drives of every size between one that holds only the start and one that holds all.
pub fn fill_disk(name: &str) -> Result<Counts> {
    let mut counts = Counts::new();
    let plans = [
        "create/index",
        "import/small",
        "append/small",
        "append/index",
        "batch/small",
        "replace/small",
        "replace/index",
        "copy/small",
        "backup/index",
        "upgrade/3",
        "export/small",
        "pgn-create/small",
        "pgn-add/small",
        "pgn-replace/small",
        "pgn-delete/small",
        "pgn-restore/small",
    ];
    for plan_name in plans {
        let folder = Directory::new(name)?;
        let (root, start, end) = (folder.root(), folder.beside("start"), folder.beside("end"));
        fs::create_dir(&start)?;
        let plan = Plan::named(plan_name)?;
        let expected = plan.expected()?;
        write_tree(&start, &plan.start(&root)?)?;
        write_tree(&root, &crate::Tree::new())?;
        let (mut pages, mut whole) = (1_u64, 0);
        while whole < 3 {
            pages += 1;
            if pages > 2000 {
                return Err(format!("{plan_name} never ends well").into());
            }
            let reports = folder.beside("report");
            fs::write(&reports, "")?;
            fs::create_dir(&end)?;
            let script = "mount -t tmpfs -o size=\"$1\" none \"$2\" || exit 9
                cp -a \"$3/.\" \"$2\" 2>/dev/null || exit 8
                \"$5\" --exact saves --ignored >/dev/null 2>&1 || exit $?
                cp -a \"$2/.\" \"$4\" || exit 7";
            let output = Command::new("unshare")
                .args(["-rm", "sh", "-c", script, "sh", &(pages * 4096).to_string()])
                .args([&root, &start, &end])
                .arg(env::current_exe()?)
                .envs([(PLAN, plan_name.as_ref()), (ROOT, root.as_os_str())])
                .envs([(REPORT, reports.as_os_str())])
                .env("TMPDIR", root.join("tmp"))
                .output()?;
            match output.status.code() {
                Some(0) => {}
                // The files of the start do not fit yet.
                Some(8) => {
                    fs::remove_dir_all(&end)?;
                    continue;
                }
                // A shell adds 128 to the number of a signal.
                Some(code @ 129..) => return Err(gave_up(ExitStatus::from_raw(code - 128))),
                Some(101) => return Err(gave_up(ExitStatus::from_raw(101 << 8))),
                code => {
                    let error = String::from_utf8_lossy(&output.stderr).into_owned();
                    return Err(format!("no small drive, {code:?}: {error}").into());
                }
            }
            let text = fs::read_to_string(&reports)?;
            let done = text
                .lines()
                .filter(|line| ["done", "warned"].contains(line))
                .count();
            whole = if done == plan.steps.len() {
                whole + 1
            } else {
                0
            };
            *counts.entry("full-disks").or_default() += u64::from(whole == 0);
            for file in expected.iter().flat_map(|files| files.keys()) {
                let bytes = fs::read(end.join(file)).ok();
                let verdict = match &bytes {
                    Some(bytes) => read_file(&expected, file, bytes, &folder.beside("look"))?,
                    None => Verdict::missing(&expected, file),
                };
                let allowed = [done, done + 1];
                if !matches!(&verdict, Verdict::Fits(steps)
                    if allowed.iter().any(|step| steps.contains(step)))
                {
                    return Err(fault(format!(
                        "{plan_name} on a drive of {pages} pages: {file} {verdict:?} after {text}"
                    )));
                }
            }
            fs::remove_dir_all(&end)?;
        }
        *counts.entry("operations").or_default() += 1;
    }
    Ok(counts)
}
