//! Proof cache. An obligation is cached only once proved, and
//! its key is the SHA-256 of the exact text the solver received (options,
//! prelude, revealed definitions, declarations, query; with canonical
//! symbols, ADR-0063, `smt::canonical`) plus the solver version and the
//! memory limit the query is asked under (`smt::query_memory_mb`, ADR-0129).
//! The same text gives the same answer from the pinned solver under the same
//! limits, so a hit is as good as running it. Anything that changes the query
//! (a callee's contract, a revealed definition, the encoding, `rlimit`, the
//! seed) changes the key, and so does the memory limit, which is not in the
//! text: a proof found under the gate's limit does not answer the lint's
//! advisory query of the same text, which runs under a smaller one. An advisory query's `rlimit` is its own too (ADR-0131), and that
//! one is in the text (`verify::query_header`), so the two differ there as
//! well. An obligation that is not proved is decided again by every run;
//! the solver's answers to its queries are kept apart (`Answers`, ADR-0198).
//!
//! The file is trusted like the source tree: whoever can write it can mark an
//! obligation proved. It lives in the workspace (`.bmb-cache/proofs`).

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::rc::Rc;

use crate::incremental::{escape_path, unescape};

pub const FILE: &str = "proofs";
/// v6: the stage bit `LATE_RETRY` says the retry ran, proved or not; a v5 file
/// is not read.
const MAGIC: &str = "bmb proof cache v6";

/// Stage bits of an entry: the ground-instance retry ran at the probe's
/// share, and after the full query (which then stopped at its share, or
/// at the limit).
pub const EARLY_RETRY: u8 = 1;
pub const LATE_RETRY: u8 = 2;

/// What the solver said to the queries that proved nothing (ADR-0198):
/// `DIR/answers`. An entry is a conversation: the commands that followed a
/// query's text, from `(check-sat)` on, each with its answer, in order. The
/// solver connection repeats it (`smt::Solver::tell`), so every reader of
/// an answer works as if the solver had been asked. An entry stands for a
/// later query only when it says `sat`, `unknown` within the limits of the
/// query, or the memory limit (`stands`): never `unsat`, which a proof
/// needs, and never the backstop, which is the machine's (ADR-0152).
#[derive(Default)]
pub struct Answers {
    /// key -> (when it was asked last, the conversation: each command and,
    /// after it, its answer)
    known: BTreeMap<String, (u64, Vec<String>)>,
    now: u64,
}

const ANSWERS: &str = "answers";
const ANSWERS_MAGIC: &str = "bmb answers v1\n";
/// How many queries the file holds: those asked last.
const ANSWERS_KEPT: usize = 1024;
/// The answer that stands for a process ended at the memory limit.
pub const MEMORY: &str = "memory";

impl Answers {
    fn stands(said: &[String]) -> bool {
        match said.get(1).map(String::as_str) {
            Some("sat" | MEMORY) => true,
            Some("unknown") => said.get(3).is_some_and(|why| !why.contains("timeout")),
            _ => false,
        }
    }

    /// The answer to `cmd` as command `n` after the text of `key`.
    pub fn get(&mut self, key: &str, n: usize, cmd: &str) -> Option<String> {
        let (when, said) = self.known.get_mut(key)?;
        let known = said.get(2 * n)? == cmd && Self::stands(said);
        self.now += 1;
        *when = self.now;
        said.get(2 * n + 1).filter(|_| known).cloned()
    }

    /// Command `n` after the text of `key` got `answer`; what was known to
    /// follow followed another command.
    pub fn put(&mut self, key: &str, n: usize, cmd: &str, answer: &str) {
        let e = self.known.entry(key.to_string()).or_default();
        self.now += 1;
        e.0 = self.now;
        e.1.truncate(2 * n);
        e.1.extend([cmd.to_string(), answer.to_string()]);
    }

    /// The first `n` commands after the text of `key`.
    pub fn commands(&self, key: &str, n: usize) -> Vec<String> {
        let said = self.known.get(key).map_or(&[][..], |e| &e.1);
        said.iter().step_by(2).take(n).cloned().collect()
    }

    /// One line per query, the one asked last at the end: its key, then its
    /// commands and answers, escaped, between spaces.
    fn load(dir: &Path) -> Answers {
        let mut a = Answers::default();
        let text = std::fs::read_to_string(dir.join(ANSWERS)).unwrap_or_default();
        let lines = text.strip_prefix(ANSWERS_MAGIC).unwrap_or_default().lines();
        for line in lines {
            let words: Option<Vec<String>> = line.split(' ').map(unescape).collect();
            if let Some((key, said)) = words.as_deref().and_then(|w| w.split_first())
                && Self::stands(said)
            {
                a.now += 1;
                a.known.insert(key.clone(), (a.now, said.to_vec()));
            }
        }
        a
    }

    fn save(&self, dir: &Path) -> std::io::Result<()> {
        let kept = self.known.iter().filter(|x| Self::stands(&x.1.1));
        let mut kept: Vec<_> = kept.map(|(key, (when, said))| (when, key, said)).collect();
        kept.sort();
        let mut out = String::from(ANSWERS_MAGIC);
        for (_, key, said) in &kept[kept.len().saturating_sub(ANSWERS_KEPT)..] {
            out.push_str(key);
            for word in said.iter() {
                out += &format!(" {}", escape_path(word));
            }
            out.push('\n');
        }
        match std::fs::read_to_string(dir.join(ANSWERS)) {
            Ok(old) if old == out => Ok(()),
            Err(_) if kept.is_empty() => Ok(()),
            _ => write(dir, ANSWERS, &out),
        }
    }
}

/// Writes `dir/name` through a file beside it.
fn write(dir: &Path, name: &str, text: &str) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let tmp = dir.join(format!("{name}.tmp"));
    crate::workspace::write_new(&tmp, text)?;
    std::fs::rename(tmp, dir.join(name))
}

#[derive(Default)]
pub struct ProofCache {
    /// key -> (contribution to the definition's `rlimit` total, to its max,
    /// the retries that ran: `EARLY_RETRY`, `LATE_RETRY`). The stage bits
    /// let a hit print the same script as the run that stored it.
    known: BTreeMap<String, (u64, u64, u8)>,
    added: usize,
    pub hits: usize,
    pub misses: usize,
    /// Shared with the solver that serves this cache.
    pub answers: Rc<RefCell<Answers>>,
    /// `Answers::now` when an obligation was last not found.
    asked: u64,
}

impl ProofCache {
    /// The key of `query` as the encoder writes it, asked now: the text the
    /// solver receives is its canonical form (ADR-0063), so a renamed
    /// program's query has the same key; the memory limit is the one a query
    /// asked now is decided under (the gate's, or the advisory one).
    pub fn key(query: &str) -> String {
        Self::key_under(crate::smt::query_memory_mb(), query)
    }

    /// As `key`, for a query decided under `memory` megabytes.
    pub fn key_under(memory: u64, query: &str) -> String {
        let mut text = String::from(crate::toolchain::z3_version());
        text.push_str(&format!("\nmemory {memory}"));
        text.push('\n');
        text.push_str(&crate::smt::canonical(query));
        crate::sha256::hex(text.as_bytes())
    }

    pub fn get(&mut self, key: &str) -> Option<(u64, u64, u8)> {
        let hit = self.known.get(key).copied();
        if hit.is_some() {
            self.hits += 1;
        } else {
            self.misses += 1;
            self.asked = self.answers.borrow().now;
        }
        hit
    }

    /// The obligation last asked for is proved: what its queries were
    /// answered on the way is not asked again.
    pub fn insert(&mut self, key: String, total: u64, max: u64, stages: u8) {
        let mut answers = self.answers.borrow_mut();
        answers.known.retain(|_, e| e.0 <= self.asked);
        if self.known.insert(key, (total, max, stages)).is_none() {
            self.added += 1;
        }
    }

    pub fn path(dir: &Path) -> PathBuf {
        dir.join(FILE)
    }

    /// Loads `dir/proofs`; a missing or foreign file is an empty cache.
    pub fn load(dir: &Path) -> ProofCache {
        let mut c = ProofCache::default();
        *c.answers.borrow_mut() = Answers::load(dir);
        let Ok(text) = std::fs::read_to_string(Self::path(dir)) else {
            return c;
        };
        let mut lines = text.lines();
        if lines.next() != Some(MAGIC) {
            return c;
        }
        for line in lines {
            let mut it = line.split(' ');
            if let (Some(k), Some(t), Some(m), Some(r)) =
                (it.next(), it.next(), it.next(), it.next())
                && let (Ok(t), Ok(m)) = (t.parse(), m.parse())
                && k.starts_with("sha256:")
                && let Ok(r) = r.parse::<u8>()
                && r <= EARLY_RETRY | LATE_RETRY
            {
                c.known.insert(k.to_string(), (t, m, r));
            }
        }
        c
    }

    /// Writes the cache back when something was added. Sorted, so the file
    /// is deterministic.
    pub fn save(&self, dir: &Path) -> std::io::Result<()> {
        self.answers.borrow().save(dir)?;
        if self.added == 0 {
            return Ok(());
        }
        let mut out = format!("{MAGIC}\n");
        for (k, (t, m, r)) in &self.known {
            out.push_str(&format!("{k} {t} {m} {r}\n"));
        }
        write(dir, FILE, &out)
    }
}
