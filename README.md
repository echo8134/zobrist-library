# Zobrist Library

Two Rust libraries for working with chess games offline. Neither needs the Zobrist application, an account or a server.

- [`zobrist-core`](crates/core/src/lib.rs) reads and writes PGN, edits games and applies chess rules.
- [`zobrist-store`](crates/store/src/lib.rs) reads, writes and searches local databases. It uses Core's game and position types.

Core reads PGN directly without external dependencies. Store keeps the [version 6 file format](crates/store/src/lib.rs) (see the [database architecture overview](docs/database.md) for a high-level map). For cancellable searches, use `Database::stopped_by` with a shared stop flag and handle `OpenError::Stopped` separately from an empty result.

An open `Database` keeps showing the games that it had when it was opened, also while others are added to its file. Compare `Database::state` with `Database::newest_state` to see whether to open it again, and use `Database::continues` to tell whether a newly opened one is still the same database with the same game numbers.

## Try it in another Rust project

With the two projects side by side, add these dependencies to your project's `Cargo.toml`. Use the same checkout for both libraries so Cargo resolves one copy of Core.

```toml
[dependencies]
zobrist-core = { path = "../zobrist-library/crates/core" }
zobrist-store = { path = "../zobrist-library/crates/store" }
```

Save this as `src/main.rs`. It creates a new file, opens it and checks the first game. The writer refuses to overwrite an existing file.

```rust
use std::error::Error;
use std::num::NonZeroU64;
use std::path::Path;

use zobrist_core::pgn;
use zobrist_store::{Database, DatabaseWriter};

fn main() -> Result<(), Box<dyn Error>> {
    let path = Path::new("example.zobrist");
    let pgn::SingleGame { game, left_out } =
        pgn::read_single_game(b"1. e4 c5 2. Nf3 *").ok_or("invalid PGN")?;
    if !left_out.is_empty() {
        return Err(format!("PGN would lose text: {left_out}").into());
    }
    let mut writer = DatabaseWriter::create(path)?;
    writer.push(&game)?;
    writer.finish()?;

    let mut database = Database::open(path)?;
    assert_eq!(database.game(NonZeroU64::MIN)?, Some(game));
    Ok(())
}
```

Once Cargo has the dependencies cached, run `cargo run --offline`. For PGN and chess rules alone, depend only on `zobrist-core`.

## Check this checkout

Use the Rust toolchain in [rust-toolchain.toml](rust-toolchain.toml). Fetch the locked dependencies once with `cargo fetch --locked` if needed.

```sh
cargo test --workspace --locked --offline
cargo run --release --locked --offline -p zobrist-store --example position_walk -- --games 10000
```

The example creates a temporary database, checks position searches against full game replay and writes CSV to standard output. It leaves the operating system file cache warm.

Run `scripts/check.sh --all` for the full library checks. They also require Bash, jq, cargo-nextest, cargo-deny and, on Linux, strace. CI pins the tool versions. The advisory check refreshes its data over the network.

## Test what a crash can lose

`scripts/check.sh` also runs a short form of the [crash tests](crates/store/tests/crash/main.rs). They record every save, build the disks that a crash at any moment can leave, and compare every game. They also refuse system calls, kill saving programs and change single bytes. Run all of them for a commit, some of them, or plant faults in the library to see that the tests notice each one:

```sh
scripts/crash-tests.py main
scripts/crash-tests.py main 'pgn-*/small'
scripts/crash-tests.py main 'fault/*'
```

They need Linux with strace, cargo-nextest and user namespaces, and take hours. The command builds the library from the commit that you name, and fails if a test was skipped or tried less than [expected](crates/store/tests/crash/expected.tsv). GitHub runs [all of it](.github/workflows/crash-tests.yml) every night on `main`, by hand for any commit, and for branches that start with `fault/`.

## Compare database performance

The [performance workflow](.github/workflows/performance.yml) checks 10,000 generated games on pull requests and manual runs. At 02:17 UTC each day it checks 50,000 games with a new search seed. The job compares the checked-out commit with its first parent, which is the base of the proposed merge on pull requests.

Run the same comparison from a clean checkout with Python 3.12 or later. Give each run a new output directory. Set `CARGO_NET_OFFLINE=true` to use cached dependencies only.

```sh
python3 scripts/performance.py --baseline HEAD^1 --games 10000 --seed 342 --output /tmp/db-comparison
```

Both release builds use the same verifier and separate build directories. Each imports the same PGN, checks the index and every game against the source, then compares every page of 16 seeded position searches against direct replay. The job compares canonical exports and ordered game numbers before timing 18 scenarios. Five rounds alternate which revision goes first. Each round opens four fresh handles per revision with a warm OS file cache.

Start with `summary.md`. A lower time means a shorter wait. Check the range in `report.json` before investigating a change. Shared machines can vary between identical builds. Correctness errors, incomplete measurements and incomparable results fail the check. Timing changes alone never fail it.

The Actions artifact keeps the summary, JSON, checks, samples and log for 14 days. A reviewer or agent can follow each attempt's evidence list to the raw files. For a failed search, look in `run.log` for the source game, ply, page and differing numbers.

For a local collection, add `--pgn /path/to/clean.pgn` and set `--games` to its exact game count. Use a trusted pair of revisions and keep the output private. The script reads plain PGN and removes its temporary databases and builds on exit. Checking every page of common positions can be expensive on large collections.

## Working on the library

[AGENTS.md](AGENTS.md) says what comes first, what counts as evidence and how a change lands. [CONTRIBUTING.md](CONTRIBUTING.md) says how to report a bug and who can send code right now.

## License

[GPL-3.0-or-later](LICENSE)
