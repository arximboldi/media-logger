//! The append-only log and its hash chain.
//!
//! The log tree is the only durable state. The chain head is the hash of the
//! last line of the most recent file, and pending anchors are day files
//! without a token beside them, so neither is cached anywhere — a cache would
//! be a second source of truth able to disagree with the first.

use std::fs::{self, File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use anyhow::{bail, Context, Result};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Timestamp, Zoned};
use rustix::fs::{flock, FlockOperation};
use sha2::{Digest, Sha256};

use crate::event::{
    Event, FullBeat, PlayerState, Record, RestartReason, Sink, Stream, GENESIS, SCHEMA_VERSION,
};

/// Append-only writer for one host's tree.
pub struct Log {
    host_root: PathBuf,
    host: String,
    head: String,
    /// The newest time any record in the tree was written at, by whichever
    /// clock wrote it.
    last: Option<jiff::Timestamp>,
    open: Option<OpenDay>,
    /// Held for the writer's lifetime. Two daemons appending to one tree
    /// would interleave lines and break the chain in a way indistinguishable
    /// from tampering, which is precisely the claim the chain exists to
    /// refute. Released by the kernel when the process dies, so a crash
    /// leaves nothing to clean up.
    _lock: File,
}

struct OpenDay {
    date: Date,
    file: File,
    lines: u64,
    len: u64,
    /// The trailing heartbeat, while it is still the last line.
    beat: Option<BeatAnchor>,
}

/// Where the trailing heartbeat sits, so a continuing run can replace it.
struct BeatAnchor {
    offset: u64,
    /// Chain head before that line, which a replacement keeps as its `prev`.
    prev: String,
    /// The state it reports; a sample matching this continues the run.
    state: String,
    /// When the run began, as written into the line.
    since: String,
    /// Samples the line stands for.
    count: u32,
    /// When the line was first appended, bounding how long it may go on
    /// being replaced, and when its latest sample was taken.
    ///
    /// Both on the wall clock, never the monotonic one. A monotonic clock
    /// stops while the machine is suspended, so it saw a night's sleep as
    /// no time at all -- and a run that was open at midnight went on
    /// absorbing samples the next afternoon, as one line claiming a sample
    /// every twenty seconds across hours in which nothing was sampled.
    opened: Timestamp,
    latest: Timestamp,
}

/// Longest a single line may keep absorbing samples.
///
/// A crash during the replacing write corrupts that line and takes the run
/// it stood for. The window is one `write` wide and the risk small, but a
/// run is otherwise unbounded -- an undisturbed night would put eight hours
/// of liveness in a single line. A fresh line each hour caps what one mishap
/// can cost, for 24 lines a day.
const MAX_RUN: Duration = Duration::from_secs(3600);

/// Longest silence, in seconds, between two samples that still belong to
/// one unbroken stretch of sampling: three intervals, and never under a
/// minute.
///
/// A run is the claim that the state was sampled every interval and did not
/// change. A late sample is ordinary -- the loop was busy with a timestamp
/// request, the machine was loaded -- and three missed ones are not: by
/// then nobody was watching, and what happened in between is not something
/// the next sample can vouch for. The writer ends a run on this and a
/// report ends a stretch on it, so it is defined once, here.
///
/// No ceiling. There was one, of an hour, from when a report guessed the
/// interval and could guess it absurdly long; with the interval stated, a
/// ceiling only means a daemon set to beat rarely never joins two beats.
pub fn run_gap(every_secs: f64) -> f64 {
    (3.0 * every_secs).max(60.0)
}

/// What `resume` found, when it found no usable predecessor.
pub struct Restart {
    pub reason: RestartReason,
    pub detail: Option<String>,
}

impl Log {
    /// Opens the log for `host` under `logs_root`, establishing what state it
    /// is in.
    ///
    /// This owns the whole startup decision — refuse, derive, truncate, or
    /// restart — because they are one question about the log's condition.
    /// Splitting them would let a caller perform some and not others.
    ///
    /// A missing `logs_root` is refused rather than treated as a first run: an
    /// unmounted or not-yet-synced share is indistinguishable from a fresh
    /// install, and guessing wrong starts a new chain while the real history
    /// sits unmounted underneath.
    /// The `chain_restart` line is written here rather than returned for the
    /// caller to write, so a restarted chain cannot reach disk undeclared.
    pub fn resume(logs_root: &Path, host: &str, now: &Zoned) -> Result<(Self, Option<Restart>)> {
        let mut restart = None;
        if !logs_root.exists() {
            fs::create_dir_all(logs_root)
                .with_context(|| format!("creating logs root {}", logs_root.display()))?;
            restart = Some(Restart {
                reason: RestartReason::CreatedRoot,
                detail: Some(format!("logs root {} did not exist", logs_root.display())),
            });
        } else if !logs_root.is_dir() {
            bail!(
                "logs root {} exists but is not a directory",
                logs_root.display()
            );
        }

        let host_root = logs_root.join(host);
        let _lock = lock_tree(logs_root, host)?;

        if restart.is_none() && !host_root.exists() {
            fs::create_dir_all(&host_root)
                .with_context(|| format!("creating host tree {}", host_root.display()))?;
            restart = Some(Restart {
                reason: RestartReason::NewHost,
                detail: Some(format!(
                    "no tree for host {host} under {}",
                    logs_root.display()
                )),
            });
        }

        let mut head = GENESIS.to_owned();
        let mut last = None;
        if restart.is_none() {
            let (tip, newest) = tip_file(&host_root)?;
            last = newest;
            match tip {
                None => {
                    restart = Some(Restart {
                        reason: RestartReason::EmptyTree,
                        detail: Some("host tree holds no log files".to_owned()),
                    })
                }
                Some(path) => match recover_tail(&path)? {
                    Some(recovered) => head = recovered,
                    None => {
                        restart = Some(Restart {
                            reason: RestartReason::UnreadableTail,
                            detail: Some(format!("no intact line in {}", path.display())),
                        })
                    }
                },
            }
        }

        let mut log = Log {
            host_root,
            host: host.to_owned(),
            head,
            last,
            open: None,
            _lock,
        };
        if let Some(restart) = &restart {
            log.append(
                &Event::ChainRestart {
                    reason: restart.reason,
                    detail: restart.detail.clone(),
                },
                now,
            )?;
        }
        Ok((log, restart))
    }

    /// The newest record's time, if `now` is earlier than it.
    ///
    /// A clock reading before something this log already wrote is wrong,
    /// and what it would write next would be filed under a day that has
    /// long passed. Newest anywhere in the tree, not merely at the chain's
    /// end: a wrong clock that did get to write leaves the chain ending at
    /// a time as wrong as itself, which it would pass at once. See the
    /// daemon's startup, which waits on this.
    pub fn behind(&self, now: &Zoned) -> Option<jiff::Timestamp> {
        self.last.filter(|last| now.timestamp() < *last)
    }

    /// Appends one event, rolling to a new day file first if the local date
    /// has changed. Returns the new chain head.
    pub fn append(&mut self, event: &Event, now: &Zoned) -> Result<String> {
        self.ensure_day(now)?;
        self.write_record(event, now)
    }

    /// Opens today's file, closing yesterday's with a `rollover` line.
    ///
    /// The rollover is written when the first event after midnight arrives,
    /// which the heartbeat interval bounds. Its timestamp therefore falls in
    /// the new day while the line itself closes the old file — that is the
    /// transition it marks.
    fn ensure_day(&mut self, now: &Zoned) -> Result<()> {
        let date = now.date();
        match &self.open {
            Some(open) if open.date == date => return Ok(()),
            Some(open) => {
                let closing = Event::Rollover {
                    chain_head: self.head.clone(),
                    line_count: open.lines,
                    date: open.date.to_string(),
                };
                self.write_record(&closing, now)?;
                self.open = None;
            }
            None => {}
        }

        let path = self.day_path(date);
        let parent = path
            .parent()
            .expect("day path always has a month directory");
        fs::create_dir_all(parent)
            .with_context(|| format!("creating month directory {}", parent.display()))?;

        let lines = if path.exists() {
            // A crash during this file's last write leaves a torn line, and
            // the file the chain ends in need not be this one -- a crash on
            // a day's first write leaves the chain ending in the day before,
            // which is the only file resume repairs. Appending after a torn
            // line would fuse it with the next into one unreadable line.
            // This is today's file, never yet stamped, so cutting what was
            // never finished alters nothing anyone has vouched for.
            recover_tail(&path)?;
            count_lines(&path)?
        } else {
            0
        };
        // Read-write rather than append-only: a continuing heartbeat replaces
        // the line it continues. The exclusive tree lock makes this safe --
        // there is never a second writer whose appends could interleave.
        let mut file = OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            // Never truncate: reopening a day mid-way must keep what is there.
            .truncate(false)
            .open(&path)
            .with_context(|| format!("opening {}", path.display()))?;
        let len = file.seek(SeekFrom::End(0))?;

        self.open = Some(OpenDay {
            date,
            file,
            lines,
            len,
            beat: None,
        });
        Ok(())
    }

    fn write_record(&mut self, event: &Event, now: &Zoned) -> Result<String> {
        let head = self.put(event, now, None)?;
        // The heartbeat is no longer the last line, so it can no longer be
        // replaced in place.
        if let Some(open) = self.open.as_mut() {
            open.beat = None;
        }
        Ok(head)
    }

    /// Writes a record, either appended or replacing the line at `at`.
    fn put(&mut self, event: &Event, now: &Zoned, at: Option<(u64, String)>) -> Result<String> {
        let (offset, prev) = match &at {
            Some((offset, prev)) => (Some(*offset), prev.clone()),
            None => (None, self.head.clone()),
        };
        let (kind, data) = event.split()?;
        let record = Record {
            v: SCHEMA_VERSION,
            ts: format_local(now),
            ts_utc: format_utc(now),
            host: self.host.clone(),
            kind,
            data,
            prev,
        };
        let line = serde_json::to_string(&record).context("serialising record")?;

        {
            let open = self.open.as_mut().context("no day file open")?;
            let at = offset.unwrap_or(open.len);
            open.file.seek(SeekFrom::Start(at))?;
            open.file.write_all(line.as_bytes())?;
            open.file.write_all(b"\n")?;
            open.len = at + line.len() as u64 + 1;
            // A replacement is never shorter than what it replaces -- only
            // `beats` grows -- but truncate anyway so no stale bytes can
            // survive a format change.
            open.file.set_len(open.len)?;
            open.file.flush()?;
            // A hole torn in the chain by a power cut is indistinguishable
            // from tampering, so pay for the sync on every line.
            open.file.sync_data()?;
            if offset.is_none() {
                open.lines += 1;
            }
        }

        self.head = hash_line(&line);
        self.last = self.last.max(Some(now.timestamp()));
        Ok(self.head.clone())
    }

    /// Records a heartbeat from the state a sample observed.
    ///
    /// A sample reporting the same state as the trailing heartbeat replaces
    /// that line rather than adding another, so a run of unchanged samples
    /// costs one line while the log stays no more than one sample behind.
    /// Only the open day's last line is ever rewritten; a closed, stamped day
    /// never changes.
    ///
    /// The run accounting lives here rather than in the caller because it is
    /// a fact about the file: how many samples that line now stands for, and
    /// since when. A caller keeping its own count would drift from the line
    /// the moment the two disagreed about where a run began.
    ///
    /// `every` is the interval the caller samples at. It is written into
    /// the line, so a run says how far apart its samples were rather than
    /// leaving a reader to divide, and it is what decides that a sample has
    /// come too late to belong to the run before it: a machine that slept,
    /// a daemon that was frozen. Such a sample opens a new line, and the
    /// hole between the two lines is there to be seen.
    pub fn beat(
        &mut self,
        players: Vec<PlayerState>,
        streams: Vec<Stream>,
        sink: Option<Sink>,
        state: String,
        every: Duration,
        now: &Zoned,
    ) -> Result<()> {
        self.ensure_day(now)?;

        let taken = now.timestamp();
        let continues = self
            .open
            .as_ref()
            .and_then(|o| o.beat.as_ref())
            .filter(|a| {
                let since = |then: Timestamp| taken.duration_since(then).as_secs_f64();
                a.state == state
                    && since(a.opened) < MAX_RUN.as_secs_f64()
                    // Not before the last one either: a clock stepped back
                    // would write a run that ends before it began.
                    && (0.0..=run_gap(every.as_secs_f64())).contains(&since(a.latest))
            })
            .map(|a| (a.offset, a.prev.clone(), a.since.clone(), a.count));

        let here = self.open.as_ref().map(|o| o.len).unwrap_or(0);
        let head = self.head.clone();
        let (at, since, count) = match continues {
            Some((offset, prev, since, count)) => (Some((offset, prev)), since, count + 1),
            None => (None, format_local(now), 1),
        };
        let replacing = at.is_some();

        self.put(
            &Event::Heartbeat(Box::new(FullBeat {
                players,
                streams,
                sink,
                state: state.clone(),
                beats: count,
                since: since.clone(),
                every_s: Some(every.as_secs()),
            })),
            now,
            at,
        )?;

        if let Some(open) = self.open.as_mut() {
            match open.beat.as_mut() {
                Some(anchor) if replacing => {
                    anchor.count = count;
                    anchor.latest = taken;
                }
                _ => {
                    open.beat = Some(BeatAnchor {
                        offset: here,
                        prev: head,
                        state,
                        since,
                        count,
                        opened: taken,
                        latest: taken,
                    })
                }
            }
        }
        Ok(())
    }

    fn day_path(&self, date: Date) -> PathBuf {
        let month = format!("{:04}-{:02}", date.year(), date.month());
        self.host_root.join(month).join(format!("{date}.jsonl"))
    }
}

/// Takes an exclusive lock for one (root, host) pair.
///
/// The lock lives in `$XDG_STATE_HOME`, not in the log tree: the tree is
/// replicated by Syncthing, and a lock file there would sync to other hosts
/// and mean nothing on any of them. Keying the name by the root path lets
/// separate trees be logged at once, which is useful when testing against a
/// scratch root while the real daemon runs.
fn lock_tree(logs_root: &Path, host: &str) -> Result<File> {
    let state = std::env::var_os("XDG_STATE_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/state")))
        .context("neither XDG_STATE_HOME nor HOME is set")?
        .join("media-logger");
    fs::create_dir_all(&state)
        .with_context(|| format!("creating state directory {}", state.display()))?;

    let canonical = logs_root
        .canonicalize()
        .unwrap_or_else(|_| logs_root.to_owned());
    let key = &hash_line(&format!("{}\0{host}", canonical.display()))[..16];
    let path = state.join(format!("{key}.lock"));

    let file = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&path)
        .with_context(|| format!("opening lock file {}", path.display()))?;

    flock(&file, FlockOperation::NonBlockingLockExclusive).map_err(|e| {
        anyhow::anyhow!(
            "another media-logger is already writing {}/{host} (lock {}): {e}",
            logs_root.display(),
            path.display()
        )
    })?;
    Ok(file)
}

/// Hash of a line: SHA-256 over its literal bytes, excluding the newline.
///
/// Hashing what is on disk rather than a re-serialised object removes
/// canonicalisation as a failure mode entirely, and decouples verification
/// from the schema — unknown fields and new event types verify fine.
pub fn hash_line(line: &str) -> String {
    let digest = Sha256::digest(line.as_bytes());
    digest.iter().map(|b| format!("{b:02x}")).collect()
}

fn format_local(now: &Zoned) -> String {
    now.strftime("%Y-%m-%dT%H:%M:%S%.3f%:z").to_string()
}

fn format_utc(now: &Zoned) -> String {
    now.with_time_zone(TimeZone::UTC)
        .strftime("%Y-%m-%dT%H:%M:%S%.3fZ")
        .to_string()
}

/// Host trees under a logs root, by name.
///
/// A directory holding at least one month directory counts; anything else is
/// not a host tree and is skipped rather than guessed at.
pub fn hosts(logs_root: &Path) -> Result<Vec<String>> {
    let mut found = Vec::new();
    let entries = match fs::read_dir(logs_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e).context("reading logs root"),
    };
    for entry in entries {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        if day_files(&path)?.is_empty() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            found.push(name.to_owned());
        }
    }
    found.sort();
    Ok(found)
}

/// Day files for a host, oldest first. Names are zero-padded full dates, so
/// lexicographic order is chronological order.
pub fn day_files(host_root: &Path) -> Result<Vec<PathBuf>> {
    let mut found = Vec::new();
    let months = match fs::read_dir(host_root) {
        Ok(entries) => entries,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(found),
        Err(e) => return Err(e).context("reading host tree"),
    };

    for month in months {
        let month = month?.path();
        if !month.is_dir() {
            continue;
        }
        for day in fs::read_dir(&month)? {
            let day = day?.path();
            if day
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(is_day_file)
            {
                found.push(day);
            }
        }
    }

    found.sort();
    Ok(found)
}

/// The day file the chain ends in -- the one whose last line nothing
/// follows -- and the newest time any line in the tree was written at.
///
/// Usually the newest file by name, but not after a clock that ran ahead.
/// Its lines sit in a file named for a date still to come, which stays the
/// newest by name long after the writer has moved on. Resuming from it
/// would give its last line a second successor, a fork, on every restart.
///
/// Only last lines are candidates, since the last write to any file is its
/// last line. A crash tears only the file being written, so a line that
/// does not parse is set aside here, and `recover_tail` repairs it in
/// whichever file is chosen. Where several files end unfollowed -- a chain
/// that restarted -- the newest by name wins, as it always did.
///
/// The newest time is read in the same pass because it is a different
/// question: the chain can end at a line a wrong clock wrote.
fn tip_file(host_root: &Path) -> Result<(Option<PathBuf>, Option<jiff::Timestamp>)> {
    #[derive(serde::Deserialize)]
    struct Line {
        prev: String,
        ts_utc: String,
    }

    let files = day_files(host_root)?;
    let mut last = Vec::with_capacity(files.len());
    let mut followed = std::collections::HashSet::new();
    let mut newest: Option<jiff::Timestamp> = None;
    for path in &files {
        let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        let mut tail = None;
        for raw in data.split(|b| *b == b'\n') {
            if let Ok(line) = serde_json::from_slice::<Line>(raw) {
                followed.insert(line.prev);
                newest = newest.max(line.ts_utc.parse().ok());
                tail = Some(raw);
            }
        }
        last.push(
            tail.and_then(|raw| std::str::from_utf8(raw).ok())
                .map(hash_line),
        );
    }
    let unfollowed = files
        .iter()
        .zip(&last)
        .rev()
        .find(|(_, hash)| hash.as_ref().is_some_and(|h| !followed.contains(h)))
        .map(|(path, _)| path.clone());
    Ok((unfollowed.or_else(|| files.last().cloned()), newest))
}

/// `YYYY-MM-DD.jsonl`
fn is_day_file(name: &str) -> bool {
    let Some(stem) = name.strip_suffix(".jsonl") else {
        return false;
    };
    let bytes = stem.as_bytes();
    bytes.len() == 10
        && bytes[4] == b'-'
        && bytes[7] == b'-'
        && bytes
            .iter()
            .enumerate()
            .all(|(i, b)| matches!(i, 4 | 7) || b.is_ascii_digit())
}

/// Returns the hash of the last intact line, truncating anything after it.
///
/// A line is intact if it was terminated by a newline and parses. A crash
/// mid-write leaves a partial final line; dropping it is correct and keeps the
/// chain continuous, where starting a fresh file would break it.
fn recover_tail(path: &Path) -> Result<Option<String>> {
    let mut data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;

    // A line and its newline are two writes. A crash between them leaves a
    // whole record with nothing after it, and that is finished, not cut:
    // the record was written, the chain hashes it without the newline, and
    // `tip_file` has already counted it as the line the chain ends at.
    let unterminated = data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1);
    if unterminated < data.len() && serde_json::from_slice::<Record>(&data[unterminated..]).is_ok()
    {
        let mut file = OpenOptions::new().append(true).open(path)?;
        file.write_all(b"\n")
            .with_context(|| format!("finishing the last line of {}", path.display()))?;
        file.sync_all()?;
        data.push(b'\n');
    }

    let mut end = if data.ends_with(b"\n") {
        data.len()
    } else {
        data.iter().rposition(|b| *b == b'\n').map_or(0, |i| i + 1)
    };

    while end > 0 {
        let start = data[..end - 1]
            .iter()
            .rposition(|b| *b == b'\n')
            .map_or(0, |i| i + 1);
        if serde_json::from_slice::<Record>(&data[start..end - 1]).is_ok() {
            break;
        }
        end = start;
    }

    if end != data.len() {
        let file = OpenOptions::new().write(true).open(path)?;
        file.set_len(end as u64)
            .with_context(|| format!("truncating damaged tail of {}", path.display()))?;
        file.sync_all()?;
    }

    if end == 0 {
        return Ok(None);
    }

    let start = data[..end - 1]
        .iter()
        .rposition(|b| *b == b'\n')
        .map_or(0, |i| i + 1);
    let line = std::str::from_utf8(&data[start..end - 1]).context("last line is not UTF-8")?;
    Ok(Some(hash_line(line)))
}

fn count_lines(path: &Path) -> Result<u64> {
    let data = fs::read(path)?;
    Ok(data.iter().filter(|b| **b == b'\n').count() as u64)
}

#[derive(Debug, Default)]
pub struct VerifyReport {
    pub files: usize,
    pub lines: u64,
    pub restarts: Vec<String>,
    /// Links that hold but jump between files out of date order.
    ///
    /// Not a break: every line still hashes into exactly one successor. It
    /// is what a wrong clock leaves behind -- lines written while it was
    /// wrong land in a day file named for that wrong date -- and it is
    /// reported because a reader comparing dates would otherwise find it on
    /// their own and wonder what else was not said.
    pub out_of_order: Vec<String>,
    pub problems: Vec<String>,
}

impl VerifyReport {
    pub fn ok(&self) -> bool {
        self.problems.is_empty()
    }
}

/// One line of a host tree, as `verify` needs it.
struct Link {
    file: usize,
    /// One-based, as an editor counts.
    n: usize,
    hash: String,
    /// `None` for a line that did not parse.
    prev: Option<String>,
    restart: bool,
    ts: String,
    /// Dated for a different day than the file it sits in.
    misfiled: bool,
}

/// Checks that every line of a host tree hashes into the next.
///
/// The chain is followed by its links, not by file names. Day files are
/// named by the clock that wrote them, so a clock that was wrong for a while
/// files those lines under the wrong date, and reading in name order then
/// reports a break where the chain is whole. What makes a chain whole is
/// that every line names a predecessor that exists and no line has two
/// successors: a deleted line leaves its successor pointing at nothing, an
/// edited one leaves its successor pointing at a hash nothing has, and a
/// forged run spliced in has to claim a line that already has a successor.
///
/// Following links alone would let lines be reordered or moved between files
/// and still pass, so two rules every honest write keeps are checked too.
/// Within one file a line follows the line just above it: the writer only
/// appends, and coming back to a file always comes from another one. And a
/// line sits in the file named for its own date, since the writer picks the
/// file from the same clock reading it stamps. `rollover` is the exception,
/// closing the old day with a time in the new one. A link that passes both
/// and still jumps between files against date order is what a wrong clock
/// leaves, and is reported as such rather than as a problem.
///
/// A `chain_restart` line legitimately begins a new chain, so it is reported
/// rather than treated as a break -- the discontinuity is declared in-band,
/// and an unexplained break is what matters.
pub fn verify(host_root: &Path) -> Result<VerifyReport> {
    let mut report = VerifyReport::default();
    let files = day_files(host_root)?;
    let names: Vec<String> = files.iter().map(|p| p.display().to_string()).collect();
    let mut links: Vec<Link> = Vec::new();

    for (file, path) in files.iter().enumerate() {
        report.files += 1;
        let data = fs::read(path).with_context(|| format!("reading {}", path.display()))?;
        for (i, raw) in data.split(|b| *b == b'\n').enumerate() {
            if raw.is_empty() {
                continue;
            }
            let line = std::str::from_utf8(raw)
                .with_context(|| format!("{}:{} is not UTF-8", names[file], i + 1))?;
            let record = serde_json::from_str::<Record>(line);
            if let Err(e) = &record {
                report
                    .problems
                    .push(format!("{}:{}: unparseable ({e})", names[file], i + 1));
            }
            let record = record.ok();
            let stem = path.file_stem().and_then(|s| s.to_str()).unwrap_or("");
            let misfiled = record
                .as_ref()
                .is_some_and(|r| r.kind != "rollover" && r.ts.get(..10) != Some(stem));
            links.push(Link {
                misfiled,
                file,
                n: i + 1,
                hash: hash_line(line),
                prev: record.as_ref().map(|r| r.prev.clone()),
                restart: record.as_ref().is_some_and(|r| r.kind == "chain_restart"),
                ts: record.as_ref().map(|r| r.ts.clone()).unwrap_or_default(),
            });
            if record.is_some() {
                report.lines += 1;
            }
        }
    }

    let at = |l: &Link| format!("{}:{}", names[l.file], l.n);
    // Every line carries its predecessor's hash and its own timestamp, so
    // two identical lines can only be a copy.
    let mut by_hash: std::collections::HashMap<&str, usize> = Default::default();
    let mut duplicate = vec![false; links.len()];
    for (i, link) in links.iter().enumerate() {
        if let Some(first) = by_hash.insert(link.hash.as_str(), i) {
            report
                .problems
                .push(format!("{}: duplicate of {}", at(link), at(&links[first])));
            by_hash.insert(link.hash.as_str(), first);
            duplicate[i] = true;
        }
    }
    let mut successor: Vec<Option<usize>> = vec![None; links.len()];

    for (i, link) in links.iter().enumerate() {
        if link.misfiled {
            report.problems.push(format!(
                "{}: dated {}, in a file for another day",
                at(link),
                link.ts
            ));
        }
        // Already reported, and its links are its original's.
        if duplicate[i] {
            continue;
        }
        let Some(prev) = &link.prev else { continue };
        if link.restart {
            if prev != GENESIS {
                report
                    .problems
                    .push(format!("{}: chain_restart not at genesis", at(link)));
            }
            report.restarts.push(format!("{} at {}", at(link), link.ts));
            continue;
        }
        // A tree that predates `chain_restart` opens at genesis undeclared.
        if i == 0 && prev == GENESIS {
            continue;
        }
        let Some(&before) = by_hash.get(prev.as_str()) else {
            report.problems.push(format!(
                "{}: chain broken (prev {} is no line in the tree)",
                at(link),
                &prev[..prev.len().min(16)]
            ));
            continue;
        };
        if let Some(other) = successor[before] {
            report.problems.push(format!(
                "{}: chain forks (it and {} both follow {})",
                at(link),
                at(&links[other]),
                at(&links[before])
            ));
            continue;
        }
        successor[before] = Some(i);
        if i.checked_sub(1) == Some(before) {
            continue;
        }
        if links[before].file == link.file {
            report.problems.push(format!(
                "{}: follows {}, which is not the line above it",
                at(link),
                at(&links[before])
            ));
        } else {
            report.out_of_order.push(format!(
                "{} ({}) follows {} ({})",
                at(link),
                link.ts,
                at(&links[before]),
                links[before].ts
            ));
        }
    }

    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, FullBeat};

    fn at(day: i8, hour: i8) -> Zoned {
        jiff::civil::date(2026, 10, day)
            .at(hour, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .expect("fixed civil time converts")
    }

    fn beat() -> Event {
        Event::Heartbeat(Box::new(FullBeat {
            streams: Vec::new(),
            players: Vec::new(),
            sink: None,
            state: "test".to_owned(),
            beats: 1,
            since: String::new(),
            every_s: None,
        }))
    }

    fn after(start: Zoned, secs: i64) -> Zoned {
        start
            .checked_add(jiff::Span::new().seconds(secs))
            .expect("a few seconds on")
    }

    /// One sample of nothing playing, at the daemon's twenty seconds.
    fn idle(log: &mut Log, state: &str, now: &Zoned) {
        log.beat(
            Vec::new(),
            Vec::new(),
            None,
            state.to_owned(),
            Duration::from_secs(20),
            now,
        )
        .expect("beat");
    }

    /// Writes `count` heartbeats on the given day and returns the tree root.
    fn populate(root: &Path, day: i8, count: usize) {
        let (mut log, _) = Log::resume(root, "h", &at(day, 0)).expect("resume");
        for hour in 0..count {
            log.append(&beat(), &at(day, hour as i8)).expect("append");
        }
    }

    #[test]
    fn chain_links_and_verifies() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 5);

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
        // 5 heartbeats plus the chain_restart that declared the new host.
        assert_eq!(report.lines, 6);
        assert_eq!(report.restarts.len(), 1);
    }

    /// A run of identical samples must cost one line, and that line must
    /// stay in the chain as it is replaced.
    #[test]
    fn a_run_of_identical_beats_is_one_line() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &at(22, 0)).unwrap();
        for beat in 0..5 {
            idle(&mut log, "same", &after(at(22, 1), beat * 20));
        }
        // A different state starts a fresh line rather than replacing.
        idle(&mut log, "other", &after(at(22, 1), 100));
        drop(log);

        let file = dir.path().join("h/2026-10/2026-10-22.jsonl");
        let lines: Vec<String> = fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        // chain_restart, the collapsed run, then the new state.
        assert_eq!(lines.len(), 3, "a run must not add a line per sample");

        let run: Record = serde_json::from_str(&lines[1]).unwrap();
        assert_eq!(run.data["beats"], 5, "the line stands for every sample");
        assert!(run.data["since"].as_str().unwrap().contains("T01:00:00"));
        assert!(run.ts.contains("T01:01:20"), "and carries the latest");
        assert_eq!(run.data["every_s"], 20, "and says how far apart they were");

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
    }

    /// A run is the claim that the state was sampled every interval and did
    /// not change, so a sample that comes hours late cannot join one.
    ///
    /// The machine slept from 05:38 to 13:21 with a stream open, and the
    /// first sample of the afternoon matched the last of the morning. It
    /// was folded into the morning's line, which then read "79 samples
    /// since 05:14" under a 13:23 timestamp -- eight hours of sound,
    /// sampled every twenty seconds, on a machine that was suspended for
    /// all but twenty-six minutes of them.
    #[test]
    fn a_sample_after_a_long_silence_starts_a_new_line() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &at(22, 0)).unwrap();
        for beat in 0..3 {
            idle(&mut log, "same", &after(at(22, 5), beat * 20));
        }
        // A late beat is ordinary, and still the same run.
        idle(&mut log, "same", &after(at(22, 5), 95));
        // Eight hours are not.
        for beat in 0..2 {
            idle(&mut log, "same", &after(at(22, 13), beat * 20));
        }
        drop(log);

        let file = dir.path().join("h/2026-10/2026-10-22.jsonl");
        let runs: Vec<Record> = fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(|l| serde_json::from_str::<Record>(l).unwrap())
            .filter(|r| r.kind == "heartbeat")
            .collect();
        assert_eq!(runs.len(), 2, "the silence must separate two lines");
        assert_eq!(runs[0].data["beats"], 4);
        assert!(
            runs[0].ts.contains("T05:01:35"),
            "the first ends where it ended"
        );
        assert_eq!(runs[1].data["beats"], 2);
        assert!(runs[1].data["since"]
            .as_str()
            .unwrap()
            .contains("T13:00:00"));

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
    }

    #[test]
    fn detects_a_mutated_line() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 5);
        let file = dir.path().join("h/2026-10/2026-10-22.jsonl");

        let mut lines: Vec<String> = fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();
        lines[2] = lines[2].replace("\"host\":\"h\"", "\"host\":\"H\"");
        fs::write(&file, lines.join("\n") + "\n").unwrap();

        let report = verify(&dir.path().join("h")).unwrap();
        // The break surfaces at the line *after* the edit: its recorded `prev`
        // no longer matches what the mutated line now hashes to.
        assert!(
            report.problems.iter().any(|p| p.contains(":4:")),
            "{:?}",
            report.problems
        );
    }

    #[test]
    fn detects_a_deleted_day() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 3);
        populate(dir.path(), 23, 3);
        assert!(verify(&dir.path().join("h")).unwrap().ok());

        // Per-file hashes would miss this; chaining across the day boundary
        // is what makes a whole missing day detectable.
        fs::remove_file(dir.path().join("h/2026-10/2026-10-22.jsonl")).unwrap();

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(!report.ok(), "deleting a whole day must break the chain");
    }

    /// A machine that boots with its clock reset writes into a day file
    /// named for that wrong date until the clock is corrected. Read in name
    /// order that file sits years before the rest, and was reported as two
    /// breaks in a chain that is whole.
    #[test]
    fn a_wrong_clock_reorders_the_files_without_breaking_the_chain() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &at(22, 0)).unwrap();
        log.append(&beat(), &at(22, 1)).unwrap();
        let reset = jiff::civil::date(2025, 1, 1)
            .at(1, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap();
        log.append(&beat(), &reset).unwrap();
        log.append(&beat(), &at(22, 2)).unwrap();
        drop(log);

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
        assert_eq!(
            report.out_of_order.len(),
            2,
            "into the stray file and back out: {:?}",
            report.out_of_order
        );

        // Following links must not make a copy pass for a record. A copy
        // is a duplicate; an altered copy claims a predecessor that already
        // has a successor, which is a fork.
        let stray = dir.path().join("h/2025-01/2025-01-01.jsonl");
        let copy = dir.path().join("h/2025-01/2025-01-02.jsonl");
        fs::copy(&stray, &copy).unwrap();
        let report = verify(&dir.path().join("h")).unwrap();
        assert!(
            report.problems.iter().any(|p| p.contains("duplicate")),
            "{:?}",
            report.problems
        );
        let altered = fs::read_to_string(&stray)
            .unwrap()
            .replace("\"state\":\"test\"", "\"state\":\"forged\"");
        fs::write(&copy, altered).unwrap();
        let report = verify(&dir.path().join("h")).unwrap();
        assert!(
            report.problems.iter().any(|p| p.contains("forks")),
            "{:?}",
            report.problems
        );
    }

    /// Following links must not excuse lines that were moved: within a file
    /// the writer only appends, and it files every line under its own date.
    #[test]
    fn moved_lines_are_still_problems() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 4);
        let file = dir.path().join("h/2026-10/2026-10-22.jsonl");
        let lines: Vec<String> = fs::read_to_string(&file)
            .unwrap()
            .lines()
            .map(str::to_owned)
            .collect();

        let mut swapped = lines.clone();
        swapped.swap(2, 3);
        fs::write(&file, swapped.join("\n") + "\n").unwrap();
        assert!(!verify(&dir.path().join("h")).unwrap().ok(), "a swap");

        // The last two lines moved into a file for another day.
        fs::write(&file, lines[..3].join("\n") + "\n").unwrap();
        let elsewhere = dir.path().join("h/2026-11/2026-11-01.jsonl");
        fs::create_dir_all(elsewhere.parent().unwrap()).unwrap();
        fs::write(&elsewhere, lines[3..].join("\n") + "\n").unwrap();
        let report = verify(&dir.path().join("h")).unwrap();
        assert!(
            report.problems.iter().any(|p| p.contains("another day")),
            "{:?}",
            report.problems
        );
    }

    /// A clock that ran ahead leaves a file named for a date still to come.
    /// Once the writer has moved on, resuming from that file would fork the
    /// chain on every restart.
    #[test]
    fn resume_continues_where_the_chain_ends_not_the_newest_name() {
        let dir = tempfile::tempdir().unwrap();
        let ahead = jiff::civil::date(2027, 6, 1)
            .at(1, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap();
        // Stopped while ahead, then restarted twice with the clock set.
        populate(dir.path(), 22, 2);
        Log::resume(dir.path(), "h", &ahead)
            .unwrap()
            .0
            .append(&beat(), &ahead)
            .unwrap();
        for hour in [3, 4] {
            let (mut log, _) = Log::resume(dir.path(), "h", &at(22, hour)).unwrap();
            log.append(&beat(), &at(22, hour)).unwrap();
        }

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
    }

    /// A crash during the first write of a day leaves that day's file
    /// holding only a torn line. The chain ends in the day before, so that is
    /// where resume looks, and the next line was appended to the torn one --
    /// one unreadable line made of two.
    #[test]
    fn a_torn_first_line_of_the_day_is_repaired_before_appending() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 3);
        let torn = dir.path().join("h/2026-10/2026-10-23.jsonl");
        fs::write(&torn, "{\"v\":1,\"ts\":\"2026-10-23T0").unwrap();

        let (mut log, restart) = Log::resume(dir.path(), "h", &at(23, 0)).unwrap();
        assert!(restart.is_none(), "the chain is intact up to the crash");
        log.append(&beat(), &at(23, 1)).unwrap();

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
    }

    /// The daemon waits on this before writing anything, so it has to come
    /// from the tree: a restarted daemon has no other memory of the time.
    #[test]
    fn a_clock_behind_the_tree_is_noticed() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 3);

        let (log, _) = Log::resume(dir.path(), "h", &at(1, 0)).unwrap();
        assert_eq!(log.behind(&at(1, 0)), Some(at(22, 2).timestamp()));
        assert_eq!(log.behind(&at(22, 3)), None, "a clock past it is fine");
    }

    /// A wrong clock that got to write leaves the chain ending at a time as
    /// wrong as itself. Judged by the chain's end, the next start under the
    /// same wrong clock passed at once, though the tree holds later times.
    #[test]
    fn a_clock_is_judged_by_the_newest_record_not_the_last() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 3);
        let wrong = |month: i8| {
            jiff::civil::date(2025, month, 1)
                .at(1, 0, 0, 0)
                .to_zoned(TimeZone::UTC)
                .unwrap()
        };
        let (mut log, _) = Log::resume(dir.path(), "h", &wrong(1)).unwrap();
        log.append(&beat(), &wrong(1)).unwrap();
        drop(log);

        let (log, _) = Log::resume(dir.path(), "h", &wrong(6)).unwrap();
        assert_eq!(log.behind(&wrong(6)), Some(at(22, 2).timestamp()));
    }

    /// The line and its newline are two writes, and a crash between them
    /// leaves a whole record with nothing after it. Cutting it lost the
    /// record, and when it was the day's only one, it lost the chain too:
    /// resume found no intact line and started a new one.
    #[test]
    fn a_whole_line_missing_its_newline_is_kept() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 3);
        let (mut log, _) = Log::resume(dir.path(), "h", &at(23, 0)).unwrap();
        log.append(&beat(), &at(23, 1)).unwrap();
        drop(log);
        let file = dir.path().join("h/2026-10/2026-10-23.jsonl");
        let whole = fs::read_to_string(&file).unwrap();
        fs::write(&file, whole.trim_end_matches('\n')).unwrap();

        let (mut log, restart) = Log::resume(dir.path(), "h", &at(23, 2)).unwrap();
        assert!(restart.is_none(), "the chain goes on");
        log.append(&beat(), &at(23, 3)).unwrap();

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
        assert_eq!(
            fs::read_to_string(&file).unwrap().lines().count(),
            2,
            "and the record is still there"
        );
    }

    #[test]
    fn resume_truncates_a_partial_trailing_line() {
        let dir = tempfile::tempdir().unwrap();
        populate(dir.path(), 22, 3);
        let file = dir.path().join("h/2026-10/2026-10-22.jsonl");

        // A crash mid-write leaves a line with no terminating newline.
        let intact = fs::read_to_string(&file).unwrap();
        fs::write(&file, format!("{intact}{{\"v\":1,\"ts\":\"2026-10-22T0")).unwrap();

        let (mut log, restart) = Log::resume(dir.path(), "h", &at(22, 0)).unwrap();
        assert!(
            restart.is_none(),
            "a damaged tail is repaired, not a restart"
        );
        log.append(&beat(), &at(22, 9)).unwrap();

        let report = verify(&dir.path().join("h")).unwrap();
        assert!(report.ok(), "{:?}", report.problems);
    }

    #[test]
    fn refuses_a_second_writer_on_one_tree() {
        let dir = tempfile::tempdir().unwrap();
        // Held, not dropped: two writers would interleave lines and break the
        // chain in a way that looks exactly like tampering.
        let (_held, _) = Log::resume(dir.path(), "h", &at(22, 0)).unwrap();
        assert!(Log::resume(dir.path(), "h", &at(22, 1)).is_err());
    }

    #[test]
    fn creates_a_missing_logs_root_and_says_so() {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path().join("not-yet-there");

        let (_log, restart) = Log::resume(&root, "h", &at(22, 0)).unwrap();
        assert!(root.is_dir(), "a missing root is created, not refused");
        // Silently starting over is the thing to avoid, not starting over.
        assert!(matches!(
            restart.map(|r| r.reason),
            Some(crate::event::RestartReason::CreatedRoot)
        ));
    }

    #[test]
    fn refuses_a_logs_root_that_is_not_a_directory() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("a-file");
        fs::write(&file, b"").unwrap();
        assert!(Log::resume(&file, "h", &at(22, 0)).is_err());
    }

    #[test]
    fn restart_is_declared_not_silent() {
        let dir = tempfile::tempdir().unwrap();
        let (_, restart) = Log::resume(dir.path(), "h", &at(22, 0)).unwrap();
        assert!(matches!(
            restart.map(|r| r.reason),
            Some(crate::event::RestartReason::NewHost)
        ));
    }
}
