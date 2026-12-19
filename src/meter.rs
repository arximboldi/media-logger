//! Whether a stream is making sound, which the graph cannot say.
//!
//! PipeWire calls a stream running while its program keeps it open, sound
//! or no sound. A browser tab that holds an audio context sends zeros for
//! as long as the tab is open, and was logged as ten hours of playback over
//! a night nothing played. So the daemon listens: a capture on each stream
//! no player accounts for, kept running between beats, holding only the
//! loudest sample it has seen. No audio is kept or written anywhere; the
//! log gets one yes or no per stream per beat.
//!
//! Captured the way a mixer's per-stream level meter is: `pw-record`
//! pointed at the stream's node. It is told never to fall back to a default
//! source when its stream goes, and the graph is checked every beat for
//! what actually feeds it, so a meter that ended up on a microphone could
//! not be read as the stream.

use std::collections::HashMap;
use std::io::Read;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};

use crate::audio::{Metering, Sending, METER};

/// The quietest peak that counts as sound: -70 dBFS.
///
/// Well under anything audible in a room, and well over nothing: the case
/// this exists for is a stream of exact zeros, and a stream that is only
/// dither is not one anybody heard either.
pub const FLOOR: f32 = 0.000_316;

/// Captured at the rate streams usually run at, in stereo. A lower rate
/// would drop what is above half of it, and one channel would sum a
/// signal in opposite phase to nothing; either way a stream that made
/// sound would be logged as one that did not, which is the error that
/// cannot be allowed.
const RATE: &str = "48000";
const CHANNELS: &str = "2";

/// Never a default source, never moved after its stream: a meter listens
/// to the one stream it was started on, or to nothing. Passive, so that
/// listening does not keep a stream's graph running on its own account.
/// Named, so the graph can be asked what feeds it.
fn properties() -> String {
    format!(
        "{{ node.dont-fallback = true node.dont-reconnect = true \
         node.passive = true node.name = {METER} }}"
    )
}

/// A meter on each stream, by the stream's serial.
pub struct Meters {
    taps: HashMap<u64, Tap>,
    /// Whether starting a meter has already failed and been said so, which
    /// is said once rather than every beat.
    warned: bool,
}

impl Default for Meters {
    fn default() -> Self {
        Self::new()
    }
}

impl Meters {
    pub fn new() -> Self {
        Meters {
            taps: HashMap::new(),
            warned: false,
        }
    }

    /// Whether each stream sounded since the last call, in order; `None`
    /// where that is not known.
    ///
    /// Meters follow the streams given: one is started on each that has
    /// none, and stopped once its stream is gone. A meter started now has
    /// heard nothing yet, so a stream's first beat is unmeasured -- as is
    /// any beat whose meter the graph does not show fed by its stream.
    ///
    /// `meters` is the graph's own account of the meters running, from the
    /// same sample the streams came from.
    pub fn listen(&mut self, sending: &[Sending], meters: &[Metering]) -> Vec<Option<bool>> {
        self.taps
            .retain(|serial, _| sending.iter().any(|s| s.serial == *serial));
        sending
            .iter()
            .map(|s| {
                let Some(tap) = self.taps.get_mut(&s.serial) else {
                    match Tap::start(s) {
                        Ok(tap) => {
                            self.taps.insert(s.serial, tap);
                        }
                        Err(e) if !self.warned => {
                            self.warned = true;
                            eprintln!(
                                "media-logger: cannot measure streams, so none is \
                                 known to be sounding: {e:#}"
                            );
                        }
                        Err(_) => {}
                    }
                    return None;
                };
                let reading = tap.take();
                // Ended: started again at the next beat.
                if !tap.running() {
                    self.taps.remove(&s.serial);
                    return None;
                }
                let pid = tap.child.id() as i64;
                let from = meters
                    .iter()
                    .find(|m| m.pid == pid)
                    .map(|m| m.from.as_slice())
                    .unwrap_or_default();
                if from.iter().any(|node| *node != s.node) {
                    // Fed by something other than its stream. Whatever it
                    // heard is not the stream, and it is not left listening.
                    self.taps.remove(&s.serial);
                    return None;
                }
                if from.is_empty() {
                    // Not linked yet, or no longer: nothing it reports can
                    // be the stream's.
                    return None;
                }
                reading
            })
            .collect()
    }
}

/// One running capture.
struct Tap {
    child: Child,
    heard: Arc<Mutex<Heard>>,
}

/// What a capture has heard since it was last asked.
#[derive(Default)]
struct Heard {
    samples: u64,
    peak: f32,
}

impl Heard {
    /// Takes in raw little-endian f32 samples.
    fn feed(&mut self, bytes: &[u8]) {
        for chunk in bytes.as_chunks::<4>().0 {
            let v = f32::from_le_bytes(*chunk).abs();
            // NaN compares false and is ignored, which is the right reading
            // of a sample that is not a level.
            if v > self.peak {
                self.peak = v;
            }
            self.samples += 1;
        }
    }

    /// Sounding or not since the last call, or `None` if nothing was heard
    /// at all. Starts afresh.
    fn take(&mut self) -> Option<bool> {
        let reading = (self.samples > 0).then_some(self.peak >= FLOOR);
        *self = Heard::default();
        reading
    }
}

impl Tap {
    fn start(stream: &Sending) -> anyhow::Result<Tap> {
        use anyhow::Context;
        let mut child = Command::new("pw-record")
            .args(["--target", &stream.serial.to_string()])
            .args(["--rate", RATE, "--channels", CHANNELS, "--format", "f32"])
            .args(["--raw", "-P", &properties(), "-"])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .context("running pw-record (is PipeWire installed?)")?;
        let mut out = child.stdout.take().expect("stdout is piped");
        let heard = Arc::new(Mutex::new(Heard::default()));
        let sink = Arc::clone(&heard);
        std::thread::spawn(move || {
            // A whole number of samples at a time; a read can end inside one.
            let mut buf = vec![0u8; 64 * 1024];
            let mut held = 0;
            loop {
                match out.read(&mut buf[held..]) {
                    Ok(0) | Err(_) => break,
                    Ok(n) => {
                        let have = held + n;
                        let whole = have - have % 4;
                        if let Ok(mut heard) = sink.lock() {
                            heard.feed(&buf[..whole]);
                        }
                        buf.copy_within(whole..have, 0);
                        held = have - whole;
                    }
                }
            }
        });
        Ok(Tap { child, heard })
    }

    fn take(&mut self) -> Option<bool> {
        self.heard.lock().ok()?.take()
    }

    fn running(&mut self) -> bool {
        matches!(self.child.try_wait(), Ok(None))
    }
}

impl Drop for Tap {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn bytes(samples: &[f32]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    /// The case this exists for: a stream PipeWire calls running, sending
    /// nothing but zeros.
    #[test]
    fn zeros_are_silence() {
        let mut heard = Heard::default();
        heard.feed(&bytes(&[0.0; 4800]));
        assert_eq!(heard.take(), Some(false));
    }

    #[test]
    fn a_tone_is_sound_whichever_way_it_swings() {
        let mut heard = Heard::default();
        heard.feed(&bytes(&[0.0, 0.0, -0.25, 0.0]));
        assert_eq!(heard.take(), Some(true));
        // And the next beat starts afresh.
        heard.feed(&bytes(&[0.0; 16]));
        assert_eq!(heard.take(), Some(false));
    }

    /// Nothing read is not silence: it is no measurement.
    #[test]
    fn nothing_heard_is_unknown() {
        let mut heard = Heard::default();
        assert_eq!(heard.take(), None);
    }

    #[test]
    fn dither_is_not_sound() {
        let mut heard = Heard::default();
        heard.feed(&bytes(&[0.000_03, -0.000_05]));
        assert_eq!(heard.take(), Some(false));
        heard.feed(&bytes(&[0.001]));
        assert_eq!(heard.take(), Some(true), "-60 dBFS is sound");
    }
}
