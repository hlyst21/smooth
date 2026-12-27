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
        Ok(Self { key, app, session, token })
    }

    fn state(&self) -> Result<Player> {
        let info = self.session.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
        Ok(Player {
            key: self.key,
            app: self.app.clone(),
            playing,
            can_play_pause: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
            can_prev: c.IsPreviousEnabled()?,
            can_next: c.IsNextEnabled()?,
        })
    }

    fn press(&self, button: Button) -> Result<()> {
        let s = &self.session;
        let info = s.GetPlaybackInfo()?;
        let c = info.Controls()?;
        let playing = info.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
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

/// Pause is a state change within the selected source, never a new selection.
#[derive(Default)]
struct Selection {
    browser: bool,
    system_playing: Option<u64>,
    browser_playing: Option<u64>,
}

impl Selection {
    fn displayed(&mut self, system: Option<Track>, browser: &Option<Track>, manual: bool) -> Option<Track> {
        let native = system.as_ref().filter(|t| t.playing).map(|t| t.revision);
        let tab = browser.as_ref().filter(|t| t.playing).map(|t| t.revision);
        if manual || browser.is_none() {
            self.browser = false;
        } else if tab.is_some() && tab != self.browser_playing {
            self.browser = true;
        } else if native.is_some() && native != self.system_playing {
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
        let mut running: Vec<Session> = Vec::new();
        let mut sequence = 0;
        let mut all: Vec<Session> = vec![];
        loop {
            let manual = cmd == Cmd::Other;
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
                cmd = Cmd::Sessions;
            }
            if cmd == Cmd::Sessions {
                all = m.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default();
                // A stale preview click must never control a replacement session.
                transports = all
                    .iter()
                    .filter_map(|s| {
                        sequence += 1;
                        Transport::new(sequence, s.clone(), &own).ok()
                    })
                    .collect();
            }
            if let Cmd::Preview(key, button) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let _ = p.press(button);
                }
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Players) {
                let next: Vec<_> = transports.iter().filter_map(|p| p.state().ok()).collect();
                // Transport keys change on every Windows refresh. Compare sessions, not keys.
                let active: Vec<_> = transports.iter().filter(|t| next.iter().any(|p| p.key == t.key && p.playing)).map(|t| t.session.clone()).collect();
                let mut started = active.iter().filter(|s| !running.contains(s));
                if let Some(first) = started.next() {
                    let current = m.GetCurrentSession().ok();
                    picked = Some(started.find(|s| Some(*s) == current.as_ref()).unwrap_or(first).clone());
                }
                running = active;
                if players != next {
                    players = next;
                    post_players(players.clone());
                }
            }
            if cmd == Cmd::Other && all.len() > 1 {
                picked = next_session(&all, watch.as_ref().map(|w| &w.session)).cloned();
            }
            if matches!(cmd, Cmd::Sessions | Cmd::Other | Cmd::Players) || watch.is_none() {
                if picked.as_ref().is_some_and(|p| !all.contains(p)) {
                    picked = None;
                }
                // A change of CurrentSession alone must not undo a pause.
                let chosen = picked.clone().or_else(|| watch.as_ref().filter(|w| all.contains(&w.session)).map(|w| w.session.clone())).or_else(|| m.GetCurrentSession().ok());
                let same = matches!((&watch, &chosen), (Some(w), Some(c)) if w.session == *c);
                if !same {
                    revision += 1;
                    song = Default::default();
                    watch = chosen.and_then(|c| Watch::new(c, &own).ok());
                    cmd = Cmd::Song;
                }
            }
            if let Some(w) = &watch {
                let s = &w.session;
                if matches!(cmd, Cmd::Song | Cmd::Players) {
                    // The thumbnail can arrive just after the metadata notification.
                    refresh = Some(Instant::now() + Duration::from_millis(400));
                }
                let _ = match cmd {
                    Cmd::Toggle => s.TryTogglePlayPauseAsync().map(|_| ()),
                    Cmd::Next => s.TrySkipNextAsync().map(|_| ()),
                    Cmd::Prev => s.TrySkipPreviousAsync().map(|_| ()),
                    Cmd::Seek { revision: id, position } if id == revision => {
                        let moved = s.TryChangePlaybackPositionAsync((position * TICKS) as i64).and_then(|a| a.join()).unwrap_or(false);
                        // Reconcile the optimistic slider even if the player rejected the request.
                        if !moved {
                            last = None;
                        }
                        refresh = Some(Instant::now() + Duration::from_millis(300));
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
                            if title != song.0 || artist != song.1 {
                                revision += 1;
                            }
                            song = (title, artist, new.map(Arc::new));
                        }
                    }
                }
            } else {
                song = Default::default();
            }
            let now = watch.as_ref().and_then(|w| read(&w.session, revision, &song, all.len()).ok()).filter(|t| !t.title.is_empty());
            // Keep a paused system card through a temporary metadata failure.
            let now = now.or_else(|| last.as_ref().filter(|t| t.sources != 0 && t.revision == revision && watch.is_some()).cloned());
            let now = selection.displayed(now, &browser, manual);
            if now != last || cmd == Cmd::Refresh || (cmd == Cmd::Browser && now.as_ref().is_some_and(|t| t.sources == 0)) {
                last = now.clone();
                post(now);
            }
            cmd = if let Some(deadline) = refresh {
                match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
                    Ok(c) => c,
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
mod tests {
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

    fn paused_track() -> Track {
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
