//! Window selection and state reconstruction.
//!
//! Every report is the same three steps at a different width: select a
//! window, reconstruct the state in force when it opened, then list what
//! happened inside it. An instant is a zero-width window, which is why
//! "what was playing at 23:14" needs no separate code path.

use std::path::Path;

use anyhow::{bail, Context, Result};
use jiff::civil::Date;
use jiff::tz::TimeZone;
use jiff::{Span as JiffSpan, Timestamp, Zoned};

use crate::event::{FullBeat, PlayerState, Playing, Record, Sink, Stream, Track};
use crate::log::{self, day_files};

#[derive(Clone)]
pub struct Window {
    pub from: Zoned,
    pub to: Zoned,
    /// A moment rather than a period: the reconstruction is the answer and
    /// there is nothing to list.
    pub instant: bool,
    pub label: String,
}

/// State in force at a point in time.
#[derive(Default, Clone)]
pub struct Snapshot {
    pub players: Vec<PlayerState>,
    /// Streams that would be among `players` if an open stream counted as
    /// sound: running, unclaimed, and never measured. Held apart so a
    /// report that leaves them out can still say how much it left out.
    pub unmeasured: Vec<PlayerState>,
    pub sink: Option<Sink>,
    /// Timestamp of the record this came from; `None` when nothing preceded
    /// the window, which is itself worth showing rather than hiding.
    pub as_of: Option<String>,
}

impl Snapshot {
    /// Nothing is known to be playing any more: what was is from before a
    /// stop, a sleep, a wait or a silence.
    fn forget(&mut self) {
        self.players.clear();
        self.unmeasured.clear();
    }

    pub fn playing(&self) -> Vec<&PlayerState> {
        self.players
            .iter()
            .filter(|p| p.status == "Playing")
            .collect()
    }
}

/// Distribution of effective gain over a stretch.
///
/// A single peak hides the shape: a track played quietly with one loud
/// moment and a track played loudly throughout have the same maximum and
/// are not the same complaint.
#[derive(Debug, Clone, Copy)]
pub struct Levels {
    pub min: f64,
    pub median: f64,
    pub max: f64,
    pub samples: usize,
}

impl Levels {
    fn from(mut v: Vec<f64>) -> Option<Levels> {
        if v.is_empty() {
            return None;
        }
        v.sort_by(|a, b| a.partial_cmp(b).unwrap_or(std::cmp::Ordering::Equal));
        let n = v.len();
        let median = if n % 2 == 1 {
            v[n / 2]
        } else {
            (v[n / 2 - 1] + v[n / 2]) / 2.0
        };
        Some(Levels {
            min: v[0],
            median,
            max: v[n - 1],
            samples: n,
        })
    }

    /// Over several spans at once, from their samples and not from their
    /// summaries.
    ///
    /// The reading formats group consecutive spans of one media into a
    /// single row, and that row needs one distribution. A median of
    /// medians is not a median, and a mean of them is not one either: the
    /// spans being pooled are a fifth of a second and four minutes long,
    /// and weighting those equally is how a row would claim a level that
    /// one sample out of two hundred reached.
    pub fn pooled<'a>(spans: impl IntoIterator<Item = &'a Span>) -> Option<Levels> {
        Levels::from(
            spans
                .into_iter()
                .flat_map(|s| s.samples.iter().copied())
                .collect(),
        )
    }
}

/// Effective linear gain: every stage multiplied together.
///
/// Three of them — the sink's node, the sink's device route, and the
/// player's own. `Sink::peak` folds the first two; this adds the third. None
/// alone describes the output, and reading only the node recorded a constant
/// on every device with a hardware mixer.
///
/// Still software gain: on a device whose level is set by a physical knob it
/// says nothing about loudness in the room.
fn effective(sink: Option<&Sink>, player: &PlayerState) -> Option<f64> {
    Some(sink?.peak()? * player.player_volume.unwrap_or(1.0))
}

/// A continuous stretch of one player playing one track.
pub struct Span {
    pub start: Zoned,
    pub end: Zoned,
    /// Which machine played it. Two hosts playing at once are two spans,
    /// because that is two sources of sound.
    pub host: String,
    pub player: String,
    pub title: Option<String>,
    pub artist: Vec<String>,
    pub url: Option<String>,
    pub sink: Option<String>,
    /// Human name for the same device. The stable node name stays in `sink`
    /// for the data formats; a table wants the one a person can read.
    pub sink_label: Option<String>,
    /// Effective gain over the stretch. Linear, never the cubic figure a
    /// slider shows.
    pub levels: Option<Levels>,
    /// Loudest level this stretch held for five minutes, by the same rule
    /// the calendar uses. Carried per span so a filtered page can recolour
    /// the calendar from what survived, rather than from the whole day.
    pub sustained: Option<f64>,
    /// The track identity this stretch was opened with, so a later sample
    /// is compared against the same value that `track_key` produces rather
    /// than against a second reading of the fields kept above.
    key: String,
    samples: Vec<f64>,
}

impl Span {
    /// The raw gain samples behind `levels`, for the one conversion that
    /// turns a whole report cubic.
    ///
    /// They have to go through it with everything else: a row built from
    /// several spans pools these again, and a pool of linear samples
    /// printed on an otherwise cubic page is the eighteen-decibel mistake
    /// by another route.
    pub fn samples_mut(&mut self) -> &mut [f64] {
        &mut self.samples
    }

    /// Seconds of this span that fall on `date`, and how many of those are
    /// inside quiet hours.
    ///
    /// What a day's totals are made of, and defined once for that reason:
    /// the calendar adds these up over every span, and the page adds them
    /// up again over whichever rows a filter leaves, and the two have to
    /// be the same sum of the same parts.
    pub fn on(&self, date: Date, tz: &TimeZone, quiet: &crate::quiet::QuietHours) -> (i64, i64) {
        let within = |from: &Zoned, to: &Zoned| -> i64 {
            let lo = self.start.clone().max(from.clone());
            let hi = self.end.clone().min(to.clone());
            if hi > lo {
                (&hi - &lo).total(jiff::Unit::Second).unwrap_or(0.0) as i64
            } else {
                0
            }
        };
        let Ok((opens, closes)) = day_bounds(date, tz) else {
            return (0, 0);
        };
        let hushed = quiet
            .intervals(date, tz)
            .unwrap_or_default()
            .iter()
            .map(|(from, to)| within(from, to))
            .sum();
        (within(&opens, &closes), hushed)
    }

    pub fn label(&self) -> String {
        match (&self.title, self.artist.first()) {
            // Browser titles often already read "Artist — Track"; prefixing
            // the artist again stutters.
            (Some(t), Some(a)) if t.to_lowercase().starts_with(&a.to_lowercase()) => t.clone(),
            (Some(t), Some(a)) => format!("{a} — {t}"),
            (Some(t), None) => t.clone(),
            (None, _) => self
                .url
                .as_deref()
                .map(name_in)
                .unwrap_or_else(|| "(untitled)".to_owned()),
        }
    }
}

/// The last segment of a url, as a person reads it rather than as it
/// travels.
///
/// VLC sends no `xesam:title` at all, only `xesam:url`, so a report falls
/// back to the filename -- and VLC's url is percent-encoded, which put
/// `Fiori%20Strappati%20-%20Andrea%20Burelli%20%5BuhAOl_0l-Uw%5D.mkv` in
/// the media column of a document written to be read by somebody else.
///
/// Decoded only where the string really is a url. mpd's `url` is a bare
/// relative path that was never encoded in the first place, and a file
/// whose name genuinely contains a percent sign and two hex digits would
/// be *renamed* by a decoder run over it. The scheme is what tells the two
/// apart, so it is what the decoding is conditioned on.
///
/// Lossy, because this is a label: a url that is not valid UTF-8 once
/// decoded still has to produce something a reader can see, and the exact
/// bytes are in `url` beside it either way.
fn name_in(url: &str) -> String {
    let name = url.rsplit('/').next().unwrap_or(url);
    if url.contains("://") {
        percent_encoding::percent_decode_str(name)
            .decode_utf8_lossy()
            .into_owned()
    } else {
        name.to_owned()
    }
}

pub struct Report {
    /// Every host the window covers. A report naming one machine while a
    /// second played is the omission this exists to prevent.
    pub hosts: Vec<String>,
    /// Effective gain sampled over the window, for the chart's gain lane.
    /// Only while something plays: gain with nothing playing is not a level.
    pub levels: Vec<(String, Zoned, f64)>,
    pub window: Window,
    /// The state in force when the window opened, per host.
    pub at_start: Vec<(String, Snapshot)>,
    pub records: Vec<Record>,
    pub spans: Vec<Span>,
    /// When each host was demonstrably running, within the window.
    pub coverage: Vec<Coverage>,
    /// Lines whose timestamp could not be read. Surfaced rather than skipped
    /// quietly: a report that silently drops records is worse than one that
    /// says it could not read them.
    pub unreadable: usize,
    /// Programs whose streams this report was told to leave out. Carried
    /// so that every format can say so: a document that omits something
    /// has to name what it omits.
    pub ignored: Vec<String>,
    /// Streams left out because their sound was never measured: each
    /// program, with the seconds of the window it held a stream open. The
    /// same rule as `ignored`, for an omission the report made itself.
    pub unmeasured: Vec<(String, i64)>,
}

impl Report {
    /// What a host's log can say about one moment. A host the report does
    /// not cover is unrecorded like any other silence.
    pub fn standing(&self, host: &str, at: &Zoned) -> Standing {
        self.coverage
            .iter()
            .find(|c| c.host == host)
            .map_or(Standing::Unrecorded, |c| c.at(at))
    }
}

/// When a date begins and ends on the clock in `tz`: its first moment, and
/// the next date's.
///
/// The end is the next date's own first moment, not a day after this one's.
/// A clock change can skip midnight -- Santiago's goes from 00:00 straight
/// to 01:00 -- and that day then begins at 01:00; a day after that is 01:00
/// on the next, an hour into it, and that hour was counted on both days.
pub fn day_bounds(date: Date, tz: &TimeZone) -> Result<(Zoned, Zoned)> {
    Ok((
        date.to_zoned(tz.clone())?,
        date.tomorrow()?.to_zoned(tz.clone())?,
    ))
}

/// The first moment of the month after the one `first` opens, in `tz`.
fn month_after(first: Date, tz: &TimeZone) -> Result<Zoned> {
    Ok(first
        .checked_add(JiffSpan::new().months(1))?
        .to_zoned(tz.clone())?)
}

/// Parses `<when>`: an instant, a day, a range, or a shorthand.
pub fn parse_when(spec: &str, now: &Zoned) -> Result<Window> {
    let tz = now.time_zone().clone();
    let spec = spec.trim();

    let day_window = |d: Date, label: String| -> Result<Window> {
        let (from, to) = day_bounds(d, &tz)?;
        Ok(Window {
            to,
            from,
            instant: false,
            label,
        })
    };

    match spec.to_ascii_lowercase().as_str() {
        "today" => return day_window(now.date(), "today".to_owned()),
        "yesterday" => {
            let d = now.date().yesterday()?;
            return day_window(d, format!("yesterday ({d})"));
        }
        // The window complaints are actually about.
        "last-night" | "lastnight" => {
            // On the clock, both ends: a night the clocks change in is an
            // hour shorter or longer, and still ends at six.
            let today = now.date();
            return Ok(Window {
                from: today.yesterday()?.at(22, 0, 0, 0).to_zoned(tz.clone())?,
                to: today.at(6, 0, 0, 0).to_zoned(tz.clone())?,
                instant: false,
                label: "last night (22:00–06:00)".to_owned(),
            });
        }
        _ => {}
    }

    if let Some((a, b)) = spec.split_once("..") {
        let from = parse_point(a.trim(), &tz)?;
        let tail = b.trim();
        let end = parse_point(tail, &tz)?;
        // A bare day or month at the end means the whole of it.
        let to = if let Some(first) = month_start(tail) {
            month_after(first, &tz)?
        } else if tail.len() == 10 {
            day_bounds(end.date(), &tz)?.1
        } else {
            end
        };
        if to < from {
            bail!("range ends before it starts: {spec}");
        }
        return Ok(Window {
            label: format!("{} .. {}", a.trim(), b.trim()),
            from,
            to,
            instant: false,
        });
    }

    // A whole month: 2026-10.
    if let Some(first) = month_start(spec) {
        let from = first.to_zoned(tz.clone())?;
        return Ok(Window {
            to: month_after(first, &tz)?,
            label: first.strftime("%B %Y").to_string(),
            from,
            instant: false,
        });
    }

    if spec.len() == 10 {
        let d: Date = spec
            .parse()
            .with_context(|| format!("not a date: {spec}"))?;
        return day_window(d, spec.to_owned());
    }

    let at = parse_point(spec, &tz)?;
    Ok(Window {
        from: at.clone(),
        to: at,
        instant: true,
        label: spec.to_owned(),
    })
}

/// `2026-10` as the first of that month, or nothing.
fn month_start(spec: &str) -> Option<Date> {
    let (year, month) = spec.split_once('-')?;
    if year.len() != 4 || month.len() != 2 {
        return None;
    }
    Some(jiff::civil::date(
        year.parse().ok()?,
        month.parse().ok()?,
        1,
    ))
}

fn parse_point(s: &str, tz: &TimeZone) -> Result<Zoned> {
    if let Some(first) = month_start(s) {
        return Ok(first.to_zoned(tz.clone())?);
    }
    if s.len() == 10 {
        let d: Date = s.parse().with_context(|| format!("not a date: {s}"))?;
        return Ok(d.to_zoned(tz.clone())?);
    }
    // Accept "2026-10-22T23:14" and "2026-10-22 23:14[:ss]".
    let normalised = s.replacen(' ', "T", 1);
    let padded = match normalised.len() {
        16 => format!("{normalised}:00"),
        _ => normalised,
    };
    let civil: jiff::civil::DateTime = padded
        .parse()
        .with_context(|| format!("not a date or timestamp: {s}"))?;
    Ok(civil.to_zoned(tz.clone())?)
}

/// Identity of a state for change detection.
///
/// Deliberately excludes track position, which advances continuously: folding
/// it in would mean no two beats ever matched, defeating abbreviation exactly
/// while a track plays and lines are at their largest.
pub fn fingerprint(players: &[PlayerState], streams: &[Stream], sink: &Option<Sink>) -> String {
    let key: Vec<_> = players
        .iter()
        .map(|p| {
            serde_json::json!({
                "player": p.player,
                "status": p.status,
                "volume": p.player_volume,
                "url": p.track.url,
                "trackid": p.track.trackid,
                "title": p.track.title,
            })
        })
        .collect();
    // Identity only, as for a player: what is sending audio is the state,
    // and a stream's own volume moving would break a run of beats that are
    // otherwise saying the same thing. Whether it sounded is state, though:
    // a run of beats stands for every one of them, so a stream falling
    // silent has to end one. And which stream it is: a run's line is
    // rewritten with its latest beat, so a stream reopened partway would
    // take its predecessor's samples under its own serial, and a reading
    // paired by serial would no longer find the stream it was about.
    let heard: Vec<_> = streams
        .iter()
        .map(|s| {
            serde_json::json!({
                "app": s.app, "pid": s.pid, "media": s.media, "sounding": s.sounding,
                "serial": s.serial,
            })
        })
        .collect();
    let state = serde_json::json!({ "players": key, "streams": heard, "sink": sink });
    crate::log::hash_line(&state.to_string())[..16].to_owned()
}

/// The sample times one record stands for.
///
/// A collapsed heartbeat is a single line covering a run of identical
/// samples. Treating it as one point leaves the minutes it covers with no
/// sample at all — holes in the gain profile, and level statistics weighted
/// toward whatever happened to be changing. Expanding it back to the samples
/// it reports is not invention: the line asserts that state held across that
/// span, which is precisely what is being restored.
///
/// Unless the line cannot be telling the truth about that. A run says how
/// many samples it holds and how far apart they were taken, so it says how
/// long it lasted -- and a run stamped hours after that has a hole in it,
/// where the machine slept or the daemon was frozen and the first sample
/// afterwards happened to match the last one before. Logs written before
/// the daemon learned to end a run there are full of them. Spreading such a
/// run evenly puts a sample every few minutes through a night nobody
/// sampled, each one saying the stream was still open. Only its two ends
/// are certain: the first sample was taken at `since`, the last at the
/// stamp, and where the rest fell the line does not say. So the ends are
/// what it yields, and the stretch between them is left unrecorded --
/// which is what it was.
///
/// `period` is how often this host beats, for lines that predate saying so
/// themselves.
fn sample_times(record: &Record, at: &Zoned, tz: &TimeZone, period: Option<f64>) -> Vec<Zoned> {
    if record.kind != "heartbeat" {
        return vec![at.clone()];
    }
    let beats = record
        .data
        .get("beats")
        .and_then(serde_json::Value::as_u64)
        .unwrap_or(1)
        // A log claiming an absurd count must not cost unbounded memory.
        .min(4096);
    let since = record
        .data
        .get("since")
        .and_then(serde_json::Value::as_str)
        .unwrap_or_default();
    if beats < 2 || since.is_empty() {
        return vec![at.clone()];
    }
    let Ok(start) = since.parse::<Timestamp>() else {
        return vec![at.clone()];
    };

    let start = start.to_zoned(tz.clone());
    let Ok(total) = (at - &start).total(jiff::Unit::Second) else {
        return vec![at.clone()];
    };
    if total <= 0.0 {
        return vec![at.clone()];
    }
    if let Some(every) = declared_interval(record).or(period) {
        if total > every * (beats - 1) as f64 + log::run_gap(every) {
            return vec![start, at.clone()];
        }
    }

    let step = total / (beats - 1) as f64;
    (0..beats)
        .filter_map(|i| {
            start
                .checked_add(JiffSpan::new().milliseconds((step * i as f64 * 1000.0) as i64))
                .ok()
        })
        .collect()
}

/// The interval a heartbeat line says its samples were taken at.
fn declared_interval(record: &Record) -> Option<f64> {
    record
        .data
        .get("every_s")
        .and_then(serde_json::Value::as_f64)
        .filter(|every| *every > 0.0)
}

/// How often a host beats, in seconds.
///
/// What its runs say, and the middle of what they say. A line written since
/// the interval was recorded states it outright; an older one implies it,
/// as the time it spans over the samples it holds. That quotient is exact
/// for an undisturbed run and too long for one the machine slept through,
/// never too short -- so the largest is the worst possible choice, and it
/// was the choice: one run stretched across a night set the interval to
/// several minutes, the tolerance for a missed beat to an hour, and eight
/// days of a laptop that slept every night came out as one unbroken
/// stretch of the daemon running. The median is unmoved by the few runs
/// that were interrupted, which is all it has to be.
fn period_of(lines: &[(Record, Zoned)], tz: &TimeZone) -> Option<f64> {
    let mut intervals: Vec<f64> = lines
        .iter()
        .filter(|(record, _)| record.kind == "heartbeat")
        .filter_map(|(record, at)| {
            declared_interval(record).or_else(|| {
                // No period to judge the run by yet, so it is spread
                // whole, and its step is the quotient.
                match sample_times(record, at, tz, None).as_slice() {
                    [a, b, ..] => (b - a).total(jiff::Unit::Second).ok(),
                    _ => None,
                }
            })
        })
        .filter(|step| *step > 0.0)
        .collect();
    intervals.sort_by(f64::total_cmp);
    intervals.get(intervals.len().checked_sub(1)? / 2).copied()
}

/// What a log can say about one moment on one host.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Standing {
    /// The daemon was beating: what it recorded is what there was.
    Running,
    /// The machine was suspended, by the log's own account. Nothing was
    /// recorded because nothing could play.
    Asleep,
    /// Neither. Nothing is known, and nothing may be inferred.
    Unrecorded,
}

/// What a host's log is able to speak for.
///
/// The whole point of a heartbeat is that silence in the log means silence
/// in the room. That only holds while the daemon is up: a day with no
/// playback because nothing played and a day with no playback because
/// nothing was recorded look identical in a report that does not track
/// this, and only one of them is evidence.
#[derive(Clone, Debug, Default)]
pub struct Coverage {
    pub host: String,
    /// Merged and in order, each the stretch between two beats close enough
    /// together that the daemon cannot have been down in between.
    pub up: Vec<(Zoned, Zoned)>,
    /// When the machine was suspended, as far as the log declares it: each
    /// a `resume` line and the time the kernel said it had been away.
    ///
    /// Spoken for, like the stretches above and for the opposite reason. A
    /// suspended machine plays nothing, so a night it slept through is not
    /// a hole in the evidence but the strongest silence the log has -- as
    /// long as the log says so itself. A sleep that was never declared, in
    /// logs older than the declaration, is only a gap.
    pub asleep: Vec<(Zoned, Zoned)>,
    /// Longest gap between two level samples that is not a break in the
    /// playing. A sample lands every beat while something plays, so two
    /// further apart than this mean the playing stopped -- not that the
    /// level was held through the silence. The same tolerance the beats
    /// are merged with, and taken from the log for the same reason.
    pub gap: i64,
}

impl Coverage {
    /// Seconds of `[from, to)` the log speaks for: the daemon running, or
    /// the machine declared asleep.
    ///
    /// Counted once where the two overlap, which they do at every edge: a
    /// beat stands for the interval after it, and the last one before a
    /// suspend reaches a few seconds into the sleep.
    pub fn secs(&self, from: &Zoned, to: &Zoned) -> i64 {
        let mut spoken: Vec<(&Zoned, &Zoned)> = self
            .up
            .iter()
            .chain(&self.asleep)
            .map(|(a, b)| (a.max(from), b.min(to)))
            .filter(|(lo, hi)| hi > lo)
            .collect();
        spoken.sort();
        let mut total = 0.0;
        let mut reached: Option<&Zoned> = None;
        for (lo, hi) in spoken {
            let lo = reached.map_or(lo, |r| lo.max(r));
            if hi > lo {
                total += (hi - lo).total(jiff::Unit::Second).unwrap_or(0.0);
                reached = Some(hi);
            }
        }
        total as i64
    }

    /// Seconds of `[from, to)` the machine was declared asleep for.
    pub fn asleep_secs(&self, from: &Zoned, to: &Zoned) -> i64 {
        self.asleep
            .iter()
            .map(|(a, b)| (a.max(from), b.min(to)))
            .filter(|(lo, hi)| hi > lo)
            .map(|(lo, hi)| (hi - lo).total(jiff::Unit::Second).unwrap_or(0.0))
            .sum::<f64>() as i64
    }

    pub fn first(&self) -> Option<&Zoned> {
        self.up.first().map(|(a, _)| a)
    }

    /// What the log can say about this moment.
    ///
    /// Asleep is asked first: the beat before a suspend still nominally
    /// covers the first seconds of it, and of the two answers that moment
    /// has, asleep is the true one.
    ///
    /// A stretch of running ends where the next beat was due, or where a
    /// wait for the clock began, and that moment is not in it: from then on
    /// the daemon was not recording.
    pub fn at(&self, at: &Zoned) -> Standing {
        if self.asleep.iter().any(|(a, b)| a <= at && at <= b) {
            Standing::Asleep
        } else if self.up.iter().any(|(a, b)| a <= at && at < b) {
            Standing::Running
        } else {
            Standing::Unrecorded
        }
    }

    /// Does the log speak for this moment at all?
    pub fn covers(&self, at: &Zoned) -> bool {
        self.at(at) != Standing::Unrecorded
    }
}

/// Beats closer together than this are one unbroken stretch of running.
///
/// Taken from the log rather than assumed: a collapsed heartbeat says
/// exactly how often this host beats, and three missed beats is a gap. A log
/// with no collapsed run to learn from falls back to three minutes, which is
/// longer than any sensible heartbeat.
const GAP_FALLBACK: f64 = 180.0;

/// Three beats, which is what `merge_beats` calls an unbroken stretch --
/// and what the daemon calls one, when it decides whether a sample still
/// belongs to the run before it.
fn beat_gap(period: Option<f64>) -> i64 {
    log::run_gap(period.unwrap_or(GAP_FALLBACK / 3.0)) as i64
}

/// `breaks` are stretches the log declares it was not recording -- a
/// `clock_wait` -- which no stretch of beats may run across however close
/// the beats either side are, nor reach into with the interval its last
/// beat stands for.
fn merge_beats(
    mut points: Vec<Zoned>,
    period: Option<f64>,
    breaks: &[(Zoned, Zoned)],
) -> Vec<(Zoned, Zoned)> {
    let step = period.unwrap_or(GAP_FALLBACK / 3.0);
    let tolerance = log::run_gap(step);
    points.sort();
    let mut out: Vec<(Zoned, Zoned)> = Vec::new();
    let mut before: Option<Zoned> = None;
    for p in points {
        let broken = before
            .as_ref()
            .is_some_and(|b| breaks.iter().any(|(_, until)| until > b && *until <= p));
        before = Some(p.clone());
        // A beat stands for the interval it samples -- that is what makes it
        // a heartbeat rather than a timestamp -- so it covers until the next
        // one is due, and consecutive beats join into one unbroken stretch.
        let Ok(until) = p.checked_add(JiffSpan::new().milliseconds((step * 1000.0) as i64)) else {
            continue;
        };
        match out.last_mut() {
            Some((_, end))
                if !broken
                    && (&p - &*end).total(jiff::Unit::Second).unwrap_or(f64::MAX) <= tolerance =>
            {
                if until > *end {
                    *end = until;
                }
            }
            _ => out.push((p, until)),
        }
    }
    // Nor does the last beat before a wait claim any of it. Cut here, once
    // the stretches are known, rather than as the beat after the wait is
    // read: a window that ends inside the wait has no such beat.
    for (start, end) in &mut out {
        for (from, until) in breaks {
            if *from < *end && *until > *start {
                *end = from.clone().max(start.clone());
            }
        }
    }
    out
}

/// Which of the streams no player accounts for a report counts as sound.
///
/// Decided as the log is read, not filtered from what was built, so that
/// the state a window opens in, the levels and the day's totals all agree
/// about a stream that was left out.
#[derive(Clone, Debug, Default)]
pub struct Hearing {
    /// Programs whose streams are not to be heard at all, as asked.
    pub ignore: Vec<String>,
    /// Whether a stream whose sound was never measured counts as sound.
    ///
    /// Not by default. An open stream is not proof of sound -- a browser
    /// tab holds one open in silence for as long as it is open -- and
    /// everything logged before the daemon measured streams is unmeasured.
    /// Left out, it is still totalled, and the report says so.
    pub unmeasured: bool,
}

/// Builds the report for one window, across every host given.
pub fn build(
    logs_root: &Path,
    hosts: &[String],
    window: Window,
    hearing: &Hearing,
) -> Result<Report> {
    let span = dates(&window).len();
    if span > MAX_DAYS {
        bail!(
            "the window {} is {span} days long, more than the {MAX_DAYS} a report \
             covers; name a shorter one (a day file far outside the rest of the \
             tree usually means a clock was wrong when it was written -- see \
             `media-logger verify`)",
            window.label
        );
    }
    let mut report = Report {
        hosts: hosts.to_vec(),
        levels: Vec::new(),
        at_start: Vec::new(),
        records: Vec::new(),
        spans: Vec::new(),
        coverage: Vec::new(),
        unreadable: 0,
        ignored: hearing.ignore.clone(),
        unmeasured: Vec::new(),
        window,
    };

    for host in hosts {
        let one = build_host(&logs_root.join(host), host, &report.window, hearing)?;
        report.at_start.push((host.clone(), one.at_start));
        report.coverage.push(one.coverage);
        report.records.extend(one.records);
        report.spans.extend(one.spans);
        report.levels.extend(one.levels);
        report.unreadable += one.unreadable;
        for span in one.unmeasured {
            let program = span.title.clone().unwrap_or_default();
            let from = (&span.start).max(&report.window.from);
            let to = (&span.end).min(&report.window.to);
            let secs = (to - from).total(jiff::Unit::Second).unwrap_or(0.0) as i64;
            match report.unmeasured.iter_mut().find(|(p, _)| *p == program) {
                Some((_, total)) => *total += secs.max(0),
                None => report.unmeasured.push((program, secs.max(0))),
            }
        }
    }
    // A moment has no seconds to total, and it is the question this log is
    // asked most: a stream left out there is named, as open at that moment,
    // on every host the logger was watching then.
    if report.window.instant {
        for (host, at) in &report.at_start {
            if report.standing(host, &report.window.from) != Standing::Running {
                continue;
            }
            for p in &at.unmeasured {
                let program = p.track.title.clone().unwrap_or_default();
                if !report.unmeasured.iter().any(|(q, _)| *q == program) {
                    report.unmeasured.push((program, 0));
                }
            }
        }
    }
    report
        .unmeasured
        .sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(&b.0)));

    // Each span's own sustained level, so the calendar can be recomputed
    // from whichever spans a filter leaves behind.
    //
    // It is the level of the stretch of playing the track sat in, which
    // reaches past both ends of the track -- so it is a fact about the
    // stretch, and is worked out once for each stretch and handed to every
    // span inside it. It used to be worked out for every span, from that
    // span's own start, which took most of a long report's time and let
    // two tracks of one evening disagree about the evening.
    let mut series: std::collections::HashMap<String, Vec<(i64, f64)>> =
        std::collections::HashMap::new();
    for (host, ts, level) in &report.levels {
        series
            .entry(host.clone())
            .or_default()
            .push((ts.timestamp().as_millisecond(), *level));
    }
    let held: std::collections::HashMap<String, Held> = series
        .into_iter()
        .map(|(host, levels)| {
            let gap = report
                .coverage
                .iter()
                .find(|c| c.host == host)
                .map(|c| c.gap)
                .unwrap_or_else(|| beat_gap(None));
            (host, Held::over(levels, gap))
        })
        .collect();
    for span in &mut report.spans {
        span.sustained = held.get(&span.host).and_then(|held| {
            held.around(
                span.start.timestamp().as_millisecond(),
                span.end.timestamp().as_millisecond(),
            )
        });
    }

    // Merged, so the reader sees one chronology rather than one per machine.
    report.records.sort_by(|a, b| a.ts.cmp(&b.ts));
    report.spans.sort_by(|a, b| a.start.cmp(&b.start));
    report.levels.sort_by(|a, b| a.1.cmp(&b.1));
    Ok(report)
}

struct HostReport {
    at_start: Snapshot,
    /// Spans of the streams left out unmeasured, built the way the heard
    /// ones are, so the time a report says it left out is the time it
    /// would have shown.
    unmeasured: Vec<Span>,
    coverage: Coverage,
    records: Vec<Record>,
    spans: Vec<Span>,
    levels: Vec<(String, Zoned, f64)>,
    unreadable: usize,
}

/// Reconstructs one host. State is per machine and never merged: two hosts
/// have independent players, sinks and chains.
fn build_host(
    host_root: &Path,
    host: &str,
    window: &Window,
    hearing: &Hearing,
) -> Result<HostReport> {
    let mut state = Snapshot::default();
    let mut records = Vec::new();
    let mut timeline: Vec<(Zoned, Snapshot)> = Vec::new();
    let mut unheard: Vec<(Zoned, Snapshot)> = Vec::new();
    // Every moment the daemon is known to have been running.
    let mut beats: Vec<Zoned> = Vec::new();
    let mut asleep: Vec<(Zoned, Zoned)> = Vec::new();
    let tz = window.from.time_zone().clone();
    // Captured as the window opens, before the first record inside it is
    // applied: the opening state is what was already true, not what the
    // window's own first event made true.
    let mut at_start: Option<Snapshot> = None;

    let (lines, unreadable) = read_lines(host_root, window, &tz)?;
    // How often the host beats is a fact about the whole of what was read,
    // and every line is judged by it, so it is settled before any of them.
    let period = period_of(&lines, &tz);
    let gap = beat_gap(period);
    // When the line before was written, which is the last moment anything
    // is known to have been observed.
    let mut seen: Option<Zoned> = None;
    // Whether that line was a `suspend`, which says a sleep began there.
    let mut announced = false;
    // Where the daemon says it recorded nothing: a `clock_wait`, from the
    // moment the wait began to the line that ends it. Read before the rest,
    // because the line that starts the daemon is written ahead of it, at
    // the same moment, and has to be read knowing the wait was there.
    let breaks: Vec<(Zoned, Zoned)> = lines
        .iter()
        .filter(|(record, _)| record.kind == "clock_wait")
        .map(|(record, ts)| {
            let waited = record
                .data
                .get("waited_s")
                .and_then(serde_json::Value::as_i64)
                .unwrap_or(0);
            let from = ts
                .checked_sub(JiffSpan::new().seconds(waited))
                .unwrap_or_else(|_| ts.clone());
            (from, ts.clone())
        })
        .collect();

    // Each heartbeat as the beat it stands for, and the next one it runs
    // on into: a meter's reading is about the interval that ended at its
    // beat, so what a stream was doing after a beat is the next beat's to
    // say.
    let beats_read = beats_of(&lines);
    let ahead = beats_ahead(&lines, &beats_read, &tz, period, gap);

    for (i, (record, ts)) in lines.into_iter().enumerate() {
        // A line stamped after the window can still be *about* it: the
        // open run's heartbeat is rewritten in place, so while a session
        // is under way the one line standing for every beat since it
        // began carries the time of the latest. Stopping at the stamp
        // threw the whole run away, and a window ending inside it came
        // back empty -- "nothing was playing" about a track that was.
        let past = ts > window.to;

        // One line, but possibly many moments: a collapsed heartbeat
        // stands for every beat it replaced, and each is proof the
        // daemon was alive then.
        let samples = sample_times(&record, &ts, &tz, period);

        // The state carried forward is what the last line saw, and it is
        // only good for as long as somebody was looking. After a silence
        // of more than three beats nobody was: the machine slept, or the
        // daemon was stopped without getting to say so. Whatever was
        // playing before is not known to be playing now, and the first
        // line afterwards is often one that says nothing about players at
        // all -- a sink that changed, a day that rolled over -- which
        // would otherwise be read against the old state and report the
        // track of the night before as playing at the moment of waking.
        let silent = match (&seen, samples.first()) {
            (Some(before), Some(first)) => {
                (first - before).total(jiff::Unit::Second).unwrap_or(0.0) > gap as f64
                    // Nor across a declared wait, however short: the first
                    // line after it knows nothing of what played before.
                    || breaks.iter().any(|(_, until)| until > before && until <= first)
            }
            _ => false,
        };
        // A line stamped after the window bears on it only if something
        // it stands for happened inside: a run that began before the
        // window closed. Every other line past the end is about a later
        // moment, and what it says is not yet true.
        //
        // It was applied regardless. An instant is answered from the state
        // as it stands once the lines are read, so "what was playing at
        // 00:32:54" was answered by the next line in the log -- written at
        // 13:53 the following afternoon, after a night's sleep. A track
        // that was playing came back as "nothing playing", on the
        // loudspeaker of the afternoon, under a timestamp from the night.
        let bears = !past || samples.first().is_some_and(|first| *first <= window.to);
        if !past && ts >= window.from && at_start.is_none() {
            // What was already true -- unless a wait for the clock had begun
            // by then, which ended what was known: a window opening at a
            // restart said "playing" above "nothing played in this window".
            // A silence alone does not: the last beat before it still
            // speaks for the moments it stands for, and a window may open
            // in one of them.
            let mut opening = state.clone();
            if let Some(before) = &seen {
                if breaks
                    .iter()
                    .any(|(from, until)| until > before && *until <= ts && *from <= window.from)
                {
                    opening.forget();
                }
            }
            at_start = Some(opening);
        }
        // A run of beats is one reading, its own, until its last beat,
        // which looks to the next line. So the moments inside a run take
        // the run's reading, and the last -- and what is carried on from
        // it -- the reading of the interval after.
        let beat = beats_read[i].as_deref();
        let next = ahead[i].and_then(|j| beats_read[j].as_deref());
        let mut inside: Option<Snapshot> = None;
        if bears {
            if silent {
                state.forget();
            }
            apply(&record, &mut state, beat.map(|b| (b, next)), hearing);
            if let Some(beat) = beat {
                if samples.len() > 1 || past {
                    let mut own = state.clone();
                    (own.players, own.unmeasured) = heard(&beat.players, &beat.streams, hearing);
                    // A window that ends inside the run ends before its
                    // last beat, so what is carried out of it is the run's.
                    if past {
                        state = own.clone();
                    }
                    inside = Some(own);
                }
            }
        }

        // The kernel's own figure for how long, laid against whichever
        // end of the sleep the log marks better.
        //
        // The beginning, where the line before is the `suspend`: that one
        // is written a fraction of a second before the machine goes, under
        // a lock that holds it back for the purpose. The end, otherwise --
        // counted back from this line, and never back past the line
        // before, which was written by a machine that was awake. This
        // line is only as prompt as the daemon was in noticing: the first
        // real one was 8.6 seconds late, and counting back from it put
        // three seconds of sleep ten seconds after the lid had opened.
        if let Some(slept) = slept(&record) {
            let length = JiffSpan::new().seconds(slept);
            let lain = match &seen {
                Some(before) if announced => before
                    .checked_add(length)
                    .ok()
                    .map(|until| (before.clone(), until.min(ts.clone()))),
                before => ts.checked_sub(length).ok().map(|from| {
                    let from = match before {
                        Some(before) if *before > from => before.clone(),
                        _ => from,
                    };
                    (from, ts.clone())
                }),
            };
            if let Some((from, until)) = lain.filter(|(from, _)| *from <= window.to) {
                asleep.push((from, until));
            }
        }
        announced = record.kind == "suspend";

        // The lead-in counts too: whether the daemon was running at the
        // moment a window opens is answered by the beat before it.
        for when in &samples {
            if *when <= window.to {
                beats.push(when.clone());
            }
        }

        if ts >= window.from || past {
            let last = samples.len().saturating_sub(1);
            for (k, when) in samples.into_iter().enumerate() {
                let state = match &inside {
                    Some(own) if k < last => own,
                    _ => &state,
                };
                if when >= window.from && when <= window.to {
                    if !state.unmeasured.is_empty() || unheard.last().is_some() {
                        unheard.push((
                            when.clone(),
                            Snapshot {
                                players: state.unmeasured.clone(),
                                ..Snapshot::default()
                            },
                        ));
                    }
                    timeline.push((when, state.clone()));
                }
            }
            // The record itself lies outside the window even where the
            // beats it stands for do not.
            if !window.instant && !past {
                records.push(record);
            }
        } else {
            // Only records *preceding* the window establish the opening
            // state, so only they advance its as-of time.
            state.as_of = Some(record.ts.clone());
        }
        seen = Some(ts);
    }

    let at_start = match (window.instant, at_start) {
        // For an instant the reconstruction *is* the answer, so it includes
        // everything up to and including that moment.
        (true, _) => state.clone(),
        (false, Some(opening)) => opening,
        (false, None) => state.clone(),
    };

    Ok(HostReport {
        coverage: Coverage {
            host: host.to_owned(),
            gap,
            up: merge_beats(beats, period, &breaks),
            asleep,
        },
        spans: spans_from(&timeline, host, gap),
        unmeasured: spans_from(&unheard, host, gap),
        levels: levels_from(&timeline, host),
        at_start,
        records,
        unreadable,
    })
}

/// Each line's heartbeat, if it is one, resolved: an abbreviated beat
/// refers back by fingerprint to the full one it repeats.
fn beats_of(lines: &[(Record, Zoned)]) -> Vec<Option<std::rc::Rc<FullBeat>>> {
    let mut by_fingerprint: std::collections::HashMap<String, std::rc::Rc<FullBeat>> =
        std::collections::HashMap::new();
    lines
        .iter()
        .map(|(record, _)| {
            if record.kind != "heartbeat" {
                return None;
            }
            if let Some(key) = record.data.get("unchanged").and_then(|v| v.as_str()) {
                return by_fingerprint.get(key).cloned();
            }
            let full =
                std::rc::Rc::new(serde_json::from_value::<FullBeat>(record.data.clone()).ok()?);
            by_fingerprint.insert(full.state.clone(), full.clone());
            Some(full)
        })
        .collect()
}

/// For each heartbeat, the next one, where the daemon ran on from one to
/// the other: nothing between them that ends watching -- a stop, a start,
/// a sleep, a wait -- and the next one's first beat due when it came.
fn beats_ahead(
    lines: &[(Record, Zoned)],
    beats: &[Option<std::rc::Rc<FullBeat>>],
    tz: &TimeZone,
    period: Option<f64>,
    gap: i64,
) -> Vec<Option<usize>> {
    let mut ahead = vec![None; lines.len()];
    let mut next: Option<usize> = None;
    for i in (0..lines.len()).rev() {
        let (record, ts) = &lines[i];
        if beats[i].is_some() {
            ahead[i] = next.filter(|&j| {
                let (later, at) = &lines[j];
                sample_times(later, at, tz, period)
                    .first()
                    .is_some_and(|first| {
                        (first - ts).total(jiff::Unit::Second).unwrap_or(f64::MAX) <= gap as f64
                    })
            });
            next = Some(i);
        } else if matches!(
            record.kind.as_str(),
            "daemon_start" | "daemon_stop" | "suspend" | "resume" | "clock_wait" | "chain_restart"
        ) {
            next = None;
        }
    }
    ahead
}

/// A beat's streams, each with the reading of the interval after it: the
/// next beat's, for the same stream.
///
/// The same stream is the one with the same serial. Where the log has none
/// to go by -- lines written before it kept them -- it is the one that
/// looks the same: program, process and title, taken in order, so that two
/// alike are paired off one to one and neither borrows the other's reading.
///
/// Where the next beat has the stream and did not hear it, the interval is
/// unmeasured: a reading from before it says nothing about it, and a report
/// that counted it would be counting sound nobody heard. Where the next
/// beat does not have the stream at all -- it ended in the interval, or
/// there is no next beat the daemon ran on into -- this is the stream's
/// last sample, and its own reading stands. That reading is what the
/// interval before it held, which is what a span ending here measures.
fn forward(own: &[Stream], next: Option<&[Stream]>) -> Vec<Stream> {
    let next = next.unwrap_or_default();
    let mut paired: Vec<Option<usize>> = vec![None; own.len()];
    let mut taken = vec![false; next.len()];
    for (i, s) in own.iter().enumerate() {
        let Some(serial) = s.serial else { continue };
        if let Some(j) = (0..next.len()).find(|&j| !taken[j] && next[j].serial == Some(serial)) {
            paired[i] = Some(j);
            taken[j] = true;
        }
    }
    for (i, s) in own.iter().enumerate() {
        if paired[i].is_some() {
            continue;
        }
        let alike = |n: &Stream| {
            n.app == s.app
                && n.pid == s.pid
                && n.binary == s.binary
                && n.media == s.media
                // Two serials that differ are two streams.
                && (n.serial.is_none() || s.serial.is_none() || n.serial == s.serial)
        };
        if let Some(j) = (0..next.len()).find(|&j| !taken[j] && alike(&next[j])) {
            paired[i] = Some(j);
            taken[j] = true;
        }
    }
    own.iter()
        .zip(paired)
        .map(|(s, j)| Stream {
            sounding: match j {
                Some(j) => next[j].sounding,
                None => s.sounding,
            },
            ..s.clone()
        })
        .collect()
}

/// Every line that bears on the window, in order, with the count of those
/// whose timestamp could not be read.
///
/// One day of lead-in is enough to find the state in force: a full beat
/// lands at least once a minute whenever the daemon runs, so only a gap
/// longer than a day leaves the opening state genuinely unknown. And past
/// the end as far as the first heartbeat after the window's last line, no
/// further: the open run is rewritten in place, so the first line stamped
/// after the window may be the one that describes it; and a meter's
/// reading is about the interval before its beat, so what a stream was
/// doing as the window closed is the next beat's to say. On the way it
/// passes the `clock_wait` the daemon writes just after its `daemon_start`,
/// which says how long before both nothing was recorded -- which may be
/// the moment asked about. Into the next day's file if that is where they
/// are: a wait that began before midnight ended after it.
fn read_lines(
    host_root: &Path,
    window: &Window,
    tz: &TimeZone,
) -> Result<(Vec<(Record, Zoned)>, usize)> {
    let lead_in = window.from.checked_sub(JiffSpan::new().days(1))?.date();
    let mut lines = Vec::new();
    let mut unreadable = 0usize;

    'files: for path in day_files(host_root)? {
        let Some(date) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Ok(date) = date.parse::<Date>() else {
            continue;
        };
        if date < lead_in {
            continue;
        }
        // The days after the window's are read only as far as their first
        // heartbeat: every line in them is past the window.
        let after = date > window.to.date();

        let text = std::fs::read_to_string(&path)
            .with_context(|| format!("reading {}", path.display()))?;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            let Ok(record) = serde_json::from_str::<Record>(line) else {
                continue;
            };
            // `ts` is RFC 3339 with an offset, which is a Timestamp; jiff's
            // Zoned demands an IANA annotation the log deliberately omits.
            let Ok(instant) = record.ts.parse::<Timestamp>() else {
                unreadable += 1;
                continue;
            };
            let ts = instant.to_zoned(tz.clone());
            let beat = record.kind == "heartbeat";
            lines.push((record, ts));
            if after && beat {
                break 'files;
            }
        }
    }
    // Up to the window's days, every line is read, and only then is the
    // reading cut: past the first heartbeat after the last line stamped
    // inside the window. Not at the first heartbeat stamped past it, which
    // need not come after the window at all. A clock set right while the
    // daemon was down leaves the lines it wrote earlier stamped later than
    // those that follow them, in an earlier day's file or in the same one,
    // and everything the window holds can come after such a line.
    let from = lines
        .iter()
        .rposition(|(_, ts)| *ts <= window.to)
        .map_or(0, |last| last + 1);
    if let Some(end) = lines[from..]
        .iter()
        .position(|(record, _)| record.kind == "heartbeat")
    {
        lines.truncate(from + end + 1);
    }
    Ok((lines, unreadable))
}

/// Seconds a `resume` line says the machine was suspended for.
fn slept(record: &Record) -> Option<i64> {
    if record.kind != "resume" {
        return None;
    }
    record
        .data
        .get("asleep_s")
        .and_then(serde_json::Value::as_i64)
        .filter(|secs| *secs > 0)
}

/// The name a report gives a program that was not on the bus.
///
/// One name for all of them rather than one per binary: the filter row
/// would otherwise grow an entry for every game and utility that ever made
/// a sound, and the colour slots run out at three. Which program it was is
/// the media, where a player's track title goes -- which is the truth of
/// it, since the program is all PipeWire could tell us.
pub const GENERIC: &str = "generic";

/// Everything that was sounding: the players the bus named, and the
/// programs only PipeWire saw.
///
/// The merge happens here, at the boundary where a log becomes a report,
/// and not in the log itself. The record keeps the two apart because they
/// are different evidence from different sources; a reader asking what was
/// playing wants one answer.
///
/// Less any stream that is only the sound of a player already listed as
/// playing. The daemon leaves those out itself where it can, by asking
/// the bus which process owns the player and dropping that process's
/// streams -- but a player is not always the process that makes the
/// sound. mpd plays, and a separate bridge speaks for it on the bus;
/// SMPlayer is on the bus, and the mpv it starts does the playing. Two
/// processes, so the stream went into the log as nobody's, and every
/// evening of mpd came out of a report twice: once track by track, and
/// once more as a single four-hour block called "Music Player Daemon"
/// laid over the top, doubling the day's total.
///
/// And less any stream from a program the reader asked not to hear. A
/// chat client that kept its audio device for two days went into the log
/// as two days of sound. It is the reading that leaves it out, and only
/// the reading: the log keeps what it saw, so the choice can be unmade.
///
/// And less any stream the daemon listened to and heard nothing from. A
/// stream it never listened to -- every one logged before it did -- is
/// neither: open, not known to be sounding. It goes in the second list,
/// which joins the first only if the reader asked to count such streams.
fn heard(
    players: &[PlayerState],
    streams: &[Stream],
    hearing: &Hearing,
) -> (Vec<PlayerState>, Vec<PlayerState>) {
    let mut out = players.to_vec();
    let mut unmeasured = Vec::new();
    for s in streams {
        if hearing.ignore.iter().any(|name| s.is_from(name)) {
            continue;
        }
        if players
            .iter()
            .any(|p| p.status == "Playing" && sound_of(s, p))
        {
            continue;
        }
        let into = match s.sounding {
            Some(true) => &mut out,
            Some(false) => continue,
            None if hearing.unmeasured => &mut out,
            None => &mut unmeasured,
        };
        into.push(PlayerState {
            player: GENERIC.to_owned(),
            identity: Some(s.app.clone()),
            status: "Playing".to_owned(),
            // The stream's own gain is recorded in the log and deliberately
            // not used here: the effective level is the sink's, and this
            // log has already paid once for multiplying two gain stages.
            player_volume: None,
            position_us: None,
            track: Track {
                title: Some(s.app.clone()),
                album: s.media.clone().filter(|m| *m != s.app),
                url: s.binary.clone(),
                ..Track::default()
            },
        });
    }
    (out, unmeasured)
}

/// Whether a stream is the sound of this player, going by what the two are
/// called.
///
/// A guess at matching names, which is what the daemon's test on the
/// process was written to avoid -- and it is still the better test, where
/// there is one process to ask about. This is for where there are two. It
/// is kept narrow: the stream's program or its binary has to *be* the
/// player's name on the bus or the name it gives itself, letter for
/// letter once case and punctuation are set aside. `mpd` the binary is
/// `mpd` the player; `SMPlayer` the program is `smplayer` the player. And
/// the caller only asks it of a player that is playing, so the worst a
/// wrong match can do is fold a stream into a track sounding at the same
/// moment -- never report a silence.
fn sound_of(stream: &Stream, player: &PlayerState) -> bool {
    let plain = |name: &str| -> String {
        name.chars()
            .filter(|c| c.is_alphanumeric())
            .flat_map(char::to_lowercase)
            .collect()
    };
    let theirs = [Some(program_of(&player.player)), player.identity.as_deref()];
    let ours = [Some(stream.app.as_str()), stream.binary.as_deref()];
    ours.into_iter().flatten().map(plain).any(|mine| {
        !mine.is_empty() && theirs.into_iter().flatten().any(|name| plain(name) == mine)
    })
}

/// Folds one record into the running state.
fn apply(
    record: &Record,
    state: &mut Snapshot,
    beat: Option<(&FullBeat, Option<&FullBeat>)>,
    hearing: &Hearing,
) {
    match record.kind.as_str() {
        "heartbeat" => {
            if let Some((full, next)) = beat {
                let streams = forward(&full.streams, next.map(|n| n.streams.as_slice()));
                (state.players, state.unmeasured) = heard(&full.players, &streams, hearing);
                state.sink = full.sink.clone();
            }
        }
        "playback" => {
            if let Ok(playing) = serde_json::from_value::<Playing>(record.data.clone()) {
                state.players.retain(|p| p.player != playing.state.player);
                state.players.push(playing.state);
                state.players.sort_by(|a, b| a.player.cmp(&b.player));
                if playing.sink.is_some() {
                    state.sink = playing.sink;
                }
            }
        }
        "player_gone" => {
            if let Some(name) = record.data.get("player").and_then(|v| v.as_str()) {
                state.players.retain(|p| p.player != name);
            }
        }
        "sink_changed" => {
            if let Ok(sink) =
                serde_json::from_value::<Sink>(record.data.get("sink").cloned().unwrap_or_default())
            {
                state.sink = Some(sink);
            }
        }
        // daemon_stop means nothing is playing any more, which matters: it is
        // what turns a gap into a positive statement about silence.
        //
        // And resume means nothing played while the machine was away, and
        // that what was playing before it is no longer known to be: the
        // daemon samples afresh straight after this line, and that sample
        // is what says what is playing now. `suspend` clears nothing. It
        // is written on the way in, and a suspend that is called off is
        // followed by more of the same playing, not by a silence.
        // A clock_wait says nothing was watched for a while before it, so
        // what played then is not known to be playing still.
        "daemon_stop" | "resume" | "clock_wait" => state.forget(),
        _ => {}
    }
}

/// Programs whose bus name is not what anyone calls them.
///
/// The mechanical rule turns `TelegramDesktop` into `telegram-desktop`,
/// which is accurate and is not what is written on the icon. This table is
/// for that gap and nothing else, and is meant to be added to: a name not
/// in it falls through to the rule, which is right far more often than it
/// is wrong.
const ALIASES: &[(&str, &str)] = &[("telegram-desktop", "telegram")];

/// Top-level domains a reverse-DNS player id begins with. Not every one:
/// the ones ids are made of, so a program that merely has a dot in its
/// name is not read backwards.
const DOMAINS: &[&str] = &[
    "app", "at", "be", "ca", "ch", "co", "com", "de", "dev", "es", "eu", "fi", "fm", "fr", "io",
    "it", "me", "net", "nl", "org", "page", "se", "uk", "xyz",
];

/// The program in a bus name, as the bus spells it.
///
/// Less the token for one process -- `instance_1_181`, `instance7389`,
/// `profile_f640…` -- which is the part after the program. And where what
/// remains is a reverse-DNS id, as Flatpak and GApplication players use, the
/// program is its last part: `org.gnome.Showtime` is Showtime, and reading
/// it from the front named five different players `org`, `de`, `io`,
/// `com` and `app`. An id is three parts or more, or two that begin with a
/// domain.
fn program_of(raw: &str) -> &str {
    let token = |part: &str| {
        let part = part.to_ascii_lowercase();
        part.starts_with("instance") || part.starts_with("profile_")
    };
    let mut parts: Vec<&str> = raw.split('.').collect();
    while parts.len() > 1 && parts.last().is_some_and(|p| token(p)) {
        parts.pop();
    }
    let reverse = parts.len() >= 3 || (parts.len() == 2 && DOMAINS.contains(&parts[0]));
    if reverse {
        parts[parts.len() - 1]
    } else {
        parts[0]
    }
}

/// A player's name as a report writes it: the program, in kebab-case.
///
/// MPRIS lets a program own `org.mpris.MediaPlayer2.firefox.instance_1_181`,
/// where everything after the program is a token for that particular
/// process. Kept, it would split one browser into as many players as it had
/// sessions -- a filter list growing a line per restart, a new colour in the
/// timeline each time, and `--player firefox` matching none of them. The log
/// keeps the full name; reports are about the program.
///
/// And bus names are Pascal, camel and lowercase by turns, so a report
/// printed `TelegramDesktop` in a column of `mpd`, `vlc` and `firefox`,
/// where it reads as a mistake rather than as a name. One shape for all of
/// them: a capital opens a word where a lowercase letter or a digit
/// precedes it, or where a run of capitals is ending, so `VLC` stays whole
/// and `TelegramDesktop` parts once.
pub fn player_name(raw: &str) -> String {
    let program = program_of(raw);
    let chars: Vec<char> = program.chars().collect();
    let mut out = String::with_capacity(program.len() + 2);
    for (i, &c) in chars.iter().enumerate() {
        if c == '_' || c == ' ' {
            if !out.is_empty() && !out.ends_with('-') {
                out.push('-');
            }
            continue;
        }
        let opens = c.is_uppercase()
            && i > 0
            && (chars[i - 1].is_lowercase()
                || chars[i - 1].is_numeric()
                || chars.get(i + 1).is_some_and(|n| n.is_lowercase()));
        if opens && !out.ends_with('-') {
            out.push('-');
        }
        out.extend(c.to_lowercase());
    }
    let out = out.trim_matches('-');
    ALIASES
        .iter()
        .find(|(from, _)| *from == out)
        .map_or_else(|| out.to_owned(), |(_, to)| (*to).to_owned())
}

/// Collapses the per-record timeline into stretches of continuous playback.
///
/// Continuous is the word. A stretch reaches from one sample to the next
/// only while they are within `gap` seconds of each other -- three beats,
/// the same silence that ends a stretch of the daemon running. Two samples
/// further apart than that are two sightings of the track with nobody
/// watching in between, and joining them claims the whole of what lay
/// between: a track seen at half past midnight and again at the moment the
/// lid opened the next afternoon came out as thirteen and a half hours of
/// playing, five and a half of them in quiet hours, on a machine that was
/// suspended for all of it.
fn spans_from(timeline: &[(Zoned, Snapshot)], host: &str, gap: i64) -> Vec<Span> {
    let mut open: Vec<Span> = Vec::new();
    let mut done: Vec<Span> = Vec::new();

    for (ts, state) in timeline {
        // Whatever was last seen too long ago ended where it was last
        // seen. If it is playing now, that is a new stretch.
        let (current, lapsed): (Vec<Span>, Vec<Span>) = open.into_iter().partition(|s| {
            (ts - &s.end).total(jiff::Unit::Second).unwrap_or(f64::MAX) <= gap as f64
        });
        open = current;
        done.extend(lapsed);

        let mut still: Vec<(String, String)> = Vec::new();
        for player in state.playing() {
            let key = track_key(player);
            let name = player_name(&player.player);
            still.push((name.clone(), key.clone()));

            match open.iter_mut().find(|s| s.player == name && s.key == key) {
                Some(span) => {
                    span.end = ts.clone();
                    span.samples.extend(effective(state.sink.as_ref(), player));
                }
                None => open.push(Span {
                    start: ts.clone(),
                    end: ts.clone(),
                    host: host.to_owned(),
                    player: name,
                    title: player.track.title.clone(),
                    artist: player.track.artist.clone(),
                    url: player.track.url.clone(),
                    sink: state.sink.as_ref().map(|s| s.name.clone()),
                    sink_label: state
                        .sink
                        .as_ref()
                        .map(|s| s.description.clone().unwrap_or_else(|| s.name.clone())),
                    levels: None,
                    sustained: None,
                    key: key.clone(),
                    samples: effective(state.sink.as_ref(), player).into_iter().collect(),
                }),
            }
        }

        // Anything no longer playing has ended.
        let (keep, ended): (Vec<Span>, Vec<Span>) = open
            .into_iter()
            .partition(|s| still.iter().any(|(p, k)| *p == s.player && *k == s.key));
        open = keep;
        done.extend(ended);
    }

    done.extend(open);
    for span in &mut done {
        // Kept rather than consumed: a report that groups spans into one
        // row pools these again, and a summary cannot be unpooled.
        span.levels = Levels::from(span.samples.clone());
    }
    done.sort_by(|a, b| a.start.cmp(&b.start));
    done
}

/// Loudest effective gain at each sampled moment, for the chart's gain lane.
fn levels_from(timeline: &[(Zoned, Snapshot)], host: &str) -> Vec<(String, Zoned, f64)> {
    timeline
        .iter()
        .filter_map(|(ts, state)| {
            state
                .playing()
                .iter()
                .filter_map(|p| effective(state.sink.as_ref(), p))
                .fold(None, |acc: Option<f64>, v| {
                    Some(acc.map_or(v, |a: f64| a.max(v)))
                })
                .map(|v| (host.to_owned(), ts.clone(), v))
        })
        .collect()
}

/// Identity of what is playing: every field the player offered, together.
///
/// No single field will do, and the first one present is not the strongest.
/// Only mpd sends a `url`. Firefox and Telegram reuse one `trackid` for
/// every track they ever play -- `/org/mpris/MediaPlayer2/firefox` -- so
/// keying on it alone would fold a whole browsing session into one stretch.
/// A `title` is what a private-browsing window refuses to fill in, leaving
/// a constant "Zen is playing media" that only the trackid and the title
/// *together* distinguish from a real track.
///
/// Comparing the whole identity continues a stretch exactly while nothing
/// about the track changed, which is the question being asked. The fields
/// are joined on a byte no metadata contains, so a value ending where the
/// next begins cannot forge a match.
fn track_key(p: &PlayerState) -> String {
    [
        p.track.url.as_deref(),
        p.track.trackid.as_deref(),
        p.track.title.as_deref(),
    ]
    .map(Option::unwrap_or_default)
    .join("\u{1}")
}

/// What one day looked like, for the calendar.
pub struct DaySummary {
    pub date: Date,
    /// Loudest level held continuously for at least `SUSTAINED`.
    ///
    /// Not the peak: thirty seconds at full volume while the knob is being
    /// turned back down is not what anyone is complaining about, and a peak
    /// cannot tell that from an evening held at the same level. A sustained
    /// maximum cannot be moved by the brief one at all.
    pub sustained: Option<f64>,
    pub peak: Option<f64>,
    pub playing_secs: i64,
    pub quiet_secs: i64,
    /// Of the part of this day the window covers, how much of it the daemon
    /// was running for, and how long that part is.
    pub recorded_secs: i64,
    pub window_secs: i64,
    /// The same, host by host: how long each one's log speaks for.
    ///
    /// `recorded_secs` is the least of these, which is the right figure
    /// for whether the day as a whole can be vouched for and the wrong one
    /// to describe it by. A day one machine logged nine hours of and the
    /// other was switched off for is not a day "the logger was not
    /// running".
    pub by_host: Vec<(String, i64)>,
}

/// How much of a day the log can speak for.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
pub enum Recorded {
    /// Nothing at all: the day is blank because there is no record of it,
    /// which is not the same as nothing having played.
    None,
    Partial,
    Full,
}

impl DaySummary {
    pub fn recorded(&self) -> Recorded {
        self.how_much(self.recorded_secs)
    }

    /// Each host, how much of the day its log speaks for, and for how long.
    pub fn hosts(&self) -> impl Iterator<Item = (&str, Recorded, i64)> {
        self.by_host
            .iter()
            .map(|(host, secs)| (host.as_str(), self.how_much(*secs), *secs))
    }

    fn how_much(&self, secs: i64) -> Recorded {
        // The same slack at both ends: a few minutes short of the whole day
        // is a complete record, and a few minutes of it is none. The minutes
        // at the bottom are a daemon stopping as the day turned over, and
        // calling that day partly recorded would hide, among the days that
        // genuinely are, the ones where nobody was watching at all.
        if secs <= MISSABLE {
            Recorded::None
        } else if secs + MISSABLE >= self.window_secs {
            Recorded::Full
        } else {
            Recorded::Partial
        }
    }
}

/// Slack before a day counts as only partly recorded.
///
/// A restart, a suspend of a few seconds, the gap between the last beat of
/// one run and the first of the next: real, logged, and not worth marking a
/// day incomplete over. Five minutes is also the window a sustained level
/// has to hold, so nothing loud enough to matter fits inside it.
const MISSABLE: i64 = 300;

/// How long a level must hold to count toward the sustained maximum.
pub const SUSTAINED: i64 = 300;

/// Longest window a report will draw: about ten years of days.
///
/// A window this long is almost always an accident -- typically a day file
/// written while a machine's clock was wrong, which drags a whole-tree
/// window back to wherever that clock stood. `build` refuses one outright.
/// Drawing the first so many days and dropping the rest, as the renderer
/// once did, cut off exactly the days that held the record.
pub const MAX_DAYS: usize = 3700;

/// The calendar days a window touches, first to last.
///
/// One enumeration for every view, so the calendar and the timeline cannot
/// disagree about which days a report covers.
pub fn dates(window: &Window) -> Vec<Date> {
    let first = window.from.date();
    // A window ending at midnight names the next day without covering any
    // of it. Counting that day would invent an unrecorded one at the end of
    // every report.
    let last = window
        .to
        .checked_sub(JiffSpan::new().nanoseconds(1))
        .map(|z| z.date())
        .unwrap_or(window.to.date())
        .max(first);
    let mut out = Vec::new();
    let mut date = first;
    while date <= last {
        out.push(date);
        match date.tomorrow() {
            Ok(next) => date = next,
            Err(_) => break,
        }
    }
    out
}

/// Per-day summaries across the report's window.
pub fn days(report: &Report, quiet: &crate::quiet::QuietHours) -> Result<Vec<DaySummary>> {
    let tz = report.window.from.time_zone().clone();
    let mut out = Vec::new();

    // Each level sample under the day it was taken, once, rather than every
    // sample looked at again for every day: over months that was most of
    // the time a report took.
    let mut levels_on: std::collections::HashMap<Date, Vec<&(String, Zoned, f64)>> =
        std::collections::HashMap::new();
    for level in &report.levels {
        let date = level.1.timestamp().to_zoned(tz.clone()).date();
        levels_on.entry(date).or_default().push(level);
    }

    for date in dates(&report.window) {
        let (start, end) = day_bounds(date, &tz)?;

        // Per host, then the loudest of them. A level is held by a
        // machine: pooling two machines' samples into one series lets each
        // fill the other's silences and manufactures a stretch neither of
        // them played, which is the same bridging a gap commits.
        let day_levels = levels_on.get(&date).map(Vec::as_slice).unwrap_or_default();
        let sustained = report
            .coverage
            .iter()
            .filter_map(|c| {
                let mut levels: Vec<(i64, f64)> = day_levels
                    .iter()
                    .filter(|(h, _, _)| *h == c.host)
                    .map(|(_, ts, v)| (ts.timestamp().as_millisecond(), *v))
                    .collect();
                levels.sort_by_key(|(at, _)| *at);
                sustained_max(&levels, c.gap)
            })
            .fold(None, |acc: Option<f64>, v| {
                Some(acc.map_or(v, |a: f64| a.max(v)))
            });
        let mut levels: Vec<(i64, f64)> = day_levels
            .iter()
            .map(|(_, ts, v)| {
                (
                    (ts - &start).total(jiff::Unit::Second).unwrap_or(0.0) as i64,
                    *v,
                )
            })
            .collect();
        levels.sort_by_key(|(at, _)| *at);

        let (mut playing, mut quiet_secs) = (0i64, 0i64);
        // Only the spans that touch the day: the rest add nothing, and
        // asking each of them would work out the day's quiet hours again.
        for span in report
            .spans
            .iter()
            .filter(|s| s.end > start && s.start < end)
        {
            let (played, hushed) = span.on(date, &tz, quiet);
            playing += played;
            quiet_secs += hushed;
        }

        // Clipped to the window: the first and last day of a window are
        // usually partial by construction, and calling them under-recorded
        // because of that would cry wolf on every report.
        let lo = start.clone().max(report.window.from.clone());
        let hi = end.clone().min(report.window.to.clone());
        let window_secs = if hi > lo {
            (&hi - &lo).total(jiff::Unit::Second).unwrap_or(0.0) as i64
        } else {
            0
        };
        // The weakest link: a day is only as recorded as its least covered
        // host, because playback on the one that was down leaves no trace.
        let by_host: Vec<(String, i64)> = report
            .coverage
            .iter()
            .map(|c| (c.host.clone(), c.secs(&lo, &hi)))
            .collect();
        let recorded_secs = by_host.iter().map(|(_, secs)| *secs).min().unwrap_or(0);

        out.push(DaySummary {
            date,
            sustained,
            peak: levels
                .iter()
                .map(|(_, v)| *v)
                .fold(None, |a: Option<f64>, v| {
                    Some(a.map_or(v, |a: f64| a.max(v)))
                }),
            playing_secs: playing,
            quiet_secs,
            recorded_secs,
            window_secs,
            by_host,
        });
    }
    Ok(out)
}

/// The loudest level held continuously for at least `SUSTAINED` seconds.
///
/// Every window of that length contributes its quietest moment; the answer
/// is the loudest of those. A brief spike raises no window's minimum, so it
/// cannot move the result.
/// The loudest level held for `SUSTAINED` **without the playing stopping**.
///
/// Level samples exist only while something plays, so a gap between two of
/// them is a gap in the room. Bridging one reports a level nobody held: a
/// minute of music, three hours of silence and a minute more came out as a
/// sustained maximum, which is the one claim a sustained figure exists to
/// refuse.
///
/// A track changing is not a break. The samples run straight through it --
/// the level is what the room heard, and the room does not care where one
/// track ended. That is why a window is bounded by silence rather than by
/// the thing being played, and why an evening of three-minute tracks holds
/// a level that no single track of it does.
///
/// `levels` is a series in milliseconds, in order. Where it is measured
/// from makes no difference to the answer, which it once did: times were
/// cut to whole seconds counted from wherever the caller started, so two
/// samples sixty and a half seconds apart were sixty apart from one
/// starting point and sixty-one from another, and were one stretch or two
/// accordingly.
fn sustained_max(levels: &[(i64, f64)], gap: i64) -> Option<f64> {
    let mut best: Option<f64> = None;
    for (i, (from, _)) in levels.iter().enumerate() {
        let mut floor = f64::INFINITY;
        let mut prev = *from;
        for (at, v) in &levels[i..] {
            if stopped(prev, *at, gap) {
                break;
            }
            prev = *at;
            floor = floor.min(*v);
            if at - from >= SUSTAINED * 1000 {
                best = Some(best.map_or(floor, |b: f64| b.max(floor)));
                break;
            }
        }
    }
    best
}

/// Whether the playing stopped between two level samples, `gap` seconds
/// being the longest silence that is not a stop.
///
/// By the whole seconds actually between them. A beat is never early and
/// is always a few milliseconds late, so two missed beats at twenty
/// seconds put the next sample sixty seconds and three milliseconds on --
/// which is sixty seconds, and three beats, and not yet a stop.
fn stopped(before: i64, after: i64, gap: i64) -> bool {
    (after - before) / 1000 > gap
}

/// A host's level series, cut where the playing stopped, with the level
/// each stretch held.
///
/// A span is one track, and five minutes is longer than most tracks, so a
/// span asked about itself alone almost never has a level to report. What
/// the question means is the stretch of playing the track sat in, which is
/// the same stretch the timeline draws it inside.
struct Held {
    /// In milliseconds, in order.
    levels: Vec<(i64, f64)>,
    /// For each stretch, where it ends in `levels` and what it sustained.
    stretches: Vec<(usize, Option<f64>)>,
}

impl Held {
    fn over(mut levels: Vec<(i64, f64)>, gap: i64) -> Self {
        levels.sort_by_key(|(at, _)| *at);
        let mut stretches = Vec::new();
        let mut from = 0;
        for end in 1..=levels.len() {
            if end == levels.len() || stopped(levels[end - 1].0, levels[end].0, gap) {
                stretches.push((end, sustained_max(&levels[from..end], gap)));
                from = end;
            }
        }
        Held { levels, stretches }
    }

    /// What was sustained by the stretch that a span from `from` to `to`
    /// sat in, both in milliseconds. Nothing, where no level was sampled
    /// inside the span at all.
    fn around(&self, from: i64, to: i64) -> Option<f64> {
        let first = self.levels.partition_point(|(at, _)| *at < from);
        if self.levels.get(first).is_none_or(|(at, _)| *at > to) {
            return None;
        }
        let stretch = self.stretches.partition_point(|(end, _)| *end <= first);
        self.stretches.get(stretch).and_then(|(_, level)| *level)
    }
}

/// Chain and anchor status, for the footer every rendered report carries.
///
/// Per host throughout. Each machine writes its own chain and they are never
/// merged, so a break belongs to one host and must be attributed to it.
pub struct Integrity {
    pub chains: Vec<HostChain>,
    pub anchors: Vec<(String, String, String)>,
}

pub struct HostChain {
    pub host: String,
    pub ok: bool,
    pub lines: u64,
    pub out_of_order: Vec<String>,
    pub problems: Vec<String>,
}

impl Integrity {
    pub fn ok(&self) -> bool {
        self.chains.iter().all(|c| c.ok)
    }

    pub fn lines(&self) -> u64 {
        self.chains.iter().map(|c| c.lines).sum()
    }

    pub fn problems(&self) -> Vec<String> {
        self.chains
            .iter()
            .flat_map(|c| c.problems.iter().map(|p| format!("{}: {p}", c.host)))
            .collect()
    }

    /// Links that jump between day files against date order: a clock that
    /// was wrong, not a break. See `log::VerifyReport::out_of_order`.
    pub fn out_of_order(&self) -> Vec<String> {
        self.chains
            .iter()
            .flat_map(|c| c.out_of_order.iter().map(|p| format!("{}: {p}", c.host)))
            .collect()
    }
}

pub fn integrity(logs_root: &Path, hosts: &[String], window: &Window) -> Result<Integrity> {
    let mut out = Integrity {
        chains: Vec::new(),
        anchors: Vec::new(),
    };

    for host in hosts {
        let host_root = logs_root.join(host);
        let report = log::verify(&host_root)?;
        out.chains.push(HostChain {
            host: host.clone(),
            ok: report.ok(),
            lines: report.lines,
            out_of_order: report.out_of_order,
            problems: report.problems,
        });

        let days: Vec<(String, std::path::PathBuf)> = day_files(&host_root)?
            .into_iter()
            .filter_map(|path| {
                let name = path.file_stem()?.to_str()?.to_owned();
                let date = name.parse::<Date>().ok()?;
                (date >= window.from.date() && date <= window.to.date()).then_some((name, path))
            })
            .collect();
        let paths: Vec<std::path::PathBuf> = days.iter().map(|(_, path)| path.clone()).collect();
        for ((name, _), checked) in days.iter().zip(crate::anchor::check_all(&paths)) {
            let states: Vec<String> = checked
                .into_iter()
                .map(|(tsa, state)| match state {
                    crate::anchor::TokenState::Valid { at } => {
                        format!("{} verified {at}", tsa.name)
                    }
                    crate::anchor::TokenState::Missing => format!("{} not yet stamped", tsa.name),
                    crate::anchor::TokenState::Invalid(why) => {
                        format!("{} INVALID: {why}", tsa.name)
                    }
                })
                .collect();
            out.anchors
                .push((host.clone(), name.clone(), states.join(", ")));
        }
    }

    out.anchors.sort_by(|a, b| (&a.1, &a.0).cmp(&(&b.1, &b.0)));
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::{Event, FullBeat, PlayerState, Track};
    use crate::log::Log;

    fn now() -> Zoned {
        jiff::civil::date(2026, 10, 20)
            .at(12, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap()
    }

    fn playing(title: &str) -> PlayerState {
        PlayerState {
            player: "mpd".to_owned(),
            identity: None,
            status: "Playing".to_owned(),
            player_volume: Some(1.0),
            position_us: Some(0),
            track: Track {
                title: Some(title.to_owned()),
                url: Some(format!("/music/{title}.flac")),
                ..Track::default()
            },
        }
    }

    /// Writes heartbeats at `hours` o'clock on 2026-10-20.
    fn tree(hours: &[i8], title: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let first = jiff::civil::date(2026, 10, 20)
            .at(0, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &first).unwrap();
        for h in hours {
            let at = jiff::civil::date(2026, 10, 20)
                .at(*h, 0, 0, 0)
                .to_zoned(TimeZone::UTC)
                .unwrap();
            log.append(
                &Event::Heartbeat(Box::new(FullBeat {
                    streams: Vec::new(),
                    players: vec![playing(title)],
                    sink: None,
                    state: format!("fp-{title}"),
                    beats: 1,
                    since: String::new(),
                    every_s: None,
                })),
                &at,
            )
            .unwrap();
        }
        dir
    }

    /// A program that never reached the bus still has to reach the report.
    ///
    /// The log keeps players and streams apart because they are different
    /// evidence; a reader asking what was playing wants one answer, and
    /// gets it under one name with the program as the media. Two names
    /// would be two colours and two filter entries for every game and
    /// utility that ever made a sound.
    #[test]
    fn a_stream_reaches_the_report_as_a_generic_player() {
        let streams = vec![crate::event::Stream {
            app: "Mixxx".to_owned(),
            binary: Some("mixxx".to_owned()),
            pid: Some(4321),
            media: Some("main out".to_owned()),
            volume: Some(0.5),
            sounding: Some(true),
            serial: None,
        }];
        let merged = heard(&[], &streams, &Hearing::default()).0;
        assert_eq!(merged.len(), 1);
        assert_eq!(merged[0].player, GENERIC);
        assert_eq!(merged[0].track.title.as_deref(), Some("Mixxx"));
        assert_eq!(merged[0].track.album.as_deref(), Some("main out"));
        // The stream's own gain is in the log and stays out of the report:
        // the effective level is the sink's, and multiplying two stages is
        // the mistake this log has already paid for once.
        assert_eq!(merged[0].player_volume, None);
    }

    /// Players already on the bus are untouched, and the two kinds sit
    /// side by side rather than one replacing the other.
    #[test]
    fn a_stream_does_not_displace_a_player() {
        let streams = vec![crate::event::Stream {
            app: "Mixxx".to_owned(),
            binary: None,
            pid: None,
            media: None,
            volume: None,
            sounding: Some(true),
            serial: None,
        }];
        let player = PlayerState {
            player: "mpd".to_owned(),
            identity: None,
            status: "Playing".to_owned(),
            player_volume: None,
            position_us: None,
            track: Track::default(),
        };
        let merged = heard(std::slice::from_ref(&player), &streams, &Hearing::default()).0;
        assert_eq!(merged.len(), 2);
        assert_eq!(merged[0].player, "mpd");
        assert_eq!(merged[1].player, GENERIC);
        // Where the media says nothing the program's name is not repeated.
        assert_eq!(merged[1].track.album, None);
    }

    /// A program the reader asked not to hear is not in the report at all:
    /// not as a span, not in the state a window opens in, not in a level.
    ///
    /// A chat client held its audio device open for two days without
    /// playing anything, and each beat of those days recorded the stream
    /// as sounding. The name is what a person would write, not what the
    /// packaging made of the binary.
    #[test]
    fn an_ignored_program_is_not_heard() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(1, 0, 0)).unwrap();
        let open = |app: &str| crate::event::Stream {
            app: app.to_owned(),
            binary: Some(app.to_owned()),
            pid: Some(7),
            media: Some("Playback Stream".to_owned()),
            volume: None,
            sounding: Some(true),
            serial: None,
        };
        let mut at = clock(1, 0, 0);
        while at <= clock(1, 10, 0) {
            log.beat(
                Vec::new(),
                vec![open(".Telegram-wrapped"), open("mixxx")],
                None,
                "fp".to_owned(),
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
            at = at.checked_add(JiffSpan::new().seconds(20)).unwrap();
        }
        let report = |ignore: &[String]| {
            let window = parse_when("2026-10-20", &now()).unwrap();
            let hearing = Hearing {
                ignore: ignore.to_vec(),
                ..Hearing::default()
            };
            build(dir.path(), &["h".to_owned()], window, &hearing).unwrap()
        };
        let titles = |r: &Report| -> Vec<String> {
            r.spans.iter().filter_map(|s| s.title.clone()).collect()
        };

        assert_eq!(titles(&report(&[])), [".Telegram-wrapped", "mixxx"]);
        let quiet = report(&["telegram".to_owned()]);
        assert_eq!(titles(&quiet), ["mixxx"], "the other stream is still heard");
        assert_eq!(
            quiet.ignored,
            ["telegram"],
            "and the report can say what it left out"
        );
        // An empty name is no program, not every program.
        assert_eq!(titles(&report(&[String::new()])).len(), 2);
    }

    /// An open stream is not sound. A browser tab held one open from one in
    /// the morning to half past eleven, sending zeros, and the report drew
    /// ten hours of playback -- five of them in quiet hours.
    ///
    /// So a stream counts only where the daemon listened and heard it. One
    /// it heard nothing from is not playback, whatever the reader asks. One
    /// it never listened to -- every stream logged before it listened at
    /// all -- is left out unless asked for, and totalled, so the report can
    /// say what it left out rather than leave a silence where a program was.
    #[test]
    fn a_stream_counts_only_where_it_was_heard() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(1, 0, 0)).unwrap();
        let open = |app: &str, sounding| crate::event::Stream {
            app: app.to_owned(),
            binary: Some(app.to_lowercase()),
            pid: Some(7),
            media: None,
            volume: None,
            sounding,
            serial: None,
        };
        let mut at = clock(1, 0, 0);
        while at <= clock(1, 10, 0) {
            log.beat(
                Vec::new(),
                vec![
                    open("Mixxx", Some(true)),
                    open("Tab", Some(false)),
                    open("Zen", None),
                ],
                None,
                "fp".to_owned(),
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
            at = at.checked_add(JiffSpan::new().seconds(20)).unwrap();
        }
        let report = |unmeasured| {
            let window = parse_when("2026-10-20", &now()).unwrap();
            let hearing = Hearing {
                unmeasured,
                ..Hearing::default()
            };
            build(dir.path(), &["h".to_owned()], window, &hearing).unwrap()
        };
        let titles = |r: &Report| -> Vec<String> {
            r.spans.iter().filter_map(|s| s.title.clone()).collect()
        };

        let measured = report(false);
        assert_eq!(titles(&measured), ["Mixxx"]);
        assert_eq!(measured.unmeasured.len(), 1, "{:?}", measured.unmeasured);
        let (program, secs) = &measured.unmeasured[0];
        assert_eq!(program, "Zen");
        assert!((590..=630).contains(secs), "ten minutes open: {secs}s");

        let all = report(true);
        assert_eq!(titles(&all), ["Mixxx", "Zen"], "never the silent one");
        assert!(all.unmeasured.is_empty(), "nothing was left out");
    }

    /// A meter's reading is about the interval that ended at its beat, not
    /// the one that begins there. Read as the state going forward, a stream
    /// heard up to 20:00:20 and silent from then on was "playing" at
    /// 20:00:30 -- the one interval its meter said was silent.
    #[test]
    fn a_reading_speaks_for_the_interval_before_its_beat() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s: i8| {
            clock(20, 0, 0)
                .checked_add(JiffSpan::new().seconds(s as i64))
                .unwrap()
        };
        let (mut log, _) = Log::resume(dir.path(), "h", &at(0)).unwrap();
        let mixxx = |sounding| crate::event::Stream {
            app: "Mixxx".to_owned(),
            binary: Some("mixxx".to_owned()),
            pid: Some(7),
            media: None,
            volume: None,
            sounding,
            serial: None,
        };
        // First seen at 20:00:00, so not yet measured; heard over the
        // twenty seconds to 20:00:20; silent over each interval after.
        for (s, sounding) in [
            (0, None),
            (20, Some(true)),
            (40, Some(false)),
            (60, Some(false)),
        ] {
            let streams = vec![mixxx(sounding)];
            let state = fingerprint(&[], &streams, &None);
            log.beat(
                Vec::new(),
                streams,
                None,
                state,
                std::time::Duration::from_secs(20),
                &at(s),
            )
            .unwrap();
        }
        let instant = |spec: &str| {
            let window = parse_when(spec, &now()).unwrap();
            build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap()
        };
        let playing = |r: &Report| r.at_start[0].1.playing().len();

        assert_eq!(playing(&instant("2026-10-20T20:00:30")), 0, "silent");
        assert!(instant("2026-10-20T20:00:30").unmeasured.is_empty());
        // And the first interval, which its own beat could not measure, is
        // measured by the next one.
        assert_eq!(playing(&instant("2026-10-20T20:00:10")), 1, "heard");

        let window = parse_when("2026-10-20T20:00..2026-10-20T20:02", &now()).unwrap();
        let range = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        let spans: Vec<_> = range
            .spans
            .iter()
            .map(|s| (s.start.clone(), s.end.clone()))
            .collect();
        // Opened where the sound began. A span ends at the last sample it
        // is seen at, for a stream as for a track, so one interval of
        // sound is a span of one sample; what matters is that none reaches
        // into the silence after 20:00:20.
        assert_eq!(spans, [(at(0), at(0))], "where it sounded, and no further");
        assert!(range.unmeasured.is_empty(), "{:?}", range.unmeasured);
    }

    /// Inside a run of beats the reading is the run's own; it is only at
    /// the run's last beat that the next line has the say.
    #[test]
    fn a_moment_inside_a_run_takes_the_run_s_reading() {
        let dir = tempfile::tempdir().unwrap();
        let at = |s: i8| {
            clock(20, 0, 0)
                .checked_add(JiffSpan::new().seconds(s as i64))
                .unwrap()
        };
        let (mut log, _) = Log::resume(dir.path(), "h", &at(0)).unwrap();
        let mixxx = |sounding| crate::event::Stream {
            app: "Mixxx".to_owned(),
            binary: None,
            pid: Some(7),
            media: None,
            volume: None,
            sounding,
            serial: None,
        };
        // One line for 20:00:00 to 20:00:40, all heard; silent after.
        for (s, sounding) in [
            (0, Some(true)),
            (20, Some(true)),
            (40, Some(true)),
            (60, Some(false)),
        ] {
            let streams = vec![mixxx(sounding)];
            let state = fingerprint(&[], &streams, &None);
            log.beat(
                Vec::new(),
                streams,
                None,
                state,
                std::time::Duration::from_secs(20),
                &at(s),
            )
            .unwrap();
        }
        let window = parse_when("2026-10-20T20:00:30", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.playing().len(), 1);
        let window = parse_when("2026-10-20T20:00:50", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.playing().len(), 0, "the next line's");
    }

    /// Asked about a moment, a report that leaves an unmeasured stream out
    /// still says so. The omission was totalled in seconds, and a moment
    /// has none, so "nothing playing" came with no word of the stream.
    #[test]
    fn a_moment_says_what_it_left_out() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(20, 0, 0)).unwrap();
        let mut at = clock(20, 0, 0);
        while at <= clock(20, 2, 0) {
            log.beat(
                Vec::new(),
                vec![crate::event::Stream {
                    app: "Mixxx".to_owned(),
                    binary: None,
                    pid: Some(7),
                    media: None,
                    volume: None,
                    sounding: None,
                    serial: None,
                }],
                None,
                "fp".to_owned(),
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
            at = at.checked_add(JiffSpan::new().seconds(20)).unwrap();
        }
        let window = parse_when("2026-10-20T20:01:10", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert!(report.at_start[0].1.playing().is_empty());
        assert_eq!(report.unmeasured, [("Mixxx".to_owned(), 0)]);
    }

    /// A player and the process that makes its sound are not always one
    /// process, and a stream the bus could not tie to its player must not
    /// be heard as a second thing playing.
    #[test]
    fn a_stream_a_playing_player_accounts_for_is_not_heard_twice() {
        let stream = |app: &str, binary: &str| crate::event::Stream {
            app: app.to_owned(),
            binary: Some(binary.to_owned()),
            pid: Some(2217),
            media: None,
            volume: None,
            sounding: Some(true),
            serial: None,
        };
        let player = |name: &str, identity: &str, status: &str| PlayerState {
            player: name.to_owned(),
            identity: Some(identity.to_owned()),
            status: status.to_owned(),
            player_volume: None,
            position_us: None,
            track: Track::default(),
        };
        // mpd plays; mpdris2-rs is who the bus knows.
        let mpd = [stream("Music Player Daemon", "mpd")];
        let bridged = [player("mpd", "Music Player Daemon (mpdris2-rs)", "Playing")];
        assert_eq!(heard(&bridged, &mpd, &Hearing::default()).0.len(), 1);
        // SMPlayer is on the bus; the mpv it starts does the playing.
        let front = [player("smplayer", "SMPlayer", "Playing")];
        assert_eq!(
            heard(&front, &[stream("SMPlayer", "mpv")], &Hearing::default())
                .0
                .len(),
            1
        );

        // A player that says it is paused does not account for a stream
        // that is running: that is a sound nothing else on the page
        // explains, and it stays.
        let paused = [player("mpd", "Music Player Daemon (mpdris2-rs)", "Paused")];
        assert_eq!(heard(&paused, &mpd, &Hearing::default()).0.len(), 2);
        // And a player accounts only for its own.
        let other = [player("firefox.instance_1_181", "Mozilla zen", "Playing")];
        assert_eq!(heard(&other, &mpd, &Hearing::default()).0.len(), 2);
    }

    /// The open run's heartbeat is rewritten in place, so while a session
    /// is under way one line stands for every beat since it began and
    /// carries the time of the latest. A window ending inside that run used
    /// to stop at the stamp and throw the run away -- answering "nothing was
    /// playing" about a track that was, which is the one answer this log
    /// exists to get right.
    #[test]
    fn a_window_ending_inside_an_open_run_sees_it() {
        let dir = tempfile::tempdir().unwrap();
        let day = |h: i8, m: i8| {
            jiff::civil::date(2026, 10, 20)
                .at(h, m, 0, 0)
                .to_zoned(TimeZone::UTC)
                .unwrap()
        };
        let (mut log, _) = Log::resume(dir.path(), "h", &day(20, 0)).unwrap();
        // One line, stamped 21:00, standing for every minute since 20:00.
        log.append(
            &Event::Heartbeat(Box::new(FullBeat {
                streams: Vec::new(),
                players: vec![playing("Track")],
                sink: None,
                state: "fp".to_owned(),
                beats: 61,
                since: day(20, 0).timestamp().to_string(),
                every_s: None,
            })),
            &day(21, 0),
        )
        .unwrap();

        let window = parse_when("2026-10-20T20:30", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();

        assert_eq!(
            report.at_start[0].1.playing().len(),
            1,
            "the run covers 20:30, so something was playing then"
        );
        assert!(
            report.coverage[0].covers(&report.window.from),
            "and the logger was demonstrably running"
        );
    }

    /// One browser must not become one player per restart, and the name
    /// that survives is written the way the rest of the report is.
    #[test]
    fn a_player_is_a_program_not_a_process() {
        assert_eq!(player_name("firefox.instance_1_181"), "firefox");
        assert_eq!(player_name("chromium.instance12345"), "chromium");
        assert_eq!(player_name("mpd"), "mpd");
        assert_eq!(player_name(""), "");

        // A bus name in Pascal reads as a mistake beside `mpd` and `vlc`.
        assert_eq!(player_name("YoutubeMusic"), "youtube-music");
        assert_eq!(player_name("MellowPlayer"), "mellow-player");
        // A run of capitals is one word until it stops being one.
        assert_eq!(player_name("VLC"), "vlc");
        assert_eq!(player_name("SMPlayer"), "sm-player");
        // Underscores and spaces are the same join by another spelling,
        // and a name already in kebab-case is left alone.
        assert_eq!(player_name("Music_Player"), "music-player");
        assert_eq!(
            player_name("plasma-browser-integration"),
            "plasma-browser-integration"
        );
        // And the table has the last word, for the few it covers.
        assert_eq!(player_name("TelegramDesktop"), "telegram");
    }

    /// A Flatpak or GApplication player is on the bus by its reverse-DNS
    /// id, where the program is the last part, not the first: reports had
    /// players called `org`, `de`, `io`, `com` and `app`. And one program
    /// under both spellings is one player.
    #[test]
    fn a_reverse_dns_name_is_its_last_part() {
        assert_eq!(player_name("org.gnome.Showtime"), "showtime");
        assert_eq!(player_name("de.wagnermartin.Plattenalbum"), "plattenalbum");
        assert_eq!(player_name("io.bassi.Amberol"), "amberol");
        assert_eq!(player_name("io.github.htkhiem.Euphonica"), "euphonica");
        assert_eq!(player_name("app.rufin.rufin"), "rufin");
        assert_eq!(player_name("com.norifm.nori.instance1860493"), "nori");
        assert_eq!(player_name("nori.instance2329931"), "nori");
        assert_eq!(
            player_name("JellyfinDesktop.profile_f6406c7c59044a06b6e1fdbf0a03565c"),
            "jellyfin-desktop"
        );
        assert_eq!(player_name("smplayer.instance889024"), "smplayer");
    }

    /// The program a stream is matched to its player by is the same one
    /// the report names: matched by the first part, nori's own sound came
    /// out a second time as a generic stream beside it.
    #[test]
    fn a_reverse_dns_player_accounts_for_its_stream() {
        let nori = PlayerState {
            player: "com.norifm.nori.instance1860493".to_owned(),
            identity: None,
            status: "Playing".to_owned(),
            player_volume: None,
            position_us: None,
            track: Track::default(),
        };
        let stream = crate::event::Stream {
            app: "nori".to_owned(),
            binary: Some("nori".to_owned()),
            pid: Some(1),
            media: None,
            volume: None,
            sounding: Some(true),
            serial: None,
        };
        assert!(sound_of(&stream, &nori));
    }

    /// Silence in the log means silence in the room only while the daemon
    /// is running. A report that cannot tell the two apart invites exactly
    /// the inference this log exists to prevent, so the line between them
    /// is pinned here.
    #[test]
    fn a_day_with_no_beats_is_not_a_quiet_day() {
        // Six beats in the evening: the rest of the day is unrecorded.
        let dir = tree(&[18, 19, 20, 21, 22, 23], "Track");
        let window = parse_when("2026-10-20", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        let days = days(&report, &crate::quiet::QuietHours::default()).unwrap();

        assert_eq!(days.len(), 1);
        assert_eq!(days[0].recorded(), Recorded::Partial);
        // Seven records -- the chain opening at midnight and the six beats
        // -- each standing for the minute it samples. Nothing claims the
        // eighteen hours in between, which nobody was watching.
        assert_eq!(days[0].recorded_secs, 420);

        // Hours apart, so each beat stands alone rather than bridging.
        let apart = merge_beats(
            vec![now(), now().checked_add(JiffSpan::new().hours(5)).unwrap()],
            Some(20.0),
            &[],
        );
        assert_eq!(apart.len(), 2, "a five-hour silence is not coverage");

        // Within three beats of each other, so the daemon never stopped.
        let together = merge_beats(
            vec![
                now(),
                now().checked_add(JiffSpan::new().seconds(20)).unwrap(),
                now().checked_add(JiffSpan::new().seconds(40)).unwrap(),
            ],
            Some(20.0),
            &[],
        );
        assert_eq!(together.len(), 1);
        assert_eq!(
            together[0].1.timestamp().as_second() - together[0].0.timestamp().as_second(),
            60,
            "three beats twenty seconds apart cover a minute"
        );
    }

    /// The log writes RFC 3339 with an offset, which is a Timestamp; jiff's
    /// Zoned refuses it for want of an IANA annotation. Parsing it as Zoned
    /// made every record silently unreadable and every report empty, with no
    /// error anywhere — so this is the regression that matters most.
    #[test]
    fn records_with_offset_timestamps_are_read() {
        let dir = tree(&[21, 22, 23], "Track");
        let window = parse_when("2026-10-20", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();

        assert_eq!(report.unreadable, 0, "no record should be unreadable");
        assert!(!report.spans.is_empty(), "playback must be detected");
    }

    /// A moment on 2026-10-20.
    fn clock(h: i8, m: i8, s: i8) -> Zoned {
        jiff::civil::date(2026, 10, 20)
            .at(h, m, s, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap()
    }

    /// The daemon beating every twenty seconds from `from` until `until`,
    /// with `title` playing throughout, or nothing.
    fn beating(log: &mut Log, title: Option<&str>, from: Zoned, until: Zoned) {
        let mut at = from;
        while at <= until {
            log.beat(
                title.map(playing).into_iter().collect(),
                Vec::new(),
                None,
                format!("fp-{title:?}"),
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
            at = at.checked_add(JiffSpan::new().seconds(20)).unwrap();
        }
    }

    fn day_report(dir: &tempfile::TempDir) -> Report {
        let window = parse_when("2026-10-20", &now()).unwrap();
        build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap()
    }

    /// Windows are bounded on the clock. The day whose midnight Santiago
    /// skips ends where the next begins, not an hour into it; and "last
    /// night" is still 22:00 to 06:00, not 22 hours after a day that began
    /// at 01:00.
    #[test]
    fn a_window_ends_on_the_clock_across_a_skipped_midnight() {
        use jiff::civil::date;
        let tz = TimeZone::get("America/Santiago").unwrap();
        let now = date(2026, 9, 7).at(12, 0, 0, 0).to_zoned(tz).unwrap();
        let day = parse_when("2026-09-06", &now).unwrap();
        assert_eq!(day.from.datetime(), date(2026, 9, 6).at(1, 0, 0, 0));
        assert_eq!(day.to.datetime(), date(2026, 9, 7).at(0, 0, 0, 0));
        let range = parse_when("2026-09-01..2026-09-06", &now).unwrap();
        assert_eq!(range.to, day.to);
        let night = parse_when("last-night", &now).unwrap();
        assert_eq!(night.from.datetime(), date(2026, 9, 6).at(22, 0, 0, 0));
        assert_eq!(night.to.datetime(), date(2026, 9, 7).at(6, 0, 0, 0));
    }

    /// Six minutes just after midnight on September 7, the day after the
    /// one Santiago skipped midnight on, belong to the 7th alone.
    #[test]
    fn playback_and_levels_use_the_same_day_after_a_midnight_clock_change() {
        let tz = TimeZone::get("America/Santiago").unwrap();
        // Midnight was skipped on September 6. This track is entirely on September 7.
        let start = jiff::civil::date(2026, 9, 7)
            .at(0, 10, 0, 0)
            .to_zoned(tz)
            .unwrap();
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &start).unwrap();
        let sink = Some(Sink {
            name: "test".into(),
            description: None,
            device_api: None,
            channel_volumes: vec![0.75],
            route_volumes: None,
            volume_scale: "linear".into(),
            mute: false,
            bluetooth: None,
        });
        let players = vec![playing("Track")];
        let state = fingerprint(&players, &[], &sink);
        for n in 0..=18 {
            let at = start.checked_add(JiffSpan::new().seconds(n * 20)).unwrap();
            log.beat(
                players.clone(),
                vec![],
                sink.clone(),
                state.clone(),
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
        }
        drop(log);
        let window = parse_when("2026-09-06..2026-09-07", &start).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        let quiet = crate::quiet::QuietHours::parse(&["22:00-06:00".into()]).unwrap();
        let summaries = days(&report, &quiet).unwrap();
        let stats = |d: &DaySummary| (d.playing_secs, d.quiet_secs, d.peak, d.sustained);
        assert_eq!(stats(&summaries[1]), (360, 360, Some(0.75), Some(0.75)));
        assert_eq!(stats(&summaries[0]), (0, 0, None, None));
        assert_eq!(summaries[0].window_secs, 23 * 3600);
    }

    #[test]
    fn a_continuous_track_is_one_span() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(21, 0, 0)).unwrap();
        // Long enough to pass through the hourly end of a run, which is a
        // new line in the log and must not be a new stretch in the report.
        beating(&mut log, Some("Track"), clock(21, 0, 0), clock(23, 0, 0));
        let report = day_report(&dir);

        assert_eq!(report.spans.len(), 1);
        assert_eq!(report.spans[0].start, clock(21, 0, 0));
        assert_eq!(report.spans[0].end, clock(23, 0, 0));
    }

    /// A track seen before a silence and a line written after it are not
    /// one stretch of playing.
    ///
    /// The log was honest: a beat at 00:32 with the track playing, and
    /// nothing until the lid opened at 13:53. But the first line of the
    /// afternoon was the sink changing, which says nothing about players,
    /// so it was read against the state of the night before -- and the
    /// report showed thirteen hours of a record playing through quiet
    /// hours, peaking at the level of a speaker it was never played on.
    #[test]
    fn a_span_does_not_reach_across_a_silence() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(0, 20, 0)).unwrap();
        beating(&mut log, Some("Track"), clock(0, 20, 0), clock(0, 32, 40));
        // The machine sleeps, undeclared, as in every log older than the
        // declaration. Waking, the audio graph speaks first.
        let internal = Sink {
            name: "internal".to_owned(),
            description: None,
            device_api: None,
            channel_volumes: vec![0.42],
            route_volumes: None,
            volume_scale: "linear".to_owned(),
            mute: false,
            bluetooth: None,
        };
        log.append(
            &Event::SinkChanged(Box::new(crate::event::SinkChange {
                sink: internal,
                previous: None,
            })),
            &clock(13, 53, 58),
        )
        .unwrap();
        beating(&mut log, None, clock(13, 54, 0), clock(13, 56, 0));
        let report = day_report(&dir);

        assert_eq!(report.spans.len(), 1, "one stretch, and no echo at waking");
        assert_eq!(report.spans[0].start, clock(0, 20, 0));
        assert_eq!(
            report.spans[0].end,
            clock(0, 32, 40),
            "it ended where it was last seen"
        );
        assert!(
            report
                .levels
                .iter()
                .all(|(_, at, _)| *at <= clock(0, 32, 40)),
            "and the speaker of the afternoon is no level of the night's"
        );
        assert!(
            !report.coverage[0].covers(&clock(3, 0, 0)),
            "and the night is a gap in the record, not a quiet one"
        );
    }

    /// A run stamped hours after its samples could have ended has a hole in
    /// it, and only its two ends are known.
    ///
    /// Written by the daemon before it learned to end a run at a silence:
    /// a stream open at 05:14, the machine asleep from 05:38 to 13:21, the
    /// same stream still open at 13:23. One line, "79 samples since 05:14",
    /// which spread evenly is a sample every six minutes through a night
    /// nobody sampled. Those logs are stamped and cannot be rewritten, so
    /// the report has to read them for what they can still vouch for.
    #[test]
    fn a_run_with_a_hole_in_it_is_only_its_two_ends() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(4, 0, 0)).unwrap();
        let run = |beats: u32, since: Zoned| {
            Event::Heartbeat(Box::new(FullBeat {
                streams: Vec::new(),
                players: vec![playing("Track")],
                sink: None,
                state: "fp".to_owned(),
                beats,
                since: since.timestamp().to_string(),
                // As old logs are: the interval is not stated.
                every_s: None,
            }))
        };
        // Undisturbed runs, which are what say how often this host beats.
        log.append(&run(181, clock(4, 0, 0)), &clock(5, 0, 0))
            .unwrap();
        log.append(&run(43, clock(5, 0, 20)), &clock(5, 14, 20))
            .unwrap();
        // And the one the machine slept through.
        log.append(&run(79, clock(5, 14, 40)), &clock(13, 23, 40))
            .unwrap();
        let report = day_report(&dir);

        assert_eq!(
            report.coverage[0].gap, 60,
            "one stretched run must not stretch the tolerance for all"
        );
        assert!(report.coverage[0].covers(&clock(5, 10, 0)));
        assert!(!report.coverage[0].covers(&clock(9, 0, 0)));
        assert!(
            !report
                .spans
                .iter()
                .any(|s| s.start < clock(9, 0, 0) && s.end > clock(9, 0, 0)),
            "nothing is reported as playing where nothing was sampled"
        );
        let night = &report.spans[0];
        assert_eq!(night.start, clock(4, 0, 0));
        assert_eq!(night.end, clock(5, 14, 40), "up to the run's first sample");
    }

    /// A sleep the log declares is spoken for, and nothing plays in it.
    #[test]
    fn a_declared_sleep_is_silence_not_a_gap() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(0, 20, 0)).unwrap();
        beating(&mut log, Some("Track"), clock(0, 20, 0), clock(0, 32, 40));
        log.append(&Event::Suspend, &clock(0, 32, 56)).unwrap();
        // Thirteen hours twenty-one, less the seconds it took to go under.
        log.append(&Event::Resume { asleep_s: 48_060 }, &clock(13, 53, 58))
            .unwrap();
        // Still playing on waking, which the sample after the line says --
        // not the state from before it.
        beating(
            &mut log,
            Some("Track"),
            clock(13, 53, 58),
            clock(13, 56, 58),
        );
        let report = day_report(&dir);

        assert_eq!(report.spans.len(), 2, "playing, asleep, playing again");
        assert_eq!(
            report.spans[0].end,
            clock(0, 32, 56),
            "the first runs up to the line that announced the sleep"
        );
        assert_eq!(report.spans[1].start, clock(13, 53, 58));
        assert_eq!(report.standing("h", &clock(3, 0, 0)), Standing::Asleep);
        assert_eq!(report.standing("h", &clock(0, 25, 0)), Standing::Running);
        // From the first beat to a beat's length past the last, with no
        // hole where the sleep was -- but for the two seconds between
        // the kernel waking and the daemon saying so, which belong to
        // neither.
        let coverage = &report.coverage[0];
        assert_eq!(
            coverage.secs(&clock(0, 0, 0), &clock(23, 59, 59)),
            (13 * 60 + 37) * 60 + 18 - 2
        );
        assert_eq!(
            coverage.asleep_secs(&clock(0, 0, 0), &clock(23, 59, 59)),
            48_060
        );
    }

    /// What was playing at an instant is what the log says up to that
    /// instant, and nothing after it.
    ///
    /// The line after the instant is read on purpose, because it may be a
    /// run that was already under way. It was then applied whatever it
    /// was, and the question this log exists to answer was being answered
    /// from a moment later than the one asked about: by seconds, where a
    /// track started just after, and by a night where the machine slept.
    #[test]
    fn an_instant_is_answered_from_before_it() {
        let at = |when: &str| {
            let window = parse_when(when, &now()).unwrap();
            move |dir: &tempfile::TempDir| {
                build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap()
            }
        };
        let speaker = |name: &str| Sink {
            name: name.to_owned(),
            description: None,
            device_api: None,
            channel_volumes: vec![0.4],
            route_volumes: None,
            volume_scale: "linear".to_owned(),
            mute: false,
            bluetooth: None,
        };

        // Idle, and a track starts two seconds after the instant.
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(0, 20, 0)).unwrap();
        beating(&mut log, None, clock(0, 20, 0), clock(0, 22, 40));
        log.append(
            &Event::Playback(Box::new(Playing {
                state: playing("Track"),
                sink: None,
            })),
            &clock(0, 22, 56),
        )
        .unwrap();
        let report = at("2026-10-20T00:22:54")(&dir);
        assert!(
            report.at_start[0].1.playing().is_empty(),
            "nothing had started yet"
        );

        // Playing, and the next line is the sink changing on waking the
        // following afternoon.
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(0, 20, 0)).unwrap();
        beating(&mut log, Some("Track"), clock(0, 20, 0), clock(0, 32, 40));
        log.append(
            &Event::SinkChanged(Box::new(crate::event::SinkChange {
                sink: speaker("afternoon"),
                previous: None,
            })),
            &clock(13, 53, 58),
        )
        .unwrap();
        let report = at("2026-10-20T00:32:50")(&dir);
        assert_eq!(report.standing("h", &clock(0, 32, 50)), Standing::Running);
        assert_eq!(
            report.at_start[0].1.playing().len(),
            1,
            "the track was still playing"
        );
        assert!(
            report.at_start[0].1.sink.is_none(),
            "and not through a device it met thirteen hours later"
        );

        // A run under way at the instant is stamped after it, and still
        // counts: that is the line the reading past the end is for.
        let report = at("2026-10-20T00:25:00")(&dir);
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// A sleep is laid after the line that announced it, however late the
    /// line that reports it.
    ///
    /// The first real one: the lid closed at 17:48:18 and opened five
    /// seconds later, and nothing was playing, so nothing stirred the
    /// daemon until its next beat, at 17:48:31. Counted back from that
    /// line, the kernel's three seconds of sleep fell at 17:48:28 -- ten
    /// seconds after the lid had opened.
    #[test]
    fn a_sleep_begins_where_it_was_announced() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(17, 40, 0)).unwrap();
        beating(&mut log, None, clock(17, 40, 0), clock(17, 48, 0));
        log.append(&Event::Suspend, &clock(17, 48, 18)).unwrap();
        log.append(&Event::Resume { asleep_s: 3 }, &clock(17, 48, 31))
            .unwrap();
        beating(&mut log, None, clock(17, 48, 31), clock(17, 50, 31));
        let report = day_report(&dir);

        assert_eq!(report.standing("h", &clock(17, 48, 20)), Standing::Asleep);
        assert_ne!(report.standing("h", &clock(17, 48, 29)), Standing::Asleep);
        assert_eq!(
            report.coverage[0].asleep,
            vec![(clock(17, 48, 18), clock(17, 48, 21))]
        );
    }

    /// A title falling back to the filename has to read as a name.
    ///
    /// VLC sends no `xesam:title` at all, only a percent-encoded
    /// `xesam:url`, so the media column of a report meant for somebody
    /// else read `Fiori%20Strappati%20-%20Andrea%20Burelli%20%5B...%5D`.
    #[test]
    fn a_title_taken_from_a_url_reads_as_a_name() {
        let from = |title: Option<&str>, url: Option<&str>| {
            Span {
                start: now(),
                end: now(),
                host: "h".to_owned(),
                player: "vlc".to_owned(),
                title: title.map(str::to_owned),
                artist: Vec::new(),
                url: url.map(str::to_owned),
                sink: None,
                sink_label: None,
                levels: None,
                sustained: None,
                key: String::new(),
                samples: Vec::new(),
            }
            .label()
        };

        assert_eq!(
            from(
                None,
                Some("file:///home/r/Fiori%20Strappati%20-%20A%20B%20%5BuhAOl%5D.mkv")
            ),
            "Fiori Strappati - A B [uhAOl].mkv"
        );
        // An http url is encoded the same way and decodes the same way.
        assert_eq!(
            from(None, Some("https://x.test/a%2Fb%20c.mp3")),
            "a/b c.mp3"
        );

        // mpd's url is a bare relative path, never encoded. A file whose
        // name really does contain a percent sign and two hex digits must
        // not be renamed by a decoder run over it.
        assert_eq!(
            from(None, Some("aleph/discos/Soul 100%20 Best.mp3")),
            "Soul 100%20 Best.mp3"
        );

        // A player that sends a title is not second-guessed.
        assert_eq!(
            from(Some("Calm Of Cast"), Some("file:///a%20b.mp3")),
            "Calm Of Cast"
        );
        assert_eq!(from(None, None), "(untitled)");
    }

    /// A stretch continues exactly while the whole track identity is
    /// unchanged -- which is only one rule, so it has to be read the same
    /// way opening a span and continuing one.
    ///
    /// Reading it two ways is what a private browsing window exposed.
    /// Firefox sends no `url`, one `trackid` for every track it will ever
    /// play, and -- with the page private -- the constant title "Zen is
    /// playing media". Opening a span on the trackid and continuing it on
    /// the title meant nothing ever matched: two minutes of playing came
    /// out as thirteen rows of 0s. Keying on the trackid alone would have
    /// fixed those rows by folding a whole evening of browsing into one.
    #[test]
    fn a_track_identified_without_a_url_is_still_one_span() {
        let track = |title: &str| PlayerState {
            player: "firefox.instance_1_476".to_owned(),
            identity: Some("Mozilla zen".to_owned()),
            status: "Playing".to_owned(),
            player_volume: Some(1.0),
            position_us: Some(0),
            track: Track {
                title: Some(title.to_owned()),
                trackid: Some("/org/mpris/MediaPlayer2/firefox".to_owned()),
                ..Track::default()
            },
        };
        let at = |min: i64| now().checked_add(JiffSpan::new().minutes(min)).unwrap();
        let snapshot = |p: PlayerState| Snapshot {
            players: vec![p],
            ..Snapshot::default()
        };

        let held: Vec<_> = (0..4)
            .map(|i| (at(i), snapshot(track("Zen is playing media"))))
            .collect();
        let spans = spans_from(&held, "h", 180);
        assert_eq!(spans.len(), 1, "one stretch, not one span per sample");
        assert_eq!(spans[0].start, at(0));
        assert_eq!(spans[0].end, at(3));

        // The same trackid over a title that changed is two tracks, which
        // is what keying on the trackid alone would have lost.
        let changed = vec![
            (at(0), snapshot(track("A Hymn For The Haunted"))),
            (at(1), snapshot(track("Neon Dreams"))),
        ];
        assert_eq!(spans_from(&changed, "h", 180).len(), 2);
    }

    /// The opening state must come from before the window, not from the
    /// window's own first event. Taking it from after made a day report
    /// claim, at 00:00, a state that only became true that afternoon.
    #[test]
    fn opening_state_precedes_the_window() {
        let dir = tree(&[9, 15, 20], "Track");
        let window = parse_when("2026-10-20T16:00", &now()).unwrap();
        let instant = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        // An instant sees everything up to and including itself.
        assert!(instant.at_start[0].1.as_of.is_some());

        let window = parse_when("2026-10-20", &now()).unwrap();
        let day = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        // Nothing precedes the day, so the opening state is empty rather
        // than borrowed from 09:00.
        assert!(
            day.at_start[0].1.players.is_empty(),
            "opening state must not be taken from inside the window"
        );
    }

    /// A collapsed heartbeat stands for a run of samples. Reading it as a
    /// single point left the minutes it covered with no sample at all, which
    /// showed up as holes in the gain profile and skewed the level
    /// statistics toward whatever happened to be changing.
    #[test]
    fn a_collapsed_beat_expands_to_its_samples() {
        let one = Record {
            v: 1,
            ts: "2026-10-20T15:55:00.000+02:00".to_owned(),
            ts_utc: "2026-10-20T13:55:00.000Z".to_owned(),
            host: "h".to_owned(),
            kind: "heartbeat".to_owned(),
            data: serde_json::json!({ "beats": 3, "since": "2026-10-20T15:45:00.000+02:00" }),
            prev: String::new(),
        };
        let at: Zoned = "2026-10-20T15:55:00.000+02:00"
            .parse::<Timestamp>()
            .unwrap()
            .to_zoned(TimeZone::UTC);

        let times = sample_times(&one, &at, &TimeZone::UTC, None);
        assert_eq!(times.len(), 3, "three samples, not one point");
        assert_eq!(times[0].minute(), 45);
        assert_eq!(times[2].minute(), 55);

        // A line that stands for one sample stays one sample.
        let mut plain = one.clone();
        plain.data = serde_json::json!({ "beats": 1 });
        assert_eq!(sample_times(&plain, &at, &TimeZone::UTC, None).len(), 1);

        // So does anything that is not a heartbeat.
        let mut other = one.clone();
        other.kind = "playback".to_owned();
        assert_eq!(sample_times(&other, &at, &TimeZone::UTC, None).len(), 1);
    }

    /// The log of a daemon that crashed after its 20:10 beat, started again
    /// at 20:10:30 and waited ninety seconds for its clock, written as the
    /// daemon writes it: `daemon_start`, then `clock_wait`, both at 20:12.
    /// "Track" plays up to the crash; `after` is what plays once it is back.
    fn a_wait(after: Option<&str>) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let t = clock;
        let beat = |log: &mut Log, title: Option<&str>, at: &Zoned| {
            log.append(
                &Event::Heartbeat(Box::new(FullBeat {
                    streams: Vec::new(),
                    players: title.map(playing).into_iter().collect(),
                    sink: None,
                    state: format!("fp-{title:?}"),
                    beats: 1,
                    since: String::new(),
                    every_s: None,
                })),
                at,
            )
            .unwrap();
        };
        let (mut log, _) = Log::resume(dir.path(), "h", &t(20, 0, 0)).unwrap();
        for m in 0..=10 {
            beat(&mut log, Some("Track"), &t(20, m, 0));
        }
        log.append(
            &Event::DaemonStart {
                version: "test".to_owned(),
            },
            &t(20, 12, 0),
        )
        .unwrap();
        log.append(
            &Event::ClockWait {
                read: "2025-01-01T00:00:00.000Z".to_owned(),
                last_record: "2026-10-20T20:10:00.000Z".to_owned(),
                waited_s: 90,
                ended: crate::event::ClockWaitEnd::Synchronized,
            },
            &t(20, 12, 0),
        )
        .unwrap();
        for m in 12..=20 {
            beat(&mut log, after, &t(20, m, 0));
        }
        dir
    }

    /// A daemon that held off for its clock recorded nothing while it waited,
    /// and that has to show. Coverage bridged the wait as if it had, since
    /// beats a couple of minutes apart are one unbroken stretch; the beat
    /// before it went on claiming its whole interval into the wait; and the
    /// `daemon_start` written just before the `clock_wait` carried the track
    /// of before the crash on to the end of the wait.
    #[test]
    fn a_clock_wait_is_a_gap_in_the_record() {
        let t = clock;
        let dir = a_wait(Some("Track"));
        let window = parse_when("2026-10-20", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        let coverage = &report.coverage[0];
        assert!(!coverage.covers(&t(20, 11, 30)), "the wait is unrecorded");
        assert!(!coverage.covers(&t(20, 10, 45)), "all of it");
        assert!(
            coverage.covers(&t(20, 10, 15)),
            "the beat before still counts"
        );
        assert!(coverage.covers(&t(20, 15, 0)), "and recording resumes");
        let before: Vec<_> = report
            .spans
            .iter()
            .filter(|s| s.start < t(20, 12, 0))
            .collect();
        assert!(
            before.iter().all(|s| s.end <= t(20, 10, 0)),
            "the track is last known playing at 20:10: {:?}",
            before.iter().map(|s| s.end.to_string()).collect::<Vec<_>>()
        );
    }

    /// Asked about a moment inside the wait, the log knows nothing. It
    /// answered with the track of before the crash, and "the logger was
    /// running", because an instant stops reading at the first line after
    /// it -- the `daemon_start` -- and never reached the `clock_wait` that
    /// says the moment went unrecorded.
    #[test]
    fn an_instant_inside_a_clock_wait_is_unrecorded() {
        let dir = a_wait(Some("Track"));
        let hosts = ["h".to_owned()];
        let inside = parse_when("2026-10-20T20:10:45", &now()).unwrap();
        let report = build(dir.path(), &hosts, inside, &Hearing::default()).unwrap();
        assert_eq!(
            report.standing("h", &clock(20, 10, 45)),
            Standing::Unrecorded
        );
        let before = parse_when("2026-10-20T20:10:15", &now()).unwrap();
        let report = build(dir.path(), &hosts, before, &Hearing::default()).unwrap();
        assert_eq!(report.standing("h", &clock(20, 10, 15)), Standing::Running);
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// A window that closes inside the wait sees no line after it in the
    /// window, and the beat before the wait went on claiming its interval:
    /// the wait was cut from it only when a later beat was read.
    #[test]
    fn a_window_ending_inside_a_clock_wait_does_not_count_it() {
        let dir = a_wait(Some("Track"));
        let window = parse_when("2026-10-20T20:00..2026-10-20T20:11", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        let coverage = &report.coverage[0];
        assert!(!coverage.covers(&clock(20, 10, 45)));
        assert!(coverage.covers(&clock(20, 10, 15)));
        assert!(
            coverage.secs(&clock(20, 0, 0), &clock(20, 11, 0)) <= 630,
            "recorded until the wait began at 20:10:30"
        );
    }

    /// A window that opens at the restart opens on what the restarted daemon
    /// saw, not on the track of before the crash: the opening state was
    /// taken before the wait cleared it, and the report said "mpd playing"
    /// at 20:12 above "nothing played in this window".
    #[test]
    fn a_window_opening_at_a_restart_does_not_inherit_the_crash() {
        let dir = a_wait(None);
        let window = parse_when("2026-10-20T20:12..2026-10-20T20:20", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert!(report.spans.is_empty(), "nothing played after the restart");
        assert!(
            report.at_start[0].1.playing().is_empty(),
            "so nothing was playing as the window opened"
        );
        // Opened before the wait began, it still opens on the track.
        let window = parse_when("2026-10-20T20:10:15..2026-10-20T20:20", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// A wait that began before midnight is written after it, in tomorrow's
    /// file, and a report on today has to read that far to know that the
    /// end of today went unrecorded.
    #[test]
    fn a_wait_ending_tomorrow_leaves_the_end_of_today_unrecorded() {
        let dir = tempfile::tempdir().unwrap();
        let last = clock(23, 59, 40);
        let restart = clock(0, 1, 20)
            .checked_add(JiffSpan::new().days(1))
            .unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &last).unwrap();
        beating(&mut log, Some("Track"), clock(23, 58, 0), last);
        drop(log);
        let (mut log, _) = Log::resume(dir.path(), "h", &restart).unwrap();
        log.append(
            &Event::DaemonStart {
                version: "test".into(),
            },
            &restart,
        )
        .unwrap();
        log.append(
            &Event::ClockWait {
                read: "2025-01-01T00:00:00Z".into(),
                last_record: "2026-10-20T23:59:40Z".into(),
                waited_s: 90,
                ended: crate::event::ClockWaitEnd::ClockPassed,
            },
            &restart,
        )
        .unwrap();
        drop(log);
        let hosts = ["h".to_owned()];
        for when in [
            "2026-10-20",
            "2026-10-20T23:59:55",
            "2026-10-20..2026-10-21",
        ] {
            let report = build(
                dir.path(),
                &hosts,
                parse_when(when, &now()).unwrap(),
                &Hearing::default(),
            )
            .unwrap();
            assert_eq!(
                report.standing("h", &clock(23, 59, 55)),
                Standing::Unrecorded,
                "{when}"
            );
        }
    }

    /// The clock was reset on restart, then corrected at 22:00. The
    /// preceding day's file ends with a rollover dated today at 22:00.
    /// The 20:00 observation in today's file is still in the window.
    #[test]
    fn a_late_rollover_in_yesterdays_file_does_not_hide_todays_playback() {
        let dir = tree(&[20], "Track");
        let wrong = clock(1, 0, 0).checked_sub(JiffSpan::new().days(1)).unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &wrong).unwrap();
        log.append(
            &Event::DaemonStart {
                version: "test".into(),
            },
            &wrong,
        )
        .unwrap();
        beating(&mut log, None, clock(22, 0, 0), clock(22, 1, 0));
        drop(log);
        assert!(crate::log::verify(&dir.path().join("h")).unwrap().ok());
        let report = build(
            dir.path(),
            &["h".to_owned()],
            parse_when("2026-10-20T20:00:00", &now()).unwrap(),
            &Hearing::default(),
        )
        .unwrap();
        assert_eq!(report.standing("h", &clock(20, 0, 0)), Standing::Running);
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// The same with a beat before the one asked about. The reading stopped
    /// at the first heartbeat after any line stamped past the window, so the
    /// late line in yesterday's file stopped it at 19:00.
    #[test]
    fn a_late_rollover_does_not_hide_the_second_heartbeat() {
        let dir = tree(&[19, 20], "Track");
        let wrong = clock(1, 0, 0).checked_sub(JiffSpan::new().days(1)).unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &wrong).unwrap();
        log.append(
            &Event::DaemonStart {
                version: "test".into(),
            },
            &wrong,
        )
        .unwrap();
        beating(&mut log, None, clock(22, 0, 0), clock(22, 1, 0));
        drop(log);
        assert!(crate::log::verify(&dir.path().join("h")).unwrap().ok());
        let window = parse_when("2026-10-20T20:00:00", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.standing("h", &clock(20, 0, 0)), Standing::Running);
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// The wait begins at 20:10:30, and so does the time with no record: a
    /// stretch of running does not hold the moment it ends.
    #[test]
    fn the_instant_a_clock_wait_begins_is_unrecorded() {
        let dir = a_wait(None);
        let report = build(
            dir.path(),
            &["h".to_owned()],
            parse_when("2026-10-20T20:10:30", &now()).unwrap(),
            &Hearing::default(),
        )
        .unwrap();
        assert_eq!(
            report.standing("h", &clock(20, 10, 30)),
            Standing::Unrecorded
        );
    }

    fn stream_readings(readings: &[Option<bool>]) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(20, 0, 0)).unwrap();
        for (i, &sounding) in readings.iter().enumerate() {
            let at = clock(20, 0, 0)
                .checked_add(JiffSpan::new().seconds(20 * i as i64))
                .unwrap();
            let streams = vec![crate::event::Stream {
                app: "Mixxx".into(),
                binary: Some("mixxx".into()),
                pid: Some(7),
                media: None,
                volume: None,
                sounding,
                serial: None,
            }];
            let state = fingerprint(&[], &streams, &None);
            log.beat(
                Vec::new(),
                streams,
                None,
                state,
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn an_instant_discloses_an_unmeasured_stream() {
        let dir = stream_readings(&[None, None, None, None]);
        let window = parse_when("2026-10-20T20:00:30", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.unmeasured.len(), 1);
        assert!(
            report.unmeasured.iter().any(|(app, _)| app == "Mixxx"),
            "the omission should be visible in the report"
        );
    }

    #[test]
    fn a_positive_peak_does_not_claim_the_following_silent_interval() {
        // At :20 sound was heard since :00. At :40 the meter confirms
        // there was no sound between :20 and :40.
        let dir = stream_readings(&[None, Some(true), Some(false)]);
        let window = parse_when("2026-10-20T20:00:30", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.standing("h", &clock(20, 0, 30)), Standing::Running);
        assert!(
            report.at_start[0].1.playing().is_empty(),
            "the meter confirmed silence at :30"
        );
    }

    #[test]
    fn a_silent_tab_does_not_hide_a_second_sounding_tab() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(20, 0, 0)).unwrap();
        let tab = |media: &str, sounding| crate::event::Stream {
            app: "Browser".into(),
            binary: Some("browser".into()),
            pid: Some(7),
            media: Some(media.into()),
            volume: None,
            sounding,
            serial: None,
        };
        for s in [0, 20, 40] {
            let streams = vec![
                tab("silent tab", (s > 0).then_some(false)),
                tab("call", (s > 0).then_some(true)),
            ];
            let state = fingerprint(&[], &streams, &None);
            log.beat(
                Vec::new(),
                streams,
                None,
                state,
                std::time::Duration::from_secs(20),
                &clock(20, 0, s),
            )
            .unwrap();
        }
        drop(log);
        let window = parse_when("2026-10-20T20:00:10", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// A call in a tab: two streams from one process with one title, one
    /// sounding and one not. Nothing but the serial tells them
    /// apart, and taken in order they would trade readings -- the call
    /// opened first, and is first at :00 but second at :20.
    #[test]
    fn two_alike_streams_are_told_apart_by_serial() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(20, 0, 0)).unwrap();
        let tab = |serial, sounding| crate::event::Stream {
            app: "Zen".into(),
            binary: Some("zen".into()),
            pid: Some(7),
            media: Some("Meet - abc".into()),
            volume: None,
            sounding,
            serial: Some(serial),
        };
        let beats = [
            (0, vec![tab(9, None)]),
            (20, vec![tab(4, None), tab(9, Some(true))]),
            (40, vec![tab(4, Some(false)), tab(9, Some(true))]),
        ];
        for (s, streams) in beats {
            let state = fingerprint(&[], &streams, &None);
            log.beat(
                Vec::new(),
                streams,
                None,
                state,
                std::time::Duration::from_secs(20),
                &clock(20, 0, s),
            )
            .unwrap();
        }
        drop(log);
        let window = parse_when("2026-10-20T20:00:10", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.playing().len(), 1, "the call");
        let window = parse_when("2026-10-20T20:00:30", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert_eq!(report.at_start[0].1.playing().len(), 1, "and only the call");
    }

    #[test]
    fn a_failed_meter_reading_does_not_repeat_an_earlier_peak() {
        let dir = stream_readings(&[None, Some(true), None, Some(false)]);
        let window = parse_when("2026-10-20T20:00:30", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], window, &Hearing::default()).unwrap();
        assert!(report.at_start[0].1.playing().is_empty());
        assert_eq!(report.unmeasured, [("Mixxx".to_owned(), 0)]);
    }

    /// Mixxx's stream is reopened at 20:01 as it was, under a new serial,
    /// after a beat whose meter failed. Had the two beats made one run, its
    /// line -- rewritten with the latest -- would carry only the new serial,
    /// the beat at 20:00:20 would find nothing to pair with, and its own
    /// reading would fill the unmeasured interval after it. What a report
    /// says about 20:00:30 must not change because of what happened later.
    #[test]
    fn reopening_a_stream_does_not_change_an_earlier_failed_reading() {
        let dir = tempfile::tempdir().unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &clock(20, 0, 0)).unwrap();
        let check = || {
            let when = parse_when("2026-10-20T20:00:30", &now()).unwrap();
            let report = build(dir.path(), &["h".to_owned()], when, &Hearing::default()).unwrap();
            assert!(report.at_start[0].1.playing().is_empty());
            assert_eq!(report.unmeasured, [("Mixxx".to_owned(), 0)]);
        };
        for (at, serial, sounding) in [
            (clock(20, 0, 0), 9, None),
            (clock(20, 0, 20), 9, Some(true)),
            (clock(20, 0, 40), 9, None), // graph sample failed
            (clock(20, 1, 0), 10, None), // first beat of the replacement
        ] {
            let streams = vec![crate::event::Stream {
                app: "Mixxx".into(),
                binary: Some("mixxx".into()),
                pid: Some(7),
                media: None,
                volume: None,
                sounding,
                serial: Some(serial),
            }];
            let state = fingerprint(&[], &streams, &None);
            log.beat(
                Vec::new(),
                streams,
                None,
                state,
                std::time::Duration::from_secs(20),
                &at,
            )
            .unwrap();
            if at == clock(20, 0, 40) {
                check();
            }
        }
        drop(log);
        check();
    }

    /// A beat at 22:00, then a restart at 20:00 under a corrected clock, all
    /// in one day's file. The 22:00 line is stamped past an instant asked
    /// about at 20:00:20, but every line that answers it comes after.
    #[test]
    fn a_clock_correction_within_the_day_does_not_hide_later_records() {
        let dir = tempfile::tempdir().unwrap();
        let wrong = clock(22, 0, 0);
        let (mut log, _) = Log::resume(dir.path(), "h", &wrong).unwrap();
        beating(&mut log, None, wrong.clone(), wrong);
        drop(log);
        let restart = clock(20, 0, 0);
        let (mut log, _) = Log::resume(dir.path(), "h", &restart).unwrap();
        log.append(
            &Event::DaemonStart {
                version: "test".into(),
            },
            &restart,
        )
        .unwrap();
        log.append(
            &Event::ClockWait {
                read: "2026-10-20T20:00:00Z".into(),
                last_record: "2026-10-20T22:00:00Z".into(),
                waited_s: 0,
                ended: crate::event::ClockWaitEnd::Synchronized,
            },
            &restart,
        )
        .unwrap();
        beating(&mut log, Some("Track"), restart, clock(20, 1, 0));
        drop(log);
        assert!(crate::log::verify(&dir.path().join("h")).unwrap().ok());
        let when = parse_when("2026-10-20T20:00:20", &now()).unwrap();
        let report = build(dir.path(), &["h".to_owned()], when, &Hearing::default()).unwrap();
        assert_eq!(report.standing("h", &clock(20, 0, 20)), Standing::Running);
        assert_eq!(report.at_start[0].1.playing().len(), 1);
    }

    /// A window too long to draw is refused, never drawn in part: the part
    /// that got cut was once the only part with anything in it.
    #[test]
    fn a_window_too_long_to_draw_is_refused() {
        let dir = tree(&[20], "Track");
        let hosts = ["h".to_owned()];
        let long = parse_when("1970-01-01..2026-10-20", &now()).unwrap();
        assert!(build(dir.path(), &hosts, long, &Hearing::default()).is_err());

        let ten_years = parse_when("2016-11-01..2026-10-20", &now()).unwrap();
        let report = build(dir.path(), &hosts, ten_years, &Hearing::default()).unwrap();
        assert_eq!(report.spans.len(), 1, "a long window still sees its end");
    }

    /// A month is its whole span, and a month at the end of a range
    /// includes all of it rather than stopping on the first.
    #[test]
    fn a_month_is_a_window() {
        let n = now();
        let october = parse_when("2026-10", &n).unwrap();
        assert_eq!(october.label, "October 2026");
        assert_eq!(october.from.date().to_string(), "2026-10-01");
        assert_eq!(october.to.date().to_string(), "2026-11-01");
        assert!(!october.instant);

        let span = parse_when("2026-08..2026-09", &n).unwrap();
        assert_eq!(span.from.date().to_string(), "2026-08-01");
        assert_eq!(span.to.date().to_string(), "2026-10-01");

        // A month start with a date end still works.
        let mixed = parse_when("2026-09..2026-10-05", &n).unwrap();
        assert_eq!(mixed.from.date().to_string(), "2026-09-01");
        assert_eq!(mixed.to.date().to_string(), "2026-10-06");

        // Not every seven characters is a month.
        assert!(parse_when("20xx-10", &n).is_err());
    }

    #[test]
    fn window_forms_parse() {
        let n = now();
        assert!(!parse_when("2026-10-20", &n).unwrap().instant);
        assert!(parse_when("2026-10-20T23:14", &n).unwrap().instant);
        let range = parse_when("2026-10-01..2026-10-31", &n).unwrap();
        assert_eq!(range.from.date().day(), 1);
        // A bare end date means the whole of that day, not its midnight.
        assert_eq!(range.to.date().day(), 1);
        assert_eq!(range.to.date().month(), 11);
        assert!(parse_when("yesterday", &n).is_ok());
        assert!(parse_when("last-night", &n).is_ok());
        assert!(parse_when("not-a-date", &n).is_err());
    }
}

#[cfg(test)]
mod sustained_tests {
    use super::*;

    /// Three beats at the twenty-second interval the daemon keeps.
    const GAP: i64 = 60;

    /// The tests count in seconds; the series is kept in milliseconds.
    fn ms(levels: &[(i64, f64)]) -> Vec<(i64, f64)> {
        levels.iter().map(|(at, v)| (at * 1000, *v)).collect()
    }

    /// The whole point: a brief spike must not move the figure a calendar
    /// shows, while a level actually held must.
    #[test]
    fn a_brief_spike_cannot_raise_the_sustained_maximum() {
        // Ten minutes at 0.3, with one sample at 0.9 in the middle.
        let mut levels: Vec<(i64, f64)> = (0..=60).map(|i| (i * 10, 0.3)).collect();
        levels[30].1 = 0.9;
        assert_eq!(sustained_max(&ms(&levels), GAP), Some(0.3));
    }

    #[test]
    fn a_level_actually_held_does_raise_it() {
        // Five minutes at 0.3, then ten at 0.6.
        let mut levels: Vec<(i64, f64)> = (0..=30).map(|i| (i * 10, 0.3)).collect();
        levels.extend((31..=90).map(|i| (i * 10, 0.6)));
        assert_eq!(sustained_max(&ms(&levels), GAP), Some(0.6));
    }

    #[test]
    fn too_short_to_sustain_yields_nothing() {
        // Two minutes of playback never completes a five-minute window.
        let levels: Vec<(i64, f64)> = (0..=12).map(|i| (i * 10, 0.5)).collect();
        assert_eq!(sustained_max(&ms(&levels), GAP), None);
    }

    /// Silence is not a level being held. Two bursts either side of an
    /// evening once reported a sustained maximum of the louder, which is
    /// the one claim this figure exists to refuse -- it says *held*, and
    /// nothing was held across three hours of nothing.
    #[test]
    fn a_gap_is_not_bridged() {
        let mut levels: Vec<(i64, f64)> = (0..=6).map(|i| (i * 10, 0.9)).collect();
        levels.extend((0..=6).map(|i| (10800 + i * 10, 0.9)));
        assert_eq!(sustained_max(&ms(&levels), GAP), None);
        // Two isolated moments are not a stretch either.
        assert_eq!(sustained_max(&ms(&[(0, 0.9), (7200, 0.9)]), GAP), None);
    }

    /// A track changing is not a break. The room hears one level across a
    /// whole side of a record, and the samples run straight through the
    /// boundaries; a figure that stopped at each one would report nothing
    /// for an evening of three-minute tracks.
    #[test]
    fn a_track_boundary_does_not_break_the_stretch() {
        // Twelve minutes at 0.7, sampled every twenty seconds. Where the
        // tracks fall makes no difference: the samples do not know.
        let levels: Vec<(i64, f64)> = (0..=36).map(|i| (i * 20, 0.7)).collect();
        assert_eq!(sustained_max(&ms(&levels), GAP), Some(0.7));
    }

    /// And that is what a span is asked about: not its own three minutes,
    /// but the stretch of playing it sat in.
    #[test]
    fn a_span_is_measured_over_the_stretch_it_belongs_to() {
        // Twenty minutes of continuous playing at 0.6.
        let levels: Vec<(i64, f64)> = (0..=60).map(|i| (i * 20, 0.6)).collect();
        // A three-minute track inside it holds no level of its own...
        let alone: Vec<(i64, f64)> = levels
            .iter()
            .copied()
            .filter(|(at, _)| (300..=480).contains(at))
            .collect();
        assert_eq!(sustained_max(&ms(&alone), GAP), None);
        // ...and the stretch around it holds one.
        let held = Held::over(ms(&levels), GAP);
        assert_eq!(held.around(300_000, 480_000), Some(0.6));
        // A track in a stretch that is itself too short still has none.
        let brief: Vec<(i64, f64)> = (0..=6).map(|i| (i * 20, 0.6)).collect();
        assert_eq!(Held::over(ms(&brief), GAP).around(0, 60_000), None);
        // And a span no level was sampled inside has nothing to report,
        // however long the stretch on either side of it.
        assert_eq!(held.around(301_000, 319_000), None);
    }

    /// Whether the playing stopped between two samples is a fact about the
    /// two samples, and every track of an evening gets the same answer.
    ///
    /// It was not, and they did not. Times were cut to whole seconds
    /// counted from each span's own start, so two samples 60.869 seconds
    /// apart were sixty apart for a span that started on one phase and
    /// sixty-one for a span that started on another: three tracks of one
    /// morning were given a sustained level that the stretch they shared,
    /// measured from its own start, did not have.
    #[test]
    fn a_stretch_holds_one_level_for_every_span_in_it() {
        // Five minutes at 0.5 either side of a hole of 60.869 seconds:
        // under sixty-one, so not a stop, and one stretch of ten minutes.
        let mut levels: Vec<(i64, f64)> = (0..=15).map(|i| (i * 20_000, 0.5)).collect();
        let resumed = 300_000 + 60_869;
        levels.extend((0..=15).map(|i| (resumed + i * 20_000, 0.5)));
        let held = Held::over(levels.clone(), GAP);
        // Asked from every phase of the second a track might start on.
        for phase in [0, 131, 500, 868, 869, 999] {
            assert_eq!(held.around(20_000 + phase, 280_000), Some(0.5), "{phase}");
            assert_eq!(held.around(resumed - phase, resumed + 40_000), Some(0.5));
        }

        // Sixty-one whole seconds is a stop: two stretches, each a
        // moment short of five minutes of its own.
        let apart: Vec<(i64, f64)> = levels
            .iter()
            .map(|(at, v)| (if *at >= resumed { at + 131 } else { *at }, *v))
            .filter(|(at, _)| *at != 300_000 && *at != resumed + 131 + 300_000)
            .collect();
        assert_eq!(Held::over(apart, GAP).around(20_000, 280_000), None);
    }
}
