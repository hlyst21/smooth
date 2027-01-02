//! Chrome can report a recommendation as the active player while the main video
//! remains paused. Keep UI Automation objects on this worker, keyed by session.
use super::*;
use crate::image::Pixels;
use crate::media::{Cmd, Track};
use std::sync::Arc;
use std::time::Duration;

#[derive(Clone)]
struct Video {
    id: String,
    title: String,
    artist: String,
    playing: bool,
    position: f64,
    duration: f64,
    at: Instant,
    cover: Option<Arc<Pixels>>,
}

fn stable_id(before: &str, after: &str) -> Option<String> {
    let id = playback::video_id(before)?;
    (playback::video_id(after) == Some(id)).then(|| id.to_owned())
}

#[derive(Clone)]
struct Page {
    tab: Tab,
    document: IUIAutomationElement,
    controls: Controls,
    video: Video,
}

// Keep element references on the worker. Read their values afresh on every scan.
#[derive(Clone)]
struct Controls {
    bar: IUIAutomationElement,
    heading: IUIAutomationElement,
    artist: Option<IUIAutomationElement>,
}

fn selected_tab(ui: &IUIAutomation, root: &IUIAutomationElement) -> Result<IUIAutomationElement> {
    unsafe {
        let strip = by_class(ui, root, "TabContainer")?;
        let selected = ui.CreatePropertyCondition(UIA_SelectionItemIsSelectedPropertyId, &true.into())?;
        let item = ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &UIA_TabItemControlTypeId.0.into())?;
        strip.FindFirst(TreeScope_Descendants, &ui.CreateAndCondition(&selected, &item)?)
    }
}

fn page(ui: &IUIAutomation, window: isize, previous: &[Saved]) -> Result<Option<Page>> {
    unsafe {
        // Looking up TabContainer twice walks much of the accessibility tree.
        // A saved tab can report its own selection without searching the tree.
        for p in previous.iter().map(|s| &s.page).filter(|p| p.tab.window == window && p.controls.artist.is_some()) {
            if playback::selected(&p.tab).unwrap_or(false) {
                if let Ok(Some(current)) = read_page(ui, p.document.clone(), p.tab.element.clone(), window, Some(p)) {
                    if playback::selected(&p.tab).unwrap_or(false) {
                        return Ok(Some(current));
                    }
                }
            }
        }
        let root = ui.ElementFromHandle(util::hwnd(window))?;
        let element = selected_tab(ui, &root)?;
        let doc = ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &UIA_DocumentControlTypeId.0.into())?;
        let document = root.FindFirst(TreeScope_Descendants, &doc)?;
        let result = read_page(ui, document, element.clone(), window, None)?;
        if !ui.CompareElements(&element, &selected_tab(ui, &root)?)?.as_bool() {
            return Ok(None);
        }
        Ok(result)
    }
}

fn find_controls(ui: &IUIAutomation, document: &IUIAutomationElement) -> Result<Controls> {
    unsafe {
        let movie = ui.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"movie_player".into())?;
        let player = document.FindFirst(TreeScope_Descendants, &movie)?;
        let bar = by_class(ui, &player, "ytp-progress-bar")?;
        // The tab can be named just "YouTube". Read only the main heading.
        let title = ui.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"title".into())?;
        let metadata = ui.CreatePropertyCondition(UIA_ClassNamePropertyId, &"style-scope ytd-watch-metadata".into())?;
        let heading = document.FindFirst(TreeScope_Descendants, &ui.CreateAndCondition(&title, &metadata)?)?;
        let heading = by_class(ui, &heading, "style-scope ytd-watch-metadata")?;
        let artist = playback::youtube_artist(ui, document).ok();
        Ok(Controls { bar, heading, artist })
    }
}

fn sample(ui: &IUIAutomation, c: &Controls, id: &str) -> Result<Option<Video>> {
    unsafe {
        let Some((_, playing)) = playback::youtube_state(ui, &c.bar)? else { return Ok(None) };
        let range: IUIAutomationRangeValuePattern = c.bar.GetCurrentPatternAs(UIA_RangeValuePatternId)?;
        let (position, duration, at) = (range.CurrentValue()?, range.CurrentMaximum()?, Instant::now());
        let title = c.heading.CurrentName()?.to_string();
        if title.trim().is_empty() {
            return Ok(None);
        }
        let artist = c.artist.as_ref().map(|a| a.CurrentName()).transpose()?.unwrap_or_default().to_string();
        Ok(Some(Video { id: id.to_owned(), title, artist, playing, position, duration, at, cover: None }))
    }
}

fn read_page(ui: &IUIAutomation, document: IUIAutomationElement, element: IUIAutomationElement, window: isize, cached: Option<&Page>) -> Result<Option<Page>> {
    unsafe {
        let address: IUIAutomationValuePattern = document.GetCurrentPatternAs(UIA_ValuePatternId)?;
        let url = address.CurrentValue()?.to_string();
        let Some(before) = playback::video_id(&url) else { return Ok(None) };
        let cached = cached.filter(|p| p.video.id == before).and_then(|p| Some((p.controls.clone(), sample(ui, &p.controls, before).ok()??)));
        let (controls, video) = if let Some(hit) = cached {
            hit
        } else {
            let controls = find_controls(ui, &document)?;
            let Some(video) = sample(ui, &controls, before)? else { return Ok(None) };
            (controls, video)
        };
        if stable_id(&url, &address.CurrentValue()?.to_string()).is_none() {
            return Ok(None);
        }
        let tab = Tab { window, name: element.CurrentName()?.to_string(), element };
        Ok(Some(Page { tab, document, controls, video }))
    }
}

impl Video {
    fn follows(&self, old: &Video, track: &Track) -> bool {
        // Playlist navigation can update the URL and duration several seconds
        // before the heading. A frozen progress bar is common in hidden tabs.
        if self.id == old.id || self.duration <= 0. || (self.duration - track.duration).abs() >= 1.1 {
            return false;
        }
        // SMTC can still have the old title AND the old timeline. For two
        // identically named videos require independent evidence of a change.
        self.title != old.title || (self.title == track.title && self.matches(track) && (self.position + 1. < old.position || (!self.artist.is_empty() && self.artist != old.artist)))
    }

    fn follows_in_background(&self, old: &Video, track: &Track) -> bool {
        // A hidden page supplies the identity, but its clock comes from SMTC.
        // A changed heading alone cannot validate a still unchanged clock.
        self.follows(old, track) && ((self.duration - old.duration).abs() >= 1.1 || self.matches(track))
    }

    fn matches(&self, t: &Track) -> bool {
        // YouTube rounds the length down and can omit the last frame.
        self.duration > 0.
            && (self.duration - t.duration).abs() < 1.1
            && (self.playing == t.playing || (t.playing && !self.playing && self.position > 0.))
            && (self.position - t.now()).abs() < if t.playing { 2.5 } else { 1. }
    }

    fn can_rebind(&self, track: &Track, competing: bool) -> bool {
        // matches() allows a paused page during a preview. After a handoff
        // the same observation can instead belong to the background player.
        track.playing && self.playing && (!competing || (!track.title.is_empty() && self.title == track.title))
    }

    fn reconcile(&mut self, track: &Track, previous: Option<&Video>) {
        if (track.duration - self.duration).abs() < 1.1 {
            self.duration = track.duration;
        }
        if track.playing == self.playing && (track.now() - self.position).abs() < 1.5 {
            self.position = track.now();
            self.at = Instant::now();
        } else if let Some(last) = previous.filter(|last| !self.playing && !last.playing && (self.position - last.position).abs() < 1.) {
            self.position = last.position;
        }
    }
}

fn only<T>(mut items: impl Iterator<Item = T>) -> Option<T> {
    let first = items.next()?;
    items.next().is_none().then_some(first)
}

fn audible_title(name: &str) -> Option<&str> {
    // Grouped tabs wrap the title and its audio status in a localized label.
    let inner = ["вкладка \"", "tab \""].iter().find_map(|prefix| name.strip_prefix(prefix)?.rsplit_once('"').map(|(title, _)| title));
    let (title, audible) = label(inner.unwrap_or(name));
    audible.then(|| without_counter(title))
}

fn preview_playing(ui: &IUIAutomation, document: &IUIAutomationElement) -> Option<bool> {
    unsafe {
        let id = ui.CreatePropertyCondition(UIA_AutomationIdPropertyId, &"inline-preview-player".into()).ok()?;
        let preview = document.FindFirst(TreeScope_Descendants, &id).ok()?;
        playback::playing_mode(&preview.CurrentClassName().ok()?.to_string())
    }
}

// A tab that kept playing while YouTube paused is not a new start.
// Compare tab identities, since Chromium changes the accessible labels.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum AudioChange {
    Stable,
    Started,
    Ambiguous,
}

fn new_audio<T>(before: &[T], now: &[T], same: impl Fn(&T, &T) -> bool) -> AudioChange {
    let mut added = now.iter().filter(|tab| !before.iter().any(|old| same(old, tab)));
    match (added.next(), added.next()) {
        (None, _) => AudioChange::Stable,
        (Some(_), None) => AudioChange::Started,
        _ => AudioChange::Ambiguous,
    }
}

fn competing_tabs(ui: &IUIAutomation, windows: &[isize], main: &Tab) -> Option<Vec<Tab>> {
    let tabs = collect(windows, Instant::now() + Duration::from_millis(400)).ok()?;
    if tabs.is_empty() {
        return None;
    }
    Some(tabs.into_iter().filter(|tab| audible_title(&tab.name).is_some() && !same_tab(ui, main, tab)).collect())
}

fn conflicts(video: &Video, track: &Track) -> bool {
    (video.duration - track.duration).abs() >= 1.1 || (video.position - track.now()).abs() > 2.5
}

fn active_preview(video: &Video, track: &Track, read: impl FnOnce() -> Option<bool>) -> bool {
    track.playing && (!video.playing || conflicts(video, track)) && read() == Some(true)
}

fn unclaimed_page<'a>(videos: impl Iterator<Item = &'a Video>, owners: &[Option<u64>], sources: &Sources, track: &Track) -> Option<usize> {
    let (index, video) = only(videos.enumerate().filter(|(_, v)| v.matches(track)))?;
    if owners.get(index)?.is_some() || sources.iter().filter(|(_, t)| video.matches(t)).count() != 1 {
        return None;
    }
    Some(index)
}

#[derive(Clone)]
pub(crate) struct Binding {
    key: u64,
    pub(crate) token: u64,
    window: isize,
    video: Video,
    pub(crate) preview: bool,
    uncertain: bool,
    ambiguous_audio: bool,
}

impl Binding {
    fn check_audio(&mut self, page: Option<&Video>, track: &Track, can_switch: bool, preview: impl FnOnce() -> Option<bool>) -> bool {
        let sample = page.unwrap_or(&self.video);
        // Several sessions prevent attributing new audio, not observing this page.
        self.preview = active_preview(sample, track, preview);
        can_switch && track.playing && !self.preview
    }

    fn audio_changed(&mut self, page: Option<&Video>, track: &Track, change: AudioChange, competing: bool) -> bool {
        let sample = page.unwrap_or(&self.video);
        let different = !sample.playing || conflicts(sample, track) || (!track.title.is_empty() && sample.title != track.title);
        // A stale title alone is harmless. A new audible tab with the same
        // clock and no distinguishing metadata makes the target uncertain.
        self.ambiguous_audio = competing && (change != AudioChange::Stable || self.ambiguous_audio);
        change == AudioChange::Started && different
    }

    pub(crate) fn confirmed(&self) -> bool {
        !self.uncertain && !self.preview && !self.ambiguous_audio
    }

    pub(crate) fn playing(&self) -> bool {
        self.video.playing
    }

    pub(crate) fn apply(&self, track: &mut Track) {
        let v = &self.video;
        // SMTC can still have the previous site's artwork even after both
        // text fields match. Only the cache lookup is keyed by this video ID.
        track.cover.clone_from(&v.cover);
        track.title.clone_from(&v.title);
        track.artist.clone_from(&v.artist);
        track.browser_window = Some(self.window);
        track.playing = v.playing;
        track.position = v.position;
        track.at = v.at;
        track.duration = v.duration;
        if !self.confirmed() {
            track.can_seek = false;
            track.can_toggle = false;
            track.can_next = false;
            track.can_prev = false;
        }
    }
}

struct Saved {
    page: Page,
    binding: Binding,
    other_audio: Option<Vec<Tab>>,
}

fn same_tab(ui: &IUIAutomation, a: &Tab, b: &Tab) -> bool {
    a.window == b.window && unsafe { ui.CompareElements(&a.element, &b.element).is_ok_and(|v| v.as_bool()) }
}

impl Saved {
    fn handoff(&mut self, ui: &IUIAutomation, windows: &[isize], track: &Track, page: Option<&Page>, can_switch: bool) -> bool {
        // Recheck just the previously audible tabs between changes of source.
        if let Some(others) = &mut self.other_audio {
            others.retain(|tab| unsafe { tab.element.CurrentName() }.map_or(true, |name| audible_title(&normalize(&name.to_string())).is_some()));
        }
        let main = page.unwrap_or(&self.page);
        if !self.binding.check_audio(page.map(|p| &p.video), track, can_switch, || preview_playing(ui, &main.document)) {
            if self.other_audio.is_none() {
                self.other_audio = competing_tabs(ui, windows, &main.tab);
            }
            if self.other_audio.as_ref().is_some_and(Vec::is_empty) {
                self.binding.ambiguous_audio = false;
            }
            return false;
        }
        let Some(now) = competing_tabs(ui, windows, &main.tab) else {
            self.binding.ambiguous_audio = true;
            return false;
        };
        // Remember ambiguous observations too. If two tabs start together,
        // one of them going silent later must not look like a start.
        let change = self.other_audio.as_ref().map_or(AudioChange::Ambiguous, |before| new_audio(before, &now, |a, b| same_tab(ui, a, b)));
        let handoff = self.binding.audio_changed(page.map(|p| &p.video), track, change, !now.is_empty());
        // The audio indicator can precede the SMTC title. Keep the old baseline
        // until that single new tab is identified, goes silent or becomes ambiguous.
        if change != AudioChange::Started {
            self.other_audio = Some(now);
        }
        handoff
    }

    fn current_url(&self) -> Option<String> {
        unsafe {
            let address: IUIAutomationValuePattern = self.page.document.GetCurrentPatternAs(UIA_ValuePatternId).ok()?;
            Some(address.CurrentValue().ok()?.to_string()).filter(|s| !s.is_empty())
        }
    }

    fn select(&self, deadline: Instant) {
        let tab = &self.page.tab;
        if !self.binding.confirmed() || !wait_for_window(tab.window, wins::foreground(), deadline) {
            return;
        }
        if self.current_url().as_deref().and_then(playback::video_id) != Some(self.binding.video.id.as_str()) {
            return;
        }
        select_tab(tab, deadline, |name| label(&normalize(name)).0 == label(&normalize(&tab.name)).0);
    }

    fn retain(&mut self, ui: &IUIAutomation, t: &Track) -> bool {
        let tab = &self.page.tab;
        if !wins::exists(tab.window) || unsafe { tab.element.CurrentName() }.is_err() {
            return false;
        }
        let url = self.current_url();
        let hidden = unsafe { IsIconic(util::hwnd(tab.window)).as_bool() } || playback::selected(tab).is_ok_and(|s| !s);
        // SMTC can announce Playing before the preview has updated its title.
        let resume = hidden && t.playing && !self.binding.playing();
        let main_playing = resume && playback::youtube_state(ui, &self.page.controls.bar).is_ok_and(|state| state.is_some_and(|(_, playing)| playing));
        self.binding.background(t, url.as_deref(), hidden, main_playing)
    }
}

impl Binding {
    fn visible(key: u64, token: u64, window: isize, mut video: Video, track: &Track, previous: Option<&Video>) -> Self {
        // The visible main player still supplies its own clock and play state
        // while SMTC points at a preview or an ambiguous second player.
        let uncertain = video.playing != track.playing || conflicts(&video, track);
        if !uncertain {
            video.reconcile(track, previous);
        }
        Self { key, token, window, video, uncertain, preview: false, ambiguous_audio: false }
    }

    fn background(&mut self, track: &Track, url: Option<&str>, hidden: bool, main_playing: bool) -> bool {
        let id = url.and_then(playback::video_id);
        if url.is_some() && id.is_none() {
            return false;
        }
        let v = &mut self.video;
        // A hidden YouTube clock freezes. A position delta alone cannot
        // distinguish a seek on this tab from a conflicting session.
        let changed = id.is_some_and(|id| id != v.id) || (v.duration - track.duration).abs() >= 1.1 || (!track.title.is_empty() && track.title != v.title && conflicts(v, track));
        self.uncertain = changed || id.is_none();
        if changed || (id.is_none() && track.position + 1. < v.position) {
            v.playing = false;
        } else if id.is_none() && track.title != v.title {
            // Only the watched session has a title. Missing metadata is not a pause.
            v.playing &= track.playing;
        } else if !track.playing || (hidden && (v.playing || main_playing)) {
            // A hidden document's position can freeze for the entire song.
            // YouTube also removes the active controls at the end of a video.
            v.playing = track.playing;
            v.position = track.position;
            v.at = track.at;
        }
        // A paused page and a different playing tab can have identical clocks.
        self.uncertain |= v.playing != track.playing;
        true
    }
}

#[derive(Default)]
struct History {
    token: u64,
    // Keep the last transition across coalesced scans until the consumer sees it.
    start: Option<(u64, u64)>,
    // Another session can start before the released page is seen again.
    released: Vec<u64>,
    sources: Sources,
}

fn scan(ui: &IUIAutomation, windows: &wins::Lister, sources: &Sources, mut previous: Vec<Saved>, history: &mut History, refresh: bool) -> Vec<Saved> {
    history.released.retain(|key| sources.iter().any(|(k, _)| k == key));
    if sources.is_empty() {
        return vec![];
    }
    let Some(list) = windows.list(false) else {
        // An incomplete enumeration cannot confirm a seek or a new binding.
        previous.retain(|s| sources.iter().any(|(key, _)| *key == s.binding.key));
        for saved in &mut previous {
            saved.binding.uncertain = true;
        }
        return previous;
    };
    let chrome: Vec<_> = list.iter().map(|(w, _)| w).filter(|w| w.exe.to_ascii_lowercase().ends_with(r"\chrome.exe")).collect();
    let handles: Vec<_> = chrome.iter().map(|w| w.hwnd).collect();
    let playing = only(sources.iter().filter(|(_, t)| t.playing)).map(|(key, _)| *key);
    let pages: Vec<_> = chrome.into_iter().filter(|w| !w.minimized && w.title.contains("YouTube")).filter_map(|w| page(ui, w.hwnd, &previous).ok().flatten()).collect();
    // Reserve known tabs before matching any new sessions. A seek can make
    // the old timeline disagree with the tab even when its ID is unchanged.
    let owners: Vec<_> = pages.iter().map(|p| previous.iter().find(|s| sources.iter().any(|(key, _)| *key == s.binding.key) && same_tab(ui, &p.tab, &s.page.tab)).map(|s| s.binding.key)).collect();
    let mut out = Vec::new();
    for (key, track) in sources {
        let mut old = previous.iter().position(|s| s.binding.key == *key).map(|i| previous.swap_remove(i));
        // Require a unique pairing in both directions. Two sessions can share an app or even a video.
        let known = pages.iter().zip(&owners).find(|(_, owner)| **owner == Some(*key)).map(|(p, _)| p);
        if old.as_mut().is_some_and(|s| s.handoff(ui, &handles, track, known, playing == Some(*key))) {
            history.token += 1;
            history.start = Some((*key, history.token));
            history.released.push(*key);
            continue;
        }
        let hidden = old.as_ref().and_then(|s| {
            let page = &s.page;
            if known.is_some() || playback::video_id(&s.current_url()?)? == page.video.id {
                return None;
            }
            let mut next = read_page(ui, page.document.clone(), page.tab.element.clone(), page.tab.window, None).ok()??;
            if !next.video.follows_in_background(&page.video, track) {
                return None;
            }
            next.video.position = track.position;
            next.video.playing = track.playing;
            next.video.at = track.at;
            Some(next)
        });
        let confirmed = known.zip(old.as_ref()).and_then(|(p, s)| {
            let last = &s.page.video;
            let matches = if last.id == p.video.id { !conflicts(&p.video, track) } else { p.video.follows(last, track) };
            matches.then_some(p)
        });
        let candidate = hidden
            .as_ref()
            .or(confirmed)
            .or_else(|| {
                let p = &pages[unclaimed_page(pages.iter().map(|p| &p.video), &owners, sources, track)?];
                // Don't replace a hidden binding with another paused tab at the same timestamp.
                if old.as_ref().is_some_and(|s| !p.video.playing && (s.binding.video.duration - track.duration).abs() < 1.1) {
                    return None;
                }
                Some(p)
            })
            .or_else(|| known.filter(|p| old.as_ref().is_some_and(|s| s.binding.video.id == p.video.id)));
        let Some(p) = candidate else {
            if let Some(mut saved) = old {
                if saved.retain(ui, track) {
                    out.push(saved);
                }
            }
            continue;
        };
        let same = old.as_mut().filter(|s| same_tab(ui, &p.tab, &s.page.tab) && s.binding.video.id == p.video.id);
        let mut video = p.video.clone();

        let (identity, other_audio) = if let Some(last) = same {
            video.cover = last.binding.video.cover.clone();
            (last.binding.token, last.other_audio.take())
        } else {
            let others = competing_tabs(ui, &handles, &p.tab);
            // Do not reclaim a visible page after a handoff just because its
            // clock still matches the new background player.
            if let Some(i) = history.released.iter().position(|k| k == key) {
                if !video.can_rebind(track, others.as_ref().is_none_or(|tabs| !tabs.is_empty())) {
                    continue;
                }
                history.released.swap_remove(i);
            }
            history.token += 1;
            if video.playing && (old.is_some() || history.sources.iter().any(|(k, t)| k == key && t.playing && (t.duration - video.duration).abs() >= 1.1)) {
                history.start = Some((*key, history.token));
            }
            (history.token, others)
        };
        if video.cover.is_none() && (refresh || old.as_ref().is_none_or(|s| s.binding.token != identity)) {
            video.cover = thumbnail::chrome(&video.id).map(Arc::new);
        }
        let previous = old.as_ref().map(|s| &s.binding).filter(|b| b.token == identity);
        let mut binding = Binding::visible(*key, identity, p.tab.window, video, track, previous.map(|b| &b.video));
        binding.ambiguous_audio = previous.is_some_and(|b| b.ambiguous_audio);
        binding.preview = previous.map_or_else(|| active_preview(&binding.video, track, || preview_playing(ui, &p.document)), |b| b.preview);
        out.push(Saved { page: p.clone(), binding, other_audio });
    }
    out
}

type Sources = Vec<(u64, Track)>;
type ScanResult = (u64, Vec<Binding>, Option<(u64, u64)>);

enum Request {
    Scan(u64, Sources, bool),
    Select { token: u64, window: isize, deadline: Instant },
}

pub(crate) struct Chrome {
    tx: Sender<Request>,
    rx: Receiver<ScanResult>,
    last_start: Option<(u64, u64)>,
    generation: u64,
    bindings: Vec<Binding>,
    pending: Option<Instant>,
    next: Option<Instant>,
}

impl Chrome {
    pub(crate) fn new(wake: Sender<Cmd>) -> Self {
        let (tx, work) = channel();
        let (send, rx) = channel();
        util::thread("Chrome metadata", move || {
            let Ok(ui) = (unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER) }) else { return };
            let windows = wins::Lister::default();
            let mut saved = Vec::new();
            let mut history = History::default();
            while let Ok(first) = work.recv() {
                let mut latest = None;
                for request in std::iter::once(first).chain(work.try_iter()) {
                    match request {
                        Request::Scan(generation, sources, refresh) => latest = Some((generation, sources, refresh)),
                        Request::Select { token, window, deadline } => {
                            if let Some(s) = saved.iter().find(|s: &&Saved| s.binding.token == token && s.binding.window == window) {
                                s.select(deadline);
                            }
                        }
                    }
                }
                let Some((generation, sources, refresh)) = latest else { continue };
                saved = scan(&ui, &windows, &sources, saved, &mut history, refresh);
                history.sources = sources;
                let bindings = saved.iter().map(|s| s.binding.clone()).collect();
                if send.send((generation, bindings, history.start)).is_err() || wake.send(Cmd::Chrome).is_err() {
                    break;
                }
            }
        });
        Self { tx, rx, last_start: None, generation: 0, bindings: vec![], pending: None, next: None }
    }

    pub(crate) fn select(&self, token: u64, window: isize, deadline: Instant) {
        let _ = self.tx.send(Request::Select { token, window, deadline });
    }

    pub(crate) fn get(&self, key: u64) -> Option<&Binding> {
        self.bindings.iter().find(|b| b.key == key)
    }

    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.pending.or(self.next)
    }

    pub(crate) fn waiting(&self) -> bool {
        self.pending.is_some()
    }

    pub(crate) fn request(&mut self, sources: Sources, refresh: bool) {
        self.generation += 1;
        if sources.is_empty() {
            self.pending = None;
            self.bindings.clear();
            if self.next.take().is_none() {
                return;
            }
        } else {
            self.pending.get_or_insert_with(|| Instant::now() + Duration::from_millis(700));
            self.next = Some(Instant::now() + Duration::from_millis(1500));
        }
        let _ = self.tx.send(Request::Scan(self.generation, sources, refresh));
    }

    pub(crate) fn receive(&mut self) -> (bool, Option<u64>) {
        let mut accepted = false;
        let mut started = None;
        for (generation, bindings, start) in self.rx.try_iter() {
            if self.generation == generation {
                if self.last_start != start {
                    self.last_start = start;
                    started = start.map(|(key, _)| key);
                }
                self.bindings = bindings;
                // A busy media thread can dequeue the reply before processing
                // the timeout. Late metadata is useful, but grants no commands.
                accepted = self.pending.take().is_some_and(|until| Instant::now() < until);
            }
        }
        if self.pending.is_some_and(|t| t <= Instant::now()) {
            self.pending = None;
        }
        (accepted, started)
    }
}

#[cfg(test)]
pub(crate) fn fixture(track: &Track) -> Binding {
    Binding {
        key: 1,
        token: 2,
        window: 123,
        preview: false,
        uncertain: false,
        ambiguous_audio: false,
        video: Video {
            id: "abc_123-xyz".into(),
            title: track.title.clone(),
            artist: track.artist.clone(),
            playing: track.playing,
            position: track.position,
            duration: track.duration,
            at: track.at,
            cover: None,
        },
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn preview_and_delayed_resume_do_not_switch_on_metadata_alone() {
        let main = crate::media::tests::paused_track();
        let mut binding = fixture(&main);
        let mut reported = Track { title: "Recommendation".into(), duration: 300., ..main.clone() };
        assert!(!binding.check_audio(None, &reported, true, || Some(false)));
        reported.playing = true;
        assert!(!binding.check_audio(None, &reported, true, || Some(true)));
        // No preview element does not establish a start on its own.
        assert!(binding.check_audio(None, &reported, true, || Some(false)));
        assert_eq!(new_audio(&[7], &[7], i32::eq), AudioChange::Stable);
        assert_eq!(new_audio(&[], &[7], i32::eq), AudioChange::Started);
        for playing in [false, true] {
            let sample = Video { playing, ..fixture(&main).video };
            binding = Binding::visible(1, 2, 123, sample, &reported, Some(&binding.video));
            assert!(!binding.confirmed());
            let mut shown = reported.clone();
            binding.apply(&mut shown);
            assert_eq!(shown.title, main.title);
            assert_eq!(shown.position, main.position);
            assert_eq!(shown.playing, playing);
        }
        reported.can_next = true;
        binding.apply(&mut reported);
        assert!(!reported.can_toggle && !reported.can_seek && !reported.can_next);
    }

    #[test]
    fn two_playing_tabs_at_the_same_position_require_an_audio_check() {
        let main = Track { playing: true, sources: 1, ..crate::media::tests::paused_track() };
        let other = Track { title: "Other".into(), ..main.clone() };
        let mut b = fixture(&main);
        let page = b.video.clone();
        for sample in [Some(&page), None] {
            assert!(b.check_audio(sample, &other, true, || Some(false)));
            assert!(!b.audio_changed(sample, &other, new_audio(&[7], &[7], i32::eq), true));
            assert!(b.confirmed(), "an old tab and a delayed title are not a new start");
            assert!(b.audio_changed(sample, &other, new_audio(&[7], &[7, 8], i32::eq), true));
            let mut shown = other.clone();
            b.apply(&mut shown);
            assert!(!shown.can_seek && !shown.can_toggle);
            assert!(!b.audio_changed(sample, &main, AudioChange::Stable, false));
        }
        assert!(!b.audio_changed(None, &main, AudioChange::Started, true));
        assert!(!b.confirmed(), "identical title and clocks do not identify the player");
        assert!(!b.audio_changed(None, &other, AudioChange::Ambiguous, true));
        assert!(!b.audio_changed(None, &other, AudioChange::Stable, true));
        assert!(!b.confirmed(), "two new tabs are still ambiguous on the next scan");
        assert!(!b.audio_changed(None, &main, AudioChange::Stable, false));
        assert!(b.confirmed());
    }

    #[test]
    fn the_next_scan_does_not_reclaim_a_paused_or_playing_page_after_handoff() {
        let other = Track { title: "Background".into(), playing: true, ..crate::media::tests::paused_track() };
        let sources = vec![(1, other.clone())];
        for playing in [false, true] {
            let page = fixture(&Track { playing, ..crate::media::tests::paused_track() }).video;
            assert_eq!(unclaimed_page([&page].into_iter(), &[None], &sources, &other), Some(0));
            assert!(!page.can_rebind(&other, true));
            assert_eq!(page.can_rebind(&other, false), playing);
            let paused = Track { playing: false, ..other.clone() };
            assert!(!page.can_rebind(&paused, false));
            assert!(!page.can_rebind(&paused, true));
            let resumed = Track { title: page.title.clone(), ..other.clone() };
            assert_eq!(page.can_rebind(&resumed, true), playing);
        }
    }

    #[test]
    fn same_clock_does_not_confirm_another_tab() {
        let main = crate::media::tests::paused_track();
        let other = Track { playing: true, title: "Other".into(), ..main.clone() };
        let mut b = Binding::visible(1, 2, 123, fixture(&main).video, &other, None);
        let mut shown = other.clone();
        b.apply(&mut shown);
        assert!(!shown.can_seek && !shown.can_toggle);
        assert!(b.check_audio(None, &other, true, || Some(false)));
        let url = Some("https://www.youtube.com/watch?v=abc_123-xyz");
        assert!(b.background(&other, url, true, false));
        assert!(!b.confirmed());
        assert!(b.background(&other, url, true, true));
        assert!(b.confirmed(), "the main player resumed before Windows updated the title");
    }

    #[test]
    fn a_second_session_does_not_keep_a_finished_preview_alive() {
        let main = crate::media::tests::paused_track();
        let reported = Track { playing: true, title: "Recommendation".into(), ..main.clone() };
        let mut b = fixture(&main);
        assert!(!b.check_audio(None, &reported, true, || Some(true)));
        assert!(!b.confirmed());
        let resumed = Track { playing: true, ..main };
        let current = fixture(&resumed).video;
        assert!(!b.check_audio(Some(&current), &reported, false, || None));
        assert!(!b.preview);
        assert!(Binding::visible(1, 2, 123, current, &reported, None).confirmed());
    }

    #[test]
    fn ambiguous_audio_with_equal_duration_does_not_confirm_commands() {
        let main = crate::media::tests::paused_track();
        let mut other = Track { title: "Other".into(), playing: true, position: main.position + 10., ..main.clone() };
        assert_eq!(new_audio(&[], &[7, 8], i32::eq), AudioChange::Ambiguous);
        for title in [&main.title, &String::new()] {
            let stale = Track { title: title.clone(), ..other.clone() };
            assert!(!Binding::visible(1, 2, 123, fixture(&main).video, &stale, None).confirmed());
        }
        let mut binding = Binding::visible(1, 2, 123, fixture(&main).video, &other, None);
        assert!(!binding.confirmed());
        binding.background(&other, Some("https://www.youtube.com/watch?v=abc_123-xyz"), true, true);
        assert!(!binding.confirmed());
        binding.apply(&mut other);
        assert!(!other.can_seek && !other.can_toggle);
        assert_eq!(other.position, main.position);
    }

    #[test]
    fn handoff_requires_new_audio_and_conflicting_content() {
        let main = crate::media::tests::paused_track();
        let video = fixture(&main).video;
        let twitch = normalize(r#"Вкладка "(2) Channel - Twitch: воспроизводится аудио" входит в группу: Видео"#);
        assert!(audible_title(&twitch).is_some());
        assert!(audible_title("ordinary page - audio playing").is_some());
        assert!(audible_title("ordinary page").is_none());
        assert_eq!(new_audio(&[], &[42], i32::eq), AudioChange::Started);
        assert_eq!(new_audio(&[42, 43], &[42], i32::eq), AudioChange::Stable);
        assert_eq!(new_audio(&[], &[42, 43], i32::eq), AudioChange::Ambiguous);
        assert_eq!(new_audio(&[42], &[42], i32::eq), AudioChange::Stable);
        for duration in [0., 14350., 14360.] {
            let stream = Track { title: "Other".into(), duration, playing: true, ..main.clone() };
            assert!(conflicts(&video, &stream));
        }
        let preview = Track { title: "Recommendation".into(), playing: true, ..main };
        assert!(!conflicts(&video, &preview));
        let mut binding = Binding::visible(1, 2, 123, video, &preview, None);
        binding.preview = active_preview(&binding.video, &preview, || Some(true));
        assert!(!binding.confirmed());
        let mut shown = preview;
        binding.apply(&mut shown);
        assert!(!shown.can_seek && !shown.can_toggle);
    }

    #[test]
    #[ignore = "requires a live Twitch stream as the only audible Chrome tab and a background YouTube tab"]
    fn live_stream_releases_a_saved_youtube_tab() -> Result<()> {
        use windows::Media::Control::{GlobalSystemMediaTransportControlsSessionManager, GlobalSystemMediaTransportControlsSessionPlaybackStatus};
        unsafe { CoInitializeEx(None, COINIT_MULTITHREADED).ok()? };
        let session = GlobalSystemMediaTransportControlsSessionManager::RequestAsync()?.join()?.GetCurrentSession()?;
        assert!(session.SourceAppUserModelId()?.to_string().eq_ignore_ascii_case("Chrome"));
        let props = session.TryGetMediaPropertiesAsync()?.join()?;
        assert_eq!(session.GetPlaybackInfo()?.PlaybackStatus()?, GlobalSystemMediaTransportControlsSessionPlaybackStatus::Playing);
        let timeline = session.GetTimelineProperties()?;
        let duration = ((timeline.EndTime()?.Duration - timeline.StartTime()?.Duration) as f64 / 1e7).max(0.);
        let stream = Track { title: props.Title()?.to_string(), artist: props.Artist()?.to_string(), playing: true, duration, ..crate::media::tests::paused_track() };
        let ui = unsafe { CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)? };
        let windows = wins::Lister::default();
        let handles: Vec<_> = windows.list(false).unwrap().into_iter().filter(|(w, _)| w.exe.to_ascii_lowercase().ends_with(r"\chrome.exe")).map(|(w, _)| w.hwnd).collect();
        let tabs = collect(&handles, Instant::now() + Duration::from_millis(400))?;
        assert!(tabs.iter().filter_map(|t| audible_title(&t.name)).any(|name| name.ends_with(" - twitch")));
        assert_eq!(tabs.iter().filter_map(|t| audible_title(&t.name)).count(), 1);
        let tab = tabs.into_iter().find(|t| t.name.contains(" - youtube") && playback::selected(t) == Ok(false)).unwrap();
        // The hidden document and its controls are unavailable. Without a
        // confirmed handoff the old binding would survive this scan.
        let binding = fixture(&crate::media::tests::paused_track());
        let controls = Controls { bar: tab.element.clone(), heading: tab.element.clone(), artist: None };
        let page = Page { document: tab.element.clone(), tab, controls, video: binding.video.clone() };
        let mut saved = Saved { binding, page, other_audio: Some(vec![]) };
        assert!(saved.retain(&ui, &stream));
        let mut history = History { token: 2, ..Default::default() };
        assert!(scan(&ui, &windows, &vec![(1, stream)], vec![saved], &mut history, false).is_empty());
        assert_eq!(history.start, Some((1, 3)));
        assert_eq!(history.released, [1]);
        Ok(())
    }

    #[test]
    fn returning_to_youtube_never_borrows_the_stream_avatar() {
        let mut track = Track { artist: "Creator".into(), playing: true, ..crate::media::tests::paused_track() };
        let mut binding = fixture(&track);
        let avatar = Arc::new(Pixels { w: 1, h: 1, bgra: vec![1; 4] });
        track.cover = Some(avatar.clone());
        binding.apply(&mut track);
        assert!(track.cover.is_none());
        let video = Arc::new(Pixels { w: 1, h: 1, bgra: vec![2; 4] });
        binding.video.cover = Some(video.clone());
        track.cover = Some(avatar);
        binding.apply(&mut track);
        assert!(Arc::ptr_eq(track.cover.as_ref().unwrap(), &video));
    }

    #[test]
    fn main_player_controls_time_and_metadata_even_when_windows_disagrees() {
        let mut main = crate::media::tests::paused_track();
        main.position = 36.75;
        let mut binding = fixture(&main);
        let mut preview =
            Track { playing: true, position: 41., artist: "recommendation".into(), title: "other".into(), cover: Some(Arc::new(Pixels { w: 1, h: 1, bgra: vec![1; 4] })), ..main.clone() };
        let mut sampled = binding.video.clone();
        sampled.position = 36.;
        sampled.reconcile(&preview, Some(&binding.video));
        binding.video = sampled;
        binding.apply(&mut preview);
        assert_eq!(preview.position, main.position);
        assert!(!preview.playing);
        assert!(preview.cover.is_none() && preview.artist.is_empty());
        let moved = Track { position: 12.2, ..main.clone() };
        binding.video.position = 12.;
        binding.video.reconcile(&moved, None);
        assert_eq!(binding.video.position, 12.2);
        binding.video.playing = true;
        binding.video.reconcile(&main, None);
        binding.apply(&mut main);
        assert!(main.playing);
        assert_eq!(main.position, 12.2);
    }

    #[test]
    fn hidden_replacement_without_a_url_cannot_inherit_the_old_seek() {
        let main = crate::media::tests::paused_track();
        let mut binding = fixture(&main);
        let mut next = Track { title: "next".into(), playing: true, position: 0., ..main.clone() };
        assert!(binding.background(&next, None, true, true));
        binding.apply(&mut next);
        assert_eq!(next.position, main.position);
        assert!(!next.can_seek && !next.playing);
    }

    #[test]
    fn an_unwatched_session_without_a_url_does_not_restart() {
        let main = Track { playing: true, ..crate::media::tests::paused_track() };
        let mut binding = fixture(&main);
        let background = Track { title: String::new(), position: main.position + 1., ..main.clone() };
        assert!(binding.background(&background, None, true, false));
        assert!(binding.playing());
        assert!(!binding.confirmed());
        assert_eq!(binding.video.position, main.position);
        assert!(binding.background(&background, Some("https://www.youtube.com/watch?v=abc_123-xyz"), true, false));
        assert!(binding.playing() && binding.confirmed());
    }

    #[test]
    fn hiding_during_a_preview_does_not_start_the_main_player() {
        let main = crate::media::tests::paused_track();
        let preview = Track { title: "preview".into(), playing: true, ..main.clone() };
        let url = Some("https://www.youtube.com/watch?v=abc_123-xyz");
        let mut binding = fixture(&main);
        assert!(binding.background(&preview, url, true, false));
        assert!(!binding.playing());
        assert_eq!(binding.video.position, main.position);
        assert!(binding.background(&preview, url, true, true));
        assert!(binding.playing());
    }

    #[test]
    fn a_new_id_with_a_stale_heading_and_timeline_is_not_confirmed() {
        let track = crate::media::tests::paused_track();
        let old = fixture(&track).video;
        let mut next = Video { id: "another-id1".into(), ..old.clone() };
        assert!(!next.follows(&old, &track));
        next.position = 0.;
        assert!(!next.follows(&old, &track));
        assert!(next.follows(&old, &Track { position: 0., ..track.clone() }));
        next.title = "next".into();
        assert!(next.follows(&old, &track));
        assert!(!next.follows_in_background(&old, &track));
        assert!(next.follows_in_background(&old, &Track { position: 0., ..track }));
    }

    #[test]
    fn background_keeps_one_video_until_replacement_is_confirmed() {
        let main = crate::media::tests::paused_track();
        let mut b = fixture(&main);
        let running = Track { playing: true, position: 45., ..main.clone() };
        b.background(&running, None, true, true);
        assert_eq!(b.video.position, 45.);
        assert!(b.playing());
        assert!(!b.confirmed());
        b.background(&Track { position: 0., ..running.clone() }, Some("https://www.youtube.com/watch?v=another-id1"), true, true);
        assert_eq!(b.video.position, 45.);
        assert!(!b.confirmed() && !b.playing());
        let mut changed = fixture(&running);
        changed.video.id = "another-id".into();
        let next = Track { position: 0., title: "second".into(), ..running.clone() };
        assert!(!changed.video.follows(&b.video, &next));
        changed.video.title = "second".into();
        assert!(changed.video.follows(&b.video, &next));
        changed.video.position = 0.;
        let mut shown = main;
        changed.apply(&mut shown);
        assert_eq!((shown.title.as_str(), shown.position, shown.can_seek), ("second", 0., true));
    }
    #[test]
    fn end_of_video_and_navigation_away_are_distinct_from_a_hidden_tab() {
        let mut track = crate::media::tests::paused_track();
        let mut b = fixture(&track);
        b.video.playing = true;
        track.position = track.duration;
        assert!(b.background(&track, Some("https://www.youtube.com/watch?v=abc_123-xyz"), false, false));
        assert!(!b.playing());
        assert_eq!(b.video.position, track.duration);
        assert!(b.background(&track, None, true, false));
        assert!(!b.background(&track, Some("https://www.youtube.com/"), false, false));
    }

    #[test]
    fn missing_url_blocks_seek_until_the_same_video_is_confirmed() {
        let track = crate::media::tests::paused_track();
        let mut b = fixture(&track);
        assert!(b.background(&track, None, true, false));
        assert!(!b.confirmed());
        assert!(b.background(&track, Some("https://www.youtube.com/watch?v=abc_123-xyz"), true, false));
        assert!(b.confirmed());
    }

    #[test]
    fn an_expired_scan_can_update_the_card_but_cannot_release_commands() {
        let main = crate::media::tests::paused_track();
        let (tx, _requests) = channel();
        let (send, rx) = channel();
        let mut c = Chrome { tx, rx, last_start: None, generation: 0, bindings: vec![], pending: None, next: None };
        for timeout_first in [false, true] {
            c.request(vec![(1, main.clone())], false);
            c.pending = Some(Instant::now() - Duration::from_millis(1));
            if timeout_first {
                assert_eq!(c.receive(), (false, None));
            }
            let mut current = fixture(&main);
            current.token = c.generation;
            send.send((c.generation, vec![current], None)).unwrap();
            assert_eq!(c.receive(), (false, None));
            assert!(!c.waiting());
            assert_eq!(c.get(1).unwrap().token, c.generation);
        }
    }

    #[test]
    fn reject_late_results_after_switch_or_session_removal() {
        let main = crate::media::tests::paused_track();
        let (tx, requests) = channel();
        let (send, rx) = channel();
        let mut c = Chrome { tx, rx, last_start: None, generation: 0, bindings: vec![], pending: None, next: None };
        c.request(vec![(1, main.clone())], false);
        let mut stale = fixture(&main);
        stale.video.cover = Some(Arc::new(Pixels { w: 1, h: 1, bgra: vec![0; 4] }));
        c.request(vec![(1, main.clone())], true);
        let mut new = fixture(&main);
        new.video.id = "replacement".into();
        new.token += 1;
        send.send((2, vec![new.clone()], Some((1, 3)))).unwrap();
        send.send((1, vec![stale.clone()], Some((1, 2)))).unwrap();
        assert_eq!(c.receive(), (true, Some(1)));
        assert!(c.get(1).unwrap().video.cover.is_none());
        assert_eq!(c.get(1).unwrap().video.id, "replacement");
        c.request(vec![(1, main)], false);
        send.send((3, vec![new], Some((1, 3)))).unwrap();
        assert_eq!(c.receive(), (true, None));
        c.request(vec![], false);
        send.send((2, vec![stale], Some((1, 2)))).unwrap();
        assert_eq!(c.receive(), (false, None));
        assert!(c.get(1).is_none());
        assert!(requests.try_iter().count() > 0);
    }

    #[test]
    fn matching_time_cannot_steal_a_bound_tab_after_seek() {
        let a = crate::media::tests::paused_track();
        let b = Track { position: 50., ..a.clone() };
        let page = fixture(&b).video;
        for sources in [vec![(1, a.clone()), (2, b.clone())], vec![(2, b.clone()), (1, a.clone())]] {
            let matches = |owners: &[Option<u64>]| unclaimed_page([&page].into_iter(), owners, &sources, &b);
            assert_eq!(matches(&[Some(1)]), None);
            assert_eq!(matches(&[None]), Some(0));
            assert_eq!(unclaimed_page([&page, &page].into_iter(), &[None, None], &sources, &b), None);
        }
        assert_eq!(unclaimed_page([&page].into_iter(), &[None], &vec![(1, b.clone()), (2, b.clone())], &b), None);
    }

    #[test]
    fn reject_navigation_or_duplicate_candidates() {
        let a = "https://www.youtube.com/watch?v=abc_123-xyz";
        assert!(stable_id(a, "https://www.youtube.com/watch?v=abc_123-Xyz").is_none());
        assert_eq!(stable_id(a, &format!("{a}&t=2")).as_deref(), Some("abc_123-xyz"));
        assert_eq!(only([a, a].into_iter()), None);
        assert_eq!(only([1, 2].into_iter()), None);
        assert_eq!(only([1].into_iter()), Some(1));
    }
}
