//! Read Yandex's existing player controls without activating a tab or opening a popup.
use super::*;
use crate::media::{Cmd, Track};
use std::sync::mpsc::RecvTimeoutError;
use std::time::Duration;

// The browser removes background pages from the window's UIA tree. An existing
// reference to the play button still invokes the original YouTube player.
struct Background {
    document: IUIAutomationElement,
    button: IUIAutomationElement,
}

fn matches_background(id: &str, url: &str, tab: &str, document: &str) -> bool {
    video_id(url) == Some(id) && video_title(tab) == video_title(document)
}

impl Background {
    fn player(&self, tab: &Tab, id: &str, heard: bool) -> Option<Player> {
        unsafe {
            let url = self.document.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId).ok()?.CurrentValue().ok()?;
            if !matches_background(id, &url.to_string(), &tab.name, &self.document.CurrentName().ok()?.to_string()) || self.button.CurrentClassName().ok()? != "ytp-play-button ytp-button" {
                return None;
            }
        }
        // Hidden documents expose stale play state.
        Some(Player { playing: heard, artist: None, id: None, toggle: Some(invoke_pattern(&self.button)?), background: None })
    }
}

struct Player {
    playing: bool,
    artist: Option<String>,
    id: Option<String>,
    toggle: Option<IUIAutomationInvokePattern>,
    background: Option<Background>,
}

fn invoke_pattern(button: &IUIAutomationElement) -> Option<IUIAutomationInvokePattern> {
    unsafe {
        if !button.CurrentIsEnabled().ok()?.as_bool() {
            return None;
        }
        button.GetCurrentPatternAs(UIA_InvokePatternId).ok()
    }
}

pub(super) fn selected(tab: &Tab) -> Result<bool> {
    unsafe { Ok(tab.element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId)?.CurrentIsSelected()?.as_bool()) }
}

fn youtube_url(url: &str) -> bool {
    ["https://www.youtube.com/watch?", "https://youtube.com/watch?"].iter().any(|prefix| url.starts_with(prefix))
}

pub(super) fn video_id(url: &str) -> Option<&str> {
    if !youtube_url(url) {
        return None;
    }
    let id = url.split('#').next()?.split_once('?')?.1.split('&').find_map(|pair| pair.strip_prefix("v="))?;
    (id.len() == 11 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')).then_some(id)
}

pub(super) fn playing_mode(class: &str) -> Option<bool> {
    let has = |token| class.split_ascii_whitespace().any(|s| s == token);
    (has("html5-video-player") && !has("ad-showing") && !has("ended-mode") && has("playing-mode") != has("paused-mode")).then(|| has("playing-mode"))
}

pub(super) fn youtube_state(ui: &IUIAutomation, bar: &IUIAutomationElement) -> Result<Option<(IUIAutomationElement, bool)>> {
    unsafe {
        let group = ui.ControlViewWalker()?.GetParentElement(bar)?;
        let class = group.CurrentClassName()?.to_string();
        Ok(playing_mode(&class).map(|playing| (group, playing)))
    }
}

pub(super) fn youtube_artist(ui: &IUIAutomation, document: &IUIAutomationElement) -> Result<IUIAutomationElement> {
    by_class(ui, document, "yt-simple-endpoint style-scope ytd-video-owner-renderer")
}

fn youtube(ui: &IUIAutomation, tab: &Tab) -> Result<Option<Player>> {
    unsafe {
        let root = ui.ElementFromHandle(util::hwnd(tab.window))?;
        let condition = ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &UIA_DocumentControlTypeId.0.into())?;
        let document = root.FindFirst(TreeScope_Descendants, &condition)?;
        let url = document.GetCurrentPatternAs::<IUIAutomationValuePattern>(UIA_ValuePatternId)?.CurrentValue()?.to_string();
        if !youtube_url(&url) || video_title(&document.CurrentName()?.to_string()) != video_title(&tab.name) {
            return Ok(None);
        }
        let bar = by_class(ui, &document, "ytp-progress-bar")?;
        let Some((group, playing)) = youtube_state(ui, &bar)? else { return Ok(None) };
        let artist = youtube_artist(ui, &document).and_then(|e| e.CurrentName()).ok().map(|s| s.to_string()).filter(|s| !s.is_empty());
        let background = by_class(ui, &group, "ytp-play-button ytp-button").ok().map(|button| Background { document, button });
        let toggle = background.as_ref().and_then(|b| invoke_pattern(&b.button));
        Ok(Some(Player { playing, artist, toggle, id: video_id(&url).map(str::to_owned), background }))
    }
}

fn floating(ui: &IUIAutomation, tab: &Tab, windows: &[isize]) -> Result<Option<Player>> {
    unsafe {
        let mut matching = windows.iter().copied().filter(|&h| h != tab.window && wins::pid(util::hwnd(h)) == wins::pid(util::hwnd(tab.window)) && wins::title(h) == tab.name);
        let Some(h) = matching.next() else { return Ok(None) };
        if matching.next().is_some() {
            return Ok(None);
        }
        let root = ui.ElementFromHandle(util::hwnd(h))?;
        let button = by_class(ui, &root, "oow-control-button")?;
        let playing = match button.CurrentName()?.to_string().as_str() {
            "Пауза" | "Pause" => true,
            "Пуск" | "Play" => false,
            _ => return Ok(None),
        };
        Ok(Some(Player { playing, artist: None, id: None, toggle: invoke_pattern(&button), background: None }))
    }
}

fn player(ui: &IUIAutomation, tab: &Tab, windows: &[isize]) -> Option<Player> {
    if !tab.name.ends_with(" - YouTube") {
        return None;
    }
    if selected(tab).ok()? {
        youtube(ui, tab).ok()?
    } else {
        floating(ui, tab, windows).ok()?
    }
}

fn same_tab(ui: &IUIAutomation, a: &Tab, b: &Tab) -> bool {
    a.window == b.window && video_title(&a.name) == video_title(&b.name) && unsafe { ui.CompareElements(&a.element, &b.element).is_ok_and(|v| v.as_bool()) }
}

fn paused_snapshot(previous: &Track) -> Track {
    Track { playing: false, can_toggle: false, ..previous.clone() }
}

struct Monitor {
    ui: IUIAutomation,
    tab: Option<Tab>,
    last: Option<Track>,
    revision: u64,
    video: Option<String>,
    background: Option<Background>,
}

fn may_toggle(cmd: Cmd, revision: u64, playing: bool) -> bool {
    matches!(cmd,Cmd::BrowserToggle{revision:id,playing:expected} if id==revision && expected==playing)
}

impl Monitor {
    fn sample(&mut self, exe: &str, windows: &[isize], active: bool, cmd: Cmd) -> Option<Track> {
        let candidate = if active || self.tab.is_some() { yandex_tab(&self.ui, windows).ok()? } else { Candidate::Missing };
        let audible = matches!(candidate, Candidate::Audible(_));
        let next = match candidate {
            Candidate::Selected(tab) if self.background.is_some() && self.tab.as_ref().is_some_and(|old| !same_tab(&self.ui, old, &tab)) => {
                // A different selected but paused page must not displace our hidden tab.
                (active && youtube(&self.ui, &tab).ok().flatten().is_some_and(|p| p.playing)).then_some(tab)
            }
            Candidate::Audible(tab) | Candidate::Selected(tab) => Some(tab),
            Candidate::Missing => None,
            Candidate::Ambiguous => return None,
        };
        let tab = next.as_ref().or(self.tab.as_ref())?;
        let title = video_title(&tab.name);
        if title.is_empty() || !windows.contains(&tab.window) {
            return None;
        }
        if video_title(&unsafe { tab.element.CurrentName().ok()? }.to_string()) != title {
            return None;
        }
        let minimized = unsafe { IsIconic(util::hwnd(tab.window)).as_bool() };
        // Minimizing removes the strip from the window's UIA tree. The saved tab
        // still exposes its own sound indicator, even when it is selected.
        let heard = active && (audible || (minimized && by_class(&self.ui, &tab.element, SOUND_INDICATOR).is_ok()));
        let mut details = if minimized { None } else { player(&self.ui, tab, windows) };
        if details.is_none() && self.tab.as_ref().is_some_and(|old| same_tab(&self.ui, old, tab)) && (minimized || selected(tab).is_ok_and(|is_selected| !is_selected)) {
            if let (Some(saved), Some(id)) = (&self.background, &self.video) {
                details = saved.player(tab, id, heard);
            }
        }
        let background = details.as_mut().and_then(|d| d.background.take());
        let id = details.as_ref().and_then(|d| d.id.as_ref());
        let same = self.tab.as_ref().is_some_and(|old| same_tab(&self.ui, old, tab) || (old.window == tab.window && video_title(&old.name) == title && id.is_some() && self.video.as_ref() == id))
            && !matches!((&self.video,id),(Some(old),Some(new)) if old!=new);
        if !heard {
            // The sound indicator and audio stream can disappear before the DOM changes state.
            // Never substitute an unrelated paused page or another player's controls.
            if !same && !(active && details.as_ref().is_some_and(|d| d.playing)) {
                return None;
            }
            if details.is_none() || (!active && details.as_ref().is_some_and(|d| d.playing)) {
                return self.last.as_ref().map(paused_snapshot);
            }
        }
        if !same {
            self.revision -= 1;
            self.video = None;
            self.background = None;
        }
        if background.is_some() {
            self.background = background;
        }
        let title = title.to_owned();
        let browser_window = Some(tab.window);
        if next.is_some() {
            self.tab = next;
        }
        let playing = details.as_ref().is_none_or(|p| p.playing);
        let toggle = details.as_ref().and_then(|d| d.toggle.as_ref());
        if let Some(button) = toggle.filter(|_| may_toggle(cmd, self.revision, playing)) {
            unsafe {
                let _ = button.Invoke();
            }
        }
        let previous = self.last.as_ref().filter(|t| t.revision == self.revision);
        let artist = details.as_ref().and_then(|d| d.artist.clone()).or_else(|| previous.map(|t| t.artist.clone())).unwrap_or_else(|| "Яндекс Браузер".into());
        let mut cover = previous.and_then(|t| t.cover.clone());
        if let Some(key) = id.filter(|key| self.video.as_ref() != Some(*key)) {
            self.video = Some(key.clone());
            cover = thumbnail::cached(key).map(std::sync::Arc::new);
        }
        Some(Track {
            revision: self.revision,
            app: exe.to_owned(),
            title,
            artist,
            cover,
            playing,
            position: 0.,
            duration: 0.,
            at: previous.map_or_else(Instant::now, |t| t.at),
            can_next: false,
            can_prev: false,
            can_seek: false,
            can_toggle: toggle.is_some(),
            source: None,
            sources: 0,
            browser_window,
        })
    }
}

fn interval(attempt: usize) -> Duration {
    Duration::from_millis([80, 150, 300, 500, 900].get(attempt).copied().unwrap_or(1500))
}

fn playback_automation() -> Result<IUIAutomation> {
    unsafe {
        let ui: IUIAutomation2 = CoCreateInstance(&CUIAutomation8, None, CLSCTX_INPROC_SERVER)?;
        // Invoking a player button must not activate the browser and dismiss the media card.
        ui.SetAutoSetFocus(false)?;
        ui.cast()
    }
}

pub(crate) fn watch_browser(wake: Sender<Cmd>) -> (Receiver<Option<Track>>, Sender<Cmd>) {
    let (tx, rx) = channel();
    let (commands, events) = channel();
    let notify = commands.clone();
    util::thread("Yandex playback", move || {
        let Ok(mut ears) = crate::audio::Ears::new(move || {
            let _ = notify.send(Cmd::Browser);
        }) else {
            return;
        };
        let Ok(ui) = playback_automation() else { return };
        let mut monitor = Monitor { ui, tab: None, last: None, revision: u64::MAX, video: None, background: None };
        let windows = wins::Lister::default();
        let mut cmd = Cmd::Browser;
        let mut output = None;
        let mut attempt = 0;
        loop {
            if let Cmd::BrowserSelect { revision, window, deadline } = cmd {
                // The original UIA tab stays accessible when the sound marker disappears.
                if let Some(tab) = monitor.tab.as_ref().filter(|tab| tab.window == window && revision == monitor.revision) {
                    if monitor.last.as_ref().is_some_and(|t| crate::media::browser_command(t, cmd)) && wait_for_window(window, wins::foreground(), deadline) {
                        select_tab(tab, deadline, |name| video_title(name) == video_title(&tab.name));
                    }
                }
                cmd = Cmd::Refresh;
            }
            if cmd == Cmd::Browser {
                output = ears.output().into_iter().find(|exe| yandex(exe));
                attempt = 0;
            } else if matches!(cmd, Cmd::BrowserToggle { .. }) {
                attempt = 0;
            }
            let app = output.clone().or_else(|| monitor.last.as_ref().map(|t| t.app.clone()));
            let next = app.and_then(|exe| {
                let Some(list) = windows.list(false) else {
                    return monitor.last.clone().map(|t| Track { can_toggle: false, ..t });
                };
                let handles: Vec<_> = list.iter().filter(|(w, _)| w.exe.eq_ignore_ascii_case(&exe)).map(|(w, _)| w.hwnd).collect();
                let sampled = monitor.sample(&exe, &handles, output.is_some(), cmd);
                // Losing the audio indicator, the selected tab or a UIA element does not
                // mean another player started. Keep the last card without stale controls.
                sampled.or_else(|| {
                    let tab = monitor.tab.as_ref()?;
                    if !wins::exists(tab.window) || (!handles.contains(&tab.window) && !util::process_path(wins::pid(util::hwnd(tab.window))).is_some_and(|path| path.eq_ignore_ascii_case(&exe))) {
                        return None;
                    }
                    monitor.last.as_ref().map(paused_snapshot)
                })
            });
            if next.is_none() {
                monitor.tab = None;
                monitor.video = None;
                monitor.background = None;
            }
            if next != monitor.last {
                monitor.last = next.clone();
                if tx.send(next).is_err() || wake.send(Cmd::Browser).is_err() {
                    return;
                }
            }
            if output.is_none() && monitor.last.is_none() {
                let Ok(event) = events.recv() else { return };
                cmd = event;
            } else {
                cmd = match events.recv_timeout(interval(attempt)) {
                    Ok(event) => event,
                    Err(RecvTimeoutError::Timeout) => {
                        attempt = attempt.saturating_add(1);
                        Cmd::Refresh
                    }
                    Err(RecvTimeoutError::Disconnected) => return,
                };
            }
        }
    });
    (rx, commands)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn ignore_ads_and_transition_states() {
        assert_eq!(playing_mode("html5-video-player ad-showing playing-mode"), None);
        assert_eq!(playing_mode("html5-video-player paused-mode playing-mode"), None);
        assert_eq!(playing_mode("html5-video-player paused-mode"), Some(false));
        assert_eq!(playing_mode("html5-video-player playing-mode"), Some(true));
    }

    #[test]
    fn playback_does_not_request_keyboard_focus() {
        unsafe {
            CoInitializeEx(None, COINIT_MULTITHREADED).ok().unwrap();
            let ui = playback_automation().unwrap();
            assert!(!ui.cast::<IUIAutomation2>().unwrap().AutoSetFocus().unwrap().as_bool());
            drop(ui);
            CoUninitialize();
        }
    }

    #[test]
    fn only_toggle_the_displayed_video_in_its_original_state() {
        let pause = Cmd::BrowserToggle { revision: 10, playing: true };
        assert!(may_toggle(pause, 10, true));
        assert!(!may_toggle(pause, 11, true));
        assert!(!may_toggle(pause, 10, false));
        assert!(!may_toggle(Cmd::Toggle(10), 10, true));
    }

    #[test]
    fn background_button_must_still_belong_to_the_same_video() {
        let url = "https://www.youtube.com/watch?v=abc_123-DEF";
        let tab = "(1) Title - YouTube";
        assert!(matches_background("abc_123-DEF", url, tab, "Title - YouTube"));
        assert!(!matches_background("abc_123-XYZ", url, tab, "Title - YouTube"));
        assert!(!matches_background("abc_123-DEF", url, tab, "Other - YouTube"));
        assert!(!matches_background("abc_123-DEF", "https://example.com/watch?v=abc_123-DEF", tab, tab));
    }

    #[test]
    fn only_extract_ids_from_video_parameters() {
        assert_eq!(video_id("https://www.youtube.com/watch?list=l&v=abc_123-DEF&t=2"), Some("abc_123-DEF"));
        assert_eq!(video_id("https://example.com/watch?v=abc_123-DEF"), None);
        assert_eq!(video_id("https://youtube.com/watch?v=abc/123-DEF"), None);
        assert_eq!(video_id("https://youtube.com/watch?v=short"), None);
    }

    #[test]
    fn only_youtube_watch_pages() {
        assert!(youtube_url("https://www.youtube.com/watch?v=test"));
        assert!(!youtube_url("https://www.youtube.com.example/watch?v=test"));
        assert!(!youtube_url("https://example.com/?https://www.youtube.com/watch?v=test"));
    }
}
