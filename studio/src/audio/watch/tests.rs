use super::*;
use crate::{
    audio::{self, CAPTURE_FRAMES},
    capture::Pixels,
    destination::Platform,
    encoder::{self, Codec, Quality},
    engine::Engine,
    scene::Scene,
};
use std::sync::mpsc::RecvTimeoutError;

fn mic(feed: &Feed) -> Channel {
    Channel {
        source: Some(feed.clone()),
        ..Channel::default()
    }
}

#[test]
fn readiness_tracks_fresh_data_not_speech_and_resets_after_gaps() {
    let now = Instant::now();
    let mut m = Health::new(now);
    assert_eq!(m.state(now, false), MicState::Checking);
    assert_eq!(m.state(now + STALE, false), MicState::Retrying);
    assert!(!m.stalled(now + REOPEN));
    assert!(m.stalled(now + STARTUP));
    m.packet(now, 960, 0.);
    assert!(m.state(now, false).waiting());
    m.packet(now, 1, 0.);
    assert!(m.state(now, false).waiting());
    m.packet(now + Duration::from_millis(1), 480, 0.);
    assert_eq!(
        m.state(now + Duration::from_millis(1), false),
        MicState::Ready
    );
    for i in 1..=500 {
        m.packet(now + Duration::from_millis(10 * i), 480, 0.);
    }
    let last = now + ZERO_WARNING;
    assert_eq!(m.state(last, false), MicState::Silent);
    assert!(!m.stalled(last));
    assert!(!m.state(last, false).waiting());
    m.packet(last, 480, 0.01);
    assert_eq!(m.state(last, false), MicState::Ready);
    assert_eq!(m.state(last, true), MicState::Retrying);
    assert_eq!(m.state(last + STALE, false), MicState::Retrying);
    assert!(!m.stalled(last + STALE));
    assert!(m.stalled(last + REOPEN));
    m.packet(last + REOPEN, 480, 0.1);
    assert!(m.state(last + REOPEN, false).waiting());
    let resumed = last + REOPEN + Duration::from_millis(10);
    m.packet(resumed, 480, 0.1);
    assert_eq!(m.state(resumed, false), MicState::Restored);
}

#[test]
fn long_device_periods_get_a_full_first_frame_and_remain_in_sync() {
    let now = Instant::now();
    let f = Feed::microphone();
    let ch = mic(&f);
    let period = Duration::from_millis(80);
    // A cleaned 80 ms device callback arrives as eight adjacent blocks.
    let deliver = |when| {
        for _ in 0..8 {
            f.capture(&[[0.25; 2]; 480], when);
        }
    };
    deliver(now - period);
    assert_eq!(ch.mic_state(), MicState::Checking);
    deliver(now);
    assert_eq!(ch.mic_state(), MicState::Ready);
    assert_eq!(ch.priming_period(), Some(period));
    let mut p = crate::scene::Program::default();
    p.channels[1] = ch;
    let before = Instant::now();
    let first = p.start_clock(60);
    assert!(first >= before + period + Duration::from_millis(16));
    assert!(f.0.lock().unwrap().frames.is_empty());
    // Simulate a callback every 80 ms and mix 400 ms at 60 fps. Tick zero
    // starts after one period plus one video frame.
    let mut batches = 0;
    for tick in 0..24 {
        let due = (tick + 1) * 800 + 3840;
        while (batches + 1) * 3840 <= due {
            batches += 1;
            deliver(before + period * batches);
        }
        let pcm = audio::mix(&p.channels, 800, false);
        assert!(pcm.as_chunks::<4>().0.iter().all(|s| *s == [0, 32, 0, 32]));
    }
    let stats = f.0.lock().unwrap().mic.as_ref().unwrap().stats;
    assert_eq!((stats.padded, stats.skipped), (0, 0));
}

#[test]
fn sporadic_packets_cannot_defeat_the_startup_or_recovery_deadline() {
    let now = Instant::now();
    let mut m = Health::new(now);
    for i in 0..=6 {
        let at = now + Duration::from_millis(500 * i);
        m.packet(at, 480, 0.2);
        assert!(m.state(at, false).waiting());
        assert_eq!(m.stalled(at), i == 6);
    }
    let mut m = Health::new(now);
    for i in 0..=600 {
        m.packet(now + Duration::from_millis(10 * i), 480, 0.2);
    }
    let first_late = now + Duration::from_millis(6500);
    m.packet(first_late, 480, 0.2);
    assert!(!m.stalled(first_late));
    m.packet(first_late + Duration::from_millis(10), 480, 0.2);
    assert_eq!(
        m.state(first_late + Duration::from_millis(10), false),
        MicState::Restored
    );
    assert!(!m.stalled(first_late + STALE));
    for i in 1..=7 {
        let at = first_late + Duration::from_millis(500 * i);
        m.packet(at, 480, 0.2);
        assert_eq!(m.stalled(at), i == 7);
    }
}

#[test]
fn studio_does_not_start_with_a_stalled_selected_mic_but_honors_intentional_silence() {
    let dir = tempfile::tempdir().unwrap();
    let mut e = Engine::new(dir.path().to_owned());
    e.program.screen.set(Pixels {
        width: 2,
        height: 2,
        bgra: vec![0; 16],
    });
    assert!(e.can_start());
    let f = Feed::microphone();
    e.program.channels[1] = mic(&f);
    e.start_recording();
    assert!(!e.active());
    assert_eq!(dir.path().read_dir().unwrap().count(), 0);
    e.program.channels[1].muted = true;
    assert!(e.can_start());
    e.program.channels[1].muted = false;
    e.program.channels[1].gain = 0.;
    assert!(e.can_start());
    e.program.channels[1].gain = 1.;
    for scene in [Scene::Break, Scene::Starting, Scene::Ending] {
        e.switch(scene);
        assert!(e.can_start());
    }
    e.switch(Scene::Screen);
    assert!(!e.can_start());
    for _ in 0..2 {
        f.capture(&[[0.; 2]; 480], Instant::now());
    }
    assert!(e.can_start());
    f.failed();
    assert!(!e.can_start());
    assert!(e.program.mic_state().warning());
}

#[test]
fn recorder_absorbs_a_350ms_game_hitch_and_trims_excess_without_stretching() {
    let game = Feed::default();
    let voice = Feed::microphone();
    let sources = [mic(&game), mic(&voice)];
    let mix = |n| audio::mix(&sources, n, false);
    let normal = RATE as usize / 30;
    let now = Instant::now();
    for i in 0..35 {
        let captured = now + Duration::from_millis(i * 10);
        game.capture(&[[0.5, 0.]; 480], captured);
        voice.capture(&[[0., 0.25]; 480], captured);
    }
    let pcm = mix(35 * 480);
    assert_eq!(pcm.len(), 35 * 480 * 4);
    assert!(pcm.as_chunks::<4>().0.iter().all(|p| *p == [0, 64, 0, 32]));
    for i in 35..135 {
        voice.capture(&[[0., 0.25]; 480], now + Duration::from_millis(i * 10));
    }
    assert_eq!(voice.0.lock().unwrap().frames.len(), CAPTURE_FRAMES);
    let pcm = mix(normal);
    assert!(pcm.as_chunks::<4>().0.iter().all(|p| *p == [0, 0, 0, 32]));
    let b = voice.0.lock().unwrap();
    assert_eq!(b.frames.len(), RATE as usize / 25);
    let stats = b.mic.as_ref().unwrap().stats;
    assert_eq!(stats.padded, 0);
    assert!(stats.skipped > 0);
}

#[test]
fn late_audio_cannot_cross_a_mute_pause_or_reconnect_boundary() {
    let f = Feed::microphone();
    let old = f.attempt(Instant::now()).unwrap();
    let channel = mic(&f);
    let pre_cut = Instant::now();
    old.capture(&[[1.; 2]; 960], pre_cut);
    channel.flush();
    old.capture(&[[1.; 2]; 960], pre_cut);
    let next = f.attempt(Instant::now()).unwrap();
    old.capture(&[[1.; 2]; 960], Instant::now());
    old.failed();
    old.device_error(cpal::ErrorKind::DeviceNotAvailable.into());
    assert!(!next.lost());
    assert!(
        audio::mix(std::slice::from_ref(&channel), 960, false)
            .iter()
            .all(|s| *s == 0)
    );
    next.capture(&[[0.25; 2]; 480], Instant::now());
    next.capture(&[[0.25; 2]; 480], Instant::now());
    assert_eq!(channel.mic_state(), MicState::Restored);
    let pcm = audio::mix(&[channel], 960, false);
    assert!(pcm.as_chunks::<4>().0.iter().all(|s| *s == [0, 32, 0, 32]));
}

#[test]
fn restored_between_frames_still_warns_once_but_never_across_takes() {
    let root = Feed::microphone();
    let channel = mic(&root);
    let first = root.attempt(Instant::now()).unwrap();
    first.test_period(1);
    first.test_period(1);
    assert!(!channel.take_mic_gap());
    first.device_error(cpal::ErrorKind::RealtimeDenied.into());
    assert!(!first.lost());
    first.device_error(cpal::ErrorKind::DeviceChanged.into());
    assert!(first.lost());
    let second = root.attempt(Instant::now()).unwrap();
    second.test_period(1);
    second.test_period(1);
    assert_eq!(channel.mic_state(), MicState::Restored);
    assert!(channel.take_mic_gap());
    assert!(!channel.take_mic_gap());
    second.test_disconnect();
    let third = root.attempt(Instant::now()).unwrap();
    third.test_period(1);
    third.test_period(1);
    channel.flush();
    assert!(!channel.take_mic_gap());
    let mut b = root.0.lock().unwrap();
    let m = b.mic.as_mut().unwrap();
    assert!(m.stats.priority_unavailable);
    m.last = Some(Instant::now() - STALE);
    drop(b);
    third.test_period(1);
    third.test_period(1);
    assert!(channel.take_mic_gap());
    assert!(!channel.take_mic_gap());
    let muted = Channel {
        muted: true,
        ..channel.clone()
    };
    third.test_disconnect();
    let fourth = root.attempt(Instant::now()).unwrap();
    fourth.test_period(1);
    fourth.test_period(1);
    assert!(!muted.take_mic_gap());
    assert!(!channel.take_mic_gap());
}

#[test]
fn watchdog_reopens_a_failed_stream_in_place_and_stops_retrying_when_released() {
    let root = Feed::microphone();
    let ch = mic(&root);
    let (stop, rx) = mpsc::channel();
    let guard = Capture::Microphone {
        feed: root.clone(),
        stop,
    };
    let (tx, attempts) = mpsc::channel();
    let handle = thread::spawn(move || {
        let mut i = 0;
        run(&root, &rx, Log::local(), |f| {
            i += 1;
            tx.send(f.clone()).unwrap();
            if i == 2 { Err("unavailable") } else { Ok(()) }
        });
    });
    let next = || attempts.recv_timeout(Duration::from_secs(5)).unwrap();
    let first = next();
    for _ in 0..2 {
        first.capture(&[[0.2; 2]; 480], Instant::now());
    }
    assert_eq!(ch.mic_state(), MicState::Ready);
    first.device_error(cpal::ErrorKind::Xrun.into());
    assert!(!first.lost());
    first.device_error(cpal::ErrorKind::StreamInvalidated.into());
    assert_eq!(ch.mic_state(), MicState::Retrying);
    let _failed = next();
    let replacement = next();
    for _ in 0..2 {
        replacement.capture(&[[0.2; 2]; 480], Instant::now());
    }
    assert_eq!(ch.mic_state(), MicState::Restored);
    first.failed();
    assert!(!replacement.lost());
    assert_eq!(
        replacement
            .0
            .lock()
            .unwrap()
            .mic
            .as_ref()
            .unwrap()
            .stats
            .xruns,
        1
    );
    drop(guard);
    handle.join().unwrap();
    replacement.capture(&[[0.9; 2]; 480], Instant::now());
    assert!(replacement.0.lock().unwrap().frames.is_empty());
    assert!(matches!(
        attempts.recv_timeout(POLL),
        Err(RecvTimeoutError::Disconnected)
    ));
    assert_eq!(backoff(0), Duration::from_millis(250));
    assert_eq!(backoff(u32::MAX), Duration::from_secs(2));
}

#[test]
fn studio_saved_mix_keeps_the_game_and_resumes_voice_in_the_same_mp4() {
    check_recording_and_streams(Quality::new(320, 180, 30, 640), Codec::Cpu);
}

#[test]
#[ignore = "requires 1080p60 hardware H.264, simulated devices and loopback only"]
fn hardware_mic_recovery_during_dual_stream_and_recording() {
    let q = Quality::PRESETS[3];
    let codec = encoder::detect(q);
    assert_ne!(codec, Codec::Cpu);
    check_recording_and_streams(q, codec);
}

fn check_recording_and_streams(quality: Quality, codec: Codec) {
    let dir = tempfile::tempdir().unwrap();
    let mut engine = Engine::new(dir.path().into());
    engine.quality = quality;
    engine.codec = codec;
    engine.program.screen.set(Pixels {
        width: 320,
        height: 180,
        bgra: [90, 35, 210, 255].repeat(320 * 180),
    });
    let game = Feed::default();
    let voice = Feed::microphone();
    // Only the simulated driver is under test control. The same recovery
    // worker used for WASAPI must reacquire the device for both outputs.
    let (stop, rx) = mpsc::channel();
    let guard = Capture::Microphone {
        stop,
        feed: voice.clone(),
    };
    let (opened, attempts) = mpsc::channel();
    let (allow_open, available) = mpsc::channel();
    let root = voice.clone();
    let worker = thread::spawn(move || {
        run(&root, &rx, Log::local(), |sink| {
            available.recv_timeout(Duration::from_secs(15)).unwrap();
            opened.send(sink.clone()).unwrap();
            Ok(())
        })
    });
    let reconnect = || {
        allow_open.send(()).unwrap();
        attempts.recv_timeout(Duration::from_secs(5)).unwrap()
    };
    let first = reconnect();
    engine.program.channels = [mic(&game), mic(&voice)];
    first.test_period(1);
    first.test_period(1);
    engine.start_recording();
    // These are two real RTMP receivers bound to 127.0.0.1, no account
    // credentials, network destinations or desktop capture.
    let receivers = Platform::BOTH.map(|platform| engine.local_stream(platform));
    let pump = |engine: &mut Engine, source: Option<&Feed>, ms| {
        let start = Instant::now();
        loop {
            game.test_period(0);
            if let Some(f) = source {
                f.test_period(1)
            }
            engine.sync();
            assert!(engine.recording().is_some(), "{:?}", engine.notice);
            let elapsed = start.elapsed();
            if engine.recording().unwrap().started.is_some()
                && Platform::BOTH
                    .iter()
                    .all(|&p| engine.stream(p).is_some_and(|t| t.started.is_some()))
                && elapsed >= Duration::from_millis(ms)
            {
                break;
            }
            assert!(elapsed < Duration::from_secs(12));
            thread::sleep(Duration::from_millis(10));
        }
    };
    pump(&mut engine, Some(&first), 0);
    pump(&mut engine, Some(&first), 450);
    first.test_disconnect();
    pump(&mut engine, None, 780);
    assert_eq!(engine.program.mic_state(), MicState::Retrying);
    assert!(engine.recording().is_some_and(|t| !t.stopping()));
    let replacement = reconnect();
    assert_ne!(replacement.1, first.1);
    pump(&mut engine, Some(&replacement), 580);
    assert!(!engine.program.mic_state().waiting());
    engine.stop_all();
    let start = Instant::now();
    while engine.active() {
        engine.sync();
        assert!(start.elapsed() < Duration::from_secs(10));
        thread::sleep(Duration::from_millis(10));
    }
    drop(guard);
    worker.join().unwrap();
    let file = engine.last.as_ref().unwrap();
    for receiver in receivers {
        let tags = receiver.join().unwrap();
        assert!(tags.windows(2).all(|w| w[0].ms <= w[1].ms));
        let tail = |video| {
            tags.iter()
                .rev()
                .find(|tag| tag.video == video && tag.data[1] == 1)
                .unwrap()
                .ms
        };
        assert!(tail(false) >= 1200);
        assert!(tail(true).abs_diff(tail(false)) < 120);
    }
    assert!(
        engine
            .notice
            .as_ref()
            .is_some_and(|s| s.contains(audio::GAP_WARNING))
    );
    crate::rehearsal::check_movie(file);
    let frames = crate::rehearsal::samples(file);
    let energy = |period: &[[i16; 2]], i: usize| {
        period
            .iter()
            .map(|s| u64::from(s[i].unsigned_abs()))
            .sum::<u64>()
            / period.len() as u64
    };
    assert!(frames.len() > RATE as usize);
    assert!(
        energy(&frames[..9600], 1) > 500,
        "first 200 ms missing the mic"
    );
    assert!(
        energy(&frames[frames.len() - 14400..], 1) > 500,
        "voice never recovered"
    );
    let during = frames
        .as_chunks::<4800>()
        .0
        .iter()
        .filter(|chunk| energy(&chunk[..], 0) > 1000 && energy(&chunk[..], 1) < 200)
        .count();
    assert!(
        during >= 3,
        "expected the game to continue during the mic outage, got {during} full periods"
    );
}

#[test]
fn cancelled_open_is_inert_even_when_the_driver_returns_late() {
    let feed = Feed::microphone();
    let (stop, rx) = mpsc::channel();
    let guard = Capture::Microphone {
        stop,
        feed: feed.clone(),
    };
    let (opening, opened) = mpsc::channel();
    let (finish, wait) = mpsc::channel();
    let root = feed.clone();
    let handle = thread::spawn(move || {
        run(&root, &rx, Log::local(), |sink| {
            opening.send(()).unwrap();
            wait.recv_timeout(Duration::from_secs(5)).unwrap();
            sink.test_period(1);
            Ok(())
        })
    });
    opened.recv_timeout(Duration::from_secs(5)).unwrap();
    drop(guard);
    finish.send(()).unwrap();
    handle.join().unwrap();
    assert!(feed.0.lock().unwrap().frames.is_empty());
    assert!(feed.attempt(Instant::now()).is_none());
}

#[test]
fn a_driver_that_stops_sending_without_an_error_is_reopened() {
    let feed = Feed::microphone();
    let (stop, rx) = mpsc::channel();
    let guard = Capture::Microphone {
        stop,
        feed: feed.clone(),
    };
    let (ready, attempts) = mpsc::channel();
    let root = feed.clone();
    let worker = thread::spawn(move || {
        run(&root, &rx, Log::local(), |sink| {
            sink.test_period(1);
            sink.test_period(1);
            ready.send(sink.clone()).unwrap();
            Ok(())
        })
    });
    let first = attempts.recv_timeout(Duration::from_secs(5)).unwrap();
    assert!(!first.lost());
    let second = attempts.recv_timeout(Duration::from_secs(6)).unwrap();
    assert_ne!(first.1, second.1);
    assert_eq!(mic(&feed).mic_state(), MicState::Restored);
    first.test_disconnect();
    assert!(!second.lost());
    drop(guard);
    worker.join().unwrap();
}
