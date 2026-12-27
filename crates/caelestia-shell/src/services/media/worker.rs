//! Keep native SMTC callbacks and their heap in a disposable process.
use super::{MediaCommand, MediaState, MediaTimeline, SharedBitmap, smtc_thread};
use crate::event_bus::EventSender;
use caelestia_core::state::ShellEvent;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::thread;
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum Update {
    Alive,
    Timeline(Option<MediaTimeline>),
    Media(MediaState),
}

/// One command to the worker: its letter, then a value for those that take one.
type Frame = [u8; 3];

fn decode_command(frame: Frame) -> Option<MediaCommand> {
    Some(match frame[0] {
        b'p' => MediaCommand::PlayPause,
        b'n' => MediaCommand::Next,
        b'b' => MediaCommand::Prev,
        b's' => {
            let value = u16::from_le_bytes([frame[1], frame[2]]);
            MediaCommand::Seek(f32::from(value) / f32::from(u16::MAX))
        }
        _ => return None,
    })
}

const MAX_HEADER: usize = 1024 * 1024;
const ART_BYTES: usize = 256 * 256 * 4;

// The art byte of a frame. Playback events are frequent and the art is 256 KB,
// so pixels only cross the pipe when they change.
const NO_ART: u8 = 0;
const NEW_ART: u8 = 1;
const SAME_ART: u8 = 2;

/// `sent` is the art the reader currently holds.
fn write_update(mut out: impl Write, update: &Update, sent: &mut Option<SharedBitmap>) -> io::Result<()> {
    let header = serde_json::to_vec(update)?;
    let art = match update {
        Update::Media(state) => state.art_bgra.as_ref(),
        _ => None,
    };
    if header.len() > MAX_HEADER || art.is_some_and(|a| a.2.len() != ART_BYTES) {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let kind = match (art, &*sent) {
        (None, _) => NO_ART,
        (Some(art), Some(sent)) if Arc::ptr_eq(art, sent) => SAME_ART,
        _ => NEW_ART,
    };
    out.write_all(&(header.len() as u32).to_le_bytes())?;
    out.write_all(&[kind])?;
    out.write_all(&header)?;
    if let Some(bitmap) = art && kind == NEW_ART {
        out.write_all(&bitmap.2)?;
    }
    // Only media frames describe the art. A heartbeat leaves it alone.
    if matches!(update, Update::Media(_)) {
        *sent = art.cloned();
    }
    out.flush()
}

fn read_update(mut input: impl Read, cached: &mut Option<SharedBitmap>) -> io::Result<Update> {
    let mut prefix = [0; 5];
    input.read_exact(&mut prefix)?;
    let len = u32::from_le_bytes(prefix[..4].try_into().unwrap()) as usize;
    if len > MAX_HEADER || prefix[4] > SAME_ART {
        return Err(io::ErrorKind::InvalidData.into());
    }
    let mut header = vec![0; len];
    input.read_exact(&mut header)?;
    let mut update = serde_json::from_slice(&header)?;
    if let Update::Media(state) = &mut update {
        match prefix[4] {
            NEW_ART => {
                let mut pixels = vec![0; ART_BYTES];
                input.read_exact(&mut pixels)?;
                if cached.as_ref().is_none_or(|a| a.2 != pixels) {
                    *cached = Some(Arc::new((256, 256, pixels)));
                }
            }
            SAME_ART if cached.is_some() => {}
            NO_ART => *cached = None,
            _ => return Err(io::ErrorKind::InvalidData.into()),
        }
        state.art_bgra = cached.clone();
    } else if prefix[4] != NO_ART {
        return Err(io::ErrorKind::InvalidData.into());
    }
    Ok(update)
}

pub(super) fn publish(update: Update, sent_art: &mut Option<SharedBitmap>) {
    if write_update(io::stdout().lock(), &update, sent_art).is_err() {
        std::process::exit(1);
    }
}

pub fn run_worker() {
    let (tx, rx) = mpsc::channel();
    let controls = tx.clone();
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut frame = Frame::default();
        while input.read_exact(&mut frame).is_ok() {
            let Some(cmd) = decode_command(frame) else { break };
            if controls.send(cmd).is_err() {
                break;
            }
        }
        // Parent closed its pipe. A blocked WinRT call must not orphan us.
        std::process::exit(0);
    });
    smtc_thread(tx, rx);
}

#[derive(Clone, Default)]
pub struct MediaController(Arc<Mutex<Option<mpsc::SyncSender<Frame>>>>);

impl MediaController {
    fn send(&self, frame: Frame) {
        if let Ok(guard) = self.0.lock() {
            if let Some(tx) = guard.as_ref() {
                let _ = tx.try_send(frame);
            }
        }
    }
    pub fn play_pause(&self) {
        self.send([b'p', 0, 0]);
    }
    pub fn next(&self) {
        self.send([b'n', 0, 0]);
    }
    pub fn prev(&self) {
        self.send([b'b', 0, 0]);
    }
    pub fn seek(&self, fraction: f32) {
        let [low, high] = ((fraction.clamp(0., 1.) * f32::from(u16::MAX)).round() as u16).to_le_bytes();
        self.send([b's', low, high]);
    }
}

fn supervise(sender: &EventSender, controller: &MediaController) -> io::Result<()> {
    let mut child = Command::new(std::env::current_exe()?)
        .arg("--media-worker")
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()?;
    let mut input = child.stdout.take().unwrap();
    let mut output = child.stdin.take().unwrap();
    let (tx, rx) = mpsc::sync_channel::<Frame>(8);
    *controller.0.lock().unwrap() = Some(tx);
    let writer = thread::spawn(move || {
        while let Ok(frame) = rx.recv() {
            if output.write_all(&frame).is_err() {
                break;
            }
        }
    });
    let (updates, events) = mpsc::sync_channel(4);
    let reader = thread::spawn(move || {
        let mut cached = None;
        while let Ok(update) = read_update(&mut input, &mut cached) {
            if updates.send(update).is_err() {
                break;
            }
        }
    });
    while let Ok(update) = events.recv_timeout(Duration::from_secs(20)) {
        match update {
            Update::Alive => (),
            Update::Media(state) => sender.send(ShellEvent::MediaUpdated(state)),
            Update::Timeline(t) => sender.send(ShellEvent::TimelineUpdated(t)),
        }
    }
    *controller.0.lock().unwrap() = None;
    drop(events);
    let _ = child.kill();
    let result = child.wait();
    let _ = writer.join();
    let _ = reader.join();
    sender.send(ShellEvent::MediaUpdated(MediaState::default()));
    result.map(|_| ())
}

pub fn spawn_media_service(sender: EventSender) -> MediaController {
    let controller = MediaController::default();
    let worker = controller.clone();
    thread::Builder::new()
        .name("media-supervisor".into())
        .spawn(move || {
            let mut delay = 1;
            while Arc::strong_count(&worker.0) > 1 {
                let start = std::time::Instant::now();
                if let Err(error) = supervise(&sender, &worker) {
                    eprintln!("Media worker failed: {error}");
                }
                if start.elapsed().as_secs() >= 60 {
                    delay = 1;
                }
                thread::sleep(Duration::from_secs(delay));
                delay = (delay * 2).min(60);
            }
        })
        .ok();
    controller
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn media_frames_preserve_art_and_timeline_across_heartbeats() {
        let state = MediaState {
            title: "a\nb 🎵".into(),
            timeline: Some(MediaTimeline {
                position: 2.,
                duration: 10.,
                rate: 1.,
                sampled_at: std::time::Instant::now(),
            }),
            art_bgra: Some(Arc::new((256, 256, vec![42; ART_BYTES]))),
            ..Default::default()
        };
        let mut bytes = vec![];
        let mut sent = None;
        let mut lengths = vec![];
        for update in [
            Update::Media(state.clone()),
            Update::Alive,
            Update::Timeline(None),
            Update::Media(state),
            Update::Media(MediaState::default()),
        ] {
            let start = bytes.len();
            write_update(&mut bytes, &update, &mut sent).unwrap();
            lengths.push(bytes.len() - start);
        }
        // The same art is not sent twice, even with other frames in between.
        assert!(lengths[0] > ART_BYTES && lengths[3] < 1024, "{lengths:?}");
        let mut input = bytes.as_slice();
        let mut cache = None;
        let Update::Media(first) = read_update(&mut input, &mut cache).unwrap() else {
            panic!()
        };
        assert_eq!(first.title, "a\nb 🎵");
        assert!((first.timeline.unwrap().position - 2.).abs() < 0.1);
        assert!(matches!(
            read_update(&mut input, &mut cache),
            Ok(Update::Alive)
        ));
        assert!(matches!(
            read_update(&mut input, &mut cache),
            Ok(Update::Timeline(None))
        ));
        let Update::Media(next) = read_update(&mut input, &mut cache).unwrap() else {
            panic!()
        };
        assert!(Arc::ptr_eq(
            &first.art_bgra.unwrap(),
            &next.art_bgra.unwrap()
        ));
        read_update(&mut input, &mut cache).unwrap();
        assert!(cache.is_none());
    }

    #[test]
    fn reject_oversized_or_incomplete_worker_output() {
        // "Same art" is meaningless before any art has arrived.
        let mut orphan = vec![];
        let mut sent = Some(Arc::new((256, 256, vec![0; ART_BYTES])));
        let state = MediaState { art_bgra: sent.clone(), ..Default::default() };
        write_update(&mut orphan, &Update::Media(state), &mut sent).unwrap();
        assert!(orphan.len() < 1024);
        for data in [
            &[255, 255, 255, 255, 0][..],
            &[1, 0, 0, 0, 0],
            &[2, 0, 0, 0, 0, 123, 125],
            &[2, 0, 0, 0, 3, 123, 125],
            &orphan,
        ] {
            assert!(read_update(data, &mut None).is_err());
        }
    }

    #[test]
    fn disconnected_controls_are_never_replayed() {
        let ctl = MediaController::default();
        ctl.next();
        let (tx, rx) = mpsc::sync_channel(1);
        *ctl.0.lock().unwrap() = Some(tx);
        ctl.prev();
        ctl.play_pause();
        assert_eq!(rx.try_recv().unwrap(), [b'b', 0, 0]);
        assert!(rx.try_recv().is_err());
    }

    #[test]
    fn seek_position_survives_the_command_pipe() {
        let ctl = MediaController::default();
        let (tx, rx) = mpsc::sync_channel(3);
        *ctl.0.lock().unwrap() = Some(tx);
        for wanted in [0., 0.25, 1.] {
            ctl.seek(wanted);
            let Some(MediaCommand::Seek(got)) = decode_command(rx.try_recv().unwrap()) else {
                panic!("seek frame did not decode");
            };
            assert!((got - wanted).abs() < 1. / 60_000.);
        }
        assert!(decode_command([b'x', 0, 0]).is_none());
    }
}
