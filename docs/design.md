# media-logger — design

- **Status:** accepted
- **Implementation:** Rust; phases 1–6 complete
- **Date:** 2026-10-22
- **Author:** Juan Pedro Bolívar Puente

## Context

A neighbour has made unspecific noise complaints and has implied she is keeping
a *Lärmprotokoll*. If those complaints ever become specific — a date, a time, an
allegation of volume — there is currently no way to answer them with anything
but memory.

This tool keeps a continuous, tamper-evident record of what media was played on
my machines, through which output device, and at what volume setting, so that a
specific allegation can be met with a specific answer: either *nothing was
playing then*, or *this was playing, at this setting, and here is the setup
reproduced and measured*.

The log is written for an audience that is not me: a landlord, a lawyer,
possibly a court. That shapes two requirements that a personal listening log
would not have — it must be credible as a record produced at the time, and it
must be complete enough to *reproduce* the conditions it describes.

### What the log must be able to answer

| Allegation | What answers it |
| --- | --- |
| "There was loud music on the night of the 3rd at 23:40." | Heartbeat records showing no player active in that window. |
| "It is loud every evening." | Timeline across weeks showing playback distribution against Ruhezeiten. |
| "The music on the 3rd was unbearably loud." | Track, output device, and volume for that moment — reproduced and measured with an SPL meter under controlled conditions. |
| "You wrote this log afterwards." | Hash chain anchored to an RFC 3161 timestamp from a third party, dated before the dispute. |

### What it explicitly cannot do

It cannot establish what the sound level was at the neighbour's wall at the
time. Nothing short of a calibrated measurement in her flat could, and that is
not something this tool attempts. It establishes *what was played and how*, from
which the conditions can be rebuilt and then measured.

## Non-goals

These were considered and deliberately rejected. They are recorded here so they
are not silently reintroduced later.

**Continuous loudness measurement.** An earlier design sampled RMS/LUFS from the
sink monitor. Rejected: digital sink level is a deterministic function of
(track, volume, sink), all of which are already logged, so it carries no
independent information. It also cannot be converted to room SPL without a
calibrated measurement, which makes it unanchorable — a stream of numbers whose
scale nobody can interpret. Reproduction with a real SPL meter is strictly
better evidence. Dropping it also removes any audio capture from the design,
and with it the §201 StGB exposure of recording in a shared building.

**Per-application audio stream logging.** PipeWire sees every stream — Telegram
notifications, Slack pings, video calls. Those are not what generates
complaints, and logging them produces a detailed record of private
communications activity for no evidentiary gain. Scope is deliberately limited
to media playback as reported via MPRIS.

**Any capture of audio samples.** Only metadata and numeric settings are stored.
No audio is recorded or kept. One exception is read and let go: the samples of a
stream no media player accounts for pass through the daemon's memory so it can
log one bit, whether the stream made any sound since the beat before (see
*Streams are listened to*). No sample, level or buffer outlives the beat, and
nothing from a microphone is ever read.

## Architecture

Three sources feed one append-only log.

```
  MPRIS (D-Bus session bus)        PipeWire (pw-dump)         wall clock
   player appear/disappear          default sink identity       heartbeat
   playback status                  sink volume (linear)        every 20s
   track metadata                   device API / BT profile
   player-stage volume
            │                              │                        │
            └──────────────┬───────────────┴────────────────────────┘
                           ▼
                   event normalisation
                           ▼
         append-only JSONL  +  SHA-256 hash chain
                           ▼
              daily rollover → RFC 3161 timestamp
                           ▼
                    query / report CLI
```

### MPRIS watcher

The primary sensor. Watches the session bus directly — **not** via `playerctld`,
which exposes only the currently active player and would silently drop a second
player running at the same time.

- At startup, `ListNames` and attach to every existing `org.mpris.MediaPlayer2.*`.
- Subscribe to `NameOwnerChanged` to catch players appearing and disappearing.
- Per player, subscribe to `PropertiesChanged` on `org.mpris.MediaPlayer2.Player`.

Two MPRIS behaviours to handle explicitly:

- `Position` is excluded from `PropertiesChanged` by the specification. It must
  be fetched with an explicit `Get` — done at heartbeat time, not polled tightly.
- Some players emit metadata changes without a corresponding status change.
  Treat metadata and status as independent streams.

**Player coverage, verified on this machine (2026-10-22):**

| Player | MPRIS | Note |
| --- | --- | --- |
| mpd (via mpdris2-rs) | yes | currently the only player on the bus |
| VLC 3.0.23 | yes | `libdbus_plugin.so` present; metadata sparse for untagged files |
| SMPlayer 25.6.0 | yes, gated | binary exports `Mpris2`, `use_mpris2`; must be enabled in Interface preferences |
| Zen / Firefox | yes | `media.hardwaremediakeys` unset → default enabled |
| Chromium | yes | enabled by default on Linux |
| **mpv 0.41.0** | **no** | **`mpv-with-scripts` has an empty scripts dir and no mpris references — currently invisible to the logger** |

The mpv gap is a prerequisite, not a future improvement. Fix:

```nix
mpv-unwrapped.wrapper { scripts = [ pkgs.mpvScripts.mpris ]; }
```

### PipeWire state sampler

Secondary. Sampled on demand — at each MPRIS event and at each heartbeat — not
streamed continuously. `pw-dump` emits JSON; no PipeWire bindings are required.

Captures: default sink `node.name`, `channelVolumes`, `mute`, `device.api`, and
for Bluetooth sinks the MAC and active profile.

**Sampled, not subscribed — and the log must not imply otherwise.** The sink is
read at playback events and at heartbeats, so `sink_changed` carries the time
the change was *detected*, bounded by the heartbeat interval, not the time it
occurred. A volume change that happens and reverts between two samples leaves
no trace at all. In a record meant to withstand being picked at, implied
precision that is not there is a liability, so this is stated rather than left
to be inferred.

The volume in force at any moment is therefore carried on **every** `playback`
and full `heartbeat` record, not only on `sink_changed`. The setting when a
track started is exactly what reproduction needs, and a transition-only event
would not record it.

Subscribing via `pw-mon` would make the timestamps mean what they appear to
mean, and is the natural way to close this if the 20s window proves too wide.

### Event log

Append-only JSONL, one file per day per host, with a SHA-256 chain across lines
and across day boundaries. See [Log layout](#log-layout).

### Integrity anchoring

Daily rollover computes the chain head and obtains an RFC 3161 timestamp token
from a third-party TSA. See [Integrity](#integrity).

### Query / report CLI

Reads the JSONL, verifies the chain, reconstructs state at a point in time, and
renders. A read-only consumer of the log — never a writer.

## Event schema

JSONL. One event per line. Every line carries `prev`, the SHA-256 of the
previous line's exact bytes.

```json
{
  "v": 1,
  "ts": "2026-10-22T23:14:07.221+02:00",
  "ts_utc": "2026-10-22T21:14:07.221Z",
  "host": "ce2",
  "type": "playback",
  "data": { },
  "prev": "9f2c…"
}
```

`v` is the schema version. Consumers must ignore unknown fields in `data` and
unknown `type` values, so new event types can be added without invalidating
older logs or breaking existing readers.

Both local and UTC timestamps are recorded. Ruhezeiten are local-wall-clock
boundaries, so local time is what matters for reporting; UTC disambiguates the
repeated hour at the DST transition, which is exactly the kind of detail an
opposing reading would pick at.

### Event types

| `type` | Emitted when | Key fields |
| --- | --- | --- |
| `playback` | Track, status, or volume changes | `player`, `status`, `track`, `player_volume`, `sink` |
| `heartbeat` | Every 20s; a run of unchanged beats is one line, rewritten | `players[]` (empty when idle), `streams[]` (each with its `serial`, and `sounding` once measured), `sink`, `state`, `beats`, `since`, `every_s` |
| `player_appeared` / `player_gone` | Bus name acquired / lost | `player`, `bus_name` |
| `sink_changed` | A sample differs from the previous one | `sink`, `previous`. Timestamp is **detection** time, not occurrence — see below |
| `daemon_start` / `daemon_stop` | Service lifecycle | `version`, `reason` |
| `clock_wait` | After `daemon_start`, when startup found the clock behind the newest record and held off writing | `read`, `last_record`, `waited_s`, `ended` (`clock_passed`, `synchronized` or `gave_up`) |
| `suspend` | logind announces a sleep; written while a delay lock holds it back | — |
| `resume` | The kernel's clocks show the machine slept; first line after waking | `asleep_s` |
| `rollover` | Day boundary | `chain_head`, `line_count`, `date` |
| `anchor` | Timestamp token obtained | `chain_head`, `tsa`, `stamped_at`, `queued` |
| `chain_restart` | No prior chain head found at startup | `reason`, `last_known_head` (if any) |

### Heartbeats

The heartbeat is the load-bearing design element, and the reason the log can
prove a negative.

With change-events only, a gap in the file is ambiguous — it could mean silence,
or it could mean the daemon was dead. "Nothing was playing at 23:40" is the most
valuable claim this log can support, and only a positive record saying *the
logger was alive at 23:40 and nothing was playing* supports it. `daemon_start`,
`daemon_stop`, `suspend`, and `resume` close the remaining gaps.

#### Collapsing runs into one rewritten line

A run of unchanged beats is a single line, replaced in place as the run
grows, naming how many samples it stands for and when it began:

```json
{"type":"heartbeat","data":{"players":[],"sink":{…},"beats":15,"since":"…23:40:00+02:00","every_s":20}}
```

Fifteen identical lines said no more than one line saying *fifteen samples,
no change*, and cost fifteen times as much to keep. Because the line is
rewritten on every beat, the log is never more than one interval behind: a
crash costs a single beat, not the run. ~24 KB/day against ~2.37 MB/day when
every beat was its own line, with the same 20s resolution and one parameter
instead of two.

**Only the open day's last line is ever rewritten**, and only while it is
still the last line — any other event appended after it ends the run. A
closed day is immutable, and closed days are what get stamped.

An intermediate design wrote a fresh line every N seconds and collapsed
whatever had happened in between. It was discarded: it lost up to N seconds
of liveness to a crash, and it needed a second interval to tune, which made
the timing harder to reason about for no gain.

A run is also capped at an hour, in code rather than configuration. A crash
during the replacing write corrupts that line and takes the run with it —
the window is one `write` wide and the risk small, but an unbounded run
would put a whole undisturbed night in a single line. An hourly ceiling caps
what one mishap can cost, for 24 lines a day.

**A run also ends at a silence.** The line is a claim — this many samples,
this far apart, nothing changed — and a sample that arrives more than three
intervals late cannot be part of it, whatever state it reports. It opens a
new line, and the hole between the two is there to be read. The interval is
written into the line as `every_s` for the same reason: `beats` and `since`
give the interval only by division, and only for a run nothing interrupted,
which is the one thing a reader could not check. Both the hour and the
silence are measured on the wall clock. They were first measured on the
monotonic one, which stops while the machine is suspended and so saw a
night's sleep as no time at all — see Phase 7.

#### Is a rewritten line still evidence?

Rewriting was initially rejected on the grounds that *"every line, once
written, never changes"* is a simple claim a lay reader can check, and
caveating it costs credibility.

That reasoning does not survive contact with what the log already does.
`resume` truncates a damaged trailing line after a crash, and the open day is
appended to continuously — the tail was never immutable. The claim that
actually carries weight is narrower and still exactly true: **a day, once
closed and stamped, never changes.** Rewriting the open tail does not touch
it, and the chain still detects any edit to a line that is no longer last,
which is every line that matters.

## Log layout

```
<logs-root>/<host>/2026-10/2026-10-22.jsonl
                           2026-10-22.dfn.tsr
                           2026-10-22.digicert.tsr
```

Monthly directories keep a browsable ~30 entries each and make a month the
natural unit to archive or hand over. All components are zero-padded so
lexicographic order is chronological order.

**Host is the top level** because each host runs its own daemon with its own
independent hash chain; they cannot share a namespace. It also makes each
host's tree self-contained for verification.

**The date is spelled in full in the filename**, redundantly with the
directory. These files get detached from their context — attached to an email,
handed to a lawyer, quoted in a reply to the landlord — and `22.jsonl` means
nothing on its own.

**Timestamp tokens sit beside the log, not in a separate tree.** Browsing a
month shows each day with its proof, and extracting a day for a third party is
then copying adjacent files rather than remembering to fetch the proof from
somewhere else. A proof that is easy to leave behind gets left behind.

**No per-run file suffix.** Restarts are recorded *in* the log as
`daemon_stop` / `daemon_start` with heartbeats bracketing the gap; a filename
cannot say why the daemon stopped, and encoding runs in the name would
duplicate that for nothing. A suffix would also break chronological sorting —
`-` (0x2D) sorts before `.` (0x2E), so `22-2.jsonl` precedes `22.jsonl`, which
would make an intact chain look corrupt. The daemon appends to the day's file
across restarts, reading the last line's hash on startup. A partial line left
by a crash is detected and truncated at startup rather than starting a new
file. A whole record that lost only its newline -- the line and the newline are
two writes -- is finished instead, since the record was written and the chain
hashes it without the newline.

Files are named by **local** date, since Ruhezeiten are local-wall-clock
boundaries. The October DST file therefore contains 25 hours and the March one
23; `ts_utc` on each record disambiguates the repeated hour.

### Replication

`<logs-root>` lives in a Syncthing share, which gives offsite replication and
makes cross-host reporting a local read.

**One Syncthing folder per host tree**, configured *Send Only* on the host that
owns it and *Receive Only* everywhere else. One folder covering all hosts would
also work, but per-host folders make it structurally impossible for one machine
to alter another's records — worth having for an archive whose value depends on
not having been edited. It also removes conflict files entirely, since exactly
one writer exists per folder.

Enable **staggered versioning** on the receive-only replicas. If a file is ever
altered, the prior version survives on another machine, independently of the
hash chain.

**Syncthing is replication, not integrity and not backup.** A deletion
propagates. Integrity rests entirely on the hash chain and the RFC 3161
anchors; Syncthing only ensures the record exists in more than one place and is
convenient to read from either.

The current day's file changes on every heartbeat, so it re-syncs about once a
minute. Syncthing transfers only changed blocks, so an append costs little.

### No durable local state

**The log tree is the only durable state.** `$XDG_STATE_HOME/media-logger/`
holds a lock file to prevent two daemons writing one tree, and nothing else.
Losing or resetting it costs nothing.

Two things that look like they need storing do not:

- **The chain head** is the hash of the last line of the most recent log file.
  Reading one line at startup is free. A cached copy would buy nothing and
  introduce a failure mode where losing it silently restarts the chain —
  indistinguishable from tampering.
- **Pending anchors** are any `YYYY-MM-DD.jsonl` without a matching `.tsr`
  beside it. The filesystem already records this; a queue file would duplicate
  it and could disagree with it.

Deriving both from the tree means there is no second source of truth to fall
out of sync with the first.

### Losing the log tree

Disk restore, an unmounted share, a fresh host. The anchors make this bounded
rather than catastrophic: each day's head is timestamped independently, so
every previously anchored day stays fully verifiable on its own. The chain
links days for ordering, but losing continuity does not retroactively weaken
what was anchored before the gap.

**A discontinuity is declared in-band.** With no prior head, the first line is a
`chain_restart` event recording the reason. Verification then reports *"chain
restarted 2026-11-03, prior segment anchored through 2026-11-02"* rather than
*"corrupt"*. The gap is visible either way, so there is nothing to gain by
hiding it — an unexplained break invites suspicion, a declared one is just
history.

**A missing `<logs-root>` is created, and the creation is recorded.** An earlier
draft refused to start, on the theory that an unmounted share is
indistinguishable from a fresh install. That guard defends against a failure
this deployment does not have: a Syncthing folder is a plain directory that
persists on disk, with no mount step to race, and each host owns its own
subtree Send Only so its history never waits on a receive. Refusing would mean
a machine logs nothing until somebody notices — and nobody checks a logger
until they need it, which is exactly too late.

What matters is not avoiding a fresh start but avoiding a *silent* one. Both a
created root and a missing host subtree begin at genesis with a logged
`chain_restart` naming which it was, so `verify` reports a declared
discontinuity. A root that exists but is not a directory is still refused,
since that is a configuration error rather than a first run.

Sync lag cannot cause a spurious restart: the daemon writes only its own host
subtree, which is Send Only, so that tree is always locally authoritative and
never awaiting a receive. Only real local data loss can trigger a restart.

## Reproduction fidelity

Because reproduction is the evidentiary mechanism, the log must capture
everything needed to rebuild the conditions exactly. Four ways that silently
breaks:

**Reports speak the cubic scale; the log keeps the linear float.** The two
jobs are different. The log's job is to hold what PipeWire reported, in the
scale PipeWire reported it in, named — that is the record, and it does not
move. A report's job is to be read against the UIs the reader has in front
of them, all of which are cubic, so a report that printed `0.008` was
inviting its reader to drag a slider to 1% for a level that was a fifth of
the way up. Every rendered figure is converted once, at the top of
`render`, rather than at each of the dozen places one is printed: a single
one left in the other scale is exactly the eighteen-decibel mistake. The
JSON field is `gain_cubic`, renamed from `gain_linear` rather than
quietly changed, since a field whose name states its scale must not be
left lying about it.

**Programs that are not on the bus.** MPRIS sees only the programs that
choose to announce themselves. Mixxx does not; nor do games, nor anything
driving the audio API directly. A log built from the bus alone calls those
evenings silent — which is precisely the inference the heartbeat exists to
stop a reader from drawing, arriving by a different route than an unrunning
daemon.

PipeWire sees every stream, and `pw-dump` was already being read in full
and discarded but for the sink, so the fix costs no new subprocess and no
new dependency. Each beat records the programs sending audio that no player
accounts for.

- **Running streams only.** A node stays in the graph while its program is
  open and silent. Recording an idle one would say Mixxx was playing
  whenever Mixxx was running — the mirror of the omission being fixed.
- **De-duplicated by pid, not by name.** The node names the stream; the
  client behind it carries `application.process.id`, and the bus will give
  the pid behind a player name. So "already accounted for" is an identity
  test rather than a guess at matching `org.mpris.MediaPlayer2.firefox
  .instance_1_181` against an application called "Firefox". The pid is
  asked for each beat rather than remembered: a stale one would silence a
  stream that had taken the number over.
- **Kept apart in the log, merged in the report.** `streams` sits beside
  `players` because the two are different evidence from different sources,
  and a reader must be able to tell which one spoke. A stream says a binary
  was emitting audio; it has no title, artist or trackid. The merge happens
  in `query`, at the boundary where a log becomes a report, under one
  player named `generic` with the program as the media — one name because
  the filter row would otherwise grow an entry for every utility that ever
  made a sound, and the colour slots run out at three.
- **The stream's own volume is recorded and not used.** Every stream has a
  gain of its own, and the effective level is still the sink's. Multiplying
  two stages is the mistake this log has already paid for once.

What it cannot do: a stream is sampled at the beat, not evented like a
player, so a short sound may be missed entirely and every stream-derived
span has beat-width edges. For the question this log is built to answer —
how loud, how late — that is enough.

#### Streams are listened to

Running is not sounding. PipeWire calls a stream running while its program
keeps it open, and a browser tab holding an audio context open sends zeros
for as long as the tab is open: a progress page on `ce3` was logged as ten
hours of playback through a night, five of them in quiet hours, and of the
33.7 hours of streams in the tree by December 29.5 were Zen's.

So the daemon taps each stream no player accounts for — `pw-record` on the
stream's node, the way a mixer's per-stream meter does — and keeps only the
loudest sample since the last beat. Each beat writes `sounding` beside the
stream: whether that peak reached -70 dBFS, far below anything audible and
far above the exact zeros this is for. The bit, not the level, because a
level that changes every beat would break every run of beats into lines,
and because the sink's level is what says how loud. `sounding` is in the
beat's fingerprint, so a stream falling silent ends a run.

- **Continuous, not a glance.** The agreed shape had been a look of a
  graph cycle or two each beat. A glance lands on the pause in a call or
  the quiet bar of a track and logs a stream that sounded as one that did
  not — the one error a log like this cannot make — and needed several
  silent beats in a row before believing it. Listening across the whole
  interval answers the question the beat asks: was there any sound since
  the last one. The same samples pass through either way, and in either
  none is kept.
- **Full rate and both channels.** At a lower rate what sits above half of
  it is filtered out, and one channel sums a signal in opposite phase to
  nothing; both would log sound as silence.
- **Never anything but its stream.** The meter is told never to fall back
  to a default source and never to follow its stream elsewhere, and is
  passive, so listening never keeps a stream's graph running. Each beat the
  graph is asked what feeds it: a reading counts only if every link into
  the meter comes from its stream's node, and a meter fed by anything else
  is stopped. A meter whose target is gone links to nothing, which was
  checked by pointing one at a serial that did not exist.
- **Unmeasured is not silent.** A stream's first beat comes before its meter
  has heard anything, and every stream logged before the daemon listened was
  never measured. Those carry no `sounding` at all.
- **A reading is about the interval before its beat.** The meter can only
  say what it has heard, so `sounding` at a beat covers the twenty seconds
  that ended there. A report reads a stream's state at a beat from the
  *next* beat's reading — inside a run of beats that is the run's own, at a
  run's last beat it is the next line's, where the daemon ran on into it
  with nothing between that ends watching. Read the other way, a stream
  heard up to 20:00:20 and silent after was "playing" at 20:00:30. Where
  the next beat has the stream but did not hear it — its meter failed, or
  was not linked — the interval is unmeasured: an earlier reading is not
  evidence about it. Where the next beat does not have the stream at all —
  it ended, or the daemon stopped — this is the stream's last sample, and
  its own reading stands: it is what the interval before held, which is
  what a span ending there measures. A stream's first beat is measured this
  way too. To have that next beat, a report reads past the end of its
  window as far as the first heartbeat after its last line, not just the
  first line past it — and not to the first heartbeat stamped past it,
  which a clock set back can put before the window's own lines.
- **Each reading is put back with its own stream.** A call in a browser tab
  can open two streams from one process under one title — the logs hold
  Meet and Teams calls that did — and one may sound while the other does
  not. Each is logged with its PipeWire `object.serial`, which is what its
  meter is keyed by, and a report pairs a beat's streams with the next
  beat's by serial. Lines written before serials were logged have none, and
  there streams that look alike are paired off one to one in order. The
  serial is part of the fingerprint, so a stream reopened as it was ends a
  run: a run's line is rewritten with its latest beat, and a run that went
  on across the reopening would hand the old stream's beats to the new
  serial, leaving the beat before the run with nothing to pair with.
- **Believed only against the graph as it is.** When `pw-dump` fails, the
  last sink and streams are kept but not the last word on what feeds each
  meter, so no reading is believed that beat.

Reports count a stream only where it was heard to sound (`show --streams
measured`, the default). One heard to be silent is never playback. One never
measured is left out but totalled per program, and every format says how
long each program held a stream open that the logger did not listen to — a
program seen at a single beat as "one sample", and, asked about a moment,
which programs had one open then — and that `--streams all` counts them,
so leaving them out does not leave a silence where an evening of Mixxx was.

**1. Volume scale.** PipeWire's `channelVolumes` is *linear gain*; every UI
displays a *cubic* scale. They agree only at unity, which is why the discrepancy
is easy to miss — a slider at "50%" is `0.125` linear. Store the raw linear
float and record the scale explicitly. Logging a percentage and later
reproducing by dragging a slider to that percentage can be off by ~18 dB.

This includes readouts that are not on this machine at all: a Bluetooth
speaker's own front panel is a cubic UI like any other. `wpctl` is too — it
prints the cube root, so comparing `wpctl` output against `channelVolumes`
compares two different scales.

**2. Two gain stages, multiplied.** The player has its own volume (mpd's
`volume`, mpv `--volume`, VLC's slider, a browser tab's) and the sink has
another. MPRIS reports the first, PipeWire the second. Either alone reproduces
wrong. Capture both.

**3. Track identity.** Title and artist are ambiguous — the same work exists in
masters that differ substantially in level. Record `xesam:url` and
`mpris:trackid` alongside the human-readable tags. For streamed content capture
the URL/ID, accepting that it may rot.

**4. Sink identity and chain state.** Record the stable `node.name`
(`alsa_output.usb-Focusrite_...`), never the node index, which changes across
reboots. For Bluetooth record MAC and profile — `a2dp-sink` versus headset is a
large level difference. Also record mpd's `replaygain` mode: it is off today, but
if enabled the output level becomes track-dependent and reproduction breaks
without any visible change to the logged volume.

The current gain chain on `ce2` is clean — no EasyEffects, no filter chains, mpd
replaygain unset. If a DSP stage is ever added it must be captured, or
reproduction silently diverges.

### A note on the two machines

`ce2` runs a Focusrite Scarlett 4i4 in pro-audio mode: PipeWire volume is pinned
at `1.00` and loudness is governed by the analog monitor knob, which is
invisible to software. On that host the logged volume is **not** informative
about loudness, and reproduction requires the knob position to be noted
manually.

The primary machine uses Bluetooth speakers, where AVRCP absolute volume maps
the software volume onto the speaker's own gain. There the logged volume is
meaningful — measured on 2026-10-22 against a Teufel ULTIMA 25, where the
logged linear gain, the AVRCP step and the speaker's own display all agree
(see the correction under 6a). PipeWire applies no gain of its own on that
path, so what is logged is the setting the speaker is attenuating by.

The same recorded "60%" therefore means different things on the two hosts —
which is why `host` and `device.api` are mandatory fields on every record.

## Integrity

A hash chain alone proves nothing against the person who holds all the inputs —
it can always be recomputed. Its value is entirely in anchoring the head to a
third party. The chain is therefore kept cheap; the anchoring is where the
evidentiary weight sits.

### Chain

Each line's hash is SHA-256 over its **exact on-disk UTF-8 bytes**, excluding
the trailing newline. The next line's `prev` is that hash.

Hashing the literal bytes rather than a re-serialised object avoids
canonicalisation entirely — no stable key ordering to maintain, no separator
conventions to preserve across versions, and no risk of the verifier disagreeing
with the writer about a log that is in fact intact. It also decouples the chain
from the schema, so new fields never affect verification.

The chain **crosses day boundaries**: the first line of each day carries the
last hash of the previous day. Per-file hashes would not detect the deletion of
an entire inconvenient day; a continuous chain does.

Each append is `fsync`'d. A hole torn in the chain by a power cut is
indistinguishable from tampering, and that is not a conversation worth having.

Verification follows the links, not the file names. A day file is named by
the clock that wrote it, so lines written while a clock was wrong sit in a
file for the wrong date, and reading in name order reports a break where the
chain is whole. The chain is whole when every line names a predecessor that
exists, no two lines are identical, and no line has two successors: deletion
and editing leave a predecessor that does not exist, and a spliced-in copy has
to claim a line that already has a successor. Links that jump between files
against date order are listed as *out of date order*, in `verify` and in every
report's footer, because a reader comparing dates would find them anyway.

The daemon also avoids creating them. At startup, a clock reading earlier than
the newest record anywhere in the tree is taken to be wrong — a hardware clock
that lost power boots at a fixed past date — and nothing is written until the
clock passes that record or systemd reports it synchronised, for at most an
hour, each question to systemd bounded on its own. The newest record anywhere,
not the one the chain ends at: a wrong clock that did get to write leaves the
chain ending at a time as wrong as itself. A `clock_wait` record then states
the wait and how it ended; `gave_up` warns that what follows was logged by a
clock never confirmed. Reports treat it as the end of a stretch of recording,
so the wait shows as time with no record however short it was, from the
moment it began. A report whose window ends inside the wait still reads that
line, though it is stamped after the window and possibly in the next day's
file, because it is the only line that says the moment went unrecorded. The
reading ends at the first heartbeat after the last line stamped inside the
window, not at the first one stamped past it: a clock set back at a restart
leaves the lines written before it stamped later than those after, in an
earlier day's file or in the same one, and the window's own lines can follow
them. Nothing seen playing before a wait carries past it, not even into the
opening state of a window that starts at the restart. Only startup is
guarded: a running clock has already been set.

The daemon resumes from the file the chain actually ends in — the one whose
last line nothing follows — not the newest by name. A clock that ran ahead
leaves a file named for a date still to come, and resuming from it after the
writer had moved on would fork the chain on every restart. Since that need not
be the file it writes next, the file it is about to append to has its torn
tail, if any, repaired first; that file is today's, and never yet stamped.

### Anchoring

Daily, at rollover, the chain head is timestamped under RFC 3161. Only a 70-byte
SHA-256 digest leaves the machine — the log contents never do. This was the
decisive advantage over committing and pushing to a git remote, which would
publish listening history to a third party.

```sh
# stamp
openssl ts -query -data head.txt -sha256 -cert -out req.tsq
curl -H "Content-Type: application/timestamp-query" \
     --data-binary @req.tsq http://zeitstempel.dfn.de -o 2026-10-22.tsr

# verify, offline, any time later
openssl ts -verify -data head.txt -in 2026-10-22.tsr -CAfile dfn-chain.pem
```

**Primary TSA: `zeitstempel.dfn.de`.** Verified working 2026-10-22; signs as
*DFN-CERT Services GmbH, Hamburg*, chaining to *DFN-Verein Community Root CA
2022* — a named German institution with a legal entity behind it, which is what
matters when the audience is a German landlord or court.

**Secondary TSA: `timestamp.digicert.com`.** One extra request gives a second
independent attestation in another jurisdiction, removing the single point of
trust for no meaningful cost. (`freetsa.org` also works but its certificate
lists a private `mailbox.org` address, which undercuts the institutional
credibility that is the entire point.)

Operational requirements:

- **Pin the CA chain in-repo** as `anchors/dfn-chain.pem`. Verification months
  later must not depend on hunting for a root certificate.
- **Keep `-cert`** in the query so the signer certificate is embedded in the
  token and it stays self-contained after "Zeitstempel 2026" expires.
- **If offline at rollover, queue — never backdate.** Stamp when connectivity
  returns and record the true stamp time with `queued: true`. A log that
  silently claims same-day stamping it did not get is worse than one with an
  honest gap.

**Limitation, stated plainly:** these are not *qualified* trust service
providers under eIDAS, so the timestamps carry no automatic legal presumption.
They are signed third-party attestations from credible institutions — far short
of notarisation, far beyond nothing, and proportionate to a noise dispute.

## Reporting

The output that persuades is not a spreadsheet. It is a per-day timeline with
Ruhezeiten shaded and playback periods overlaid, rendered to PDF.

Ruhezeiten are configurable, defaulting to 22:00–06:00. Mittagsruhe
(13:00–15:00) and Sunday rules vary by *Hausordnung* and must be set from the
actual house rules rather than assumed.

### Commands

Two verbs beyond the daemon itself.

```
media-logger run                                   # the daemon
media-logger verify [<when>]                       # chain + anchor integrity
media-logger show [<when>] [--format F] [-o FILE]   # everything else
media-logger show [<when>] --web                   # ... in a browser
```

Querying, inspecting a moment, rendering a timeline, and exporting are the
same operation at different widths and output formats, so they are one command
rather than three. `show` always performs the same three steps:

1. **Select** a window from `<when>`.
2. **Reconstruct** the state in force at the window's start, by replaying
   events up to it — what was playing, which sink, every gain stage.
3. **Render** the reconstructed state plus the events within the window, in the
   requested format.

The reconstruction always happens; it is only *shown* when it says something.
For an instant it is the whole answer, including when the answer is that
nothing was playing. For a window it is worth a heading only when playback
was already under way as the window opened — a session carried over from the
night before. A window starting at midnight almost never is, so the section
was a heading above the words "nothing playing" on every report, which
teaches a reader to skip the top of the page.

`<when>` accepts an instant (`2026-10-22T23:14`), a day (`2026-10-22`), a
month (`2026-10`), a range mixing any of those (`2026-09..2026-10-05`), or a
shorthand (`yesterday`, `last-night`). An instant is simply a zero-width
window, which is why "what was playing at 23:14" needs no separate command —
it is the reconstruction step with nothing to list.

It is also **optional**: with no window, or `all`, the report covers every
day the tree holds, derived from the day files themselves. Asking for a
report of everything should not require knowing when everything started. A
bare month or day at the end of a range means the whole of it, so
`2026-08..2026-09` ends on the last day of September rather than its first.

`--format` is `text` (default), `json`, `jsonl`, `csv`, `html`, `pdf`, or
`xlsx`, and `--web` is `--format html` written to a temporary file and handed
to `xdg-open`. HTML is the only format that filters, and typing a path for a
page you are about to read once and discard is friction in the way of the
thing the filters exist for; the path is still printed, so the file is not
lost if no browser answers.

The timeline is not a distinct query but a *rendering*: `--format pdf` over a
multi-day window produces the Ruhezeiten view. `xlsx` stays deferred
until someone asks, but it is now a renderer to add rather than a command to
design.

**Every rendered output carries a verification footer** — chain status, the
anchoring TSA, and the timestamp token's time. A PDF handed to a landlord
should state on its face that it is verifiable and by whom; a report that
requires a separate `verify` run to be trusted will be circulated without one.

## Decisions

| Decision | Rationale |
| --- | --- |
| MPRIS as primary sensor, not PipeWire streams | Covers music/film/browser video — the complaint-generating set — without recording private communications activity. |
| Watch the bus directly, not `playerctld` | `playerctld` exposes only the active player; concurrent players would be lost. |
| No loudness measurement | Redundant given (track, volume, sink); uninterpretable without calibration; reproduction with an SPL meter is better evidence. |
| JSONL, not SQLite | Append-only, greppable, diffable, trivially extensible; byte-level stability is what makes the hash chain simple. An index can be derived later if queries get slow. |
| Hash over literal bytes | Eliminates canonicalisation as a failure mode and decouples integrity from schema evolution. |
| Chain across days | Detects deletion of a whole day, which per-file hashing cannot. |
| RFC 3161 over git push | Only a hash leaves the machine; no listening history published. |
| DFN as primary TSA | Named German institution; legible to the actual audience. |
| `pw-dump` subprocess over PipeWire bindings | Only point-in-time sink state is needed; bindings would be cost without benefit. |
| Heartbeat every 60s | The only way to prove absence of playback, which is the most valuable claim available. |
| One `show` command, not `show`/`timeline`/`export` | All three are select → reconstruct → render at different widths and formats. Separate commands would duplicate the first two steps and make a new output format a new command rather than a new renderer. |
| NixOS module, not home-manager | Not in use. The unit must be a *user* service to reach the session bus, which a NixOS module can declare. |
| Verification footer on every rendered output | A report that needs a separate `verify` run to be trusted will be circulated without one. |
| `<host>/<YYYY-MM>/<YYYY-MM-DD>.jsonl` | Host-first because chains are per-host; full date because evidence files get detached from their directory. |
| No per-run file suffix | Restarts are already logged as events; a suffix breaks chronological sorting (`-` < `.`) and would make an intact chain look corrupt. |
| One Syncthing folder per host, Send/Receive Only | Makes it structurally impossible for one machine to alter another's records, and eliminates conflict files by having exactly one writer. |
| No durable state outside the log tree | Chain head and pending anchors are both derivable from the tree; a cache would be a second source of truth that can disagree with the first, and losing it would silently restart the chain. |
| `chain_restart` declared in-band | The gap is visible either way. An unexplained break invites suspicion; a declared one is history. |
| Rust with `zbus` | The work is D-Bus-dominated and zbus's `#[proxy]` generates typed MPRIS clients, making that layer *smaller* than the Python equivalent. A single binary suits a 24/7 unattended daemon. Python's D-Bus ecosystem has exactly one maintained library (`dbus-fast`); `pydbus`, `dbus-next` and `dasbus` are all effectively dead. |
| A run of unchanged beats is one line, rewritten in place | Fifteen identical lines say no more than one saying "fifteen samples, no change". Rewriting keeps the log one beat behind rather than one batch behind, and needs no second interval. |
| Only the open day's tail is rewritten | The tail was never immutable — `resume` already truncates a damaged one. The load-bearing claim is that a closed, stamped day never changes, and that is untouched. |
| Runs capped at an hour, in code not configuration | Bounds what a crash during the replacing write can cost, without adding a knob nobody wants to reason about. |
| A run ends at a silence of three intervals, and states its interval | A run claims evenly spaced samples. Without this, a sample taken after a night's sleep that matched the last one before it joined the same line, which then claimed samples through the night. Three intervals is the tolerance a report already used for "the daemon stopped"; it is defined once and both sides use it. |
| Run limits are measured on the wall clock | The monotonic clock stops during suspend, so an hour's cap never expired across a sleep. A wall clock can step; a step backwards ends the run, which costs a line. |
| `suspend` from logind, `resume` from the kernel's clocks | They answer different halves. Only logind can put a line in the log *before* the gap, and only by courtesy: the bus can be missing, the lock refused, the suspend called off. `CLOCK_BOOTTIME − CLOCK_MONOTONIC` is the time spent suspended whether or not anybody announced it, but is knowable only afterwards. A log holding either one alone still says something true. |
| `resume` is written ahead of whatever woke the daemon, and is followed at once by a fresh sample | Players and the audio graph all stir within a tenth of a second of waking. Each of those lines would otherwise be written, and later read, against the state from before the sleep. |
| A span never reaches across a silence, in the report as well as the log | The logs already written cannot be corrected — closed days are stamped — so the reader has to refuse the inference too: state is forgotten after three missed beats, a span ends at its last sample, and a run stamped later than its samples could have lasted is read as its two ends and nothing between. |
| A declared sleep counts as recorded; an undeclared one is a gap | A suspended machine plays nothing, so a sleep the log vouches for is its strongest silence, and a laptop that sleeps every night would otherwise never have a fully recorded day. A sleep nothing declares — every one before this was written — is indistinguishable from the daemon being stopped, and is treated as that. |
| Streams no player accounts for are listened to, and reports count only those heard | Running is not sounding: a browser tab sending zeros was ten hours of a night's playback. The daemon meters each such stream continuously and logs one bit per beat; a report leaves out streams never measured, totals them, and says so. Continuous rather than the glance first agreed, because a glance logs a pause as silence, which is the error that cannot be made; no sample is kept either way. The meter never falls back to a default source and its feed is checked against the graph every beat. Unmeasured streams are hidden by default because they are all of the past and most of it was silence — and named in every report, so a real one is not lost without a word. |
| Programs can be named whose streams a report leaves out; the log keeps them | An open stream and a sounding one are the same thing to the daemon, and Telegram held one open across 43 hours: a third of what `ce3`'s reports showed. Naming the program is the smaller of the two ways out — the other is reading the signal. It is applied where the log is read and nowhere else. The first version also stopped the daemon recording such a stream, and was undone before it ran: a hole chosen in advance cannot be unchosen, while a log that recorded everything under a report that states what it left out is the stronger document, and the same choice already made for the stream of a playing player. The price is that the log still shows when a chat client had a stream open, which "no private communications activity" would rather it did not. Empty by default, stated in every report that applies it, and left out as the log is read rather than filtered from what was built, so the opening state, the levels and the totals all agree. What the program plays as a player on the bus is untouched. |
| A stream is folded into a playing player of the same name, in the report | The daemon drops a stream whose process owns a player on the bus. mpd and SMPlayer make their sound in a different process from the one on the bus, so their streams were logged as nobody's and each evening was reported twice. Matching on names is a guess, kept narrow — the stream's program or binary must *be* the player's bus name or identity — and applied only against a player that is playing, so a wrong match can merge two sounds but never hide one. Done in the report because the logs that have the duplicate cannot be changed, and the log keeping both is no loss. |
| Position excluded from the beat fingerprint | It advances continuously, so including it would defeat abbreviation exactly while a track plays and lines are largest. |
| Effective sink gain is the route, not node × route | Node and route are one control seen from two objects: measured mirroring each other on both a Bluetooth and an analog sink, and moving together. Multiplying squares the gain — 41 dB low on the speaker that falsified it. Where they disagree, a node at 1.0 means no node-stage attenuation, not a second stage at unity. |
| Sink carried on every playback record | The volume when a track started is what reproduction needs; a transition-only event would not record it. |
| Exclusive lock per (root, host), in `$XDG_STATE_HOME` | Two writers would interleave lines and break the chain exactly as tampering would. Not in the tree, which is replicated and where a lock means nothing on the receiving host. |
| Days with no record are marked, never described as quiet | The heartbeat's whole purpose is that silence in the log means silence in the room, and that holds only while the daemon runs. A blank day and an unrecorded day looked identical in a report, so a reader could take "the logger was off all September" for "nothing played all September" — the exact inference this log exists to *prevent* an opponent from making. |
| A filter lays the blocks again, over whatever survived | Which marks share a block is decided by where they land, so it depends on which marks are on the page — and the blocks were drawn once, from all of them. Narrowing to one player left its bars sitting inside a box still outlining the hours the others had filled, which is the opposite of what a filter is for. Each bar carries the mark it came from and the page carries the two drawing distances, so the script runs the same arithmetic over the smaller set rather than holding a second idea of what a block is. Filtering only removes marks, which only widens gaps, so a block can split or shrink but two can never join — which is what lets each block be relaid from its own bars alone. |
| Tracks with no readable gap between them are drawn inside one block | A song is two pixels wide at day scale and the halo separating one bar from the next is four, so a record played straight through was more halo than data and read as noise. Grouping them is what the page was going to draw anyway, minus the collision — and the threshold is a drawing distance, so it needs no retuning when the window changes length. |
| Audio is read from PipeWire as well as MPRIS | MPRIS sees only programs that announce themselves, so an evening of Mixxx read as silence — the same false inference as an unrunning daemon, by another route. `pw-dump` was already being read in full for the sink, so the streams cost nothing extra. Running streams only, de-duplicated against players by pid, and kept in their own field because a stream is weaker evidence than a player and a reader must be able to tell which spoke. |
| Reports name the program, the log names the bus | A browser owns `org.mpris.MediaPlayer2.firefox.instance_1_181`, and the instance changes every restart. In a report that is one player per session: a filter list that grows a line a day, a new colour each time, and `--player firefox` matching nothing. The log keeps the full name, because that is what was on the bus. Where the bus name is a reverse-DNS id, as Flatpak and GApplication players use, the program is its last part: read from the front, `org.gnome.Showtime`, `io.bassi.Amberol` and `com.norifm.nori.instance…` were players called `org`, `io` and `com`, and nori's stream could not be matched to nori. An id is three parts or more once the instance token is dropped, or two beginning with a common domain. |
| The module starts the unit on switch, and restarts it only when its command line changed | `wantedBy` alone takes effect at the next login, which is how one of the two machines stayed enabled and unstarted. Restarting unconditionally would instead break the log on every unrelated rebuild. |
| Package wraps PipeWire onto `PATH` | Otherwise it installs fine and silently records no device — a defect shaped like missing data rather than a missing dependency. |
| A span continues on the track's whole identity, not its strongest field | url, trackid and title are each wrong alone: only mpd sends a url, Firefox and Telegram reuse one trackid for everything they play, and a private browsing window blanks the title to a constant. Read two ways — opened on one list of fields and continued on a shorter one — nothing with a trackid and no url matched itself, and two minutes of playing printed as thirteen rows of 0s. |
| The reading formats group spans into rows; the data formats do not | A player bouncing through `Paused` for a fifth of a second has stopped, and the span is right to say so, but twenty-five rows a second long is not what a reader is asking. text, html and pdf group consecutive spans of one media within thirty seconds; csv, xlsx and json keep one row per span. The grouped row prints how many spans it holds and how far apart they were, so nothing it closed over is hidden. |
| The quiet-hours total follows the filter; the calendar's level does not | A sum over rows can be rebuilt exactly from the rows left, and a sustained level held across them cannot. The total was static, so narrowing to one player left the headline figure answering for every player — the one number on the page most likely to be quoted on its own. |
| A title falling back to the filename is percent-decoded; the url is not | VLC sends no `xesam:title` at all, only a percent-encoded `xesam:url`, so the media column read `Fiori%20Strappati%20-%20Andrea%20Burelli%20%5B…%5D.mkv` in a document written to be read by somebody else. Decoded only where the string carries a scheme: mpd's url is a bare relative path that was never encoded, and a file whose name really contains a percent sign and two hex digits would be renamed by a decoder run over it. The `url` field itself stays exactly as logged, because that is the identity. |
| A timeline mark is a row of the table, and opens where its playing began | The table grouped a player's bounce through `Paused` into one row while the timeline drew a mark per bounce; twenty-four landed in a block five pixels wide, and `overflow: hidden` drew twenty-one of them and then hid them. Both halves now draw from one grouping. Marks closer together than they can be drawn overlap rather than being moved: for a while they were pushed along so that none hid another, and the block widened to hold them, which drew a night of 133 short videos five and a half hours longer than it was. A place on the track is a time. |
| Total playback is the seconds the sound was on, not the extent of the rows | A row made of several spans closed over the silences between them, and those were silent. Counting the extent would make the headline figure disagree with the quiet-hours figure beneath it, which has always been a sum over spans — and would let the smaller exceed the larger. Two players at once are counted twice by both, which is two sources of sound and, on a real day's log, six seconds in three and three quarter hours. |
| A report spells every player the same way, and a short table renames the few worth renaming | Bus names are Pascal, camel and lowercase by turns, so `TelegramDesktop` sat in a column of `mpd`, `vlc` and `firefox` and read as a mistake rather than as a name. One shape for all of them — kebab-case, a capital opening a word where a lowercase letter or digit precedes it or a run of capitals is ending, so `VLC` stays whole. The alias table is only for the gap the rule cannot close: `telegram-desktop` is accurate and is not what is written on the icon. It is meant to be added to, and a name not in it falls through to the rule. |
| Forcing a theme sets every token, the ramp included | The stylesheet has two dark blocks: one for following the system and one for `data-theme="dark"`. The ramp was emitted twice into the first and not at all into the second, so anything forcing dark got a dark page under a light calendar — pale blue cells on a dark ground. Nothing set `data-theme` yet, which is the only reason nobody had seen it. |
| A switch in the corner, light or dark | Reading the page the other way round meant changing what the machine or the browser prefers, which is a lot of ceremony for a look. Untouched it follows the machine, as the page always has, and the button draws whichever way that resolved; the first click pins the other one. Which glyph shows is decided in css, by the same three selectors the themes already needed, because only css knows what the machine resolved to and the button has to be right before any script runs. It is fixed to the window rather than placed in the report, so it is not part of what gets printed — and `@media print` makes sure of it. |
| A token is copied into the tree, never renamed into it | `rename(2)` cannot cross a mount point, and the scratch directory is the one `StateDirectory=` makes, which systemd bind-mounts into the unit's own namespace — the same disk, a different mount. Every stamp was granted, verified, and then dropped with `EXDEV`, hourly, for every pending day, visible only in the journal. The rename was wrong about where the tree is rather than about systemd: a log tree on another disk, which is an ordinary thing to want, failed identically. Copied to `<token>.part` beside the day file and renamed within that directory, so the move is still atomic and a reader still sees a whole token or none. |
| A pending day says how long it has been pending | "Not yet stamped" reads the same after an hour offline and after a fortnight broken, and it said exactly that for three days while every stamp was being granted and thrown away. Both readers now carry the duration: `verify` per day and in its summary, the report footer on the oldest day of each run, since a run groups days that say the same thing. Measured from the end of the day it covers rather than the file's mtime, which a replicated tree rewrites. No threshold and no word for "too long" — the number grows, which is the whole of what needs saying. |
| Verify by following links, not file order | A wrong clock files lines under the wrong date. On 2026-12-05 one host booted with its clock at 2025-01-01, and name-order verification called its intact chain broken. Fork and duplicate checks keep a copied run from passing; requiring links inside a file to join adjacent lines, and every line but `rollover` to sit in the file for its own date, keeps reordered or moved lines from passing. |
| Wait for a believable clock at startup, rather than log under a wrong one | A gap in the record is reported as one; records dated a year early cannot answer what played when, and they dragged every whole-tree report back to that date. Leaving the wait on systemd's "synchronised" flag as well as on the clock passing the newest record means a tree whose newest record is the wrong one does not stall the daemon; the hour's cap covers a machine that can confirm neither, at the cost of a gap rather than silence until some far date. |
| Refuse a window over ~10 years; collapse months with no record | Both renderers once capped the days they drew, silently, and a window opening at a stray early day showed only its empty start. Refusing is visible; a run of unrecorded months is one labelled block, so a long window costs no scrolling and hides nothing. |
| Create a missing `<logs-root>`, and record it | A Syncthing folder is a plain directory with no mount step to race, so refusing would only mean a machine silently logs nothing. The risk worth guarding is a *silent* fresh start, which `chain_restart` already covers. |

`render/` is one module per thing written, plus three that hold the
vocabulary the rest write in. Two of them are over the three hundred lines
a file should keep to: `timeline.rs` at about 430 and `page.rs` at about
430, both because the function at their centre lays out markup and
computes the geometry it is laying out in the same pass, and separating
those costs more in view-model structs than it buys in lines. The split
that *is* available was taken: the timeline and the calendar came out of
the page, and the stylesheet and the scripts came out of Rust.

## Implementation plan

### Prerequisites

Host configuration changes, independent of the code. Both are silent failures —
the daemon runs correctly and records nothing — so they must land before the
log is relied upon:

1. **Add `mpvScripts.mpris` to the mpv wrapper on both hosts.** Until this
   lands, mpv playback leaves no trace.
2. **Enable MPRIS2 in SMPlayer preferences.** Compiled in, off by default.

### Phase 1 — daemon core (1–2 days) — *done*

Layout. One crate, so it is the repo: a workspace whose only member sat
at `src/media-logger/` put the sources at `src/media-logger/src/`, where
the `src` that means *this crate's sources* is the inner one and the outer
reads as a stutter. A second crate would go under `crates/`.

```
flake.nix                      # devshell; single file by choice
Makefile                       # install/setup/run/test/build/ci/console (ADR-0002)
.github/workflows/ci.yml
Cargo.toml
src/
  main.rs                      # CLI dispatch, daemon wiring
  mpris.rs                     # player discovery + property streams
  audio.rs                     # pw-dump sampling -> sink snapshot
  event.rs                     # schema types + serialisation
  log.rs                       # resume, append, verify (+ chain tests)
  query.rs                     # window selection + state reconstruction
  render/                      # output formats behind one interface
    mod.rs                     #   dispatch, and what the formats share
    fmt.rs                     #   durations, clock times, dates, escaping
    palette.rs                 #   colours, the ramp, the cubic gain scale
    stretch.rs                 #   spans grouped into rows
    text.rs  table.rs  json.rs #   one module per thing written
    page.rs  timeline.rs  calendar.rs
    assets/                    #   report.css, filters.js, hover.js
docs/design.md
anchors/                       # pinned trust anchors
examples/
  demo.rs                      # writes the synthetic fixture
  ...                          # and the reports generated from it, checked in
README.md                      # Standard Readme
```

The crate is a library with a thin binary over it. That is what lets the
example generator write its fixture through the real `Log` rather than
imitating the format: the hash chain exists in one place, and nothing else
may grow a second copy of it.

This deviates from the house `nix-flake-organization` convention of a thin
`flake/` surface over `src/`: at one devshell and no packages yet, that split
would be structure without content. Revisit when phase 2 adds the package and
the NixOS module.

Each module owns a complete operation — `log.rs` exposes `resume`, `append`
and `verify`, with day rollover internal to `append` rather than a step callers
sequence. `resume` is the startup path and owns the whole of it: refuse on a
missing `<logs-root>`, derive the chain head from the most recent file,
truncate a partial trailing line, and *write* the `chain_restart` line when
there is no prior head. Writing it there rather than returning it for the
caller to write is what makes the guarantee hold — a restarted chain cannot
reach disk undeclared.

Deliverable: daemon writes a valid chained JSONL with heartbeats on `ce2`, and
survives a kill -9 mid-write followed by a restart with the chain intact.

### Phase 2 — packaging and deployment (half day) — *done*

Flake package via `rustPlatform.buildRustPackage`, plus a **NixOS module**
declaring `systemd.user.services.media-logger` with `Restart=always`, and log
root, heartbeat and host as module options.

It must be a *user* service: the daemon reads the session bus, which a
system-level service cannot reach. A NixOS module can still define user
services, so dropping home-manager costs nothing here. Verified under
`systemd-run --user`: the user manager's environment carries
`DBUS_SESSION_BUS_ADDRESS`, so players are found and the sink captured.

The packaged binary is wrapped with PipeWire on `PATH`. Unwrapped it installs
cleanly and then records no output device on any host without `pw-dump` — a
failure shaped like "the sink was never set" rather than a missing dependency,
which is the worst shape for a defect in a record meant to be evidence.

`logsRoot` is **not** created by the module, because the daemon creates it and
declares it as a `CreatedRoot` chain restart. Creating it from the module --
or by hand before first start -- pre-empts that record and leaves a tree that
began from nothing with nothing saying so.
`StartLimitIntervalSec=0` keeps the unit retrying instead of landing in
`failed`, since nobody notices a logger that is not running until they need
the log.

**The module starts the unit when the configuration is switched.** A switch
reloads each user's systemd but starts nothing new in it, so `wantedBy =
default.target` first takes effect at the next login. That is how `ce2` spent
weeks enabled and never started: the reports were built from `ce3` alone and
said nothing was amiss, because a host that never wrote has no chain to
break. A `system.userActivationScripts` fragment starts it, and restarts it
only when the running command line is no longer the configured one -- so an
unrelated switch leaves the daemon alone rather than punching a hole in the
log. The comparison is against `/proc/<pid>/cmdline`, because the unit file
systemd reports has already been replaced by the time the script runs.

Two deviations from the plan above:

- **`buildRustPackage`, not crane.** Crane buys incremental caching this binary
  does not need, against a flake input and a lock entry. Not worth it given the
  preference for a single flake file.
- **No Ruhezeiten option yet.** Nothing reads it before the reporting layer in
  phase 4, and an option the binary ignores is a promise the system does not
  keep.

Also closes a phase 1 omission: `resume` now takes an exclusive `flock` per
(root, host) and holds it for the writer's lifetime. Two daemons appending to
one tree would interleave lines and break the chain in a way indistinguishable
from tampering — exactly the claim the chain exists to refute — and a service
plus one manual run is all it takes. The lock lives in `$XDG_STATE_HOME`, not
in the tree, which is replicated.

#### Deployment gap — *not done*

"Done" above means the module is written and verified under `systemd-run
--user`. It does **not** mean the daemon runs anywhere. As of 2026-10-22, on
`ce3`:

```
services.media-logger   — never referenced in any host config
systemd unit            — does not exist
logs root               — does not exist
log tree                — none; the only trees are examples/log fixtures
```

`media-logger.url` is declared as a flake input in both `/etc/nixos/flake.nix`
and `dotfiles/nix/os/flake.nix`, and nothing imports `nixosModules` or sets
`services.media-logger.enable` or `logsRoot`. The wiring stopped at the input
line.

So the project is complete through phase 6 and has recorded nothing. Every
"verified" claim in this document is a measurement taken from a dev checkout,
never from a running daemon — which is how a volume defect survived two
rounds of fixing. **The next step is deployment, not more features.** Nothing
in the log is evidence of anything until the daemon has been running for a
while, and the complaint window it is meant to cover is already passing
unrecorded.

### Phase 3 — integrity anchoring (half day) — *done*

Closed day files are timestamped by both authorities, tokens stored beside
them, and `verify` reports anchors alongside the chain. Shells out to
`openssl ts` and `curl` rather than taking an RFC 3161 crate, as planned:
proven, no dependency risk, and a third party verifies with the same command
we produce with.

**No queue exists.** A day file without a token beside it is pending by
definition, so the filesystem is the only state and nothing can disagree with
it — the same reasoning that removed the chain-head cache. The sweep runs at
startup and hourly rather than being triggered by rollover, which keeps the
log module and the anchoring independent and retries whatever the network
refused last time. Offline is the ordinary case, not an error: the day stays
pending and nothing is backdated. `queued` marks a stamp that landed later
than the morning after the day it covers.

Tokens are verified on arrival before being stored. A truncated or error
response that merely resembles a token is worse than none — it would sit in
the tree looking like evidence until someone tried to rely on it.

**Tokens cover the whole day file, not a separate head digest.** Simpler —
no auxiliary artefact to keep beside the log — and strictly stronger, since
the file includes the rollover line whose hash *is* the chain head.

#### The DFN root turned out to be weaker than assumed

The plan treated DFN as the primary anchor and DigiCert as redundancy. That is
backwards on the cryptography. The DFN-Verein Community Root CA 2022 is in no
system trust store and published at no URL we could find; the only copy
obtainable came from a token itself. Pinning it is therefore
**self-referential** — an adversary able to forge a token could forge the root
beside it.

So DigiCert, whose root came from its official distribution point, is the
independently rooted attestation and carries the cryptographic weight. DFN
remains first in presentation because a German reader recognises DFN-CERT
Services GmbH, and it is corroborated by DigiCert agreeing about the same
digest at the same moment. Both roots are pinned in `anchors/` with their
fingerprints recorded, so the DFN root can be checked against DFN-CERT if it
ever has to be relied on.

This is exactly the single-point-of-trust the second TSA was added to remove;
it just turned out to matter more than expected.

### Phase 4 — reporting (1 day) — *done*

`show <when>` with every renderer behind one interface, each emitting the
verification footer. Window forms, state reconstruction and span derivation
work as designed; an instant really is a zero-width window with no special
case.

**Two bugs that only rendering revealed.** Both compiled, ran, and produced
plausible output:

- The log writes RFC 3339 with an offset, which jiff parses as a `Timestamp`;
  its `Zoned` refuses the same string for want of an IANA annotation. Parsing
  as `Zoned` made every record unreadable and every report silently empty.
  Unreadable lines are now counted and surfaced rather than skipped quietly —
  a report that drops records without saying so is worse than one that admits
  it could not read them.
- `Span::get_seconds` returns the seconds *component* of a calendar span, so
  forty minutes read as zero: wrong durations, no quiet-hours overlap at all,
  and misplaced timeline bars.

Both are now regression-tested. The lesson generalises: the dangerous defects
here are the ones that produce a confident, wrong document.

Machine formats emit plain RFC 3339 rather than jiff's `Display`, which
appends `[Europe/Berlin]` — correct, but something spreadsheets and dataframe
libraries refuse to parse, which would defeat the point of `csv` and `xlsx`.

#### Ruhezeiten

Default **22:00–06:00** (Nachtruhe), the window with broad statutory backing.
Mittagsruhe and all-day Sunday rules are *not* default: they come from a
building's Hausordnung and vary, and shading a period as quiet that the house
rules do not impose would overstate the case in a document meant to withstand
being picked at. `--quiet-hours` is repeatable and accepts `22:00-06:00`,
`sun 00:00-24:00`, `mon-fri 13:00-15:00`. The NixOS module exports its own
setting as `MEDIA_LOGGER_QUIET_HOURS` so the shell agrees with the system
without retyping.

#### Gain: distribution, not a peak

A span records effective gain as **min / median / max** with a sample count,
not a single peak. A peak hides the shape: a track played quietly with one
loud moment and a track played loudly throughout share a maximum and are not
the same complaint. The demo bears this out — an evening session reads 0.420
min / 0.550 med / 0.680 max, which says it was *turned up over the evening*,
something no single figure conveys.

**Effective gain is the sink stage multiplied by the player's own.** The
design has said since the start that the two stages multiply and neither
alone reproduces the output; the first implementation nonetheless recorded
only the sink. It is still software gain, and still says nothing about
loudness in a room where a physical knob sets the level.

#### The filter row

Four of the five filters pick from a list of values. **Volume is a
threshold**, so it gets a slider to find a level by eye and a box to state
one exactly — the first is how a reader asks for *louder than about this*,
the second how they ask for a figure they already have in mind. The two are
one number and each writes the other.

It filters on the **peak** a span reached, not the sustained figure the
calendar shades by. A threshold asks whether playback ever got that loud,
which the peak answers; the sustained figure is absent for anything under
five minutes, which is most of a record, and filtering on it would drop
every short track at any threshold above zero.

A span whose level was never measured is **not** hidden by a threshold. It
cannot be said to have cleared one, but dropping evidence for want of a
measurement is the failure this report exists to avoid, and a reader who
has filtered to loud playback is better served by a visible row they can
judge than by a silent omission.

A dimension standing at `all` or at `none` is not choosing between its
values; one that has picked some of them is, and that is the state worth
finding at a glance across the row. So **the value goes bold when,
and only when, the selection is narrowed** — not at `all`, not at `none`.
The weight is on the value and not on the dimension's name, because reading
the row is reading what has been picked and `player` is there either way;
the colon is written apart from the value so it stays out of that weight.

**`clear filters` is not shaped like the pills beside it.** Those four are
the state of the report and stay put; this one is an action, and it comes
and goes with the filtering. A button shaped like its neighbours reads as a
fifth dimension to choose from, which is the one thing it is not.

#### Two things paper does differently

**A partly recorded day is not its own kind of day.** A machine goes on and
off, so almost every day is partial; a mark that lands on almost every day
distinguishes nothing, and laid over a day's shading it obscured the
reading it was meant to qualify. How much of a day was covered is in its
tooltip and in the footer's count, which is where a figure belongs.

So the calendar has three states and not four: a day that played something,
a day that was listened to and held nothing, and a day with no record. The
second absorbs the partial case, and is the more useful reading of it —
*somebody was at that machine and did not play anything*.

**The empty cell is the one that was never recorded.** A day the daemon
was running for at all and heard nothing on takes the broken edge and the
flat achromatic fill; a day it was not running for takes nothing at all. That is
the way round the marks belong: a machine that was off leaves an empty cell
behind, and an observed silence is a finding — the strongest claim this log
makes — so it is the one that gets drawn.

The empty cell still prints its day number, which is what keeps it apart
from the cells outside the window; those have nothing in them at all.

#### What a span is, and what a row is

**A span is one player playing one track without stopping.** It continues
while the track's *whole* identity is unchanged — url, trackid and title
together — and no single one of those will do. Only mpd sends a url.
Firefox and Telegram reuse one trackid for every track they ever play, so
keying on that alone would fold an evening of browsing into one stretch. A
title is what a private browsing window refuses to fill in, leaving a
constant "Zen is playing media" that only the trackid and the title
together tell apart from a real track.

It was read two ways for a while: a span opened on the first field present
and continued on a shorter list that had no trackid in it. Nothing with a
trackid and no url ever matched itself, so every sample became its own
span. A private window playing for two minutes came out as thirteen rows of
0s, which is both unreadable and an understatement — thirteen rows each
saying nothing sounded for any measurable time.

**A row is not a span.** A player that bounces through `Paused` for a
fifth of a second has stopped, and the span records that it did; Telegram
does it between every voice message and Firefox about once a minute. Twelve
minutes of one window was twenty-five rows that way, most of them a second
long.

So the reading formats — text, html, pdf — group consecutive spans of one
media into one row, and the data formats — csv, xlsx, json — do not. Those
three exist to be read, and what a reader is asking is how long the sound
filled the room; the other three exist to be computed on, and one row per
span is what that wants.

Nothing is smoothed away by the grouping. A row built from more than one
span prints how many it holds and how far apart they were — *in 13 parts,
2s–13s apart* — so the silence it closed over is on the page next to it,
and the quiet-hours figure beside it stays the sum of the spans rather than
the width of the row. The threshold is thirty seconds, and deliberately not
the tolerance the level series uses: that one is learnt from the log
because it answers a question *about* the log, where a hole shorter than a
few beats may be a beat that did not land rather than a room that went
quiet. Playback is evented to the millisecond, so a hole here is known
silence. Borrowing the learnt tolerance let one row swallow three minutes
of nothing and call it playing.

#### What a sustained level is

**The loudest level held for five minutes without the playing stopping.**
Four things follow from that sentence, and each was once wrong:

- **A track changing is not a break.** Level samples are taken while
  something plays and know nothing about where one track ended, so they run
  straight through the boundary. An evening of three-minute tracks at one
  volume holds a level for five minutes even though not one of its tracks
  does — which is the same thing the timeline says when it draws them as
  one block.
- **Silence is a break.** Samples exist only while something plays, so a
  gap between two of them is a gap in the room. Bridging one reported a
  level nobody held: a minute of music, three hours of nothing and a minute
  more came out as a sustained maximum of the louder, which is the one
  claim this figure exists to refuse. A gap counts as a break past three
  beats — the same tolerance the beats themselves are merged with, taken
  from the log rather than assumed.
- **A span is measured over the stretch it sat in, not over itself.** Five
  minutes is longer than most tracks, so a span asked about itself alone
  almost never had a figure, and a day of short tracks fell back to the one
  long track that happened to have one. In the example tree every span now
  carries a level; before, most carried none.
- **A day is the loudest any one machine held.** Pooling two machines'
  samples into one series lets each fill the other's silences and
  manufactures a stretch neither played — the same bridging, by another
  route.

The day figure and the largest span figure now agree, which is what lets
the filtered and unfiltered calendars say the same thing. They still part
on a day whose playing crosses midnight: the day clips at the boundary and
the stretch does not, so a filtered view of such a day can read high by the
level of the evening before. Eleven days of the example tree's hundred and
seven are in that case.

**The shading is the day's own level, and the script keeps it.** A day's
sustained level is held across whatever was playing, and no single span
need hold it: an evening of three-minute tracks at one volume holds a level
for five minutes while not one of its spans does. The script used to
rebuild each day's figure from the spans in the table, which is a different
and worse number — a day whose tracks were all short came out at the level
of the one long track that happened to have a figure of its own, and a day
at full volume was drawn nearly white.

So the cell carries the figure the page was built with and the script keeps
it while nothing is narrowed, scale included. The page then agrees with the
number printed in its own tooltip, and with the same report on paper, which
has no script to disagree with it.

Only a filter makes rebuilding necessary, and then the best available
without the level samples is the largest surviving span figure — the level
held for five minutes where a span has one, the loudest reached where none
does. The ramp is recomputed with it, so filtering to one quiet host spends
the ramp on that host's days, and clearing the filter returns both to what
the page was built with.

**A block is a drawing, so a filter redraws it.** A block exists because
at day scale a song is two pixels wide and its halo four, so a run of them
is more halo than data. Which songs that applies to depends on which songs
are on the page. Drawn once from every mark and then left alone, a block
narrowed to one player went on outlining the hours the other players had
filled — the hole inside it reading as a block with its colour taken out
rather than as a block that was never that wide.

So the script lays them again. The bars carry the marks they were laid out
from and the page carries `APART` and `FLOOR`, which makes this the same
arithmetic on a smaller set rather than a second idea of what a block is —
and an unnarrowed page is put back to the markup it was served rather than
to the script's reconstruction of it, so screen and paper cannot drift.

The boundary marks are redrawn with the block, by the rule that drew them
the first time. They were hidden at first, on the reasoning that a cut
stands for two tracks touching and a filter has taken one of them away.
That was wrong: the surviving bars are still laid edge to edge, so the
boundary is still there and still the only thing separating one song from
the next. An album narrowed to one player lost the lines between its
tracks and read as one long thing playing — which is exactly what the
marks exist to prevent.

That makes `blocks` the second function with a twin in the script, after
`human_secs`.

**The quiet-hours total is recomputed, and the calendar's level is not.**
The two figures look alike and are not: a day's sustained level cannot be
rebuilt from the rows that survive a filter, because it is held *across*
them, so the cell keeps the figure the page was built with. The
quiet-hours total is a sum, every row carries its own seconds, and the sum
of the visible rows is exactly the figure printed unfiltered. So it
follows the table always rather than only when narrowed. Left alone it
went on answering for the whole window while the table beneath it had been
cut to one player — and of every number on the page it is the one most
likely to be quoted on its own.

The total playback figure above it is the same sum of the same rows, so
the two are comparable and the quiet one can never exceed it. Both count
the seconds the sound was *on* rather than the extent of the rows, which
for a row made of several spans is not the same number — the silences it
closed over were silent. Two players sounding at once are counted twice
by both, which is the honest reading of two sources in a room and, on
this log, a difference of six seconds in three and three quarter hours.

That makes `human_secs` the one formatter with a twin in the script, since
the page prints the figure and the script rewrites it, and a total that
changed shape under a filter would read as a different measurement.

**"Nothing played" means nothing played.** It keys on whether any span
survives, never on whether a level could be computed for one. The two came
apart on exactly the day above: no figure, and three hours of playback.

**Filtering changes which mark a day carries, not whether it carries one.**
A day whose events are all hidden by a filter is not a day nobody listened
to — the daemon was running and what it heard is simply not on show — so
it reads as nothing played rather than going blank. The cell carries what
was recorded in a `data-` attribute for exactly this: the script can tell a
day filtered down to nothing from a day that was never recorded, and only
the first changes. The two keys a filter can bring into play are written
once and hidden until a cell carries the mark, so the legend never explains
a mark that is not on the page, nor leaves one on it unexplained. The
fill is achromatic because it is not a quantity and must not read as a
place on the ramp.

Two weasyprint limits shape how that is drawn. It does not clip a
background image to the border radius, so a hatch on the cell ran past the
corners and out into the spacing between cells — it goes on the inner
block instead, a square box inside the rounded one, which contains it. And
it draws no dashed border on a cell at all, which is why the absent record
carries a fill as well as an edge: on paper the fill is the whole of what
is left to say it.

The legend swatch is **`display: inline-block` rather than left to the flex
container to blockify**. It is an empty `<span>`, so its width and height
apply only once something makes it a block; weasyprint kept an inline box
for it as well as the flex item, and every swatch carrying a border came
out with a stem hanging off its corner, like a flag on a pole. Neither the
border style nor the radius was the cause — stating the display was.

#### Dates

**A report writes dates day first**, `23-10-2026`, which is how a reader
parses one: between two rows of the same month the day is the field that
differs, and it should be the field the eye lands on. The leading-year form
is for sorting, and nothing in a report is sorted by reading its text.

Where something *is*, ISO stays: the `data-` attributes the filters group
and compare by, the two exports, the JSON, and the integrity table's
underlying day list, which is sorted as strings before it is collapsed into
runs and only reformatted on the way out. The window label in the title is
also left alone — it echoes the span as it was asked for on the command
line, and a title that no longer matches the command that produced it
trades one kind of legibility for a worse loss.

#### The playback table

**Rows are grouped under a heading per day**, which is what lets the Period
column drop the date. A column that carried `10-18 14:40:00` was spending
its width on six characters that repeated down the whole table and pushing
the times out of alignment with each other; with the day stated once above,
what is left is two times, and they line up as times. The dash closes the
first line rather than opening the second, so both times share a left edge.

A span crossing midnight still prints its end date, since that is the one
place the heading above does not answer. Headings appear only where there
is more than one day to separate — over a single day's rows a heading says
nothing the report's subtitle has not — and a filter that empties a day
hides its heading, which would otherwise stand over the next day's rows.

#### The timeline

Built to the dataviz method. **Eight categorical slots**, then eight shades of
them, assigned per player in order of time played, in the order the method
documents, validated by its own script against both surfaces. Quiet hours are a **recessive background
annotation, not a series** — they are context, not a measured quantity — and
their key is shown even when a single player needs no legend, since otherwise
the shading cannot be decoded. Gridlines sit only on the labelled hours; an
hourly ladder competed with the marks. The table beneath carries every row,
which is also the relief for the three slots below 3:1 contrast on the light
surface.

Three sufficed while a machine ran a music player, a video player and a
browser. A fourth program — a stream with no name on the bus — made the
palette wrap, and two different programs drawn in one colour do not say *hard
to tell apart*, they say *the same program*. Eight pass on the adjacent
pairlist that bars take, in both modes: worst adjacent CVD ΔE 9.1 light / 8.4
dark against a ≥8 target, worst normal-vision ΔE 19.6 / 19.3 against a ≥15
floor.

**A ninth player is a shade, not a grey.** It used to take one shared
achromatic slot, on the grounds that no ninth hue can be told from the eight.
But players were ranked by name, and a quarter-year window has thirteen: `app`,
`de` and `io`, with seconds each, held slots while SMPlayer's fifteen hours
were drawn in the grey of "none of these". Players are now ranked by time
played, so the eight hues go to what fills the page, and slots nine to sixteen
are the same eight hues a shade apart — darker on the light surface, lighter on
the dark one. A shade is a composite encoding (the hue names the family, the
lightness the member), not a ninth hue passed off as distinct.

The shades are ordered greedily, each the one farthest at its worst from the
eight and the shades before it. Slot nine clears the floors (normal-vision ΔE
23.4 light / 17.4 dark, CVD 12.9 / 13.6 against everything); by sixteen the
closest pair involving a shade is 5.6 / 8.0 normal and 2.8 / 4.1 CVD, which is
about where the eight's own all-pairs worst already sits (7.1 normal). Those
slots belong to the players with the least on the page, and the legend, the
table and the hover name every one. Past sixteen, colours repeat from the
first. That is a false hint of identity, accepted as better than grey, and a
window has never had that many players. The grey is kept only for a name that
is not among the report's players at all.

The eight do *not* clear the all-pairs floors, and nothing from this palette
can: keeping the three the timeline already shipped, no fourth hue passes
all-pairs in either mode — the search was run rather than reasoned about.
That matters for a scatter or a choropleth, where any two marks may be
compared directly. Bars on a time axis take the adjacent list, which is the
method's own classification.

**A day is one block.** With a row per machine, each drew its own rounded
box, so two machines on one evening read as two days. The rows of a day now
sit flush and overlap by the width of a border, sharing a single rule
between them; the block is rounded on its own corners and square where two
rows meet, and the next day opens clear of it. The quiet band and the hour
lines run unbroken through a day's machines, which is the comparison that
matters — what was playing where, at the same hour — and break between
days, which is the boundary that matters.

Both edges move under a filter: emptying the row that opens a block hands
the rounding, and the date, to the next row still showing.

**The date sits on a day's first row only.** With a row per host, it ran
down the gutter once per machine, so two machines read as two days. The
repeats are in the markup and hidden rather than left out, for two
reasons: the rows of one day keep lining up with each other, so the host
names sit on one baseline; and a filter can empty the row carrying the
date, in which case the script promotes the next row still showing. A day
that lost its date to a filter would be worse than one that repeated it.

**Gain is drawn inside the playback bars**, as a solid fill in the player's
own colour against a soft tint of it. The soft block is the span's extent;
the fill height within it is gain.

This was first built as a separate lane beneath each day, on the reasoning
that gain is a second measure and folding it in would be the dual-axis
mistake in another costume. That reasoning was wrong: the dual-axis fault is
*two scales on one axis with no way to tell which a mark belongs to*, and
here the bar's height was simply an unused channel with one gain scale shared
by every bar. The separate lane also had a real cost — it made the reader
eye-match x-positions across two tracks to connect a level with the track
that produced it.

Tints are computed in Rust and emitted as literal hex rather than written as
`color-mix()`, for the same reason the lane's `var()` fill had to go: the PDF
renderer resolves literal hex and little else. That lane printed solid black
while looking correct in a browser — neither `var()` nor `currentColor`
survives inside an SVG `fill`.

In the HTML the bar is a hover target reading out the gain at the cursor's
position along it. The marks themselves are a couple of pixels wide at day
scale, far too small to hover, so the bar is the target and position within
it selects the value. It is inert in the PDF, which is why the same figures
are in the table.

**A mark is a row of the table, not a span.** The two halves of the page
answer the same question and used to disagree: a player bouncing through
`Paused` got one row in the table and a mark per bounce in the timeline.
Twenty-four of them landed inside a block five pixels wide. Both now draw
from the same grouping, so an evening cannot read one way above and another
below.

**Tracks with no readable gap between them are drawn inside one block.** A
song is about two pixels wide at day scale and the halo that separates one
bar from the next is four, so a record played straight through spent more of
its row on halo than on data, and the halos closed over each other. A run of
songs read as noise rather than as an evening. The block carries the halo
once, at its outer edge.

**Inside a block the tracks are laid edge to edge**, each running to where
the next began. The first draft kept the gaps, on the reasoning that a real
pause should be drawn as the pause it was. On real data that was wrong in a
way only rendering it showed: the gap between two tracks of a record is two
to nineteen seconds, which at day scale is a fifth of a pixel, and the page
drew each one as whatever the antialiasing made of it. The result was a line
of a different width at every boundary — some invisible, some one pixel,
some two — none of them meaning anything. They were not data; they were the
renderer rounding. A pause long enough to read is a pause long enough to
break the block, so the gaps inside one are by construction the ones that
cannot be drawn. The block's extent is the extent of the playing inside
it, so what it says about when playback started and stopped stays true
except where `FLOOR` has widened its last mark past the playing it stands
for; only the boundaries within it move, by seconds.

**And a mark opens where its playing began, however crowded.** The track
has the hours ruled under it, so a place on it is a time, and nothing may
be moved along it to make room. That was learnt the wrong way round. A mark
is never drawn narrower than `FLOOR`, and marks closer together than that
were first pushed along, each opening where the last one closed, so that
none hid another; and because pushing them left the last ones outside a
box sized from the marks alone — `overflow: hidden` drew twenty-one bars of
twenty-four and hid them — the box was then sized from where the pushing
ended. That was reasoned to cost "a few pixels". It costs two pixels a
mark, which is three and a quarter minutes, without limit: a night of 133
short videos between 00:42 and 02:35 was drawn as a block ending at eight
in the morning, five and a half hours of playing the log does not hold,
all of it through quiet hours. In four weeks of `ce3`, 26 blocks of 213
ran more than five minutes long, sixteen hours between them.

So crowded marks overlap, the later drawn over the earlier, and what shows
of each is the stretch up to the next. Under a pixel, that is nothing; the
table has every row, and the page cannot draw a hundred things in sixty
pixels by any honest means. The block is the extent of the playing, plus
at most one `FLOOR` where its last mark was shorter than that. Nothing
falls outside it, because a mark is given its minimum width before the
block is drawn around it. And a boundary is marked only where there is a
bar's width since the last one marked — otherwise the lines would be all
there was.

What counts as one block is decided by the drawing, not by the clock. Two
marks need four pixels of clear track between them to read as two marks, and
that is the whole test — which makes the rule self-correcting across window
lengths, since at a one-day window nothing collides and so nothing merges.

**Boundaries are marked uniformly, no closer than three pixels apart.**
Two earlier rules suppressed the hairline wherever the marks were narrow —
first per pair, then per block from its median track — which drew some
boundaries and not others and read as an accident. Marking all of them
instead turned an album of three-minute songs into twenty dividers and two
pixels of mark between each: a texture, not a count.

A third rule sat in between for a while: a minimum of three pixels between
lines, dropping any boundary closer than that to the last one drawn. It was
a remedy for a line two dots wide in the colour of the data. Once the mark
became one dot of the display in the rule's own colour, there was nothing
left to thin — every boundary is drawn again, and reads. The minimum is
kept but off, since a denser evening than any yet seen may want it:
`MEDIA_LOGGER_TICK_SPACING` sets it, in pixels, and nothing sets it.

So the page does not undercount after all. Every track has its own mark,
its own hover readout, its own gain and its own row in the table. The
densest block in the examples puts nine tracks in twenty-three pixels, two
and a half pixels each, and at that pitch the marks still read as marks.

**The line is one CSS pixel**, which a high-density screen draws two or
three dots wide. It was one dot of the display for a while, on the
reasoning that a 1px line on a 2× screen is a rule drawn between two
tracks rather than the hairline parting them. Read side by side, the plain
pixel won: one dot at the opacity the mark is drawn at leaves nearly
nothing to see, and what the eye wants here is a division it can find, not
the thinnest line the display can make. `MEDIA_LOGGER_TICK_WIDTH=device`
puts the ladder back — a `min-resolution` step per ratio, each the width
that comes to one dot there, since CSS has no term for the ratio itself.

The boundary is **its own element on the block**, not a border on the
segment and not a shadow. A border is taken out of a mark already only a
few pixels wide. A shadow does not exist in the PDF at all: weasyprint
implements no `box-shadow`, so a hairline built that way lived on screen
and nowhere else — which also means the halo around a block has never
printed, and the PDF has always relied on the gaps alone.

Its colour is **whatever the cut reveals**, chosen per boundary: the track,
or the quiet band where the block crosses one. The boundary reads as a cut
through the block down to the lane beneath, which is what it is, and a
white nick through a grey band reads instead as a mark laid on top. The
renderer knows which hours are quiet — it has just drawn the band — so
this is decided rather than approximated.

It is **not quite opaque**. The gain fill runs along the bottom of a block,
and an opaque mark chops it into dashes; on an evening of short tracks
there is more dash left than curve to follow. Below one, the fill reads as
a single line through the divisions while they still part the tint above.
Not one figure for both, as it first was: paper takes the marks darker than
a screen does, so the opacity that parts a block on screen closes over the
fill in print. Screen 0.6, paper 0.4, found by reading the two side by side.
`MEDIA_LOGGER_TICK_OPACITY` overrides both at once — blunt, for trying a
figure rather than for setting the pair.

Three knobs now stand on this one mark — spacing, width, opacity — all of
them for looking rather than configuration, and nothing sets any of them.
That is two more than the design elsewhere would tolerate, and they are
here because the mark is a pixel wide and arguing about a pixel in prose is
slower than looking at it. They should go once the looking is done.

It took two wrong turns to get there, and the second was caused by the
first. Drawn from the series, mixed back toward the surface, it sat near
the gain fill and the end of a track could be read as a spike in the
level. That colour was chosen because a sliver of track had looked
invisible in the PDF — but it was invisible because it was a `box-shadow`,
which weasyprint does not draw at all, so nothing was there to see. The
measurement was of the wrong thing. Once the boundary became a real
element the track's colour was legible everywhere, and the neutral rule
that replaced the series colour in between came out muddy on paper, where
there is no border for it to echo.

**Segments overlap their neighbour by a pixel.** Tracks that merely abut
put the boundary on a fractional pixel, where the renderer rounds it away
at one window width and into a visible line at the next; that is how a
record came out with a separator of a different width at every boundary,
several of them missing. Overlapping leaves nothing there to round, so the
only thing drawn at a boundary is the one deliberate pixel. Measured at
device scale across window widths and pixel ratios, every separator is one
CSS pixel and no other width occurs.
The hairline is cast to the left of its segment rather than taken out of the
segment's own width: a border would eat a fifth of a narrow mark, and more
at print scale, where the same track is two thirds as wide.

Rendering it and looking at it is what caught the legend gap, the ladder, the
halos closing over each other, and a sink column showing `alsa_output.usb-Focusrite_...` where a person needs
"Scarlett 4i4 USB Pro". The stable node name stays in the data formats.

### Phase 5 — xlsx — *done*

`--format xlsx` writes two sheets: Playback, and Integrity carrying the chain
and anchor status. Separate sheets because an integrity note mixed into the
data rows would be sorted away the first time anyone sorted the table.

**`csv` and `xlsx` are one table in two encodings**, defined once as a column
list and a row builder that each renderer consumes. They were written twice
and drifted: the spreadsheet kept a `Peak volume` header after the data
beneath it had become min/median/max, leaving thirteen columns under ten
headings — mislabelled numbers in a document meant to be evidence.

Each format still decides how to *write* a value, which is the point of
holding values rather than strings: durations are raw seconds in csv, where a
script can use them, and `2h20m` in xlsx, where a person reads them; gains
stay numeric in the spreadsheet so they can be charted without anyone
retyping a column.

The document formats — text, html, pdf — are deliberately *not* this table.
They group and stack columns to fit a printed page, which is a presentation
decision rather than a different dataset.

Still not built, because nothing yet needs them: richer search, and additional
event types.

### Phase 6 — correctness, then navigation — *done*

Ordered by severity. The first two are defects: the tool currently records a
constant where it should record a measurement, and omits a machine without
saying so. Nothing below them matters until they are fixed.

#### 6a. Read the volume from where it actually lives — *done*

`audio.rs` reads `channelVolumes` from the **node**. On the `ce2` HDMI sink
that field sat at `1.0` whatever the volume was, while the real volume sat on
the device **Route**. Verified on 2026-10-22:

```
wpctl set-volume <hdmi> 0.5
  node.channelVolumes  = [1.0, 1.0]      <- what we read
  route.channelVolumes = [0.125, 0.125]  <- where the volume is
```

So on an ordinary machine — laptop speakers, HDMI, a USB DAC with a mixer —
**every volume this tool has recorded is the constant 1.0**, regardless of
what was done with the volume. Volume is half the evidence; this invalidates
it.

It stayed invisible because the only machine available to test on is the one
where the wrong answer is accidentally right: the Scarlett in pro-audio mode
genuinely has no software volume and no route, so `1.0` is the truth there.
A defect that is correct on the development machine and wrong everywhere else
is exactly the kind that survives to production.

The fix:

- record the node volumes **and** the route volumes when a route exists
- report `effective = route` where a route exists, else the node
- keep both in the record, so a reader can see where the attenuation sat

Logs written before this fix must be treated as having no usable volume on
mixer-equipped devices. They are not wrong about *what played* — only about
how loud. That loss is permanent: the route was never *recorded*, so there is
nothing to re-derive from.

##### Correction, 2026-10-22: node and route are one control, not two stages

The first attempt at this fix reported `effective = node × route`, reasoning
that the design's own "gain stages multiply" principle applied inside the sink
too. **It does not, and that rule was wrong.** Corrected the same day, against
the first machine that could falsify it.

The primary machine's Teufel ULTIMA 25 over A2DP, with the speaker's own
display as an independent readout:

```
node  channelVolumes = [0.00858, 0.00858]    softVolumes = [1.0, 1.0]
route channelVolumes = [0.00858, 0.00858]
BlueZ MediaTransport1.Volume = 26  (of 127 = 20.5%)
speaker's front panel        = 20%
```

`cbrt(0.00858) = 0.2047`, and `0.2047 × 127 = 26`. The three readings agree.
Node and route are **one control seen from two objects**, and they move
together: `wpctl set-volume 0.18` drove both to `0.005832` and AVRCP to 23.

So `node × route` gives `7.36e-5` — **-82.7 dB logged for a -41.3 dB
setting**, or 4% where the speaker says 20%. The error equals the gain itself
in dB, so it vanishes at unity and grows as the volume drops.

It is not Bluetooth-specific. The same machine's built-in analog sink mirrors
too — node = route = `0.216007`, `cbrt` = 0.60, matching `wpctl` — which the
product rule would have logged as 36%. The `ce2` HDMI reading above is the
*exception*, not the rule, and "pinned at `1.0` permanently on any ALSA sink
with a hardware mixer" was an over-generalisation from a single sink.

Where the two disagree the route is authoritative: a node reading `1.0` beside
a route carrying the volume means *no node-stage attenuation*, not unity times
something. Preferring the route is correct in all three sinks measured; the
product rule was correct only in the one it was derived from.

Two things let a wrong rule ship inside a fix for a wrong rule:

- the test asserted `node 1.0 × route 0.125`, the one combination where the
  product rule and the right answer coincide, and the demo fixtures were built
  in that same shape — so nothing in the suite ever presented a node and route
  both carrying a real value;
- the hedge "whichever field BlueZ populates, it is captured rather than
  guessed" treated an untested case as covered. The failure mode was never
  *which* field gets populated. Both do, with the same number.

The tests now assert the measured Bluetooth and analog values directly, and
the fixtures carry the mirrored shape alongside the `ce2` one.

Unlike the defect it corrects, this one cost no data. `effective()` is called
only from `query.rs` and `render.rs`; it is never serialised. Every record
carries raw `channel_volumes` and `route_volumes`, so a log written under the
product rule is **fully recoverable by re-running `show` with a fixed binary**
— no rewrite, no re-anchoring, no disturbance to the chain. The defect was in
the reporting layer, not the recording layer.

Moot in practice as of 2026-10-22: there is no log tree on either host yet
(see "Deployment gap" below), so nothing has been mis-reported at all.

Re-verified live against the corrected code, same day, speaker reconnected:
`audio.rs` sampled `node = route = [0.008, 0.008]` and reported an effective
`0.008` — 20.0% on the cubic scale, against AVRCP 25/127 and a front panel
reading 20%. The old rule would have reported 4.0%.

`softVolumes = [1.0, 1.0]` also confirms the premise of "a note on the two
machines" below: PipeWire applies no gain of its own here, it forwards the
setting over AVRCP and the speaker attenuates. The logged volume is a remote
control value, which is exactly why it is meaningful on this host.

#### 6b. Report every host, not just this one — *done*

`show` reports `<root>/<hostname>` and ignores any other host tree **without
saying so**:

```
hosts present: ce2 laptop
$ media-logger --root tree show 2026-10-19
media-logger — 2026-10-19 (host ce2)
```

A document headed with a date that silently omits a machine's playback is the
failure this project least affords — it would be handed over believing it
complete. The tree is host-partitioned precisely so machines can share one
replicated directory, and reporting never unified them.

All hosts become the default. Chains stay **per-host** — each host writes its
own and they must never be merged — so the integrity footer reports each
separately, and a break in one is attributed to that host.

Two hosts playing at once is a real state and must read as two concurrent
spans, not one.

#### 6c. Filters on the command line — *done*

`--host`, `--player`, `--device`, repeatable, and `--during quiet|other`,
narrowing what a *document* contains. The last is usually the one that
matters: "everything that touched Ruhezeiten" is the report a complaint
actually asks for. A session partly inside counts as inside — it touched the
protected hours, which is the question being asked. This is the half that matters: it is what makes "just the Sonos,
just that week" producible as a PDF someone else reads. Interactive filters
cannot do that.

#### 6d. A calendar to navigate by, with nothing hidden — *done*

**On paper the months are tightened to three a row**, where on screen they
take their full size and two fit. A screen can be scrolled and a page
cannot, so paper is the medium worth spending the effort on; the cell keeps
its proportions and only loses size.

The width spends the printable column exactly, and getting there took two
measurements and a dead end. A first figure was taken off the wrong
element and left the third month a gap's width short of the margin — which
reads not as a small gap but as a row that fails to line up with the
timeline beneath it. `calc((100% - 2rem) / 3)` is the expression that
wants writing and weasyprint does not resolve it here: the width falls
back to `auto`, the tables size to their contents, and two go back to
filling the row. So the lengths are literal, measured edge to edge off a
rendered page at 643px, and the cells keep their own widths so nothing can
size itself from its contents. They are right for A4; another paper size
would leave a margin rather than break.

A window of more than one day gains a calendar above the timeline. The calendar is a way to
*narrow*, not a replacement: clicking a day filters the view to it.

**The timeline is never suppressed.** An earlier draft hid it beyond some
number of days on the grounds that ninety rows is unreadable. That is the
wrong instinct for this document: a report that quietly stops showing data
once there is a lot of it is the same failure as one that omits a host. If a
long window is unwieldy, the reader narrows it deliberately — the tool does
not decide on their behalf what they are allowed to see.

#### 6e. Calendar view for long windows — *done*

One cell per day, coloured by how loud that day was.

**Summarised as a sustained maximum, not a peak.** The loudest level held
continuously for at least five minutes: take every five-minute window, find
the quietest moment within it, and report the loudest of those. A thirty
second spike while the volume is being turned back down cannot move it, by
construction. The peak remains available on hover.

This is the same reasoning that replaced peak with min/median/max for spans,
but the conclusion differs by context: the timeline can afford the whole
curve, a calendar cell has room for one number.

**A single-hue sequential ramp, light to dark.** Not green→yellow→red: that
is a rainbow for what is a magnitude, and red/green is the worst possible
pair for colour vision deficiency — around 8% of men, which may well include
the landlord or lawyer the document is meant to persuade. A single hue also
survives greyscale printing, which a traffic light does not.

**A gentle marker for quiet hours, not an alarm.** Sound during Ruhezeit is
not inherently disruptive if it was quiet, and loud sound at 20:00 can be —
which is why magnitude drives the colour. The marker answers *was any of this
in protected hours*, and deliberately does not answer *was it a problem*.

**The bounds come from the days on screen, not from a constant.** On `ce2`
the Scarlett is pinned at 1.0, so any fixed scale puts every day off the top;
on the Bluetooth machine ordinary listening sits far lower. One constant
cannot fit both machines, and the first fixed default — 0.05 to 0.35 —
duly drew four months of evenings as one uniform blue, which is a calendar
that says nothing. So `--gain-scale` defaults to `auto`: the quietest day
shown anchors one end, the loudest the other, and the ramp spends its whole
range on the differences that exist. It needs no knowledge of the device,
which is the point, since that knowledge does not exist yet.

The automatic bounds follow the filters, because the calendar follows the
filters: narrowing to the quiet laptop should spread the ramp over *its*
days rather than leave them all at one end, and the legend reprints the
numbers so the reader can see they moved. Two guards keep the honesty: a
span narrower than 0.1 is widened around its middle instead of stretched, so
a month of near-identical days reads as near-identical rather than as a
dramatic sweep, and `--gain-scale LOW:HIGH` pins the bounds for when two
reports have to be read against each other — a relative scale is the right
default for seeing, a fixed one for comparing.

**The scale is raw effective gain, not estimated dB.** Converting logged gain
to decibels through a two-point fit was considered and dropped. It would be
implied precision of exactly the kind this design keeps refusing: a fit from
one room and one position, presented in the units of a real measurement. The
log exists so that conditions can be *recreated and measured* when a specific
day is challenged — that is what makes the evidence worth anything, and a
guessed number standing in for the measurement would weaken it, not help.
This is the same reasoning that rejected continuous loudness sampling in the
first place.

#### 6f. Filters in the HTML report — *done*

Multi-select for host, device and player, and a calendar whose cells narrow
the view to a day.

**Clicking a name means "only this", and again means "everything".** That is
the question being asked nearly every time — *what did this one machine do* —
and making it the default click costs nothing, because the checkbox and
shift-click are still there for building a set by hand. Calendar days work
the same way: a plain click selects that day alone, shift extends. Cells are
focusable, so they answer Enter and Space too. Inert in the PDF, which is correct: these are for
*finding* the window, while the command line produces the document.

**The calendar follows the dropdowns, but not the day selection.** A cell
showing the unfiltered day beside a table showing a filtered one would be
two answers to the same question, and the calendar is the half a reader
trusts at a glance — so narrowing by host, player or device recolours it,
and a day whose only playback was filtered out goes uncoloured rather than
keeping a shade nothing on screen supports.

Picking a day is different in kind. It is navigation, not a statement about
what counts, and recolouring by it would blank every other cell and destroy
the overview being navigated with. The selection shows as an outline on the
chosen cell; the colours stay put.

#### What building it changed

- **The calendar is a table, not CSS grid.** Grid laid out correctly in a
  browser and silently spilled cells across columns in the PDF. Found the same
  way as the SVG `fill` and the `aspect-ratio` before it: by rendering the
  page and looking at it. Anything the printed report depends on has to be
  checked in the renderer that prints it, not the one that previews it.
- **Filters apply after reconstruction, never during.** State has to be
  replayed in full or the reconstruction is wrong; a filter is about what the
  reader is shown, not about what happened. Levels are narrowed alongside
  their spans, so a gain lane cannot outlive the bar it describes.
- **The gain scale is a flag, not a constant.** Until a real device is
  measured the default is a guess, and it is configurable because of that
  rather than in spite of it.
- **Sustained maximum is tested directly** against a spike, a held level, and
  a stretch too short to sustain — the three cases that decide whether the
  number means anything.

#### Follow-ups for an agent on the Bluetooth machine

These cannot be settled from `ce2`. They need the host with the Teufel
speaker, running the daemon, and they are written to be executed rather than
reasoned about.

**1. Where a BlueZ sink keeps its volume.** 6a reads node and route and
multiplies them, which is correct whichever BlueZ populates — but the
calendar thresholds cannot be chosen until the real numbers are known.

```sh
ID=$(wpctl status | grep -i bluez | head -1)      # find the sink id
wpctl set-volume <id> 0.5
pw-dump | jq '.[] | select(.id==<id>) | .info.params.Props[0].channelVolumes'
pw-dump | jq '.[] | select(.type|endswith("Device")) | .info.params.Route[]?
               | select(.direction=="Output") | {name, cv: .props.channelVolumes}'
```

Record which field moved, and whether `0.5` stored `0.125` (cubic, as on
`ce2`) or `0.5` (linear). **Report both, do not assume the `ce2` answer
carries over** — the AVRCP path is a different mapping from the ALSA one.

**2. What the Teufel's own display corresponds to.** Set a few known volumes,
read the number on the speaker's screen, and record the pairs alongside the
logged effective gain:

| wpctl | speaker display | logged effective gain |
| --- | --- | --- |

This answers whether the display follows the same cubic convention. It is
worth knowing; it is *not* for converting gain to decibels, which was
considered and rejected.

**3. What ordinary and loud actually read as.** Run the daemon, play at a
level you would call normal, then at one you would call loud, five minutes
each. Read the logged effective gain for both:

```sh
media-logger --root ~/logs show today --format json | jq '.spans[].gain_cubic'
```

Those two numbers set the calendar's default thresholds. Until then the
defaults are a guess, and should be treated as one.

**4. Confirm player coverage on that host.** The table in this document was
measured on `ce2`. Check the same there, and in particular that
`mpvScripts.mpris` is in the mpv wrapper — without it mpv playback leaves no
trace at all, silently.

```sh
busctl --user list | grep mpris
```

**5. Confirm the daemon under systemd.** It must be a *user* service to reach
the session bus. Verified on `ce2`; worth re-confirming there, since a
service that starts and records nothing is the failure nobody notices.

```sh
systemctl --user status media-logger
media-logger --root ~/logs show today | head -20
```

**6. Sanity-check 6a against reality.** Change the volume mid-playback and
confirm the log follows it. Before 6a this would have recorded a flat `1.0`,
and that is precisely the defect to prove gone:

```sh
media-logger --root ~/logs show today --format json | jq '.spans[].gain_cubic'
```

#### 6g. What the report can speak for — *done*

A report that cannot tell *nothing played* from *nothing was recorded* can be
read, in perfect good faith, as evidence of a quiet month that nobody
observed. The daemon was never running on `ce2` — enabled, but never started
— and the reports said only that no playback had been found.

**Coverage is derived from the beats, not declared.** Every record is proof
the daemon was alive at that moment, and a collapsed heartbeat is proof for
every beat it stands for. Merging those moments gives the stretches the
daemon was up; a gap longer than three of its own beats ends a stretch. The
beat interval is not assumed either — a collapsed run states it, so a host
beating every twenty seconds and one beating every minute are both judged by
their own clock. (Where a run only implies its interval, as every run did
before `every_s`, the host's interval is the *median* of what its runs
imply. It was the largest, which one run stretched across a night's sleep
set to several minutes — Phase 7.)

**A day is only as recorded as its least covered host.** Playback on the
machine that was down leaves no trace, so a day where one of two hosts was
off is a day the report cannot fully speak for. Five minutes of slack keeps
a restart from marking a day incomplete — and five minutes is already the
window a level has to hold to count as sustained.

**It is stated above the data, not in the footer.** It changes how
everything below has to be read. The calendar hatches unrecorded days and
dashes the partial ones, achromatically: the fill means loudness, and this
is not a quantity but a statement about whether there is one. For an instant
— "what was playing at 23:40" — the note is about that moment, because the
answer "nothing" is worth nothing unless the logger was running at 23:40.

### Phase 7 — sleep — *done*

Found by reading a report against the machine's own journal. `ce3` is a
laptop; it had suspended 87 times in four weeks, for 274 hours, and the
report showed **53 hours of playback inside those suspends** — 27% of
everything it reported, 17 hours of it in quiet hours — and counted 150 of
the 274 hours as the daemon running. The daemon wrote nothing while the
machine slept. Every one of those hours was inferred.

Two inferences, in two places.

**The report joined two sightings across a silence.** A track playing at
00:32, the lid closed, the lid opened at 13:53. The log was honest: a beat,
then nothing for thirteen hours. But a span ran from one sample to the next
however far apart they were, and the first line of the afternoon was the
sink changing — which carries no player state, so it was read against the
state of the night before. Thirteen and a half hours of one record, five and
a half in quiet hours, with a maximum of 75% beside the name of a speaker
that never played above 28%: the laptop's own speaker, as it stood at the
moment of waking.

**The daemon joined two samples across a silence.** A run continued while
the state matched and an hour had not passed, and the hour was counted on
the monotonic clock, which stops for a suspend. A stream open at 05:14, the
machine asleep from 05:38 to 13:21, the same stream open at 13:23: one line,
`"beats":79,"since":"05:14:38"`, stamped 13:23:43. Read back as 79 evenly
spaced samples, that is the stream open every six minutes through a night
nobody sampled. Worse, the report took the host's beat interval to be the
largest any run implied, so lines like this one set it to many minutes and
the tolerance for a missed beat to its ceiling of an hour — and eight days
of a laptop that slept every night came out as one unbroken stretch of the
daemon running.

The `suspend` and `resume` events in the table above had been designed from
the start and never built. Nothing in the daemon knew the machine slept.

**What changed, daemon side.** A run ends at a silence and states its
interval (see *Collapsing runs*). `src/sleep.rs` watches for sleep by both
means it can be known: logind's `PrepareForSleep`, under a delay lock so
that `suspend` is on disk before anything is frozen, and the kernel's two
clocks, whose difference is checked at the top of every turn of the main
loop so that `resume` is the first line after waking whatever it was that
woke the daemon. A fresh sample follows it immediately.

**What changed, report side** — which matters more, because the logs
already written are stamped and stay as they are:

- State is forgotten after a silence of three beats, so a line that says
  nothing about players is no longer read against a stale one.
- A span ends at its last sample when the next is more than three beats on.
- A run stamped later than its samples could have lasted is read as its two
  ends. Where the rest fell is not in the line; the stretch between is
  unrecorded, which is what it was.
- The host's interval is the median of its runs, or what they state.
- A sleep the log declares is recorded time, shown as *asleep* rather than
  as running or as a gap. JSON carries the stretches.

**What it cost.** Reading a holed run as its two ends gives up the samples
that really were taken either side of the hole, because the line does not
say where the hole was. On `ce3` that is 5.1 hours over four weeks that
were sampled and are now shown as unrecorded — all but three minutes of it
one application's idle stream. It cannot be recovered from the log, only
from the journal, which is not evidence of the same kind. No new log can
contain such a run.

**Checked** against the same journal: playback reported inside a suspend
went from 53h16m to none, and running time claimed inside one from 149h46m
to six minutes, which is the beats either side of each sleep standing for
the interval after them. `ce2`, which does not sleep, reports exactly what
it did. The kernel's figure for time suspended agreed with the journal's to
within five seconds over a boot with nine hours of sleep in it, and the
delay lock shows in `systemd-inhibit --list`.

**Not checked:** an actual suspend under the new daemon. The two lines it
should produce have been written by tests and read back by the report, but
not yet by a machine going to sleep.

#### The same sound, twice

Found the same way. An evening of mpd appeared in the report track by
track, and again as one four-hour block called "Music Player Daemon". The
daemon leaves out any stream whose process owns a player on the bus; mpd is
spoken for on the bus by a separate bridge, and SMPlayer plays through an
mpv it starts, so in both cases the process test has two processes to
compare and the stream is logged as nobody's. Nineteen hours of playback on
`ce3` were counted twice. The report now folds such a stream into the
player — the rule and its limits are in the decisions table.

### Testing

Per `when-to-write-tests`, the default is no test and verification is running
the thing. Tests are warranted for the contracts below — all public, all of
which fail silently if wrong, which is the disqualifying property for a log
whose value is that it can be trusted without being watched:

- **Chain verification** — append a known sequence, verify; mutate one line,
  confirm verification fails at that line; confirm a day-boundary deletion is
  detected.
- **`resume` on a damaged tail** — truncated final line is dropped and the
  chain continues from the last intact line; a missing tree yields
  `chain_restart`, not a silent genesis; a missing `<logs-root>` refuses to
  start.
- **Volume scale conversion** — linear↔cubic round-trip, since a silent error
  here is an ~18 dB reproduction error with no visible symptom.
- **Silence is never bridged** — a sample after a long silence starts a new
  line; a span stops at its last sample; a run with a hole in it yields its
  two ends; a declared sleep is spoken for and nothing plays in it. Each is
  a reproduced bug, and each reported playback that did not happen.

## Legal and privacy notes

Not legal advice.

- **No audio is recorded.** Metadata and numeric settings only. This keeps the
  tool clear of §201 StGB, which would be a live concern for anything capturing
  sound in a shared building. The stream meter reads the computer's own
  output — never a microphone — in memory, and writes one bit; nothing it
  reads is stored. That output can carry other people's voices on a call, and
  passing them through memory to decide "something was sounding" is not
  putting them on a recording medium; it is the nearest this comes to the
  line, and the reason the meter keeps nothing.
- **The log is personal data about me** and a detailed record of my habits. It
  stays local; only hashes are transmitted. It should only be disclosed
  selectively — a single day's extract plus its anchor, not the archive.
- **The record is double-edged.** If playback did occur late at night, the log
  documents that faithfully. That is the price of a log that is credible at all,
  and it is the right trade, but it should be understood before relying on it.
- **Highest-leverage step is not technical:** ask the landlord to put complaints
  in writing with dates and times. Vague complaints cannot be rebutted; specific
  ones can. This tool is only useful against specific ones.

## Open questions

1. Ruhezeiten for this building — needs the actual *Hausordnung*, particularly
   whether Mittagsruhe and all-day Sunday rules apply.
2. Retention. Indefinite is the default; there is no reason to discard, but a
   policy should be stated rather than drifted into. At ~1.2 GB/year,
   compressing closed months is the first lever.
3. Whether to log the Scarlett monitor knob position manually on `ce2` when it
   changes, given software cannot see it.
4. Whether `ce2` has a log tree. It is almost certainly in the same state as
   `ce3` — the flake input is declared and the module never enabled — but that
   was checked from `ce3` only. If a tree does exist there, its volumes are
   recoverable by re-reporting, not lost.
5. Why the `ce2` HDMI sink reports a node of `1.0` beside a route carrying the
   volume, when both sinks on the primary machine mirror. Preferring the route
   is correct either way, so nothing is blocked on this — but it is the only
   sink measured that does not mirror, and the reason is not understood. Worth
   re-checking on `ce2` under this lens, since the last reading from that
   machine is what produced a wrong rule.
6. ~~Whether naming programs is enough.~~ Settled: it was not. A browser had
   to be named to silence a tab, and naming it would also have dropped the
   calls it carried. Streams are now listened to (*Streams are listened to*);
   naming a program is still there for a stream that does sound and should
   not be counted.
