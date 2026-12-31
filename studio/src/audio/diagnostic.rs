//! Local, bounded microphone health history. Only the supervisor writes;
//! never log PCM, levels, identifiers, paths or backend error strings.
use super::MicState;
use std::{
    fs::{self, OpenOptions},
    io::{self, Write},
    os::windows::fs::{MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, Instant},
};
use windows::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_REPARSE_POINT, FILE_FLAG_OPEN_REPARSE_POINT,
};

const LIMIT: u64 = 128 * 1024;

#[derive(Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Stats {
    pub xruns: u64,
    pub cleanup_drops: u64,
    pub padded: u64,
    pub skipped: u64,
    pub longest_gap_ms: u128,
    pub priority_unavailable: bool,
}

pub(crate) fn path() -> Option<PathBuf> {
    if cfg!(any(test, feature = "screenshots")) {
        return None;
    }
    Some(res_producer::storage::local()?.join("Microphone.log"))
}

fn append(file: &Path, line: &str) -> io::Result<()> {
    let Some(dir) = file.parent() else {
        return Ok(());
    };
    fs::create_dir_all(dir)?;
    let open = || -> io::Result<_> {
        let handle = OpenOptions::new()
            .append(true)
            .create(true)
            .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT.0)
            .open(file)?;
        let metadata = handle.metadata()?;
        if !metadata.is_file() || metadata.file_attributes() & FILE_ATTRIBUTE_REPARSE_POINT.0 != 0 {
            return Err(io::Error::other("Expected a regular microphone log."));
        }
        Ok((handle, metadata.len()))
    };
    let (mut out, size) = open()?;
    if size.saturating_add(line.len() as u64) > LIMIT {
        drop(out);
        fs::rename(file, file.with_extension("previous.log"))?;
        out = open()?.0;
    }
    out.write_all(line.as_bytes())
}

pub(super) struct Log {
    file: Option<PathBuf>,
    opened: Instant,
    last: Instant,
    state: Option<MicState>,
    failure: Option<&'static str>,
    stats: Stats,
    reported: Stats,
}

impl Log {
    pub fn local() -> Self {
        let now = Instant::now();
        Self {
            file: path(),
            opened: now,
            last: now,
            state: None,
            failure: None,
            stats: Stats::default(),
            reported: Stats::default(),
        }
    }

    pub fn event(&mut self, event: &'static str) {
        let Some(file) = &self.file else { return };
        let s = self.stats;
        let line = format!(
            "{} pid={} elapsed_ms={} {event} xruns={} cleanup_drops={} padded_frames={} skipped_frames={} max_callback_gap_ms={} priority_unavailable={}\n",
            time::OffsetDateTime::now_utc(),
            std::process::id(),
            self.opened.elapsed().as_millis(),
            s.xruns,
            s.cleanup_drops,
            s.padded,
            s.skipped,
            s.longest_gap_ms,
            s.priority_unavailable,
        );
        // Logging must never decide whether the microphone can run.
        if append(file, &line).is_ok() {
            self.reported = s;
        }
        self.last = Instant::now();
    }

    pub fn open_failure(&mut self, reason: &str, stats: Stats) {
        // Keep trying an unplugged mic, but don't let identical failures
        // crowd the first warning out of the history.
        let code = if reason == "unavailable" {
            "unavailable"
        } else {
            "open_failed"
        };
        self.stats = stats;
        self.state = None;
        if self.failure != Some(code) || self.last.elapsed() >= Duration::from_secs(60) {
            self.failure = Some(code);
            self.event(code);
        }
    }

    pub fn observe(&mut self, state: MicState, stats: Stats) {
        self.failure = None;
        self.stats = stats;
        if self.state != Some(state) {
            self.state = Some(state);
            self.event(match state {
                MicState::Checking => "checking",
                MicState::Ready => "ready",
                MicState::Silent => "digital_silence",
                MicState::Retrying => "waiting_for_samples",
                MicState::Restored => "recovered",
            });
        } else if self.reported != stats && self.last.elapsed() >= Duration::from_secs(15) {
            self.event("timing");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn local_log_is_bounded_and_reports_even_a_single_missed_period() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("Microphone.log");
        assert!(path().is_none(), "tests must not write to a live profile");
        let mut log = Log {
            file: Some(file.clone()),
            ..Log::local()
        };
        log.observe(MicState::Ready, Stats::default());
        let sample = Stats {
            xruns: 1,
            cleanup_drops: 2,
            padded: 480,
            skipped: 32,
            longest_gap_ms: 130,
            priority_unavailable: false,
        };
        log.observe(MicState::Ready, sample);
        log.last -= Duration::from_secs(18);
        log.observe(MicState::Ready, sample);
        log.observe(MicState::Retrying, sample);
        log.observe(MicState::Restored, sample);
        let text = fs::read_to_string(&file).unwrap();
        assert_eq!(text.lines().count(), 4);
        assert!(text.contains("timing xruns=1 cleanup_drops=2 padded_frames=480"));
        assert!(text.contains("waiting_for_samples"));
        assert!(text.contains("recovered"));
        assert!(!text.contains(temp.path().to_str().unwrap()));
        for _ in 0..3 {
            let handle = OpenOptions::new().write(true).open(&file).unwrap();
            handle.set_len(LIMIT).unwrap();
            drop(handle);
            log.event("opening");
            assert!(fs::metadata(&file).unwrap().len() < LIMIT);
            assert_eq!(
                fs::metadata(file.with_extension("previous.log"))
                    .unwrap()
                    .len(),
                LIMIT
            );
        }
        assert_eq!(temp.path().read_dir().unwrap().count(), 2);
    }

    #[test]
    fn repeated_disconnects_are_coalesced_without_recording_driver_details() {
        let temp = tempfile::tempdir().unwrap();
        let file = temp.path().join("Microphone.log");
        let mut log = Log {
            file: Some(file.clone()),
            ..Log::local()
        };
        for _ in 0..600 {
            log.open_failure("potentially identifying backend message", Stats::default());
        }
        log.open_failure("unavailable", Stats::default());
        log.last -= Duration::from_secs(61);
        log.open_failure(
            "unavailable",
            Stats {
                padded: 42,
                ..Stats::default()
            },
        );
        log.observe(MicState::Restored, Stats::default());
        let lines = fs::read_to_string(file).unwrap();
        assert_eq!(lines.lines().count(), 4);
        assert!(lines.contains("open_failed") && lines.contains("recovered"));
        assert!(lines.contains("padded_frames=42"));
        assert!(!lines.contains("backend message"));
    }

    #[test]
    fn a_blocked_log_location_never_panics_or_replaces_existing_data() {
        let root = tempfile::tempdir().unwrap();
        let occupied = root.path().join("blocked");
        fs::write(&occupied, b"existing").unwrap();
        let mut log = Log {
            file: Some(occupied.join("Microphone.log")),
            ..Log::local()
        };
        log.event("opening");
        log.observe(MicState::Retrying, Stats::default());
        assert_eq!(fs::read(occupied).unwrap(), b"existing");
    }
}
