//! First-install / auto-update of the game data for the standalone APK.
//!
//! Flow: read version.json from GitHub releases (or a mirror), compare with the
//! installed copy, download gamefiles.zip from the first working mirror, verify
//! its SHA-256 and every packaged file, extract into app-private storage, then
//! hand the installed root back to the boot code. A failed update never removes
//! a working install: the app boots the old data instead.

pub mod config;
mod http;
mod json;
mod sha256;
mod zip;

use std::ffi::c_void;
use std::fs;
use std::sync::atomic::{AtomicBool, Ordering};
use std::path::{Path, PathBuf};

use crate::log_line;

const EXE: &str = "Pirates!.exe";
const ASSETS: &str = "Assets";
const ROOT: &str = "pirates_game";
const WORK: &str = ".pirates_update";
const MANIFEST_MAX: u64 = 1024 * 1024;
const PACKAGE_MAX: u64 = 4 * 1024 * 1024 * 1024;

static DOWNLOADING: AtomicBool = AtomicBool::new(false);

/// True while `ensure_installed` is fetching manifest/game data (drives the on-screen progress bar).
pub fn downloading() -> bool {
    DOWNLOADING.load(Ordering::Relaxed)
}

/// (bytes received, Content-Length or 0) of the current HTTP download.
pub fn progress() -> (u64, u64) {
    (
        http::DL_BYTES.load(Ordering::Relaxed),
        http::DL_TOTAL.load(Ordering::Relaxed),
    )
}

struct DownloadGuard;

impl Drop for DownloadGuard {
    fn drop(&mut self) {
        DOWNLOADING.store(false, Ordering::Relaxed);
    }
}

#[derive(Clone, Debug)]
struct FileRec {
    path: String,
    size: u64,
    sha256: String,
}

#[derive(Clone, Debug)]
struct Manifest {
    raw: String,
    version: String,
    version_code: u32,
    package_size: u64,
    package_sha256: String,
    mirrors: Vec<String>,
    files: Vec<FileRec>,
    root: String,
    exe: String,
    assets: String,
}

impl Manifest {
    fn parse(raw: String) -> Result<Self, String> {
        let j = json::parse(&raw)?;
        if j.get("schema").and_then(json::Json::as_u64) != Some(1) {
            return Err("unsupported manifest schema".into());
        }
        let version = j.get("version").and_then(json::Json::as_str)
            .ok_or("manifest has no version")?.to_string();
        let version_code = j.get("versionCode").and_then(json::Json::as_u64).unwrap_or(0) as u32;
        let package = j.get("package").ok_or("manifest has no package")?;
        let package_size = package.get("size").and_then(json::Json::as_u64).unwrap_or(0);
        let package_sha256 = package.get("sha256").and_then(json::Json::as_str)
            .ok_or("manifest package has no sha256")?.to_string();
        let mirrors = j.get("mirrors").and_then(json::Json::as_array).unwrap_or(&[])
            .iter().filter_map(|v| v.as_str()).map(str::to_string).collect();

        let files = j.get("files").and_then(json::Json::as_array)
            .ok_or("manifest has no file list")?
            .iter()
            .map(|f| {
                Ok(FileRec {
                    path: f.get("path").and_then(json::Json::as_str).ok_or("file has no path")?.to_string(),
                    size: f.get("size").and_then(json::Json::as_u64).unwrap_or(0),
                    sha256: f.get("sha256").and_then(json::Json::as_str).unwrap_or("").to_string(),
                })
            })
            .collect::<Result<Vec<FileRec>, String>>()?;
        if files.is_empty() { return Err("manifest file list is empty".into()); }

        let install = j.get("install");
        let field = |key: &str, default: &str| -> String {
            install.and_then(|i| i.get(key)).and_then(json::Json::as_str)
                .unwrap_or(default).to_string()
        };
        Ok(Self {
            raw, version, version_code, package_size, package_sha256, mirrors, files,
            root: field("root", ROOT),
            exe: field("exe", EXE),
            assets: field("assets", ASSETS),
        })
    }

    fn game_root(&self, ext_dir: &Path) -> PathBuf {
        ext_dir.join(simple_name(&self.root, ROOT))
    }
}

fn simple_name<'a>(value: &'a str, default: &'a str) -> &'a str {
    if value.is_empty() || value.contains('/') || value.contains('\\') || value.contains("..") {
        default
    } else {
        value
    }
}

/// The root created by the updater, used by the boot code as its first candidate.
pub fn installed_game_root(ext_dir: &Path) -> Option<PathBuf> {
    let root = ext_dir.join(ROOT);
    let ok = root.join(EXE).is_file() && root.join(ASSETS).join("Pak0.FPK").is_file();
    ok.then_some(root)
}

fn local_version(root: &Path) -> Option<String> {
    let s = fs::read_to_string(root.join("version.json")).ok()?;
    let j = json::parse(&s).ok()?;
    j.get("version").and_then(json::Json::as_str).map(str::to_string)
}

fn manifest_is_complete(root: &Path, manifest: &Manifest) -> bool {
    root.join(simple_name(&manifest.exe, EXE)).is_file()
        && root.join(simple_name(&manifest.assets, ASSETS)).join("Pak0.FPK").is_file()
}

fn fetch_manifest(vm: *mut c_void) -> Option<Manifest> {
    for url in config::MANIFEST_URLS {
        log_line(&format!("Checking update manifest: {url}"));
        match http::http_get(vm, url, None, MANIFEST_MAX) {
            Ok(bytes) => match String::from_utf8(bytes) {
                Ok(raw) => match Manifest::parse(raw) {
                    Ok(m) => {
                        log_line(&format!("Remote game version: {} (code {})", m.version, m.version_code));
                        return Some(m);
                    }
                    Err(e) => log_line(&format!("Bad manifest from {url}: {e}")),
                },
                Err(e) => log_line(&format!("Manifest from {url} is not UTF-8: {e}")),
            },
            Err(e) => log_line(&format!("Manifest fetch failed ({url}): {e}")),
        }
    }
    None
}

fn package_urls(manifest: &Manifest) -> Vec<String> {
    let mut urls = manifest.mirrors.clone();
    urls.extend(config::PACKAGE_URLS.iter().map(|s| s.to_string()));
    let mut unique: Vec<String> = Vec::new();
    for u in urls {
        let placeholder = u.contains("PLACEHOLDER") || u.contains("OWNER/REPO");
        if !placeholder && !unique.contains(&u) {
            unique.push(u);
        }
    }
    unique
}

fn download_package(vm: *mut c_void, manifest: &Manifest, work: &Path) -> Result<PathBuf, String> {
    let zip_path = work.join("gamefiles.zip");
    let urls = package_urls(manifest);
    if urls.is_empty() {
        return Err("no mirror URLs configured (edit release/mirrors.json)".into());
    }
    let limit = if manifest.package_size > 0 {
        manifest.package_size.saturating_add(4096)
    } else {
        PACKAGE_MAX
    };
    let mut last_error = String::new();
    for url in &urls {
        log_line(&format!("Downloading game data from {url}"));
        let _ = fs::remove_file(&zip_path);
        match http::http_get(vm, url, Some(&zip_path), limit) {
            Ok(_) => {
                let size = fs::metadata(&zip_path).map(|m| m.len()).unwrap_or(0);
                if manifest.package_size > 0 && size != manifest.package_size {
                    last_error = format!("size mismatch: got {size}, expected {}", manifest.package_size);
                    log_line(&format!("Rejected download: {last_error}"));
                    continue;
                }
                let hash = sha256::hex(&sha256::digest_file(&zip_path)?);
                if !manifest.package_sha256.is_empty()
                    && !hash.eq_ignore_ascii_case(&manifest.package_sha256)
                {
                    last_error = format!("SHA-256 mismatch: got {hash}, expected {}", manifest.package_sha256);
                    log_line(&format!("Rejected download: {last_error}"));
                    continue;
                }
                log_line("Game data archive verified");
                return Ok(zip_path);
            }
            Err(e) => {
                last_error = e;
                log_line(&format!("Mirror failed: {last_error}; trying next"));
            }
        }
    }
    Err(format!("all mirrors failed: {last_error}"))
}

fn verify_staged(stage: &Path, manifest: &Manifest) -> Result<(), String> {
    for rec in &manifest.files {
        let path = zip::safe_path(stage, &rec.path)?;
        if !path.is_file() { return Err(format!("missing extracted file {}", rec.path)); }
        if rec.size > 0 {
            let size = fs::metadata(&path).map(|m| m.len()).unwrap_or(0);
            if size != rec.size {
                return Err(format!("{}: size {size}, expected {}", rec.path, rec.size));
            }
        }
        if !rec.sha256.is_empty() {
            let hash = sha256::hex(&sha256::digest_file(&path)?);
            if !hash.eq_ignore_ascii_case(&rec.sha256) {
                return Err(format!("{}: SHA-256 mismatch", rec.path));
            }
        }
    }
    if !manifest_is_complete(stage, manifest) {
        return Err("extracted data is missing the game exe or first FPK archive".into());
    }
    Ok(())
}

fn install_stage(stage: &Path, root: &Path, work: &Path) -> Result<(), String> {
    let prev = work.join("prev");
    let had_old = root.exists();
    let _ = fs::remove_dir_all(&prev);
    if had_old {
        fs::rename(root, &prev).map_err(|e| format!("backup old install: {e}"))?;
    }
    match fs::rename(stage, root) {
        Ok(()) => {
            // Keep the player's saves (and registry) across the swap: the
            // downloaded payload has none.
            let old_saves = prev.join("Saves");
            if old_saves.is_dir() {
                let new_saves = root.join("Saves");
                if !new_saves.exists() {
                    let _ = fs::rename(&old_saves, &new_saves);
                }
            }
            let _ = fs::remove_dir_all(&prev);
            Ok(())
        }
        Err(e) => {
            if had_old { let _ = fs::rename(&prev, root); }
            Err(format!("install update: {e}"))
        }
    }
}

/// Ensure the game data is present and up to date, then return its root path.
/// Called on the guest thread before booting, so a first launch downloads and
/// immediately plays without any user interaction.
pub fn ensure_installed(vm: *mut c_void, ext_dir: &Path, _int_dir: &Path) -> Result<PathBuf, String> {
    DOWNLOADING.store(true, Ordering::Relaxed);
    let _guard = DownloadGuard;
    let work = ext_dir.join(WORK);
    let root = ext_dir.join(ROOT);
    let existing_version = local_version(&root);
    let existing_ok = existing_version.is_some()
        && root.join(EXE).is_file()
        && root.join(ASSETS).join("Pak0.FPK").is_file();

    let manifest = match fetch_manifest(vm) {
        Some(m) => m,
        None => {
            if existing_ok {
                log_line("Update server unreachable; booting installed game data");
                return Ok(root);
            }
            return Err("no game data installed and update server unreachable".into());
        }
    };

    if existing_ok && existing_version.as_deref() == Some(manifest.version.as_str()) {
        log_line(&format!("Game data {} is already installed", manifest.version));
        return Ok(root);
    }
    if let Some(v) = &existing_version {
        log_line(&format!("Updating game data {v} -> {}", manifest.version));
    } else {
        log_line("First launch: downloading game data");
    }

    fs::create_dir_all(&work).map_err(|e| format!("create {}: {e}", work.display()))?;
    // A previous crashed install left a backup; try to recover it before doing
    // any network work.
    if !existing_ok {
        let prev = work.join("prev");
        if prev.is_dir() && prev.join(EXE).is_file() {
            let _ = fs::rename(&prev, &root);
        }
    }

    let zip_path = download_package(vm, &manifest, &work)?;
    let stage = work.join("stage");
    let _ = fs::remove_dir_all(&stage);
    fs::create_dir_all(&stage).map_err(|e| format!("create {}: {e}", stage.display()))?;
    log_line("Extracting game data...");
    zip::extract_stored(&zip_path, &stage, |done, total| {
        log_line(&format!("Extracted {}/{} MB", done / (1024 * 1024), total / (1024 * 1024)));
    })?;
    verify_staged(&stage, &manifest)?;
    fs::write(stage.join("version.json"), manifest.raw.as_bytes())
        .map_err(|e| format!("write version.json: {e}"))?;
    install_stage(&stage, &root, &work)?;
    let _ = fs::remove_file(&zip_path);
    log_line(&format!("Game data {} installed at {}", manifest.version, root.display()));
    Ok(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_generated_manifest_shape() {
        let raw = r#"{
          "schema":1,"version":"1.0.0","versionCode":3,
          "install":{"root":"pirates_game","exe":"Pirates!.exe","assets":"Assets"},
          "package":{"size":851073464,"sha256":"160cdcd4"},
          "mirrors":["https://example.com/gamefiles.zip"],
          "files":[{"path":"Pirates!.exe","size":3323288,"sha256":"aa"},
                   {"path":"Assets/Pak0.FPK","size":104860652,"sha256":"bb"}]
        }"#;
        let m = Manifest::parse(raw.to_string()).unwrap();
        assert_eq!(m.version, "1.0.0");
        assert_eq!(m.files.len(), 2);
        let root = m.game_root(Path::new("/data"));
        assert_eq!(root.file_name().unwrap().to_string_lossy(), "pirates_game");
    }

    #[test]
    fn placeholder_urls_are_skipped() {
        let m = Manifest::parse(r#"{"schema":1,"version":"1","package":{"sha256":"x"},"files":[{"path":"a","sha256":"b"}],"mirrors":["https://PLACEHOLDER_MIRROR/gamefiles.zip","https://real.example/f.zip"]}"#.to_string()).unwrap();
        let urls = package_urls(&m);
        assert!(urls.iter().all(|u| !u.contains("PLACEHOLDER") && !u.contains("OWNER/REPO")));
        assert_eq!(urls.first().map(String::as_str), Some("https://real.example/f.zip"));
    }
}
