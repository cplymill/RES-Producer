//! A recording microphone has one stable feed and one device owner. Keep
//! recovery off both the encoder and the window thread, even when minimized.
use super::{
    Channel, Feed, Input, RATE, Reference,
    diagnostic::{Log, Stats},
};
#[cfg(test)]
mod tests;
use cpal::{
    Device, Stream,
    traits::{DeviceTrait, HostTrait},
};
use std::{
    sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError},
    thread,
    time::{Duration, Instant},
};
use windows::{
    Win32::{
        Foundation::HANDLE,
        System::Threading::{AvRevertMmThreadCharacteristics, AvSetMmThreadCharacteristicsW},
    },
    core::w,
};

// Register only the actual audio threads, not the whole process. The
// thread-local guard also keeps registration and release on the same thread.
struct AudioTask(HANDLE);
impl Drop for AudioTask {
    fn drop(&mut self) {
        // SAFETY: this is the handle returned on this thread, released once.
        unsafe {
            let _ = AvRevertMmThreadCharacteristics(self.0);
        }
    }
}
pub(super) fn schedule_audio(feed: &Feed) {
    thread_local! {
        static TASK: Option<AudioTask> = {
            // SAFETY: the task name is a terminated string and the index
            // is a valid output pointer. Ordinary scheduling is a safe fallback.
            unsafe { AvSetMmThreadCharacteristicsW(w!("Audio"), &mut 0).ok().map(AudioTask) }
        };
    }
    if !TASK.with(Option::is_some)
        && let Some(mic) = &mut feed.0.lock().unwrap().mic
    {
        mic.stats.priority_unavailable = true;
    }
}

const STALE: Duration = Duration::from_millis(400);
const REOPEN: Duration = Duration::from_millis(1500);
const STARTUP: Duration = Duration::from_secs(3);
const ZERO_WARNING: Duration = Duration::from_secs(5);
const RECOVERED: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(80);

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MicState {
    #[default]
    Ready,
    Checking,
    Retrying,
    Silent,
    Restored,
}
impl MicState {
    pub fn waiting(self) -> bool {
        matches!(self, Self::Checking | Self::Retrying)
    }
    pub fn warning(self) -> bool {
        matches!(self, Self::Retrying | Self::Silent)
    }
    pub fn message(self) -> Option<&'static str> {
        match self {
            Self::Ready => None,
            Self::Checking => Some("Checking microphone…"),
            Self::Retrying => Some("No microphone data. Retrying the selected mic…"),
            Self::Silent => Some("Mic signal is silent. Check the mute switch and input."),
            Self::Restored => Some("Microphone reconnected"),
        }
    }
}

pub(super) struct Health {
    checking_since: Instant,
    last: Option<Instant>,
    batch: usize,
    previous_batch: usize,
    samples: usize,
    ready: bool,
    interrupted: bool,
    pub(super) unreported_gap: bool,
    recovered: Option<Instant>,
    zero_since: Option<Instant>,
    pub(super) stats: Stats,
}
impl Health {
    fn new(now: Instant) -> Self {
        Self {
            checking_since: now,
            last: None,
            batch: 0,
            previous_batch: 0,
            samples: 0,
            ready: false,
            interrupted: false,
            unreported_gap: false,
            recovered: None,
            zero_since: None,
            stats: Stats::default(),
        }
    }
    pub(super) fn packet(&mut self, now: Instant, count: usize, peak: f32) {
        let gap = now.saturating_duration_since(self.last.unwrap_or(self.checking_since));
        self.stats.longest_gap_ms = self.stats.longest_gap_ms.max(gap.as_millis());
        if self.last.is_some() && gap >= STALE {
            if self.ready {
                self.checking_since = now;
                self.unreported_gap = true;
            }
            self.interrupted = true;
            self.samples = 0;
            self.batch = 0;
            self.ready = false;
            self.zero_since = None;
        }
        // Cleanup can split one device callback into several 10 ms blocks
        // with the same timestamp. Count that as a single delivery.
        if self.last != Some(now) {
            self.previous_batch = std::mem::take(&mut self.batch);
        }
        self.batch = (self.batch + count).min(RATE as usize);
        self.samples = (self.samples + count).min(RATE as usize);
        self.last = Some(now);
        if peak == 0. {
            self.zero_since.get_or_insert(now);
        } else {
            self.zero_since = None;
        }
        // Require at least two deliveries and 20 ms of actual data. A user
        // should never have to speak to start a take.
        if !self.ready && self.previous_batch != 0 && self.samples >= RATE as usize / 50 {
            self.ready = true;
            if self.interrupted {
                self.recovered = Some(now);
                self.interrupted = false;
            }
        }
    }
    pub(super) fn period_frames(&self) -> usize {
        // Keep a whole normal device period, but do not permanently turn a
        // scheduling spike into a large audio delay.
        self.previous_batch
            .max(self.batch)
            .clamp(RATE as usize / 100, RATE as usize / 10)
    }

    fn state(&self, now: Instant, lost: bool) -> MicState {
        let age = |t| now.saturating_duration_since(t);
        if lost || self.interrupted || age(self.last.unwrap_or(self.checking_since)) >= STALE {
            MicState::Retrying
        } else if !self.ready {
            MicState::Checking
        } else if self.zero_since.is_some_and(|t| age(t) >= ZERO_WARNING) {
            MicState::Silent
        } else if self.recovered.is_some_and(|t| age(t) < RECOVERED) {
            MicState::Restored
        } else {
            MicState::Ready
        }
    }
    fn stalled(&self, now: Instant) -> bool {
        // An occasional packet can keep the device alive indefinitely without
        // ever producing a usable pair of blocks. Bound that wait as well.
        self.last
            .is_some_and(|t| now.saturating_duration_since(t) >= REOPEN)
            || (!self.ready && now.saturating_duration_since(self.checking_since) >= STARTUP)
    }
}

impl Channel {
    pub fn priming_period(&self) -> Option<Duration> {
        if self.muted || self.gain == 0. {
            return None;
        }
        let b = self.source.as_ref()?.0.lock().unwrap();
        let frames = b
            .mic
            .as_ref()
            .map_or(RATE as usize / 100, Health::period_frames);
        (!b.lost).then(|| Duration::from_secs_f64(frames as f64 / f64::from(RATE)))
    }

    // Only the media clock acknowledges a gap. A game hitch can last long
    // enough for the microphone to disappear and recover between two frames.
    pub fn take_mic_gap(&self) -> bool {
        let Some(feed) = &self.source else {
            return false;
        };
        let mut b = feed.0.lock().unwrap();
        let lost = b.lost;
        let Some(mic) = &mut b.mic else { return false };
        let missed = std::mem::take(&mut mic.unreported_gap);
        !self.muted
            && self.gain > 0.
            && (missed || mic.state(Instant::now(), lost) == MicState::Retrying)
    }

    pub fn mic_state(&self) -> MicState {
        if self.muted || self.gain == 0. {
            return MicState::Ready;
        }
        let Some(feed) = &self.source else {
            return MicState::Ready;
        };
        let b = feed.0.lock().unwrap();
        b.mic
            .as_ref()
            .map_or(MicState::Ready, |mic| mic.state(Instant::now(), b.lost))
    }
}

impl Feed {
    pub(crate) fn microphone() -> Self {
        let feed = Self::default();
        feed.0.lock().unwrap().mic = Some(Health::new(Instant::now()));
        feed
    }
    pub(super) fn cleanup_drop(&self) {
        let mut b = self.0.lock().unwrap();
        if self.1 == b.generation
            && let Some(mic) = &mut b.mic
        {
            mic.stats.cleanup_drops += 1;
        }
    }
    fn attempt(&self, now: Instant) -> Option<Self> {
        let mut b = self.0.lock().unwrap();
        let retrying = b.generation != 0;
        let mic = b.mic.as_mut()?;
        *mic = Health {
            interrupted: retrying,
            unreported_gap: mic.unreported_gap || mic.ready,
            stats: mic.stats,
            ..Health::new(now)
        };
        b.generation = b.generation.wrapping_add(1);
        b.meter = None;
        b.frames.clear();
        b.lost = false;
        Some(Self(self.0.clone(), b.generation))
    }
}

// The UI owns this guard. Cancelling invalidates both a pending open and
// any late audio or errors from a cleanup worker belonging to that open.
pub enum Capture {
    Desktop { _stream: Stream },
    Microphone { stop: Sender<()>, feed: Feed },
}
impl Drop for Capture {
    fn drop(&mut self) {
        if let Self::Microphone { stop, feed } = self {
            let mut b = feed.0.lock().unwrap();
            b.generation = b.generation.wrapping_add(1);
            b.mic = None;
            b.lost = true;
            b.frames.clear();
            let _ = stop.send(());
        }
    }
}

pub fn connect(
    device: &Device,
    input: Input,
    reference: Option<Reference>,
) -> Result<(Capture, Feed), &'static str> {
    let Input::Mic(options) = input else {
        let (stream, feed) = super::open(device, input, reference)?;
        return Ok((Capture::Desktop { _stream: stream }, feed));
    };
    let id = device
        .id()
        .map_err(|_| "Cannot identify this microphone. Refresh devices.")?;
    let feed = Feed::microphone();
    let (stop, receiver) = mpsc::channel();
    let root = feed.clone();
    thread::Builder::new()
        .name("microphone recovery".into())
        .spawn(move || {
            run(&root, &receiver, Log::local(), |sink| {
                // Resolve a fresh, specific capture endpoint. Never ask Windows
                // for the default or match by label, even after a USB reconnect.
                let device = cpal::default_host()
                    .input_devices()
                    .ok()
                    .and_then(|mut list| list.find(|d| d.id().as_ref().ok() == Some(&id)))
                    .ok_or("unavailable")?;
                super::open_into(&device, Input::Mic(options), reference.clone(), sink)
            })
        })
        .map_err(|_| "Cannot start microphone monitoring.")?;
    Ok((
        Capture::Microphone {
            stop,
            feed: feed.clone(),
        },
        feed,
    ))
}

fn backoff(failures: u32) -> Duration {
    Duration::from_millis(250 << failures.min(3))
}

fn run<S>(
    feed: &Feed,
    stop: &Receiver<()>,
    mut log: Log,
    mut open: impl FnMut(&Feed) -> Result<S, &'static str>,
) {
    let mut failures = 0;
    while matches!(stop.try_recv(), Err(TryRecvError::Empty)) {
        let Some(sink) = feed.attempt(Instant::now()) else {
            break;
        };
        if failures == 0 {
            log.event("opening");
        }
        match open(&sink) {
            Ok(_stream) => {
                // Enumeration and driver initialization can take longer than
                // the startup watchdog. Give the running stream a full chance.
                if let Some(mic) = &mut feed.0.lock().unwrap().mic
                    && mic.last.is_none()
                {
                    mic.checking_since = Instant::now();
                }
                let mut stable = None;
                loop {
                    if !matches!(stop.recv_timeout(POLL), Err(RecvTimeoutError::Timeout)) {
                        log.event("closed");
                        return;
                    }
                    let now = Instant::now();
                    let (state, restart, stats) = {
                        let b = feed.0.lock().unwrap();
                        let Some(mic) = &b.mic else { return };
                        (
                            mic.state(now, b.lost),
                            b.lost || mic.stalled(now),
                            mic.stats,
                        )
                    };
                    log.observe(state, stats);
                    if restart {
                        log.event(if sink.lost() {
                            "device_error"
                        } else {
                            "callback_timeout"
                        });
                        break;
                    }
                    if state.waiting() {
                        stable = None;
                    } else if stable.get_or_insert(now).elapsed() >= RECOVERED {
                        failures = 0;
                    }
                }
            }
            Err(reason) => {
                let stats = feed.0.lock().unwrap().mic.as_ref().map(|m| m.stats);
                let Some(stats) = stats else { return };
                log.open_failure(reason, stats);
            }
        }
        sink.failed();
        if !matches!(
            stop.recv_timeout(backoff(failures)),
            Err(RecvTimeoutError::Timeout)
        ) {
            break;
        }
        failures = failures.saturating_add(1);
    }
    log.event("closed");
}
