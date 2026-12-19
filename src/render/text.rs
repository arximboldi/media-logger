//! The terminal report, and the two notes every format ends with.
//!
//! The coverage note lives here rather than with the page because this is
//! where it reads most plainly, and csv, xlsx and html all ask for the
//! same sentence.

use super::*;

/// What the report is able to speak for.
///
/// A log proves absence only while the daemon is running. Every format says
/// this somewhere, because a reader who takes a blank month for a quiet one
/// has been misled by the document, not by the data.
pub(super) struct Covered {
    full: usize,
    partial: usize,
    none: usize,
    recorded: i64,
    window: i64,
}

impl Covered {
    fn complete(&self) -> bool {
        self.partial == 0 && self.none == 0
    }

    /// One sentence, or nothing to say.
    ///
    /// Per host, because the days are counted by their weakest link: with
    /// two machines in a report, "recorded for ten minutes" would be the
    /// time *both* were up, which is nobody's ten minutes.
    fn line(&self, report: &Report) -> Option<String> {
        if self.complete() {
            return None;
        }
        let each: Vec<String> = report
            .coverage
            .iter()
            .map(|c| {
                let secs = c.secs(&report.window.from, &report.window.to);
                if report.coverage.len() == 1 {
                    human_secs(secs)
                } else {
                    format!("{} {}", c.host, human_secs(secs))
                }
            })
            .collect();
        let mut what = Vec::new();
        if self.none > 0 {
            what.push(format!(
                "{} day{} no record at all",
                self.none,
                if self.none == 1 { " has" } else { "s have" }
            ));
        }
        if self.partial > 0 {
            what.push(format!(
                "{} day{} only partly recorded",
                self.partial,
                if self.partial == 1 { " is" } else { "s are" }
            ));
        }
        Some(format!(
            "The logger recorded {} of this window's {}: {}. A gap in the record \
             is not evidence that nothing played.",
            each.join(", "),
            human_secs(self.window),
            what.join(", ")
        ))
    }
}

/// The note that has to come before the data, and whether it is a warning.
///
/// For a window it is about days; for an instant it is about that instant,
/// which is the case this log exists for -- "nothing was playing at 23:40"
/// is worth nothing unless the logger was running at 23:40.
///
/// And what it was told to leave out, which is the same kind of statement:
/// a reader has to know the edges of the record before reading it, whether
/// the logger drew them or the person asking did.
pub(super) fn record_note(report: &Report, quiet: &QuietHours) -> Result<Option<String>> {
    let mut note: Vec<String> = coverage_note(report, quiet)?.into_iter().collect();
    if !report.ignored.is_empty() {
        note.push(format!(
            "Audio streams from programs named {} are left out of this report, \
             as asked; what such a program played as a media player is not.",
            report.ignored.join(", ")
        ));
    }
    if !report.unmeasured.is_empty() {
        let why = "An open stream is not proof of sound — a browser tab can hold one \
                   open in silence — and the logger did not listen to these; \
                   --streams all counts them.";
        if report.window.instant {
            let names: Vec<&str> = report.unmeasured.iter().map(|(p, _)| p.as_str()).collect();
            note.push(format!(
                "At {}, {} had an audio stream open that no player accounts for, \
                 and it is left out. {why}",
                hhmmss(&report.window.from),
                names.join(", ")
            ));
        } else {
            let each: Vec<String> = report
                .unmeasured
                .iter()
                .map(|(program, secs)| match secs {
                    0 => format!("{program} (one sample)"),
                    _ => format!("{program} {}", human_secs(*secs)),
                })
                .collect();
            note.push(format!(
                "Audio streams no player accounts for, and that the logger did not \
                 listen to, are left out: {}. {why}",
                each.join(", ")
            ));
        }
    }
    Ok((!note.is_empty()).then(|| note.join(" ")))
}

fn coverage_note(report: &Report, quiet: &QuietHours) -> Result<Option<String>> {
    if report.window.instant {
        use crate::query::Standing;
        let at = hhmmss(&report.window.from);
        let standing = |which: Standing| -> Vec<&str> {
            report
                .coverage
                .iter()
                .filter(|c| c.at(&report.window.from) == which)
                .map(|c| c.host.as_str())
                .collect()
        };
        let (down, asleep) = (standing(Standing::Unrecorded), standing(Standing::Asleep));
        if down.is_empty() && asleep.is_empty() {
            return Ok(Some(format!(
                "The logger was running on every host at {at}."
            )));
        }
        // Two different silences, and only one of them is evidence: a
        // suspended machine plays nothing, a stopped logger merely hears
        // nothing.
        let mut note = Vec::new();
        if !asleep.is_empty() {
            note.push(format!(
                "{} was suspended at {at}, by its own log's account, so \
                 nothing was playing there.",
                asleep.join(", ")
            ));
        }
        if !down.is_empty() {
            note.push(format!(
                "The logger was not running on {} at {at}, so this report \
                 cannot say what was playing there.",
                down.join(", ")
            ));
        }
        return Ok(Some(note.join(" ")));
    }
    Ok(covered(&crate::query::days(report, quiet)?).line(report))
}

pub(super) fn covered(days: &[crate::query::DaySummary]) -> Covered {
    use crate::query::Recorded;
    let mut c = Covered {
        full: 0,
        partial: 0,
        none: 0,
        recorded: 0,
        window: 0,
    };
    for day in days {
        match day.recorded() {
            Recorded::Full => c.full += 1,
            Recorded::Partial => c.partial += 1,
            Recorded::None => c.none += 1,
        }
        c.recorded += day.recorded_secs;
        c.window += day.window_secs;
    }
    c
}

pub(super) fn text(report: &Report, integrity: &Integrity, quiet: &QuietHours) -> Result<String> {
    let mut o = String::new();
    o.push_str(&format!(
        "media-logger — {} (host {})\n",
        report.window.label,
        report.hosts.join(", ")
    ));

    if opening_state_matters(report) {
        o.push_str(&format!("\nAt {}\n", hhmmss(&report.window.from)));
        for (host, at) in &report.at_start {
            // Named even with one host, so a report never reads as though it
            // covered a machine it did not.
            o.push_str(&format!("  [{host}]\n"));
            let playing = at.playing();
            // "Nothing playing" is a claim about the room. With the daemon
            // down it is only a claim about the log, and the state shown
            // would be whatever was true whenever it last ran.
            match report.standing(host, &report.window.from) {
                crate::query::Standing::Running => {}
                // The state held is from before the machine slept, and
                // printing it would say the track was still playing.
                crate::query::Standing::Asleep => {
                    o.push_str("    asleep: the machine was suspended\n");
                    continue;
                }
                crate::query::Standing::Unrecorded => {
                    o.push_str("    no record: the logger was not running\n");
                    continue;
                }
            }
            if playing.is_empty() {
                o.push_str("    nothing playing\n");
            } else {
                for p in playing {
                    o.push_str(&format!(
                        "    {} playing: {}\n",
                        crate::query::player_name(&p.player),
                        p.track.title.clone().unwrap_or_else(|| "(untitled)".into())
                    ));
                }
            }
            match &at.sink {
                Some(s) => o.push_str(&format!(
                    "    sink: {} ({}), volume {} {}\n",
                    s.description.clone().unwrap_or_else(|| s.name.clone()),
                    s.device_api.clone().unwrap_or_else(|| "?".into()),
                    s.effective()
                        .iter()
                        .map(|v| format!("{v:.3}"))
                        .collect::<Vec<_>>()
                        .join("/"),
                    s.volume_scale,
                )),
                None => o.push_str("    sink: unknown\n"),
            }
            if let Some(as_of) = &at.as_of {
                o.push_str(&format!("    (state as of {as_of})\n"));
            }
        }
    }

    if report.window.instant {
        o.push_str(&footer_text(integrity, report, quiet)?);
        return Ok(o);
    }

    let wide = multiday(report);
    o.push_str("\nPlayback\n");
    if report.spans.is_empty() {
        o.push_str("  nothing played in this window\n");
    }
    for st in stretches(report) {
        let span = st.head();
        let q = st.quiet_seconds(quiet);
        let width = if wide { 36 } else { 30 };
        o.push_str(&format!(
            "  {}–{}  {:>7}  {:10} {}\n",
            clock(st.start(), wide),
            clock(st.end(), wide),
            st.duration(),
            span.player,
            span.label()
        ));
        if let Some(parts) = st.parts() {
            o.push_str(&format!("  {:width$}{parts}\n", ""));
        }
        if let Some(l) = st.levels() {
            o.push_str(&format!(
                "  {:width$}volume {} min / {} med / {} max  (n={}){}\n",
                "",
                pct(l.min),
                pct(l.median),
                pct(l.max),
                l.samples,
                span.sink_label
                    .as_deref()
                    .or(span.sink.as_deref())
                    .map(|s| format!(" · {s}"))
                    .unwrap_or_default(),
            ));
        }
        if q > 0 {
            o.push_str(&format!(
                "  {:width$}within quiet hours for {}\n",
                "",
                human_secs(q),
            ));
        }
    }

    let played: i64 = stretches(report).iter().map(|st| st.played()).sum();
    o.push_str(&format!("\n  total playback: {}\n", human_secs(played)));

    if !quiet.is_empty() {
        let total: i64 = report.spans.iter().map(|s| quiet_seconds(s, quiet)).sum();
        o.push_str(&format!("\nQuiet hours: {}\n", quiet.describe().join(", ")));
        o.push_str(&format!(
            "  playback inside quiet hours: {}\n",
            if total == 0 {
                "none".to_owned()
            } else {
                human_secs(total)
            }
        ));
    }

    o.push_str(&footer_text(integrity, report, quiet)?);
    Ok(o)
}

/// Greedy wrap. The terminal report is the one read in a narrow window.
pub(super) fn wrapped(s: &str, width: usize) -> Vec<String> {
    let mut out = vec![String::new()];
    for word in s.split_whitespace() {
        let line = out.last_mut().expect("never empty");
        if !line.is_empty() && line.chars().count() + 1 + word.chars().count() > width {
            out.push(word.to_owned());
        } else {
            if !line.is_empty() {
                line.push(' ');
            }
            line.push_str(word);
        }
    }
    out
}

pub(super) fn footer_text(
    integrity: &Integrity,
    report: &Report,
    quiet: &QuietHours,
) -> Result<String> {
    let mut o = String::new();
    // Beside the integrity notes rather than above the data: both are
    // statements about the record itself rather than about the evening.
    if let Some(line) = record_note(report, quiet)? {
        o.push_str("\nRecord\n");
        for chunk in wrapped(&line, 74) {
            o.push_str(&format!("  {chunk}\n"));
        }
    }
    o.push_str("\nIntegrity\n");
    if report.unreadable > 0 {
        o.push_str(&format!(
            "  WARNING: {} line(s) had an unreadable timestamp and were skipped\n",
            report.unreadable
        ));
    }
    o.push_str(&format!(
        "  chain {} ({} lines)\n",
        if integrity.ok() { "intact" } else { "BROKEN" },
        integrity.lines()
    ));
    for p in &integrity.problems() {
        o.push_str(&format!("  PROBLEM: {p}\n"));
    }
    if !integrity.out_of_order().is_empty() {
        o.push_str(&format!("  {OUT_OF_ORDER}\n"));
    }
    for p in &integrity.out_of_order() {
        o.push_str(&format!("    {p}\n"));
    }
    for (host, span, state) in anchor_runs(integrity) {
        o.push_str(&format!("  {host}  {span}: {state}\n"));
    }
    Ok(o)
}
