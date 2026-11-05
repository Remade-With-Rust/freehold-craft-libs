//! The same pack in a browser: fetched from the tool's own origin, a script at a time (FH-9, FH-24).
//!
//! A browser has no folder to read and no `FREEHOLD_FONT_PACK`. The page is opened with
//! `?fonts=/fonts/`, naming a read-only copy of the pack on its own origin, laid out like the folder
//! ([`crate::ENV`]). Without that parameter nothing here runs and the tool behaves as it always did.
//! The host checks the pack as a whole. Each face is also checked against its manifest line here,
//! because a tool's font parser may panic on bytes that aren't a font.
//!
//! Only the manifests are read at start. A tool calls [`want`] with a character none of its fonts
//! has, and the faces for that character's script are fetched once. [`take_arrived`] hands them to
//! the tool, which adds them to its fonts and lays out again.
//!
//! Invariants:
//! - Requests stay on the page's origin: [`checked_path`] takes a path, never a URL, and a manifest
//!   can't point outside the pack.
//! - A face that can't be had, or whose bytes don't match the manifest, is logged and reported once
//!   through [`take_missing`]. The tool carries on as it would without it.
//! - Loading a font changes nothing in a document: this module knows nothing about documents.

use std::cell::RefCell;

use sha2::{Digest as _, Sha256};

use crate::{Face, inside, leak};
#[cfg(target_arch = "wasm32")]
use crate::{MANIFESTS, MAX_FACE_BYTES};

/// The script emoji are reported under. The pack has no colour face.
pub const EMOJI: &str = "Zsye";

/// The path a page was given, if it's a plain absolute path on this origin. Always ends in `/`.
pub fn checked_path(given: &str) -> Option<String> {
    let safe = given.starts_with('/')
        && !given.starts_with("//")
        && !given.contains(['\\', ':', '?', '#'])
        && given.split('/').all(|part| part != ".." && part != ".");
    safe.then(|| if given.ends_with('/') { given.to_string() } else { format!("{given}/") })
}

/// The ISO 15924 script a font is needed for, for a character outside Latin, Greek and Cyrillic.
pub fn script_of(c: char) -> Option<&'static str> {
    Some(match c as u32 {
        0..=0x058F | 0x2000..=0x206F => return None,
        0x0590..=0x05FF | 0xFB1D..=0xFB4F => "Hebr",
        0x0600..=0x07BF | 0x08A0..=0x08FF | 0xFB50..=0xFDFF | 0xFE70..=0xFEFF => "Arab",
        0x0900..=0x097F | 0xA8E0..=0xA8FF => "Deva",
        0x0980..=0x09FF => "Beng",
        0x0A00..=0x0A7F => "Guru",
        0x0A80..=0x0AFF => "Gujr",
        0x0B00..=0x0B7F => "Orya",
        0x0B80..=0x0BFF => "Taml",
        0x0C00..=0x0C7F => "Telu",
        0x0C80..=0x0CFF => "Knda",
        0x0D00..=0x0D7F => "Mlym",
        0x0D80..=0x0DFF => "Sinh",
        0x0E00..=0x0E7F => "Thai",
        0x0E80..=0x0EFF => "Laoo",
        0x0F00..=0x0FFF => "Tibt",
        0x1000..=0x109F => "Mymr",
        0x10A0..=0x10FF | 0x2D00..=0x2D2F => "Geor",
        0x1100..=0x11FF | 0x3130..=0x318F | 0xA960..=0xA97F | 0xAC00..=0xD7FF => "Hang",
        0x1200..=0x139F => "Ethi",
        0x1780..=0x17FF => "Khmr",
        0x1800..=0x18AF => "Mong",
        0x3040..=0x30FF | 0x31F0..=0x31FF | 0xFF66..=0xFF9F => "Jpan",
        0x2E80..=0x2FDF | 0x3000..=0x303F | 0x3100..=0x312F | 0x3400..=0x4DBF | 0x4E00..=0x9FFF | 0xF900..=0xFAFF | 0xFF00..=0xFF65 | 0x20000..=0x3FFFF => "Hans",
        0x1F000..=0x1FAFF => EMOJI,
        0x2100..=0x2BFF => "Zsym",
        _ => return None,
    })
}

/// Whether a font marked `tag` is meant for `script`.
fn serves(tag: &str, script: &str) -> bool {
    tag == script
        || match script {
            "Hans" => tag == "Hani",
            "Hang" => tag == "Kore",
            _ => false,
        }
}

/// A line of a manifest, in manifest order.
struct Entry {
    family: String,
    style: String,
    file: String,
    scripts: Vec<String>,
    sha256: String,
    started: bool,
}

/// What to do with what's wanted, kept apart from the browser so it can be tested anywhere.
#[derive(Default)]
struct Loader {
    entries: Vec<Entry>,
    manifests_read: bool,
    wanted: Vec<String>,
    arrived: Vec<&'static Face>,
    /// In manifest order, so what's chosen doesn't depend on what arrived first.
    loaded: Vec<(usize, &'static Face)>,
    missing: Vec<String>,
    reported: Vec<String>,
}

impl Loader {
    /// A script is needed. Returns the manifest lines to fetch now.
    fn want(&mut self, script: &str) -> Vec<usize> {
        if self.wanted.iter().any(|s| s == script) {
            return Vec::new();
        }
        self.wanted.push(script.to_string());
        if self.manifests_read { self.plan(script) } else { Vec::new() }
    }

    fn plan(&mut self, script: &str) -> Vec<usize> {
        let serving: Vec<usize> =
            self.entries.iter().enumerate().filter(|(_, e)| e.scripts.iter().any(|t| serves(t, script))).map(|(i, _)| i).collect();
        if serving.is_empty() {
            log::warn!("font pack: no face for {script}");
            self.report(script);
        }
        serving
            .into_iter()
            .filter(|&i| {
                let start = !self.entries[i].started;
                self.entries[i].started = true;
                start
            })
            .collect()
    }

    /// The manifests' text, or `None` if the first couldn't be read, less the families the tool
    /// doesn't use. Returns the lines to fetch for what was wanted before they came.
    fn manifests(&mut self, texts: &[Option<String>], barred: fn(&str) -> bool) -> Vec<usize> {
        self.manifests_read = true;
        if texts.first().is_none_or(Option::is_none) {
            log::warn!("font pack: no manifest");
        }
        self.entries = texts.iter().flatten().flat_map(|text| text.lines()).filter_map(entry).filter(|e| !barred(&e.family)).collect();
        let wanted = self.wanted.clone();
        wanted.iter().flat_map(|script| self.plan(script)).collect()
    }

    fn face_arrived(&mut self, index: usize, bytes: Vec<u8>) {
        let Some(entry) = self.entries.get(index) else { return };
        if !format!("{:x}", Sha256::digest(&bytes)).eq_ignore_ascii_case(&entry.sha256) {
            self.face_failed(index, "its bytes don't match the manifest");
            return;
        }
        let scripts: Vec<&'static str> = entry.scripts.iter().map(|s| leak(s)).collect();
        // These live for the rest of the page, and each file is fetched once.
        let face: &'static Face = Box::leak(Box::new(Face { family: leak(&entry.family), style: leak(&entry.style), scripts: Vec::leak(scripts), bytes: Vec::leak(bytes) }));
        let at = self.loaded.partition_point(|(i, _)| *i < index);
        self.loaded.insert(at, (index, face));
        self.arrived.push(face);
    }

    fn face_failed(&mut self, index: usize, why: &str) {
        let Some(entry) = self.entries.get(index) else { return };
        log::warn!("font pack: {}: {why}", entry.file);
        let scripts = entry.scripts.clone();
        for script in self.wanted.clone() {
            if scripts.iter().any(|t| serves(t, &script)) {
                self.report(&script);
            }
        }
    }

    fn report(&mut self, script: &str) {
        if !self.reported.iter().any(|s| s == script) {
            self.reported.push(script.to_string());
            self.missing.push(script.to_string());
        }
    }

    fn face_for(&self, script: &str) -> Option<&'static Face> {
        self.loaded.iter().map(|(_, face)| *face).find(|face| face.scripts.iter().any(|t| serves(t, script)))
    }
}

/// `family | style | file | scripts | licence | licence file | sha256 | source`. Anything unusable is
/// logged and skipped.
fn entry(line: &str) -> Option<Entry> {
    let line = line.trim();
    if line.is_empty() || line.starts_with('#') {
        return None;
    }
    let mut fields = line.split('|').map(str::trim);
    let (Some(family), Some(style), Some(file), Some(scripts)) = (fields.next(), fields.next(), fields.next(), fields.next()) else {
        log::warn!("font pack: skipping a line with too few fields: {line}");
        return None;
    };
    if !inside(file) {
        log::warn!("font pack: skipping {file}: it isn't inside the pack");
        return None;
    }
    let Some(sha256) = fields.nth(2).filter(|sum| !sum.is_empty()) else {
        log::warn!("font pack: skipping {file}: it has no digest to check");
        return None;
    };
    let scripts = scripts.split(',').map(str::trim).filter(|s| !s.is_empty()).map(str::to_string).collect();
    Some(Entry { family: family.to_string(), style: style.to_string(), file: file.to_string(), scripts, sha256: sha256.to_string(), started: false })
}

#[derive(Default)]
struct Page {
    /// The pack's path, once the page has been given one.
    base: Option<String>,
    loader: Loader,
    #[cfg_attr(not(target_arch = "wasm32"), allow(dead_code))]
    wake: Option<Box<dyn Fn()>>,
}

thread_local! {
    static PAGE: RefCell<Page> = RefCell::default();
}

/// Whether this page was given a pack.
pub fn active() -> bool {
    PAGE.with(|page| page.borrow().base.is_some())
}

/// A font is needed for `c`. Its script's faces are fetched if they haven't been. Costs almost
/// nothing without a pack, and can be called from any code that finds a character it can't draw.
pub fn want(c: char) {
    if !active() {
        return;
    }
    let Some(script) = script_of(c) else { return };
    let fetch = PAGE.with(|page| page.borrow_mut().loader.want(script));
    fetch_faces(fetch);
}

/// The faces that came since the last call, to add to the tool's fonts.
pub fn take_arrived() -> Vec<&'static Face> {
    PAGE.with(|page| std::mem::take(&mut page.borrow_mut().loader.arrived))
}

/// The scripts that turned out unavailable since the last call. Each is reported once.
pub fn take_missing() -> Vec<String> {
    PAGE.with(|page| std::mem::take(&mut page.borrow_mut().loader.missing))
}

/// A face already here for `c`, for a tool whose fonts were rebuilt after it arrived.
pub fn loaded_for(c: char) -> Option<&'static Face> {
    let script = script_of(c)?;
    PAGE.with(|page| page.borrow().loader.face_for(script))
}

#[cfg(not(target_arch = "wasm32"))]
fn fetch_faces(_: Vec<usize>) {}

/// Start reading the pack at `path` ([`checked_path`]). `barred` names families this tool doesn't
/// use, the same ones it refuses from a pack on the desktop. `wake` asks the tool for a frame.
#[cfg(target_arch = "wasm32")]
pub fn start(path: String, barred: fn(&str) -> bool, wake: impl Fn() + 'static) {
    PAGE.with(|page| {
        let mut page = page.borrow_mut();
        page.base = Some(path.clone());
        page.wake = Some(Box::new(wake));
    });
    wasm_bindgen_futures::spawn_local(async move {
        let mut texts = Vec::new();
        for manifest in MANIFESTS {
            let text = fetch(&format!("{path}{manifest}")).await.ok().and_then(|bytes| String::from_utf8(bytes).ok());
            texts.push(text);
        }
        let plan = PAGE.with(|page| page.borrow_mut().loader.manifests(&texts, barred));
        fetch_faces(plan);
        wake_tool();
    });
}

#[cfg(target_arch = "wasm32")]
fn fetch_faces(lines: Vec<usize>) {
    for index in lines {
        let Some(url) = PAGE.with(|page| {
            let page = page.borrow();
            Some(format!("{}{}", page.base.as_ref()?, page.loader.entries.get(index)?.file))
        }) else {
            continue;
        };
        wasm_bindgen_futures::spawn_local(async move {
            let got = fetch(&url).await;
            PAGE.with(|page| {
                let loader = &mut page.borrow_mut().loader;
                match got {
                    Ok(bytes) if bytes.len() as u64 <= MAX_FACE_BYTES => loader.face_arrived(index, bytes),
                    Ok(_) => loader.face_failed(index, "too large"),
                    Err(why) => loader.face_failed(index, &why),
                }
            });
            wake_tool();
        });
    }
}

#[cfg(target_arch = "wasm32")]
fn wake_tool() {
    PAGE.with(|page| {
        if let Some(wake) = &page.borrow().wake {
            wake();
        }
    });
}

#[cfg(target_arch = "wasm32")]
async fn fetch(url: &str) -> Result<Vec<u8>, String> {
    use wasm_bindgen::JsCast as _;
    let js = |e: wasm_bindgen::JsValue| format!("{e:?}");
    let window = web_sys::window().ok_or("no window")?;
    let response = wasm_bindgen_futures::JsFuture::from(window.fetch_with_str(url)).await.map_err(js)?;
    let response: web_sys::Response = response.dyn_into().map_err(|_| "not a response")?;
    if !response.ok() {
        return Err(format!("HTTP {}", response.status()));
    }
    let buffer = wasm_bindgen_futures::JsFuture::from(response.array_buffer().map_err(js)?).await.map_err(js)?;
    Ok(js_sys::Uint8Array::new(&buffer).to_vec())
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = "# comment\n\
        Jp | Regular | fonts/jp.ttf | Jpan,Latn | OFL | OFL.txt | SUM | source\n\
        Sc | Regular | fonts/sc.ttf | Hans,Latn | OFL | OFL.txt | SUM | source\n\
        Kr | Regular | fonts/kr.ttf | Hang,Kore | OFL | OFL.txt | SUM | source\n\
        Deva | Regular | fonts/deva.ttf | Deva | OFL | OFL.txt | SUM | source\n\
        Bad | Regular | ../outside.ttf | Thai | OFL | OFL.txt | SUM | source\n";
    const SECOND: &str = "Wen | Regular | fonts/wen.ttf | Hani,Hans | OFL | OFL.txt | SUM | source\n";
    const FONT: &[u8] = b"font bytes";

    fn summed(manifest: &str) -> Option<String> {
        Some(manifest.replace("SUM", &format!("{:x}", Sha256::digest(FONT))))
    }

    fn ready() -> Loader {
        let mut l = Loader::default();
        l.manifests(&[summed(MANIFEST), summed(SECOND)], |_| false);
        l
    }

    #[test]
    fn only_a_path_on_this_origin_is_accepted() {
        assert_eq!(checked_path("/fonts/").as_deref(), Some("/fonts/"));
        assert_eq!(checked_path("/a/b").as_deref(), Some("/a/b/"));
        for bad in ["fonts/", "//evil.example/", "http://evil.example/", "/../x/", "/a/../b/", "/a\\b", "/a?b", "/a#b", ""] {
            assert_eq!(checked_path(bad), None, "{bad}");
        }
    }

    #[test]
    fn characters_map_to_the_script_their_font_is_for() {
        for (c, script) in [('न', "Deva"), ('ค', "Thai"), ('ש', "Hebr"), ('ا', "Arab"), ('中', "Hans"), ('あ', "Jpan"), ('カ', "Jpan"), ('한', "Hang"), ('😀', EMOJI), ('✓', "Zsym")] {
            assert_eq!(script_of(c), Some(script), "{c}");
        }
        for c in ['a', 'ñ', 'д', 'λ', ' ', '1', '\u{2014}'] {
            assert_eq!(script_of(c), None, "{c}");
        }
    }

    #[test]
    fn a_script_fetches_only_its_faces_and_only_once() {
        let mut l = ready();
        assert_eq!(l.want("Deva"), [3]);
        assert_eq!(l.want("Deva"), Vec::<usize>::new());
        assert_eq!(l.want("Hans"), [1, 4], "both Chinese manifests");
        assert_eq!(l.want("Hang"), [2], "marked Hang and Kore");
        assert!(l.take_nothing_missing());
    }

    #[test]
    fn what_is_wanted_before_the_manifests_comes_after_them() {
        let mut l = Loader::default();
        assert_eq!(l.want("Jpan"), Vec::<usize>::new());
        assert_eq!(l.manifests(&[summed(MANIFEST), None], |_| false), [0]);
    }

    #[test]
    fn a_line_pointing_outside_the_pack_is_dropped() {
        let mut l = ready();
        assert_eq!(l.want("Thai"), Vec::<usize>::new());
        assert_eq!(l.missing, ["Thai"]);
    }

    #[test]
    fn a_script_with_no_face_is_reported_once() {
        let mut l = ready();
        l.want(EMOJI);
        assert_eq!(std::mem::take(&mut l.missing), [EMOJI]);
        l.want(EMOJI);
        assert!(l.missing.is_empty());
    }

    #[test]
    fn a_face_that_fails_reports_its_script_and_keeps_the_rest() {
        let mut l = ready();
        l.want("Hans");
        l.face_failed(1, "HTTP 404");
        assert_eq!(l.missing, ["Hans"]);
        l.face_arrived(4, FONT.to_vec());
        assert_eq!(l.face_for("Hans").map(|f| f.family), Some("Wen"));
    }

    #[test]
    fn bytes_that_do_not_match_the_manifest_never_reach_the_tool() {
        let mut l = ready();
        l.want("Deva");
        l.face_arrived(3, vec![0; 4096]);
        assert!(l.arrived.is_empty());
        assert!(l.face_for("Deva").is_none());
        assert_eq!(l.missing, ["Deva"]);
    }

    #[test]
    fn a_digest_matches_in_either_case() {
        let mut l = Loader::default();
        l.manifests(&[summed(MANIFEST).map(|m| m.to_uppercase())], |_| false);
        l.want("DEVA");
        assert_eq!(l.entries.len(), 4);
        l.face_arrived(3, FONT.to_vec());
        assert_eq!(l.arrived.len(), 1);
    }

    #[test]
    fn a_line_with_no_digest_is_dropped() {
        let mut l = Loader::default();
        l.manifests(&[Some("Deva | Regular | fonts/deva.ttf | Deva | OFL\nThai | Regular | fonts/thai.ttf | Thai | OFL | OFL.txt |  | source\n".to_string())], |_| false);
        assert!(l.entries.is_empty());
        assert_eq!(l.want("Deva"), Vec::<usize>::new());
        assert_eq!(l.missing, ["Deva"]);
    }

    #[test]
    fn no_manifest_means_every_script_is_missing_and_nothing_is_fetched() {
        let mut l = Loader::default();
        l.want("Deva");
        assert_eq!(l.manifests(&[None, None], |_| false), Vec::<usize>::new());
        assert_eq!(l.missing, ["Deva"]);
    }

    #[test]
    fn the_choice_of_face_follows_the_manifest_not_the_order_of_arrival() {
        let mut l = ready();
        l.want("Hans");
        l.face_arrived(4, FONT.to_vec());
        l.face_arrived(1, FONT.to_vec());
        assert_eq!(l.face_for("Hans").map(|f| f.family), Some("Sc"));
        assert_eq!(l.arrived.len(), 2);
    }

    #[test]
    fn a_family_the_tool_bars_is_never_fetched() {
        let mut l = Loader::default();
        l.manifests(&[summed(MANIFEST), summed(SECOND)], |family| family == "Sc");
        assert_eq!(l.want("Hans").len(), 1);
        assert_eq!(l.entries[l.entries.len() - 1].family, "Wen");
    }

    impl Loader {
        fn take_nothing_missing(&self) -> bool {
            self.missing.is_empty()
        }
    }

    #[test]
    fn nothing_happens_on_a_page_with_no_pack() {
        want('中');
        assert!(!active());
        assert!(take_arrived().is_empty());
        assert!(take_missing().is_empty());
        assert!(loaded_for('中').is_none());
    }
}
