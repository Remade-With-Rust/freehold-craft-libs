//! Fonts from a pack MATA hands over at start, instead of fonts embedded at build time (FH-9).
//!
//! MATA starts the tool with [`ENV`] set to the absolute path of a folder whose digest it has
//! already checked. The folder has the layout of a craft-fonts checkout: `fonts/manifest.txt`, and
//! optionally `fonts/simplified-chinese-manifest.txt`, listing font files by paths inside the
//! folder. With [`ENV`] unset, a tool behaves exactly as it did without this crate.
//!
//! A tool keeps its own font list and its own rules for using it, and takes one line to change:
//!
//! ```
//! # struct CraftFont { family: &'static str, style: &'static str, scripts: &'static [&'static str], bytes: &'static [u8] }
//! # static EMBEDDED: &[CraftFont] = &[];
//! pub static CRAFT_FONTS: craft_font_pack::Fonts<CraftFont> = craft_font_pack::Fonts::new(EMBEDDED, |f| CraftFont {
//!     family: f.family,
//!     style: f.style,
//!     scripts: f.scripts,
//!     bytes: f.bytes,
//! });
//! ```
//!
//! Invariants:
//! - Faces are read only from the named folder, and a manifest can't point outside it.
//! - A tool still applies its own permitted-font filter and parse check to what comes back.
//! - A missing or damaged pack is logged and leaves the list empty. The tool still runs.
#![deny(clippy::unwrap_used, clippy::expect_used, clippy::panic, clippy::unimplemented, clippy::todo, clippy::unreachable)]
#![forbid(unsafe_code)]

pub mod web;

use std::ops::Deref;
use std::path::{Component, Path, PathBuf};
use std::sync::OnceLock;

/// Names the pack's folder. Absolute paths only.
pub const ENV: &str = "FREEHOLD_FONT_PACK";

/// The manifests of a pack, relative to its folder. The second is optional.
const MANIFESTS: [&str; 2] = ["fonts/manifest.txt", "fonts/simplified-chinese-manifest.txt"];

/// A pack is checked as a whole before it arrives; this only stops a damaged manifest naming
/// something enormous.
const MAX_FACE_BYTES: u64 = 256 * 1024 * 1024;

/// One font in a pack.
#[derive(Debug)]
pub struct Face {
    pub family: &'static str,
    pub style: &'static str,
    /// ISO 15924 scripts the font is for, e.g. `"Jpan"`.
    pub scripts: &'static [&'static str],
    pub bytes: &'static [u8],
}

/// The pack's folder, if the tool was given one.
pub fn path() -> Option<PathBuf> {
    std::env::var_os(ENV).map(PathBuf::from).filter(|p| p.is_absolute())
}

/// Whether this run uses a pack. Its faces then lead the system fonts, so layout doesn't change from
/// one device to the next. See [`place`].
pub fn active() -> bool {
    path().is_some()
}

/// Adds a face's key to a font chain. Without a pack it goes last, as the tools have always done;
/// with one, it goes before the first system face.
pub fn place(chain: &mut Vec<String>, key: String, is_system: impl Fn(&str) -> bool) {
    place_with(active(), chain, key, is_system);
}

fn place_with(pack: bool, chain: &mut Vec<String>, key: String, is_system: impl Fn(&str) -> bool) {
    let at = chain.iter().position(|k| pack && is_system(k)).unwrap_or(chain.len());
    chain.insert(at, key);
}

/// The pack's faces, read once. `None` without a pack.
pub fn faces() -> Option<&'static [Face]> {
    static PACK: OnceLock<Option<Vec<Face>>> = OnceLock::new();
    PACK.get_or_init(|| path().map(|dir| read(&dir))).as_deref()
}

/// A tool's font list: the pack's faces when it was given a pack, otherwise what was embedded.
pub struct Fonts<T: 'static> {
    embedded: &'static [T],
    make: fn(&'static Face) -> T,
    from_pack: OnceLock<Vec<T>>,
}

impl<T> Fonts<T> {
    pub const fn new(embedded: &'static [T], make: fn(&'static Face) -> T) -> Self {
        Self { embedded, make, from_pack: OnceLock::new() }
    }

    fn pick(&self, pack: Option<&'static [Face]>) -> &[T] {
        match pack {
            Some(faces) => self.from_pack.get_or_init(|| faces.iter().map(self.make).collect()),
            None => self.embedded,
        }
    }
}

impl<T> Deref for Fonts<T> {
    type Target = [T];

    fn deref(&self) -> &[T] {
        self.pick(faces())
    }
}

/// Reads every face in the folder's manifests. Anything unusable is logged and skipped.
fn read(dir: &Path) -> Vec<Face> {
    let mut faces = Vec::new();
    for (i, manifest) in MANIFESTS.iter().enumerate() {
        match std::fs::read_to_string(dir.join(manifest)) {
            Ok(text) => faces.extend(text.lines().filter_map(|line| face(dir, line))),
            // The first is what makes the folder a pack; the second is optional.
            Err(e) if i == 0 => log::warn!("font pack {}: {manifest}: {e}", dir.display()),
            Err(_) => {}
        }
    }
    faces
}

/// One manifest line: `family | style | file | scripts | licence | licence file | sha256 | source`.
fn face(dir: &Path, line: &str) -> Option<Face> {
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
    let path = dir.join(file);
    let size = std::fs::metadata(&path).map(|m| m.len()).unwrap_or(u64::MAX);
    if size > MAX_FACE_BYTES {
        log::warn!("font pack: skipping {file}: missing or too large");
        return None;
    }
    let bytes = match std::fs::read(&path) {
        Ok(bytes) => bytes,
        Err(e) => {
            log::warn!("font pack: skipping {file}: {e}");
            return None;
        }
    };
    // These live for the rest of the run, like the embedded fonts they stand in for. `faces` reads
    // the pack once, so this happens once per file.
    let scripts: Vec<&'static str> = scripts.split(',').map(str::trim).filter(|s| !s.is_empty()).map(leak).collect();
    Some(Face { family: leak(family), style: leak(style), scripts: Vec::leak(scripts), bytes: Vec::leak(bytes) })
}

fn leak(text: &str) -> &'static str {
    Box::leak(text.to_string().into_boxed_str())
}

/// Whether a manifest's path stays inside the folder it's joined to.
fn inside(file: &str) -> bool {
    !file.is_empty() && !file.contains('\\') && Path::new(file).components().all(|c| matches!(c, Component::Normal(_)))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Font(&'static str);

    fn pack(lines: &str) -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("fonts/a")).unwrap();
        std::fs::write(dir.path().join("fonts/a/A-Regular.ttf"), b"font bytes").unwrap();
        std::fs::write(dir.path().join("fonts/manifest.txt"), lines).unwrap();
        dir
    }

    const LINE: &str = "A Sans | Regular | fonts/a/A-Regular.ttf | Deva, Latn | OFL-1.1 | fonts/a/OFL.txt | abc | https://example.org";

    #[test]
    fn reads_the_faces_a_manifest_lists() {
        let dir = pack(&format!("# a comment\n\n{LINE}\n"));
        let faces = read(dir.path());
        assert_eq!(faces.len(), 1);
        assert_eq!((faces[0].family, faces[0].style), ("A Sans", "Regular"));
        assert_eq!(faces[0].scripts, ["Deva", "Latn"]);
        assert_eq!(faces[0].bytes, b"font bytes");
    }

    #[test]
    fn the_second_manifest_adds_to_the_first() {
        let dir = pack(&format!("{LINE}\n"));
        std::fs::write(dir.path().join("fonts/simplified-chinese-manifest.txt"), LINE.replace("A Sans", "B Sans")).unwrap();
        let families: Vec<_> = read(dir.path()).iter().map(|f| f.family).collect();
        assert_eq!(families, ["A Sans", "B Sans"]);
    }

    #[test]
    fn a_manifest_cannot_reach_outside_the_folder() {
        for file in ["../outside.ttf", "fonts/../../outside.ttf", "/etc/passwd", "C:\\outside.ttf", "..\\outside.ttf", ""] {
            assert!(!inside(file), "{file}");
        }
        assert!(inside("fonts/a/A-Regular.ttf"));
        let dir = pack(&LINE.replace("fonts/a/A-Regular.ttf", "../A-Regular.ttf"));
        std::fs::write(dir.path().parent().unwrap().join("A-Regular.ttf"), b"outside").unwrap();
        assert!(read(dir.path()).is_empty());
        let _ = std::fs::remove_file(dir.path().parent().unwrap().join("A-Regular.ttf"));
    }

    #[test]
    fn a_damaged_pack_gives_no_faces_rather_than_failing() {
        let empty = tempfile::tempdir().unwrap();
        assert!(read(empty.path()).is_empty(), "no manifest");
        let dir = pack("only | two\nA Sans | Regular | fonts/a/missing.ttf | Deva\n");
        assert!(read(dir.path()).is_empty(), "too few fields, and a missing file");
    }

    #[test]
    fn without_a_pack_the_embedded_list_stands() {
        static EMBEDDED: [Font; 1] = [Font("embedded")];
        let fonts = Fonts::new(&EMBEDDED, |f| Font(f.family));
        assert_eq!(fonts.pick(None)[0].0, "embedded");
    }

    #[test]
    fn a_pack_replaces_the_embedded_list() {
        static EMBEDDED: [Font; 1] = [Font("embedded")];
        let dir = pack(LINE);
        let faces: &'static [Face] = Vec::leak(read(dir.path()));
        let fonts = Fonts::new(&EMBEDDED, |f| Font(f.family));
        let picked = fonts.pick(Some(faces));
        assert_eq!(picked.len(), 1);
        assert_eq!(picked[0].0, "A Sans");
    }

    #[test]
    fn a_pack_face_leads_the_system_faces_and_otherwise_goes_last() {
        let is_system = |k: &str| k.starts_with("sys-");
        let base = || vec!["ui".to_string(), "sys-thai".to_string(), "sys-han".to_string()];
        let mut chain = base();
        place_with(true, &mut chain, "pack".into(), is_system);
        assert_eq!(chain, ["ui", "pack", "sys-thai", "sys-han"]);
        let mut chain = base();
        place_with(false, &mut chain, "embedded".into(), is_system);
        assert_eq!(chain, ["ui", "sys-thai", "sys-han", "embedded"]);
        let mut chain = vec!["ui".to_string()];
        place_with(true, &mut chain, "pack".into(), is_system);
        assert_eq!(chain, ["ui", "pack"], "no system face to lead");
    }
}
