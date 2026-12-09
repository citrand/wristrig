//! Zero-cost GitHub Releases Core Auto-Updater (with Release Notes)
//! and static `registry.json` App / Theme Catalog installer.

use std::collections::HashMap;
use std::fs;
use std::io::{Cursor, Read};
use std::path::{Component, Path, PathBuf};

use anyhow::{Context, Result, bail};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tracing::{info, warn};

pub const CURRENT_CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Result of querying GitHub Releases for a WristRig core update.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CoreUpdateInfo {
    pub current_version: String,
    pub latest_version: String,
    pub available: bool,
    pub release_notes: String,
    pub html_url: String,
    pub download_url: Option<String>,
}

/// A single App or Theme entry published in a static `registry.json` catalog.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogEntry {
    pub id: String,
    pub name: String,
    pub version: String,
    #[serde(default)]
    pub author: String,
    #[serde(default)]
    pub description: String,
    #[serde(default)]
    pub release_notes: String,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub min_wristrig_version: Option<String>,
    pub zip_url: String,
    #[serde(default)]
    pub sha256: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RegistryDocument {
    #[serde(default)]
    pub schema_version: u32,
    #[serde(default)]
    pub apps: Vec<CatalogEntry>,
    #[serde(default)]
    pub themes: Vec<CatalogEntry>,
}

/// Flattened catalog row published to `_registry.catalog` for the `CATALOG` settings tab.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CatalogDisplayItem {
    pub kind: String, // "app" or "theme"
    pub id: String,
    pub name: String,
    pub version: String,
    pub installed_version: Option<String>,
    pub status: String, // "INSTALL" | "UPDATE" | "INSTALLED"
    pub description: String,
    pub release_notes: String,
    pub zip_url: String,
    pub sha256: Option<String>,
}

/// Compare two SemVer strings (`"0.2.0"` > `"0.1.0"`).
pub fn is_newer_version(candidate: &str, current: &str) -> bool {
    let parse = |s: &str| -> [u32; 3] {
        let trimmed = s.trim().trim_start_matches(['v', 'V']);
        let mut out = [0u32; 3];
        for (i, part) in trimmed.split('.').take(3).enumerate() {
            let digits: String = part.chars().take_while(|c| c.is_ascii_digit()).collect();
            out[i] = digits.parse().unwrap_or(0);
        }
        out
    };
    parse(candidate) > parse(current)
}

/// Remove any leftover `wristrig.exe.old` created by a previous Windows self-update.
pub fn cleanup_previous_update_binary() {
    if let Ok(exe) = std::env::current_exe() {
        let old = exe.with_extension("exe.old");
        if old.is_file() {
            let _ = fs::remove_file(&old);
        }
    }
}

fn build_http_client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .user_agent(format!("WristRig/{CURRENT_CORE_VERSION}"))
        .timeout(std::time::Duration::from_secs(12))
        .build()
        .context("failed to build HTTP client")
}

/// Check GitHub Releases API (`GET /repos/<owner>/<repo>/releases/latest`) for core updates & release notes.
pub async fn check_core_update(core_repo: &str) -> Result<CoreUpdateInfo> {
    let repo = core_repo.trim();
    if repo.is_empty() || !repo.contains('/') {
        bail!("invalid core_repo format (expected owner/repo)");
    }
    let url = format!("https://api.github.com/repos/{repo}/releases/latest");
    let client = build_http_client()?;
    let resp = client
        .get(&url)
        .header("Accept", "application/vnd.github+json")
        .send()
        .await
        .with_context(|| format!("failed to query {url}"))?;
    if !resp.status().is_success() {
        bail!("GitHub Releases API returned HTTP {}", resp.status());
    }
    let body: serde_json::Value = resp.json().await?;
    let latest_raw = body
        .get("tag_name")
        .and_then(|v| v.as_str())
        .unwrap_or(CURRENT_CORE_VERSION);
    let latest_version = latest_raw.trim_start_matches(['v', 'V']).to_string();
    let release_notes = body
        .get("body")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .trim()
        .to_string();
    let html_url = body
        .get("html_url")
        .and_then(|v| v.as_str())
        .unwrap_or("")
        .to_string();

    // Pick the first `.zip` or `.exe` release asset as the downloadable update package.
    let download_url = body
        .get("assets")
        .and_then(|v| v.as_array())
        .and_then(|arr| {
            arr.iter()
                .find(|a| {
                    let name = a
                        .get("name")
                        .and_then(|n| n.as_str())
                        .unwrap_or("")
                        .to_ascii_lowercase();
                    name.ends_with(".zip") || name.ends_with(".exe")
                })
                .and_then(|a| a.get("browser_download_url").and_then(|u| u.as_str()))
                .map(|s| s.to_string())
        });

    let available = is_newer_version(&latest_version, CURRENT_CORE_VERSION);
    Ok(CoreUpdateInfo {
        current_version: CURRENT_CORE_VERSION.to_string(),
        latest_version,
        available,
        release_notes,
        html_url,
        download_url,
    })
}

/// Download a core update `.zip` or `.exe`, swap `wristrig.exe` -> `wristrig.exe.old`, and relaunch.
/// Download the release asset (ZIP containing `wristrig.exe` or raw `.exe`), atomically swap it into
/// place over the currently running `wristrig.exe`, and return the updated executable path so the caller
/// can cleanly stop managed child apps before relaunching.
pub async fn download_and_apply_core_update(download_url: &str) -> Result<PathBuf> {
    let client = build_http_client()?;
    let bytes = client
        .get(download_url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;

    let current_exe = std::env::current_exe().context("failed to resolve current_exe")?;
    let new_exe = current_exe.with_extension("exe.new");
    let old_exe = current_exe.with_extension("exe.old");

    if download_url.to_ascii_lowercase().ends_with(".zip") {
        let cursor = Cursor::new(bytes.as_ref());
        let mut archive = zip::ZipArchive::new(cursor).context("invalid update ZIP archive")?;
        let mut extracted = false;
        let exe_dir = current_exe.parent().map(|p| p.to_path_buf());
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            if file.is_dir() {
                continue;
            }
            let raw_name = file.name().replace('\\', "/");
            let lower = raw_name.to_ascii_lowercase();
            if lower.ends_with("wristrig.exe") {
                let mut buf = Vec::new();
                file.read_to_end(&mut buf)?;
                fs::write(&new_exe, buf)?;
                extracted = true;
            } else if let Some(rel) = lower
                .find("/input/")
                .or_else(|| lower.find("/locales/"))
                .map(|idx| &raw_name[idx + 1..])
                .or_else(|| {
                    (lower.starts_with("input/") || lower.starts_with("locales/"))
                        .then_some(raw_name.as_str())
                })
            {
                if let Some(dir) = &exe_dir {
                    let dest = dir.join(rel);
                    if let Some(parent) = dest.parent() {
                        let _ = fs::create_dir_all(parent);
                    }
                    let mut buf = Vec::new();
                    if file.read_to_end(&mut buf).is_ok() {
                        let _ = fs::write(&dest, buf);
                    }
                }
            }
        }
        if !extracted {
            bail!("wristrig.exe not found inside update ZIP");
        }
    } else {
        fs::write(&new_exe, &bytes)?;
    }

    let _ = fs::remove_file(&old_exe);
    fs::rename(&current_exe, &old_exe).context("failed to rename running wristrig.exe")?;
    if let Err(err) = fs::rename(&new_exe, &current_exe) {
        let _ = fs::rename(&old_exe, &current_exe);
        return Err(err).context("failed to move updated wristrig.exe into place");
    }

    info!(path = %current_exe.display(), "applied core update; ready to relaunch WristRig");
    Ok(current_exe)
}

/// Fetch and merge one or more `registry.json` catalogs (HTTP(S) URL or local file path).
pub async fn fetch_catalog(
    urls: &[String],
    installed_apps: &HashMap<String, String>,
    installed_themes: &HashMap<String, String>,
) -> Vec<CatalogDisplayItem> {
    let client = match build_http_client() {
        Ok(c) => c,
        Err(_) => return Vec::new(),
    };
    let mut out = Vec::new();

    for raw_url in urls {
        let doc_opt: Option<RegistryDocument> = if raw_url.starts_with("http://")
            || raw_url.starts_with("https://")
        {
            match client.get(raw_url).send().await {
                Ok(resp) if resp.status().is_success() => resp.json::<RegistryDocument>().await.ok(),
                Ok(resp) => {
                    warn!(url = %raw_url, status = %resp.status(), "catalog fetch returned non-200");
                    None
                }
                Err(err) => {
                    warn!(url = %raw_url, error = %err, "catalog fetch failed");
                    None
                }
            }
        } else {
            let p = PathBuf::from(raw_url.trim_start_matches("file:///"));
            fs::read_to_string(p)
                .ok()
                .and_then(|s| serde_json::from_str::<RegistryDocument>(&s).ok())
        };

        let Some(doc) = doc_opt else {
            continue;
        };

        for app in doc.apps {
            let installed_version = installed_apps.get(&app.id).cloned();
            let status = match &installed_version {
                None => "INSTALL".to_string(),
                Some(cur) if is_newer_version(&app.version, cur) => "UPDATE".to_string(),
                Some(_) => "INSTALLED".to_string(),
            };
            out.push(CatalogDisplayItem {
                kind: "app".to_string(),
                id: app.id,
                name: app.name,
                version: app.version,
                installed_version,
                status,
                description: app.description,
                release_notes: app.release_notes,
                zip_url: app.zip_url,
                sha256: app.sha256,
            });
        }

        for theme in doc.themes {
            let installed_version = installed_themes.get(&theme.id).cloned();
            let status = match &installed_version {
                None => "INSTALL".to_string(),
                Some(cur) if is_newer_version(&theme.version, cur) => "UPDATE".to_string(),
                Some(_) => "INSTALLED".to_string(),
            };
            out.push(CatalogDisplayItem {
                kind: "theme".to_string(),
                id: theme.id,
                name: theme.name,
                version: theme.version,
                installed_version,
                status,
                description: theme.description,
                release_notes: theme.release_notes,
                zip_url: theme.zip_url,
                sha256: theme.sha256,
            });
        }
    }

    out
}

/// Download a `.zip` package, verify optional SHA256, and safely extract into `<target_root>/<id>/`.
pub async fn install_zip_package(
    zip_url: &str,
    expected_sha256: Option<&str>,
    target_dir: &Path,
) -> Result<()> {
    let client = build_http_client()?;
    let bytes = client
        .get(zip_url)
        .send()
        .await
        .with_context(|| format!("failed to download package from {zip_url}"))?
        .error_for_status()?
        .bytes()
        .await?;

    if let Some(expected) = expected_sha256.filter(|s| !s.trim().is_empty()) {
        let mut hasher = Sha256::new();
        hasher.update(&bytes);
        let actual = format!("{:x}", hasher.finalize());
        if !actual.eq_ignore_ascii_case(expected.trim()) {
            bail!(
                "SHA256 mismatch for {zip_url}: expected {}, got {actual}",
                expected.trim()
            );
        }
    }

    extract_zip_package(bytes.as_ref(), target_dir)?;
    info!(dir = %target_dir.display(), url = %zip_url, "installed ZIP package");
    Ok(())
}

/// Suffix of a file written next to its destination while a package is being unpacked.
const STAGED_SUFFIX: &str = ".wr-new";
/// Suffix of a replaced file that could not be deleted yet because a running process still maps it.
const RETIRED_SUFFIX: &str = ".wr-old";

fn with_suffix(path: &Path, suffix: &str) -> PathBuf {
    let mut name = path.as_os_str().to_os_string();
    name.push(suffix);
    PathBuf::from(name)
}

/// Delete staged / retired files left behind by an earlier install (best effort).
fn remove_install_leftovers(dir: &Path) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            remove_install_leftovers(&path);
            continue;
        }
        let name = entry.file_name();
        let name = name.to_string_lossy();
        if name.ends_with(STAGED_SUFFIX) || name.ends_with(RETIRED_SUFFIX) {
            let _ = fs::remove_file(&path);
        }
    }
}

/// Move `staged` over `target`. Windows refuses to overwrite an executable that is still running but
/// allows renaming it, so a locked target is moved aside first and deleted by a later install.
fn replace_file(staged: &Path, target: &Path) -> std::io::Result<()> {
    if fs::rename(staged, target).is_ok() {
        return Ok(());
    }
    let retired = (0..32)
        .map(|n| with_suffix(target, &format!(".{n}{RETIRED_SUFFIX}")))
        .find(|candidate| {
            let _ = fs::remove_file(candidate);
            !candidate.exists()
        })
        .unwrap_or_else(|| with_suffix(target, RETIRED_SUFFIX));
    fs::rename(target, &retired)?;
    if let Err(err) = fs::rename(staged, target) {
        let _ = fs::rename(&retired, target);
        return Err(err);
    }
    let _ = fs::remove_file(&retired);
    Ok(())
}

/// Manifests carry the installed version, so they are swapped in last: an install that stops half way
/// must not look complete to the catalog.
fn is_package_manifest(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("app.json" | "widget.json" | "theme.json")
    )
}

/// Unpack a package ZIP into `target_dir`.
///
/// Every file is first written next to its destination under a temporary name; only when the whole
/// archive has been unpacked are the files moved into place. A corrupt or truncated archive therefore
/// leaves the existing install untouched, and files of a running app can still be replaced.
pub fn extract_zip_package(bytes: &[u8], target_dir: &Path) -> Result<()> {
    fs::create_dir_all(target_dir)?;
    remove_install_leftovers(target_dir);
    let mut archive = zip::ZipArchive::new(Cursor::new(bytes)).context("failed to open downloaded ZIP")?;

    // Detect if all entries share a single top-level directory (e.g. `<id>/theme.json`) and strip it.
    let strip_prefix: Option<String> = {
        let mut first_root: Option<String> = None;
        let mut all_same = true;
        for i in 0..archive.len() {
            if let Ok(f) = archive.by_index(i) {
                let p = Path::new(f.name());
                let top = p.components().next().and_then(|c| match c {
                    Component::Normal(os) => os.to_str().map(|s| s.to_string()),
                    _ => None,
                });
                match (&first_root, top) {
                    (None, Some(t)) => first_root = Some(t),
                    (Some(a), Some(b)) if a == &b => {}
                    _ => {
                        all_same = false;
                        break;
                    }
                }
            }
        }
        if all_same && archive.len() > 1 {
            first_root
        } else {
            None
        }
    };

    // Phase 1: unpack everything under temporary names.
    let mut staged: Vec<(PathBuf, PathBuf)> = Vec::new();
    let mut stage_all = || -> Result<()> {
        for i in 0..archive.len() {
            let mut file = archive.by_index(i)?;
            let raw_path = PathBuf::from(file.name());
            let rel_path = if let Some(prefix) = &strip_prefix {
                raw_path.strip_prefix(prefix).unwrap_or(&raw_path).to_path_buf()
            } else {
                raw_path
            };

            // Guard against Zip Slip (`..` or absolute paths).
            if rel_path.as_os_str().is_empty()
                || rel_path
                    .components()
                    .any(|c| matches!(c, Component::ParentDir | Component::RootDir | Component::Prefix(_)))
            {
                continue;
            }

            let out_path = target_dir.join(&rel_path);
            if file.is_dir() {
                fs::create_dir_all(&out_path)?;
                continue;
            }
            if let Some(parent) = out_path.parent() {
                fs::create_dir_all(parent)?;
            }
            let staged_path = with_suffix(&out_path, STAGED_SUFFIX);
            let mut out = fs::File::create(&staged_path)
                .with_context(|| format!("failed to write {}", staged_path.display()))?;
            staged.push((staged_path, out_path));
            std::io::copy(&mut file, &mut out)?;
        }
        Ok(())
    };
    if let Err(err) = stage_all() {
        for (staged_path, _) in &staged {
            let _ = fs::remove_file(staged_path);
        }
        return Err(err);
    }

    // Phase 2: move the unpacked files into place, manifests last.
    staged.sort_by_key(|(_, out_path)| is_package_manifest(out_path));
    for (staged_path, out_path) in &staged {
        replace_file(staged_path, out_path)
            .with_context(|| format!("failed to replace {}", out_path.display()))?;
    }
    Ok(())
}

#[cfg(test)]
mod package_install_tests {
    use super::*;
    use std::io::Write;

    fn scratch_dir(name: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0);
        let dir = std::env::temp_dir().join(format!("wristrig-test-{name}-{}-{nanos}", std::process::id()));
        fs::create_dir_all(&dir).expect("scratch dir");
        dir
    }

    fn package(files: &[(&str, &[u8])]) -> Vec<u8> {
        let mut writer = zip::ZipWriter::new(Cursor::new(Vec::new()));
        let options =
            zip::write::SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
        for (name, data) in files {
            writer.start_file(*name, options).expect("start file");
            writer.write_all(data).expect("write file");
        }
        writer.finish().expect("finish zip").into_inner()
    }

    fn leftovers(dir: &Path) -> Vec<String> {
        fs::read_dir(dir)
            .expect("read dir")
            .flatten()
            .map(|e| e.file_name().to_string_lossy().into_owned())
            .filter(|n| n.ends_with(STAGED_SUFFIX) || n.ends_with(RETIRED_SUFFIX))
            .collect()
    }

    /// The reported failure: updating an app whose executable is running. Windows refuses to overwrite
    /// the file, so the old installer stopped after `app.json` and left the old executable behind.
    #[cfg(windows)]
    #[test]
    fn update_replaces_the_executable_of_a_running_app() {
        let dir = scratch_dir("running");
        let exe = dir.join("app.exe");
        let system_root = std::env::var("SystemRoot").unwrap_or_else(|_| r"C:\Windows".to_string());
        fs::copy(Path::new(&system_root).join("System32").join("ping.exe"), &exe).expect("copy stand-in exe");
        fs::write(dir.join("app.json"), br#"{"version":"1.0.0"}"#).expect("old manifest");
        let mut child = std::process::Command::new(&exe)
            .args(["-n", "30", "127.0.0.1"])
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("start stand-in app");

        // Precondition: this is the lock that broke the update.
        assert!(fs::File::create(&exe).is_err(), "a running executable must not be writable");

        let zip = package(&[
            ("app/app.json", br#"{"version":"2.0.0"}"#.as_slice()),
            ("app/app.exe", b"NEW BUILD".as_slice()),
            ("app/layouts/us.json", b"{}".as_slice()),
        ]);
        let result = extract_zip_package(&zip, &dir);
        let _ = child.kill();
        let _ = child.wait();
        result.expect("update of a running app");

        assert_eq!(fs::read(&exe).expect("new exe"), b"NEW BUILD");
        assert_eq!(fs::read(dir.join("app.json")).expect("manifest"), br#"{"version":"2.0.0"}"#);
        assert_eq!(fs::read(dir.join("layouts").join("us.json")).expect("layout"), b"{}");

        // Once the old process is gone, the next install removes the file that was moved aside.
        extract_zip_package(&zip, &dir).expect("second install");
        assert!(leftovers(&dir).is_empty(), "leftovers: {:?}", leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn broken_archive_leaves_the_existing_install_untouched() {
        let dir = scratch_dir("broken");
        fs::write(dir.join("app.json"), br#"{"version":"1.0.0"}"#).expect("old manifest");
        fs::write(dir.join("app.exe"), b"OLD BUILD").expect("old exe");

        // A valid archive cut off in the middle of its second file.
        let zip = package(&[
            ("app/app.json", br#"{"version":"2.0.0"}"#.as_slice()),
            ("app/app.exe", vec![7u8; 4096].as_slice()),
        ]);
        assert!(extract_zip_package(&zip[..zip.len() / 2], &dir).is_err());

        assert_eq!(fs::read(dir.join("app.json")).expect("manifest"), br#"{"version":"1.0.0"}"#);
        assert_eq!(fs::read(dir.join("app.exe")).expect("exe"), b"OLD BUILD");
        assert!(leftovers(&dir).is_empty(), "leftovers: {:?}", leftovers(&dir));
        let _ = fs::remove_dir_all(&dir);
    }
}