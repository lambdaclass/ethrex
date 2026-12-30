//! Kills a node process with SIGKILL at seeded random moments, for the crash tests.
//!
//! The process under test records in a [`Ledger`] what it is about to do and what the
//! database has acknowledged. The test kills it, starts it again on the same datadir,
//! possibly kills that one while it recovers, and so on. After each start the head must
//! be the last acknowledged position or one of the positions attempted since then.
//!
//! `ETHREX_KILL_SEED` picks the run and `ETHREX_KILLS` its length. A seed fixes the
//! workload and the kill schedule. Thread scheduling still varies, so a failure may need
//! a few runs of its seed.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::{
    fs::{File, OpenOptions},
    io::Write as _,
    os::unix::process::ExitStatusExt as _,
    path::{Path, PathBuf},
    process::{Child, Command},
    sync::{Mutex, PoisonError},
    time::{Duration, Instant},
};

/// SplitMix64.
pub struct Rng(u64);

impl Rng {
    pub fn new(seed: u64, stream: u64) -> Self {
        let mut rng = Self(seed ^ stream.wrapping_mul(0xd134_2543_de82_ef95));
        rng.next();
        rng
    }

    pub fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    /// Uniform in `0..n`.
    pub fn below(&mut self, n: u64) -> u64 {
        self.next() % n
    }
}

fn env_or(name: &str, default: u64) -> u64 {
    std::env::var(name).map_or(default, |v| v.parse().unwrap())
}

pub fn seed() -> u64 {
    env_or("ETHREX_KILL_SEED", 1)
}

pub fn kills() -> u64 {
    env_or("ETHREX_KILLS", 16)
}

/// A block of one of the branches of a test's chain.
pub type Position = (char, u64);

/// Append-only, one event per line, each written with one system call. SIGKILL keeps the
/// page cache, so everything the process recorded is there after its death.
pub struct Ledger(PathBuf);

impl Ledger {
    pub fn new(path: PathBuf) -> Self {
        Self(path)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }

    fn append(&self, line: &str) {
        OpenOptions::new()
            .create(true)
            .append(true)
            .open(&self.0)
            .unwrap()
            .write_all(format!("{line}\n").as_bytes())
            .unwrap();
    }

    /// The process is about to open the database.
    pub fn start(&self) {
        self.append("start");
    }

    /// The process recovered to `position` and checked it.
    pub fn booted(&self, (branch, number): Position) {
        self.append(&format!("booted {branch} {number}"));
    }

    /// The process is about to move the head to `position`.
    pub fn attempt(&self, (branch, number): Position) {
        self.append(&format!("try {branch} {number}"));
    }

    /// The database acknowledged `position` as durable.
    pub fn ack(&self, (branch, number): Position) {
        self.append(&format!("ack {branch} {number}"));
    }

    /// The process has nothing left to do.
    pub fn done(&self) {
        self.append("done");
    }

    fn lines(&self) -> Vec<String> {
        std::fs::read_to_string(&self.0)
            .unwrap_or_default()
            .lines()
            .map(str::to_string)
            .collect()
    }

    /// Events since the last start, or `None` if there are not `starts` starts yet.
    fn since_start(&self, starts: usize) -> Option<Vec<String>> {
        let lines = self.lines();
        let count = lines.iter().filter(|line| *line == "start").count();
        let last = lines.iter().rposition(|line| line == "start")?;
        (count >= starts).then(|| lines[last + 1..].to_vec())
    }

    fn starts(&self) -> usize {
        self.lines().iter().filter(|line| *line == "start").count()
    }

    /// The last position known to be durable, then those attempted since.
    pub fn allowed(&self) -> Vec<Position> {
        let mut allowed = Vec::new();
        for line in self.lines() {
            let mut words = line.split(' ');
            let event = words.next().unwrap();
            if !matches!(event, "booted" | "ack" | "try") {
                continue;
            }
            let branch = words.next().unwrap().parse().unwrap();
            let number = words.next().unwrap().parse().unwrap();
            if event != "try" {
                allowed.clear();
            }
            allowed.push((branch, number));
        }
        allowed
    }

    /// Batch `number` is sealed.
    #[allow(dead_code)] // Only for the L2 test.
    pub fn sealed(&self, number: u64) {
        self.append(&format!("sealed {number}"));
    }

    /// The last batch that was sealed and not reverted by a move to block 0 since.
    #[allow(dead_code)] // Only for the L2 test.
    pub fn last_sealed(&self) -> u64 {
        let mut sealed = 0;
        for line in self.lines() {
            if let Some(number) = line.strip_prefix("sealed ") {
                sealed = number.parse().unwrap();
            } else if !line.starts_with("try ") && line.ends_with(" 0") {
                sealed = 0;
            }
        }
        sealed
    }

    /// The highest block of any branch that was ever attempted.
    #[allow(dead_code)] // Only for the L1 test.
    pub fn highest_attempt(&self) -> u64 {
        self.lines()
            .iter()
            .filter_map(|line| line.strip_prefix("try ")?.split(' ').nth(1)?.parse().ok())
            .max()
            .unwrap_or(0)
    }

    #[allow(dead_code)] // Only for the L2 test.
    pub fn last_attempt(&self) -> Option<Position> {
        self.lines().iter().rev().find_map(|line| {
            let mut words = line.strip_prefix("try ")?.split(' ');
            Some((
                words.next()?.parse().unwrap(),
                words.next()?.parse().unwrap(),
            ))
        })
    }
}

/// How often a run killed its processes, and when.
#[derive(Debug, Default)]
pub struct Stats {
    pub during_recovery: u64,
    pub during_writes: u64,
    /// Kills during the recovery from a kill during recovery.
    pub consecutive_recovery: u64,
    pub databases: u64,
    pub full_checks: u64,
    last_was_recovery: bool,
}

impl Stats {
    pub fn kills(&self) -> u64 {
        self.during_recovery + self.during_writes
    }

    fn record(&mut self, recovery: bool) {
        if recovery {
            self.during_recovery += 1;
            self.consecutive_recovery += u64::from(self.last_was_recovery);
        } else {
            self.during_writes += 1;
        }
        self.last_was_recovery = recovery;
    }
}

/// Held while a process is started. Until its own program runs it has the files this one had open then,
/// and with them the locks of databases that other tests of this binary have closed meanwhile.
static SPAWNING: Mutex<()> = Mutex::new(());

/// Starts a process, see [`wait_for_spawns`]. The start of the process can return before those files are
/// closed, so `runs` waits for the first output of its program, or for its end.
pub fn spawn(command: &mut Command, runs: impl FnOnce(&mut Child)) -> Child {
    let _spawning = SPAWNING.lock().unwrap_or_else(PoisonError::into_inner);
    let mut child = command.spawn().unwrap();
    runs(&mut child);
    child
}

/// To be called between closing a database and opening it again.
#[allow(dead_code)] // not by every binary with this module
pub fn wait_for_spawns() {
    drop(SPAWNING.lock().unwrap_or_else(PoisonError::into_inner));
}

/// Runs the ignored test `child` of this binary and kills it at a moment `rng` picks:
/// while it recovers, or some events later. Returns false if it finished first, which it
/// has to do successfully.
pub fn run_and_kill(
    name: &str,
    child: &str,
    env: &[(&str, String)],
    ledger: &Ledger,
    rng: &mut Rng,
    boot: &mut Duration,
    stats: &mut Stats,
) -> bool {
    let starts = ledger.starts() + 1;
    let log = ledger.path().with_extension(format!("{starts}.log"));
    let output = File::create(&log).unwrap();
    let (events, delay) = if rng.below(3) == 0 {
        let micros = u64::try_from(boot.as_micros()).unwrap().max(1);
        (0, Duration::from_micros(rng.below(micros)))
    } else {
        (
            1 + usize::try_from(rng.below(40)).unwrap(),
            // Right after an event, or anywhere in what may be a long batch or reorg.
            Duration::from_micros(if rng.below(2) == 0 {
                rng.below(4_000)
            } else {
                rng.below(600_000)
            }),
        )
    };
    let mut process = spawn(
        Command::new(std::env::current_exe().unwrap())
            .args([child, "--exact", "--ignored", "--nocapture"])
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdout(output.try_clone().unwrap())
            .stderr(output),
        |child| {
            while std::fs::metadata(&log).unwrap().len() == 0 && child.try_wait().unwrap().is_none()
            {
                std::thread::sleep(Duration::from_micros(200));
            }
        },
    );
    let spawned = Instant::now();
    let mut started = None;
    let mut booted = false;
    let mut finished = None;
    loop {
        if let Some(status) = process.try_wait().unwrap() {
            finished = Some(status);
            break;
        }
        if let Some(seen) = ledger.since_start(starts) {
            let since = *started.get_or_insert_with(Instant::now);
            if !seen.is_empty() && events > 0 && !booted {
                booted = true;
                // Follows the machine, so that kills during recovery cover all of it.
                *boot = (*boot).max(since.elapsed());
            }
            if seen.len() >= events {
                std::thread::sleep(delay);
                break;
            }
        }
        assert!(
            spawned.elapsed() < Duration::from_secs(300),
            "{name}: the process is stuck, see {}",
            log.display()
        );
        std::thread::sleep(Duration::from_micros(200));
    }
    let sent_kill = finished.is_none();
    if sent_kill {
        // Fails if it is gone already, which its exit status then shows.
        let _ = process.kill();
    }
    let status = finished.unwrap_or_else(|| process.wait().unwrap());
    // One that was failing when the kill arrived counts as failed.
    let panicked = std::fs::read_to_string(&log)
        .unwrap()
        .contains("panicked at");
    if sent_kill && !panicked && status.signal() == Some(9) {
        stats.record(ledger.since_start(starts).unwrap().is_empty());
        return true;
    }
    assert!(
        !panicked && status.success() && ledger.lines().last().is_some_and(|line| line == "done"),
        "{name}: {status}\nallowed: {:?}\n{}",
        ledger.allowed(),
        std::fs::read_to_string(&log).unwrap()
    );
    false
}
