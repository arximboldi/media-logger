//! media-logger — a tamper-evident log of media playback, output device and
//! volume.

use std::collections::HashMap;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use clap::{Parser, Subcommand};
use futures_util::StreamExt;
use jiff::civil::Date;
use jiff::Zoned;
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use zbus::Connection;

use media_logger::event::{ClockWaitEnd, Event, Playing, Sink, SinkChange, Stream};
use media_logger::log::Log;
use media_logger::{anchor, audio, log, meter, mpris, query, quiet, render, sleep};

const VERSION: &str = env!("CARGO_PKG_VERSION");

/// How often closed days are checked for a missing timestamp. Rollover makes
/// a day pending; this picks it up, and retries whatever the network refused
/// last time without any queue to keep.
const ANCHOR_EVERY: Duration = Duration::from_secs(3600);

/// Longest a sink sample is reused. Bounds `pw-dump` spawns when a player
/// emits property changes rapidly, without making the record meaningfully
/// staler than the event it accompanies.
const SINK_CACHE: Duration = Duration::from_secs(1);

/// The precision and shape of a record's own `ts_utc`.
const UTC_MILLIS: &str = "%Y-%m-%dT%H:%M:%S%.3fZ";

/// How often a clock found behind the log is looked at again.
const CLOCK_POLL: Duration = Duration::from_secs(5);

/// Longest the daemon holds off for a clock found behind the log.
///
/// A network clock arrives within seconds of the network. Past an hour it is
/// not coming soon -- an offline machine, or one that cannot report its
/// clock synchronised -- and an hour of gap is then the lesser loss than a
/// daemon that waits silently until some date that may be a year away. It
/// logs, and says the clock was never confirmed.
const CLOCK_PATIENCE: Duration = Duration::from_secs(3600);

/// Longest one question to timedated may take. A bus that never answers
/// must not hold the wait past `CLOCK_PATIENCE`.
const CLOCK_ASK: Duration = Duration::from_secs(5);

#[derive(Parser)]
#[command(name = "media-logger", version, about)]
struct Cli {
    /// Root of the log tree. Each host writes only to <root>/<hostname>/.
    #[arg(long, env = "MEDIA_LOGGER_ROOT")]
    root: PathBuf,

    /// Host name to log under, or to report on. Repeatable.
    ///
    /// The daemon writes under exactly one. Reporting defaults to *every*
    /// host in the tree, because a document that quietly omits a machine is
    /// worse than one that is too broad.
    #[arg(long, env = "MEDIA_LOGGER_HOST")]
    host: Vec<String>,

    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Run the logging daemon.
    Run {
        /// Seconds between heartbeats.
        ///
        /// A run of unchanged beats collapses into one line that is rewritten
        /// in place, so a short interval costs resolution, not storage.
        #[arg(long, default_value_t = 20)]
        heartbeat: u64,
    },
    /// Check the hash chain and the anchors over this host's tree.
    Verify,
    /// Report on a moment, a day, or a range.
    ///
    /// <WHEN> accepts an instant (2026-10-22T23:14), a day (2026-10-22), a
    /// range (2026-10-01..2026-10-31), or today / yesterday / last-night.
    Show {
        /// Defaults to everything the tree holds.
        when: Option<String>,

        #[arg(long, value_enum, default_value_t = render::Format::Text)]
        format: render::Format,

        /// Write to a file instead of stdout. Required for pdf and xlsx.
        #[arg(long, short)]
        out: Option<PathBuf>,

        /// Render to a temporary file and open it in a browser.
        ///
        /// The interactive view: filters, the calendar, and gain readouts on
        /// hover, none of which survive into a PDF.
        #[arg(long, conflicts_with_all = ["format", "out"])]
        web: bool,

        /// Only this player. Repeatable.
        #[arg(long, value_name = "NAME")]
        player: Vec<String>,

        /// Only this output device, matched against its name or description.
        /// Repeatable.
        #[arg(long, value_name = "NAME")]
        device: Vec<String>,

        /// Only playback that touched quiet hours, or only playback that did
        /// not. A session partly inside counts as inside.
        #[arg(long, value_enum)]
        during: Option<During>,

        /// Calendar colour scale: "auto", or LOW:HIGH on the slider's
        /// scale, where 0.5 is a slider half way up.
        ///
        /// Auto spans the days shown, which is what makes their differences
        /// visible without knowing what ordinary and loud read as on the
        /// device. Fixed bounds are for comparing two reports to each other.
        #[arg(long, value_name = "AUTO|LOW:HIGH", default_value = "auto")]
        gain_scale: render::GainScale,

        /// Quiet hours, repeatable. Defaults to German Nachtruhe.
        ///
        /// Accepts "22:00-06:00", "sun 00:00-24:00", "mon-fri 13:00-15:00".
        /// Mittagsruhe and Sunday rules come from a building's Hausordnung
        /// and are not applied unless given; common additions are
        /// 13:00-15:00 (Mittagsruhe) and sun 00:00-24:00 (Sundays).
        ///
        /// Also read from MEDIA_LOGGER_QUIET_HOURS as a ";"-separated list,
        /// which the NixOS module sets from its own option.
        #[arg(long = "quiet-hours", value_name = "SPEC")]
        quiet_hours: Vec<String>,

        /// A program whose audio streams the report leaves out. Repeatable.
        ///
        /// Matched anywhere in the name PipeWire gives the program or its
        /// binary, in any case, so "telegram" covers ".Telegram-wrapped".
        /// For programs that hold a stream open without sounding -- a chat
        /// client that keeps its audio device for days -- which the daemon
        /// cannot tell from one that is, and records all the same.
        ///
        /// Only the report changes. The log keeps every stream it saw, so
        /// a name can be taken off this list again and the days come back;
        /// and what the program played as a player on the bus is reported
        /// either way. The report says what it left out.
        ///
        /// Also read from MEDIA_LOGGER_IGNORE_STREAMS as a ";"-separated
        /// list, which the NixOS module sets from its own option.
        #[arg(
            long = "ignore-stream",
            value_name = "NAME",
            env = "MEDIA_LOGGER_IGNORE_STREAMS",
            value_delimiter = ';'
        )]
        ignore_stream: Vec<String>,

        /// Which streams no player accounts for count as sound.
        ///
        /// "measured" counts a stream only where the daemon listened to it
        /// and heard something. A stream PipeWire calls running can be
        /// sending silence -- a browser tab holds one open for as long as
        /// it is open -- and every stream logged before the daemon
        /// listened is unmeasured. Those are left out, and the report says
        /// how long each program held one open. "all" counts them, as
        /// reports did before.
        #[arg(long, value_enum, default_value_t = Streams::Measured)]
        streams: Streams,
    },
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum Streams {
    /// Only streams heard to make sound.
    Measured,
    /// Also streams that were open but never listened to.
    All,
}

fn main() -> Result<()> {
    let cli = Cli::parse();

    match cli.command {
        Command::Verify => verify(&cli.root, &reporting_hosts(&cli.root, &cli.host)?),
        Command::Show {
            when,
            format,
            out,
            web,
            player,
            device,
            during,
            gain_scale,
            quiet_hours,
            ignore_stream,
            streams,
        } => show(
            &cli.root,
            &reporting_hosts(&cli.root, &cli.host)?,
            when.as_deref(),
            if web { render::Format::Html } else { format },
            out.as_deref(),
            web,
            Filters {
                player,
                device,
                during,
            },
            gain_scale,
            &quiet_hours,
            &ignore_stream,
            streams,
        ),
        Command::Run { heartbeat } => {
            let host = cli
                .host
                .first()
                .cloned()
                .unwrap_or_else(|| gethostname::gethostname().to_string_lossy().into_owned());
            tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()?
                .block_on(run(cli.root, host, Duration::from_secs(heartbeat)))
        }
    }
}

/// The range spanning every day file the given hosts hold.
fn whole_tree(root: &std::path::Path, hosts: &[String]) -> Result<String> {
    let mut days: Vec<String> = Vec::new();
    for host in hosts {
        for path in log::day_files(&root.join(host))? {
            if let Some(name) = path.file_stem().and_then(|s| s.to_str()) {
                days.push(name.to_owned());
            }
        }
    }
    days.sort();
    match (days.first(), days.last()) {
        // Names are zero-padded dates, so the extremes sort out directly.
        (Some(first), Some(last)) => Ok(format!("{first}..{last}")),
        _ => anyhow::bail!("no log files under {}", root.display()),
    }
}

/// Hosts a report covers: those named, or every one in the tree.
///
/// Defaulting to all of them is the point. Reporting on the local hostname
/// silently omitted any other machine sharing the tree, in a document whose
/// value depends on being complete.
fn reporting_hosts(root: &std::path::Path, named: &[String]) -> Result<Vec<String>> {
    let present = log::hosts(root)?;
    if named.is_empty() {
        if present.is_empty() {
            anyhow::bail!("no host trees under {}", root.display());
        }
        return Ok(present);
    }
    for want in named {
        if !present.contains(want) {
            anyhow::bail!(
                "no log tree for host {want} under {} (present: {})",
                root.display(),
                present.join(", ")
            );
        }
    }
    Ok(named.to_vec())
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, clap::ValueEnum)]
pub enum During {
    /// Touched Ruhezeiten at all.
    Quiet,
    /// Did not.
    Other,
}

/// Narrowing applied to a report.
pub struct Filters {
    player: Vec<String>,
    device: Vec<String>,
    during: Option<During>,
}

fn verify(root: &std::path::Path, hosts: &[String]) -> Result<()> {
    let mut o = String::new();
    let mut invalid = 0;
    let mut unstamped = 0;
    let mut broken = 0;
    let now = Zoned::now();
    let today = now.date().to_string();
    // The oldest day still owed a token, so the summary can say how far
    // behind the tree is without the reader scanning every line for it.
    let mut oldest: Option<Date> = None;

    for host in hosts {
        let host_root = root.join(host);
        let report = log::verify(&host_root)?;
        o.push_str(&format!(
            "{host}: {} files, {} lines — chain {}\n",
            report.files,
            report.lines,
            if report.ok() { "intact" } else { "BROKEN" }
        ));
        if !report.ok() {
            broken += 1;
        }
        for restart in &report.restarts {
            o.push_str(&format!("  chain restart: {restart}\n"));
        }
        for jump in &report.out_of_order {
            o.push_str(&format!("  out of date order: {jump}\n"));
        }
        for problem in &report.problems {
            o.push_str(&format!("  PROBLEM: {problem}\n"));
        }

        let days = log::day_files(&host_root)?;
        for (day, checked) in days.iter().zip(anchor::check_all(&days)) {
            let name = day
                .file_stem()
                .unwrap_or_default()
                .to_string_lossy()
                .into_owned();
            let open = name == today;
            let mut missing: Vec<&str> = Vec::new();
            let states: Vec<String> = checked
                .into_iter()
                .map(|(tsa, state)| match state {
                    anchor::TokenState::Valid { at } => format!("{} OK {at}", tsa.name),
                    anchor::TokenState::Missing => {
                        if !open {
                            unstamped += 1;
                            missing.push(tsa.name);
                        }
                        format!("{} —", tsa.name)
                    }
                    anchor::TokenState::Invalid(why) => {
                        invalid += 1;
                        format!("{} INVALID ({why})", tsa.name)
                    }
                })
                .collect();
            // How long it has been owed, not merely that it is owed: an
            // hour offline and a fortnight broken read alike otherwise.
            let waited = name
                .parse::<Date>()
                .ok()
                .and_then(|d| anchor::awaiting(d, &missing, &now));
            if waited.is_some() {
                if let Ok(d) = name.parse::<Date>() {
                    oldest = Some(oldest.map_or(d, |o: Date| o.min(d)));
                }
            }
            let note = match (open, &waited) {
                (true, _) => "  (today, still open)".to_owned(),
                (false, Some(w)) => format!("  {w}"),
                (false, None) => String::new(),
            };
            o.push_str(&format!("  {name}  {}{note}\n", states.join(" | ")));
        }
    }

    if unstamped > 0 {
        let since = oldest
            .and_then(|d| anchor::waited(d, &now))
            .map(|w| format!(", the oldest for {w}"))
            .unwrap_or_default();
        o.push_str(&format!(
            "\n{unstamped} closed day(s) still awaiting a token{since}\n"
        ));
    }
    render::to_stdout(o.trim_end())?;

    if invalid > 0 {
        anyhow::bail!("{invalid} invalid token(s)");
    }
    if broken > 0 {
        anyhow::bail!("{broken} host(s) with a broken chain");
    }
    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn show(
    root: &std::path::Path,
    hosts: &[String],
    when: Option<&str>,
    format: render::Format,
    out: Option<&std::path::Path>,
    web: bool,
    filters: Filters,
    scale: render::GainScale,
    quiet_hours: &[String],
    ignore: &[String],
    streams: Streams,
) -> Result<()> {
    let specs: Vec<String> = if !quiet_hours.is_empty() {
        quiet_hours.to_vec()
    } else {
        match std::env::var("MEDIA_LOGGER_QUIET_HOURS") {
            Ok(v) if !v.trim().is_empty() => v
                .split(';')
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
                .collect(),
            _ => vec![quiet::DEFAULT.to_owned()],
        }
    };
    let quiet = quiet::QuietHours::parse(&specs)?;

    let spec = match when {
        Some(w) if !w.eq_ignore_ascii_case("all") => w.to_owned(),
        // No window given: every day the tree holds. Asking for a report of
        // everything should not require knowing when "everything" started.
        _ => whole_tree(root, hosts)?,
    };
    let window = query::parse_when(&spec, &Zoned::now())?;
    // An unset list arrives from the environment as one empty name, and an
    // empty name must not be read as every program.
    let hearing = query::Hearing {
        ignore: ignore
            .iter()
            .map(|name| name.trim().to_owned())
            .filter(|name| !name.is_empty())
            .collect(),
        unmeasured: streams == Streams::All,
    };
    // The footer and the report, side by side. One is hashing and
    // `openssl`, the other reading and arithmetic; neither needs anything
    // from the other, and a long report waited on each in turn.
    let (integrity, report) = std::thread::scope(|scope| {
        let footer = scope.spawn({
            let window = window.clone();
            move || query::integrity(root, hosts, &window)
        });
        let report = query::build(root, hosts, window, &hearing);
        (footer.join().expect("checking integrity panicked"), report)
    });
    let integrity = integrity?;
    let mut report = report?;
    filters.apply(&mut report, &quiet);

    if !web {
        return render::render(&mut report, &integrity, &quiet, format, out, scale);
    }

    // A real file rather than a handle that dies with this process: the
    // browser opens it after we have exited. The pid is in the name because
    // the second is not: two reports a moment apart are two windows, and the
    // second must not overwrite a page the browser is still loading.
    let page = std::env::temp_dir().join(format!(
        "media-logger-{}-{}.html",
        Zoned::now().strftime("%Y%m%d-%H%M%S"),
        std::process::id()
    ));
    render::render(&mut report, &integrity, &quiet, format, Some(&page), scale)?;
    open_in_browser(&page)
}

/// Hands a file to whatever the desktop uses to open it.
fn open_in_browser(page: &std::path::Path) -> Result<()> {
    match std::process::Command::new("xdg-open").arg(page).status() {
        Ok(status) if status.success() => Ok(()),
        // Failing to launch is not failing to report: the file is written
        // and named, so say where it is rather than throwing it away.
        other => {
            eprintln!(
                "could not open a browser ({}); the report is at {}",
                match other {
                    Ok(s) => format!("xdg-open exited with {s}"),
                    Err(e) => e.to_string(),
                },
                page.display()
            );
            Ok(())
        }
    }
}

impl Filters {
    /// Narrows a built report.
    ///
    /// Applied after reconstruction, never during: state has to be replayed
    /// in full or the reconstruction is wrong, and a filter is about what the
    /// reader is shown, not about what happened.
    fn apply(&self, report: &mut query::Report, quiet: &quiet::QuietHours) {
        if self.player.is_empty() && self.device.is_empty() && self.during.is_none() {
            return;
        }
        let matches = |span: &query::Span| {
            let player_ok = self.player.is_empty()
                || self
                    .player
                    .iter()
                    .any(|p| span.player.eq_ignore_ascii_case(p));
            let device_ok = self.device.is_empty()
                || self.device.iter().any(|d| {
                    let hay = format!(
                        "{} {}",
                        span.sink.as_deref().unwrap_or(""),
                        span.sink_label.as_deref().unwrap_or("")
                    );
                    hay.to_lowercase().contains(&d.to_lowercase())
                });
            let during_ok = match self.during {
                None => true,
                Some(During::Quiet) => render::when_of(span, quiet) == "quiet hours",
                Some(During::Other) => render::when_of(span, quiet) == "other times",
            };
            player_ok && device_ok && during_ok
        };
        report.spans.retain(matches);

        // Levels belong to spans that survived, or the gain lanes would
        // outlive the bars they describe.
        let kept: Vec<_> = report
            .spans
            .iter()
            .map(|s| (s.host.clone(), s.start.clone(), s.end.clone()))
            .collect();
        report.levels.retain(|(host, ts, _)| {
            kept.iter()
                .any(|(h, from, to)| h == host && ts >= from && ts <= to)
        });
    }
}

/// Stamps any closed day that lacks a token.
///
/// The work runs on a blocking thread: each request can take seconds, and
/// stalling the main loop would tear a hole in the heartbeat sequence —
/// which is exactly the gap the heartbeat exists to rule out.
async fn anchor_pending(log: &mut Log, host_root: PathBuf) -> Result<()> {
    let today = Zoned::now().date().to_string();
    let stamped = tokio::task::spawn_blocking(move || {
        let mut done = Vec::new();
        for (day, tsas) in anchor::pending(&host_root, &today)? {
            for tsa in tsas {
                match anchor::stamp(&day, tsa) {
                    Ok(s) => done.push((day.clone(), tsa.name, s.at)),
                    // Offline is the ordinary case, not an error: the day
                    // stays pending and the next sweep retries it. Never
                    // backdate, and never record a stamp we did not get.
                    Err(e) => eprintln!(
                        "media-logger: stamping {} with {}: {e:#}",
                        day.display(),
                        tsa.name
                    ),
                }
            }
        }
        anyhow::Ok(done)
    })
    .await??;

    for (day, tsa, at) in stamped {
        let date = day
            .file_stem()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        log.append(
            &Event::Anchor {
                queued: is_late(&date, &at),
                date,
                tsa: tsa.to_owned(),
                stamped_at: at,
            },
            &Zoned::now(),
        )?;
    }
    Ok(())
}

/// A day is normally stamped the morning after it closes. Later than that
/// means the sweep could not reach a TSA when it should have.
fn is_late(date: &str, stamped_at: &str) -> bool {
    let (Ok(day), Ok(stamp)) = (
        date.parse::<jiff::civil::Date>(),
        stamped_at
            .get(..10)
            .unwrap_or("")
            .parse::<jiff::civil::Date>(),
    ) else {
        return false;
    };
    day.tomorrow().is_ok_and(|next| stamp > next)
}

/// What the watcher tasks report back to the single writer.
enum Signal {
    Appeared(String),
    Gone(String),
    Changed(String),
}

struct Player {
    identity: Option<String>,
    watcher: JoinHandle<()>,
}

/// What the main loop woke for.
///
/// Named and then handled, rather than handled inside the `select!` that
/// found it: the first thing any of them has to do is ask whether the
/// machine slept since the last one, and that question belongs in one
/// place ahead of all of them, not in each.
enum Wake {
    Player(Signal),
    Beat,
    Anchor,
    Sleep(sleep::Transition),
    Stop(&'static str),
}

/// Rate-limited view of the audio graph: the output device, and what is
/// sending sound to it.
struct SinkCache {
    sampled: Option<Instant>,
    sink: Option<Sink>,
    streams: Vec<audio::Sending>,
    meters: Vec<audio::Metering>,
}

/// What one refresh found: the sink now, the programs sending audio now,
/// and the sink before, when it changed.
struct Current {
    sink: Option<Sink>,
    streams: Vec<audio::Sending>,
    meters: Vec<audio::Metering>,
    previous: Option<Sink>,
}

impl SinkCache {
    fn new() -> Self {
        SinkCache {
            sampled: None,
            sink: None,
            streams: Vec::new(),
            meters: Vec::new(),
        }
    }

    fn refresh(&mut self) -> Current {
        self.refresh_with(audio::sample)
    }

    fn refresh_with(&mut self, sample: impl FnOnce() -> Result<audio::Sampled>) -> Current {
        let held = |me: &Self, previous| Current {
            sink: me.sink.clone(),
            streams: me.streams.clone(),
            meters: me.meters.clone(),
            previous,
        };
        if self.sampled.is_some_and(|at| at.elapsed() < SINK_CACHE) {
            return held(self, None);
        }
        self.sampled = Some(Instant::now());
        let sampled = match sample() {
            Ok(sampled) => sampled,
            Err(e) => {
                eprintln!("media-logger: sampling audio failed: {e:#}");
                // The sink and the streams are the last known, and say so
                // by being unchanged. What feeds each meter is not carried
                // over: a reading is only believed against the graph as it
                // is now, and nothing is known of it.
                self.meters.clear();
                return held(self, None);
            }
        };
        let changed = sampled.sink != self.sink;
        let previous = changed.then(|| self.sink.clone()).flatten();
        self.sink = sampled.sink;
        self.streams = sampled.streams;
        self.meters = sampled.meters;
        held(self, previous)
    }

    /// Makes the next refresh sample afresh, however recent the last one.
    ///
    /// The cache's age is measured on a clock that stops while the machine
    /// is suspended, so a sample taken a moment before a night's sleep is
    /// still "a moment old" in the morning. What it found is kept, so the
    /// next sample can still say what the sink changed *from*.
    fn expire(&mut self) {
        self.sampled = None;
    }
}

async fn run(root: PathBuf, host: String, heartbeat: Duration) -> Result<()> {
    let started = Zoned::now();
    // resume declares any discontinuity in-band itself, so verification
    // reports a restart rather than corruption.
    let (mut log, restart) = Log::resume(&root, &host, &started)?;
    if let Some(restart) = &restart {
        eprintln!("media-logger: chain restarted ({:?})", restart.reason);
    }
    let wait = wait_for_clock(&log, &started).await;
    let now = Zoned::now();
    log.append(
        &Event::DaemonStart {
            version: VERSION.to_owned(),
        },
        &now,
    )?;
    if let Some(wait) = wait {
        log.append(&wait, &now)?;
    }

    let conn = mpris::connect().await?;
    let (tx, mut rx) = mpsc::channel::<Signal>(64);
    let mut players: HashMap<String, Player> = HashMap::new();
    let mut sinks = SinkCache::new();
    let mut meters = meter::Meters::new();

    spawn_name_watcher(&conn, tx.clone()).await?;
    for bus_name in mpris::list_players(&conn).await? {
        tx.send(Signal::Appeared(bus_name)).await.ok();
    }

    let host_root = root.join(&host);
    if let Err(e) = anchor_pending(&mut log, host_root.clone()).await {
        eprintln!("media-logger: anchoring failed: {e:#}");
    }

    let mut anchors = tokio::time::interval(ANCHOR_EVERY);
    anchors.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    anchors.reset(); // the startup sweep already ran

    let mut ticks = tokio::time::interval(heartbeat);
    ticks.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    let mut sigint = signal(SignalKind::interrupt())?;
    let mut sigterm = signal(SignalKind::terminate())?;

    let mut sleeping = match sleep::watch().await {
        Ok(announced) => announced,
        Err(e) => {
            // Not fatal, and not silent in the log either: the kernel's
            // clocks still say afterwards that the machine slept, so only
            // the line written beforehand is lost.
            eprintln!("media-logger: sleep will not be announced: {e:#}");
            mpsc::channel(1).1
        }
    };
    let mut slept = sleep::Slept::new();

    let reason = loop {
        let wake = tokio::select! {
            Some(signal) = rx.recv() => Wake::Player(signal),
            _ = ticks.tick() => Wake::Beat,
            _ = anchors.tick() => Wake::Anchor,
            Some(transition) = sleeping.recv() => Wake::Sleep(transition),
            _ = sigint.recv() => Wake::Stop("sigint"),
            _ = sigterm.recv() => Wake::Stop("sigterm"),
        };

        // Ahead of whatever woke the loop. Players and the audio graph all
        // stir within a tenth of a second of the machine waking, and each
        // of those lines would otherwise be written against the state held
        // from before it slept: a track last seen playing at half past
        // midnight, reported again at two in the afternoon.
        if let Some(asleep) = slept.take() {
            let resumed = Event::Resume {
                asleep_s: asleep.as_secs(),
            };
            if let Err(e) = log.append(&resumed, &Zoned::now()) {
                eprintln!("media-logger: recording the resume failed: {e:#}");
            }
            // And a sample of what is true now, at once rather than up to
            // an interval later, so nothing after this line rests on what
            // was true before it.
            sinks.expire();
            if let Err(e) = beat(
                &conn,
                &mut log,
                &players,
                &mut sinks,
                &mut meters,
                heartbeat,
            )
            .await
            {
                eprintln!("media-logger: heartbeat failed: {e:#}");
            }
            ticks.reset();
            if matches!(wake, Wake::Beat) {
                continue;
            }
        }

        match wake {
            Wake::Player(signal) => {
                if let Err(e) = handle(&conn, &mut log, &mut players, &mut sinks, &tx, signal).await
                {
                    // A player can vanish between its signal and our read.
                    // That is ordinary, and must not take the daemon down.
                    eprintln!("media-logger: {e:#}");
                }
            }
            Wake::Beat => {
                if let Err(e) = beat(
                    &conn,
                    &mut log,
                    &players,
                    &mut sinks,
                    &mut meters,
                    heartbeat,
                )
                .await
                {
                    eprintln!("media-logger: heartbeat failed: {e:#}");
                }
            }
            Wake::Anchor => {
                if let Err(e) = anchor_pending(&mut log, host_root.clone()).await {
                    eprintln!("media-logger: anchoring failed: {e:#}");
                }
            }
            // Nothing to do but have woken: the question of whether the
            // machine slept was asked above, as it is on every turn, and
            // this is what makes the turn come at once.
            Wake::Sleep(sleep::Transition::Back) => {}
            Wake::Sleep(sleep::Transition::Going(pending)) => {
                if let Err(e) = log.append(&Event::Suspend, &Zoned::now()) {
                    eprintln!("media-logger: recording the suspend failed: {e:#}");
                }
                // The line is synced before `append` returns, so the
                // machine may go now and not a moment earlier.
                drop(pending);
            }
            Wake::Stop(reason) => break reason,
        }
    };

    for player in players.values() {
        player.watcher.abort();
    }
    log.append(
        &Event::DaemonStop {
            reason: reason.to_owned(),
        },
        &Zoned::now(),
    )?;
    Ok(())
}

/// Holds off while the clock reads earlier than the newest record.
///
/// A machine whose hardware clock lost power boots at some fixed past date,
/// and stays there until the network sets it. Logging meanwhile files
/// records under that date -- a day file a year early, whose entries
/// cannot answer what played when -- so nothing is written until the clock
/// is believable. The gap that leaves shows in every report as unrecorded
/// time, which is what it was, and the returned event says why.
///
/// The wait also ends when the system reports its clock synchronised: then
/// the clock is right and the tree's newest record is the one that was
/// written at the wrong time, and waiting for the clock to pass it could
/// take years. Failing both, it ends after `CLOCK_PATIENCE`.
///
/// Only at startup. A running clock is already set; the reset happens at
/// boot, before anything has disciplined it.
async fn wait_for_clock(log: &Log, started: &Zoned) -> Option<Event> {
    let clock = ClockCheck {
        now: Zoned::now,
        ask: clock_synchronized,
        patience: CLOCK_PATIENCE,
        poll: CLOCK_POLL,
        ask_limit: CLOCK_ASK,
    };
    clock.wait(log, started).await
}

/// The wait's moving parts, apart so a test can drive each way out of it
/// without a wrong clock or an hour to spare.
struct ClockCheck<N, A> {
    now: N,
    ask: A,
    patience: Duration,
    poll: Duration,
    ask_limit: Duration,
}

impl<N, A, F> ClockCheck<N, A>
where
    N: Fn() -> Zoned,
    A: Fn() -> F,
    F: std::future::Future<Output = Result<bool>>,
{
    async fn wait(&self, log: &Log, started: &Zoned) -> Option<Event> {
        let last = log.behind(started)?;
        eprintln!(
            "media-logger: the clock reads {started}, before the newest record ({last}); \
             waiting for it to be set before logging"
        );
        let waiting = Instant::now();
        let deadline = waiting + self.patience;
        // What is left of the patience, so no question and no pause can
        // carry the wait past it.
        let left = || deadline.saturating_duration_since(Instant::now());
        let mut complained = false;
        let ended = loop {
            if log.behind(&(self.now)()).is_none() {
                break ClockWaitEnd::ClockPassed;
            }
            if left().is_zero() {
                break ClockWaitEnd::GaveUp;
            }
            let asked = tokio::time::timeout(self.ask_limit.min(left()), (self.ask)()).await;
            match asked.unwrap_or_else(|_| Err(anyhow::anyhow!("timedated did not answer"))) {
                Ok(true) => break ClockWaitEnd::Synchronized,
                Ok(false) => {}
                // Once: the answer will not change every few seconds.
                Err(e) if !complained => {
                    eprintln!(
                        "media-logger: could not ask whether the clock is synchronised: {e:#}"
                    );
                    complained = true;
                }
                Err(_) => {}
            }
            if left().is_zero() {
                break ClockWaitEnd::GaveUp;
            }
            tokio::time::sleep(self.poll.min(left())).await;
        };
        eprintln!(
            "media-logger: {}, logging",
            match ended {
                ClockWaitEnd::ClockPassed => "the clock is past the newest record",
                ClockWaitEnd::Synchronized => "the clock is synchronised",
                ClockWaitEnd::GaveUp => "the clock was never confirmed",
            }
        );
        Some(Event::ClockWait {
            read: started.timestamp().strftime(UTC_MILLIS).to_string(),
            last_record: last.strftime(UTC_MILLIS).to_string(),
            waited_s: waiting.elapsed().as_secs(),
            ended,
        })
    }
}

/// Whether systemd reports the system clock synchronised to a time source.
///
/// Asked of timedated, which reads the kernel's own flag and so answers
/// whichever NTP client the machine runs. Unbounded on its own; the caller
/// puts a time on it.
async fn clock_synchronized() -> Result<bool> {
    let ask = async {
        let conn = Connection::system().await?;
        let proxy = zbus::fdo::PropertiesProxy::builder(&conn)
            .destination("org.freedesktop.timedate1")
            .path("/org/freedesktop/timedate1")
            .build()
            .await?;
        let iface = zbus::names::InterfaceName::try_from("org.freedesktop.timedate1")?;
        let value = proxy.get(iface, "NTPSynchronized").await?;
        anyhow::Ok(bool::try_from(value)?)
    };
    ask.await
}

async fn spawn_name_watcher(conn: &Connection, tx: mpsc::Sender<Signal>) -> Result<()> {
    let mut stream = mpris::name_changes(conn).await?;
    tokio::spawn(async move {
        while let Some(signal) = stream.next().await {
            let Ok(args) = signal.args() else { continue };
            let name = args.name().as_str().to_owned();
            if !name.starts_with(mpris::PREFIX) {
                continue;
            }
            let signal = if args.new_owner().is_some() {
                Signal::Appeared(name)
            } else {
                Signal::Gone(name)
            };
            if tx.send(signal).await.is_err() {
                break;
            }
        }
    });
    Ok(())
}

async fn handle(
    conn: &Connection,
    log: &mut Log,
    players: &mut HashMap<String, Player>,
    sinks: &mut SinkCache,
    tx: &mpsc::Sender<Signal>,
    signal: Signal,
) -> Result<()> {
    match signal {
        Signal::Appeared(bus_name) => {
            if players.contains_key(&bus_name) {
                return Ok(());
            }
            let identity = mpris::identity(conn, &bus_name).await.unwrap_or(None);
            let watcher = spawn_player_watcher(conn, &bus_name, tx.clone()).await?;
            players.insert(
                bus_name.clone(),
                Player {
                    identity: identity.clone(),
                    watcher,
                },
            );

            log.append(
                &Event::PlayerAppeared {
                    player: mpris::short_name(&bus_name).to_owned(),
                    identity,
                },
                &Zoned::now(),
            )?;
            // Record what it is already doing: a player that was playing
            // before we attached emits no change of its own.
            record_playback(conn, log, players, sinks, &bus_name).await
        }
        Signal::Gone(bus_name) => {
            if let Some(player) = players.remove(&bus_name) {
                player.watcher.abort();
                log.append(
                    &Event::PlayerGone {
                        player: mpris::short_name(&bus_name).to_owned(),
                    },
                    &Zoned::now(),
                )?;
            }
            Ok(())
        }
        Signal::Changed(bus_name) => record_playback(conn, log, players, sinks, &bus_name).await,
    }
}

async fn spawn_player_watcher(
    conn: &Connection,
    bus_name: &str,
    tx: mpsc::Sender<Signal>,
) -> Result<JoinHandle<()>> {
    let mut stream = mpris::changes(conn, bus_name).await?;
    let bus_name = bus_name.to_owned();
    Ok(tokio::spawn(async move {
        while stream.next().await.is_some() {
            if tx.send(Signal::Changed(bus_name.clone())).await.is_err() {
                break;
            }
        }
    }))
}

async fn record_playback(
    conn: &Connection,
    log: &mut Log,
    players: &HashMap<String, Player>,
    sinks: &mut SinkCache,
    bus_name: &str,
) -> Result<()> {
    let identity = players.get(bus_name).and_then(|p| p.identity.clone());
    let state = mpris::snapshot(conn, bus_name, identity).await?;
    // A playback event is about a player, so only the sink travels with it;
    // what else was sending audio is the heartbeat's business.
    let Current { sink, previous, .. } = sinks.refresh();
    let now = Zoned::now();

    if let Some(current) = &sink {
        if previous.is_some() {
            log.append(
                &Event::SinkChanged(Box::new(SinkChange {
                    sink: current.clone(),
                    previous,
                })),
                &now,
            )?;
        }
    }
    log.append(&Event::Playback(Box::new(Playing { state, sink })), &now)?;
    Ok(())
}

/// Writes the periodic record of what was happening, including when nothing
/// was. The empty case is the one that lets the log prove a negative.
async fn beat(
    conn: &Connection,
    log: &mut Log,
    players: &HashMap<String, Player>,
    sinks: &mut SinkCache,
    meters: &mut meter::Meters,
    every: Duration,
) -> Result<()> {
    let mut states = Vec::new();
    for (bus_name, player) in players {
        match mpris::snapshot(conn, bus_name, player.identity.clone()).await {
            Ok(state) => states.push(state),
            Err(e) => eprintln!("media-logger: reading {bus_name} failed: {e:#}"),
        }
    }
    states.sort_by(|a, b| a.player.cmp(&b.player));

    let Current {
        sink,
        streams,
        meters: metering,
        previous,
    } = sinks.refresh();
    let now = Zoned::now();
    if let Some(current) = &sink {
        if previous.is_some() {
            log.append(
                &Event::SinkChanged(Box::new(SinkChange {
                    sink: current.clone(),
                    previous,
                })),
                &now,
            )?;
        }
    }
    // Only what no player accounts for. A browser announces itself on the
    // bus and also shows up as a stream; recorded twice it would double a
    // quiet evening into a loud one.
    //
    // Asked of the bus each beat rather than remembered: a player's pid is
    // only stable while that player is, and a stale one would silence a
    // stream that had taken over the number.
    let mut owned: Vec<i64> = Vec::new();
    for bus_name in players.keys() {
        if let Some(pid) = mpris::pid_of(conn, bus_name).await {
            owned.push(pid as i64);
        }
    }
    let unclaimed: Vec<audio::Sending> = streams
        .into_iter()
        .filter(|s| s.stream.pid.is_none_or(|p| !owned.contains(&p)))
        .collect();
    // Listened to as well as seen: open is not sounding. Only these, since
    // a player's own sound is the player's record.
    let sounding = meters.listen(&unclaimed, &metering);
    let streams: Vec<Stream> = unclaimed
        .into_iter()
        .zip(sounding)
        .map(|(s, sounding)| Stream {
            sounding,
            ..s.stream
        })
        .collect();
    let state = query::fingerprint(&states, &streams, &sink);
    log.beat(states, streams, sink, state, every, &now)
        .context("recording heartbeat")?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A meter's reading is believed only against the graph as it is now.
    /// When the graph cannot be read, the last sample's word on what fed
    /// each meter must not stand in for it.
    #[test]
    fn a_failed_sample_vouches_for_no_meter() {
        let mut cache = SinkCache::new();
        let fed = cache.refresh_with(|| {
            Ok(audio::Sampled {
                sink: None,
                streams: Vec::new(),
                meters: vec![audio::Metering {
                    pid: 1,
                    from: vec![90],
                }],
            })
        });
        assert_eq!(fed.meters.len(), 1);
        cache.expire();
        let failed = cache.refresh_with(|| anyhow::bail!("pw-dump is gone"));
        assert!(failed.meters.is_empty());
        // Nor does a cached answer bring it back.
        assert!(cache.refresh().meters.is_empty());
    }

    const MS: Duration = Duration::from_millis(1);

    /// A tree whose newest record is an hour from now, and a clock that
    /// reads now: behind it.
    fn behind() -> (tempfile::TempDir, Log, Zoned) {
        let dir = tempfile::tempdir().unwrap();
        let now = Zoned::now();
        let ahead = now.checked_add(jiff::Span::new().hours(1)).unwrap();
        let (mut log, _) = Log::resume(dir.path(), "h", &ahead).unwrap();
        log.append(
            &Event::DaemonStop {
                reason: "test".to_owned(),
            },
            &ahead,
        )
        .unwrap();
        (dir, log, now)
    }

    fn ended(event: Option<Event>) -> ClockWaitEnd {
        match event {
            Some(Event::ClockWait { ended, .. }) => ended,
            _ => panic!("expected a clock_wait"),
        }
    }

    fn check<N, A>(now: N, ask: A, patience: Duration) -> ClockCheck<N, A> {
        ClockCheck {
            now,
            ask,
            patience,
            poll: 10 * MS,
            ask_limit: 10 * MS,
        }
    }

    #[tokio::test]
    async fn a_clock_that_moves_past_the_newest_record_ends_the_wait() {
        let (_dir, log, started) = behind();
        let calls = std::cell::Cell::new(0);
        let now = || {
            calls.set(calls.get() + 1);
            if calls.get() < 3 {
                Zoned::now()
            } else {
                Zoned::now()
                    .checked_add(jiff::Span::new().hours(2))
                    .unwrap()
            }
        };
        let wait = check(now, || async { Ok(false) }, Duration::from_secs(5));
        assert_eq!(
            ended(wait.wait(&log, &started).await),
            ClockWaitEnd::ClockPassed
        );
    }

    #[tokio::test]
    async fn a_synchronised_clock_ends_the_wait() {
        let (_dir, log, started) = behind();
        let wait = check(Zoned::now, || async { Ok(true) }, Duration::from_secs(5));
        assert_eq!(
            ended(wait.wait(&log, &started).await),
            ClockWaitEnd::Synchronized
        );
    }

    /// Neither way out, and a bus that never answers: the wait still ends
    /// when its patience does, and not a poll or a question later.
    #[tokio::test]
    async fn the_wait_gives_up_on_time_even_if_nothing_answers() {
        let (_dir, log, started) = behind();
        let patience = 60 * MS;
        let wait = ClockCheck {
            // Long enough that a single ask or pause past the deadline
            // would show, as it did before the two were capped by it.
            poll: 2000 * MS,
            ask_limit: 2000 * MS,
            ..check(Zoned::now, std::future::pending::<Result<bool>>, patience)
        };
        let begun = Instant::now();
        assert_eq!(ended(wait.wait(&log, &started).await), ClockWaitEnd::GaveUp);
        assert!(
            begun.elapsed() < patience + 500 * MS,
            "overran by {:?}",
            begun.elapsed() - patience
        );
    }

    #[tokio::test]
    async fn a_clock_already_set_does_not_wait() {
        let (_dir, log, _) = behind();
        let later = Zoned::now()
            .checked_add(jiff::Span::new().hours(2))
            .unwrap();
        let wait = check(Zoned::now, || async { Ok(false) }, Duration::from_secs(5));
        assert!(wait.wait(&log, &later).await.is_none());
    }
}
