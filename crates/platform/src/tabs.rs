//! Chrome exposes its tab strip through UI Automation. Keep all COM objects on the worker.
use crate::{util, wins};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::time::Instant;
use windows::core::{Interface, Result};
use windows::Win32::System::Com::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::{
    Foundation::{HWND, LPARAM, POINT, WPARAM},
    System::Variant::VARIANT,
    UI::WindowsAndMessaging::*,
};

pub struct Match {
    pub window: isize,
    /// Only the shell can confirm that the session is still current and activate its window.
    pub confirm: Sender<()>,
}

fn normalize(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ").to_lowercase()
}

fn label(s: &str) -> (&str, bool) {
    for suffix in [" - audio playing", " - воспроизводится аудио", " - воспроизводится звук", " - odtwarzanie dźwięku"] {
        if let Some(base) = s.strip_suffix(suffix) {
            return (base, true);
        }
    }
    (s, false)
}

fn matches_title(name: &str, title: &str) -> bool {
    if title.is_empty() {
        return false;
    }
    let (base, _) = label(name);
    base == title || [" - youtube", " - youtube music", " - spotify", " | spotify", " - twitch"].iter().any(|s| base.strip_suffix(s) == Some(title))
}

// A repeated title is ambiguous even if only one of the tabs currently makes sound.
fn unique<'a>(names: impl Iterator<Item = &'a str>, title: &str, playing: bool) -> Option<usize> {
    let mut found = None;
    let mut audio = None;
    for (i, name) in names.enumerate() {
        if playing && label(name).1 && audio.replace(i).is_some() {
            return None;
        }
        if matches_title(name, title) && found.replace(i).is_some() {
            return None;
        }
    }
    found.filter(|i| audio.is_none_or(|a| a == *i))
}

// Only a completely missing title allows a second lookup. A duplicate or
// contradictory audio indicator must never turn into a guessed tab.
fn allow_card<'a>(windows: &[isize], mut names: impl ExactSizeIterator<Item = &'a str>, key: &str) -> bool {
    windows.len() == 1 && !key.is_empty() && names.len() > 0 && !names.any(|name| matches_title(name, key))
}

struct Tab {
    window: isize,
    element: IUIAutomationElement,
    name: String,
}

fn collect(windows: &[isize], deadline: Instant) -> Result<Vec<Tab>> {
    unsafe {
        let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let container = ui.CreatePropertyCondition(UIA_ClassNamePropertyId, &"TabContainer".into())?;
        let item = ui.CreatePropertyCondition(UIA_ControlTypePropertyId, &UIA_TabItemControlTypeId.0.into())?;
        let walker = ui.ControlViewWalker()?;
        let mut tabs = Vec::new();
        for &window in windows {
            if Instant::now() >= deadline {
                return Ok(vec![]);
            }
            let root = ui.ElementFromHandle(util::hwnd(window))?;
            let strip = root.FindFirst(TreeScope_Descendants, &container)?;
            if walker.GetParentElement(&strip)?.CurrentClassName()? != "TabStrip" {
                return Ok(vec![]);
            }
            let items = strip.FindAll(TreeScope_Descendants, &item)?;
            let count = items.Length()?;
            if count == 0 {
                return Ok(vec![]);
            }
            for i in 0..count {
                if Instant::now() >= deadline {
                    return Ok(vec![]);
                }
                let element = items.GetElement(i)?;
                let name = normalize(&element.CurrentName()?.to_string());
                tabs.push(Tab { window, element, name });
            }
        }
        Ok(tabs)
    }
}

// Chrome can expose the video's localized title to Windows and a completely different
// document title on the tab. Its media bubble owns the link back to the actual tab.
fn by_class(ui: &IUIAutomation, root: &IUIAutomationElement, class: &str) -> Result<IUIAutomationElement> {
    unsafe {
        let cond = ui.CreatePropertyCondition(UIA_ClassNamePropertyId, &class.into())?;
        root.FindFirst(TreeScope_Descendants, &cond)
    }
}

// Chrome's UIA provider does not offer Invoke for these two controls. Resolve the
// native accessibility object under the verified label without moving the pointer.
fn default_action(window: HWND, element: &IUIAutomationElement, role: u32, name: &str, deadline: Instant) -> Result<bool> {
    unsafe {
        let r = element.CurrentBoundingRectangle()?;
        let point = POINT { x: (r.left + r.right) / 2, y: (r.top + r.bottom) / 2 };
        if GetAncestor(WindowFromPoint(point), GA_ROOT) != window {
            return Ok(false);
        }
        let mut object = None;
        let mut child = VARIANT::default();
        AccessibleObjectFromPoint(point, &mut object, &mut child)?;
        let Some(mut acc) = object else { return Ok(false) };
        for _ in 0..8 {
            if u32::try_from(&acc.get_accRole(&child)?)? == role {
                if acc.get_accName(&child)? != name || GetForegroundWindow() != window || Instant::now() >= deadline {
                    return Ok(false);
                }
                acc.accDoDefaultAction(&child)?;
                return Ok(true);
            }
            if role != ROLE_SYSTEM_LISTITEM {
                break;
            }
            acc = acc.accParent()?.cast()?;
            child = 0i32.into();
        }
        Ok(false)
    }
}

fn follow_card(ui: &IUIAutomation, dialog: &IUIAutomationElement, popup: HWND, title: &str, deadline: Instant) -> Result<bool> {
    unsafe {
        let cond = ui.CreatePropertyCondition(UIA_ClassNamePropertyId, &"MediaItemUIUpdatedView".into())?;
        let items = dialog.FindAll(TreeScope_Descendants, &cond)?;
        let mut found = None;
        for i in 0..items.Length()? {
            let e = items.GetElement(i)?;
            if e.CurrentName()? == title && found.replace(e).is_some() {
                return Ok(false);
            }
        }
        let Some(card) = found else { return Ok(false) };
        let name = ui.CreatePropertyCondition(UIA_NamePropertyId, &title.into())?;
        let label = card.FindFirst(TreeScope_Descendants, &name)?;
        if label.CurrentClassName()? != "Label" {
            return Ok(false);
        }
        default_action(popup, &label, ROLE_SYSTEM_LISTITEM, title, deadline)
    }
}

fn chrome_media(window: isize, title: &str, deadline: Instant) -> Result<()> {
    let window = util::hwnd(window);
    unsafe {
        let ui: IUIAutomation = CoCreateInstance(&CUIAutomation, None, CLSCTX_INPROC_SERVER)?;
        let root = ui.ElementFromHandle(window)?;
        let button = by_class(&ui, &root, "MediaToolbarButtonView")?;
        if !default_action(window, &button, ROLE_SYSTEM_PUSHBUTTON, &button.CurrentName()?.to_string(), deadline)? {
            return Ok(());
        }
        for _ in 0..24 {
            std::thread::sleep(std::time::Duration::from_millis(12));
            let popup = GetForegroundWindow();
            if popup == window || popup.is_invalid() {
                continue;
            }
            if wins::pid(popup) != wins::pid(window) || GetAncestor(popup, GA_ROOTOWNER) != window {
                break;
            }
            let dialog = by_class(&ui, &ui.ElementFromHandle(popup)?, "MediaDialogView")?;
            if !follow_card(&ui, &dialog, popup, title, deadline).unwrap_or(false) && GetForegroundWindow() == popup {
                let _ = PostMessageW(Some(popup), WM_CLOSE, WPARAM(0), LPARAM(0));
            }
            break;
        }
    }
    Ok(())
}

pub fn find(windows: Vec<isize>, title: String, playing: bool, deadline: Instant) -> Receiver<Match> {
    let (tx, rx) = channel();
    util::thread("media tab", move || {
        let Ok(tabs) = collect(&windows, deadline) else { return };
        let key = normalize(&title);
        let target = unique(tabs.iter().map(|t| t.name.as_str()), &key, playing).map(|i| &tabs[i]);
        let window = match (target, windows.as_slice()) {
            (Some(t), _) => t.window,
            (None, [h]) if allow_card(&windows, tabs.iter().map(|t| t.name.as_str()), &key) => *h,
            _ => return,
        };
        let (confirm, ready) = channel();
        if tx.send(Match { window, confirm }).is_err() || ready.recv_timeout(deadline.saturating_duration_since(Instant::now())).is_err() {
            return;
        }
        let Some(tab) = target else {
            let _ = chrome_media(window, &title, deadline);
            return;
        };
        unsafe {
            let Ok(select) = tab.element.GetCurrentPatternAs::<IUIAutomationSelectionItemPattern>(UIA_SelectionItemPatternId) else { return };
            let Ok(name) = tab.element.CurrentName() else { return };
            if normalize(&name.to_string()) == tab.name && Instant::now() < deadline && wins::foreground() == window {
                let _ = select.Select();
            }
        }
    });
    rx
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn media_card_only_resolves_missing_titles_in_one_window() {
        let lookup = |windows: &[isize], names: &[&str]| allow_card(windows, names.iter().copied(), "song");
        assert!(lookup(&[4], &["localized page title"]));
        assert!(!lookup(&[4], &["song", "song - youtube"]));
        assert!(!lookup(&[4], &["song", "another - audio playing"]));
        assert!(!lookup(&[4, 5], &["localized page title"]));
        assert!(!lookup(&[4], &[]));
    }

    #[test]
    fn inaccessible_or_expired_windows_do_not_offer_a_selection() {
        for deadline in [Instant::now(), Instant::now() + std::time::Duration::from_secs(1)] {
            let result = find(vec![0], "missing".into(), false, deadline);
            assert!(matches!(result.recv_timeout(std::time::Duration::from_secs(2)), Err(std::sync::mpsc::RecvTimeoutError::Disconnected)));
        }
    }

    #[test]
    fn full_title_only_and_audio_must_not_contradict_it() {
        let title = normalize("  Test   Song ");
        let lookup = |names: &[&str]| unique(names.iter().copied(), &title, true);
        assert_eq!(lookup(&["test song live", "test song - youtube - audio playing"]), Some(1));
        assert_eq!(lookup(&["test song live"]), None);
        assert_eq!(lookup(&["test song", "test song - youtube"]), None);
        assert_eq!(lookup(&["test song", "other - audio playing"]), None);
        assert_eq!(lookup(&["test song - youtube - воспроизводится звук"]), Some(0));
        assert_eq!(unique(["test song", "other - audio playing"].into_iter(), &title, false), Some(0));
        assert_eq!(lookup(&[]), None);
    }
}
