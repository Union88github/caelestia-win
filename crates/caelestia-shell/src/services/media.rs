//! Event-driven WinRT SMTC (GlobalSystemMediaTransportControlsSessionManager) service.
//! Zero polling: subscribes to SessionsChanged, CurrentSessionChanged, PlaybackInfoChanged
//! across all active sessions, and MediaPropertiesChanged / TimelinePropertiesChanged on
//! the selected session.

mod worker;

use std::cmp::Reverse;
use std::collections::HashMap;
use std::sync::mpsc::{self, Receiver, Sender};
pub use worker::{MediaController, run_worker, spawn_media_service};
use worker::Update;

use windows::Foundation::TypedEventHandler;
use windows::Media::Control::{
    CurrentSessionChangedEventArgs, GlobalSystemMediaTransportControlsSession,
    GlobalSystemMediaTransportControlsSessionManager,
    GlobalSystemMediaTransportControlsSessionPlaybackStatus, MediaPropertiesChangedEventArgs,
    PlaybackInfoChangedEventArgs, SessionsChangedEventArgs, TimelinePropertiesChangedEventArgs,
};
use windows::Storage::Streams::DataReader;
use windows::Win32::Graphics::Imaging::{
    CLSID_WICImagingFactory, GUID_WICPixelFormat32bppPBGRA, IWICImagingFactory,
    WICBitmapDitherTypeNone, WICBitmapInterpolationModeFant, WICBitmapPaletteTypeCustom,
    WICDecodeMetadataCacheOnLoad,
};
use windows::Win32::System::Com::{
    CLSCTX_INPROC_SERVER, COINIT_MULTITHREADED, CoCreateInstance, CoInitializeEx,
};
use windows::Win32::UI::Shell::SHCreateMemStream;

use caelestia_core::config::MediaConfig;
use caelestia_core::state::{
    MediaSessionInfo, MediaState, MediaTimeline, SharedBitmap, player_display_name,
};

#[derive(Clone, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct PersistedPin {
    pub app_id: String,
    #[serde(default)]
    pub title: String,
}

pub enum MediaCommand {
    /// Initial handshake from the supervisor with preferences and any saved pin.
    Init {
        epoch: u64,
        preferred_players: Vec<String>,
        pin: Option<PersistedPin>,
    },
    Refresh,
    Timeline,
    RebindSessions,
    ReevaluateSessions,
    PlayPause,
    Next,
    Prev,
    /// Jump to this fraction of the track.
    Seek(f32),
    /// Pin a specific session by `(app_id, occurrence)`.
    SelectSession { app_id: String, occurrence: usize },
    /// Cycle through active sessions (`+1` next, `-1` previous).
    CycleSession(i8),
    /// Update priority order from config (earlier matches win).
    SetPreferredPlayers(Vec<String>),
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct SessionKey {
    app_id: String,
    occurrence: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum PlaybackState {
    Closed,
    Opened,
    Changing,
    Stopped,
    Playing,
    Paused,
}

impl PlaybackState {
    fn from_winrt(status: Option<GlobalSystemMediaTransportControlsSessionPlaybackStatus>) -> Self {
        match status {
            Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Closed) => Self::Closed,
            Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Opened) => Self::Opened,
            Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Changing) => Self::Changing,
            Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Stopped) => Self::Stopped,
            Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing) => Self::Playing,
            Some(GlobalSystemMediaTransportControlsSessionPlaybackStatus::Paused) => Self::Paused,
            _ => Self::Opened,
        }
    }

    fn is_playing(self) -> bool {
        self == Self::Playing
    }

    /// True while playing or mid-track transition (`Changing`), so skipping a song
    /// in a preferred player does not flicker to another playing app.
    fn is_active_playback(self) -> bool {
        matches!(self, Self::Playing | Self::Changing)
    }

    fn has_media_state(self) -> bool {
        !matches!(self, Self::Opened | Self::Stopped | Self::Closed)
    }
}

#[derive(Clone, Debug)]
struct SessionCandidate {
    key: SessionKey,
    status: PlaybackState,
    is_windows_current: bool,
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
struct SelectionOutcome {
    selected: Option<SessionKey>,
    sessions: Vec<MediaSessionInfo>,
}

/// Priority match index for `app_id` against `preferred_players` (earlier entry wins).
fn priority_rank(app_id: &str, preferred_players: &[String]) -> Option<usize> {
    let lower = app_id.to_ascii_lowercase();
    preferred_players.iter().enumerate().find_map(|(idx, pattern)| {
        let needle = pattern.trim().to_ascii_lowercase();
        (!needle.is_empty() && lower.contains(&needle)).then_some(idx)
    })
}

struct SessionSelector {
    preferred_players: Vec<String>,
    pinned: Option<SessionKey>,
    pending_restore: Option<PersistedPin>,
}

impl SessionSelector {
    fn new(preferred_players: Vec<String>) -> Self {
        Self {
            preferred_players,
            pinned: None,
            pending_restore: None,
        }
    }

    fn set_preferred_players(&mut self, preferred_players: Vec<String>) {
        self.preferred_players = preferred_players;
    }

    fn set_pending_restore(&mut self, pin: PersistedPin) {
        self.pending_restore = Some(pin);
    }

    fn pinned_key(&self) -> Option<&SessionKey> {
        self.pinned.as_ref()
    }

    fn ordered_active<'a>(&self, candidates: &'a [SessionCandidate]) -> Vec<(&'a SessionCandidate, String, Option<usize>)> {
        let mut active: Vec<_> = candidates
            .iter()
            .filter(|c| c.status != PlaybackState::Closed)
            .map(|c| {
                let name = player_display_name(&c.key.app_id);
                let rank = priority_rank(&c.key.app_id, &self.preferred_players);
                (c, name, rank)
            })
            .collect();
        active.sort_by(|(ca, na, ra), (cb, nb, rb)| {
            ra.unwrap_or(usize::MAX)
                .cmp(&rb.unwrap_or(usize::MAX))
                .then_with(|| na.to_ascii_lowercase().cmp(&nb.to_ascii_lowercase()))
                .then_with(|| ca.key.app_id.to_ascii_lowercase().cmp(&cb.key.app_id.to_ascii_lowercase()))
                .then_with(|| ca.key.occurrence.cmp(&cb.key.occurrence))
        });
        active
    }

    fn select(&mut self, candidates: &[SessionCandidate], key: SessionKey) -> SelectionOutcome {
        self.pending_restore = None;
        let active = self.ordered_active(candidates);
        if active.len() > 1 && active.iter().any(|(c, _, _)| c.key == key) {
            self.pinned = Some(key);
        }
        self.resolve_ordered(&active)
    }

    fn cycle(&mut self, candidates: &[SessionCandidate], delta: i8) -> SelectionOutcome {
        self.pending_restore = None;
        let active = self.ordered_active(candidates);
        if active.len() > 1 {
            let current = self.resolve_ordered(&active).selected;
            let pos = current
                .as_ref()
                .and_then(|k| active.iter().position(|(c, _, _)| &c.key == k))
                .unwrap_or(0);
            let step = if delta < 0 { -1isize } else { 1isize };
            let next = (pos as isize + step).rem_euclid(active.len() as isize) as usize;
            self.pinned = Some(active[next].0.key.clone());
        }
        self.resolve_ordered(&active)
    }

    /// Resolves the active session. `resolve_title` is only queried when restoring
    /// a persisted pin across a worker restart and multiple sessions share the same `app_id`.
    fn resolve_with_titles(
        &mut self,
        candidates: &[SessionCandidate],
        mut resolve_title: impl FnMut(&SessionKey) -> Option<String>,
    ) -> SelectionOutcome {
        let active = self.ordered_active(candidates);
        if let Some(pin) = self.pending_restore.take()
            && active.len() > 1
        {
            let matching: Vec<&SessionKey> = active
                .iter()
                .filter(|(c, _, _)| c.key.app_id == pin.app_id)
                .map(|(c, _, _)| &c.key)
                .collect();
            if matching.len() == 1 {
                self.pinned = Some(matching[0].clone());
            } else if matching.len() > 1 && !pin.title.is_empty() {
                let by_title: Vec<&SessionKey> = matching
                    .into_iter()
                    .filter(|k| resolve_title(k).as_deref() == Some(pin.title.as_str()))
                    .collect();
                if by_title.len() == 1 {
                    self.pinned = Some(by_title[0].clone());
                }
            }
        }
        self.resolve_ordered(&active)
    }

    #[cfg(test)]
    fn resolve(&mut self, candidates: &[SessionCandidate]) -> SelectionOutcome {
        self.resolve_with_titles(candidates, |_| None)
    }

    fn resolve_ordered(&mut self, active: &[(&SessionCandidate, String, Option<usize>)]) -> SelectionOutcome {
        if active.is_empty() {
            self.pinned = None;
            return SelectionOutcome::default();
        }
        // Clear any manual override once there is no longer a choice or the pinned app closed.
        if active.len() <= 1 || self.pinned.as_ref().is_some_and(|k| !active.iter().any(|(c, _, _)| &c.key == k)) {
            self.pinned = None;
        }

        let selected = if let Some(ref pinned) = self.pinned {
            Some(pinned.clone())
        } else {
            active
                .iter()
                .enumerate()
                .max_by_key(|(idx, (c, _, rank))| {
                    (
                        c.status.is_active_playback(),
                        Reverse(rank.unwrap_or(usize::MAX)),
                        c.status.is_playing(),
                        c.status.has_media_state(),
                        c.is_windows_current,
                        Reverse(*idx),
                    )
                })
                .map(|(_, (c, _, _))| c.key.clone())
        };

        let sessions = active
            .iter()
            .map(|(c, name, _)| MediaSessionInfo {
                app_id: c.key.app_id.clone(),
                occurrence: c.key.occurrence,
                name: name.clone(),
                playing: c.status.is_playing(),
                selected: selected.as_ref() == Some(&c.key),
            })
            .collect();

        SelectionOutcome { selected, sessions }
    }
}

struct TrackedSession {
    key: SessionKey,
    session: GlobalSystemMediaTransportControlsSession,
    playback_token: Option<i64>,
    media_token: Option<i64>,
    timeline_token: Option<i64>,
}

impl TrackedSession {
    fn detach_selected(&mut self) {
        if let Some(id) = self.media_token.take() {
            let _ = self.session.RemoveMediaPropertiesChanged(id);
        }
        if let Some(id) = self.timeline_token.take() {
            let _ = self.session.RemoveTimelinePropertiesChanged(id);
        }
    }

    fn detach_all(&mut self) {
        self.detach_selected();
        if let Some(id) = self.playback_token.take() {
            let _ = self.session.RemovePlaybackInfoChanged(id);
        }
    }

    fn attach_selected(&mut self, tx: &Sender<MediaCommand>) {
        self.detach_selected();
        let t_media = tx.clone();
        self.media_token = self
            .session
            .MediaPropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                MediaPropertiesChangedEventArgs,
            >::new(move |_, _| {
                let _ = t_media.send(MediaCommand::Refresh);
                Ok(())
            }))
            .ok();
        let t_time = tx.clone();
        self.timeline_token = self
            .session
            .TimelinePropertiesChanged(&TypedEventHandler::<
                GlobalSystemMediaTransportControlsSession,
                TimelinePropertiesChangedEventArgs,
            >::new(move |_, _| {
                let _ = t_time.send(MediaCommand::Timeline);
                Ok(())
            }))
            .ok();
    }
}

/// Preserves keys for surviving sessions and allocates fresh, never-reused
/// occurrences for newly arrived sessions.
fn reconcile_tracked_entries<T, FMatch, FDrop, FCreate>(
    existing: &mut Vec<(SessionKey, T)>,
    incoming: Vec<(String, T)>,
    next_occurrence: &mut HashMap<String, usize>,
    mut same_session: FMatch,
    mut on_departed: FDrop,
    mut on_created: FCreate,
) where
    FMatch: FnMut(&T, &T) -> bool,
    FDrop: FnMut(&mut T),
    FCreate: FnMut(&mut T),
{
    let mut old = std::mem::take(existing);
    let mut matched_old = vec![false; old.len()];
    let mut survivors: Vec<Option<(SessionKey, T)>> = old.drain(..).map(Some).collect();
    let mut updated = Vec::with_capacity(incoming.len());

    for (app_id, mut new_item) in incoming {
        if let Some(idx) = survivors.iter().enumerate().find_map(|(i, slot)| {
            (!matched_old[i])
                .then_some(slot.as_ref())
                .flatten()
                .filter(|(_, old_item)| same_session(old_item, &new_item))
                .map(|_| i)
        }) {
            matched_old[idx] = true;
            updated.push(survivors[idx].take().unwrap());
        } else {
            let entry = next_occurrence.entry(app_id.clone()).or_insert(0);
            let occurrence = *entry;
            *entry += 1;
            on_created(&mut new_item);
            updated.push((SessionKey { app_id, occurrence }, new_item));
        }
    }

    for mut departed in survivors.into_iter().flatten() {
        on_departed(&mut departed.1);
    }
    *existing = updated;
}

fn reconcile_sessions(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    tracked: &mut Vec<TrackedSession>,
    next_occurrence: &mut HashMap<String, usize>,
    tx: &Sender<MediaCommand>,
) {
    let mut raw_sessions = Vec::new();
    if let Ok(list) = manager.GetSessions() {
        let count = list.Size().unwrap_or(0);
        for i in 0..count {
            if let Ok(session) = list.GetAt(i) {
                raw_sessions.push(session);
            }
        }
    }
    if raw_sessions.is_empty()
        && let Ok(current) = manager.GetCurrentSession()
    {
        raw_sessions.push(current);
    }

    let mut pairs: Vec<(SessionKey, TrackedSession)> = tracked
        .drain(..)
        .map(|t| (t.key.clone(), t))
        .collect();
    let incoming: Vec<(String, TrackedSession)> = raw_sessions
        .into_iter()
        .map(|session| {
            let app_id = session.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default();
            (
                app_id.clone(),
                TrackedSession {
                    key: SessionKey { app_id, occurrence: 0 },
                    session,
                    playback_token: None,
                    media_token: None,
                    timeline_token: None,
                },
            )
        })
        .collect();

    reconcile_tracked_entries(
        &mut pairs,
        incoming,
        next_occurrence,
        |a, b| a.session == b.session,
        |departed| departed.detach_all(),
        |created| {
            let t_pb = tx.clone();
            created.playback_token = created
                .session
                .PlaybackInfoChanged(&TypedEventHandler::<
                    GlobalSystemMediaTransportControlsSession,
                    PlaybackInfoChangedEventArgs,
                >::new(move |_, _| {
                    let _ = t_pb.send(MediaCommand::ReevaluateSessions);
                    Ok(())
                }))
                .ok();
        },
    );

    *tracked = pairs
        .into_iter()
        .map(|(key, mut item)| {
            item.key = key;
            item
        })
        .collect();
}

fn snapshot_candidates(
    manager: &GlobalSystemMediaTransportControlsSessionManager,
    tracked: &[TrackedSession],
) -> Vec<SessionCandidate> {
    let win_current = manager.GetCurrentSession().ok();
    tracked
        .iter()
        .map(|t| {
            let status = PlaybackState::from_winrt(
                t.session.GetPlaybackInfo().ok().and_then(|pi| pi.PlaybackStatus().ok()),
            );
            let is_windows_current = win_current.as_ref().is_some_and(|cur| cur == &t.session);
            SessionCandidate {
                key: t.key.clone(),
                status,
                is_windows_current,
            }
        })
        .collect()
}

fn smtc_thread(tx: Sender<MediaCommand>, rx: Receiver<MediaCommand>) {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
    }
    let Ok(op) = GlobalSystemMediaTransportControlsSessionManager::RequestAsync() else {
        return;
    };
    let Ok(manager) = op.get() else {
        return;
    };

    let tx_cur = tx.clone();
    let _ = manager.CurrentSessionChanged(&TypedEventHandler::<
        GlobalSystemMediaTransportControlsSessionManager,
        CurrentSessionChangedEventArgs,
    >::new(move |_, _| {
        let _ = tx_cur.send(MediaCommand::ReevaluateSessions);
        Ok(())
    }));

    let tx_all = tx.clone();
    let _ = manager.SessionsChanged(&TypedEventHandler::<
        GlobalSystemMediaTransportControlsSessionManager,
        SessionsChangedEventArgs,
    >::new(move |_, _| {
        let _ = tx_all.send(MediaCommand::RebindSessions);
        Ok(())
    }));

    let mut selector = SessionSelector::new(MediaConfig::default().preferred_players);
    let mut tracked: Vec<TrackedSession> = Vec::new();
    let mut next_occurrence: HashMap<String, usize> = HashMap::new();
    let mut has_enumerated = false;
    let mut init_epoch: Option<u64> = None;
    let mut selected_key: Option<SessionKey> = None;
    let mut current_sessions: Vec<MediaSessionInfo> = Vec::new();
    let mut last_published_pin: Option<(u64, Option<PersistedPin>)> = None;
    let mut rate = 0.;
    let mut last_art_key = String::new();
    let mut cached_art: Option<SharedBitmap> = None;
    let mut sent_art: Option<SharedBitmap> = None;

    let apply_selection = |outcome: SelectionOutcome,
                           tracked: &mut [TrackedSession],
                           selected_key: &mut Option<SessionKey>,
                           current_sessions: &mut Vec<MediaSessionInfo>,
                           rate: &mut f64,
                           tx: &Sender<MediaCommand>|
     -> bool {
        let mut changed = false;
        if *selected_key != outcome.selected {
            if let Some(old_key) = selected_key.as_ref()
                && let Some(old) = tracked.iter_mut().find(|t| &t.key == old_key)
            {
                old.detach_selected();
            }
            if let Some(new_key) = outcome.selected.as_ref()
                && let Some(new_sess) = tracked.iter_mut().find(|t| &t.key == new_key)
            {
                new_sess.attach_selected(tx);
            }
            *selected_key = outcome.selected;
            *rate = 0.;
            changed = true;
        }
        if *current_sessions != outcome.sessions {
            *current_sessions = outcome.sessions;
            changed = true;
        }
        changed
    };

    let _ = tx.send(MediaCommand::RebindSessions);

    loop {
        let cmd = match rx.recv_timeout(std::time::Duration::from_secs(5)) {
            Ok(cmd) => cmd,
            Err(mpsc::RecvTimeoutError::Timeout) => {
                worker::publish(Update::Alive, &mut sent_art);
                continue;
            }
            Err(_) => {
                for t in &mut tracked {
                    t.detach_all();
                }
                return;
            }
        };
        // A track change raises several events at once. Coalesce reads while
        // preserving order for explicit user selection and transport commands.
        let (mut refresh, mut timeline, mut rebind, mut reevaluate) = (false, false, false, false);
        let flush_pending = |rebind: &mut bool,
                             reevaluate: &mut bool,
                             refresh: &mut bool,
                             has_enumerated: &mut bool,
                             init_epoch: Option<u64>,
                             tracked: &mut Vec<TrackedSession>,
                             next_occurrence: &mut HashMap<String, usize>,
                             selected_key: &mut Option<SessionKey>,
                             current_sessions: &mut Vec<MediaSessionInfo>,
                             selector: &mut SessionSelector,
                             rate: &mut f64| {
            if *rebind {
                reconcile_sessions(&manager, tracked, next_occurrence, &tx);
                if selected_key
                    .as_ref()
                    .is_some_and(|k| !tracked.iter().any(|t| &t.key == k))
                {
                    *selected_key = None;
                }
                *has_enumerated = true;
                *rebind = false;
                *reevaluate = true;
            }
            if *reevaluate && *has_enumerated && init_epoch.is_some() {
                let candidates = snapshot_candidates(&manager, tracked);
                let outcome = selector.resolve_with_titles(&candidates, |key| {
                    tracked
                        .iter()
                        .find(|t| &t.key == key)
                        .and_then(|t| t.session.TryGetMediaPropertiesAsync().ok())
                        .and_then(|op| op.get().ok())
                        .and_then(|props| props.Title().ok())
                        .map(|h| h.to_string())
                });
                apply_selection(outcome, tracked, selected_key, current_sessions, rate, &tx);
                *reevaluate = false;
                *refresh = true;
            }
        };

        for cmd in std::iter::once(cmd).chain(rx.try_iter()) {
            match cmd {
                MediaCommand::Init { epoch, preferred_players, pin } => {
                    init_epoch = Some(epoch);
                    selector.set_preferred_players(preferred_players);
                    if let Some(pin) = pin {
                        selector.set_pending_restore(pin);
                    }
                    reevaluate = true;
                }
                MediaCommand::RebindSessions => {
                    rebind = true;
                }
                MediaCommand::ReevaluateSessions => {
                    reevaluate = true;
                }
                MediaCommand::SetPreferredPlayers(players) => {
                    selector.set_preferred_players(players);
                    reevaluate = true;
                }
                MediaCommand::SelectSession { app_id, occurrence } => {
                    if rebind {
                        flush_pending(
                            &mut rebind,
                            &mut reevaluate,
                            &mut refresh,
                            &mut has_enumerated,
                            init_epoch,
                            &mut tracked,
                            &mut next_occurrence,
                            &mut selected_key,
                            &mut current_sessions,
                            &mut selector,
                            &mut rate,
                        );
                    }
                    let candidates = snapshot_candidates(&manager, &tracked);
                    let outcome = selector.select(&candidates, SessionKey { app_id, occurrence });
                    apply_selection(outcome, &mut tracked, &mut selected_key, &mut current_sessions, &mut rate, &tx);
                    reevaluate = false;
                    refresh = true;
                }
                MediaCommand::CycleSession(delta) => {
                    if rebind {
                        flush_pending(
                            &mut rebind,
                            &mut reevaluate,
                            &mut refresh,
                            &mut has_enumerated,
                            init_epoch,
                            &mut tracked,
                            &mut next_occurrence,
                            &mut selected_key,
                            &mut current_sessions,
                            &mut selector,
                            &mut rate,
                        );
                    }
                    let candidates = snapshot_candidates(&manager, &tracked);
                    let outcome = selector.cycle(&candidates, delta);
                    apply_selection(outcome, &mut tracked, &mut selected_key, &mut current_sessions, &mut rate, &tx);
                    reevaluate = false;
                    refresh = true;
                }
                MediaCommand::PlayPause => {
                    flush_pending(
                        &mut rebind,
                        &mut reevaluate,
                        &mut refresh,
                        &mut has_enumerated,
                        init_epoch,
                        &mut tracked,
                        &mut next_occurrence,
                        &mut selected_key,
                        &mut current_sessions,
                        &mut selector,
                        &mut rate,
                    );
                    if let Some(s) = selected_key
                        .as_ref()
                        .and_then(|k| tracked.iter().find(|t| &t.key == k))
                        .map(|t| &t.session)
                        && let Ok(op) = s.TryTogglePlayPauseAsync()
                    {
                        let _ = op.get();
                    }
                }
                MediaCommand::Next => {
                    flush_pending(
                        &mut rebind,
                        &mut reevaluate,
                        &mut refresh,
                        &mut has_enumerated,
                        init_epoch,
                        &mut tracked,
                        &mut next_occurrence,
                        &mut selected_key,
                        &mut current_sessions,
                        &mut selector,
                        &mut rate,
                    );
                    if let Some(s) = selected_key
                        .as_ref()
                        .and_then(|k| tracked.iter().find(|t| &t.key == k))
                        .map(|t| &t.session)
                        && let Ok(op) = s.TrySkipNextAsync()
                    {
                        let _ = op.get();
                    }
                }
                MediaCommand::Prev => {
                    flush_pending(
                        &mut rebind,
                        &mut reevaluate,
                        &mut refresh,
                        &mut has_enumerated,
                        init_epoch,
                        &mut tracked,
                        &mut next_occurrence,
                        &mut selected_key,
                        &mut current_sessions,
                        &mut selector,
                        &mut rate,
                    );
                    if let Some(s) = selected_key
                        .as_ref()
                        .and_then(|k| tracked.iter().find(|t| &t.key == k))
                        .map(|t| &t.session)
                        && let Ok(op) = s.TrySkipPreviousAsync()
                    {
                        let _ = op.get();
                    }
                }
                MediaCommand::Seek(fraction) => {
                    flush_pending(
                        &mut rebind,
                        &mut reevaluate,
                        &mut refresh,
                        &mut has_enumerated,
                        init_epoch,
                        &mut tracked,
                        &mut next_occurrence,
                        &mut selected_key,
                        &mut current_sessions,
                        &mut selector,
                        &mut rate,
                    );
                    // The player announces the new position itself. Reading it
                    // back now could return the old one and jump the bar back,
                    // unless the player rejects the seek or no session exists.
                    let accepted = selected_key
                        .as_ref()
                        .and_then(|k| tracked.iter().find(|t| &t.key == k))
                        .and_then(|t| seek(&t.session, fraction))
                        .is_some();
                    if !accepted {
                        timeline = true;
                    }
                }
                MediaCommand::Timeline => timeline = true,
                MediaCommand::Refresh => refresh = true,
            }
        }

        flush_pending(
            &mut rebind,
            &mut reevaluate,
            &mut refresh,
            &mut has_enumerated,
            init_epoch,
            &mut tracked,
            &mut next_occurrence,
            &mut selected_key,
            &mut current_sessions,
            &mut selector,
            &mut rate,
        );

        let selected = selected_key
            .as_ref()
            .and_then(|k| tracked.iter().find(|t| &t.key == k));

        if refresh && let Some(epoch) = init_epoch {
            let state = if let Some(t) = selected {
                let s = &t.session;
                let app_id = t.key.app_id.clone();
                let occurrence = t.key.occurrence;
                let playback = s.GetPlaybackInfo();
                let can_seek = playback
                    .as_ref()
                    .ok()
                    .and_then(|pi| pi.Controls().ok())
                    .and_then(|controls| controls.IsPlaybackPositionEnabled().ok())
                    .unwrap_or(false);
                let playing = playback
                    .as_ref()
                    .ok()
                    .and_then(|pi| pi.PlaybackStatus().ok())
                    .map(|st| st == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                    .unwrap_or(false);
                rate = if playing {
                    playback.and_then(|pi| pi.PlaybackRate()).and_then(|v| v.Value()).unwrap_or(1.)
                } else {
                    0.
                };
                if let Ok(prop_op) = s.TryGetMediaPropertiesAsync()
                    && let Ok(props) = prop_op.get()
                {
                    let title = props.Title().map(|h| h.to_string()).unwrap_or_default();
                    let artist = props.Artist().map(|h| h.to_string()).unwrap_or_default();
                    let album = props.AlbumTitle().map(|h| h.to_string()).unwrap_or_default();
                    let key = format!("{app_id}#{occurrence}|{title}|{artist}|{album}");
                    if key != last_art_key {
                        last_art_key = key;
                        cached_art = props
                            .Thumbnail()
                            .ok()
                            .and_then(|thumb| decode_thumbnail(&thumb))
                            .map(SharedBitmap::new);
                    }
                    MediaState {
                        active: !title.is_empty() || !artist.is_empty(),
                        playing,
                        title,
                        artist,
                        album,
                        app_id,
                        timeline: read_timeline(s, rate),
                        can_seek,
                        sessions: current_sessions.clone(),
                        art_bgra: cached_art.clone(),
                    }
                } else {
                    MediaState {
                        sessions: current_sessions.clone(),
                        ..Default::default()
                    }
                }
            } else {
                last_art_key.clear();
                cached_art = None;
                MediaState::default()
            };
            let effective_pin = selector.pinned_key().map(|k| PersistedPin {
                app_id: k.app_id.clone(),
                title: state.title.clone(),
            });
            let tagged_pin = (epoch, effective_pin.clone());
            if last_published_pin.as_ref() != Some(&tagged_pin) {
                last_published_pin = Some(tagged_pin);
                worker::publish(Update::Pin { epoch, pin: effective_pin }, &mut sent_art);
            }
            worker::publish(Update::Media(state), &mut sent_art);
        } else if timeline && init_epoch.is_some() {
            let timeline = selected.and_then(|t| read_timeline(&t.session, rate));
            worker::publish(Update::Timeline(timeline), &mut sent_art);
        }
    }
}

fn seek(session: &GlobalSystemMediaTransportControlsSession, fraction: f32) -> Option<()> {
    let timeline = session.GetTimelineProperties().ok()?;
    let start = timeline.StartTime().ok()?.Duration;
    let length = timeline.EndTime().ok()?.Duration.checked_sub(start)?;
    if length <= 0 {
        return None;
    }
    let target = start.saturating_add((length as f64 * f64::from(fraction.clamp(0., 1.))) as i64);
    let accepted = session.TryChangePlaybackPositionAsync(target).ok()?.get().ok()?;
    accepted.then_some(())
}

fn read_timeline(session: &GlobalSystemMediaTransportControlsSession, rate: f64) -> Option<MediaTimeline> {
    let timeline = session.GetTimelineProperties().ok()?;
    let start = timeline.StartTime().ok()?.Duration;
    let ticks = timeline.EndTime().ok()?.Duration.checked_sub(start)?;
    if ticks <= 0 {
        return None;
    }
    let pos = timeline.Position().ok()?.Duration.saturating_sub(start);
    let age = timeline
        .LastUpdatedTime()
        .ok()
        .and_then(|t| {
            // WinRT timestamps use 100 ns ticks since 1601, including the epoch offset.
            let ticks = t.UniversalTime.checked_sub(116_444_736_000_000_000)?;
            let nanos = u64::try_from(ticks).ok()?.checked_mul(100)?;
            let stamp = std::time::UNIX_EPOCH.checked_add(std::time::Duration::from_nanos(nanos))?;
            stamp.elapsed().ok()
        })
        .map_or(0., |age| age.as_secs_f64());
    Some(MediaTimeline {
        position: pos as f64 / 1e7 + age * rate,
        duration: ticks as f64 / 1e7,
        rate,
        sampled_at: std::time::Instant::now(),
    })
}

fn decode_thumbnail(thumb: &windows::Storage::Streams::IRandomAccessStreamReference) -> Option<(u32, u32, Vec<u8>)> {
    let stream = thumb.OpenReadAsync().ok()?.get().ok()?;
    let size = stream.Size().ok()?.min(4 * 1024 * 1024) as u32;
    if size == 0 {
        return None;
    }
    let reader = DataReader::CreateDataReader(&stream).ok()?;
    reader.LoadAsync(size).ok()?.get().ok()?;
    let mut bytes = vec![0u8; size as usize];
    reader.ReadBytes(&mut bytes).ok()?;

    decode_square(&bytes)
}

/// Decode embedded profile images and media thumbnails at the same texture size.
pub(crate) fn decode_square(bytes: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    decode_texture(bytes, 256, 256)
}

pub(crate) fn decode_texture(bytes: &[u8], width: u32, height: u32) -> Option<(u32, u32, Vec<u8>)> {
    unsafe {
        let mem = SHCreateMemStream(Some(bytes))?;
        let wic: IWICImagingFactory = CoCreateInstance(&CLSID_WICImagingFactory, None, CLSCTX_INPROC_SERVER).ok()?;
        let dec = wic.CreateDecoderFromStream(&mem, std::ptr::null(), WICDecodeMetadataCacheOnLoad).ok()?;
        let frame = dec.GetFrame(0).ok()?;
        let scaler = wic.CreateBitmapScaler().ok()?;
        scaler.Initialize(&frame, width, height, WICBitmapInterpolationModeFant).ok()?;
        let conv = wic.CreateFormatConverter().ok()?;
        conv.Initialize(
            &scaler,
            &GUID_WICPixelFormat32bppPBGRA,
            WICBitmapDitherTypeNone,
            None,
            0.0,
            WICBitmapPaletteTypeCustom,
        )
        .ok()?;
        let stride = width.checked_mul(4)?;
        let mut bgra = vec![0u8; stride.checked_mul(height)? as usize];
        conv.CopyPixels(std::ptr::null(), stride, &mut bgra).ok()?;
        Some((width, height, bgra))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn candidate(app_id: &str, playing: bool, is_windows_current: bool) -> SessionCandidate {
        SessionCandidate {
            key: SessionKey { app_id: app_id.into(), occurrence: 0 },
            status: if playing { PlaybackState::Playing } else { PlaybackState::Paused },
            is_windows_current,
        }
    }

    #[test]
    fn spotify_wins_when_both_spotify_and_chrome_are_playing() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let candidates = vec![
            candidate("Chrome", true, true),
            candidate("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify", true, false),
        ];
        let out = selector.resolve(&candidates);
        assert_eq!(
            out.selected.as_ref().map(|k| k.app_id.as_str()),
            Some("SpotifyAB.SpotifyMusic_zpdnekdrzrea0!Spotify")
        );
        // Display order stays stable with Spotify first, Chrome second.
        let names: Vec<_> = out.sessions.iter().map(|s| (s.name.as_str(), s.selected)).collect();
        assert_eq!(names, [("Spotify", true), ("Chrome", false)]);
    }

    #[test]
    fn playing_session_beats_paused_preferred_player_until_preferred_plays() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let paused_spotify = vec![
            candidate("Chrome", true, true),
            candidate("Spotify.exe", false, false),
        ];
        let out = selector.resolve(&paused_spotify);
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Chrome"));

        // As soon as Spotify starts playing too, Spotify immediately takes priority.
        let both_playing = vec![
            candidate("Chrome", true, true),
            candidate("Spotify.exe", true, false),
        ];
        let out = selector.resolve(&both_playing);
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Spotify.exe"));

        // When both are paused, Spotify still wins over Chrome.
        let both_paused = vec![
            candidate("Chrome", false, true),
            candidate("Spotify.exe", false, false),
        ];
        let out = selector.resolve(&both_paused);
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Spotify.exe"));
    }

    #[test]
    fn manual_switch_pins_until_closed_or_single_session() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let both_playing = vec![
            candidate("Chrome", true, true),
            candidate("Spotify.exe", true, false),
        ];
        assert_eq!(
            selector.resolve(&both_playing).selected.unwrap().app_id,
            "Spotify.exe"
        );

        // User explicitly switches to Chrome.
        let out = selector.select(
            &both_playing,
            SessionKey { app_id: "Chrome".into(), occurrence: 0 },
        );
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Chrome"));
        // Stays pinned to Chrome on subsequent updates even though Spotify is playing.
        assert_eq!(
            selector.resolve(&both_playing).selected.unwrap().app_id,
            "Chrome"
        );

        // Cycling moves back to Spotify, then Chrome again.
        assert_eq!(selector.cycle(&both_playing, 1).selected.unwrap().app_id, "Spotify.exe");
        assert_eq!(selector.cycle(&both_playing, -1).selected.unwrap().app_id, "Chrome");

        // When Spotify closes, only Chrome remains -> pin clears.
        let only_chrome = vec![candidate("Chrome", true, true)];
        assert_eq!(selector.resolve(&only_chrome).selected.unwrap().app_id, "Chrome");

        // When Spotify later reopens and plays, it automatically takes priority again.
        assert_eq!(
            selector.resolve(&both_playing).selected.unwrap().app_id,
            "Spotify.exe"
        );
    }

    #[test]
    fn non_preferred_players_follow_windows_current_and_ignore_closed() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let candidates = vec![
            candidate("firefox.exe", true, false),
            candidate("Chrome", true, true),
            SessionCandidate {
                key: SessionKey { app_id: "Spotify.exe".into(), occurrence: 0 },
                status: PlaybackState::Closed,
                is_windows_current: false,
            },
        ];
        let out = selector.resolve(&candidates);
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Chrome"));
        assert_eq!(out.sessions.len(), 2);

        // Updating preferred_players dynamically switches priority.
        selector.set_preferred_players(vec!["firefox".into()]);
        let out = selector.resolve(&candidates);
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("firefox.exe"));
    }

    #[test]
    fn duplicate_app_ids_have_distinct_occurrences() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let candidates = vec![
            SessionCandidate {
                key: SessionKey { app_id: "Chrome".into(), occurrence: 0 },
                status: PlaybackState::Playing,
                is_windows_current: true,
            },
            SessionCandidate {
                key: SessionKey { app_id: "Chrome".into(), occurrence: 1 },
                status: PlaybackState::Playing,
                is_windows_current: false,
            },
        ];
        let first = selector.resolve(&candidates);
        assert_eq!(first.selected.unwrap().occurrence, 0);
        let next = selector.cycle(&candidates, 1);
        assert_eq!(next.selected.unwrap().occurrence, 1);
    }

    #[test]
    fn track_change_in_spotify_does_not_flicker_to_chrome() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let candidates = vec![
            candidate("Chrome", true, true),
            SessionCandidate {
                key: SessionKey { app_id: "Spotify.exe".into(), occurrence: 0 },
                status: PlaybackState::Changing,
                is_windows_current: false,
            },
        ];
        let out = selector.resolve(&candidates);
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Spotify.exe"));
    }

    #[test]
    fn reconciling_sessions_preserves_surviving_keys_and_never_reuses_departed_occurrences() {
        let mut tracked: Vec<(SessionKey, u32)> = Vec::new();
        let mut next_occ = HashMap::new();
        let mut dropped = Vec::new();
        let mut created = Vec::new();

        // Chrome A (id=10), Chrome B (id=20), Spotify (id=30).
        reconcile_tracked_entries(
            &mut tracked,
            vec![
                ("Chrome".into(), 10),
                ("Chrome".into(), 20),
                ("Spotify.exe".into(), 30),
            ],
            &mut next_occ,
            |a, b| a == b,
            |d| dropped.push(*d),
            |c| created.push(*c),
        );
        assert_eq!(tracked[0].0, SessionKey { app_id: "Chrome".into(), occurrence: 0 });
        assert_eq!(tracked[1].0, SessionKey { app_id: "Chrome".into(), occurrence: 1 });
        assert_eq!(created, [10, 20, 30]);

        // Pin Chrome B (occurrence 1), then Chrome A closes.
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        let to_candidates = |items: &[(SessionKey, u32)]| -> Vec<SessionCandidate> {
            items
                .iter()
                .map(|(k, _)| SessionCandidate {
                    key: k.clone(),
                    status: PlaybackState::Playing,
                    is_windows_current: false,
                })
                .collect()
        };
        let out = selector.select(
            &to_candidates(&tracked),
            SessionKey { app_id: "Chrome".into(), occurrence: 1 },
        );
        assert_eq!(out.selected, Some(SessionKey { app_id: "Chrome".into(), occurrence: 1 }));

        reconcile_tracked_entries(
            &mut tracked,
            vec![("Chrome".into(), 20), ("Spotify.exe".into(), 30)],
            &mut next_occ,
            |a, b| a == b,
            |d| dropped.push(*d),
            |c| created.push(*c),
        );
        assert_eq!(dropped, [10]);
        // Surviving Chrome B keeps occurrence 1, so the pin remains intact.
        assert_eq!(tracked[0].0, SessionKey { app_id: "Chrome".into(), occurrence: 1 });
        let out = selector.resolve(&to_candidates(&tracked));
        assert_eq!(out.selected, Some(SessionKey { app_id: "Chrome".into(), occurrence: 1 }));

        // If Chrome A (occurrence 0) was pinned instead and closes, surviving Chrome B (occurrence 1)
        // does not inherit occurrence 0, so the pin releases cleanly back to Spotify.
        let mut selector_a = SessionSelector::new(vec!["spotify".into()]);
        selector_a.select(
            &[
                SessionCandidate {
                    key: SessionKey { app_id: "Chrome".into(), occurrence: 0 },
                    status: PlaybackState::Playing,
                    is_windows_current: false,
                },
                SessionCandidate {
                    key: SessionKey { app_id: "Chrome".into(), occurrence: 1 },
                    status: PlaybackState::Playing,
                    is_windows_current: false,
                },
                candidate("Spotify.exe", true, false),
            ],
            SessionKey { app_id: "Chrome".into(), occurrence: 0 },
        );
        let after_a_closed = selector_a.resolve(&to_candidates(&tracked));
        assert_eq!(after_a_closed.selected.as_ref().map(|k| k.app_id.as_str()), Some("Spotify.exe"));

        // A new Chrome session gets occurrence 2 (never reuses 0 or 1).
        reconcile_tracked_entries(
            &mut tracked,
            vec![("Chrome".into(), 20), ("Chrome".into(), 40), ("Spotify.exe".into(), 30)],
            &mut next_occ,
            |a, b| a == b,
            |d| dropped.push(*d),
            |c| created.push(*c),
        );
        assert_eq!(tracked[1].0, SessionKey { app_id: "Chrome".into(), occurrence: 2 });
    }

    #[test]
    fn persisted_pin_restores_safely_after_restart() {
        let mut selector = SessionSelector::new(vec!["spotify".into()]);
        selector.set_pending_restore(PersistedPin {
            app_id: "Chrome".into(),
            title: "Podcast".into(),
        });
        let both = vec![candidate("Chrome", true, true), candidate("Spotify.exe", true, false)];
        let out = selector.resolve_with_titles(&both, |_| Some("Podcast".into()));
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Chrome"));
        assert_eq!(selector.pinned_key().map(|k| k.app_id.as_str()), Some("Chrome"));

        // Duplicate app_ids disambiguate by title; ambiguous duplicates fall back to priority.
        let mut dup_selector = SessionSelector::new(vec!["spotify".into()]);
        dup_selector.set_pending_restore(PersistedPin {
            app_id: "Chrome".into(),
            title: "Video B".into(),
        });
        let dups = vec![
            SessionCandidate {
                key: SessionKey { app_id: "Chrome".into(), occurrence: 0 },
                status: PlaybackState::Playing,
                is_windows_current: true,
            },
            SessionCandidate {
                key: SessionKey { app_id: "Chrome".into(), occurrence: 1 },
                status: PlaybackState::Playing,
                is_windows_current: false,
            },
            candidate("Spotify.exe", true, false),
        ];
        let out = dup_selector.resolve_with_titles(&dups, |k| {
            Some(if k.occurrence == 1 { "Video B" } else { "Video A" }.into())
        });
        assert_eq!(out.selected, Some(SessionKey { app_id: "Chrome".into(), occurrence: 1 }));

        let mut ambiguous = SessionSelector::new(vec!["spotify".into()]);
        ambiguous.set_pending_restore(PersistedPin {
            app_id: "Chrome".into(),
            title: "Same Title".into(),
        });
        let out = ambiguous.resolve_with_titles(&dups, |_| Some("Same Title".into()));
        assert_eq!(out.selected.as_ref().map(|k| k.app_id.as_str()), Some("Spotify.exe"));
    }
}
