//! Navigation from the expanded media card.
use crate::app::{App, Tick};
use crate::state::State;
use smooth_core::tasks::media_owner;
use smooth_platform::wins::Win;
use smooth_platform::{keys, tabs, tray, util, wins};
use std::sync::mpsc::{Receiver, TryRecvError};
use std::time::{Duration, Instant};
use windows::Win32::Foundation::RECT;

pub enum Pending {
    Browser(Browser),
    Spotify(Restore),
}

pub struct Browser {
    revision: u64,
    foreground: isize,
    windows: Vec<(isize, u32)>,
    result: Receiver<tabs::Match>,
    deadline: Instant,
}
impl Browser {
    fn unchanged(&self, windows: &[&Win]) -> bool {
        windows.len() == self.windows.len() && windows.iter().all(|w| self.windows.contains(&(w.hwnd, w.pid)))
    }
}

pub struct Restore {
    revision: u64,
    window: isize,
    pid: u32,
    foreground: isize,
    deadline: Instant,
}

impl Restore {
    fn valid(&self, revision: Option<u64>, pid: u32, front: isize, now: Instant) -> bool {
        revision == Some(self.revision) && pid == self.pid && now < self.deadline && (front == 0 || front == self.foreground || front == self.window)
    }
}

fn tray_source(track: &smooth_platform::media::Track, revision: u64, choices: &[&Win]) -> bool {
    track.revision == revision && track.browser_window.is_none() && choices.is_empty() && wins::spotify_session(&track.app)
}

fn target<'a>(choices: &[&'a Win], tab: Option<isize>) -> Option<&'a Win> {
    match (tab, choices) {
        (Some(h), _) => choices.iter().copied().find(|w| w.hwnd == h),
        (None, [w]) => Some(w),
        _ => None,
    }
}

fn program(w: &Win, name: &str) -> bool {
    w.exe.rsplit('\\').next().is_some_and(|file| file.eq_ignore_ascii_case(name))
}

fn candidates<'a>(st: &'a State, app: &str) -> Vec<&'a Win> {
    if tabs::yandex(app) {
        return st.wins.iter().filter(|w| w.exe.eq_ignore_ascii_case(app)).collect();
    }
    let windows = st.wins.iter().filter_map(|w| Some((st.owner.get(&w.hwnd)?.as_str(), w.aumid.as_str(), w.exe.as_str())));
    // Chrome sometimes exposes only its generic media id, even for a profile window.
    let owner = media_owner(app, windows.clone()).or_else(|| if app.eq_ignore_ascii_case("Chrome") { media_owner("chrome.exe", windows) } else { None });
    let Some(owner) = owner else { return vec![] };
    let group = st.wins.iter().filter(|w| st.owner.get(&w.hwnd).is_some_and(|id| id == owner));
    let exact = group.clone().any(|w| w.aumid.eq_ignore_ascii_case(app));
    group.filter(|w| !exact || w.aumid.eq_ignore_ascii_case(app)).collect()
}

fn current(st: &State, revision: u64) -> Vec<&Win> {
    let Some(t) = st.track.as_ref().filter(|t| t.revision == revision) else { return vec![] };
    if let Some(window) = t.browser_window.filter(|_| t.app.eq_ignore_ascii_case("Chrome")) {
        // A confirmed tab already identifies its profile window, even if several
        // Chrome profiles publish the same generic system media ID.
        return st.wins.iter().filter(|w| w.hwnd == window && program(w, "chrome.exe")).collect();
    }
    candidates(st, &t.app)
}

fn spotify(w: &Win, app: &str) -> bool {
    program(w, "Spotify.exe")
        && (app.eq_ignore_ascii_case("Spotify.exe") || app.eq_ignore_ascii_case("Spotify") || app.eq_ignore_ascii_case(&w.exe) || app.to_ascii_lowercase().starts_with("spotifyab.spotifymusic_"))
}

impl App {
    pub fn open_source(&mut self, revision: u64) {
        let foreground = wins::foreground();
        self.source = None;
        if !self.windows() {
            return;
        }
        let choices = current(&self.st, revision);
        let Some(track) = &self.st.track else { return };
        if tray_source(track, revision, &choices) {
            let Some((window, pid)) = wins::hidden_spotify(&track.app) else { return };
            // Showing the HWND directly leaves Spotify's renderer suspended.
            // Let the client restore itself through its own tray icon.
            // A live registration can use a different window of the same process.
            let mut icons = self.st.tray.iter().filter(|i| i.available() && tray::owner_pid(i) == pid);
            let Some(icon) = icons.next().cloned() else { return };
            if icons.next().is_some() || wins::pid(util::hwnd(window)) != pid || wins::visible(window) {
                return;
            }
            let (x, y) = util::cursor();
            if foreground == 0 || wins::foreground() != foreground {
                return;
            }
            self.close(false);
            if wins::foreground() != foreground || wins::pid(util::hwnd(window)) != pid || tray::owner_pid(&icon) != pid || wins::visible(window) {
                return;
            }
            tray::click(&icon, tray::Click::Double, x, y, RECT { left: x, top: y, right: x + 1, bottom: y + 1 });
            self.source = Some(Pending::Spotify(Restore { revision, window, pid, foreground, deadline: Instant::now() + Duration::from_millis(800) }));
            self.after(Tick::Source, 10);
            return;
        }
        let yandex = tabs::yandex(&track.app);
        if track.browser_window.is_none() && !choices.is_empty() && (yandex || choices.iter().all(|w| program(w, "chrome.exe"))) {
            let deadline = Instant::now() + Duration::from_millis(800);
            let handles = choices.iter().map(|w| w.hwnd).collect();
            let result = if yandex { tabs::find_yandex(handles, track.title.clone(), deadline) } else { tabs::find(handles, track.title.clone(), track.playing, deadline) };
            self.source = Some(Pending::Browser(Browser { revision, foreground: wins::foreground(), windows: choices.iter().map(|w| (w.hwnd, w.pid)).collect(), result, deadline }));
            self.after(Tick::Source, 10);
            return;
        }
        self.activate_source(revision, None);
    }

    pub fn finish_source(&mut self) {
        let p = match self.source.take() {
            Some(Pending::Browser(p)) => p,
            Some(Pending::Spotify(p)) => {
                let front = wins::foreground();
                if !p.valid(self.st.track.as_ref().map(|t| t.revision), wins::pid(util::hwnd(p.window)), front, Instant::now()) {
                    return;
                }
                if front == p.window && wins::visible(p.window) {
                    keys::spotify_position(p.window, p.pid);
                } else {
                    self.source = Some(Pending::Spotify(p));
                    self.after(Tick::Source, 10);
                }
                return;
            }
            None => return,
        };
        if wins::foreground() != p.foreground || !self.music_card() {
            return;
        }
        let tab = match p.result.try_recv() {
            Ok(tab) if Instant::now() < p.deadline => Some(tab),
            Err(TryRecvError::Empty) if Instant::now() < p.deadline => {
                self.source = Some(Pending::Browser(p));
                self.after(Tick::Source, 10);
                return;
            }
            _ => None,
        };
        if !self.windows() {
            return;
        }
        let choices = current(&self.st, p.revision);
        if p.unchanged(&choices) {
            self.activate_source(p.revision, tab);
        }
    }

    fn activate_source(&mut self, revision: u64, tab: Option<tabs::Match>) {
        let choices = current(&self.st, revision);
        let saved = self.st.track.as_ref().and_then(|t| t.browser_window);
        let Some(w) = target(&choices, saved.or_else(|| tab.as_ref().map(|t| t.window))) else { return };
        let jump = self.st.track.as_ref().is_some_and(|t| spotify(w, &t.app));
        let (h, pid) = (w.hwnd, w.pid);
        if pid == 0 || wins::pid(util::hwnd(h)) != pid {
            return;
        }
        self.close(false);
        wins::activate(h);
        if saved.is_some() {
            let deadline = Instant::now() + Duration::from_millis(800);
            let _ = self.to.media.send(smooth_platform::media::Cmd::BrowserSelect { revision, window: h, deadline });
        } else if let Some(t) = tab {
            let _ = t.confirm.send(());
        } else if jump {
            keys::spotify_position(h, pid);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use smooth_platform::util::SystemLook;

    #[test]
    fn spotify_restore_cancels_on_stale_target_or_focus_change() {
        let now = Instant::now();
        let p = Restore { revision: 2, window: 3, pid: 4, foreground: 5, deadline: now + Duration::from_millis(800) };
        assert!(p.valid(Some(2), 4, 5, now));
        assert!(p.valid(Some(2), 4, 3, now));
        assert!(!p.valid(Some(1), 4, 3, now));
        assert!(!p.valid(Some(2), 1, 3, now));
        assert!(!p.valid(Some(2), 4, 6, now));
        assert!(!p.valid(Some(2), 4, 3, p.deadline));
    }

    #[test]
    fn one_group_is_not_necessarily_one_window() {
        let mut st = State::new(Default::default(), SystemLook { dark: true, transparency: true, animations: true, h24: true, language: "en", accent: None });
        for (hwnd, id) in [(1, "Chrome.Work"), (2, "Chrome.Home"), (3, "Chrome.Work")] {
            st.wins.push(Win { hwnd, title: String::new(), aumid: id.into(), exe: r"C:\Apps\Chrome.exe".into(), pid: 12, minimized: true, monitor: 1 });
            st.owner.insert(hwnd, id.into());
        }
        assert!(candidates(&st, "Chrome").is_empty());
        let group = candidates(&st, "chrome.work");
        assert_eq!(group.len(), 2);
        assert!(target(&group, None).is_none());
        assert_eq!(target(&group, Some(3)).unwrap().hwnd, 3);
        assert!(target(&group, Some(2)).is_none());
        assert_eq!(candidates(&st, "Chrome.Home")[0].hwnd, 2);
        st.wins.pop();
        assert_eq!(candidates(&st, "Chrome.Work")[0].hwnd, 1);
        st.track = Some(smooth_platform::media::Track {
            revision: 2,
            app: "Chrome.Work".into(),
            title: "Song".into(),
            artist: String::new(),
            cover: None,
            playing: true,
            position: 0.,
            duration: 120.,
            at: std::time::Instant::now(),
            can_next: false,
            can_prev: false,
            can_toggle: true,
            can_seek: false,
            source: Some(0),
            sources: 2,
            browser_window: None,
        });
        assert!(current(&st, 1).is_empty());
        let original = st.track.clone().unwrap();
        st.track = Some(smooth_platform::media::Track { app: "Chrome".into(), browser_window: Some(2), ..original.clone() });
        assert_eq!(current(&st, 2).iter().map(|w| w.hwnd).collect::<Vec<_>>(), [2]);
        assert!(current(&st, 1).is_empty());
        st.track.as_mut().unwrap().browser_window = Some(3);
        assert!(current(&st, 2).is_empty());
        st.track = Some(original);
        let only = current(&st, 2);
        let player = target(&only, None).unwrap();
        assert!(player.minimized);
        assert_eq!(player.hwnd, 1);
        assert!(!spotify(&st.wins[0], "Spotify.exe"));
        st.wins[0].exe = r"C:\Apps\Spotify.exe".into();
        assert!(spotify(&st.wins[0], "Spotify.exe"));
        assert!(!spotify(&st.wins[0], "Chrome"));
        let track = st.track.as_mut().unwrap();
        assert!(!tray_source(track, 2, &[]));
        track.app = "Spotify.exe".into();
        assert!(tray_source(track, 2, &[]));
        assert!(!tray_source(track, 1, &[]));
        assert!(!tray_source(track, 2, &[&st.wins[0]]));
        assert!(!tray_source(track, 2, &[&st.wins[0], &st.wins[1]]));
        track.browser_window = Some(3);
        assert!(!tray_source(track, 2, &[]));
        st.track = None;
        assert!(current(&st, 2).is_empty());
        st.wins.clear();
        assert!(candidates(&st, "Chrome.Work").is_empty());
    }
}
