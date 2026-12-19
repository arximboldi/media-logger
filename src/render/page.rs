//! The html page: its shell and stylesheet, the filter bar, the spans
//! table, the footer -- and the pdf, which is this page printed.
//!
//! The timeline and the calendar are large enough to read on their own
//! and live beside this file; everything else the page is made of is
//! here, in the order the reader meets it.

use super::*;

// -------------------------------------------------------------------- pdf

pub(super) fn pdf(html_body: &str, path: &Path) -> Result<()> {
    let scratch = std::env::temp_dir().join(format!("media-logger-{}.html", std::process::id()));
    std::fs::write(&scratch, html_body)?;

    let out = std::process::Command::new("weasyprint")
        .arg(&scratch)
        .arg(path)
        .output();
    let _ = std::fs::remove_file(&scratch);

    match out {
        Ok(o) if o.status.success() => {
            eprintln!("wrote {}", path.display());
            Ok(())
        }
        Ok(o) => bail!(
            "weasyprint failed: {}",
            String::from_utf8_lossy(&o.stderr)
                .lines()
                .next()
                .unwrap_or("")
        ),
        Err(e) => bail!(
            "could not run weasyprint ({e}). Render --format html and print it, \
             or install weasyprint."
        ),
    }
}

/// The script behind the filter bar, the calendar and the timeline.
///
/// The tags are here because they are markup; what they wrap is
/// javascript, and lives in a file an editor can read as javascript.
pub(super) fn filters() -> String {
    format!(
        "\n<script>\n{}</script>\n",
        include_str!("assets/filters.js")
    )
}

/// Lets a reader see the page the other way round without changing what
/// the machine or the browser prefers.
///
/// Always present, unlike the filters and the hover readout: an instant
/// report has neither and is still a page someone reads. Inert in the
/// PDF, where the button is not drawn at all.
fn theme_switch() -> String {
    format!("<script>\n{}</script>\n", include_str!("assets/theme.js"))
}

/// Reads the gain at the cursor's position along a bar.
///
/// The marks are a couple of pixels wide at day scale, so they are far too
/// small to be hover targets themselves; the bar is the target and the
/// position within it selects the value. Inert in the PDF, which is why the
/// figures also appear in the table.
pub(super) fn hover() -> String {
    format!(
        "<div id=\"tip\" role=\"status\" aria-live=\"polite\"></div>\n\
         <script>\n{}</script>\n",
        include_str!("assets/hover.js")
    )
}

// ------------------------------------------------------------------- html

/// The page's stylesheet, with its generated colours filled in.
///
/// Static apart from those: the ramps and the series are computed from
/// the palette, and the tick ladder from the spacing. Substituted rather
/// than formatted, because inside a `format!` every one of the
/// stylesheet's own braces has to be written twice -- two hundred and
/// twenty-nine of them, to carry seven values -- and the file stops
/// being css that an editor can read.
pub(super) fn stylesheet() -> String {
    let mut css = include_str!("assets/report.css").to_owned();
    for (slot, value) in [
        (
            "{light_ramp}",
            RAMP_LIGHT
                .iter()
                .zip(RAMP_INK)
                .enumerate()
                .map(|(i, (c, ink))| format!("  --ramp-{i}: {c}; --ramp-ink-{i}: {ink};"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "{dark_ramp}",
            RAMP_DARK
                .iter()
                .zip(["#ffffff", "#ffffff", "#ffffff", "#0b0b0b", "#0b0b0b"])
                .enumerate()
                .map(|(i, (c, ink))| format!("    --ramp-{i}: {c}; --ramp-ink-{i}: {ink};"))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "{light_series}",
            SERIES_LIGHT
                .iter()
                .chain(&SHADES_LIGHT)
                .enumerate()
                .map(|(i, c)| {
                    format!(
                        "  --series-{n}: {c};\n  --series-{n}-soft: {};",
                        mix(c, PANEL_LIGHT, 0.20),
                        n = i + 1
                    )
                })
                .chain(std::iter::once(format!(
                    "  --series-other: {OTHER_LIGHT};\n  --series-other-soft: {};",
                    mix(OTHER_LIGHT, PANEL_LIGHT, 0.20)
                )))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        (
            "{dark_series}",
            SERIES_DARK
                .iter()
                .chain(&SHADES_DARK)
                .enumerate()
                .map(|(i, c)| {
                    format!(
                        "    --series-{n}: {c};\n    --series-{n}-soft: {};",
                        mix(c, PANEL_DARK, 0.28),
                        n = i + 1
                    )
                })
                .chain(std::iter::once(format!(
                    "    --series-other: {OTHER_DARK};\n    --series-other-soft: {};",
                    mix(OTHER_DARK, PANEL_DARK, 0.28)
                )))
                .collect::<Vec<_>>()
                .join("\n"),
        ),
        ("{tick_ladder}", tick_ladder().to_owned()),
        ("{tick_opacity}", tick_opacity().0.to_string()),
        ("{tick_opacity_print}", tick_opacity().1.to_string()),
    ] {
        css = css.replace(slot, &value);
    }
    css
}

pub(super) fn html(
    report: &Report,
    integrity: &Integrity,
    quiet: &QuietHours,
    scale: GainScale,
) -> Result<String> {
    let players = players_in(report);

    let mut o = String::new();
    o.push_str(&format!(
        r#"<!doctype html>
<html lang="en"><head><meta charset="utf-8">
<meta name="viewport" content="width=device-width,initial-scale=1">
<title>media-logger — {label} — {host}</title>
<style>
{style}</style></head><body>
<button id="theme" type="button" title="Switch between light and dark" aria-label="Switch between light and dark"><svg class="i-light" viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round"><circle cx="12" cy="12" r="4.5"/><path d="M12 2.5v2M12 19.5v2M2.5 12h2M19.5 12h2M5.2 5.2l1.4 1.4M17.4 17.4l1.4 1.4M18.8 5.2l-1.4 1.4M6.6 17.4l-1.4 1.4"/></svg><svg class="i-dark" viewBox="0 0 24 24" width="15" height="15" fill="none" stroke="currentColor" stroke-width="2" stroke-linejoin="round"><path d="M20 14.5A8.5 8.5 0 0 1 9.5 4a8.5 8.5 0 1 0 10.5 10.5z"/></svg></button>
<main>
<h1>Media playback log</h1>
<p class="sub">{label} · host <b>{host}</b>{quiet_note}</p>
"#,
        label = esc(&report.window.label),
        host = esc(&report.hosts.join(", ")),
        quiet_note = if quiet.is_empty() {
            String::new()
        } else {
            format!(" · quiet hours {}", esc(&quiet.describe().join(", ")))
        },
        style = stylesheet(),
    ));

    // -- opening state -----------------------------------------------------
    if opening_state_matters(report) {
        o.push_str("<h2>State at the start of the window</h2>\n");
        for (host, at) in &report.at_start {
            o.push_str(&format!("<p><b>{}</b><br>", esc(host)));
            let playing = at.playing();
            let standing = report.standing(host, &report.window.from);
            if standing == crate::query::Standing::Unrecorded {
                // "Nothing playing" is a claim about the room. With the
                // daemon down it is only a claim about the log.
                o.push_str("No record: the logger was not running.");
            } else if standing == crate::query::Standing::Asleep {
                // The state held is from before the machine slept.
                o.push_str("Asleep: the machine was suspended.");
            } else if playing.is_empty() {
                o.push_str("Nothing playing.");
            } else {
                o.push_str("Playing: ");
                o.push_str(
                    &playing
                        .iter()
                        .map(|p| {
                            esc(&format!(
                                "{} — {}",
                                crate::query::player_name(&p.player),
                                p.track.title.clone().unwrap_or_else(|| "(untitled)".into())
                            ))
                        })
                        .collect::<Vec<_>>()
                        .join(", "),
                );
            }
            if let Some(s) = &at.sink {
                o.push_str(&format!(
                    "<br>Output: {} ({}) at volume {} <span class=\"muted\">cubic</span>",
                    esc(s.description.as_deref().unwrap_or(&s.name)),
                    esc(s.device_api.as_deref().unwrap_or("?")),
                    s.effective()
                        .iter()
                        .map(|v| pct(cubic(*v)))
                        .collect::<Vec<_>>()
                        .join(" / "),
                ));
            }
            if let Some(as_of) = &at.as_of {
                o.push_str(&format!(
                    "<br><span class=\"muted\">state as of {}</span>",
                    esc(as_of)
                ));
            }
            o.push_str("</p>\n");
        }
    }

    if !report.window.instant {
        // Calendar first when there is one: it is the overview, and the
        // timeline below it keeps every detail rather than being replaced.
        o.push_str(&filter_bar(report, &players, quiet));
        o.push_str(&calendar(report, quiet, scale)?);
        o.push_str(&timeline(report, quiet, &players)?);
        o.push_str(&spans_table(report, quiet));
    }

    o.push_str(&footer_html(integrity, report, quiet)?);
    if !report.levels.is_empty() {
        o.push_str(&hover());
    }
    if !report.window.instant {
        o.push_str(&filters());
    }
    o.push_str(&theme_switch());
    o.push_str("</main></body></html>\n");
    Ok(o)
}

/// Multi-select filters over the dimensions a report actually has.
///
/// Inert in the PDF, which is right: these are for *finding* a window, while
/// the command line produces the document someone else reads.
pub(super) fn filter_bar(report: &Report, players: &[String], quiet: &QuietHours) -> String {
    let values = |pick: fn(&Span) -> String| -> Vec<String> {
        let mut v: Vec<String> = report
            .spans
            .iter()
            .map(pick)
            .filter(|s| !s.is_empty())
            .collect();
        v.sort();
        v.dedup();
        v
    };
    let mut whens: Vec<String> = report
        .spans
        .iter()
        .map(|s| when_of(s, quiet).to_owned())
        .collect();
    whens.sort();
    whens.dedup();

    let groups = [
        ("host", values(|s| s.host.clone())),
        ("player", values(|s| s.player.clone())),
        ("during", whens),
        (
            "device",
            values(|s| {
                s.sink_label
                    .clone()
                    .or_else(|| s.sink.clone())
                    .unwrap_or_default()
            }),
        ),
    ];

    // A dimension with one value filters nothing and is only clutter.
    let useful: Vec<_> = groups.iter().filter(|(_, v)| v.len() > 1).collect();
    // Volume is not a dimension with values to list but a threshold, and it
    // is worth offering wherever anything was measured at all.
    let levelled = report.spans.iter().any(|s| s.levels.is_some());
    if useful.is_empty() && !levelled {
        return String::new();
    }

    let mut o = String::from("<div class=\"filters\" id=\"filters\">");
    for (kind, vals) in useful {
        o.push_str(&format!(
            "<details class=\"pick\" title=\"Click a name to show only it, or everything \
             again. Shift-click, or use the box, to pick several.\">\
             <summary>{kind}<span class=\"count\"></span></summary><div>"
        ));
        for v in vals {
            // Players carry the colour their bars will have. The list is
            // built the same way the timeline builds its own, so the slots
            // line up rather than happening to agree.
            let swatch = if *kind == "player" {
                format!(
                    "<span class=\"swatch\" style=\"background:{}\"></span>",
                    series_var(players, v, false)
                )
            } else {
                String::new()
            };
            o.push_str(&format!(
                "<label><input type=\"checkbox\" data-kind=\"{kind}\" value=\"{0}\" checked>{swatch} {0}</label>",
                esc(v)
            ));
        }
        o.push_str("</div></details>");
    }
    if levelled {
        // A slider to find a level by eye and a box to state one exactly:
        // the first is how a reader asks "louder than about this", the
        // second how they ask for the figure they already have in mind.
        o.push_str(
            "<details class=\"pick vol\" id=\"volpick\" title=\"Show only playback that \
             reached at least this volume -- the loudest the span got, on the slider's \
             own scale.\">\
             <summary>volume<span class=\"count\"></span></summary>\
             <div class=\"volbox\">\
             <input type=\"range\" id=\"volrange\" min=\"0\" max=\"100\" step=\"1\" \
             value=\"0\" aria-label=\"minimum volume\">\
             <span class=\"volnum\"><input type=\"number\" id=\"volnum\" min=\"0\" \
             max=\"100\" step=\"1\" value=\"0\" aria-label=\"minimum volume\">%</span>\
             </div></details>",
        );
    }
    o.push_str(
        "<button id=\"clear\" hidden>clear filters</button>\
         <span id=\"shown\" class=\"muted\"></span></div>\n",
    );
    o
}

pub(super) fn spans_table(report: &Report, quiet: &QuietHours) -> String {
    let wide = multiday(report);
    let mut o = String::from("<h2>Playback</h2>\n");
    if report.spans.is_empty() {
        return o + "<p><b>Nothing played in this window.</b></p>\n";
    }
    let hostcol = report.hosts.len() > 1;
    // Each heading names its column to the stylesheet, which on a narrow
    // screen gives every column but the media a share of the width.
    o.push_str("<div class=\"scroll\"><table class=\"played\"><thead><tr>");
    if hostcol {
        o.push_str("<th class=\"c-host\">Host</th>");
    }
    o.push_str(
        "<th class=\"c-period\">Period</th><th class=\"c-duration\">Duration</th>\
         <th class=\"c-player\">Player</th><th>Media</th><th class=\"c-output\">Output</th>\
         <th class=\"c-volume\">Volume</th><th class=\"c-quiet nowrap\">Quiet hrs</th>\
         </tr></thead><tbody>\n",
    );
    let columns = 7 + usize::from(hostcol);
    let mut heading: Option<jiff::civil::Date> = None;
    for st in stretches(report) {
        let s = st.head();
        let q = st.quiet_seconds(quiet);
        // One heading per day, so the rows beneath it need carry no date at
        // all and their times line up as times. Only where there is more
        // than one day to separate: a single heading over the whole table
        // says nothing the report's own subtitle has not.
        if wide && heading != Some(st.start().date()) {
            heading = Some(st.start().date());
            o.push_str(&format!(
                "<tr class=\"daybreak\" data-day=\"{0}\"><td colspan=\"{columns}\">\
                 {1} <span class=\"muted\">{2}</span></td></tr>\n",
                s.start.date(),
                human_date(s.start.date()),
                s.start.strftime("%A"),
            ));
        }
        // The end repeats its date only when the span crosses midnight.
        let end = if st.start().date() == st.end().date() {
            hhmmss(st.end())
        } else {
            clock(st.end(), true)
        };
        // Linkify only http(s): a file:// link to someone else's machine
        // does nothing, while the path itself still identifies the file.
        let source = match s.url.as_deref() {
            Some(u) if u.starts_with("http://") || u.starts_with("https://") => {
                format!("<a class=\"src\" href=\"{0}\">{0}</a>", esc(u))
            }
            Some(u) if !u.is_empty() => format!("<span class=\"src\">{}</span>", esc(u)),
            _ => String::new(),
        };
        let parts = st
            .parts()
            .map(|p| format!("<span class=\"src\">{}</span>", esc(&p)))
            .unwrap_or_default();
        let media = format!("{}{source}{parts}", esc(&s.label()));
        let gain =
            st.levels()
                .map(|l| {
                    format!(
                    "<span>{}<u>max</u></span><span>{}<u>med</u></span><span>{}<u>min</u></span>",
                    pct(l.max), pct(l.median), pct(l.min)
                )
                })
                .unwrap_or_else(|| "—".into());
        o.push_str(&format!(
            "<tr data-host=\"{}\" data-player=\"{}\" data-device=\"{}\" data-date=\"{}\" \
             data-during=\"{}\" data-sustained=\"{}\" data-quiet=\"{}\" \
             data-played=\"{}\" data-vol=\"{}\" data-days=\"{}\">",
            esc(&s.host),
            esc(&s.player),
            esc(s.sink_label.as_deref().or(s.sink.as_deref()).unwrap_or("")),
            st.start().date(),
            st.during(quiet),
            st.sustained()
                .map(|v| format!("{v:.4}"))
                .unwrap_or_default(),
            q,
            st.played(),
            // The loudest this span reached. A threshold asks whether it
            // ever got that loud, which the peak answers and the sustained
            // figure cannot -- that is absent for anything under five
            // minutes, which is most of a record.
            st.levels()
                .map(|l| format!("{:.4}", l.max))
                .unwrap_or_default(),
            // What the row adds to each day it touches, so the calendar can
            // be told again from the rows a filter leaves: `date:played:
            // quiet`, in seconds, a day apiece.
            st.by_day(quiet)
                .iter()
                .map(|(date, played, hushed)| format!("{date}:{played}:{hushed}"))
                .collect::<Vec<_>>()
                .join(" "),
        ));
        if hostcol {
            o.push_str(&format!("<td class=\"muted\">{}</td>", esc(&s.host)));
        }
        o.push_str(&format!(
            "<td class=\"num\">{} –<span class=\"sub2\">{end}</span></td>\
             <td class=\"num\">{}</td><td>{}</td><td class=\"media\">{}</td><td class=\"muted\">{}</td>\
             <td class=\"num stack\">{gain}</td><td class=\"num {}\">{}</td></tr>\n",
            hhmmss(st.start()),
            st.duration(),
            esc(&s.player),
            media,
            esc(s.sink_label.as_deref().or(s.sink.as_deref()).unwrap_or("")),
            if q > 0 { "flag" } else { "" },
            if q > 0 {
                human_secs(q)
            } else {
                "—".to_owned()
            },
        ));
    }
    o.push_str("</tbody></table></div>\n");

    // Printed whether or not quiet hours are configured, and before the
    // quiet figure, which is a part of it.
    let played: i64 = stretches(report).iter().map(|st| st.played()).sum();
    o.push_str(&format!(
        "<p>Total playback: <b id=\"ptotal\">{}</b></p>\n",
        human_secs(played)
    ));

    let total: i64 = report.spans.iter().map(|s| quiet_seconds(s, quiet)).sum();
    if !quiet.is_empty() {
        o.push_str(&format!(
            "<p>Playback inside quiet hours: <b id=\"qtotal\" class=\"{}\">{}</b></p>\n",
            if total > 0 { "flag" } else { "" },
            if total == 0 {
                "none".to_owned()
            } else {
                human_secs(total)
            }
        ));
    }
    o
}

pub(super) fn footer_html(
    integrity: &Integrity,
    report: &Report,
    quiet: &QuietHours,
) -> Result<String> {
    let mut o = String::from("<footer>\n");
    // Beside the integrity notes rather than above the data: both are
    // statements about the record itself rather than about the evening.
    if let Some(line) = record_note(report, quiet)? {
        o.push_str(&format!("<p><b>Record.</b> {}</p>\n", esc(&line)));
    }
    o.push_str("<p><b>Integrity.</b> ");
    o.push_str(&format!(
        "Hash chain <b>{}</b> over {} lines. ",
        if integrity.ok() { "intact" } else { "BROKEN" },
        integrity.lines()
    ));
    o.push_str("Each line hashes the literal bytes of the one before it, continuing across day boundaries. Closed days are timestamped by two independent authorities.</p>\n");
    for p in &integrity.problems() {
        o.push_str(&format!("<p class=\"flag\">{}</p>\n", esc(p)));
    }
    let jumps = integrity.out_of_order();
    if !jumps.is_empty() {
        o.push_str(&format!("<p>{OUT_OF_ORDER}</p>\n<ul class=\"muted\">"));
        for p in &jumps {
            o.push_str(&format!("<li>{}</li>", esc(p)));
        }
        o.push_str("</ul>\n");
    }
    o.push_str("<table><tbody>\n");
    for (host, span, state) in anchor_runs(integrity) {
        o.push_str(&format!(
            "<tr><td class=\"num\">{}</td><td class=\"muted\">{}</td><td>{}</td></tr>\n",
            esc(&span),
            esc(&host),
            esc(&state)
        ));
    }
    o.push_str("</tbody></table>\n");
    let stamp = |z: &Zoned| z.strftime("%d-%m-%Y %H:%M:%S %:z").to_string();
    o.push_str(&format!(
        "<p class=\"muted\">Generated {} · window {} to {} · quiet hours {}. Volumes are the cubic figure a slider displays; the log keeps the linear sink gain itself.</p>\n",
        stamp(&Zoned::now()),
        stamp(&report.window.from),
        stamp(&report.window.to),
        if quiet.is_empty() { "none".to_owned() } else { esc(&quiet.describe().join(", ")) },
    ));
    o.push_str("</footer>\n");
    Ok(o)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A machine that boots with its hardware clock reset writes a day file
    /// dated wherever that clock stood, and a whole-tree window then opens
    /// there. The timeline drew only the window's first 400 days and so
    /// stopped before any real playback, and the calendar drew every empty
    /// month between.
    #[test]
    fn a_stray_early_day_does_not_hide_the_record() {
        use crate::event::{Event, FullBeat, PlayerState, Track};
        use jiff::tz::TimeZone;

        let dir = tempfile::tempdir().unwrap();
        let at = |y: i16, m: i8, d: i8, h: i8, s: i32| {
            jiff::civil::date(y, m, d)
                .at(h, 0, 0, 0)
                .to_zoned(TimeZone::UTC)
                .unwrap()
                .checked_add(jiff::Span::new().seconds(s))
                .unwrap()
        };
        let beat = |playing: bool| {
            Event::Heartbeat(Box::new(FullBeat {
                players: if playing {
                    vec![PlayerState {
                        player: "mpd".to_owned(),
                        identity: None,
                        status: "Playing".to_owned(),
                        player_volume: Some(1.0),
                        position_us: Some(0),
                        track: Track {
                            title: Some("Track".to_owned()),
                            ..Track::default()
                        },
                    }]
                } else {
                    Vec::new()
                },
                streams: Vec::new(),
                sink: None,
                state: format!("{playing}"),
                beats: 1,
                since: String::new(),
                every_s: None,
            }))
        };
        // Ten minutes of playback, beating every twenty seconds.
        let session = |log: &mut crate::log::Log, d: i8| {
            for s in (0..600).step_by(20) {
                log.append(&beat(true), &at(2026, 10, d, 20, s)).unwrap();
            }
        };
        {
            let (mut log, _) =
                crate::log::Log::resume(dir.path(), "h", &at(2026, 10, 20, 20, 0)).unwrap();
            session(&mut log, 20);
        }
        {
            // Restarted with the clock reset a year and more back, which is
            // then corrected.
            let reset = at(2025, 1, 1, 1, 0);
            let (mut log, _) = crate::log::Log::resume(dir.path(), "h", &reset).unwrap();
            log.append(&beat(false), &reset).unwrap();
            session(&mut log, 21);
        }

        let hosts = ["h".to_owned()];
        let window =
            crate::query::parse_when("2025-01-01..2026-10-21", &at(2026, 10, 22, 12, 0)).unwrap();
        let integrity = crate::query::integrity(dir.path(), &hosts, &window).unwrap();
        let report = crate::query::build(
            dir.path(),
            &hosts,
            window,
            &crate::query::Hearing::default(),
        )
        .unwrap();
        let page = html(&report, &integrity, &QuietHours::default(), GainScale::Auto).unwrap();

        assert!(page.contains("class=\"bar\""), "the playback is drawn");
        assert!(
            !page.contains("data-date=\"2025-06-15\""),
            "a stretch of months with no record is not drawn day by day"
        );
        assert!(
            page.contains("January 2025 – September 2026"),
            "but it is named, so the reader sees what the window spans"
        );
    }

    /// A month is collapsed only when nothing in it played. A single sample
    /// of playback with no level has no duration and no peak, and its month
    /// was folded into "no record" while the timeline drew it.
    #[test]
    fn a_month_with_any_playback_keeps_its_grid() {
        use crate::event::{Event, FullBeat, PlayerState, Track};
        use jiff::tz::TimeZone;

        let dir = tempfile::tempdir().unwrap();
        let noon = jiff::civil::date(2026, 3, 10)
            .at(12, 0, 0, 0)
            .to_zoned(TimeZone::UTC)
            .unwrap();
        {
            let (mut log, _) = crate::log::Log::resume(dir.path(), "h", &noon).unwrap();
            let playing = PlayerState {
                player: "mpd".to_owned(),
                identity: None,
                status: "Playing".to_owned(),
                player_volume: None,
                position_us: None,
                track: Track::default(),
            };
            log.append(
                &Event::Heartbeat(Box::new(FullBeat {
                    streams: Vec::new(),
                    players: vec![playing],
                    sink: None,
                    state: "one".to_owned(),
                    beats: 1,
                    since: String::new(),
                    every_s: None,
                })),
                &noon,
            )
            .unwrap();
        }

        let hosts = ["h".to_owned()];
        let window = crate::query::parse_when("2026-02-01..2026-03-31", &noon).unwrap();
        let integrity = crate::query::integrity(dir.path(), &hosts, &window).unwrap();
        let report = crate::query::build(
            dir.path(),
            &hosts,
            window,
            &crate::query::Hearing::default(),
        )
        .unwrap();
        assert!(!report.spans.is_empty(), "the sample is playback");
        let page = html(&report, &integrity, &QuietHours::default(), GainScale::Auto).unwrap();
        assert!(page.contains("<caption>March 2026"), "its month is drawn");
        assert!(
            page.contains("<p>February 2026</p>"),
            "the empty one is not"
        );
    }

    /// Forcing a theme has to set every token that following the system
    /// sets, the calendar's ramp included.
    ///
    /// It set all but that one. Nothing showed it while nothing set
    /// `data-theme`: the ramp was emitted twice into the media query and
    /// not at all into the block beside it. The switch in the corner sets
    /// `data-theme`, and a forced-dark page drew a dark surface under a
    /// light ramp -- pale blue cells on a dark calendar.
    #[test]
    fn forcing_a_theme_sets_the_whole_palette() {
        let css = stylesheet();
        let block = |open: &str| {
            let at = css
                .find(open)
                .unwrap_or_else(|| panic!("no {open} in the stylesheet"));
            let rest = &css[at + open.len()..];
            rest[..rest.find("\n}").expect("unclosed block")].to_owned()
        };

        let forced = block(":root[data-theme=\"dark\"] {");
        let followed = block(":root:not([data-theme=\"light\"]) {");
        for token in [
            "--surface:",
            "--ink:",
            "--ramp-0:",
            "--ramp-ink-0:",
            "--series-1:",
        ] {
            assert!(
                forced.contains(token),
                "forcing dark leaves {token} at whatever the light theme said"
            );
            assert!(
                followed.contains(token),
                "following the system misses {token}"
            );
        }
        // And says each of them once. The ramp was in there twice.
        for token in ["--ramp-0:", "--series-1:"] {
            assert_eq!(followed.matches(token).count(), 1, "{token} repeated");
            assert_eq!(forced.matches(token).count(), 1, "{token} repeated");
        }
    }
}
