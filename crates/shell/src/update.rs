//! Updating. The new version is fetched, checked and tried before anything is replaced. The old file
//! stays next to it, and that old program watches over the first seconds of the new one: if it does not
//! start, the old version is restored once the new process has stopped.
use crate::jobs::{Link, Msg};
use crate::state::{Stage, Update};
use crate::{guard, win};
use smooth_core::i18n::tr;
use smooth_core::release::{self, Memory, Release, LARGEST, REPO};
use smooth_core::store;
use smooth_platform::util::{sha256, thread};
use smooth_platform::web;
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};
use windows::Win32::System::Threading::{CREATE_NEW_PROCESS_GROUP, CREATE_NO_WINDOW, DETACHED_PROCESS};

/// Local builds stay protected even if an existing profile requests updates.
pub const ENABLED: bool = cfg!(feature = "fork-updates");

/// What came of looking for a new version.
pub enum Answer {
    Newest(Release),
    /// There is no release, or none this program could use.
    Nothing,
    Silence,
}

/// What is remembered between two runs.
pub fn memory_file() -> PathBuf {
    crate::app::file("update.json")
}
fn exe() -> PathBuf {
    std::env::current_exe().unwrap_or_default()
}
/// The files next to the program that updating needs: the one to come and the one before.
fn new(exe: &Path) -> PathBuf {
    exe.with_extension("new.exe")
}
fn old(exe: &Path) -> PathBuf {
    exe.with_extension("old.exe")
}
/// Once nobody needs them any more.
pub fn clean() {
    clean_beside(&exe());
}
pub fn clean_beside(exe: &Path) {
    for f in [new(exe), old(exe)] {
        let _ = std::fs::remove_file(f);
    }
}

impl Update {
    pub fn check_on_tick(&self, link: &Link, automatic: bool) -> bool {
        automatic && !self.busy() && look(link)
    }

    pub fn check_now(&mut self, link: &Link) -> bool {
        if self.busy() || !look(link) {
            return false;
        }
        self.stage = Stage::Looking;
        true
    }

    /// Only the "Update now" action starts a download. A check merely reports the release.
    pub fn install(&mut self, link: &Link, trial: bool) -> bool {
        let Some(r) = self.confirm() else { return false };
        fetch(link, r, trial);
        true
    }

    fn confirm(&mut self) -> Option<Release> {
        if self.busy() {
            return None;
        }
        let r = self.newer()?.clone();
        self.stage = Stage::Fetching(0.0);
        Some(r)
    }
}

fn look(link: &Link) -> bool {
    if !ENABLED {
        return false;
    }
    let link = link.clone();
    thread("update", move || {
        link.send(Msg::Release(latest(web::get)));
    });
    true
}

fn latest(get: impl FnOnce(&str) -> windows::core::Result<String>) -> Answer {
    match get(&format!("https://api.github.com/repos/{REPO}/releases/latest")) {
        Ok(t) => release::read(&t).map_or(Answer::Nothing, Answer::Newest),
        Err(e) if web::missing(&e) => Answer::Nothing,
        Err(_) => Answer::Silence,
    }
}

/// Fetch it and put it in place. When that has worked, this program only has to end.
fn fetch(link: &Link, r: Release, trial: bool) {
    if !ENABLED {
        return;
    }
    let link = link.clone();
    thread("update", move || {
        let done = bytes(&link, &r).and_then(|b| replace(&exe(), &b, &r, trial));
        link.send(Msg::Updated(done));
    });
}
fn bytes(link: &Link, r: &Release) -> Result<Vec<u8>, String> {
    let mut told = 0;
    let part = |n: usize| {
        let p = (n as u64 * 100 / r.size.max(1)).min(100);
        if p >= told + 2 {
            told = p;
            link.send(Msg::Fetched(p as f32 / 100.0));
        }
    };
    verify(r, web::fetch(&r.url, LARGEST as usize, part))
}

fn verify(r: &Release, result: windows::core::Result<Vec<u8>>) -> Result<Vec<u8>, String> {
    let b = result.map_err(|e| e.message())?;
    if b.len() as u64 != r.size || sha256(&b) != r.sum {
        return Err(tr("What arrived is not what was published").into());
    }
    Ok(b)
}

fn replace(exe: &Path, bytes: &[u8], r: &Release, trial: bool) -> Result<(), String> {
    if !ENABLED {
        return Err(tr("Self-update disabled").into());
    }
    replace_file(exe, bytes, r, trial, says)
}

fn replace_file(exe: &Path, bytes: &[u8], r: &Release, trial: bool, says: impl FnOnce(&Path) -> Option<String>) -> Result<(), String> {
    let (new, old) = (new(exe), old(exe));
    let write = || {
        use std::io::Write;
        let mut f = std::fs::File::create(&new)?;
        f.write_all(bytes)?;
        f.sync_all()
    };
    // A folder that belongs to administrators, for example.
    write().map_err(|e| format!("{} {e}", tr("Smooth cannot change its own file:")))?;
    if says(&new).as_deref() != Some(&format!("{} {}", smooth_core::APP, r.version)) {
        let _ = std::fs::remove_file(&new);
        return Err(tr("The new version does not start on this computer").into());
    }
    make_room(&old, Duration::from_secs(30));
    swap_exe(exe, &new, &old).map_err(|e| format!("{} {e}", tr("Smooth cannot change its own file:")))?;
    let mut c = Command::new(&old);
    c.args(["--handover", &std::process::id().to_string(), &r.version.to_string()]).args(trial.then_some("--try"));
    c.creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0).spawn().map(drop).map_err(|e| {
        let _ = swap_exe(exe, &old, &new);
        e.to_string()
    })
}
/// Windows lets a running program be renamed, but not overwritten.
fn swap_exe(exe: &Path, replacement: &Path, backup: &Path) -> std::io::Result<()> {
    std::fs::rename(exe, backup)?;
    std::fs::rename(replacement, exe).inspect_err(|_| drop(std::fs::rename(backup, exe)))
}
/// Right after an update the program before it still watches over this one, and Windows keeps the file of whatever is running.
fn make_room(old: &Path, time: Duration) {
    let since = Instant::now();
    while std::fs::remove_file(old).is_err() && old.exists() && since.elapsed() < time {
        std::thread::sleep(Duration::from_millis(200));
    }
}
/// What a program answers to `--version`, if it does so within a moment.
fn says(exe: &Path) -> Option<String> {
    let mut p = Command::new(exe).arg("--version").stdin(Stdio::null()).stdout(Stdio::piped()).stderr(Stdio::null()).creation_flags(CREATE_NO_WINDOW.0).spawn().ok()?;
    // Whoever looks for viruses wants to see a new program first, and may take a while.
    let end = wait(&mut p, Duration::from_secs(20));
    if end.is_none() {
        let _ = p.kill();
    }
    let out = p.wait_with_output().ok()?;
    end.filter(|ok| *ok).map(|_| String::from_utf8_lossy(&out.stdout).trim().to_string())
}
/// `Some(true)`: it has ended well. `None`: it is still running after that time.
fn wait(p: &mut Child, time: Duration) -> Option<bool> {
    let since = Instant::now();
    loop {
        if let Ok(Some(s)) = p.try_wait() {
            return Some(s.success());
        }
        let left = time.saturating_sub(since.elapsed());
        if left.is_zero() {
            return None;
        }
        std::thread::sleep(left.min(Duration::from_millis(50)));
    }
}

/// smooth.old.exe → smooth.exe. Check before even waiting for another process.
fn handover_target(me: &Path) -> Option<PathBuf> {
    if !ENABLED {
        return None;
    }
    let exe = me.with_extension("").with_extension("exe");
    (exe != me).then_some(exe)
}

/// The old program, started under its new name: wait for the running copy to end, start the new one,
/// and take its place again if it ends badly or never gets anywhere.
pub fn hand_over(pid: u32, version: &str, args: &[String]) {
    let me = exe();
    let Some(exe) = handover_target(&me) else { return };
    if !guard::ended(pid, Duration::from_secs(20)) {
        smooth_platform::wins::end(pid);
        guard::ended(pid, Duration::from_secs(5));
    }
    let start = || Command::new(&exe).args(args).creation_flags(CREATE_NEW_PROCESS_GROUP.0 | DETACHED_PROCESS.0).spawn();
    watch_update(&exe, &me, start, wait, win::there, Child::kill, || {
        let mut m: Memory = store::load(&memory_file());
        m.failed = version.into();
        let _ = store::save(&memory_file(), &m);
    });
}

fn watch_update<P>(
    exe: &Path,
    previous: &Path,
    mut start: impl FnMut() -> std::io::Result<P>,
    mut wait: impl FnMut(&mut P, Duration) -> Option<bool>,
    ready: impl FnOnce() -> bool,
    kill: impl FnOnce(&mut P) -> std::io::Result<()>,
    mark_failed: impl FnOnce(),
) {
    if let Ok(mut p) = start() {
        match wait(&mut p, Duration::from_secs(20)) {
            // Somebody may have closed it already.
            Some(true) => return,
            Some(false) => (),
            None if ready() => return,
            None => {
                // Even a failed kill can race with exit. Only a confirmed exit permits rollback.
                let _ = kill(&mut p);
                if wait(&mut p, Duration::from_secs(5)).is_none() {
                    return;
                }
            }
        }
    }
    // Its guard may still be busy with the taskbar, so the file can be renamed but not deleted.
    let _ = std::fs::remove_file(new(exe));
    if swap_exe(exe, previous, &new(exe)).is_ok() {
        mark_failed();
        let _ = start();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(not(feature = "fork-updates"))]
    use std::sync::mpsc::TryRecvError;

    fn published() -> Release {
        let answer = latest(|url| {
            assert_eq!(url, "https://api.github.com/repos/hlyst21/smooth/releases/latest");
            Ok(serde_json::json!({
                "tag_name": "v9.9.9-fork.1", "draft": false, "prerelease": false,
                "html_url": "https://github.com/hlyst21/smooth/releases/tag/v9.9.9-fork.1",
                "assets": [{
                    "name": "smooth.exe", "size": 3, "digest": format!("sha256:{}", sha256(b"abc")),
                    "url": "https://api.github.com/repos/hlyst21/smooth/releases/assets/1",
                    "browser_download_url": "https://github.com/hlyst21/smooth/releases/download/v9.9.9-fork.1/smooth.exe",
                }],
            })
            .to_string())
        });
        let Answer::Newest(r) = answer else { panic!("expected a release") };
        r
    }

    #[test]
    fn unavailable_releases_and_incomplete_downloads() {
        let http = |code: i32| windows::core::Error::new(windows::core::HRESULT(0x8019_0000u32 as i32 | code), format!("HTTP {code}"));
        assert!(matches!(latest(|_| Err(http(404))), Answer::Nothing));
        assert!(matches!(latest(|_| Err(http(403))), Answer::Silence));
        let r = published();
        assert_eq!(verify(&r, Err(http(404))).unwrap_err(), "HTTP 404");
        assert!(verify(&Release { size: 4, ..r.clone() }, Ok(b"abc".to_vec())).is_err());
        assert!(verify(&r, Ok(b"abd".to_vec())).is_err());
        assert_eq!(verify(&r, Ok(b"abc".to_vec())).unwrap(), b"abc");
    }

    #[cfg(not(feature = "fork-updates"))]
    #[test]
    fn local_build_does_not_start_update_workers() {
        let (link, rx) = Link::new(0);
        let mut state = Update::default();
        // Even a stale recurring tick with automatic checks enabled must not rearm.
        assert!(!state.check_on_tick(&link, true));
        assert!(!state.check_on_tick(&link, true));
        assert!(!state.check_now(&link));
        assert_eq!(state.stage, Stage::Rest);
        assert!(state.newer().is_none());
        let r = published();
        state.release = Some(r.clone());
        assert!(state.newer().is_none());
        assert!(!state.install(&link, false));
        assert_eq!(state.stage, Stage::Rest);
        fetch(&link, r, false);
        drop(link);
        // A running worker would still hold a sender, a finished one would have sent a message.
        assert!(matches!(rx.try_recv(), Err(TryRecvError::Disconnected)));
    }

    #[cfg(not(feature = "fork-updates"))]
    #[test]
    fn local_build_rejects_replacement_before_staging() {
        let dir = std::env::temp_dir().join(format!("smooth-local-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let bytes = std::fs::read(&exe).unwrap();
        let r = Release { size: bytes.len() as u64, sum: sha256(&bytes), ..published() };
        std::fs::write(new(&exe), b"untouched").unwrap();
        assert_eq!(replace(&exe, &bytes, &r, false).unwrap_err(), "Self-update disabled");
        assert_eq!(std::fs::read(new(&exe)).unwrap(), b"untouched");
        assert!(std::fs::read(&exe).unwrap() == bytes);
        assert!(!old(&exe).exists());
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[cfg(feature = "fork-updates")]
    #[test]
    fn public_build_only_offers_newer_revisions() {
        let own = release::Version::own();
        let mut state = Update::default();
        let mut r = Release { version: own, ..published() };
        state.release = Some(r.clone());
        assert!(state.newer().is_none());
        assert!(state.confirm().is_none());
        r.version.3 += 1;
        state.release = Some(r.clone());
        assert_eq!(state.newer(), Some(&r));
        assert_eq!(state.stage, Stage::Rest);
        assert_eq!(state.confirm(), Some(r.clone()));
        assert_eq!(state.stage, Stage::Fetching(0.0));
        assert!(state.confirm().is_none());
        r.version.3 = 0;
        state.release = Some(r);
        assert!(state.newer().is_none());
    }

    #[test]
    fn names_of_the_files() {
        let exe = Path::new(r"C:\Some.folder\smooth.exe");
        assert_eq!(new(exe), Path::new(r"C:\Some.folder\smooth.new.exe"));
        assert_eq!(handover_target(&old(exe)).as_deref(), cfg!(feature = "fork-updates").then_some(exe));
        assert_eq!(handover_target(exe), None);
    }
    #[test]
    fn a_hung_update_must_exit_before_rollback() {
        let dir = std::env::temp_dir().join(format!("smooth-hung-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        for (kill_ok, exited) in [(false, false), (true, false), (false, true), (true, true)] {
            std::fs::write(&exe, "current").unwrap();
            std::fs::write(old(&exe), "previous").unwrap();
            std::fs::write(new(&exe), "staged").unwrap();
            let mut starts = Vec::new();
            let mut waits = Vec::new();
            let mut failed = false;
            let mut killed = false;
            watch_update(
                &exe,
                &old(&exe),
                || {
                    starts.push(std::fs::read_to_string(&exe)?);
                    Ok(())
                },
                |_, time| {
                    waits.push(time);
                    (waits.len() == 2 && exited).then_some(false)
                },
                || false,
                |_| {
                    killed = true;
                    if kill_ok {
                        Ok(())
                    } else {
                        Err(std::io::ErrorKind::PermissionDenied.into())
                    }
                },
                || failed = true,
            );
            assert!(killed);
            assert_eq!(waits, [Duration::from_secs(20), Duration::from_secs(5)]);
            assert_eq!(failed, exited);
            if exited {
                assert_eq!(starts, ["current", "previous"]);
                assert_eq!(std::fs::read_to_string(&exe).unwrap(), "previous");
                assert_eq!(std::fs::read_to_string(new(&exe)).unwrap(), "current");
                assert!(!old(&exe).exists());
            } else {
                assert_eq!(starts, ["current"]);
                assert_eq!(std::fs::read_to_string(&exe).unwrap(), "current");
                assert_eq!(std::fs::read_to_string(old(&exe)).unwrap(), "previous");
                assert_eq!(std::fs::read_to_string(new(&exe)).unwrap(), "staged");
            }
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_ready_update_and_a_failed_rename_do_not_restart_the_new_version() {
        use std::os::windows::fs::OpenOptionsExt;
        let dir = std::env::temp_dir().join(format!("smooth-restart-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        std::fs::write(&exe, "current").unwrap();
        std::fs::write(old(&exe), "previous").unwrap();
        for exit in [None, Some(true), Some(false)] {
            std::fs::write(new(&exe), "staged").unwrap();
            let held = (exit == Some(false)).then(|| std::fs::OpenOptions::new().read(true).share_mode(0).open(old(&exe)).unwrap());
            let mut starts = 0;
            watch_update(
                &exe,
                &old(&exe),
                || {
                    starts += 1;
                    Ok(())
                },
                |_, _| exit,
                || true,
                |_| panic!("unexpected kill"),
                || panic!("unexpected rollback"),
            );
            drop(held);
            assert_eq!(starts, 1);
            assert_eq!(std::fs::read_to_string(&exe).unwrap(), "current");
            assert_eq!(std::fs::read_to_string(old(&exe)).unwrap(), "previous");
            assert_eq!(new(&exe).exists(), exit != Some(false));
        }
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn a_failed_handover_keeps_the_program_at_its_original_path() {
        let dir = std::env::temp_dir().join(format!("smooth-handover-{}", std::process::id()));
        std::fs::create_dir(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        std::fs::write(&exe, "current").unwrap();
        assert!(swap_exe(&exe, &old(&exe), &new(&exe)).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "current");
        assert!(!new(&exe).exists());
        std::fs::write(old(&exe), "previous").unwrap();
        swap_exe(&exe, &old(&exe), &new(&exe)).unwrap();
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "previous");
        assert_eq!(std::fs::read_to_string(new(&exe)).unwrap(), "current");
        std::fs::remove_dir_all(dir).unwrap();
    }

    /// Two updates in a row: the second one waits for the watch of the first to end.
    #[test]
    fn waits_for_a_file_in_use() {
        use std::os::windows::fs::OpenOptionsExt;
        let old = std::env::temp_dir().join(format!("smooth-room-{}.exe", std::process::id()));
        std::fs::write(&old, "the one before").unwrap();
        let held = std::fs::OpenOptions::new().read(true).share_mode(0).open(&old).unwrap();
        make_room(&old, Duration::from_millis(100));
        assert!(old.exists());
        let t = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(300));
            drop(held);
        });
        make_room(&old, Duration::from_secs(20));
        assert!(!old.exists());
        t.join().unwrap();
    }
    /// Something that is not the program must leave the running one alone.
    #[test]
    fn a_wrong_file_changes_nothing() {
        let dir = std::env::temp_dir().join(format!("smooth-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("smooth.exe");
        std::fs::write(&exe, "the old one").unwrap();
        let r = published();
        assert!(replace_file(&exe, b"not a program", &r, false, says).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old one");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert!(replace_file(&exe, b"abc", &r, false, |_| Some("Smooth 9.9.9-fork.2".into())).is_err());
        assert_eq!(std::fs::read_to_string(&exe).unwrap(), "the old one");
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        std::fs::remove_dir_all(dir).unwrap();
    }
}
