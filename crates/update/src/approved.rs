//! The one source of updates on this branch: the release MATA has named.
//!
//! The owner approves a version once for the whole home, and MATA tells each tool about it. MATA
//! starts the tool with [`ENV`] set to the absolute path of a small JSON file it wrote:
//!
//! ```json
//! { "app": "freehold-grid", "version": "0.17.0", "asset": "freehold-grid-0.17.0-windows-x64-portable.zip",
//!   "url": "http://127.0.0.1:7000/freehold-grid-0.17.0-windows-x64-portable.zip", "sha256": "…", "size": 123 }
//! ```
//!
//! Invariants:
//! - No [`ENV`], no check: nothing is read and no connection opens. A copy not started by MATA never
//!   offers anything.
//! - The tool never looks anywhere else. It connects only to `url`, and only after the person accepts
//!   the prompt.
//! - `sha256` is required, and the download is checked against it. On Windows the installer also
//!   refuses a file not signed by the running copy's publisher, and an unsigned copy refuses to
//!   install at all; this module changes neither.
//! - A file naming another tool is refused, so one tool's approval can't install over another.

use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::App;
use crate::release::{Asset, Release};

/// Names the file MATA wrote. Absolute paths only.
pub const ENV: &str = "FREEHOLD_APPROVED_RELEASE";

/// What a requested check reports when MATA has named nothing.
pub const NOTHING_APPROVED: &str = "No update has been approved for this copy.";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Approved {
    app: String,
    version: String,
    asset: String,
    url: String,
    sha256: String,
    size: u64,
}

/// The file MATA named, if it named one.
pub fn path() -> Option<PathBuf> {
    std::env::var_os(ENV).map(PathBuf::from).filter(|p| p.is_absolute())
}

/// The release to offer a copy of `app` running `running`: the one in `file`, when it is newer.
/// A file that isn't there means nothing is approved; one that can't be trusted is an error.
pub fn read(file: &Path, app: &App, running: &str) -> Result<Option<Release>, String> {
    let bytes = match std::fs::read(file) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("couldn't read the approved release ({e})")),
    };
    let approved: Approved = serde_json::from_slice(&bytes).map_err(|e| format!("the approved release is damaged ({e})"))?;
    if approved.app != app.id {
        return Err(format!("the approved release is for {}, not {}", approved.app, app.id));
    }
    if approved.sha256.len() != 64 || !approved.sha256.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err("the approved release has no valid checksum".into());
    }
    let version = crate::version::parse(&approved.version).ok_or("the approved release has no valid version")?;
    let current = crate::version::parse(running).ok_or("this copy's version can't be read")?;
    if !crate::version::offers_update(&version, &current) {
        return Ok(None);
    }
    Ok(Some(Release {
        tag: format!("v{}", approved.version),
        name: format!("{} v{}", app.name, approved.version),
        version: Some(version),
        assets: vec![Asset { name: approved.asset, size: approved.size, url: approved.url, sha256: Some(approved.sha256.to_lowercase()) }],
        ..Release::default()
    }))
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Write};

    use sha2::{Digest, Sha256};

    use super::*;
    use crate::{Http, Stop};

    const APP: App = App::new("freehold-test", "Freehold Test", "", "");
    const SHA: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";

    fn file(dir: &tempfile::TempDir, app: &str, version: &str, sha: &str) -> PathBuf {
        let path = dir.path().join("approved.json");
        let json = serde_json::json!({
            "app": app, "version": version, "asset": format!("{app}-{version}-windows-x64.zip"),
            "url": "http://127.0.0.1:1/x.zip", "sha256": sha, "size": 3,
        });
        std::fs::write(&path, json.to_string()).unwrap();
        path
    }

    #[test]
    fn a_newer_named_release_is_offered_with_its_url_and_checksum() {
        let dir = tempfile::tempdir().unwrap();
        let release = read(&file(&dir, "freehold-test", "2.0.0", SHA), &APP, "1.0.0").unwrap().unwrap();
        assert_eq!(release.assets[0].url, "http://127.0.0.1:1/x.zip");
        assert_eq!(release.assets[0].sha256.as_deref(), Some(SHA));
        assert_eq!(release.version_label(), "2.0.0");
    }

    #[test]
    fn nothing_is_offered_without_a_file_or_a_newer_version() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(read(&dir.path().join("none.json"), &APP, "1.0.0").unwrap(), None);
        assert_eq!(read(&file(&dir, "freehold-test", "1.0.0", SHA), &APP, "1.0.0").unwrap(), None);
    }

    #[test]
    fn another_tools_release_a_missing_checksum_and_a_damaged_file_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        assert!(read(&file(&dir, "freehold-other", "2.0.0", SHA), &APP, "1.0.0").unwrap_err().contains("freehold-other"));
        assert!(read(&file(&dir, "freehold-test", "2.0.0", "abc"), &APP, "1.0.0").unwrap_err().contains("checksum"));
        let damaged = dir.path().join("damaged.json");
        std::fs::write(&damaged, "{").unwrap();
        assert!(read(&damaged, &APP, "1.0.0").unwrap_err().contains("damaged"));
    }

    /// `asset` has to be the name the installer looks for, or it reports that the release has no
    /// file for this computer. On Windows that is `<app>-<version>-windows-x64-portable.zip`.
    #[test]
    fn the_documented_asset_name_is_the_one_the_installer_picks() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("approved.json");
        let json = serde_json::json!({
            "app": "freehold-test", "version": "2.0.0", "asset": "freehold-test-2.0.0-windows-x64-portable.zip",
            "url": "http://127.0.0.1:1/x.zip", "sha256": SHA, "size": 3,
        });
        std::fs::write(&path, json.to_string()).unwrap();
        let release = read(&path, &APP, "1.0.0").unwrap().unwrap();
        let platform = crate::Platform { os: crate::Os::Windows, arch: crate::Arch::X64 };
        let picked = crate::pick_asset(&release, &[APP.id], platform, &[crate::PackageKind::PortableZip]);
        assert_eq!(picked.map(|(asset, _)| asset.name.as_str()), Some("freehold-test-2.0.0-windows-x64-portable.zip"));
        crate::install::bind_artifact_version(&APP, &release, &release.assets[0]).unwrap();
    }

    /// The whole route to the file: a release named by MATA, downloaded from where it said, over
    /// plain http on the local machine, and checked against the checksum it gave.
    #[test]
    fn the_named_file_downloads_from_the_named_url_and_a_wrong_checksum_is_refused() {
        let body = b"the approved build".to_vec();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("http://{}/x.zip", listener.local_addr().unwrap());
        let served = body.clone();
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { return };
                let mut reader = BufReader::new(stream.try_clone().unwrap());
                let mut line = String::new();
                while reader.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                    line.clear();
                }
                let _ = write!(stream, "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", served.len());
                let _ = stream.write_all(&served);
            }
        });
        let dir = tempfile::tempdir().unwrap();
        let http = Http::new(crate::TEST_AGENT).unwrap();
        let sha: String = Sha256::digest(&body).iter().map(|b| format!("{b:02x}")).collect();
        let size = u64::try_from(body.len()).unwrap();
        let dest = dir.path().join("x.zip");
        http.download(&url, &dest, size, &sha, &Stop::default(), &mut |_| {}).unwrap();
        assert_eq!(std::fs::read(&dest).unwrap(), body);
        let refused = dir.path().join("y.zip");
        assert!(http.download(&url, &refused, size, SHA, &Stop::default(), &mut |_| {}).is_err());
        assert!(!refused.exists());
    }
}
