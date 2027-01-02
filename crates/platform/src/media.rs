//! What is playing, from whichever app plays it.
use crate::image::{self, Pixels};
use crate::Post;
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use windows::core::*;
use windows::Foundation::TypedEventHandler;
use windows::Media::Control::*;
use windows::Storage::Streams::*;
use windows_future::{AsyncStatus, IAsyncOperation};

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
    /// Position in the preview list. A tab without a system session is listed last.
    pub source: Option<usize>,
    /// Zero denotes a tab without a system session.
    pub sources: usize,
    pub browser_window: Option<isize>,
}
impl Track {
    pub fn next_source(&self, players: &[Player]) -> Option<u64> {
        if players.len() < 2 {
            return None;
        }
        let current = if self.sources == 0 {
            players.last().filter(|p| p.key == self.revision)
        } else {
            self.source.and_then(|i| players.get(i)).filter(|p| p.app == self.app && self.sources == players.len())
        }?;
        next_session(players, Some(current)).map(|p| p.key)
    }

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
            && self.source == o.source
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
    Toggle(u64),
    Next(u64),
    Prev(u64),
    Seek {
        revision: u64,
        position: f64,
    },
    /// Select a player by its stable key, even when Windows reorders sessions.
    Source(u64),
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

    fn press(&self, button: Button, confirmed: Option<bool>) -> Result<bool> {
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
            _ => return Ok(false),
        }
        Ok(true)
    }
}
impl Drop for Transport {
    fn drop(&mut self) {
        let _ = self.session.RemovePlaybackInfoChanged(self.token);
    }
}

/// What Windows announced since the last look.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
struct News {
    sessions: bool,
    players: bool,
    song: bool,
}
/// Players announce every change several times over, and Windows does it on threads of its own that are still busy with the session
/// when the first word arrives. So let it finish before asking the same session about it.
const SETTLE: Duration = Duration::from_millis(40);

/// All the news of a moment, up to the first thing the user wants, which does not wait.
fn gather(first: Cmd, rx: &Receiver<Cmd>) -> (News, Option<Cmd>) {
    let (mut news, mut next, until) = (News::default(), first, Instant::now() + SETTLE);
    loop {
        match next {
            Cmd::Sessions => news.sessions = true,
            Cmd::Players => news.players = true,
            Cmd::Song => news.song = true,
            Cmd::Changed => {}
            wish => return (news, Some(wish)),
        }
        match rx.recv_timeout(until.saturating_duration_since(Instant::now())) {
            Ok(c) => next = c,
            Err(_) => return (news, None),
        }
    }
}

/// The answer of a player or of Windows. One that hangs must not keep this thread for ever.
fn answer<T: RuntimeType + 'static>(asked: Result<IAsyncOperation<T>>) -> Result<T> {
    let (asked, until) = (asked?, Instant::now() + Duration::from_secs(3));
    while asked.Status()? == AsyncStatus::Started {
        if Instant::now() > until {
            let _ = asked.Cancel();
            return Err(Error::from_hresult(windows::Win32::Foundation::E_ABORT));
        }
        std::thread::sleep(Duration::from_millis(4));
    }
    asked.GetResults()
}
/// Windows refuses while players come and go. Without another try there would be no music until the next start.
fn manager() -> Option<Manager> {
    [0, 1, 2, 5, 15, 60, 300].into_iter().find_map(|wait| {
        std::thread::sleep(Duration::from_secs(wait));
        answer(Manager::RequestAsync()).ok()
    })
}

const TICKS: f64 = 1e7;

fn cover(r: &IRandomAccessStreamReference) -> Option<Pixels> {
    let s = answer(r.OpenReadAsync()).ok()?;
    let rd = DataReader::CreateDataReader(&s.GetInputStreamAt(0).ok()?).ok()?;
    // Some players do not know the size beforehand, or hand it over in pieces.
    let mut b = vec![];
    loop {
        let (at, n) = (b.len(), answer::<u32>(rd.LoadAsync(1 << 16).and_then(|a| a.cast())).ok()? as usize);
        if n == 0 {
            return image::decode(&b, 400).ok();
        }
        if at + n > 20_000_000 {
            return None;
        }
        b.resize(at + n, 0);
        rd.ReadBytes(&mut b[at..]).ok()?;
    }
}

static QUIET: Mutex<Vec<String>> = Mutex::new(vec![]);
/// These players only come up when no other one plays. `Cmd::Sessions` makes it count at once.
pub fn quiet(players: &[String]) {
    *QUIET.lock().unwrap() = players.to_vec();
}
/// Whose music to follow. Windows says who is `current`; if that is a quiet one, whoever plays comes first, or the one `before`.
fn follow<'a>(current: &'a str, before: &'a str, players: &'a [Player], quiet: &[String]) -> &'a str {
    let loud = |p: &&Player| !quiet.contains(&p.app);
    if !quiet.iter().any(|q| q == current) {
        return current;
    }
    let plays = players.iter().filter(loud).find(|p| p.playing);
    plays.or_else(|| players.iter().filter(loud).find(|p| p.app == before)).map_or(current, |p| &p.app)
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

fn name(s: &Session) -> String {
    s.SourceAppUserModelId().map(|h| h.to_string()).unwrap_or_default()
}
/// The place of a player among all of them. Windows may hand out another object for the same one; then its name tells, if it is
/// the only one of that name. A browser can have several.
fn place<T: PartialEq>(all: &[T], one: &T, app: &str, name: impl Fn(&T) -> String) -> Option<usize> {
    all.iter().position(|x| x == one).or_else(|| {
        let mut same = (0..all.len()).filter(|i| name(&all[*i]) == app);
        same.next().filter(|_| same.next().is_none())
    })
}

// A tab handoff can precede both the text and the thumbnail events.
// Only guard this transition, never a title change within the native player.
struct ReleasedVideo {
    title: String,
    reported: String,
    cover: Option<Arc<Pixels>>,
}

impl ReleasedVideo {
    fn observe(&mut self, title: &str, cover: &Option<Arc<Pixels>>, preview: bool) {
        // A different title alone can already belong to the next tab.
        if title == self.title || preview {
            self.reported = title.to_owned();
            if cover.is_some() {
                self.cover.clone_from(cover);
            }
        }
    }
}

fn preview_allowed(app: &str, waiting: bool, confirmed: bool) -> bool {
    !app.eq_ignore_ascii_case("Chrome") || (!waiting && confirmed)
}

fn native_ready(previous: &mut Option<ReleasedVideo>, track: &mut Track) -> bool {
    let Some(old) = previous else { return true };
    if track.title.is_empty() || track.title == old.title || track.title == old.reported {
        return false;
    }
    if old.cover.is_some() && track.cover == old.cover {
        track.cover = None;
    } else if track.cover.is_some() || old.cover.is_none() {
        *previous = None;
    }
    true
}

// Image equality only avoids repainting. Album art can span multiple tracks.
fn update_song(song: &mut (String, String, Option<Arc<Pixels>>), title: String, artist: String, image: Option<Pixels>) {
    song.0 = title;
    song.1 = artist;
    if song.2.as_deref() != image.as_ref() {
        song.2 = image.map(Arc::new);
    }
}

/// The card and browser report seconds from the start, Windows uses absolute timeline ticks.
#[derive(Clone, Copy)]
struct Timeline {
    start: f64,
}

impl Timeline {
    fn new(ticks: i64) -> Self {
        Self { start: ticks.max(0) as f64 / TICKS }
    }
    fn seconds(self, ticks: i64, age: f64) -> f64 {
        (ticks as f64 / TICKS - self.start + age).max(0.0)
    }
    fn ticks(self, seconds: f64) -> i64 {
        ((seconds + self.start) * TICKS) as i64
    }
}

fn read(s: &Session, revision: u64, song: &(String, String, Option<Arc<Pixels>>), sources: usize) -> Result<(Track, Timeline)> {
    let i = s.GetPlaybackInfo()?;
    let c = i.Controls()?;
    let t = s.GetTimelineProperties()?;
    let playing = i.PlaybackStatus()? == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing;
    let timeline = Timeline::new(t.StartTime()?.Duration);
    let duration = timeline.seconds(t.EndTime()?.Duration, 0.0);
    // The position is as old as its timestamp says.
    let stamp = t.LastUpdatedTime()?.UniversalTime as f64 / TICKS - 11_644_473_600.0;
    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0.0, |d| d.as_secs_f64());
    let age = if playing && stamp > 1e9 { (now - stamp).clamp(0.0, 6.0 * 3600.0) } else { 0.0 };
    let track = Track {
        revision,
        app: s.SourceAppUserModelId()?.to_string(),
        title: song.0.clone(),
        artist: song.1.clone(),
        cover: song.2.clone(),
        playing,
        position: timeline.seconds(t.Position()?.Duration, age),
        duration,
        at: Instant::now(),
        can_next: c.IsNextEnabled()?,
        can_prev: c.IsPreviousEnabled()?,
        can_toggle: c.IsPlayPauseToggleEnabled()? || if playing { c.IsPauseEnabled()? } else { c.IsPlayEnabled()? },
        source: None,
        can_seek: c.IsPlaybackPositionEnabled()? && duration > 0.0,
        sources,
        browser_window: None,
    };
    Ok((track, timeline))
}

// GetCurrentSession can return a different WinRT wrapper from GetSessions.
// Always watch the enumerated instance when the correspondence is unique.
fn listed_session(s: &Session, all: &[Session]) -> Option<Session> {
    let app = s.SourceAppUserModelId().ok()?.to_string();
    if let Some(i) = place(all, s, &app, name) {
        return Some(all[i].clone());
    }
    let candidates = all.iter().filter(|other| name(other) == app);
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
        Cmd::Seek { revision: id, position } if id == revision && can_seek && position.is_finite() && position >= 0. => Some(position),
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

#[derive(Clone, Copy, Debug, PartialEq)]
enum Choice {
    System(u64),
    Browser,
}

fn choice_for(cmd: Cmd, mut keys: impl Iterator<Item = u64>, browser: Option<&Track>) -> Option<Choice> {
    let Cmd::Source(key) = cmd else { return None };
    if browser.is_some_and(|t| t.revision == key) {
        Some(Choice::Browser)
    } else {
        keys.any(|k| k == key).then_some(Choice::System(key))
    }
}

/// Pause is a state change within the selected source, never a new selection.
#[derive(Default)]
struct Selection {
    browser: bool,
    checking_chrome: bool,
    system_playing: Option<(u64, bool)>,
    browser_playing: Option<u64>,
}

impl Selection {
    fn handoff(&mut self, key: u64, picked: Option<u64>, running: &mut Running<u64>, before_choice: &[u64]) {
        if !before_choice.contains(&key) {
            // A new tab can take over a session without an intervening pause.
            running.active.retain(|old| *old != key);
            if picked == Some(key) {
                self.system_playing = None;
            }
        }
    }

    fn preserve_choice(&self, choice: Option<Choice>, picked: Option<u64>, before_choice: &mut Vec<u64>, pending: impl Fn(u64) -> bool) -> Option<Choice> {
        let priority = choice.or_else(|| (self.browser && picked.is_some_and(|key| before_choice.contains(&key))).then_some(Choice::Browser));
        // A manual selection may have moved away from the pending Chrome session.
        before_choice.retain(|key| pending(*key));
        priority
    }

    fn displayed(&mut self, system: Option<Track>, browser: &Option<Track>, choice: Option<Choice>, quiet: &[String]) -> Option<Track> {
        // Attaching or losing a tab invalidates commands but does not restart playback.
        let native = system.as_ref().filter(|t| t.playing).map(|t| (t.revision, t.browser_window.is_some()));
        let started = native.is_some_and(|(revision, bound)| {
            self.system_playing.is_none_or(|(prev, was_bound)| bound == was_bound && revision != prev && !system.as_ref().is_some_and(|t| t.app.eq_ignore_ascii_case("Chrome")))
        });
        let tab = browser.as_ref().filter(|t| t.playing).map(|t| t.revision);
        if let Some(choice) = choice {
            self.browser = choice == Choice::Browser;
        } else if browser.is_none() {
            self.browser = false;
        } else if browser.as_ref().is_some_and(|t| quiet.contains(&t.app)) && system.as_ref().is_some_and(|s| !quiet.contains(&s.app)) {
            self.browser &= !started;
        } else if system.as_ref().is_some_and(|t| quiet.contains(&t.app)) && browser.as_ref().is_some_and(|t| !quiet.contains(&t.app)) {
            self.browser |= tab.is_some() && tab != self.browser_playing;
        } else if tab.is_some() && tab != self.browser_playing {
            self.browser = true;
        } else if started {
            self.browser = false;
        } else if system.is_none() && !self.checking_chrome {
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

    // An unresolved Chrome selection is not a stop. Keep the card open until
    // the scan answers or expires, without forwarding commands to the new session.
    fn publish(&self, now: &Option<Track>, last: &Option<Track>, refresh: bool) -> bool {
        !(self.checking_chrome && now.is_none()) && (now != last || refresh)
    }
}

fn transport_button(t: &Track, cmd: Cmd) -> Option<Button> {
    if t.sources == 0 {
        return None;
    }
    match cmd {
        Cmd::Prev(id) if id == t.revision && t.can_prev => Some(Button::Previous),
        Cmd::Next(id) if id == t.revision && t.can_next => Some(Button::Next),
        Cmd::Toggle(id) if id == t.revision && t.can_toggle => Some(if t.playing { Button::Pause } else { Button::Play }),
        _ => None,
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Control {
    Press(Button),
    Select(isize, Instant),
    Seek(f64),
}

fn control(t: &Track, cmd: Cmd) -> Option<Control> {
    match cmd {
        Cmd::BrowserSelect { revision, window, deadline } if t.revision == revision && t.browser_window == Some(window) => Some(Control::Select(window, deadline)),
        Cmd::Seek { .. } => seek_target(cmd, t.revision, t.can_seek).map(Control::Seek),
        _ => transport_button(t, cmd).map(Control::Press),
    }
}

// Remember what the user saw, not a blind toggle to apply to the next scan.
#[derive(Default)]
struct ChromeCommands {
    waiting: Vec<(u64, Control, Instant)>,
    previews: Vec<PreviewPress>,
    refresh: bool,
}

// Window previews can address a player other than the one in the card.
struct PreviewPress {
    key: u64,
    target: PreviewTarget,
    button: Button,
    until: Instant,
}

#[derive(Clone, Copy, PartialEq)]
enum PreviewTarget {
    Video(u64),
    Song(u64),
}

fn preview_target(token: Option<u64>, track: Option<&Track>) -> Option<PreviewTarget> {
    token.map(PreviewTarget::Video).or_else(|| track.map(|t| PreviewTarget::Song(t.revision)))
}

impl PreviewPress {
    fn matches(&self, key: u64, target: Option<PreviewTarget>, now: Instant) -> bool {
        self.key == key && Some(self.target) == target && now < self.until
    }
}

impl ChromeCommands {
    // The sample predates a successful press or seek. Wait for the next sample
    // before reconciling the optimistic state, but undo a refusal immediately.
    fn redraw(&mut self, sent: bool, checking: bool, reconcile: bool) -> bool {
        if sent {
            self.refresh = false;
            return false;
        }
        self.refresh |= reconcile;
        !checking && std::mem::take(&mut self.refresh)
    }

    fn defer(&mut self, track: &Track, cmd: Cmd, deadline: Instant) {
        let Some(mut action) = control(track, cmd) else { return };
        if matches!(action, Control::Seek(_)) {
            self.waiting.retain(|(_, a, _)| !matches!(a, Control::Seek(_)));
        }
        if matches!(cmd, Cmd::Toggle(_)) {
            // The shell shows the requested state immediately. A second click
            // before the answer reverses that request.
            if let Some(i) = self.waiting.iter().position(|(id, a, _)| *id == track.revision && matches!(a, Control::Press(Button::Play | Button::Pause))) {
                action = if self.waiting.remove(i).1 == Control::Press(Button::Play) { Control::Press(Button::Pause) } else { Control::Press(Button::Play) };
            }
        }
        self.waiting.push((track.revision, action, deadline));
    }

    fn finish(&mut self, target: Option<&Track>, confirmed: bool, verified: bool, clock: impl Fn() -> Instant) -> impl Iterator<Item = Control> {
        let ready = confirmed && verified;
        let revision = target.filter(|_| ready).map(|t| t.revision);
        let seekable = target.is_some_and(|t| t.can_seek);
        std::mem::take(&mut self.waiting).into_iter().filter_map(move |(id, action, until)| {
            let now = clock();
            let allowed = match action {
                Control::Select(_, end) => now < end,
                Control::Seek(_) => seekable,
                Control::Press(_) => true,
            };
            (Some(id) == revision && now < until && allowed).then_some(action)
        })
    }

    // A window preview and the card can address the same session in one poll.
    fn finish_previews(&mut self, picked: Option<u64>, mut send: impl FnMut(&PreviewPress) -> bool) -> bool {
        let mut skipped = Vec::new();
        for press in self.previews.drain(..) {
            if !skipped.contains(&press.key) && send(&press) && matches!(press.button, Button::Next | Button::Previous) {
                skipped.push(press.key);
            }
        }
        picked.is_some_and(|key| skipped.contains(&key))
    }
}

// A seek may block. Pull each command just before dispatch so it gets a fresh
// deadline check, and never use the old confirmation after changing tracks.
fn dispatch(requests: impl Iterator<Item = Control>, mut send: impl FnMut(Control) -> bool) -> bool {
    let mut changed = false;
    for request in requests {
        if send(request) {
            match request {
                Control::Press(Button::Previous | Button::Next) => break,
                Control::Press(Button::Play | Button::Pause) | Control::Seek(_) => changed = true,
                Control::Select(..) => (),
            }
        }
    }
    changed
}

fn active_players(players: &[Player], quiet: &[String]) -> Vec<u64> {
    players.iter().filter(|p| p.playing && !quiet.contains(&p.app)).map(|p| p.key).collect()
}

pub fn start(post: Post<Option<Track>>, post_players: Post<Vec<Player>>) -> Sender<Cmd> {
    let (tx, rx) = channel();
    let own = tx.clone();
    crate::util::thread("media", move || {
        let Some(m) = manager() else { return };
        let send = own.clone();
        let _ = m.CurrentSessionChanged(&TypedEventHandler::new(move |_, _| {
            let _ = send.send(Cmd::Players);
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
        let mut youtube = None;
        let mut released = None;
        let mut commands = ChromeCommands::default();
        let mut before_choice = Vec::new();
        let mut displayed_song = None;
        let mut browser: Option<Track> = None;
        let mut selection = Selection::default();
        let mut watch: Option<Watch> = None;
        let mut picked = None;
        let mut refresh: Option<Instant> = None;
        let mut revision = 0;
        let mut song = (String::new(), String::new(), None);
        let mut last: Option<Track> = None;
        let (mut news, mut wish) = (News { sessions: true, ..Default::default() }, None);
        let mut transports = Vec::new();
        let mut players = Vec::new();
        let mut running = Running::default();
        let mut sequence = 0;
        let mut quiet = Vec::new();
        let mut all: Vec<Session> = vec![];
        loop {
            if news.sessions {
                quiet = QUIET.lock().unwrap().clone();
                all = m.GetSessions().map(|v| v.into_iter().collect()).unwrap_or_default();
                // Windows also says so when only the current player changes: a session that is still there keeps its key
                // and its subscription. A stale preview click must never control a replacement session.
                let mut old = std::mem::take(&mut transports);
                transports = all
                    .iter()
                    .filter_map(|s| match old.iter().position(|t: &Transport| t.session == *s) {
                        Some(i) => Some(old.swap_remove(i)),
                        None => {
                            sequence += 1;
                            Transport::new(sequence, s.clone(), &own).ok()
                        }
                    })
                    .collect();
            }
            let cmd = wish.unwrap_or(Cmd::Changed);
            if cmd == Cmd::Browser {
                if let Ok(change) = browser_events.try_recv() {
                    browser = change;
                }
            }
            let choice = choice_for(cmd, transports.iter().map(|p| p.key), browser.as_ref());
            let verify_seek = bound.is_some() && matches!(cmd, Cmd::Seek { .. });
            if verify_seek
                || news.sessions
                || news.players
                || news.song
                || choice.is_some()
                || (cmd == Cmd::Refresh && !chrome.waiting())
                || (cmd == Cmd::Chrome && !chrome.waiting() && chrome.deadline().is_some_and(|t| t <= Instant::now()))
            {
                let sources = transports
                    .iter()
                    .filter(|p| p.app.eq_ignore_ascii_case("Chrome"))
                    .filter_map(|p| {
                        let (mut track, _) = read(&p.session, 0, &Default::default(), all.len()).ok()?;
                        if watch.as_ref().is_some_and(|w| w.session == p.session) {
                            track.title.clone_from(&song.0);
                        }
                        Some((p.key, track))
                    })
                    .collect();
                chrome.request(sources, news.song || cmd == Cmd::Refresh);
                if (choice.is_some() || news.players || news.sessions) && chrome.waiting() {
                    let keys: Vec<_> = transports.iter().map(|p| p.key).collect();
                    remember_playing(&mut before_choice, choice.is_some(), &keys, |key| {
                        transports.iter().find(|p| p.key == *key).is_some_and(|p| {
                            p.session.GetPlaybackInfo().and_then(|info| info.PlaybackStatus()).is_ok_and(|status| status == GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing)
                        })
                    });
                }
            }
            if let Cmd::Preview(key, button) = cmd {
                if let Some(p) = transports.iter().find(|p| p.key == key) {
                    let video = chrome.get(key);
                    if preview_allowed(&p.app, chrome.waiting(), video.is_none_or(|b| b.confirmed())) {
                        let _ = p.press(button, video.map(|b| b.playing()));
                    } else if chrome.waiting() && video.is_none_or(|b| b.confirmed()) {
                        let track = last.as_ref().filter(|t| t.sources != 0 && t.revision == revision && picked == Some(key) && bound.is_none());
                        if let (Some(until), Some(target)) = (chrome.deadline(), preview_target(video.map(|b| b.token), track)) {
                            commands.previews.push(PreviewPress { key, button, target, until });
                        }
                    }
                } else if let Some(tab) = browser.as_ref().filter(|t| t.revision == key && t.can_toggle) {
                    if matches!((button, tab.playing), (Button::Pause, true) | (Button::Play, false)) {
                        let _ = browser_commands.send(Cmd::BrowserToggle { revision: key, playing: tab.playing });
                    }
                }
            }
            let (confirmed, handoff) = if cmd == Cmd::Chrome { chrome.receive() } else { (false, None) };
            if news.sessions || news.players || matches!(cmd, Cmd::Chrome | Cmd::Browser) || choice.is_some() || watch.is_none() {
                let mut next: Vec<_> = transports
                    .iter()
                    .filter_map(|p| {
                        let playing = chrome.get(p.key).map(|b| b.playing()).or_else(|| (chrome.waiting() && p.app.eq_ignore_ascii_case("Chrome")).then(|| running.active.contains(&p.key)));
                        p.state(playing).ok().or_else(|| players.iter().find(|old: &&Player| old.key == p.key).cloned())
                    })
                    .collect();
                let active = active_players(&next, &quiet);
                let current = || {
                    let s = listed_session(&m.GetCurrentSession().ok()?, &all)?;
                    transports.iter().find(|p| p.session == s).map(|p| p.key)
                };
                if let Some(key) = handoff.filter(|key| active.contains(key)) {
                    selection.handoff(key, picked, &mut running, &before_choice);
                }
                let tie = if active.len() > 1 && active.iter().any(|s| !running.active.contains(s)) { current() } else { None };
                let started = update_running(active, &mut running, tie.as_ref(), &before_choice, chrome.waiting());
                let previous = picked.filter(|key| transports.iter().any(|p| p.key == *key));
                picked = if let Some(Choice::System(key)) = choice { Some(key) } else { started.or(previous).or_else(current).or_else(|| next.first().map(|p| p.key)) };
                if choice.is_none() && (news.sessions || previous.is_none()) {
                    if let Some(player) = next.iter().find(|p| Some(p.key) == picked) {
                        let before = last.as_ref().map_or("", |t| t.app.as_str());
                        let app = follow(&player.app, before, &next, &quiet);
                        if app != player.app {
                            picked = next.iter().find(|p| p.app == app && p.playing).or_else(|| next.iter().find(|p| p.app == app)).map(|p| p.key);
                        }
                    }
                }
                if let Some(tab) = &browser {
                    next.push(Player { key: tab.revision, app: tab.app.clone(), playing: tab.playing, can_play_pause: tab.can_toggle, can_prev: false, can_next: false });
                }
                if players != next {
                    players = next;
                    post_players(players.clone());
                }
                let chosen = transports.iter().find(|p| Some(p.key) == picked).map(|p| p.session.clone());
                if watch.as_ref().map(|w| &w.session) != chosen.as_ref() {
                    selection.system_playing = None;
                    bound = None;
                    youtube = None;
                    released = None;
                    displayed_song = None;
                    revision += 1;
                    song = Default::default();
                    watch = chosen.and_then(|c| Watch::new(c, &own).ok());
                    news.song = true;
                }
            }
            let transport = watch.as_ref().and_then(|w| transports.iter().find(|p| p.session == w.session));
            let binding = transport.and_then(|p| chrome.get(p.key));
            let checking = chrome.waiting() && transport.is_some_and(|p| p.app.eq_ignore_ascii_case("Chrome"));
            if bound != binding.map(|b| b.token) {
                revision += 1;
                released = youtube.take().filter(|_| binding.is_none() && transport.is_some_and(|p| Some(p.key) == handoff));
                bound = binding.map(|b| b.token);
            }
            // Check native metadata before a seek even if the notification for the
            // new song is still queued. Chrome has its own confirmation above.
            let verify_controls = confirmed && (!commands.waiting.is_empty() || commands.previews.iter().any(|p| matches!(p.target, PreviewTarget::Song(_)) && picked == Some(p.key)));
            let verify_song = binding.is_none() && !checking && (matches!(cmd, Cmd::Seek { .. }) || verify_controls);
            let mut verified = !verify_song;
            if let Some(w) = &watch {
                if news.song || news.players || handoff.is_some() {
                    // The thumbnail can arrive just after the metadata notification.
                    refresh = Some(Instant::now() + Duration::from_millis(400));
                }
                let reread = released.is_some() && cmd == Cmd::Chrome && confirmed;
                if news.song || cmd == Cmd::Refresh || verify_song || reread {
                    if let Ok(p) = answer(w.session.TryGetMediaPropertiesAsync()) {
                        let title = p.Title().map(|t| t.to_string()).unwrap_or_default();
                        let artist = p.Artist().map(|t| t.to_string()).unwrap_or_default();
                        let same = song.0 == title && song.1 == artist;
                        verified = same && !title.is_empty();
                        if !same || news.song || cmd == Cmd::Refresh || reread {
                            let image = p.Thumbnail().ok().and_then(|t| cover(&t));
                            update_song(&mut song, title, artist, image);
                        }
                    }
                }
            }
            let (mut now, timeline) = watch.as_ref().and_then(|w| read(&w.session, revision, &song, players.len().max(1)).ok()).unzip();
            if let Some(t) = &mut now {
                t.source = players.iter().position(|p| Some(p.key) == picked);
            }
            let waiting_for_title = binding.is_none() && now.as_mut().is_some_and(|t| !native_ready(&mut released, t));
            if let (Some(t), Some(video)) = (&mut now, binding) {
                video.apply(t);
                let old = youtube.get_or_insert_with(|| ReleasedVideo { title: t.title.clone(), reported: String::new(), cover: t.cover.clone() });
                if confirmed && !checking {
                    old.observe(&song.0, &song.2, video.preview);
                }
            } else if checking || waiting_for_title {
                now = None;
            } else if let Some(t) = &mut now {
                if displayed_song.as_ref().is_none_or(|(title, artist)| title != &t.title || artist != &t.artist) {
                    revision += 1;
                    t.revision = revision;
                    displayed_song = Some((t.title.clone(), t.artist.clone()));
                }
            }
            let now = now.filter(|t| !t.title.is_empty());
            // A session key alone outlives a song. Check the fresh revision above
            // before releasing a preview press for a player without a tab token.
            let skipped = !chrome.waiting()
                && commands.finish_previews(picked, |press| {
                    let video = chrome.get(press.key);
                    if !confirmed || video.is_some_and(|b| !b.confirmed()) || handoff == Some(press.key) {
                        return false;
                    }
                    let target = preview_target(video.map(|b| b.token), now.as_ref().filter(|_| verified && picked == Some(press.key)));
                    transports.iter().find(|p| press.matches(p.key, target, Instant::now())).is_some_and(|p| p.press(press.button, video.map(|b| b.playing())).unwrap_or(false))
                });
            // Keep a paused system card through a temporary metadata failure.
            let timeline = timeline.filter(|_| now.is_some());
            let now = now.or_else(|| last.as_ref().filter(|t| t.sources != 0 && t.revision == revision && watch.is_some()).cloned());
            selection.checking_chrome = (checking || waiting_for_title) && binding.is_none();
            let priority =
                selection.preserve_choice(choice, picked, &mut before_choice, |key| chrome.waiting() || (waiting_for_title && picked == Some(key)) || chrome.get(key).is_some_and(|b| !b.confirmed()));
            let now = selection.displayed(now, &browser, priority, &quiet);
            let reconcile = !checking && !commands.waiting.is_empty();
            if checking {
                if let Some(old) = last.as_ref().filter(|t| t.sources != 0 && t.revision == revision) {
                    if let Some(deadline) = chrome.deadline() {
                        commands.defer(old, cmd, deadline);
                    }
                }
            }
            let target = now.as_ref().filter(|_| !skipped && binding.is_none_or(|b| b.confirmed()));
            let pending = if reconcile { Some(commands.finish(target, confirmed, verified, Instant::now)) } else { None };
            let mut sent = false;
            // A queued action must still belong to the published and current track.
            if let Some((t, old)) = now.as_ref().zip(last.as_ref()).filter(|(t, old)| old.revision == t.revision) {
                if browser_command(t, cmd) {
                    let _ = browser_commands.send(cmd);
                } else if let Some((p, timeline)) = transport.zip(timeline).filter(|_| t.sources != 0 && t.revision == revision && !checking && binding.is_none_or(|b| b.confirmed())) {
                    let requests = pending.into_iter().flatten().chain(control(old, cmd));
                    sent = dispatch(requests, |request| match request {
                        Control::Select(window, deadline) => {
                            if let Some(token) = bound.filter(|_| t.browser_window == Some(window) && Instant::now() < deadline) {
                                chrome.select(token, window, deadline);
                            }
                            false
                        }
                        Control::Press(button) => p.press(button, binding.map(|b| b.playing())).unwrap_or(false),
                        Control::Seek(position) => {
                            let moved = verified && t.can_seek && answer(p.session.TryChangePlaybackPositionAsync(timeline.ticks(position))).unwrap_or(false);
                            commands.refresh |= !moved;
                            refresh = Some(Instant::now() + Duration::from_millis(300));
                            moved
                        }
                    }) && reconcile;
                }
            }
            if sent {
                refresh = Some(Instant::now() + Duration::from_millis(300));
            }
            let redraw = commands.redraw(sent, checking, reconcile || cmd == Cmd::Refresh) || !verified || (cmd == Cmd::Browser && now.as_ref().is_some_and(|t| t.sources == 0));
            if !sent && selection.publish(&now, &last, redraw) {
                last = now.clone();
                post(now);
            }
            let first = if let Some(deadline) = refresh.into_iter().chain(chrome.deadline()).min() {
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
            (news, wish) = gather(first, &rx);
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

    fn player(key: u64, app: &str, playing: bool) -> Player {
        Player { key, app: app.into(), playing, can_play_pause: true, can_prev: true, can_next: true }
    }

    #[test]
    fn dots_and_cycle_keep_their_target_across_reordering_and_removal() {
        let first = paused_track();
        let second = Track { source: Some(1), ..first.clone() };
        let tab = Track { sources: 0, source: None, revision: u64::MAX, app: "Yandex".into(), ..first.clone() };
        let mut list = vec![player(11, "Chrome", true), player(12, "Chrome", false)];
        assert_eq!(first.next_source(&list), Some(12));
        assert_eq!(second.next_source(&list), Some(11));
        assert_eq!(first.next_source(&list[..1]), None);
        list.push(player(tab.revision, &tab.app, true));
        assert_eq!(tab.next_source(&list), Some(11));
        let second = Track { sources: list.len(), ..second };
        assert_eq!(second.next_source(&list), Some(tab.revision));
        assert_eq!(choice_for(Cmd::Source(tab.revision), [11, 12].into_iter(), Some(&tab)), Some(Choice::Browser));
        assert_eq!(choice_for(Cmd::Source(12), [12, 11].into_iter(), Some(&tab)), Some(Choice::System(12)));
        assert_eq!(choice_for(Cmd::Source(12), [11, 13].into_iter(), Some(&tab)), None);
        assert_eq!(choice_for(Cmd::Source(tab.revision), [11, 12].into_iter(), None), None);
    }

    #[test]
    fn manual_choice_survives_duplicate_and_quiet_events_until_a_resume() {
        let mut running = Running::default();
        let quiet = ["video".to_string()];
        let mut start = |second, excluded| {
            let players = [player(1, "Chrome", false), player(2, "Chrome", second), player(3, "video", excluded)];
            update_running(active_players(&players, &quiet), &mut running, Some(&3), &[], false)
        };
        assert_eq!(start(true, false), Some(2));
        // Choose the paused session, then repeat the same notifications.
        let selected = choice_for(Cmd::Source(1), [1, 2, 3].into_iter(), None);
        assert_eq!(selected, Some(Choice::System(1)));
        assert_eq!(start(true, false), None);
        assert_eq!(start(true, true), None);
        assert_eq!(start(false, true), None);
        assert_eq!(start(true, true), Some(2));
    }

    #[test]
    fn excluded_tab_does_not_steal_the_card_and_manual_selection_is_respected() {
        let mut selected = Selection::default();
        let system = Track { playing: true, ..paused_track() };
        let tab = Some(Track { sources: 0, source: None, app: "video".into(), revision: u64::MAX, ..system.clone() });
        let quiet = ["video".to_string()];
        assert_eq!(selected.displayed(Some(system.clone()), &None, None, &quiet), Some(system.clone()));
        assert_eq!(selected.displayed(Some(system.clone()), &tab, None, &quiet), Some(system.clone()));
        assert_eq!(selected.displayed(Some(system.clone()), &tab, Some(Choice::Browser), &quiet), tab);
        assert_eq!(selected.displayed(Some(system), &tab, None, &quiet), tab);
    }

    #[test]
    fn switching_to_chrome_waits_for_metadata_without_closing_the_player() {
        let last = Some(paused_track());
        let tab = Some(Track { sources: 0, source: None, app: "Yandex".into(), revision: u64::MAX, ..paused_track() });
        let mut selected = Selection { checking_chrome: true, ..Default::default() };
        for choice in [Some(Choice::System(7)), None] {
            let now = selected.displayed(None, &tab, choice, &[]);
            assert_eq!(now, None);
            assert!(!selected.publish(&now, &last, true));
        }
        selected.checking_chrome = false;
        let chrome = Some(Track { revision: 7, app: "Chrome".into(), ..paused_track() });
        let now = selected.displayed(chrome.clone(), &tab, None, &[]);
        assert_eq!(now, chrome);
        assert!(selected.publish(&now, &last, false));
        assert!(selected.publish(&None, &now, false), "closing the last source still closes the player");
    }

    #[test]
    fn chrome_poll_keeps_commands_for_the_current_video() {
        let track = Track { browser_window: Some(123), can_next: true, can_prev: true, ..paused_track() };
        let mut held = ChromeCommands::default();
        let deadline = Instant::now() + Duration::from_millis(700);
        let select = Cmd::BrowserSelect { revision: 2, window: 123, deadline };
        for c in [Cmd::Toggle(2), Cmd::Next(2), Cmd::Prev(2), select] {
            held.defer(&track, c, deadline);
        }
        assert_eq!(held.waiting.len(), 4);
        let actions: Vec<_> = held.finish(Some(&track), true, true, Instant::now).collect();
        assert_eq!(actions, [Control::Press(Button::Play), Control::Press(Button::Next), Control::Press(Button::Previous), Control::Select(123, deadline)]);
        assert_eq!(held.finish(Some(&track), true, true, Instant::now).count(), 0);
    }

    #[test]
    fn cancelled_chrome_commands_do_not_replay() {
        let track = Track { browser_window: Some(123), ..paused_track() };
        let next = Track { revision: 3, ..track.clone() };
        let mut held = ChromeCommands::default();
        let now = Instant::now();
        let deadline = now + Duration::from_millis(700);
        for (target, at) in [(None, now), (Some(&next), now), (Some(&track), deadline)] {
            held.defer(&track, Cmd::Toggle(2), deadline);
            assert_eq!(held.finish(target, true, true, || at).count(), 0);
            assert_eq!(held.finish(Some(&track), true, true, || now).count(), 0);
        }
        held.defer(&track, Cmd::Toggle(2), deadline);
        held.defer(&track, Cmd::Toggle(2), deadline);
        held.defer(&track, Cmd::BrowserSelect { revision: 2, window: 123, deadline: now }, deadline);
        assert_eq!(held.finish(Some(&track), true, true, || now).collect::<Vec<_>>(), [Control::Press(Button::Pause)]);
    }

    #[test]
    fn chrome_poll_releases_only_verified_commands_including_native_seeks() {
        let now = Instant::now();
        let deadline = now + Duration::from_millis(700);
        for window in [None, Some(123)] {
            let track = Track { browser_window: window, ..paused_track() };
            let mut commands = ChromeCommands::default();
            let seek = |position| Cmd::Seek { revision: track.revision, position };
            for (confirmed, verified) in [(true, true), (false, true), (true, false), (false, false)] {
                commands.defer(&track, seek(41.), deadline);
                commands.defer(&track, Cmd::Toggle(track.revision), deadline);
                commands.defer(&track, seek(51.), deadline);
                let pending = !commands.waiting.is_empty();
                let actions: Vec<_> = commands.finish(Some(&track), confirmed, verified, || now).collect();
                if confirmed && verified {
                    assert_eq!(actions, [Control::Press(Button::Play), Control::Seek(51.)]);
                } else {
                    assert!(actions.is_empty());
                    let card = Some(track.clone());
                    assert!(Selection::default().publish(&card, &card, commands.redraw(false, false, pending)));
                }
                assert_eq!(commands.finish(Some(&track), true, true, || now).count(), 0);
            }
            let replacement = Track { revision: track.revision + 1, ..track.clone() };
            let disabled = Track { can_seek: false, ..track.clone() };
            for (target, at) in [(None, now), (Some(&replacement), now), (Some(&disabled), now), (Some(&track), deadline)] {
                commands.defer(&track, seek(51.), deadline);
                assert_eq!(commands.finish(target, true, true, || at).count(), 0);
                assert_eq!(commands.finish(Some(&track), true, true, || now).count(), 0);
            }
        }
    }

    #[test]
    fn a_skip_or_slow_seek_invalidates_subsequent_commands_in_the_poll() {
        let track = Track { can_next: true, can_prev: true, ..paused_track() };
        let seek = Cmd::Seek { revision: track.revision, position: 51. };
        let start = Instant::now();
        let deadline = start + Duration::from_millis(700);
        let mut commands = ChromeCommands::default();
        for skip in [Cmd::Next(track.revision), Cmd::Prev(track.revision)] {
            for pair in [[skip, seek], [seek, skip]] {
                let clock = std::cell::Cell::new(start);
                for cmd in pair {
                    commands.defer(&track, cmd, deadline);
                }
                let mut sent = vec![];
                let actions = commands.finish(Some(&track), true, true, || clock.get());
                dispatch(actions, |request| {
                    sent.push(request);
                    if matches!(request, Control::Seek(_)) {
                        clock.set(deadline);
                    }
                    true
                });
                assert_eq!(sent, [control(&track, pair[0]).unwrap()]);
                assert!(commands.waiting.is_empty());
            }
        }
    }

    #[test]
    fn a_preview_skip_cancels_only_commands_for_the_same_player() {
        let track = paused_track();
        let deadline = Instant::now() + Duration::from_millis(700);
        for (picked, success) in [(1, true), (2, true), (1, false)] {
            let mut held = ChromeCommands::default();
            held.defer(&track, Cmd::Seek { revision: track.revision, position: 51. }, deadline);
            for (key, button) in [(1, Button::Next), (1, Button::Pause), (2, Button::Pause)] {
                held.previews.push(PreviewPress { key, button, target: PreviewTarget::Video(key), until: deadline });
            }
            let mut sent = vec![];
            let skipped = held.finish_previews(Some(picked), |press| {
                sent.push(press.key);
                success
            });
            assert_eq!(sent, if success { vec![1, 2] } else { vec![1, 1, 2] });
            let actions = held.finish((!skipped).then_some(&track), true, true, Instant::now);
            assert_eq!(actions.count(), usize::from(picked != 1 || !success));
        }
    }

    #[test]
    fn chrome_preview_press_stays_with_its_session_and_video() {
        let now = Instant::now();
        let press = PreviewPress { key: 12, target: PreviewTarget::Video(6), button: Button::Pause, until: now + Duration::from_millis(700) };
        assert!(press.matches(12, preview_target(Some(6), None), now));
        assert!(!press.matches(13, preview_target(Some(6), None), now));
        assert!(!press.matches(12, preview_target(Some(7), None), now));
        assert!(!press.matches(12, None, now));
        assert!(!press.matches(12, preview_target(Some(6), None), press.until));
        let mut song = paused_track();
        let native = PreviewPress { target: preview_target(None, Some(&song)).unwrap(), ..press };
        assert!(native.matches(12, preview_target(None, Some(&song)), now));
        assert!(!native.matches(12, preview_target(None, None), now));
        song.revision += 1;
        assert!(!native.matches(12, preview_target(None, Some(&song)), now));
    }

    #[test]
    fn chrome_reconciles_rejected_commands_immediately_and_sent_commands_after_refresh() {
        let mut commands = ChromeCommands::default();
        let unchanged = Some(paused_track());
        let mut publishes = |sent, checking, reconcile| Selection::default().publish(&unchanged, &unchanged, commands.redraw(sent, checking, reconcile));
        assert!(publishes(false, false, true), "refused");
        assert!(!publishes(true, false, true), "sample before a successful seek or toggle");
        assert!(!publishes(false, false, false), "unrelated event before refresh");
        assert!(!publishes(false, true, true), "refresh started another scan");
        assert!(publishes(false, false, false), "new sample");
        assert!(!publishes(false, false, false), "no duplicate");
    }

    #[test]
    fn stale_transport_and_lyrics_actions_cannot_operate_a_replacement() {
        let t = Track { can_prev: true, can_next: true, ..paused_track() };
        let replaced = Track { revision: t.revision + 1, ..t.clone() };
        let tab = Track { sources: 0, ..t.clone() };
        for (cmd, button) in [(Cmd::Prev(2), Button::Previous), (Cmd::Next(2), Button::Next), (Cmd::Toggle(2), Button::Play)] {
            assert_eq!(transport_button(&t, cmd), Some(button));
            assert_eq!(transport_button(&replaced, cmd), None);
            assert_eq!(transport_button(&tab, cmd), None);
        }
        let old_line = Cmd::Seek { revision: t.revision, position: 14. };
        assert_eq!(seek_target(old_line, replaced.revision, true), None);
        assert_eq!(seek_target(old_line, t.revision, false), None);
        assert_eq!(seek_target(old_line, t.revision, true), Some(14.));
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
            source: Some(0),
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
        assert_eq!(selection.displayed(Some(main.clone()), &shown, None, &[]), shown);
        main.playing = true;
        assert_eq!(selection.displayed(Some(main.clone()), &shown, None, &[]), Some(main.clone()));
        let next_tab = Some(Track { revision: 100, ..tab });
        assert_eq!(selection.displayed(Some(main.clone()), &next_tab, None, &[]), next_tab);
        assert_eq!(selection.displayed(Some(main.clone()), &next_tab, None, &[]), next_tab);
        let seek = Cmd::Seek { revision: main.revision, position: 42. };
        assert_eq!(seek_target(seek, main.revision, true), Some(42.));
        assert_eq!(seek_target(seek, main.revision + 1, true), None);
        assert_eq!(seek_target(seek, main.revision, false), None);
    }

    #[test]
    fn same_chrome_session_only_reclaims_selection_on_a_new_start() {
        let mut selection = Selection::default();
        let mut running = Running { active: vec![1], recent: None };
        let mut chrome = Track { playing: true, ..paused_track() };
        let browser = Some(Track { app: "browser.exe".into(), sources: 0, revision: 91, ..chrome.clone() });
        selection.displayed(Some(chrome.clone()), &browser, Some(Choice::Browser), &[]);
        chrome.title = "Updated stream title".into();
        chrome.revision += 1;
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, None, &[]), browser);
        selection.handoff(1, Some(1), &mut running, &[1]);
        assert_eq!(update_running(vec![1], &mut running, None, &[1], false), None);
        chrome.browser_window = Some(123);
        chrome.revision += 1;
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, None, &[]), browser);
        selection.handoff(1, Some(1), &mut running, &[]);
        assert_eq!(update_running(vec![1], &mut running, None, &[], false), Some(1));
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, None, &[]), Some(chrome));
        assert_eq!(update_running(vec![1], &mut running, None, &[], false), None);
    }

    #[test]
    fn chrome_window_buttons_wait_for_confirmation_even_without_binding() {
        assert!(!preview_allowed("Chrome", true, true));
        assert!(!preview_allowed("Chrome", false, false));
        assert!(preview_allowed("Chrome", false, true));
        assert!(preview_allowed("Spotify", true, true));
    }

    #[test]
    fn manual_selection_survives_delayed_confirmation_after_pause() {
        let mut selection = Selection::default();
        let mut chrome = paused_track();
        let browser = Some(Track { app: "browser.exe".into(), sources: 0, revision: 91, ..chrome.clone() });
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, Some(Choice::Browser), &[]), browser);
        chrome.playing = true;
        let mut pending = vec![1, 2];
        selection.preserve_choice(Some(Choice::System(2)), Some(2), &mut pending, |key| key == 1);
        assert_eq!(pending, [1]);
        let priority = selection.preserve_choice(None, Some(1), &mut pending, |_| false);
        assert!(pending.is_empty());
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, priority, &[]), browser);
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, None, &[]), browser);
        chrome.playing = false;
        selection.displayed(Some(chrome.clone()), &browser, None, &[]);
        chrome.playing = true;
        assert_eq!(selection.displayed(Some(chrome.clone()), &browser, None, &[]), Some(chrome));
    }

    #[test]
    fn released_video_waits_for_new_text_and_drops_its_late_cover() {
        let mut track = paused_track();
        let old = Arc::new(Pixels { w: 1, h: 1, bgra: vec![1; 4] });
        track.cover = Some(old.clone());
        let mut video = ReleasedVideo { title: track.title.clone(), reported: String::new(), cover: None };
        video.observe("Preview", &track.cover, true);
        video.observe("Stream", &None, false);
        let mut released = Some(video);
        track.duration += 100.;
        assert!(!native_ready(&mut released, &mut track));
        track.title = "Preview".into();
        assert!(!native_ready(&mut released, &mut track));
        track.title = "Stream".into();
        assert!(native_ready(&mut released, &mut track));
        assert!(track.cover.is_none());
        track.cover = Some(old);
        assert!(native_ready(&mut released, &mut track));
        assert!(track.cover.is_none());
        let avatar = Arc::new(Pixels { w: 1, h: 1, bgra: vec![2; 4] });
        track.cover = Some(avatar.clone());
        assert!(native_ready(&mut released, &mut track));
        assert!(released.is_none() && track.cover == Some(avatar));
    }

    #[test]
    fn shared_artwork_survives_title_and_artist_changes() {
        let art = Arc::new(Pixels { w: 1, h: 1, bgra: vec![1; 4] });
        let mut song = ("Stream".to_string(), "Channel".to_string(), Some(art.clone()));
        for (title, artist) in [("New title", "Channel"), ("Track 1", "Artist"), ("Track 2", "Guest")] {
            update_song(&mut song, title.into(), artist.into(), Some((*art).clone()));
            assert_eq!((song.0.as_str(), song.1.as_str()), (title, artist));
            assert!(Arc::ptr_eq(song.2.as_ref().unwrap(), &art));
        }
        update_song(&mut song, "Next".into(), "Other".into(), None);
        assert!(song.2.is_none());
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
                let published = selection.displayed(Some(track), &selected, None, &[]).unwrap();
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
        let mut show = |system: Track, tab: Track| selected.displayed(Some(system), &Some(tab), None, &[]).unwrap();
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
        selection.displayed(Some(chrome.clone()), &None, None, &[]);
        assert_eq!(selection.displayed(Some(chrome.clone()), &tab, None, &[]), tab);
        for window in [Some(123), None] {
            chrome.revision += 1;
            chrome.browser_window = window;
            assert_eq!(selection.displayed(Some(chrome.clone()), &tab, None, &[]), tab);
        }
        chrome.playing = false;
        assert_eq!(selection.displayed(Some(chrome.clone()), &tab, None, &[]), tab);
        chrome.playing = true;
        assert_eq!(selection.displayed(Some(chrome.clone()), &tab, None, &[]), Some(chrome));
    }

    #[test]
    fn a_continuing_stream_does_not_reclaim_the_card() {
        let mut selected = Selection::default();
        let chrome = Track { playing: true, ..paused_track() };
        let tab = Track { revision: u64::MAX, sources: 0, ..chrome.clone() };
        assert_eq!(selected.displayed(Some(chrome.clone()), &None, None, &[]), Some(chrome.clone()));
        assert_eq!(selected.displayed(Some(chrome.clone()), &Some(tab.clone()), None, &[]), Some(tab.clone()));
        let paused = Track { playing: false, ..tab };
        assert_eq!(selected.displayed(Some(chrome.clone()), &Some(paused.clone()), None, &[]), Some(paused.clone()));
        assert_eq!(selected.displayed(Some(chrome.clone()), &Some(paused), Some(Choice::System(1)), &[]), Some(chrome.clone()));
        assert_eq!(selected.displayed(Some(chrome.clone()), &None, None, &[]), Some(chrome));
    }

    #[test]
    fn the_offset_belongs_to_the_current_timeline() {
        let first = Timeline::new(300_000_000);
        assert_eq!(first.seconds(1_500_000_000, 0.0), 120.0);
        assert_eq!(first.seconds(450_000_000, 0.0), 15.0);
        assert_eq!(first.seconds(450_000_000, 1.5), 16.5);
        assert_eq!(first.seconds(200_000_000, 0.0), 0.0);
        assert_eq!(first.ticks(20.0), 500_000_000);
        for start in [0, -100_000_000] {
            let next = Timeline::new(start);
            assert_eq!(next.seconds(450_000_000, 0.0), 45.0);
            assert_eq!(next.ticks(20.0), 200_000_000);
        }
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
    #[test]
    fn a_quiet_player_leaves_the_place_to_another() {
        let player = |app: &str, playing| Player { key: 0, app: app.into(), playing, can_play_pause: true, can_prev: true, can_next: true };
        let quiet = ["video".to_string()];
        let both = [player("video", true), player("songs", true)];
        assert_eq!(follow("video", "", &both, &[]), "video");
        assert_eq!(follow("video", "", &both, &quiet), "songs");
        assert_eq!(follow("songs", "", &both, &quiet), "songs");
        // Paused, it stays until something else plays.
        let paused = [player("video", true), player("songs", false), player("radio", false)];
        assert_eq!(follow("video", "songs", &paused, &quiet), "songs");
        assert_eq!(follow("video", "", &paused, &quiet), "video");
    }
    #[test]
    fn a_player_is_found_by_its_name_only_if_that_is_its_own() {
        let name = |s: &(i32, &str)| s.1.to_string();
        let all = [(1, "browser"), (2, "browser"), (3, "songs")];
        assert_eq!(place(&all, &(2, "browser"), "browser", name), Some(1));
        assert_eq!(place(&all, &(7, "songs"), "songs", name), Some(2));
        assert_eq!(place(&all, &(7, "browser"), "browser", name), None);
        assert_eq!(place(&all, &(7, "radio"), "radio", name), None);
    }
    #[test]
    fn news_come_together_and_wishes_at_once() {
        let (tx, rx) = channel();
        [Cmd::Players, Cmd::Changed, Cmd::Song, Cmd::Changed].iter().for_each(|c| tx.send(*c).unwrap());
        assert_eq!(gather(Cmd::Changed, &rx), (News { players: true, song: true, sessions: false }, None));
        [Cmd::Toggle(2), Cmd::Changed].iter().for_each(|c| tx.send(*c).unwrap());
        assert_eq!(gather(Cmd::Sessions, &rx), (News { sessions: true, ..Default::default() }, Some(Cmd::Toggle(2))));
        assert_eq!(rx.try_recv(), Ok(Cmd::Changed), "what came later is still there");
    }
}
