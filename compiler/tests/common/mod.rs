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
