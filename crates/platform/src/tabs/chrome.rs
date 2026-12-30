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
    uncertain: bool,
}

impl Binding {
    pub(crate) fn can_seek(&self) -> bool {
        !self.uncertain
    }

    pub(crate) fn playing(&self) -> bool {
        self.video.playing
    }

    pub(crate) fn apply(&self, track: &mut Track) {
        let v = &self.video;
        if v.cover.is_some() || track.title != v.title || track.artist != v.artist {
            track.cover.clone_from(&v.cover);
        }
        track.title.clone_from(&v.title);
        track.artist.clone_from(&v.artist);
        track.browser_window = Some(self.window);
        track.playing = v.playing;
        track.position = v.position;
        track.at = v.at;
        track.duration = v.duration;
        track.can_seek &= !self.uncertain;
    }
}

struct Saved {
    page: Page,
    binding: Binding,
}

fn same_tab(ui: &IUIAutomation, a: &Tab, b: &Tab) -> bool {
    a.window == b.window && unsafe { ui.CompareElements(&a.element, &b.element).is_ok_and(|v| v.as_bool()) }
}

impl Saved {
    fn current_url(&self) -> Option<String> {
        unsafe {
            let address: IUIAutomationValuePattern = self.page.document.GetCurrentPatternAs(UIA_ValuePatternId).ok()?;
            Some(address.CurrentValue().ok()?.to_string()).filter(|s| !s.is_empty())
        }
    }

    fn select(&self, deadline: Instant) {
        let tab = &self.page.tab;
        if self.binding.uncertain || !wait_for_window(tab.window, wins::foreground(), deadline) {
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
    fn background(&mut self, track: &Track, url: Option<&str>, hidden: bool, main_playing: bool) -> bool {
        let id = url.and_then(playback::video_id);
        if url.is_some() && id.is_none() {
            return false;
        }
        let v = &mut self.video;
        let changed = id.is_some_and(|id| id != v.id) || (v.duration - track.duration).abs() >= 1.1;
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
        true
    }
}

fn scan(ui: &IUIAutomation, windows: &wins::Lister, sources: &Sources, mut previous: Vec<Saved>, token: &mut u64) -> Vec<Saved> {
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
    let pages: Vec<_> = list
        .into_iter()
        .map(|(w, _)| w)
        .filter(|w| !w.minimized && w.exe.to_ascii_lowercase().ends_with(r"\chrome.exe") && w.title.contains("YouTube"))
        .filter_map(|w| page(ui, w.hwnd, &previous).ok().flatten())
        .collect();
    // Reserve known tabs before matching any new sessions. A seek can make
    // the old timeline disagree with the tab even when its ID is unchanged.
    let owners: Vec<_> = pages.iter().map(|p| previous.iter().find(|s| sources.iter().any(|(key, _)| *key == s.binding.key) && same_tab(ui, &p.tab, &s.page.tab)).map(|s| s.binding.key)).collect();
    let mut out = Vec::new();
    for (key, track) in sources {
        let old = previous.iter().position(|s| s.binding.key == *key).map(|i| previous.swap_remove(i));
        // Require a unique pairing in both directions. Two sessions can share an app or even a video.
        let known = pages.iter().zip(&owners).find(|(_, owner)| **owner == Some(*key)).map(|(p, _)| p);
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
            let matches = if last.id == p.video.id { (track.duration - p.video.duration).abs() < 1.1 } else { p.video.follows(last, track) };
            matches.then_some(p)
        });
        let candidate = hidden.as_ref().or(confirmed).or_else(|| {
            let p = &pages[unclaimed_page(pages.iter().map(|p| &p.video), &owners, sources, track)?];
            // Don't replace a hidden binding with another paused tab at the same timestamp.
            if old.as_ref().is_some_and(|s| !p.video.playing && (s.binding.video.duration - track.duration).abs() < 1.1) {
                return None;
            }
            Some(p)
        });
        let Some(p) = candidate else {
            if let Some(mut saved) = old {
                if saved.retain(ui, track) {
                    out.push(saved);
                }
            }
            continue;
        };
        let same = old.as_ref().filter(|s| same_tab(ui, &p.tab, &s.page.tab) && s.binding.video.id == p.video.id);
        let mut video = p.video.clone();
        video.reconcile(track, same.map(|s| &s.binding.video));
        let identity = if let Some(last) = same {
            video.cover = last.binding.video.cover.clone();
            last.binding.token
        } else {
            *token += 1;
            video.cover = thumbnail::chrome(&video.id).map(Arc::new);
            *token
        };
        let binding = Binding { key: *key, token: identity, window: p.tab.window, video, uncertain: false };
        out.push(Saved { page: p.clone(), binding });
    }
    out
}

type Sources = Vec<(u64, Track)>;

enum Request {
    Scan(u64, Sources),
    Select { token: u64, window: isize, deadline: Instant },
}

pub(crate) struct Chrome {
    tx: Sender<Request>,
    rx: Receiver<(u64, Vec<Binding>)>,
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
            let mut token = 0;
            while let Ok(first) = work.recv() {
                let mut latest = None;
                for request in std::iter::once(first).chain(work.try_iter()) {
                    match request {
                        Request::Scan(generation, sources) => latest = Some((generation, sources)),
                        Request::Select { token, window, deadline } => {
                            if let Some(s) = saved.iter().find(|s: &&Saved| s.binding.token == token && s.binding.window == window) {
                                s.select(deadline);
                            }
                        }
                    }
                }
                let Some((generation, sources)) = latest else { continue };
                saved = scan(&ui, &windows, &sources, saved, &mut token);
                let bindings = saved.iter().map(|s| s.binding.clone()).collect();
                if send.send((generation, bindings)).is_err() || wake.send(Cmd::Chrome).is_err() {
                    break;
                }
            }
        });
        Self { tx, rx, generation: 0, bindings: vec![], pending: None, next: None }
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

    pub(crate) fn request(&mut self, sources: Sources) {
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
        let _ = self.tx.send(Request::Scan(self.generation, sources));
    }

    pub(crate) fn receive(&mut self) -> bool {
        let mut accepted = false;
        for (generation, bindings) in self.rx.try_iter() {
            if self.generation == generation {
                self.bindings = bindings;
                self.pending = None;
                accepted = true;
            }
        }
        if self.pending.is_some_and(|t| t <= Instant::now()) {
            self.pending = None;
        }
        accepted
    }
}

#[cfg(test)]
pub(crate) fn fixture(track: &Track) -> Binding {
    Binding {
        key: 1,
        token: 2,
        window: 123,
        uncertain: false,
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
        assert!(!binding.can_seek());
        assert_eq!(binding.video.position, main.position);
        assert!(binding.background(&background, Some("https://www.youtube.com/watch?v=abc_123-xyz"), true, false));
        assert!(binding.playing() && binding.can_seek());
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
        assert!(!b.can_seek());
        b.background(&Track { position: 0., ..running.clone() }, Some("https://www.youtube.com/watch?v=another-id1"), true, true);
        assert_eq!(b.video.position, 45.);
        assert!(!b.can_seek() && !b.playing());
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
        assert!(!b.can_seek());
        assert!(b.background(&track, Some("https://www.youtube.com/watch?v=abc_123-xyz"), true, false));
        assert!(b.can_seek());
    }

    #[test]
    fn reject_late_results_after_switch_or_session_removal() {
        let main = crate::media::tests::paused_track();
        let (tx, requests) = channel();
        let (send, rx) = channel();
        let mut c = Chrome { tx, rx, generation: 0, bindings: vec![], pending: None, next: None };
        c.request(vec![(1, main.clone())]);
        let mut stale = fixture(&main);
        stale.video.cover = Some(Arc::new(Pixels { w: 1, h: 1, bgra: vec![0; 4] }));
        c.request(vec![(1, main.clone())]);
        let mut new = fixture(&main);
        new.video.id = "replacement".into();
        new.token += 1;
        send.send((2, vec![new])).unwrap();
        send.send((1, vec![stale.clone()])).unwrap();
        assert!(c.receive());
        assert!(c.get(1).unwrap().video.cover.is_none());
        assert_eq!(c.get(1).unwrap().video.id, "replacement");
        c.request(vec![]);
        send.send((2, vec![stale])).unwrap();
        assert!(!c.receive());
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
