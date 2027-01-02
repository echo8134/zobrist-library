#!/usr/bin/env python3
"""Shows whether a crash during a save can lose a game.

    scripts/crash-tests.py COMMIT              all crash tests with the library of this commit
    scripts/crash-tests.py COMMIT 'pgn-*/*'    only these
    scripts/crash-tests.py COMMIT 'fault/*'    plants faults and expects that the tests notice them
    scripts/crash-tests.py COMMIT --judge DIR  judges what other runs have left there, all of it

The library is unpacked from the commit into a folder of its own and built there from nothing. The
tests are those of this checkout, which must be committed. Faults are planted in the library of
this checkout, whatever COMMIT is. All of it needs Linux, strace and cargo-nextest.
"""

import argparse
import re
import shutil
import signal
import subprocess
import sys
import tempfile
from collections import Counter
from fnmatch import fnmatchcase
from os import environ
from pathlib import Path

ROOT = Path(__file__).resolve().parent.parent
TESTS = "crates/store/tests/crash"
LEAST_FAULTS = 55


def run(*command, **options):
    return subprocess.run(command, check=True, text=True, **options)


def git(*arguments):
    return run("git", "-C", ROOT, *arguments, stdout=subprocess.PIPE).stdout.strip()


TESTS_COMMIT = git("rev-parse", "HEAD")


def unpack(commit, folder, *paths):
    archive = subprocess.Popen(
        ["git", "-C", ROOT, "archive", commit, *paths], stdout=subprocess.PIPE
    )
    run("tar", "-x", "-C", folder, stdin=archive.stdout)
    if archive.wait() != 0:
        sys.exit(f"{commit} cannot be unpacked")


def changed(commit, folder):
    """What in the library differs from the commit, also after the tests have run."""
    names = git("ls-tree", "-r", "--name-only", commit).splitlines()
    names = [name for name in names if not name.startswith(f"{TESTS}/")]
    there = {
        str(path.relative_to(folder))
        for path in (folder / "crates").rglob("*")
        if path.is_file() and TESTS not in str(path)
    }
    hashes = run(
        "git", "-C", ROOT, "hash-object", "--no-filters", "--stdin-paths",
        input="\n".join(str(folder / name) for name in names if (folder / name).is_file()),
        stdout=subprocess.PIPE,
    ).stdout.split()
    wanted = {}
    for line in git("ls-tree", "-r", commit).splitlines():
        about, name = line.split("\t")
        wanted[name] = about.split()[2]
    here = [name for name in names if (folder / name).is_file()]
    found = dict(zip(here, hashes, strict=True))
    return [name for name in names if found.get(name) != wanted[name]] + sorted(
        there - set(names)
    )


def scratch_folder():
    folder = ROOT / "target"
    folder.mkdir(exist_ok=True)
    return tempfile.TemporaryDirectory(prefix="crash-tests-", dir=folder)


def nextest(folder, built, arguments, **variables):
    """Returns what each test has written down, and the output. The tests name what they were
    built from."""
    results = folder.with_name("results.tsv")
    results.unlink(missing_ok=True)
    variables |= {
        "CARGO_TARGET_DIR": str(folder.with_name("target")),
        "ZOBRIST_CRASH_COMMIT": built,
        "ZOBRIST_CRASH_RESULTS": str(results),
        # A planted fault can leave a name unused.
        "CARGO_BUILD_WARNINGS": "warn",
    }
    ended = subprocess.run(
        ["cargo", "nextest", "run", "--release", "--locked", "-p", "zobrist-store"]
        + ["--test", "crash", "--no-fail-fast", "--profile", "crash"]
        + ["--config-file", ROOT / ".config/nextest.toml", *arguments],
        cwd=folder,
        env=environ | variables,
        text=True,
        stdout=subprocess.PIPE,
        stderr=subprocess.STDOUT,
    )
    lines = results.read_text().splitlines() if results.exists() else []
    return [line.split("\t") for line in lines], ended


def expected():
    """The least that each test has to try, and for each fault the tests that have to notice it."""
    lines = (ROOT / TESTS / "expected.tsv").read_text().splitlines()[1:]
    tests = {line.split("\t")[0]: line.split("\t")[2] for line in lines}
    return tests | {f"fault/{name}": f"noticed={len(by)}" for name, (_, by) in faults().items()}


def faults():
    """The patch of each fault and the tests that notice it."""
    patches = sorted((ROOT / TESTS / "faults").glob("*.patch"))
    if len(patches) < LEAST_FAULTS:
        sys.exit(f"only {len(patches)} faults instead of {LEAST_FAULTS}")
    noticed_by = re.compile(r"^Noticed by: (.+)$", re.MULTILINE)
    return {path.stem: (path, noticed_by.search(path.read_text())[1].split()) for path in patches}


def counts(text):
    return {what: int(count) for what, count in (part.split("=") for part in text.split())}


def judge(commit, names, results):
    """Whatever is missing, too little or from another commit, without asking the tests."""
    problems = []
    found = {}
    for built, test, how, text in results:
        if built != (TESTS_COMMIT if test.startswith("fault/") else commit):
            problems.append(f"{test} was built from {built}")
        if test in found:
            problems.append(f"{test} ran twice")
        if how != "passed":
            problems.append(f"{test}: {text}")
        found[test] = counts(text) if how == "passed" else {}
    least = expected()
    for test in names:
        for what, count in counts(least[test]).items():
            tried = found.get(test, {}).get(what, 0)
            if tried < max(count, 1):
                problems.append(f"{test} tried {tried} {what} instead of {count}")
    problems += [f"{test} is not expected" for test in found.keys() - set(names)]
    for test, tried in sorted(found.items()):
        print(f"{test:36}", *(f"{what}={count}" for what, count in tried.items()))
    total = sum((Counter(tried) for tried in found.values()), Counter())
    print(f"\n{len(found)} together:", *(f"{what}={count}" for what, count in total.items()))
    return problems


def run_tests(commit, tests, scratch):
    folder = Path(scratch, "library")
    folder.mkdir()
    unpack(commit, folder)
    shutil.rmtree(folder / TESTS, ignore_errors=True)
    unpack("HEAD", folder, TESTS)
    only = ["every_expected_test_is_there", *(re.sub("[/-]", "_", test) for test in tests)]
    only = " | ".join(["test(/^disk::/)", *(f"test(={test})" for test in only)])
    arguments = ["--run-ignored", "all", "-E", only]
    results, ended = nextest(folder, commit, arguments, ZOBRIST_CRASH_FULL="1")
    problems = [f"{path} is not as in {commit}" for path in changed(commit, folder)]
    if ended.returncode != 0:
        problems.append(f"{ended.stdout[-4000:]}\na test has failed")
    return results, problems


def plant_fault(name, folder):
    """The fault has to let its tests fail because they found lost or changed games."""
    patch, tests = faults()[name]
    # Git must not take the folder for a part of this checkout.
    outside = environ | {"GIT_CEILING_DIRECTORIES": str(folder.parent)}
    if subprocess.run(["git", "apply", patch], cwd=folder, env=outside).returncode != 0:
        problem = f"{name} no longer fits the library"
        return [TESTS_COMMIT, f"fault/{name}", "failed", problem], [problem]
    noticed = {}
    # Those that the tests of a pull request miss are left to the full run.
    for full in ({}, {"ZOBRIST_CRASH_FULL": "1"}):
        if left := [test for test in tests if test not in noticed]:
            only = " | ".join(f"test(={test})" for test in left)
            results, ended = nextest(folder, name, ["-E", only], **full)
            for built, test, how, problem in results:
                if built == name and how == "fault":
                    kind = "in the full run" if full else "in a pull request"
                    noticed[re.sub("[/-]", "_", test)] = f"{kind}: {problem}"
    run("git", "apply", "--reverse", patch, cwd=folder, env=outside)
    print(f"{name}: {patch.read_text().splitlines()[0]}")
    for test in tests:
        print(f"    {test}, {noticed.get(test, 'NOTHING')[:200]}", flush=True)
    if len(noticed) == len(tests):
        return [TESTS_COMMIT, f"fault/{name}", "passed", f"noticed={len(noticed)}"], []
    missed = ", ".join(test for test in tests if test not in noticed)
    problem = f"{ended.stdout[-4000:]}\n{name} got past {missed}"
    return [TESTS_COMMIT, f"fault/{name}", "failed", f"got past {missed}"], [problem]


def main():
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("commit")
    parser.add_argument("names", nargs="*", help="such as 'append/*', without them all tests")
    parser.add_argument("--judge", type=Path, metavar="DIR")
    parser.add_argument("--results", type=Path, help="a new file for --judge")
    options = parser.parse_args()
    # Also when it is stopped, the folder with the build is removed.
    signal.signal(signal.SIGTERM, lambda *_: sys.exit("stopped"))
    if changes := git("status", "--porcelain", "--", TESTS, "scripts", ".config"):
        sys.exit(f"Commit these first, so that it is clear what was tested:\n{changes}")
    commit = git("rev-parse", "--verify", "--end-of-options", f"{options.commit}^{{commit}}")
    print(f"Library: {commit} ({options.commit})\nTests:   {TESTS_COMMIT}\n", flush=True)

    names = list(expected())
    problems = []
    if options.judge:
        files = sorted(options.judge.rglob("*.tsv"))
        results = [line.split("\t") for file in files for line in file.read_text().splitlines()]
    else:
        for pattern in options.names:
            if not any(fnmatchcase(name, pattern) for name in names):
                sys.exit(f"there is no test {pattern}")
        names = [
            name
            for name in names
            if any(fnmatchcase(name, pattern) for pattern in options.names)
            or not options.names and not name.startswith("fault/")
        ]
        planted = [name.removeprefix("fault/") for name in names if name.startswith("fault/")]
        tests = [name for name in names if not name.startswith("fault/")]
        results = []
        if tests:
            with scratch_folder() as scratch:
                results, problems = run_tests(commit, tests, scratch)
        if planted:
            with scratch_folder() as scratch:
                folder = Path(scratch, "library")
                folder.mkdir()
                unpack("HEAD", folder)
                for name in planted:
                    result, missed = plant_fault(name, folder)
                    results.append(result)
                    problems += missed
    if options.results:
        options.results.write_text("".join("\t".join(result) + "\n" for result in results))
    problems += judge(commit, names, results)
    if problems:
        sys.exit("\n".join(["FAILED", *problems]))
    print("PASSED")


if __name__ == "__main__":
    main()
