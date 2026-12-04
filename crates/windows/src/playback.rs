//! Playback of the Linux microphone into VB-Cable's `CABLE Input` (`docs/conception.md`,
//! « Micro »): PCM s16le, 48 kHz, mono, through WASAPI in shared mode, with a 60 ms jitter
//! buffer and silence when nothing arrives.
//!
//! The session only sees the [`Speaker`] and [`Playback`] traits. The buffer logic is the
//! pure [`JitterBuffer`], tested without WASAPI. [`WasapiSpeaker`] is the real
//! implementation: each [`Speaker::start`] spawns a std thread that initializes COM (MTA),
//! opens the render device whose friendly name contains the configured name, and plays until
//! the [`Playback`] is dropped. The tokio threads never touch COM: frames reach the playback
//! thread through a bounded channel, and pushing never blocks.
//!
//! A missing device or a failed stream ends the playback thread; [`Playback::push`] then
//! reports it, and the session starts a new one. After a failure, no thread is started again
//! before [`RETRY_DELAY`], and the same failure is logged once ([`Health`]).
//!
//! Logs are decisions only, never audio: `mic playback started`, `mic playback stopped`,
//! `playback device ... not found`.

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, SyncSender, TryRecvError, TrySendError};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use passerelle_proto::{MIC_FRAME_BYTES, MIC_SAMPLE_RATE};
use tracing::{info, warn};
use wasapi::{
    AudioClient, AudioRenderClient, Device, DeviceEnumerator, Direction, SampleType, StreamMode,
    WasapiError, WaveFormat, initialize_mta,
};

/// Queued audio before playback starts, and again after an underrun: 60 ms.
const TARGET_BYTES: usize = 3 * MIC_FRAME_BYTES;

/// Beyond this much queued audio (200 ms), the oldest is dropped back to [`TARGET_BYTES`]:
/// latency stays bounded when frames arrive faster than the device plays them.
const MAX_BYTES: usize = 10 * MIC_FRAME_BYTES;

/// Frames waiting for the playback thread (1 s). Beyond, new frames are dropped.
const CHANNEL_FRAMES: usize = 50;

/// How long the playback thread waits for the device to ask for data before giving up.
const EVENT_TIMEOUT_MS: u32 = 1000;

/// After a failed playback, how long before a thread is started again.
const RETRY_DELAY: Duration = Duration::from_secs(1);

/// `SPEAKER_FRONT_CENTER` of `ksmedia.h`, the channel mask of mono (`KSAUDIO_SPEAKER_MONO`).
const SPEAKER_FRONT_CENTER: u32 = 0x4;

/// What the session needs to play the microphone.
pub trait Speaker: Send + Sync + 'static {
    /// Starts a playback stream. It plays silence until enough audio is queued, and stops
    /// when the returned [`Playback`] is dropped.
    fn start(&self) -> Box<dyn Playback>;
}

/// A playback stream. Dropping it stops the stream.
pub trait Playback: Send {
    /// Queues one `MicAudio` frame (PCM s16le, 48 kHz, mono). Never blocks. False once the
    /// stream has ended (device missing, stream failed): the frame is lost, and the playback
    /// is to be replaced.
    fn push(&mut self, frame: &[u8]) -> bool;
}

/// The jitter buffer, in bytes of PCM s16le mono.
///
/// Playback starts once [`TARGET_BYTES`] are queued; until then [`JitterBuffer::pull`]
/// gives silence. An underrun plays what is left, pads with silence, and waits for
/// [`TARGET_BYTES`] again.
#[derive(Debug, Default)]
pub struct JitterBuffer {
    queue: VecDeque<u8>,
    playing: bool,
}

impl JitterBuffer {
    /// Queues PCM bytes. An odd byte count is not whole samples: ignored, so that the
    /// queue stays aligned on samples.
    pub fn push(&mut self, pcm: &[u8]) {
        if !pcm.len().is_multiple_of(2) {
            return;
        }
        self.queue.extend(pcm);
        if self.queue.len() > MAX_BYTES {
            let excess = self.queue.len() - TARGET_BYTES;
            self.queue.drain(..excess);
        }
    }

    /// Fills `out` with what to play: queued audio when playing, silence otherwise.
    pub fn pull(&mut self, out: &mut [u8]) {
        if !self.playing && self.queue.len() >= TARGET_BYTES {
            self.playing = true;
        }
        // Whole samples only, so that the queue stays aligned.
        let taken = if self.playing {
            out.len().min(self.queue.len()) & !1
        } else {
            0
        };
        for (dst, src) in out.iter_mut().zip(self.queue.drain(..taken)) {
            *dst = src;
        }
        out[taken..].fill(0);
        if self.playing && taken < out.len() {
            self.playing = false;
        }
    }
}

/// How the playbacks of one [`WasapiSpeaker`] went: when the last one failed, and the last
/// failure logged.
#[derive(Debug, Default)]
struct Health {
    failed_at: Option<Instant>,
    logged: Option<String>,
}

impl Health {
    /// Whether a playback thread may start at `now`: not within [`RETRY_DELAY`] of a failure.
    fn may_start(&self, now: Instant) -> bool {
        self.failed_at
            .is_none_or(|at| now.saturating_duration_since(at) >= RETRY_DELAY)
    }

    /// Records a failure at `now`, and tells whether to log it: not when it is the failure
    /// already logged last.
    fn failed(&mut self, now: Instant, reason: &str) -> bool {
        self.failed_at = Some(now);
        if self.logged.as_deref() == Some(reason) {
            return false;
        }
        self.logged = Some(reason.to_owned());
        true
    }

    /// A stream started: the next failure is logged again.
    fn started(&mut self) {
        *self = Self::default();
    }
}

fn lock(health: &Mutex<Health>) -> MutexGuard<'_, Health> {
    health.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Records a failure, logged unless it is the one logged last.
fn report_failure(health: &Mutex<Health>, reason: &str) {
    if lock(health).failed(Instant::now(), reason) {
        warn!("{reason}");
    }
}

/// The real [`Speaker`]: WASAPI on the render device whose friendly name contains
/// `playback_device`.
#[derive(Debug)]
pub struct WasapiSpeaker {
    playback_device: Arc<str>,
    health: Arc<Mutex<Health>>,
}

impl WasapiSpeaker {
    pub fn new(playback_device: String) -> Self {
        Self {
            playback_device: playback_device.into(),
            health: Arc::default(),
        }
    }
}

impl Speaker for WasapiSpeaker {
    fn start(&self) -> Box<dyn Playback> {
        let (sender, frames) = mpsc::sync_channel(CHANNEL_FRAMES);
        if !lock(&self.health).may_start(Instant::now()) {
            // Too soon after a failure: a playback already ended, replaced at a later frame.
            drop(frames);
            return Box::new(WasapiPlayback { sender });
        }
        let device_name = Arc::clone(&self.playback_device);
        let health = Arc::clone(&self.health);
        let spawned = thread::Builder::new()
            .name("mic-playback".into())
            .spawn(move || run(&device_name, &frames, &health));
        if let Err(err) = spawned {
            // The receiver is gone with the closure: the playback has ended.
            report_failure(&self.health, &format!("mic playback not started: {err}"));
        }
        Box::new(WasapiPlayback { sender })
    }
}

/// The [`Playback`] of [`WasapiSpeaker`]: dropping the sender ends the playback thread.
struct WasapiPlayback {
    sender: SyncSender<Vec<u8>>,
}

impl Playback for WasapiPlayback {
    fn push(&mut self, frame: &[u8]) -> bool {
        // Full: the thread is late, the frame is dropped. Disconnected: the thread has ended.
        !matches!(
            self.sender.try_send(frame.to_vec()),
            Err(TrySendError::Disconnected(_))
        )
    }
}

/// The playback thread: plays `frames` until their sender is dropped, or until the device is
/// missing or fails.
fn run(device_name: &str, frames: &Receiver<Vec<u8>>, health: &Mutex<Health>) {
    if let Err(reason) = open_and_play(device_name, frames, health) {
        report_failure(health, &reason);
    }
}

/// Opens the render device and plays `frames` on it. The error is the line to log.
fn open_and_play(
    device_name: &str,
    frames: &Receiver<Vec<u8>>,
    health: &Mutex<Health>,
) -> Result<(), String> {
    initialize_mta()
        .ok()
        .map_err(|err| format!("mic playback not started: COM: {err}"))?;
    let device = find_render_device(device_name)
        .map_err(|err| format!("playback device {device_name} unavailable: {err}"))?
        .ok_or_else(|| format!("playback device {device_name} not found"))?;
    play(&device, frames, || lock(health).started())
        .map_err(|err| format!("mic playback failed: {err}"))
}

/// The first active render device whose friendly name contains `name`. COM must be
/// initialized on the calling thread.
fn find_render_device(name: &str) -> Result<Option<Device>, WasapiError> {
    let devices = DeviceEnumerator::new()?.get_device_collection(Direction::Render)?;
    for device in &devices {
        // An endpoint that cannot be read (removed meanwhile) is not the one looked for.
        if let Ok(device) = device
            && device
                .get_friendlyname()
                .is_ok_and(|found| found.contains(name))
        {
            return Ok(Some(device));
        }
    }
    Ok(None)
}

/// Plays `frames` on `device` until their sender is dropped, calling `started` once the
/// stream runs. COM must be initialized on the calling thread.
fn play(
    device: &Device,
    frames: &Receiver<Vec<u8>>,
    started: impl FnOnce(),
) -> Result<(), WasapiError> {
    let mut client = device.get_iaudioclient()?;
    // Without a mask, wasapi marks one channel as front left, and the engine then plays it on
    // the left channel of the stereo CABLE Input only (checked on this PC). Front center is
    // the standard mono layout: the engine spreads it to both channels.
    let format = WaveFormat::new(
        16,
        16,
        SampleType::Int,
        MIC_SAMPLE_RATE as usize,
        1,
        Some(SPEAKER_FRONT_CENTER),
    );
    let (default_period, _) = client.get_device_period()?;
    // Shared mode: autoconvert lets the audio engine convert to the device mix format.
    let mode = StreamMode::EventsShared {
        autoconvert: true,
        buffer_duration_hns: default_period,
    };
    client.initialize_client(&format, Direction::Render, mode, None)?;
    let event = client.set_get_eventhandle()?;
    let render = client.get_audiorenderclient()?;
    let bytes_per_frame = format.get_blockalign() as usize;
    let mut jitter = JitterBuffer::default();
    let mut chunk = Vec::new();

    // The buffer is filled (with silence) before starting, as WASAPI recommends.
    write_available(&client, &render, bytes_per_frame, &mut jitter, &mut chunk)?;
    client.start_stream()?;
    started();
    info!("mic playback started");
    let result = (|| {
        loop {
            event.wait_for_event(EVENT_TIMEOUT_MS)?;
            loop {
                match frames.try_recv() {
                    Ok(frame) => jitter.push(&frame),
                    Err(TryRecvError::Empty) => break,
                    Err(TryRecvError::Disconnected) => return Ok(()),
                }
            }
            write_available(&client, &render, bytes_per_frame, &mut jitter, &mut chunk)?;
        }
    })();
    let _ = client.stop_stream();
    info!("mic playback stopped");
    result
}

/// Writes as much as the device buffer has room for, from the jitter buffer.
fn write_available(
    client: &AudioClient,
    render: &AudioRenderClient,
    bytes_per_frame: usize,
    jitter: &mut JitterBuffer,
    chunk: &mut Vec<u8>,
) -> Result<(), WasapiError> {
    let frames = client.get_available_space_in_frames()? as usize;
    chunk.resize(frames * bytes_per_frame, 0);
    jitter.pull(chunk);
    render.write_to_device(chunk, None)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One 20 ms frame whose bytes are all `value`.
    fn frame(value: u8) -> Vec<u8> {
        vec![value; MIC_FRAME_BYTES]
    }

    fn pull(jitter: &mut JitterBuffer, len: usize) -> Vec<u8> {
        let mut out = vec![0xAA; len];
        jitter.pull(&mut out);
        out
    }

    #[test]
    fn silence_until_60_ms_are_queued() {
        let mut jitter = JitterBuffer::default();
        jitter.push(&frame(1));
        jitter.push(&frame(2));
        assert_eq!(pull(&mut jitter, 960), vec![0; 960]);

        jitter.push(&frame(3));
        assert_eq!(pull(&mut jitter, MIC_FRAME_BYTES), frame(1));
        assert_eq!(pull(&mut jitter, MIC_FRAME_BYTES), frame(2));
    }

    #[test]
    fn underrun_pads_with_silence_then_prefills_again() {
        let mut jitter = JitterBuffer::default();
        for value in 1..=3 {
            jitter.push(&frame(value));
        }
        assert_eq!(
            pull(&mut jitter, 2 * MIC_FRAME_BYTES).len(),
            2 * MIC_FRAME_BYTES
        );

        let out = pull(&mut jitter, 2 * MIC_FRAME_BYTES);
        assert_eq!(out[..MIC_FRAME_BYTES], frame(3));
        assert!(out[MIC_FRAME_BYTES..].iter().all(|&byte| byte == 0));

        // Back to prefilling: one frame is not enough.
        jitter.push(&frame(4));
        assert_eq!(pull(&mut jitter, 960), vec![0; 960]);
        jitter.push(&frame(5));
        jitter.push(&frame(6));
        assert_eq!(pull(&mut jitter, MIC_FRAME_BYTES), frame(4));
    }

    #[test]
    fn overflow_drops_the_oldest_back_to_60_ms() {
        let mut jitter = JitterBuffer::default();
        for value in 1..=10 {
            jitter.push(&frame(value));
        }
        assert_eq!(jitter.queue.len(), MAX_BYTES);

        jitter.push(&frame(11));
        assert_eq!(jitter.queue.len(), TARGET_BYTES);
        assert_eq!(pull(&mut jitter, MIC_FRAME_BYTES), frame(9));
    }

    #[test]
    fn odd_byte_counts_are_ignored() {
        let mut jitter = JitterBuffer::default();
        jitter.push(&[1, 2, 3]);
        assert!(jitter.queue.is_empty());
    }

    #[test]
    fn an_odd_pull_takes_whole_samples_only() {
        let mut jitter = JitterBuffer::default();
        for value in 1..=3 {
            jitter.push(&frame(value));
        }
        let out = pull(&mut jitter, 3);
        assert_eq!(out, [1, 1, 0]);
        assert_eq!(jitter.queue.len(), TARGET_BYTES - 2);
    }

    #[test]
    fn no_playback_starts_within_a_second_of_a_failure() {
        let mut health = Health::default();
        let failed = Instant::now();
        assert!(health.may_start(failed));

        health.failed(failed, "playback device CABLE Input not found");
        assert!(!health.may_start(failed + RETRY_DELAY / 2));
        assert!(health.may_start(failed + RETRY_DELAY));
    }

    #[test]
    fn the_same_failure_is_logged_once_until_a_stream_starts() {
        let mut health = Health::default();
        let now = Instant::now();
        let missing = "playback device CABLE Input not found";
        assert!(health.failed(now, missing));
        assert!(!health.failed(now + RETRY_DELAY, missing));
        assert!(health.failed(now + 2 * RETRY_DELAY, "mic playback failed: timeout"));

        health.started();
        assert!(health.may_start(now));
        assert!(health.failed(now + 3 * RETRY_DELAY, missing));
    }

    /// Right after a failure, `start` spawns no thread: its playback has already ended, so
    /// that the session replaces it at a later frame.
    #[test]
    fn a_start_too_soon_after_a_failure_has_ended() {
        let speaker = WasapiSpeaker::new("CABLE Input".into());
        lock(&speaker.health).failed(Instant::now(), "playback device CABLE Input not found");
        assert!(!speaker.start().push(&frame(1)));
    }

    /// Plays 200 ms of a 440 Hz tone on the real `CABLE Input`, then stops. Needs VB-Cable:
    /// `cargo test -p passerelle-windows -- --ignored plays_a_tone`.
    #[test]
    #[ignore = "needs VB-Cable's CABLE Input"]
    fn plays_a_tone_on_cable_input() {
        let (sender, frames) = mpsc::sync_channel(CHANNEL_FRAMES);
        let player = thread::spawn(move || {
            initialize_mta().ok().unwrap();
            let device = find_render_device("CABLE Input").unwrap().unwrap();
            play(&device, &frames, || ())
        });
        let samples_per_frame = MIC_FRAME_BYTES / 2;
        for index in 0..10 {
            let pcm: Vec<u8> = (0..samples_per_frame)
                .flat_map(|sample| {
                    let t =
                        (index * samples_per_frame + sample) as f64 / f64::from(MIC_SAMPLE_RATE);
                    let value = (t * 440.0 * std::f64::consts::TAU).sin() * 8000.0;
                    (value as i16).to_le_bytes()
                })
                .collect();
            sender.send(pcm).unwrap();
            thread::sleep(std::time::Duration::from_millis(20));
        }
        drop(sender);
        player.join().unwrap().unwrap();
    }

    /// A missing device ends the playback, which `push` then reports.
    #[test]
    #[ignore = "needs the Windows audio service"]
    fn a_playback_on_a_missing_device_ends() {
        let speaker = WasapiSpeaker::new("no such device".into());
        let mut playback = speaker.start();
        let deadline = Instant::now() + Duration::from_secs(5);
        while playback.push(&frame(1)) {
            assert!(Instant::now() < deadline, "the playback did not end");
            thread::sleep(Duration::from_millis(20));
        }
        assert!(!lock(&speaker.health).may_start(Instant::now()));
    }

    #[test]
    #[ignore = "needs the Windows audio service"]
    fn a_missing_device_is_none() {
        initialize_mta().ok().unwrap();
        assert!(find_render_device("no such device").unwrap().is_none());
    }
}
