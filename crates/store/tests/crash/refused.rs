//! What the library says when the folder of a file cannot be synced. The save is there then, but a
//! power cut could still undo it.

use std::collections::BTreeSet;
use std::error::Error;
use std::{fs, iter};

use crate::crashes::{Verdict, read_file};
use crate::disk::{Disk, Effort, find};
use crate::plan::{Action, DATA, Plan};
use crate::trace::{Call, KILLED, Refusal, Replay, Step, record};
use crate::{Counts, Directory, Random, Result, Tree, fault, saver, write_tree};

/// What folders return that do not know the request, and a drive that cannot write.
const ERRORS: [&str; 3] = ["EINVAL", "EOPNOTSUPP", "EIO"];

pub fn refuse_folder_sync(name: &str) -> Result<Counts> {
    let mut counts = Counts::new();
    let plans = [
        "create/small",
        "import/small",
        "batch/new",
        "copy/small",
        "backup/small",
        "replace/small",
        "replace/no-exchange",
        "upgrade/3",
        "export/small",
        "pgn-create/small",
        "pgn-create/no-links",
        "pgn-add/small",
        "pgn-add/no-exchange",
        "pgn-add-many/small",
        "pgn-batch/small",
        "pgn-replace/small",
        "pgn-delete/small",
        "pgn-restore/small",
    ];
    for plan_name in plans {
        let plan = Plan::named(plan_name)?;
        let folder = Directory::new(name)?;
        let mut start = plan.start(&folder.root())?;
        // For a new data folder the library also syncs the folder of the files, but that says
        // nothing about a game. `refuse_history_sync` refuses that one.
        for (at, _) in DATA.match_indices('/').chain([(DATA.len(), "")]) {
            start.insert(DATA[..at].to_owned(), None);
        }
        let (calls, _) = save(plan_name, &folder, &start, &plan.unknown)?;
        let syncs: Vec<_> = calls.iter().filter(|call| syncs_root(call)).collect();
        if syncs.len() < plan.steps.len() {
            return Err(fault(format!("{plan_name} does not sync the folder")));
        }
        for sync in syncs {
            for error in ERRORS {
                let refusal = Refusal {
                    call: sync.name.clone(),
                    number: Some(sync.number),
                    error,
                };
                let refusals = [plan.unknown.clone(), vec![refusal]].concat();
                let (calls, reports) = save(plan_name, &folder, &start, &refusals)?;
                if !calls.iter().any(|call| syncs_root(call) && call.refused) {
                    return Err(format!("{plan_name}: the sync was not refused").into());
                }
                check(&plan, &folder, error, &reports)
                    .map_err(|problem| fault(format!("{plan_name} with {error}: {problem}")))?;
                *counts.entry("refusals").or_default() += 1;
            }
        }
        *counts.entry("operations").or_default() += 1;
    }
    Ok(counts)
}

/// Whether this call syncs the folder of the player's files, which has no name inside of itself.
fn syncs_root(call: &Call) -> bool {
    call.name == "fsync" && (call.text == "fsync " || call.text.starts_with("fsync  "))
}

/// The folders whose sync saves the names that lead to the history of a file.
const ABOVE_HISTORY: [&str; 3] = ["fsync data/app/pgn-history", "fsync data/app", "fsync data"];

/// Refuses each sync of a name that leads to a new history folder, or stops the program before it.
/// The next save has to make up for that, or a power cut can still take the earlier states of the
/// file that it has promised.
pub fn refuse_history_sync(name: &str) -> Result<Counts> {
    let plan_name = "pgn-first-history/small";
    let plan = Plan::named(plan_name)?;
    let folder = Directory::new(name)?;
    let start = plan.start(&folder.root())?;
    let (mut crashes, mut refusals) = (0, 0);
    // How often each save syncs these names, and what it says.
    let mut saves = |runs: &[&[Refusal]]| -> Result<(Vec<Call>, Vec<usize>, Vec<String>)> {
        let (mut all, mut syncs, mut reports) = (Vec::new(), vec![0], Vec::new());
        let mut kept = 0;
        replay(plan_name, &folder, &start, runs, |disk, step| {
            match step {
                Step::Call(call) => {
                    let last = syncs.len() - 1;
                    syncs[last] += usize::from(ABOVE_HISTORY.contains(&call.text.as_str()));
                    all.push(call);
                }
                Step::Report(text) => {
                    kept += usize::from(text == "done");
                    crashes += check_states(disk, kept)?;
                    reports.push(text);
                    syncs.push(0);
                }
            }
            Ok(())
        })?;
        syncs.pop();
        Ok((all, syncs, reports))
    };
    // Once the names are safe, no save waits for them again, also not that of another program.
    let (calls, syncs, reports) = saves(&[&[], &[]])?;
    if syncs != [3, 0, 0, 0, 0, 0] || reports != ["done"; 6] {
        return Err(fault(format!(
            "{syncs:?} syncs, and the library says {reports:?}"
        )));
    }
    // The folder of the player's files holds the first new one. Each save syncs it, but this one
    // comes before the next new folder.
    let before = calls
        .iter()
        .take_while(|call| call.text != format!("mkdir {DATA}"));
    let first = before.filter(|call| syncs_root(call)).last();
    let first = first.ok_or_else(|| fault("the name of the first new folder is not synced"))?;
    let others = calls
        .iter()
        .filter(|call| ABOVE_HISTORY.contains(&call.text.as_str()));
    for sync in iter::once(first).chain(others) {
        let refusal = |error| Refusal {
            call: sync.name.clone(),
            number: Some(sync.number),
            error,
        };
        let failed =
            |problem| -> Box<dyn Error> { format!("{problem}, without {}", sync.text).into() };
        let (calls, _, reports) = saves(&[&[refusal("EIO")]]).map_err(failed)?;
        let was_refused = |call: &Call| call.refused && call.text.starts_with(&sync.text);
        if !calls.iter().any(was_refused) {
            return Err(format!("{} was not refused", sync.text).into());
        }
        if reports != ["warned", "done", "done"] {
            return Err(failed(fault(format!("the library says {reports:?}"))));
        }
        // The warning names this error, also if the name cannot be written again.
        let exchange = Refusal {
            call: "renameat2".to_owned(),
            number: None,
            error: "EINVAL",
        };
        // The save before has left a warning that says the same.
        fs::remove_file(folder.beside("report.warning"))?;
        let refused = [refusal("EIO"), exchange];
        let (_, reports) = save(plan_name, &folder, &start, &refused)?;
        if reports != ["warned", "done", "done"] {
            return Err(failed(fault(format!("the library says {reports:?}"))));
        }
        let warning = fs::read_to_string(folder.beside("report.warning"))?;
        if !warning.contains("(os error 5)") {
            return Err(failed(fault(format!("the library says {warning:?}"))));
        }
        // Another program goes on after one that was killed.
        let (_, _, reports) = saves(&[&[refusal(KILLED)], &[]]).map_err(failed)?;
        if reports != ["done"; 3] {
            return Err(failed(fault(format!("the next program says {reports:?}"))));
        }
        refusals += 1;
    }
    Ok(Counts::from([("crashes", crashes), ("refusals", refusals)]))
}

/// Fails if a crash right now can leave fewer states than the library has promised. Returns how many
/// crashes it has tried.
fn check_states(disk: &Disk, promised: usize) -> Result<u64> {
    const EFFORT: Effort = Effort {
        pieces: 0,
        mixtures: 20,
    };
    let crashes = disk.crashes(EFFORT, &mut Random::new(1));
    for (names, order) in &crashes {
        let history = find(names, &format!("{DATA}/pgn-history"));
        let folders = names
            .iter()
            .filter(|((above, _), _)| Some(*above) == history);
        let folders: BTreeSet<_> = folders.map(|(_, folder)| *folder).collect();
        let states = names.keys().filter(|(above, name)| {
            folders.contains(above) && name.strip_suffix(".state").is_some()
        });
        let left = states.count();
        if left < promised {
            let problem = format!("{left} earlier states instead of {promised} ({order:?})");
            return Err(fault(problem));
        }
    }
    Ok(crashes.len() as u64)
}

/// Lets a program of its own save. Returns its calls and what it said about each save.
pub fn save(
    plan: &str,
    folder: &Directory,
    start: &Tree,
    refusals: &[Refusal],
) -> Result<(Vec<Call>, Vec<String>)> {
    let (mut calls, mut reports) = (Vec::new(), Vec::new());
    replay(plan, folder, start, &[refusals], |_, step| {
        match step {
            Step::Call(call) => calls.push(call),
            Step::Report(text) => reports.push(text),
        }
        Ok(())
    })?;
    let is_refused = refusals.iter().any(|refusal| refusal.number.is_some());
    if !is_refused && reports.iter().any(|said| said.starts_with("failed")) {
        return Err(fault(format!("{plan} says {reports:?}")));
    }
    Ok((calls, reports))
}

/// Lets programs of their own save, one after the other, and then looks at the disk after each call
/// and report. The system refuses each of them other calls.
fn replay(
    plan: &str,
    folder: &Directory,
    start: &Tree,
    runs: &[&[Refusal]],
    mut look: impl FnMut(&Disk, Step) -> Result<()>,
) -> Result<()> {
    let (root, log, report) = (folder.root(), folder.beside("log"), folder.beside("report"));
    write_tree(&root, start)?;
    let [root_name, report_name] = [&root, &report].map(|path| path.display().to_string());
    let mut replay = Replay::new(&root_name, &report_name, start)?;
    for refusals in runs {
        fs::write(&report, "")?;
        record(&log, refusals, &saver(plan, &root, &report)?)?;
        let mut started = false;
        replay.run(&log, |disk, step| match step {
            Step::Report(text) if text == "start" => {
                started = true;
                Ok(())
            }
            // Before that the program has only prepared its own list of games.
            Step::Call(_) if !started => Ok(()),
            step @ (Step::Call(_) | Step::Report(_)) => look(disk, step),
        })?;
    }
    Ok(())
}

fn check(plan: &Plan, folder: &Directory, error: &str, reports: &[String]) -> Result<()> {
    let done = reports
        .iter()
        .take_while(|report| *report == "done")
        .count();
    let mut saved = done;
    if error == "EIO" {
        let wanted = match plan.steps.get(done) {
            Some(Action::Export(..)) => "failed The PGN file is complete, but a power cut",
            Some(Action::PgnDelete(..) | Action::PgnRestore(..)) => {
                "failed The file has changed, but a power cut"
            }
            Some(
                Action::PgnAdd(..)
                | Action::PgnAddMany(..)
                | Action::PgnBatch(..)
                | Action::PgnReplace(..),
            ) => "unsynced Game saved. A power cut",
            Some(Action::Replace(..)) => "unsynced ",
            _ => "failed ",
        };
        let later = &reports[reports.len().min(done + 1)..];
        saved += 1 + later.len();
        if reports
            .get(done)
            .is_none_or(|report| !report.starts_with(wanted))
            || later.iter().any(|report| report != "done")
            || wanted.starts_with("unsynced") && saved != plan.steps.len()
        {
            return Err(format!("the library says {reports:?}").into());
        }
    } else if reports.len() != done || done != plan.steps.len() {
        return Err(format!("the library says {reports:?}").into());
    }
    let expected = plan.expected()?;
    let root = folder.root();
    for file in expected[saved].keys() {
        let verdict = read_file(
            &expected,
            file,
            &fs::read(root.join(file))?,
            &folder.beside("look"),
        )?;
        if !matches!(&verdict, Verdict::Fits(steps) if steps.contains(&saved)) {
            return Err(format!("{file} is not as after save {saved}: {verdict:?}").into());
        }
    }
    let names: BTreeSet<_> = expected[saved]
        .keys()
        .copied()
        .chain(["data", "tmp"])
        .collect();
    for entry in fs::read_dir(root)? {
        let entry = entry?.file_name();
        if !entry.to_str().is_some_and(|entry| names.contains(entry)) {
            return Err(format!("nobody asked for {}", entry.display()).into());
        }
    }
    Ok(())
}
