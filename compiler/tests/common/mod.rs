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
        std::env::var("BMB_UNDER_TEST").unwrap_or_else(|_| env!("CARGO_BIN_EXE_bmb").to_string())
    })
}

/// Whether a soundness fuzzer's run is one whose statistics must show
/// every kind of outcome: the default seed (the per-push gate's, which is
/// known to) or a run of a chosen number of batches. A few batches at a
/// chosen seed (the nightly `queries` job, which only keeps the programs)
/// show whichever kinds chance gives them.
pub fn coverage_expected() -> bool {
    std::env::var("BMB_SOUND_SEED").is_err() || std::env::var("BMB_SOUND_ITERS").is_ok()
}
