//! What is playing, from whichever app plays it.
use crate::image::{self, Pixels};
use crate::Post;
use std::sync::mpsc::{channel, Sender};
use std::sync::Arc;
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::*;

type Session = GlobalSystemMediaTransportControlsSession;
type Manager = GlobalSystemMediaTransportControlsSessionManager;

#[derive(Clone, Debug)]
pub struct Track {
    /// Changes with the watched session or song, even if two sessions have the same title.
    pub revision: u64,
    pub app: String,
    pub title: String,
    pub artist: String,
    pub cover: Option<Arc<Pixels>>,
    pub playing: bool,
    /// Seconds at the moment `at`.
    pub position: f64,
    pub duration: f64,
    pub at: Instant,
    pub can_next: bool,
    pub can_prev: bool,
    pub can_seek: bool,
    pub can_toggle: bool,
    /// Number of system sessions. Zero denotes a browser tab without a system session.
    pub sources: usize,
    pub browser_window: Option<isize>,
}
impl Track {
    /// During a drag the thumb belongs to the user. Never carry it to a different video.
    pub fn keep_seek(&mut self, previous: &Track, revision: u64) {
        if self.revision == revision && previous.revision == revision && self.can_seek {
            self.position = previous.position.clamp(0.0, self.duration);
            self.at = Instant::now();
        }
    }

    pub fn now(&self) -> f64 {
        let p = self.position + if self.playing { self.at.elapsed().as_secs_f64() } else { 0.0 };
        if self.duration > 0.0 {
            p.min(self.duration)
        } else {
            p
        }
    }
}
impl PartialEq for Track {
    fn eq(&self, o: &Self) -> bool {
        let same_cover = match (&self.cover, &o.cover) {
            (Some(a), Some(b)) => Arc::ptr_eq(a, b),
            (a, b) => a.is_none() && b.is_none(),
        };
        same_cover
            && self.revision == o.revision
            && self.browser_window == o.browser_window
            && self.can_toggle == o.can_toggle
            && (&self.app, &self.title, &self.artist, self.playing, self.duration, self.can_next, self.can_prev, self.can_seek, self.sources)
                == (&o.app, &o.title, &o.artist, o.playing, o.duration, o.can_next, o.can_prev, o.can_seek, o.sources)
            && (self.now() - o.now()).abs() < 1.5
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Cmd {
    /// Sessions came or went; look again.
    Sessions,
    Current,
    Chrome,
    Browser,
    BrowserSelect {
        revision: u64,
        window: isize,
        deadline: Instant,
    },
    BrowserToggle {
        revision: u64,
        playing: bool,
    },
    Refresh,
    /// Something about the current one changed.
    Changed,
    /// Title or cover changed.
    Song,
    Toggle,
    Next,
    Prev,
    Seek {
        revision: u64,
        position: f64,
    },
    /// Follow the next app that has something to play.
    Other,
    Players,
    Preview(u64, Button),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum Button {
    Previous,
    Play,
    Pause,
    Next,
}

/// Window previews need only the transport state, even for players that are not current.
#[derive(Clone, Debug, PartialEq)]
pub struct Player {
    pub key: u64,
    pub app: String,
    pub playing: bool,
    pub can_play_pause: bool,
    pub can_prev: bool,
    pub can_next: bool,
}

struct Transport {
    key: u64,
    // Preview keys are disposable. Chrome observations belong to a session.
    session_key: u64,
    app: String,
    session: Session,
    token: i64,
}
impl Transport {
    fn new(key: u64, session: Session, tx: &Sender<Cmd>) -> Result<Self> {
        let app = session.SourceAppUserModelId()?.to_string();
        let tx = tx.clone();
        let token = session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| {
            let _ = tx.send(Cmd::Players);
            Ok(())
        }))?;
        Ok(Self { key, session_key: key, app, session, token })
    }

    fn state(&self, confirmed: Option<bool>) -> Result<Player> {
        let info = self.session.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = confirmed.unwrap_or(info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
        Ok(Player {
            key: self.key,
            app: self.app.clone(),
            playing,
            can_play_pause: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
            can_prev: c.IsPreviousEnabled()?,
            can_next: c.IsNextEnabled()?,
        })
    }

    fn press(&self, button: Button, confirmed: Option<bool>) -> Result<()> {
        let s = &self.session;
        let info = s.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = confirmed.unwrap_or(info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
        match button {
            Button::Previous if c.IsPreviousEnabled()? => {
                s.TrySkipPreviousAsync()?;
            }
            Button::Next if c.IsNextEnabled()? => {
                s.TrySkipNextAsync()?;
            }
            Button::Pause if playing && c.IsPauseEnabled()? => {
                s.TryPauseAsync()?;
            }
            Button::Play if !playing && c.IsPlayEnabled()? => {
                s.TryPlayAsync()?;
            }
            Button::Play | Button::Pause if playing == (button == Button::Pause) && c.IsPlayPauseToggleEnabled()? => {
                s.TryTogglePlayPauseAsync()?;
            }
            _ => {}
        }
        Ok(())
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.token);
    }
}

const TICKS: f64 = 1e7;

fn cover(r: &IRandomAccessStreamReference) -> Option<Pixels> {
    let s = r.OpenReadAsync().ok()?.join().ok()?;
    let n = s.Size().ok()?;
    if n == 0 || n > 20_000_000 {
        return None;
    }
    let rd = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    rd.LoadAsync(n as u32).ok()?.join().ok()?;
    let mut b = vec![0u8; n as usize];
    rd.ReadBytes(&mut b).ok()?;
    image::decode(&b, 400).ok()
}

struct Watch {
    session: Session,
    tokens: [i64; 3],
}
impl Watch {
    fn new(session: Session, tx: &Sender<Cmd>) -> Result<Watch> {
        let send = |c: Cmd| {
            let tx = tx.clone();
            move || {
                let _ = tx.send(c);
                Ok(())
            }
        };
        let (a, b, c) = (send(Cmd::Song), send(Cmd::Changed), send(Cmd::Changed));
        let tokens = [
            session.MediaPropertiesChanged(&TypedEventHandler::new(move |_, _| a()))?,
            session.PlaybackInfoChanged(&TypedEventHandler::new(move |_, _| b()))?,
            session.TimelinePropertiesChanged(&TypedEventHandler::new(move |_, _| c()))?,
        ];
        Ok(Watch { session, tokens })
    }
}
impl Drop for Watch {
    fn drop(&mut self) {
        let _ = self.session.RemoveMediaPropertiesChanged(self.tokens[0]);
        let _ = self.session.RemovePlaybackInfoChanged(self.tokens[1]);
        let _ = self.session.RemoveTimelinePropertiesChanged(self.tokens[2]);
    }
}

fn read(s: &Session, revision: u64, song: &(String, String, Option<Arc<Pixels>>), sources: usize) -> Result<Track> {
    let i = s.GetPlaybackInfo()?;
    let c = i.Controls()?;
    let t = s.GetTimelineProperties()?;
    let playing = i.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
    let end = t.EndTime()?.Duration as f64 / TICKS - t.StartTime()?.Duration as f64 / TICKS;
    // The position is as old as its timestamp says.
    let stamp = t.LastUpdatedTime()?.UniversalTime as f64 / TICKS - 11_644_473_600.0;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let age = if playing && stamp > 1e9 { (now - stamp).clamp(0.0, 6.0 * 3600.0) } else { 0.0 };
    Ok(Track {
        revision,
        app: s.SourceAppUserModelId()?.to_string(),
        title: song.0.clone(),
        artist: song.1.clone(),
        cover: song.2.clone(),
        playing,
        position: (t.Position()?.Duration as f64 / TICKS + age).max(0.0),
        duration: end.max(0.0),
        at: Instant::now(),
        can_next: c.IsNextEnabled()?,
        can_prev: c.IsPreviousEnabled()?,
        can_toggle: true,
        can_seek: c.IsPlaybackPositionEnabled()? && end > 0.0,
        sources,
        browser_window: None,
    })
}

// GetCurrentSession can return a different WinRT wrapper from GetSessions.
// Always watch the enumerated instance when the correspondence is unique.
fn listed_session(s: &Session, all: &[Session]) -> Option<Session> {
    if all.contains(s) {
        return Some(s.clone());
    }
    let app = s.SourceAppUserModelId().ok()?;
    let candidates = all.iter().filter(|other| other.SourceAppUserModelId().is_ok_and(|id| id == app));
    let mut matches = candidates.clone();
    let first = matches.next()?;
    if matches.next().is_none() {
        return Some(first.clone());
    }
    let stamp = |s: &Session| {
        let t = s.GetTimelineProperties().ok()?;
        Some((t.EndTime().ok()?.Duration, t.Position().ok()?.Duration, t.LastUpdatedTime().ok()?.UniversalTime))
    };
    let expected = stamp(s)?;
    let mut exact = candidates.filter(|other| stamp(other) == Some(expected));
    let found = exact.next()?;
    exact.next().is_none().then(|| found.clone())
}

fn next_session<'a, T: PartialEq>(sessions: &'a [T], selected: Option<&T>) -> Option<&'a T> {
    let index = selected.and_then(|s| sessions.iter().position(|item| item == s)).map_or(0, |i| (i + 1) % sessions.len());
    sessions.get(index)
}

pub(crate) fn browser_command(t: &Track, cmd: Cmd) -> bool {
    t.sources == 0
        && match cmd {
            Cmd::BrowserToggle { revision, playing } => t.can_toggle && revision == t.revision && playing == t.playing,
            Cmd::BrowserSelect { revision, window, deadline } => revision == t.revision && Some(window) == t.browser_window && Instant::now() < deadline,
            _ => false,
        }
}

fn seek_target(cmd: Cmd, revision: u64, can_seek: bool) -> Option<f64> {
    match cmd {
        Cmd::Seek { revision: id, position } if id == revision && can_seek => Some(position),
        _ => None,
    }
}

// Ignore only starts that preceded the user's choice. A duplicate Windows
// notification must not release them, but a pause followed by play must.
fn remember_playing<T: PartialEq + Clone>(before_choice: &mut Vec<T>, manual: bool, sessions: &[T], playing: impl Fn(&T) -> bool) {
    if manual {
        *before_choice = sessions.iter().filter(|s| playing(s)).cloned().collect();
    } else {
        before_choice.retain(|s| sessions.contains(s) && playing(s));
    }
}

struct Running<T> {
    active: Vec<T>,
    recent: Option<T>,
}

impl<T> Default for Running<T> {
    fn default() -> Self {
        Self { active: vec![], recent: None }
    }
}

fn update_running<T: PartialEq + Clone>(active: Vec<T>, running: &mut Running<T>, current: Option<&T>, before_choice: &[T], waiting: bool) -> Option<T> {
    let mut started = active.iter().filter(|s| !running.active.contains(s) && !before_choice.contains(s));
    let chosen = started.next().map(|first| {
        // A newly confirmed Chrome start may be older than a player that
        // started while we waited. Let Windows break that tie only once.
        let recent = running.recent.as_ref().filter(|s| !waiting && Some(*s) == current && active.contains(s) && !before_choice.contains(s));
        recent.or_else(|| started.find(|s| Some(*s) == current)).unwrap_or(first).clone()
    });
    running.recent = if waiting { chosen.clone().or_else(|| running.recent.take().filter(|s| active.contains(s))) } else { None };
    running.active = active;
    chosen
}

/// Pause is a state change within the selected source, never a new selection.
#[derive(Default)]
struct Selection {
    browser: bool,
    system_playing: Option<(u64, bool)>,
    browser_playing: Option<u64>,
}

impl Selection {
    fn displayed(&mut self, system: Option<Track>, browser: &Option<Track>, manual: bool) -> Option<Track> {
        // Attaching or losing a tab invalidates commands but does not restart playback.
        let native = system.as_ref().filter(|t| t.playing).map(|t| (t.revision, t.browser_window.is_some()));
        let started = native.is_some_and(|(revision, bound)| self.system_playing.is_none_or(|(prev, was_bound)| bound == was_bound && revision != prev));
        let tab = browser.as_ref().filter(|t| t.playing).map(|t| t.revision);
        if manual || browser.is_none() {
            self.browser = false;
        } else if tab.is_some() && tab != self.browser_playing {
            self.browser = true;
        } else if started {
            self.browser = false;
        } else if system.is_none() {
            self.browser = true;
        }
        // A transient failed SMTC read is not a pause/resume pair.
        if system.is_some() {
            self.system_playing = native;
        }
        self.browser_playing = tab;
        if self.browser {
            browser.clone()
        } else {
            system
        }
    }
}

pub fn start(post: Post<Option<Track>>, post_players: Post<Vec<Player>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let own = tx.clone();
    crate::util::thread("media", move || {
        let Ok(m) = Manager::RequestAsync().and_then(|a| a.join()) else { return };
        let send = own.clone();
        let _ = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Current);
            Ok(())
        }));
        let send = own.clone();
        let _ = m.SessionsChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Sessions);
            Ok(())
        }));
        let (browser_events, browser_commands) = crate::tabs::watch_browser(own.clone());
        let mut chrome = crate::tabs::Chrome::new(own.clone());
        let mut bound = None;
        let mut pending_seek = None;
        let mut before_choice = Vec::new();
        let mut displayed_song = None;
        let mut browser = None;
        let mut selection = Selection::default();
        let mut watch: Option<Watch> = None;
        let mut picked: Option<Session> = None;
        let mut refresh: Option<Instant> = None;
        let mut revision = 0;
        let mut song = (String::new(), String::new(), None);
        let mut last: Option<Track> = None;
        let mut cmd = Cmd::Sessions;
        let mut transports = Vec::new();
        let mut players = Vec::new();
        let mut running = Running::default();
        let mut sequence = 0;
        let mut all: Vec<Session> = vec![];
        loop {
            let manual = cmd == Cmd::Other;
            if let Cmd::BrowserSelect { revision: id, window, deadline } = cmd {
                if let Some(token) = bound.filter(|_| id == revision && last.as_ref().is_some_and(|t| t.revision == id && t.browser_window == Some(window))) {
                    chrome.select(token, window, deadline);
                }
            }
            if cmd == Cmd::Browser {
                if let Ok(change) = browser_events.try_recv() {
                    browser = change;
                }
            }
            if last.as_ref().is_some_and(|t| browser_command(t, cmd)) {
                let _ = browser_commands.send(cmd);
                // Never forward a browser click to the current Windows session.
                cmd = Cmd::Browser;
            }
            // A manual choice lasts only until Windows hands playback to a new session.
            if cmd == Cmd::Current {
                cmd = Cmd::Players;
            }
            if cmd == Cmd::Sessions {
                all = m.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default();
                // A stale preview click must never control a replacement session.
                transports = all
                    .iter()
                    .filter_map(|s| {
                        sequence += 1;
                        let mut transport = Transport::new(sequence, s.clone(), &own).ok()?;
                        if let Some(previous) = transports.iter().find(|p: &&Transport| p.session == *s) {
                            transport.session_key = previous.session_key;
                        }
                        Some(transport)
                    })
                    .collect();
            }
            if let Cmd::Preview(key, button) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let _ = p.press(button, chrome.get(p.session_key).map(|b| b.playing()));
                }
            }
            let verify_seek = bound.is_some() && matches!(cmd, Cmd::Seek { .. });
            if verify_seek {
                pending_seek = Some(cmd);
            }
            if verify_seek
                || matches!(cmd, Cmd::Sessions | Cmd::Players | Cmd::Song | Cmd::Other)
                || (cmd == Cmd::Refresh && !chrome.waiting())
                || (cmd == Cmd::Chrome && !chrome.waiting() && chrome.deadline().is_some_and(|t| t <= Instant::now()))
            {
                let sources = transports
                    .iter()
                    .filter(|p| p.app.eq_ignore_ascii_case("Chrome"))
                    .filter_map(|p| {
                        let mut track = read(&p.session, 0, &Default::default(), all.len()).ok()?;
                        if watch.as_ref().is_some_and(|w| w.session == p.session) {
                            track.title.clone_from(&song.0);
                        }
                        Some((p.session_key, track))
                    })
                    .collect();
                chrome.request(sources);
                if matches!(cmd, Cmd::Other | Cmd::Players | Cmd::Sessions) && chrome.waiting() {
                    remember_playing(&mut before_choice, manual, &all, |s| {
                        s.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).is_ok_and(|status| status == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                    });
                }
            }
            let confirmed = cmd == Cmd::Chrome && chrome.receive();
            if matches!(cmd, Cmd::Sessions | Cmd::Players | Cmd::Chrome) {
                let next: Vec<_> = transports
                    .iter()
                    .filter_map(|p| {
                        let playing =
                            chrome.get(p.session_key).map(|b| b.playing()).or_else(|| (chrome.waiting() && p.app.eq_ignore_ascii_case("Chrome")).then(|| running.active.contains(&p.session)));
                        p.state(playing).ok()
                    })
                    .collect();
                // Transport keys change on every Windows refresh. Compare sessions, not keys.
                let active: Vec<_> = transports.iter().filter(|t| next.iter().any(|p| p.key == t.key && p.playing)).map(|t| t.session.clone()).collect();
                let current = if active.len() > 1 && active.iter().any(|s| !running.active.contains(s)) { m.GetCurrentSession().ok().and_then(|c| listed_session(&c, &all)) } else { None };
                if let Some(started) = update_running(active, &mut running, current.as_ref(), &before_choice, chrome.waiting()) {
                    picked = Some(started);
                }
                if !chrome.waiting() {
                    before_choice.clear();
                }
                if players != next {
                    players = next;
                    post_players(players.clone());
                }
            }
            if cmd == Cmd::Other && all.len() > 1 {
                picked = next_session(&all, watch.as_ref().map(|w| &w.session)).cloned();
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Other | Cmd::Players | Cmd::Chrome) || watch.is_none() {
                if picked.as_ref().is_some_and(|p| !all.contains(p)) {
                    picked = None;
                }
                // A change of CurrentSession alone must not undo a pause.
                let chosen = picked
                    .clone()
                    .or_else(|| watch.as_ref().filter(|w| all.contains(&w.session)).map(|w| w.session.clone()))
                    .or_else(|| m.GetCurrentSession().ok().map(|s| listed_session(&s, &all).unwrap_or(s)));
                let same = matches!((&watch, &chosen), (Some(w), Some(c)) if w.session == *c);
                if !same {
                    selection.system_playing = None;
                    bound = None;
                    pending_seek = None;
                    displayed_song = None;
                    revision += 1;
                    song = Default::default();
                    watch = chosen.and_then(|c| Watch::new(c, &own).ok());
                    cmd = Cmd::Song;
                }
            }
            let transport = watch.as_ref().and_then(|w| transports.iter().find(|p| p.session == w.session));
            let binding = transport.and_then(|p| chrome.get(p.session_key));
            let checking = chrome.waiting() && transport.is_some_and(|p| p.app.eq_ignore_ascii_case("Chrome"));
            if bound != binding.map(|b| b.token) {
                revision += 1;
                pending_seek = None;
                bound = binding.map(|b| b.token);
            }
            let reconcile_seek = cmd == Cmd::Chrome && !checking && pending_seek.is_some();
            let action = if verify_seek {
                Cmd::Changed
            } else if reconcile_seek {
                pending_seek.take().filter(|_| confirmed).unwrap_or(cmd)
            } else {
                cmd
            };
            if let Some(w) = &watch {
                let s = &w.session;
                if matches!(cmd, Cmd::Song | Cmd::Players) {
                    // The thumbnail can arrive just after the metadata notification.
                    refresh = Some(Instant::now() + Duration::from_millis(400));
                }
                let _ = match action {
                    Cmd::Toggle => s.TryTogglePlayPauseAsync().map(|_| ()),
                    Cmd::Next => s.TrySkipNextAsync().map(|_| ()),
                    Cmd::Prev => s.TrySkipPreviousAsync().map(|_| ()),
                    Cmd::Seek { .. } => {
                        if let Some(position) = seek_target(action, revision, binding.is_none_or(|b| b.can_seek())) {
                            let moved = s.TryChangePlaybackPositionAsync((position * TICKS) as i64).and_then(|a| a.join()).unwrap_or(false);
                            // Reconcile the optimistic slider even if the player rejected the request.
                            if !moved {
                                last = None;
                            }
                            refresh = Some(Instant::now() + Duration::from_millis(300));
                        }
                        Ok(())
                    }
                    _ => Ok(()),
                };
                if matches!(cmd, Cmd::Song | Cmd::Refresh) {
                    if let Ok(p) = s.TryGetMediaPropertiesAsync().and_then(|a| a.join()) {
                        let title = p.Title().map(|t| t.to_string()).unwrap_or_default();
                        let artist = p.Artist().map(|t| t.to_string()).unwrap_or_default();
                        let new = p.Thumbnail().ok().and_then(|t| cover(&t));
                        // Keep the same picture object when nothing changed, so nothing is redrawn.
                        let keep = song.0 == title && song.1 == artist && song.2.as_deref() == new.as_ref();
                        if !keep {
                            song = (title, artist, new.map(Arc::new));
                        }
                    }
                }
            } else {
                song = Default::default();
            }
            let mut now = watch.as_ref().and_then(|w| read(&w.session, revision, &song, all.len()).ok());
            if let (Some(t), Some(video)) = (&mut now, binding) {
                video.apply(t);
                if let Some(old) = last.as_ref().filter(|old| old.revision == revision && old.cover.is_some()) {
                    t.cover.clone_from(&old.cover);
                }
            } else if checking {
                now = None;
            } else if let Some(t) = &mut now {
                if displayed_song.as_ref().is_none_or(|(title, artist)| title != &t.title || artist != &t.artist) {
                    revision += 1;
                    t.revision = revision;
                    displayed_song = Some((t.title.clone(), t.artist.clone()));
                }
            }
            let now = now.filter(|t| !t.title.is_empty());
            // Keep a paused system card through a temporary metadata failure.
            let now = now.or_else(|| last.as_ref().filter(|t| t.sources != 0 && t.revision == revision && watch.is_some()).cloned());
            let now = selection.displayed(now, &browser, manual);
            if now != last || (reconcile_seek && !confirmed) || cmd == Cmd::Refresh || (cmd == Cmd::Browser && now.as_ref().is_some_and(|t| t.sources == 0)) {
                last = now.clone();
                post(now);
            }
            cmd = if let Some(deadline) = refresh.into_iter().chain(chrome.deadline()).min() {
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(c) => c,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) if chrome.deadline() == Some(deadline) => Cmd::Chrome,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        refresh = None;
                        Cmd::Refresh
                    }
                    Err(_) => break,
                }
            } else if let Ok(c) = rx.recv() {
                c
            } else {
                break;
            };
            // Players announce every change several times over.
            while cmd == Cmd::Changed {
                match rx.try_recv() {
                    Ok(c) => cmd = c,
                    Err(_) => break,
                }
            }
        }
    });
    tx
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    #[test]
    fn cycle_by_session_even_when_two_sources_share_an_app() {
        let sessions = [("Chrome", 1), ("Chrome", 2), ("Spotify", 3)];
        assert_eq!(next_session(&sessions, Some(&sessions[0])), Some(&sessions[1]));
        assert_eq!(next_session(&sessions, Some(&sessions[1])), Some(&sessions[2]));
        assert_eq!(next_session(&sessions, Some(&sessions[2])), Some(&sessions[0]));
        assert_eq!(next_session(&[], Some(&sessions[0])), None);
    }

    #[test]
    fn paused_background_tab_navigation_is_bound_to_the_displayed_window_and_revision() {
        let tab = Track { sources: 0, browser_window: Some(42), can_toggle: false, playing: false, ..paused_track() };
        let request = |revision, window, deadline| Cmd::BrowserSelect { revision, window, deadline };
        let until = Instant::now() + Duration::from_secs(2);
        assert!(browser_command(&tab, request(tab.revision, 42, until)));
        assert!(!browser_command(&tab, request(tab.revision + 1, 42, until)));
        assert!(!browser_command(&tab, request(tab.revision, 43, until)));
        assert!(!browser_command(&tab, request(tab.revision, 42, Instant::now())));
        assert!(!browser_command(&paused_track(), request(tab.revision, 42, until)));
    }

    pub(crate) fn paused_track() -> Track {
        Track {
            revision: 2,
            app: "Chrome".into(),
            title: "video".into(),
            artist: String::new(),
            cover: None,
            playing: false,
            position: 36.,
            duration: 60.,
            at: Instant::now(),
            can_next: false,
            can_prev: false,
            can_seek: true,
            can_toggle: true,
            sources: 2,
            browser_window: None,
        }
    }

    #[test]
    fn late_playing_snapshot_cannot_undo_a_manual_choice() {
        let mut running = Running::default();
        assert_eq!(update_running(vec![1], &mut running, Some(&1), &[], true), Some(1));
        assert_eq!(update_running(vec![], &mut running, None, &[], true), None);
        assert_eq!(update_running(vec![1], &mut running, Some(&1), &[], true), Some(1));
        assert_eq!(update_running(vec![1, 2], &mut running, Some(&1), &[], false), Some(1));
        assert_eq!(update_running(vec![1], &mut running, None, &[], false), None);
        let mut pending = vec![];
        remember_playing(&mut pending, true, &[1, 2], |_| true);
        remember_playing(&mut pending, false, &[1, 2], |_| true);
        assert_eq!(update_running(vec![1], &mut running, None, &pending, true), None);
        assert_eq!(update_running(vec![1, 2], &mut running, Some(&2), &pending, false), None);
        assert_eq!(update_running(vec![1, 2], &mut running, None, &[], false), None);
        assert_eq!(update_running(vec![1], &mut running, None, &[], false), None);
        assert_eq!(update_running(vec![1, 2], &mut running, None, &[], false), Some(2));
    }

    #[test]
    fn a_pause_during_a_scan_does_not_replay_an_earlier_start() {
        let mut running = Running::default();
        assert_eq!(update_running(vec![1], &mut running, None, &[], true), Some(1));
        assert_eq!(update_running(vec![1, 2], &mut running, Some(&2), &[], true), Some(2));
        assert_eq!(update_running(vec![1], &mut running, None, &[], false), None);
    }

    #[test]
    fn a_real_start_after_manual_selection_wins_even_during_a_scan() {
        let mut pending = vec![];
        remember_playing(&mut pending, true, &[1, 2], |s| *s == 1);
        remember_playing(&mut pending, false, &[1, 2], |_| true);
        assert_eq!(update_running(vec![1, 2], &mut Running::default(), Some(&1), &pending, true), Some(2));
        remember_playing(&mut pending, false, &[1, 2], |_| false);
        remember_playing(&mut pending, false, &[1, 2], |_| true);
        assert_eq!(update_running(vec![1], &mut Running::default(), None, &pending, false), Some(1));
    }

    #[test]
    fn preview_does_not_count_as_resume_or_invalidate_a_seek() {
        let mut selection = Selection::default();
        let mut main = paused_track();
        let tab = Track { playing: true, sources: 0, revision: 99, ..main.clone() };
        let shown = Some(tab.clone());
        assert_eq!(selection.displayed(Some(main.clone()), &shown, false), shown);
        main.playing = true;
        assert_eq!(selection.displayed(Some(main.clone()), &shown, false), Some(main.clone()));
        let next_tab = Some(Track { revision: 100, ..tab });
        assert_eq!(selection.displayed(Some(main.clone()), &next_tab, false), next_tab);
        assert_eq!(selection.displayed(Some(main.clone()), &next_tab, false), next_tab);
        let seek = Cmd::Seek { revision: main.revision, position: 42. };
        assert_eq!(seek_target(seek, main.revision, true), Some(42.));
        assert_eq!(seek_target(seek, main.revision + 1, true), None);
        assert_eq!(seek_target(seek, main.revision, false), None);
    }

    #[test]
    fn recommendation_never_starts_or_replaces_the_main_video() {
        let main = paused_track();
        let other = Track { revision: 99, sources: 0, playing: true, ..main.clone() };
        for selected in [None, Some(other.clone())] {
            let mut selection = Selection::default();
            let binding = crate::tabs::fixture(&main);
            let expected = selected.clone().unwrap_or_else(|| Track { browser_window: Some(123), ..main.clone() });
            for (title, playing) in [("video", false), ("preview", true), ("preview", false)] {
                let mut track = Track { title: title.into(), playing, ..main.clone() };
                binding.apply(&mut track);
                let published = selection.displayed(Some(track), &selected, false).unwrap();
                assert_eq!(published, expected);
                assert_eq!(published.position, expected.position);
            }
        }
    }

    #[test]
    fn last_started_source_survives_pauses_in_both_directions() {
        let mut selected = Selection::default();
        let chrome = paused_track();
        let yandex = Track { revision: u64::MAX, app: "browser.exe".into(), sources: 0, ..paused_track() };
        let playing = |t: &Track| Track { playing: true, ..t.clone() };
        let mut show = |system: Track, tab: Track| selected.displayed(Some(system), &Some(tab), false).unwrap();
        assert_eq!(show(chrome.clone(), playing(&yandex)), playing(&yandex));
        assert_eq!(show(chrome.clone(), yandex.clone()), yandex);
        assert_eq!(show(playing(&chrome), yandex.clone()), playing(&chrome));
        assert_eq!(show(chrome.clone(), yandex.clone()), chrome);
        assert_eq!(show(chrome.clone(), playing(&yandex)), playing(&yandex));
        assert_eq!(show(chrome.clone(), yandex.clone()), yandex);
        assert!(browser_command(&yandex, Cmd::BrowserToggle { revision: yandex.revision, playing: false }));
        assert!(!browser_command(&yandex, Cmd::Seek { revision: yandex.revision, position: 20. }));
        assert!(!browser_command(&yandex, Cmd::Seek { revision: 2, position: 20. }));
        assert!(!browser_command(&chrome, Cmd::Seek { revision: 2, position: 20. }));
    }

    #[test]
    fn discovering_a_playing_tab_does_not_restart_its_session() {
        let mut selection = Selection::default();
        let mut chrome = Track { playing: true, ..paused_track() };
        let tab = Some(Track { revision: u64::MAX, sources: 0, app: "browser.exe".into(), ..chrome.clone() });
        selection.displayed(Some(chrome.clone()), &None, false);
        assert_eq!(selection.displayed(Some(chrome.clone()), &tab, false), tab);
        for window in [Some(123), None] {
            chrome.revision += 1;
            chrome.browser_window = window;
            assert_eq!(selection.displayed(Some(chrome.clone()), &tab, false), tab);
        }
        chrome.playing = false;
        assert_eq!(selection.displayed(Some(chrome.clone()), &tab, false), tab);
        chrome.playing = true;
        assert_eq!(selection.displayed(Some(chrome.clone()), &tab, false), Some(chrome));
    }

    #[test]
    fn a_continuing_stream_does_not_reclaim_the_card() {
        let mut selected = Selection::default();
        let chrome = Track { playing: true, ..paused_track() };
        let tab = Track { revision: u64::MAX, sources: 0, ..chrome.clone() };
        assert_eq!(selected.displayed(Some(chrome.clone()), &None, false), Some(chrome.clone()));
        assert_eq!(selected.displayed(Some(chrome.clone()), &Some(tab.clone()), false), Some(tab.clone()));
        let paused = Track { playing: false, ..tab };
        assert_eq!(selected.displayed(Some(chrome.clone()), &Some(paused.clone()), false), Some(paused.clone()));
        assert_eq!(selected.displayed(Some(chrome.clone()), &Some(paused), true), Some(chrome.clone()));
        assert_eq!(selected.displayed(Some(chrome.clone()), &None, false), Some(chrome));
    }

    #[test]
    fn timeline_updates_preserve_a_drag_only_on_its_original_video() {
        let previous = paused_track();
        let mut next = Track { position: 4., ..previous.clone() };
        next.keep_seek(&previous, 2);
        assert_eq!(next.position, 36.);
        let mut changed = Track { revision: 3, position: 0., ..previous.clone() };
        changed.keep_seek(&previous, 2);
        assert_eq!(changed.position, 0.);
        assert_ne!(Track { revision: 3, ..previous.clone() }, previous);
    }
}
