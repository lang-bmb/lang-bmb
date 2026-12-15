#![allow(dead_code)]

pub mod cli;
pub mod json;
pub mod jsonl;
pub mod scalar;
pub mod trap;

/// The `bmb` executable the tests drive: the one cargo built beside them,
/// or the program `BMB_UNDER_TEST` names. With that variable set, every
/// test that runs the command line runs another compiler with the same
/// commands, such as the port built by itself (`scripts/bootstrap.py`).
pub fn bmb() -> &'static str {
    static BIN: std::sync::OnceLock<String> = std::sync::OnceLock::new();
    BIN.get_or_init(|| {
        no_crash_reports();
        std::env::var("BMB_UNDER_TEST").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bmb").to_string())
    })
}

/// Keeps the machine's crash reporter away from the programs the tests
/// run. A check that fails ends a compiled program by a trap, a signal
/// that dumps core, and the fuzzers run thousands of such programs on
/// purpose. Where the kernel hands a core to a program (`core_pattern`
/// with a pipe, as Ubuntu's `apport`), every one of them starts a
/// reporter that outlives it: on the nightly runner hundreds stood at
/// once and a seed of three seconds took ten minutes. A core limit of
/// one byte is the value at which the kernel starts no such program; it
/// is set on this test process (`prlimit`, where the machine has it) and
/// every process it starts has it from there. The signal a program ends
/// by is the same.
fn no_crash_reports() {
    let me = std::process::id().to_string();
    let _ = std::process::Command::new("prlimit")
        .args(["--pid", &me, "--core=1:1"])
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
}

/// Whether a soundness fuzzer's run is one whose statistics must show
/// every kind of outcome: the default seed (the per-push gate's, which is
/// known to) or a run of a chosen number of batches. A few batches at a
/// chosen seed (the nightly `queries` job, which only keeps the programs)
/// show whichever kinds chance gives them.
pub fn coverage_expected() -> bool {
    std::env::var("BMB_SOUND_SEED").is_err() || std::env::var("BMB_SOUND_ITERS").is_ok()
}

/// The clock of one fuzzing seed. A seed that takes long either holds a
/// query the solver does not stop on, or ran while the machine was slow;
/// the two are told apart by what the machine did meanwhile, so a seed
/// over thirty seconds is reported with the machine's load and the share
/// of processor time it gave to work and had taken from it, and with the
/// processes it then held (Linux's `/proc`; elsewhere the seed's time
/// alone).
pub struct SeedClock {
    started: std::time::Instant,
    cpu: Option<[u64; 3]>,
}

impl SeedClock {
    pub fn start() -> SeedClock {
        let _ = bmb();
        SeedClock {
            started: std::time::Instant::now(),
            cpu: cpu_times(),
        }
    }

    /// `seed N: TIME`, with the machine's state after it for a long seed.
    pub fn line(&self, seed: u64) -> String {
        let took = self.started.elapsed();
        let mut line = format!("seed {seed}: {took:?}");
        if took.as_secs() < 30 {
            return line;
        }
        if let (Some(a), Some(b)) = (self.cpu, cpu_times()) {
            let total = b[0].saturating_sub(a[0]).max(1);
            let busy = b[1].saturating_sub(a[1]);
            let stolen = b[2].saturating_sub(a[2]);
            let load = std::fs::read_to_string("/proc/loadavg").unwrap_or_default();
            let load: Vec<&str> = load.split_whitespace().take(3).collect();
            line.push_str(&format!(
                " (machine: busy {}%, stolen {}% of all processors, load {}; processes: {})",
                busy * 100 / total,
                stolen * 100 / total,
                load.join(" "),
                processes()
            ));
        }
        line
    }
}

/// The processes of the machine now: how many, and the four commonest
/// command names with their counts. A load far above the processor count
/// names its cause here.
fn processes() -> String {
    let mut names: Vec<String> = Vec::new();
    if let Ok(dir) = std::fs::read_dir("/proc") {
        for entry in dir.flatten() {
            let name = entry.file_name();
            let Some(pid) = name.to_str() else { continue };
            if !pid.bytes().all(|b| b.is_ascii_digit()) {
                continue;
            }
            if let Ok(comm) = std::fs::read_to_string(entry.path().join("comm")) {
                names.push(comm.trim().to_string());
            }
        }
    }
    let all = names.len();
    names.sort();
    let mut counts: Vec<(usize, String)> = Vec::new();
    for name in names {
        match counts.last_mut() {
            Some((n, last)) if *last == name => *n += 1,
            _ => counts.push((1, name)),
        }
    }
    counts.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.cmp(&b.1)));
    let top: Vec<String> = counts
        .iter()
        .take(4)
        .map(|(n, name)| format!("{name} {n}"))
        .collect();
    format!("{all}, most {}", top.join(", "))
}

/// The processor time of the whole machine so far, in ticks: all of it,
/// the part spent working (everything but idle and waiting for I/O), and
/// the part a hypervisor took.
fn cpu_times() -> Option<[u64; 3]> {
    let stat = std::fs::read_to_string("/proc/stat").ok()?;
    let fields: Vec<u64> = stat
        .lines()
        .next()?
        .split_whitespace()
        .skip(1)
        .filter_map(|f| f.parse().ok())
        .collect();
    if fields.len() < 8 {
        return None;
    }
    let total: u64 = fields[..8].iter().sum();
    Some([total, total - fields[3] - fields[4], fields[7]])
}
