use std::{
    collections::{HashMap, VecDeque},
    fs::{File, OpenOptions},
    io::{self, BufRead, BufReader, Write},
    path::PathBuf,
    sync::{LazyLock, Mutex},
};

// no top-level B256 import; tests import it under cfg(test)

use crate::consensus::parlia::vote::{VoteData, VoteEnvelope};

/// Keep the last 512 records at startup. Normal writes only append.
/// TODO: Use a bounded WAL like Go-BSC to limit growth between restarts.
const MAX_RECENT_ENTRIES: usize = 512;
/// Scope for malicious vote slashing checks (in blocks).
pub const MALICIOUS_VOTE_SLASH_SCOPE: u64 = 256;
/// Upper bound window for forward-looking rule checks.
pub const UPPER_LIMIT_OF_VOTE_BLOCK_NUMBER: u64 = 11; // keep consistent with BSC

/// Simple LRU-like cache keyed by `target_number` with FIFO eviction.
#[derive(Default)]
struct VoteDataLru {
    capacity: usize,
    order: VecDeque<u64>,
    map: HashMap<u64, VoteData>,
}

impl VoteDataLru {
    fn new(capacity: usize) -> Self {
        Self { capacity, order: VecDeque::new(), map: HashMap::new() }
    }

    fn add(&mut self, key: u64, value: VoteData) {
        if !self.map.contains_key(&key) {
            self.order.push_back(key);
            if self.order.len() > self.capacity {
                if let Some(old) = self.order.pop_front() {
                    self.map.remove(&old);
                }
            }
        }
        self.map.insert(key, value);
    }

    fn contains(&self, key: u64) -> bool {
        self.map.contains_key(&key)
    }

    fn get(&self, key: u64) -> Option<VoteData> {
        self.map.get(&key).cloned()
    }

    // no additional methods
}

/// On-disk journal of produced votes with an in-memory cache for rule checks.
pub struct VoteJournal {
    path: PathBuf,
    lru: VoteDataLru,
    // Held across recovery, atomic replacement and all subsequent appends.
    _lock: File,
}

impl VoteJournal {
    fn resolve_default_path() -> PathBuf {
        // Priority: BSC_VOTE_JOURNAL_DIR -> RETH_DATADIR -> ./voteJournal
        if let Ok(dir) = std::env::var("BSC_VOTE_JOURNAL_DIR") {
            return PathBuf::from(dir).join("votes.jsonl");
        }
        if let Ok(reth_dir) = std::env::var("RETH_DATADIR") {
            return PathBuf::from(reth_dir).join("voteJournal").join("votes.jsonl");
        }
        PathBuf::from("voteJournal").join("votes.jsonl")
    }

    fn lock_journal(path: &std::path::Path) -> io::Result<File> {
        fn acquire(file: File) -> io::Result<File> {
            file.try_lock().map_err(|err| match err {
                std::fs::TryLockError::WouldBlock => io::Error::new(
                    io::ErrorKind::WouldBlock,
                    "vote journal already in use by another process",
                ),
                std::fs::TryLockError::Error(err) => err,
            })?;
            Ok(file)
        }

        // The journal inode changes on trim. Never unlink or replace its lock file.
        let lock_path = path.with_extension("lock");
        if lock_path == path {
            return Err(io::Error::other("vote journal and lock file must be distinct"));
        }
        // On Unix, serialize startup with a writer that could not create votes.lock
        // in a non-writable directory. Release the directory only after acquiring the
        // file lock, even if someone restored permissions or provisioned the file.
        #[cfg(unix)]
        let directory = acquire(File::open(
            path.parent().ok_or_else(|| io::Error::other("missing journal directory"))?,
        )?)?;
        let mut options = OpenOptions::new();
        options.read(true).write(true).create(true).truncate(false);
        match options.open(&lock_path) {
            Ok(file) => acquire(file),
            #[cfg(unix)]
            Err(err)
                if err.kind() == io::ErrorKind::PermissionDenied && !lock_path.try_exists()? =>
            {
                Ok(directory)
            }
            Err(err) => Err(err),
        }
    }

    fn new(path: PathBuf) -> io::Result<Self> {
        // Resolve aliases once so recovery and future writes use the same locked target.
        let path = path.canonicalize()?;
        let lock = Self::lock_journal(&path)?;
        let mut recent = VecDeque::with_capacity(MAX_RECENT_ENTRIES + 1);
        let mut trim = false;
        let mut reader = BufReader::new(File::open(&path)?);
        let mut line = String::new();
        for number in 1_u64.. {
            line.clear();
            let bytes = reader.read_line(&mut line).map_err(|err| {
                io::Error::new(err.kind(), format!("reading line {number}: {err}"))
            })?;
            if bytes == 0 {
                break;
            }
            if !line.ends_with('\n') {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("incomplete vote journal record at line {number}"),
                ));
            }
            let env: VoteEnvelope = serde_json::from_str(&line).map_err(|err| {
                io::Error::new(io::ErrorKind::InvalidData, format!("line {number}: {err}"))
            })?;
            // Keep the exact signed records and reuse evicted line buffers on large journals.
            recent.push_back((env.data, std::mem::take(&mut line)));
            if recent.len() > MAX_RECENT_ENTRIES {
                trim = true;
                if let Some((_, old)) = recent.pop_front() {
                    line = old;
                }
            }
        }

        // Only replace the journal after validating every record, including the discarded prefix.
        if trim {
            let dir = path.parent().ok_or_else(|| io::Error::other("missing journal directory"))?;
            let original = reader.get_ref().metadata()?;
            let replace = || -> io::Result<()> {
                let mut tmp = tempfile::NamedTempFile::new_in(dir)?;
                for (_, record) in &recent {
                    tmp.write_all(record.as_bytes())?;
                }
                tmp.as_file().set_permissions(original.permissions())?;
                tmp.as_file().sync_all()?;
                tmp.persist(&path)?;
                Ok(())
            };
            if let Err(err) = replace() {
                // Only fall back if we can still append to the journal we just validated.
                let current = OpenOptions::new().append(true).open(&path)?.metadata()?;
                #[cfg(unix)]
                {
                    use std::os::unix::fs::MetadataExt;
                    if (current.dev(), current.ino()) != (original.dev(), original.ino()) {
                        return Err(io::Error::other("vote journal replaced during recovery"));
                    }
                }
                if current.len() != original.len() {
                    return Err(io::Error::other("vote journal size changed during recovery"));
                }
                tracing::warn!(target: "bsc::vote", path = %path.display(), %err,
                    "Failed to trim vote journal, keeping the validated history");
            } else {
                // After rename, future votes depend on the new directory entry being durable.
                #[cfg(unix)]
                File::open(dir)?.sync_all()?;
            }
        }

        let mut lru = VoteDataLru::new(MAX_RECENT_ENTRIES);
        for (vote, _) in recent {
            lru.add(vote.target_number, vote);
        }
        Ok(Self { path, lru, _lock: lock })
    }

    /// Check vote rules against the in-memory buffer.
    /// Returns true if the vote is allowed under rules, along with the provided source/target
    /// context.
    pub fn under_rules(&self, source_number: u64, target_number: u64) -> bool {
        // Rule 1: must not publish two distinct votes for the same height
        if self.lru.contains(target_number) {
            tracing::trace!(target: "bsc::vote", reason = "duplicate-height", target_number=target_number, "skip vote production");
            return false;
        }

        // Rule 2: must not vote within the span of its other votes
        // Backward window
        let mut block_number = source_number.saturating_add(1);
        if block_number + MALICIOUS_VOTE_SLASH_SCOPE < target_number {
            block_number = target_number.saturating_sub(MALICIOUS_VOTE_SLASH_SCOPE);
        }
        while block_number < target_number {
            if let Some(vd) = self.lru.get(block_number) {
                if vd.source_number > source_number {
                    tracing::trace!(target: "bsc::vote", reason = "backward-window", block_number=block_number, source_number=source_number, vd.source_number=vd.source_number, "skip vote production");
                    return false;
                }
            }
            block_number += 1;
        }
        // Forward window
        let mut bn = target_number + 1;
        let upper = target_number + UPPER_LIMIT_OF_VOTE_BLOCK_NUMBER;
        while bn <= upper {
            if let Some(vd) = self.lru.get(bn) {
                if vd.source_number < source_number {
                    tracing::trace!(target: "bsc::vote", reason = "forward-window", block_number=bn, source_number=source_number, vd.source_number=vd.source_number, "skip vote production");
                    return false;
                }
            }
            bn += 1;
        }
        true
    }

    /// Append a vote to the journal and update the in-memory cache.
    pub fn write_vote(&mut self, env: &VoteEnvelope) -> std::io::Result<()> {
        // Re-check under the journal lock.
        if !self.under_rules(env.data.source_number, env.data.target_number) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::AlreadyExists,
                "vote violates journal rules",
            ));
        }
        // Allow memory-only mode via env toggle.
        let mem_only = std::env::var("BSC_VOTE_JOURNAL_MEMORY_ONLY")
            .is_ok_and(|v| matches!(v.as_str(), "1" | "true" | "TRUE" | "True"));
        let mut written = Ok(());
        if !mem_only {
            let mut line = serde_json::to_string(env).map_err(std::io::Error::other)?;
            line.push('\n');
            let mut file = OpenOptions::new().append(true).open(&self.path)?;
            // Roll back partial appends on error.
            let len_before = file.metadata()?.len();
            // Persist before the vote can leave the node.
            written = file.write_all(line.as_bytes()).and_then(|()| file.sync_all());
            if written.is_err() {
                let _ = file.set_len(len_before);
            }
        }
        // Claim the height once a write was attempted.
        self.lru.add(env.data.target_number, env.data);
        written
    }
}

/// Cache recovery errors as well as success: no caller may use partial vote history.
static GLOBAL_JOURNAL: LazyLock<io::Result<Mutex<VoteJournal>>> = LazyLock::new(|| {
    let path = VoteJournal::resolve_default_path();
    VoteJournal::new(path.clone()).map(Mutex::new).map_err(|err| {
        io::Error::new(err.kind(), format!("cannot recover vote journal {}: {err}", path.display()))
    })
});

/// Recover the same journal used by the producer before node services start.
pub fn initialize() -> io::Result<()> {
    global().map(drop)
}

/// Get a guard to the global vote journal.
///
/// The guard is deliberately held across the journal's file I/O in [`persist_vote`]: the
/// rules check and the append have to be one atomic step, or two votes for the same height
/// could both pass the check and be signed. The write is a single small append plus
/// `sync_all`, and vote signing is once per block, so the contention is bounded.
///
/// Poisoning panics rather than recovering: a panic mid-`write_vote` can leave the in-memory
/// height claim and the on-disk journal disagreeing, and silently continuing with that is how
/// a double sign gets through.
pub fn global() -> io::Result<std::sync::MutexGuard<'static, VoteJournal>> {
    let journal =
        GLOBAL_JOURNAL.as_ref().map_err(|err| io::Error::new(err.kind(), err.to_string()))?;
    Ok(journal.lock().expect("vote journal poisoned"))
}

/// Helper for external modules to check the rules via global journal.
pub fn under_rules(source_number: u64, target_number: u64) -> bool {
    global().is_ok_and(|journal| journal.under_rules(source_number, target_number))
}

/// Helper for external modules to persist a signed vote via global journal.
///
/// `io::Error` as-is: `AlreadyExists` = violates the journal rules (benign during a reorg),
/// anything else = storage fault. A `String` would make those indistinguishable.
pub fn persist_vote(env: &VoteEnvelope) -> std::io::Result<()> {
    global()?.write_vote(env)
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloy_primitives::B256;

    fn empty_journal() -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("votes.jsonl");
        File::create_new(&path).unwrap();
        (dir, path)
    }

    fn mk_env(src_n: u64, src_h: B256, tgt_n: u64, tgt_h: B256) -> VoteEnvelope {
        VoteEnvelope {
            vote_address: Default::default(),
            signature: Default::default(),
            data: VoteData {
                source_number: src_n,
                source_hash: src_h,
                target_number: tgt_n,
                target_hash: tgt_h,
            },
        }
    }

    #[test]
    fn rule1_duplicate_height_disallowed() {
        let (_dir, path) = empty_journal();
        let mut j = VoteJournal::new(path).unwrap();
        let env = mk_env(90, B256::from([1u8; 32]), 100, B256::from([2u8; 32]));
        let dup = mk_env(90, B256::from([1u8; 32]), 100, B256::from([3u8; 32]));
        j.write_vote(&env).unwrap();
        assert!(!j.under_rules(95, 100));
        // write_vote itself must refuse, not just the pre-filter: the caller's check runs
        // under a separate lock acquisition, so two tasks can both get past it.
        let err = j.write_vote(&dup).expect_err("equivocating vote must be refused");
        assert_eq!(err.kind(), std::io::ErrorKind::AlreadyExists);
    }

    #[test]
    fn open_failure_is_reported_and_not_recorded() {
        // A journal removed after recovery cannot be opened for append. Only failures
        // *before* any byte is written leave the journal untouched; a write or fsync that
        // fails afterwards still claims the height (see `lru.add` in `write_vote`).
        let (_dir, path) = empty_journal();
        let mut j = VoteJournal::new(path.clone()).unwrap();
        std::fs::remove_file(&path).unwrap();
        assert!(j.write_vote(&mk_env(90, B256::ZERO, 100, B256::ZERO)).is_err());
        assert!(j.under_rules(95, 100), "failed write must leave the journal untouched");
    }

    #[test]
    fn rule2_backward_across_span_disallowed() {
        let (_dir, path) = empty_journal();
        let mut j = VoteJournal::new(path).unwrap();
        // Previous vote with target 125 and source 120
        let env = mk_env(120, B256::from([3u8; 32]), 125, B256::from([4u8; 32]));
        j.write_vote(&env).unwrap();
        // New vote spans across: source 110, target 130 should be invalid (sees prior at 125 with
        // higher source)
        assert!(!j.under_rules(110, 130));
    }

    #[test]
    fn rule2_forward_within_span_disallowed() {
        let (_dir, path) = empty_journal();
        let mut j = VoteJournal::new(path).unwrap();
        // Previous vote with target 110 and lower source 90
        let env = mk_env(90, B256::from([5u8; 32]), 110, B256::from([6u8; 32]));
        j.write_vote(&env).unwrap();
        // New vote source 100, target 105: forward window includes 106..116; contains 110 with
        // vd.source=90 < 100 => invalid
        assert!(!j.under_rules(100, 105));
    }

    #[test]
    fn allowed_vote_when_no_conflict() {
        let (_dir, path) = empty_journal();
        let mut j = VoteJournal::new(path).unwrap();
        // Old vote far behind
        let env = mk_env(80, B256::from([7u8; 32]), 90, B256::from([8u8; 32]));
        j.write_vote(&env).unwrap();
        assert!(j.under_rules(100, 110));
    }

    #[test]
    fn recovery_rejects_an_incomplete_or_unreadable_history() {
        let (_dir, path) = empty_journal();
        let good = serde_json::to_string(&mk_env(10, B256::ZERO, 20, B256::ZERO)).unwrap();
        for tail in [b"{bad}\n".as_slice(), b"\xff\n", good.as_bytes()] {
            std::fs::write(&path, [good.as_bytes(), b"\n", tail].concat()).unwrap();
            let err = VoteJournal::new(path.clone()).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("line 2"), "{err}");
        }
        std::fs::remove_file(&path).unwrap();
        assert_eq!(VoteJournal::new(path).err().unwrap().kind(), io::ErrorKind::NotFound);
    }

    fn journal_lines() -> Vec<String> {
        (1..=513)
            .map(|n| {
                let mut vote = mk_env(n - 1, B256::ZERO, n, B256::ZERO);
                vote.signature[0] = n as u8;
                format!("{}\n", serde_json::to_string(&vote).unwrap())
            })
            .collect()
    }

    #[test]
    fn recovery_keeps_last_512_complete_records_and_allows_append() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("votes.jsonl");
        let lines = journal_lines();
        std::fs::write(&path, lines.concat()).unwrap();

        let mut journal = VoteJournal::new(path.clone()).unwrap();
        let retained = std::fs::read_to_string(&path).unwrap();
        assert_eq!(retained.lines().count(), 512);
        assert_eq!(retained, lines[1..].concat());
        assert!(!journal.under_rules(1, 2));
        assert!(!journal.under_rules(512, 513));

        journal.write_vote(&mk_env(513, B256::ZERO, 514, B256::ZERO)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 513);
        drop(journal);
        let reopened = VoteJournal::new(path.clone()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 512);
        assert!(!reopened.under_rules(513, 514));
    }

    #[test]
    fn recovery_excludes_a_second_process_across_trim_and_append() {
        const CHILD_PATH: &str = "RETH_BSC_TEST_COMPETING_JOURNAL";
        if let Some(path) = std::env::var_os(CHILD_PATH) {
            let err = VoteJournal::new(path.into()).err().expect("journal already in use");
            assert_eq!(err.kind(), io::ErrorKind::WouldBlock, "{err}");
            return;
        }

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("votes.jsonl");
        std::fs::write(&path, journal_lines().concat()).unwrap();
        let mut writer = VoteJournal::new(path.clone()).unwrap();
        // The original inode has been replaced. Make the journal eligible for another trim.
        writer.write_vote(&mk_env(513, B256::ZERO, 514, B256::ZERO)).unwrap();
        let before = std::fs::read(&path).unwrap();
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", std::thread::current().name().unwrap(), "--nocapture"])
            .env(CHILD_PATH, &path)
            .output()
            .unwrap();
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("test result: ok. 1 passed;"),
            "{stdout}\n{stderr}"
        );
        assert_eq!(std::fs::read(&path).unwrap(), before);

        drop(writer);
        let mut reopened = VoteJournal::new(path).unwrap();
        let conflict = mk_env(513, B256::ZERO, 514, B256::from([1; 32]));
        assert_eq!(
            reopened.write_vote(&conflict).unwrap_err().kind(),
            io::ErrorKind::AlreadyExists
        );
    }

    #[test]
    #[cfg(unix)]
    fn recovery_can_append_when_the_directory_disallows_trimming() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("votes.jsonl");
        let history = journal_lines().concat();
        std::fs::write(&path, &history).unwrap();
        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
        // Privileged test runners can bypass directory permissions.
        if tempfile::NamedTempFile::new_in(dir.path()).is_ok() {
            return;
        }
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o400)).unwrap();
        let err = VoteJournal::new(path.clone()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);

        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let mut journal = VoteJournal::new(path.clone()).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), history);
        assert!(!journal.under_rules(1, 2));
        assert!(!journal.under_rules(512, 513));
        journal.write_vote(&mk_env(513, B256::ZERO, 514, B256::ZERO)).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap().lines().count(), 514);

        std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o700)).unwrap();
        // Restoring directory permissions must not allow a competing lock file.
        let lock_path = path.with_extension("lock");
        assert!(!lock_path.exists());
        File::create_new(&lock_path).unwrap();
        let err = VoteJournal::new(path.clone()).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
        drop(journal);
        let reopened = VoteJournal::new(path.clone()).unwrap();
        assert!(!reopened.under_rules(513, 514));
        assert_eq!(std::fs::read_to_string(path).unwrap().lines().count(), 512);
    }

    #[cfg(unix)]
    #[test]
    fn a_symlink_cannot_bypass_the_journal_lock() {
        let (dir, path) = empty_journal();
        let alias = dir.path().join("alias.jsonl");
        std::os::unix::fs::symlink(&path, &alias).unwrap();
        let _writer = VoteJournal::new(alias).unwrap();
        let err = VoteJournal::new(path).err().unwrap();
        assert_eq!(err.kind(), io::ErrorKind::WouldBlock);
    }

    #[test]
    fn recovery_validates_the_entire_journal_before_replacing_it() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("votes.jsonl");
        let history = journal_lines().concat();
        for damaged in [format!("bad\n{history}"), format!("{history}{{")] {
            std::fs::write(&path, &damaged).unwrap();
            let err = VoteJournal::new(path.clone()).err().unwrap();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert_eq!(std::fs::read_to_string(&path).unwrap(), damaged);
        }
    }

    #[test]
    fn persistence_reloads_buffer() {
        let (_dir, path) = empty_journal();
        {
            let mut j = VoteJournal::new(path.clone()).unwrap();
            let env1 = mk_env(10, B256::from([9u8; 32]), 20, B256::from([10u8; 32]));
            let env2 = mk_env(30, B256::from([11u8; 32]), 40, B256::from([12u8; 32]));
            j.write_vote(&env1).unwrap();
            j.write_vote(&env2).unwrap();
        }
        // Reopen
        let j2 = VoteJournal::new(path).unwrap();
        // Rule1: contains 40
        assert!(!j2.under_rules(35, 40));
        // Rule2 forward: with source 35 target 33, forward window includes 34..44; 40 present with
        // vd.source=30 < 35 => invalid
        assert!(!j2.under_rules(35, 33));
    }
}
