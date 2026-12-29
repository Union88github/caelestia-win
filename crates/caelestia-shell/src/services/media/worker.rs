//! Keep native SMTC callbacks and their heap in a disposable process.
use super::{MediaCommand, MediaState, MediaTimeline, PersistedPin, SharedBitmap, smtc_thread};
use crate::event_bus::EventSender;
use caelestia_core::state::ShellEvent;
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::process::{Command, Stdio};
use std::sync::{Arc, Condvar, Mutex, mpsc};
use std::thread;
use std::time::Duration;

#[derive(serde::Serialize, serde::Deserialize)]
pub(super) enum Update {
    Alive,
    Timeline(Option<MediaTimeline>),
    Media(MediaState),
    /// Effective manual pin state tagged with the startup handshake `epoch`.
    Pin { epoch: u64, pin: Option<PersistedPin> },
}

#[derive(Clone, Debug, PartialEq, serde::Serialize, serde::Deserialize)]
pub(super) enum WorkerCommand {
    /// Initial handshake sent first on every worker startup/restart.
    Init {
        epoch: u64,
        preferred_players: Vec<String>,
        pin: Option<PersistedPin>,
    },
    PlayPause,
    Next,
    Prev,
    Seek(f32),
    SelectSession { app_id: String, occurrence: usize },
    CycleSession { delta: i8 },
    SetPreferredPlayers(Vec<String>),
}

const MAX_COMMAND: usize = 64 * 1024;
const MAX_QUEUED_COMMANDS: usize = 16;

fn write_command(mut out: impl Write, cmd: &WorkerCommand, buf: &mut Vec<u8>) -> io::Result<()> {
    buf.clear();
    serde_json::to_writer(&mut *buf, cmd)?;
    if buf.len() > MAX_COMMAND {
        return Err(io::ErrorKind::InvalidData.into());
    }
    out.write_all(&(buf.len() as u32).to_le_bytes())?;
    out.write_all(buf)?;
    out.flush()
}

fn read_command(mut input: impl Read, buf: &mut Vec<u8>) -> io::Result<WorkerCommand> {
    let mut len_buf = [0u8; 4];
    input.read_exact(&mut len_buf)?;
    let len = u32::from_le_bytes(len_buf) as usize;
    if len == 0 || len > MAX_COMMAND {
        return Err(io::ErrorKind::InvalidData.into());
    }
    buf.resize(len, 0);
    input.read_exact(buf)?;
    serde_json::from_slice(buf).map_err(|_| io::ErrorKind::InvalidData.into())
}

fn decode_command(cmd: WorkerCommand) -> Option<MediaCommand> {
    Some(match cmd {
        WorkerCommand::Init { epoch, preferred_players, pin } => {
            MediaCommand::Init { epoch, preferred_players, pin }
        }
        WorkerCommand::PlayPause => MediaCommand::PlayPause,
        WorkerCommand::Next => MediaCommand::Next,
        WorkerCommand::Prev => MediaCommand::Prev,
        WorkerCommand::Seek(fraction) if fraction.is_finite() => {
            MediaCommand::Seek(fraction.clamp(0., 1.))
        }
        WorkerCommand::Seek(_) => return None,
        WorkerCommand::SelectSession { app_id, occurrence } => {
            MediaCommand::SelectSession { app_id, occurrence }
        }
        WorkerCommand::CycleSession { delta } => MediaCommand::CycleSession(delta),
        WorkerCommand::SetPreferredPlayers(players) => MediaCommand::SetPreferredPlayers(players),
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
fn write_update(
    mut out: impl Write,
    update: &Update,
    sent: &mut Option<SharedBitmap>,
    header: &mut Vec<u8>,
) -> io::Result<()> {
    header.clear();
    serde_json::to_writer(&mut *header, update)?;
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
    out.write_all(header)?;
    if let Some(bitmap) = art && kind == NEW_ART {
        out.write_all(&bitmap.2)?;
    }
    // Only media frames describe the art. A heartbeat leaves it alone.
    if matches!(update, Update::Media(_)) {
        *sent = art.cloned();
    }
    out.flush()
}

fn read_update(
    mut input: impl Read,
    cached: &mut Option<SharedBitmap>,
    header: &mut Vec<u8>,
) -> io::Result<Update> {
    let mut prefix = [0; 5];
    input.read_exact(&mut prefix)?;
    let len = u32::from_le_bytes(prefix[..4].try_into().unwrap()) as usize;
    if len > MAX_HEADER || prefix[4] > SAME_ART {
        return Err(io::ErrorKind::InvalidData.into());
    }
    header.resize(len, 0);
    input.read_exact(header)?;
    let mut update = serde_json::from_slice(header)?;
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

pub(super) fn publish(update: Update, sent_art: &mut Option<SharedBitmap>, header: &mut Vec<u8>) {
    if write_update(io::stdout().lock(), &update, sent_art, header).is_err() {
        std::process::exit(1);
    }
}

pub fn run_worker() {
    let (tx, rx) = mpsc::channel();
    let controls = tx.clone();
    thread::spawn(move || {
        let mut input = io::stdin().lock();
        let mut cmd_buf = Vec::with_capacity(256);
        while let Ok(raw) = read_command(&mut input, &mut cmd_buf) {
            let Some(cmd) = decode_command(raw) else { continue };
            if controls.send(cmd).is_err() {
                break;
            }
        }
        // Parent closed its pipe. A blocked WinRT call must not orphan us.
        std::process::exit(0);
    });
    smtc_thread(tx, rx);
}

#[derive(Default)]
struct ControllerState {
    connected: bool,
    session_id: u64,
    /// Monotonic handshake epoch; pin updates from older or uninitialized epochs are ignored.
    pin_epoch: u64,
    init_pending: bool,
    preferred_players: Vec<String>,
    prefs_dirty: bool,
    persisted_pin: Option<PersistedPin>,
    commands: VecDeque<WorkerCommand>,
}

#[derive(Clone, Default)]
pub struct MediaController {
    state: Arc<Mutex<ControllerState>>,
    wake: Arc<Condvar>,
}

impl MediaController {
    fn send(&self, cmd: WorkerCommand) {
        if let Ok(mut st) = self.state.lock()
            && st.connected
            && st.commands.len() < MAX_QUEUED_COMMANDS
        {
            if matches!(cmd, WorkerCommand::SelectSession { .. } | WorkerCommand::CycleSession { .. })
                && st.init_pending
            {
                // An explicit user choice before Init is sent supersedes the previous persisted pin.
                st.persisted_pin = None;
            }
            st.commands.push_back(cmd);
            self.wake.notify_one();
        }
    }
    pub fn play_pause(&self) {
        self.send(WorkerCommand::PlayPause);
    }
    pub fn next(&self) {
        self.send(WorkerCommand::Next);
    }
    pub fn prev(&self) {
        self.send(WorkerCommand::Prev);
    }
    pub fn seek(&self, fraction: f32) {
        self.send(WorkerCommand::Seek(fraction.clamp(0., 1.)));
    }
    pub fn select_session(&self, app_id: String, occurrence: usize) {
        self.send(WorkerCommand::SelectSession { app_id, occurrence });
    }
    pub fn cycle_session(&self, delta: i8) {
        self.send(WorkerCommand::CycleSession { delta });
    }
    pub fn set_preferred_players(&self, players: Vec<String>) {
        if let Ok(mut st) = self.state.lock() {
            st.preferred_players = players;
            if !st.init_pending {
                st.prefs_dirty = true;
            }
            if st.connected {
                self.wake.notify_one();
            }
        }
    }

    /// Pops the next command to deliver to the active worker session (`my_session`).
    /// The startup `Init` handshake is always sent first, followed by coalesced preference
    /// updates ahead of best-effort transport commands.
    fn next_for_writer(&self, my_session: u64) -> Option<WorkerCommand> {
        let mut st = self.state.lock().unwrap();
        loop {
            if !st.connected || st.session_id != my_session {
                return None;
            }
            if st.init_pending {
                st.init_pending = false;
                st.prefs_dirty = false;
                return Some(WorkerCommand::Init {
                    epoch: st.pin_epoch,
                    preferred_players: st.preferred_players.clone(),
                    pin: st.persisted_pin.clone(),
                });
            }
            if st.prefs_dirty {
                st.prefs_dirty = false;
                return Some(WorkerCommand::SetPreferredPlayers(st.preferred_players.clone()));
            }
            if let Some(cmd) = st.commands.pop_front() {
                return Some(cmd);
            }
            st = self.wake.wait(st).unwrap();
        }
    }

    fn connect_session(&self) -> u64 {
        let mut st = self.state.lock().unwrap();
        st.session_id = st.session_id.wrapping_add(1);
        st.pin_epoch = st.pin_epoch.wrapping_add(1);
        st.connected = true;
        st.init_pending = true;
        st.prefs_dirty = false;
        st.commands.clear();
        self.wake.notify_all();
        st.session_id
    }

    fn disconnect_session(&self, my_session: u64) {
        let mut st = self.state.lock().unwrap();
        if st.session_id == my_session {
            st.connected = false;
            st.init_pending = false;
            st.commands.clear();
        }
        self.wake.notify_all();
    }

    /// Records the worker's effective pin only once it matches the current startup handshake epoch,
    /// so an early pre-handshake `Pin(None)` can never wipe out a saved pin waiting to be restored.
    fn update_persisted_pin(&self, my_session: u64, epoch: u64, pin: Option<PersistedPin>) {
        if let Ok(mut st) = self.state.lock()
            && st.session_id == my_session
            && !st.init_pending
            && epoch == st.pin_epoch
        {
            st.persisted_pin = pin;
        }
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
    let my_session = controller.connect_session();
    let writer_ctl = controller.clone();
    let writer = thread::spawn(move || {
        let mut cmd_buf = Vec::with_capacity(256);
        while let Some(cmd) = writer_ctl.next_for_writer(my_session) {
            if write_command(&mut output, &cmd, &mut cmd_buf).is_err() {
                break;
            }
        }
    });
    let (updates, events) = mpsc::sync_channel(4);
    let reader = thread::spawn(move || {
        let mut cached = None;
        let mut header_buf = Vec::with_capacity(512);
        while let Ok(update) = read_update(&mut input, &mut cached, &mut header_buf) {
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
            Update::Pin { epoch, pin } => controller.update_persisted_pin(my_session, epoch, pin),
        }
    }
    controller.disconnect_session(my_session);
    drop(events);
    let _ = child.kill();
    let result = child.wait();
    let _ = writer.join();
    let _ = reader.join();
    sender.send(ShellEvent::MediaUpdated(MediaState::default()));
    result.map(|_| ())
}

pub fn spawn_media_service(preferred_players: Vec<String>, sender: EventSender) -> MediaController {
    let controller = MediaController {
        state: Arc::new(Mutex::new(ControllerState {
            preferred_players,
            ..Default::default()
        })),
        wake: Arc::new(Condvar::new()),
    };
    let worker = controller.clone();
    thread::Builder::new()
        .name("media-supervisor".into())
        .spawn(move || {
            let mut delay = 1;
            while Arc::strong_count(&worker.state) > 1 {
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
        let (mut sent, mut lengths, mut header_buf) = (None, vec![], vec![]);
        for update in [
            Update::Media(state.clone()), Update::Alive, Update::Pin { epoch: 1, pin: None },
            Update::Timeline(None), Update::Media(state), Update::Media(MediaState::default()),
        ] {
            let start = bytes.len();
            write_update(&mut bytes, &update, &mut sent, &mut header_buf).unwrap();
            lengths.push(bytes.len() - start);
        }
        assert!(lengths[0] > ART_BYTES && lengths[4] < 1024, "{lengths:?}");
        let (mut input, mut cache) = (bytes.as_slice(), None);
        let Update::Media(first) = read_update(&mut input, &mut cache, &mut header_buf).unwrap() else { panic!() };
        assert_eq!(first.title, "a\nb 🎵");
        assert!((first.timeline.unwrap().position - 2.).abs() < 0.1);
        assert!(matches!(read_update(&mut input, &mut cache, &mut header_buf), Ok(Update::Alive)));
        assert!(matches!(read_update(&mut input, &mut cache, &mut header_buf), Ok(Update::Pin { epoch: 1, pin: None })));
        assert!(matches!(read_update(&mut input, &mut cache, &mut header_buf), Ok(Update::Timeline(None))));
        let Update::Media(next) = read_update(&mut input, &mut cache, &mut header_buf).unwrap() else { panic!() };
        assert!(Arc::ptr_eq(&first.art_bgra.unwrap(), &next.art_bgra.unwrap()));
        read_update(&mut input, &mut cache, &mut header_buf).unwrap();
        assert!(cache.is_none());
    }

    #[test]
    fn reject_oversized_or_incomplete_worker_output() {
        // "Same art" is meaningless before any art has arrived.
        let mut orphan = vec![];
        let mut sent = Some(Arc::new((256, 256, vec![0; ART_BYTES])));
        let mut header_buf = vec![];
        let state = MediaState { art_bgra: sent.clone(), ..Default::default() };
        write_update(&mut orphan, &Update::Media(state), &mut sent, &mut header_buf).unwrap();
        assert!(orphan.len() < 1024);
        for data in [
            &[255, 255, 255, 255, 0][..],
            &[1, 0, 0, 0, 0],
            &[2, 0, 0, 0, 0, 123, 125],
            &[2, 0, 0, 0, 3, 123, 125],
            &orphan,
        ] {
            assert!(read_update(data, &mut None, &mut header_buf).is_err());
        }
    }

    #[test]
    fn disconnected_controls_are_never_replayed() {
        let ctl = MediaController::default();
        ctl.next();
        let sess = ctl.connect_session();
        assert_eq!(ctl.next_for_writer(sess), Some(WorkerCommand::Init { epoch: 1, preferred_players: vec![], pin: None }));
        ctl.prev();
        ctl.play_pause();
        assert_eq!((ctl.next_for_writer(sess), ctl.next_for_writer(sess)), (Some(WorkerCommand::Prev), Some(WorkerCommand::PlayPause)));
        ctl.disconnect_session(sess);
        assert_eq!(ctl.next_for_writer(sess), None);
    }

    #[test]
    fn startup_handshake_preserves_saved_pin_against_early_pin_none_and_queue_saturation() {
        let ctl = MediaController::default();
        // Preference update before connect is delivered atomically in Init.
        ctl.set_preferred_players(vec!["spotify".into()]);
        let sess = ctl.connect_session();
        assert_eq!(
            ctl.next_for_writer(sess),
            Some(WorkerCommand::Init {
                epoch: 1,
                preferred_players: vec!["spotify".into()],
                pin: None,
            })
        );

        // Fill the best-effort command queue to capacity.
        for _ in 0..(MAX_QUEUED_COMMANDS + 4) {
            ctl.next();
        }
        // Preference updates still coalesce and deliver ahead of saturated transport commands.
        ctl.set_preferred_players(vec!["spotify".into(), "vlc".into()]);
        ctl.set_preferred_players(vec!["vlc".into()]);
        assert_eq!(
            ctl.next_for_writer(sess),
            Some(WorkerCommand::SetPreferredPlayers(vec!["vlc".into()]))
        );
        assert_eq!(ctl.next_for_writer(sess), Some(WorkerCommand::Next));

        // Worker reports a manual pin for epoch 1.
        let saved_pin = PersistedPin {
            app_id: "Chrome".into(),
            title: "Lo-fi Stream".into(),
        };
        ctl.update_persisted_pin(sess, 1, Some(saved_pin.clone()));

        // Worker restarts (session 2, epoch 2).
        ctl.disconnect_session(sess);
        let sess2 = ctl.connect_session();

        // Race scenario: replacement worker publishes Pin(None) BEFORE writer sends Init!
        // Both uninitialized (epoch 0), stale (epoch 1), and premature (epoch 2 while init_pending)
        // updates must NOT clear the saved pin.
        ctl.update_persisted_pin(sess2, 0, None);
        ctl.update_persisted_pin(sess2, 1, None);
        ctl.update_persisted_pin(sess2, 2, None);

        // Writer still receives the intact saved pin in the Init handshake!
        assert_eq!(
            ctl.next_for_writer(sess2),
            Some(WorkerCommand::Init {
                epoch: 2,
                preferred_players: vec!["vlc".into()],
                pin: Some(saved_pin.clone()),
            })
        );

        // A stale epoch update after Init is also ignored, while a matching epoch 2 clear succeeds.
        ctl.update_persisted_pin(sess2, 1, None);
        ctl.disconnect_session(sess2);
        let sess3 = ctl.connect_session();
        assert_eq!(
            ctl.next_for_writer(sess3),
            Some(WorkerCommand::Init {
                epoch: 3,
                preferred_players: vec!["vlc".into()],
                pin: Some(saved_pin),
            })
        );

        // Once epoch 3 completes restoration and reports None (e.g. pinned app closed), it clears.
        ctl.update_persisted_pin(sess3, 3, None);
        ctl.disconnect_session(sess3);
        let sess4 = ctl.connect_session();
        assert_eq!(
            ctl.next_for_writer(sess4),
            Some(WorkerCommand::Init {
                epoch: 4,
                preferred_players: vec!["vlc".into()],
                pin: None,
            })
        );
        ctl.disconnect_session(sess4);
    }

    #[test]
    fn commands_survive_the_command_pipe() {
        let ctl = MediaController::default();
        let sess = ctl.connect_session();
        let mut cmd_buf = Vec::new();
        // Consume initial Init handshake.
        let init = ctl.next_for_writer(sess).unwrap();
        let mut init_buf = Vec::new();
        write_command(&mut init_buf, &init, &mut cmd_buf).unwrap();
        assert!(matches!(
            decode_command(read_command(init_buf.as_slice(), &mut cmd_buf).unwrap()),
            Some(MediaCommand::Init { epoch: 1, ref preferred_players, pin: None }) if preferred_players.is_empty()
        ));

        for wanted in [0., 0.25, 1.] {
            ctl.seek(wanted);
            let mut buf = Vec::new();
            write_command(&mut buf, &ctl.next_for_writer(sess).unwrap(), &mut cmd_buf).unwrap();
            let raw = read_command(buf.as_slice(), &mut cmd_buf).unwrap();
            let Some(MediaCommand::Seek(got)) = decode_command(raw) else {
                panic!("seek frame did not decode");
            };
            assert!((got - wanted).abs() < 1e-6);
        }

        ctl.select_session("Spotify.exe".into(), 0);
        ctl.cycle_session(1);
        ctl.set_preferred_players(vec!["spotify".into(), "vlc".into()]);

        let mut buf = Vec::new();
        for _ in 0..3 {
            write_command(&mut buf, &ctl.next_for_writer(sess).unwrap(), &mut cmd_buf).unwrap();
        }
        let mut cursor = buf.as_slice();
        // Coalesced preference updates are delivered first.
        assert!(matches!(
            decode_command(read_command(&mut cursor, &mut cmd_buf).unwrap()),
            Some(MediaCommand::SetPreferredPlayers(ref p)) if p == &["spotify", "vlc"]
        ));
        assert!(matches!(
            decode_command(read_command(&mut cursor, &mut cmd_buf).unwrap()),
            Some(MediaCommand::SelectSession { app_id, occurrence: 0 }) if app_id == "Spotify.exe"
        ));
        assert!(matches!(
            decode_command(read_command(&mut cursor, &mut cmd_buf).unwrap()),
            Some(MediaCommand::CycleSession(1))
        ));

        // Init with a persisted pin roundtrips cleanly too.
        let mut pin_buf = Vec::new();
        let pin = PersistedPin { app_id: "Chrome".into(), title: "Track".into() };
        write_command(
            &mut pin_buf,
            &WorkerCommand::Init {
                epoch: 7,
                preferred_players: vec!["spotify".into()],
                pin: Some(pin.clone()),
            },
            &mut cmd_buf,
        )
        .unwrap();
        assert!(matches!(
            decode_command(read_command(pin_buf.as_slice(), &mut cmd_buf).unwrap()),
            Some(MediaCommand::Init { epoch: 7, preferred_players, pin: Some(got) })
                if preferred_players == ["spotify"] && got == pin
        ));

        // Invalid / oversized frames are rejected cleanly.
        assert!(read_command(&[0, 0, 0, 0][..], &mut cmd_buf).is_err());
        assert!(read_command(&[255, 255, 255, 255][..], &mut cmd_buf).is_err());
        assert!(decode_command(WorkerCommand::Seek(f32::NAN)).is_none());
        ctl.disconnect_session(sess);
    }
}
