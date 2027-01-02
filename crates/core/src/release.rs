//! New versions: what GitHub says about the newest one, and what is remembered from one run to the next.
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::fmt;

/// Where releases come from.
pub const REPO: &str = "hlyst21/smooth";
/// The file of a release that is the program.
const FILE: &str = "smooth.exe";
/// Nothing this program has a reason to be bigger than.
pub const LARGEST: u64 = 64 << 20;

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, PartialOrd, Ord)]
pub struct Version(pub u32, pub u32, pub u32, pub u32);
impl Version {
    /// Old profiles store just the upstream version. Revision zero is reserved for them.
    pub fn parse(s: &str) -> Option<Version> {
        fn number(part: &str) -> Option<u32> {
            let value = part.parse::<u32>().ok()?;
            (part == value.to_string()).then_some(value)
        }
        let s = s.strip_prefix('v').unwrap_or(s);
        let (base, revision) = match s.split_once("-fork.") {
            Some((base, n)) => (base, number(n).filter(|n| *n > 0)?),
            None => (s, 0),
        };
        let mut n = base.split('.');
        let v = Version(number(n.next()?)?, number(n.next()?)?, number(n.next()?)?, revision);
        n.next().is_none().then_some(v)
    }
    /// The one that is running.
    pub fn own() -> Version {
        Version::parse(env!("CARGO_PKG_VERSION")).unwrap_or_default()
    }
}
impl fmt::Display for Version {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        write!(f, "{}.{}.{}", self.0, self.1, self.2)?;
        if self.3 != 0 {
            write!(f, "-fork.{}", self.3)?;
        }
        Ok(())
    }
}

#[derive(Clone, Debug, PartialEq)]
pub enum Note {
    Head(String),
    Item(String),
    Text(String),
}

#[derive(Clone, Debug, PartialEq)]
pub struct Release {
    pub version: Version,
    pub notes: Vec<Note>,
    /// Where the program can be fetched.
    pub url: String,
    pub size: u64,
    /// SHA-256 in small hexadecimal letters.
    pub sum: String,
    pub page: String,
}

/// The answer of `/repos/…/releases/latest`. A release that lacks anything needed to check the file is none.
pub fn read(json: &str) -> Option<Release> {
    let v: Value = serde_json::from_str(json).ok()?;
    let text = |v: &Value, k: &str| v.get(k).and_then(Value::as_str).unwrap_or("").to_string();
    if ["draft", "prerelease"].iter().any(|k| v.get(k).and_then(Value::as_bool) != Some(false)) {
        return None;
    }
    let file = v.get("assets")?.as_array()?.iter().find(|a| text(a, "name") == FILE)?;
    let digest = text(file, "digest").to_lowercase();
    let tag = text(&v, "tag_name");
    let version = Version::parse(tag.strip_prefix('v')?)?;
    if version.3 == 0 || tag != format!("v{version}") {
        return None;
    }
    let r = Release {
        version,
        notes: notes(&text(&v, "body")),
        url: text(file, "browser_download_url"),
        size: file.get("size")?.as_u64()?,
        sum: digest.strip_prefix("sha256:")?.into(),
        page: text(&v, "html_url"),
    };
    let ours = r.url == format!("https://github.com/{REPO}/releases/download/{tag}/{FILE}")
        && text(file, "url").strip_prefix(&format!("https://api.github.com/repos/{REPO}/releases/assets/")).is_some_and(|id| !id.is_empty() && id.bytes().all(|b| b.is_ascii_digit()))
        && r.page == format!("https://github.com/{REPO}/releases/tag/{tag}");
    let whole = r.sum.len() == 64 && r.sum.bytes().all(|b| b.is_ascii_hexdigit()) && (1..=LARGEST).contains(&r.size);
    (ours && whole).then_some(r)
}

/// The Markdown of a release as plain lines.
fn notes(md: &str) -> Vec<Note> {
    let mut v: Vec<Note> = vec![];
    // Whether the next line still belongs to the last one.
    let mut on = false;
    for l in md.lines().map(str::trim) {
        if l.is_empty() || l.starts_with("<!--") {
            on = false;
        } else if l.starts_with('#') {
            v.push(Note::Head(plain(l.trim_start_matches('#'))));
            on = false;
        } else if let Some(t) = l.strip_prefix("- ").or(l.strip_prefix("* ")) {
            v.push(Note::Item(plain(t)));
            on = true;
        } else if let (true, Some(Note::Item(t) | Note::Text(t))) = (on, v.last_mut()) {
            *t = format!("{t} {}", plain(l));
        } else {
            v.push(Note::Text(plain(l)));
            on = true;
        }
    }
    v.retain(|n| !matches!(n, Note::Head(t) | Note::Item(t) | Note::Text(t) if t.is_empty()));
    v.truncate(60);
    v
}
/// Without the signs that make words bold, and with links reduced to their words.
fn plain(s: &str) -> String {
    let mut out = String::new();
    let mut rest = s;
    while let Some(a) = rest.find('[') {
        let Some(b) = rest[a + 1..].find("](").map(|b| a + 1 + b) else { break };
        if let Some(inner) = rest[a + 1..b].rfind('[') {
            out += &rest[..a + 1 + inner];
            rest = &rest[a + 1 + inner..];
            continue;
        }
        let Some(c) = rest[b + 2..].find(')').map(|c| b + 2 + c) else { break };
        out += &rest[..a];
        out += &rest[a + 1..b];
        rest = &rest[c + 1..];
    }
    out += rest;
    out.replace("**", "").replace('`', "").trim().chars().take(400).collect()
}

/// Kept in `update.json`.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Memory {
    /// The version that ran last.
    pub ran: String,
    /// The newest one the user was told about.
    pub told: String,
    /// One that did not start and was taken back.
    pub failed: String,
}
#[derive(Clone, Debug, PartialEq)]
pub enum News {
    Updated,
    Failed(String),
}
impl Memory {
    /// Called once at every start: is there something to say about the version now running?
    pub fn begin(&mut self, own: Version) -> Option<News> {
        let was = Version::parse(&std::mem::replace(&mut self.ran, own.to_string()));
        match std::mem::take(&mut self.failed) {
            f if !f.is_empty() => Some(News::Failed(f)),
            _ => was.filter(|w| *w < own).map(|_| News::Updated),
        }
    }
    /// Whether this version is still news. It is only once.
    pub fn tell(&mut self, v: Version) -> bool {
        let new = Version::parse(&self.told).is_none_or(|t| t < v);
        if new {
            self.told = v.to_string();
        }
        new
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn answer(change: impl Fn(&mut Value)) -> Option<Release> {
        let mut v = serde_json::json!({
            "tag_name": "v0.3.0-fork.1", "draft": false, "prerelease": false, "html_url": "https://github.com/hlyst21/smooth/releases/tag/v0.3.0-fork.1",
            "body": "## New\r\n\r\n- **Updates** from the [program](https://x.y/z) itself,\r\n  with `notes`\r\n* Second\r\n\r\nThanks!\r\n",
            "assets": [{
                "name": "smooth.exe", "size": 3000000, "digest": "sha256:BA7816BF8F01CFEA414140DE5DAE2223B00361A396177A9CB410FF61F20015AD",
                "url": "https://api.github.com/repos/hlyst21/smooth/releases/assets/1",
                "browser_download_url": "https://github.com/hlyst21/smooth/releases/download/v0.3.0-fork.1/smooth.exe",
            }],
        });
        change(&mut v);
        read(&v.to_string())
    }

    /// The fork publishes just smooth.exe.
    const OTHER: &str = "smooth-arm64.exe";

    #[test]
    fn versions() {
        let v = |s| Version::parse(s);
        assert_eq!(v("v0.2.10"), Some(Version(0, 2, 10, 0)));
        assert!(v("0.2.10") > v("0.2.9") && v("1.0.0") > v("0.99.99"));
        assert!(v("0.6.0-fork.10").unwrap() > v("0.6.0-fork.9").unwrap());
        assert!(v("0.6.1-fork.1").unwrap() > v("0.6.0-fork.10").unwrap());
        for bad in ["0.6.0-fork.0", "0.6.0-fork.01", "0.6.0-fork.1-beta", "", "v", "1.2", "1.2.3.4", "0.3.0-beta", "1.+2.3", "1.2.99999999999"] {
            assert_eq!(v(bad), None, "{bad}");
        }
        assert_eq!(Version::own().to_string(), env!("CARGO_PKG_VERSION"));
    }
    #[test]
    fn a_release() {
        let r = answer(|_| {}).unwrap();
        assert_eq!((r.version, r.size), (Version(0, 3, 0, 1), 3_000_000));
        assert!(r.sum.starts_with("ba7816bf"));
        assert_eq!(r.notes, [Note::Head("New".into()), Note::Item("Updates from the program itself, with notes".into()), Note::Item("Second".into()), Note::Text("Thanks!".into())]);
    }
    #[test]
    fn selects_only_the_fork_executable() {
        let r = answer(|v| {
            let mut other = v["assets"][0].clone();
            (other["name"], other["size"]) = (OTHER.into(), 1.into());
            v["assets"].as_array_mut().unwrap().insert(0, other);
        });
        assert_eq!(r.unwrap().size, 3_000_000);
    }
    /// Whatever cannot be checked, or comes from somewhere else, is not offered.
    #[test]
    fn not_a_release() {
        for tag in ["v0.3.0", "0.3.0-fork.1", "vv0.3.0-fork.1", "v0.3.0-fork.2"] {
            assert_eq!(answer(|v| v["tag_name"] = tag.into()), None);
        }
        assert_eq!(answer(|v| v["draft"] = true.into()), None);
        assert_eq!(answer(|v| v["prerelease"] = Value::Null), None);
        assert_eq!(answer(|v| v["html_url"] = "https://github.com/hlyst21/smooth/releases/tag/v0.3.0-fork.2".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["url"] = "https://api.github.com/repos/fursonek/smooth/releases/assets/1".into()), None);
        assert_eq!(answer(|v| v["prerelease"] = true.into()), None);
        assert_eq!(answer(|v| v["assets"][0]["name"] = OTHER.into()), None);
        assert_eq!(answer(|v| v["assets"][0]["digest"] = Value::Null), None);
        assert_eq!(answer(|v| v["assets"][0]["digest"] = "sha256:12".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["size"] = (1u64 << 40).into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = "https://github.com/fursonek/smooth/releases/download/v0.3.0-fork.1/smooth.exe".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = "https://github.com/hlyst21/smooth/releases/download/v0.3.0-fork.2/smooth.exe".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = "https://github.com/hlyst21/smooth-shell/releases/download/v0.3.0-fork.1/smooth.exe".into()), None);
        assert_eq!(answer(|v| v["assets"][0]["browser_download_url"] = "http://github.com/hlyst21/smooth/releases/download/v0.3.0-fork.1/smooth.exe".into()), None);
        assert_eq!(read(r#"{"message": "Not Found"}"#), None);
    }
    #[test]
    fn told_once() {
        let mut m = Memory::default();
        assert!(m.tell(Version(0, 3, 0, 0)) && !m.tell(Version(0, 3, 0, 0)) && !m.tell(Version(0, 2, 9, 0)) && m.tell(Version(0, 3, 1, 0)));
    }
    #[test]
    fn after_an_update() {
        let mut m = Memory::default();
        // The very first start is no update.
        assert_eq!(m.begin(Version(0, 2, 0, 0)), None);
        assert_eq!(m.begin(Version(0, 3, 0, 0)), Some(News::Updated));
        assert_eq!(m.begin(Version(0, 3, 0, 0)), None);
        // Back to an old one by hand.
        assert_eq!(m.begin(Version(0, 2, 0, 0)), None);
        m.failed = "0.3.1".into();
        assert_eq!(m.begin(Version(0, 2, 0, 0)), Some(News::Failed("0.3.1".into())));
        assert_eq!(m.begin(Version(0, 2, 0, 0)), None);
    }
    #[test]
    fn bracketed_text_before_a_link_is_kept() {
        assert_eq!(plain("[fix] see [notes](https://example.com)"), "[fix] see notes");
        assert_eq!(plain("[unclosed [link](https://example.com)"), "[unclosed link");
        assert_eq!(plain("[](https://example.com)"), "");
    }
}
