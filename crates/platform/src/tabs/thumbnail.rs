//! Read only the current video's thumbnail from the local Chromium blockfile cache.
use crate::image::{self, Pixels};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

const HEADER: usize = 8192;

fn number(data: &[u8], offset: usize) -> Option<usize> {
    Some(u32::from_le_bytes(data.get(offset..offset + 4)?.try_into().ok()?) as usize)
}

fn body(dir: &Path, address: usize, len: usize) -> Option<Vec<u8>> {
    if !(32..=2 * 1024 * 1024).contains(&len) {
        return None;
    }
    let (file, offset) = match address >> 28 {
        8 => (format!("f_{:06x}", address & 0x0fff_ffff), 0),
        kind @ 10..=12 => {
            let block = [256, 1024, 4096][kind - 10];
            let count = 1 + ((address >> 24) & 3);
            if len > block * count {
                return None;
            }
            let index = (address >> 16) & 255;
            (format!("data_{index}"), HEADER + block * (address & 0xffff))
        }
        _ => return None,
    };
    let mut input = File::open(dir.join(file)).ok()?;
    input.seek(SeekFrom::Start(offset as u64)).ok()?;
    let mut bytes = vec![0; len];
    input.read_exact(&mut bytes).ok()?;
    Some(bytes)
}

fn entry(data: &[u8], urls: &[String]) -> Option<(usize, usize)> {
    // EntryStore: normal state, inline cache key, response body in stream 1.
    if number(data, 20)? != 0 || number(data, 36)? != 0 {
        return None;
    }
    let len = number(data, 32)?;
    if !(32..=927).contains(&len) {
        return None;
    }
    let key = std::str::from_utf8(data.get(96..96 + len)?).ok()?;
    let path = key.split_once('?').map_or(key, |(path, _)| path);
    if !urls.iter().any(|u| path.ends_with(u) && (path.len() == u.len() || path.as_bytes()[path.len() - u.len() - 1] == b' ')) {
        return None;
    }
    Some((number(data, 60)?, number(data, 44)?))
}

pub(super) fn cached(id: &str) -> Option<Pixels> {
    from_cache(id, r"Yandex\YandexBrowser\User Data\Default\Cache\Cache_Data")
}

pub(super) fn chrome(id: &str) -> Option<Pixels> {
    from_cache(id, r"Google\Chrome\User Data\Default\Cache\Cache_Data")
}

fn from_cache(id: &str, path: &str) -> Option<Pixels> {
    let base = std::env::var_os("LOCALAPPDATA")?;
    let dir = Path::new(&base).join(path);
    let file = File::open(dir.join("data_1")).ok()?;
    let mut data = Vec::new();
    file.take(HEADER as u64 + 256 * 65536).read_to_end(&mut data).ok()?;
    if number(&data, 0)? != 0xc104cac3 || number(&data, 12)? != 256 {
        return None;
    }
    let urls = ["vi/{}/hqdefault.jpg", "vi/{}/mqdefault.jpg", "vi_webp/{}/hqdefault.webp", "vi_webp/{}/mqdefault.webp", "vi_webp/{}/default.webp"]
        .map(|path| format!("https://i.ytimg.com/{}", path.replace("{}", id)));
    let mut best: Option<Pixels> = None;
    for start in (HEADER..data.len()).step_by(256) {
        let Some((address, len)) = entry(&data[start..], &urls) else { continue };
        let Some(bytes) = body(&dir, address, len) else { continue };
        let Ok(pixels) = image::decode(&bytes, 384) else { continue };
        if pixels.w >= 120 && pixels.w > pixels.h && best.as_ref().is_none_or(|p| p.w < pixels.w) {
            best = Some(pixels);
        }
    }
    best
}

#[test]
fn cache_key_must_match_the_exact_thumbnail() {
    let urls = ["https://i.ytimg.com/vi/abc_123-DEF/hqdefault.jpg".to_owned()];
    let mut data = [0u8; 256];
    let key = format!("prefix {}?s=1", urls[0]);
    data[32..36].copy_from_slice(&(key.len() as u32).to_le_bytes());
    data[96..96 + key.len()].copy_from_slice(key.as_bytes());
    assert_eq!(entry(&data, &urls), Some((0, 0)));
    let other = [urls[0].replace("abc_123-DEF", "abc_123-DEG")];
    assert_eq!(entry(&data, &other), None);
    assert!(body(Path::new(""), 0, 0).is_none());
    assert_eq!(entry(&data[..110], &urls), None);
    data[20] = 1;
    assert_eq!(entry(&data, &urls), None);
    data[20] = 0;
    data[104] = b'x';
    assert_eq!(entry(&data, &urls), None);
}
