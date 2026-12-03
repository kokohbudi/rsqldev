//! On-demand native driver download, DBeaver style: fetch, verify sha256, unpack into
//! `<data_dir>/rsqldev/drivers/<id>/<version>/`.

use crate::registry::{Archive, Driver, DriverFile};
use anyhow::{Context, Result, anyhow, bail};
use sha2::{Digest, Sha256};
use std::fs;
use std::io::{Read, Write};
use std::path::{Component, Path, PathBuf};

const MARKER: &str = ".rsqldev-installed";

pub fn drivers_root() -> PathBuf {
    dirs::data_dir().unwrap_or_else(std::env::temp_dir).join("rsqldev").join("drivers")
}

fn target_dir(d: &Driver, f: &DriverFile) -> PathBuf {
    drivers_root().join(&d.id).join(&f.version)
}

/// Folder holding the installed client libraries for this platform, if present.
pub fn installed_dir(d: &Driver) -> Option<PathBuf> {
    let f = d.file_for_host()?;
    let dir = target_dir(d, f);
    dir.join(MARKER).exists().then_some(dir)
}

/// Installed version of a driver (any version folder with a marker), for update checks.
pub fn installed_version(d: &Driver) -> Option<String> {
    let rd = fs::read_dir(drivers_root().join(&d.id)).ok()?;
    rd.flatten().filter(|e| e.path().join(MARKER).exists()).map(|e| e.file_name().to_string_lossy().into_owned()).max()
}

pub fn remove(d: &Driver) -> Result<()> {
    let p = drivers_root().join(&d.id);
    if p.exists() {
        fs::remove_dir_all(p)?;
    }
    Ok(())
}

/// Download and install. `progress(done, total)` returns false to abort.
pub fn install(d: &Driver, progress: &mut dyn FnMut(u64, Option<u64>) -> bool) -> Result<PathBuf> {
    let f = d.file_for_host().ok_or_else(|| anyhow!("{} has no download for this platform; choose the client folder manually", d.label))?;
    let dest = target_dir(d, f);
    let parent = dest.parent().unwrap();
    fs::create_dir_all(parent)?;
    let tmp = parent.join(format!(".download-{}", f.version));
    fetch(&f.url, &f.sha256, &tmp, progress)?;
    let staging = parent.join(format!(".staging-{}", f.version));
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging)?;
    let res = match f.archive {
        Archive::Zip => unzip(&tmp, &staging, f.strip),
        Archive::Tgz => untgz(&tmp, &staging, f.strip),
        Archive::Dmg => undmg(&tmp, &staging),
    };
    let _ = fs::remove_file(&tmp);
    if let Err(e) = res {
        let _ = fs::remove_dir_all(&staging);
        return Err(e);
    }
    let _ = fs::remove_dir_all(&dest);
    fs::rename(&staging, &dest)?;
    fs::write(dest.join(MARKER), &f.url)?;
    Ok(dest)
}

fn fetch(url: &str, sha256: &str, out: &Path, progress: &mut dyn FnMut(u64, Option<u64>) -> bool) -> Result<()> {
    let client = reqwest::blocking::Client::builder().timeout(None).user_agent("rsqldev").build()?;
    let mut resp = client.get(url).send()?.error_for_status().with_context(|| format!("GET {url}"))?;
    let total = resp.content_length();
    let mut file = fs::File::create(out)?;
    let mut hasher = Sha256::new();
    let mut buf = vec![0u8; 256 * 1024];
    let mut done = 0u64;
    loop {
        let n = resp.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        file.write_all(&buf[..n])?;
        done += n as u64;
        if !progress(done, total) {
            drop(file);
            let _ = fs::remove_file(out);
            bail!("download cancelled");
        }
    }
    let got = crate::hex(&hasher.finalize());
    if !got.eq_ignore_ascii_case(sha256) {
        let _ = fs::remove_file(out);
        bail!("checksum mismatch for {url}: expected {sha256}, got {got}");
    }
    Ok(())
}

/// Drop the first `strip` components; refuse anything that is not a plain relative path.
fn safe_rel(p: &Path, strip: usize) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for (i, c) in p.components().enumerate() {
        match c {
            Component::Normal(s) if i >= strip => out.push(s),
            Component::Normal(_) => {}
            _ => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

fn unzip(file: &Path, dest: &Path, strip: usize) -> Result<()> {
    let mut z = zip::ZipArchive::new(fs::File::open(file)?)?;
    for i in 0..z.len() {
        let mut e = z.by_index(i)?;
        let Some(name) = e.enclosed_name() else { continue };
        let Some(rel) = safe_rel(&name, strip) else { continue };
        let path = dest.join(rel);
        if e.is_dir() {
            fs::create_dir_all(&path)?;
            continue;
        }
        fs::create_dir_all(path.parent().unwrap())?;
        // Linux Instant Client ships libclntsh.so etc. as symlinks to the versioned library.
        #[cfg(unix)]
        if e.is_symlink() {
            let mut target = String::new();
            std::io::Read::read_to_string(&mut e, &mut target)?;
            // Only links to a sibling file: never out of the install folder.
            if target.is_empty() || target.contains(['/', '\\']) || target == ".." {
                continue;
            }
            let _ = fs::remove_file(&path);
            std::os::unix::fs::symlink(&target, &path)?;
            continue;
        }
        std::io::copy(&mut e, &mut fs::File::create(&path)?)?;
        #[cfg(unix)]
        if let Some(mode) = e.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(&path, fs::Permissions::from_mode(mode & 0o777))?;
        }
    }
    Ok(())
}

fn untgz(file: &Path, dest: &Path, strip: usize) -> Result<()> {
    let mut a = tar::Archive::new(flate2::read::GzDecoder::new(fs::File::open(file)?));
    for e in a.entries()? {
        let mut e = e?;
        let Some(rel) = safe_rel(&e.path()?, strip) else { continue };
        let path = dest.join(rel);
        if let Some(p) = path.parent() {
            fs::create_dir_all(p)?;
        }
        e.unpack(&path)?;
    }
    Ok(())
}

#[cfg(target_os = "macos")]
fn undmg(file: &Path, dest: &Path) -> Result<()> {
    use std::process::Command;
    let mnt = dest.with_extension("mnt");
    fs::create_dir_all(&mnt)?;
    let ok = Command::new("hdiutil").args(["attach", "-nobrowse", "-readonly", "-mountpoint"]).arg(&mnt).arg(file).status()?.success();
    if !ok {
        bail!("hdiutil attach failed");
    }
    // ditto keeps the libclntsh.dylib.* symlinks intact.
    let copied = Command::new("ditto").arg(&mnt).arg(dest).status();
    let _ = Command::new("hdiutil").args(["detach", "-quiet"]).arg(&mnt).status();
    let _ = fs::remove_dir(&mnt);
    if !copied?.success() {
        bail!("copy from disk image failed");
    }
    Ok(())
}

#[cfg(not(target_os = "macos"))]
fn undmg(_: &Path, _: &Path) -> Result<()> {
    bail!(".dmg archives are macOS only")
}

/// Where people download rsqldev.
pub const DOWNLOAD_PAGE: &str = "https://kokohbudi.github.io/rsqldev/";

/// The latest GitHub release: its version (`0.2.2`) and, when it has one for this platform,
/// the archive to update from: (url, sha256).
pub struct Release {
    pub version: String,
    pub asset: Option<(String, String)>,
    /// Release notes (Markdown, from CHANGELOG.md via release.yml).
    pub notes: String,
    /// Publish date, `2026-12-03`.
    pub date: String,
    /// The release's web page.
    pub page: String,
}

/// Release archive name for this build's platform (as `.github/workflows/build.yml` names them).
fn asset_name() -> Option<String> {
    match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", _) => Some("rsqldev-macos-universal.zip".into()),
        ("windows", "x86_64") => Some("rsqldev-windows-x64.zip".into()),
        ("linux", a @ ("x86_64" | "aarch64")) => Some(format!("rsqldev-linux-{a}.tar.gz")),
        _ => None,
    }
}

/// The newest release. A pre-release build (`0.8.5-rc1`) also sees pre-releases, so test
/// versions update to each other; a normal build only sees GitHub's "latest" release.
pub fn latest_release() -> Result<Release> {
    let pre = env!("CARGO_PKG_VERSION").contains('-');
    let url = if pre { "https://api.github.com/repos/kokohbudi/rsqldev/releases?per_page=10" } else { "https://api.github.com/repos/kokohbudi/rsqldev/releases/latest" };
    let r = reqwest::blocking::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .user_agent(concat!("rsqldev/", env!("CARGO_PKG_VERSION")))
        .build()?
        .get(url)
        .send()?
        .error_for_status()?;
    parse_release(&r.text()?)
}

/// One release object, or a list of them (the newest non-draft wins).
fn parse_release(json: &str) -> Result<Release> {
    let v: serde_json::Value = serde_json::from_str(json)?;
    let v = match v.as_array() {
        Some(list) => list
            .iter()
            .filter(|r| !r["draft"].as_bool().unwrap_or(false) && r["tag_name"].is_string())
            .max_by(|a, b| {
                let (a, b) = (a["tag_name"].as_str().unwrap().trim_start_matches('v'), b["tag_name"].as_str().unwrap().trim_start_matches('v'));
                if is_newer(a, b) { std::cmp::Ordering::Greater } else if is_newer(b, a) { std::cmp::Ordering::Less } else { std::cmp::Ordering::Equal }
            })
            .ok_or_else(|| anyhow!("no releases"))?,
        None => &v,
    };
    let tag = v["tag_name"].as_str().ok_or_else(|| anyhow!("no tag_name in the release"))?;
    let name = asset_name();
    // No digest (older releases) = no verified download: the user gets the download page.
    let asset = v["assets"].as_array().into_iter().flatten().find(|a| name.as_deref() == a["name"].as_str()).and_then(|a| {
        let sha = a["digest"].as_str()?.strip_prefix("sha256:")?;
        Some((a["browser_download_url"].as_str()?.to_string(), sha.to_string()))
    });
    let text = |k: &str| v[k].as_str().unwrap_or_default().to_string();
    Ok(Release {
        version: tag.trim_start_matches('v').to_string(),
        asset,
        notes: text("body").replace("\r\n", "\n"),
        date: text("published_at").chars().take(10).collect(),
        page: v["html_url"].as_str().unwrap_or(DOWNLOAD_PAGE).to_string(),
    })
}

const UPDATE_DIR: &str = ".rsqldev-update";

/// Download this platform's release archive (sha256-checked) and put it in place of the
/// running install; the running process keeps its old files until it exits. Returns the
/// program to start for the new version.
/// macOS: the whole `.app` bundle is swapped. Windows / Linux: every file of the archive whose
/// name exists next to the executable is replaced (the exe and its DLLs; on Linux the binary
/// in ~/.local/bin alone, not the archive's install.sh / icon).
pub fn self_update(url: &str, sha256: &str, progress: &mut dyn FnMut(u64, Option<u64>) -> bool) -> Result<PathBuf> {
    // Taken before the swap: on Linux /proc/self/exe follows the renamed old file.
    let exe = std::env::current_exe()?.canonicalize()?;
    swap_in(exe, url.ends_with(".zip"), |archive| fetch(url, sha256, archive, progress))
}

/// [`self_update`] for the install of `exe`; `get` writes the release archive to the given path.
fn swap_in(exe: PathBuf, zip: bool, get: impl FnOnce(&Path) -> Result<()>) -> Result<PathBuf> {
    let bundle = exe.ancestors().nth(3).filter(|p| cfg!(target_os = "macos") && p.extension().is_some_and(|e| e == "app")).map(Path::to_path_buf);
    let dir = exe.parent().ok_or_else(|| anyhow!("no folder for {}", exe.display()))?.to_path_buf();
    // Staging next to what is replaced, so the final renames stay on one volume.
    let staging = match &bundle {
        Some(b) => b.parent().ok_or_else(|| anyhow!("no folder for {}", b.display()))?.join(UPDATE_DIR),
        None => dir.join(UPDATE_DIR),
    };
    let _ = fs::remove_dir_all(&staging);
    fs::create_dir_all(&staging).with_context(|| format!("cannot write to {}", staging.parent().unwrap().display()))?;
    let archive = staging.join("download");
    get(&archive)?;
    let new = staging.join("new");
    fs::create_dir_all(&new)?;
    match &bundle {
        Some(b) => {
            // ditto keeps the bundle's signature, symlinks and modes.
            if !std::process::Command::new("ditto").args(["-x", "-k"]).arg(&archive).arg(&new).status()?.success() {
                bail!("could not unpack {}", archive.display());
            }
            let app = new.join("rsqldev.app");
            if !app.is_dir() {
                bail!("the update has no rsqldev.app");
            }
            let old = staging.join("old.app");
            fs::rename(b, &old).with_context(|| format!("cannot replace {}", b.display()))?;
            if let Err(e) = fs::rename(&app, b) {
                let _ = fs::rename(&old, b);
                return Err(e).with_context(|| format!("cannot replace {}", b.display()));
            }
        }
        None => {
            if zip { unzip(&archive, &new, 1)? } else { untgz(&archive, &new, 1)? }
            if !new.join(exe.file_name().unwrap()).is_file() {
                bail!("the update has no {}", exe.file_name().unwrap().to_string_lossy());
            }
            for e in fs::read_dir(&new)? {
                let e = e?;
                let dst = dir.join(e.file_name());
                if !e.file_type()?.is_file() || !dst.is_file() {
                    continue;
                }
                // A running exe / loaded DLL cannot be overwritten on Windows, but renamed.
                let old = staging.join(e.file_name());
                fs::rename(&dst, &old).with_context(|| format!("cannot replace {}", dst.display()))?;
                if let Err(e2) = fs::rename(e.path(), &dst) {
                    let _ = fs::rename(&old, &dst);
                    return Err(e2).with_context(|| format!("cannot replace {}", dst.display()));
                }
            }
        }
    }
    Ok(exe)
}

/// At start: remove what the last update left behind (old files, the download).
pub fn cleanup_update() {
    let Ok(exe) = std::env::current_exe() else { return };
    for dir in exe.ancestors().skip(1).take(4) {
        let _ = fs::remove_dir_all(dir.join(UPDATE_DIR));
    }
}

/// `latest` is a higher version than `current`: dotted numbers, then a release beats its
/// pre-releases (`0.8.5` > `0.8.5-rc2`), and pre-releases compare by label and number
/// (`rc10` > `rc2` > `beta3`).
pub fn is_newer(latest: &str, current: &str) -> bool {
    fn key(v: &str) -> (Vec<u64>, bool, String, u64) {
        let (core, pre) = v.split_once('-').map_or((v, None), |(c, p)| (c, Some(p)));
        let nums = core.split('.').map(|p| p.parse().unwrap_or(0)).collect();
        let pre = pre.unwrap_or_default();
        let digits = pre.trim_start_matches(|c: char| !c.is_ascii_digit());
        (nums, pre.is_empty(), pre[..pre.len() - digits.len()].to_string(), digits.parse().unwrap_or(0))
    }
    key(latest) > key(current)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_order_pre_releases() {
        assert!(is_newer("0.8.5", "0.8.4"));
        assert!(is_newer("0.10.0", "0.9.9"));
        assert!(is_newer("0.8.5-rc2", "0.8.5-rc1"));
        assert!(is_newer("0.8.5-rc10", "0.8.5-rc2"));
        assert!(is_newer("0.8.5", "0.8.5-rc2"));
        assert!(is_newer("0.8.5-rc1", "0.8.4"));
        assert!(!is_newer("0.8.5-rc1", "0.8.5"));
        assert!(!is_newer("0.8.4", "0.8.4"));
    }

    /// The pre-release feed is a list: the highest version wins, drafts are skipped.
    #[test]
    fn release_list_picks_newest() {
        let json = r#"[{"tag_name":"v0.9.0","draft":true},{"tag_name":"v0.8.5-rc1","body":"a"},{"tag_name":"v0.8.5-rc2","body":"b\r\nc","published_at":"2026-12-04T01:02:03Z","html_url":"p"},{"tag_name":"v0.8.4"}]"#;
        let r = parse_release(json).unwrap();
        assert_eq!((r.version.as_str(), r.notes.as_str(), r.date.as_str(), r.page.as_str()), ("0.8.5-rc2", "b\nc", "2026-12-04", "p"));
    }

    #[test]
    fn release_asset_for_this_platform() {
        let name = asset_name().unwrap();
        let json = format!(
            r#"{{"tag_name":"v0.8.3","assets":[{{"name":"other.zip","digest":"sha256:00","browser_download_url":"u0"}},{{"name":"{name}","digest":"sha256:ab12","browser_download_url":"u1"}}]}}"#
        );
        let r = parse_release(&json).unwrap();
        assert_eq!((r.version.as_str(), r.asset), ("0.8.3", Some(("u1".to_string(), "ab12".to_string()))));
        // No digest: no update in place.
        let r = parse_release(&json.replace("sha256:ab12", "")).unwrap();
        assert!(r.asset.is_none());
    }

    /// Linux / Windows layout: files named like ones next to the exe are replaced, others
    /// (install.sh) are not added; the old exe is kept aside for cleanup.
    #[test]
    fn update_replaces_files_next_to_exe() {
        let root = std::env::temp_dir().join(format!("rsqldev-upd-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let dir = root.join("bin");
        fs::create_dir_all(&dir).unwrap();
        fs::write(dir.join("rsqldev"), "old").unwrap();
        fs::write(dir.join("other"), "mine").unwrap();
        let src = root.join("src/rsqldev-linux-x");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("rsqldev"), "new").unwrap();
        fs::write(src.join("install.sh"), "x").unwrap();
        let tgz = root.join("a.tar.gz");
        let mut t = tar::Builder::new(flate2::write::GzEncoder::new(fs::File::create(&tgz).unwrap(), flate2::Compression::fast()));
        t.append_dir_all("rsqldev-linux-x", &src).unwrap();
        t.into_inner().unwrap().finish().unwrap();
        let exe = swap_in(dir.join("rsqldev"), false, |a| Ok(fs::copy(&tgz, a).map(|_| ())?)).unwrap();
        assert_eq!(exe, dir.join("rsqldev"));
        assert_eq!(fs::read_to_string(dir.join("rsqldev")).unwrap(), "new");
        assert_eq!(fs::read_to_string(dir.join("other")).unwrap(), "mine");
        assert!(!dir.join("install.sh").exists());
        assert_eq!(fs::read_to_string(dir.join(UPDATE_DIR).join("rsqldev")).unwrap(), "old");
        // An archive without the exe changes nothing.
        let bad = swap_in(dir.join("other"), false, |a| Ok(fs::copy(&tgz, a).map(|_| ())?));
        assert!(bad.is_err() && fs::read_to_string(dir.join("other")).unwrap() == "mine");
        let _ = fs::remove_dir_all(&root);
    }

    /// macOS: the whole .app bundle is swapped (ditto zip, as the release builds it).
    #[cfg(target_os = "macos")]
    #[test]
    fn update_swaps_app_bundle() {
        use std::process::Command;
        let root = std::env::temp_dir().join(format!("rsqldev-updmac-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        let mk = |base: &Path, body: &str| {
            let m = base.join("rsqldev.app/Contents/MacOS");
            fs::create_dir_all(&m).unwrap();
            fs::write(m.join("rsqldev"), body).unwrap();
        };
        mk(&root.join("Applications"), "old");
        mk(&root.join("build"), "new");
        let zip = root.join("u.zip");
        assert!(Command::new("ditto").args(["-c", "-k", "--keepParent"]).arg(root.join("build/rsqldev.app")).arg(&zip).status().unwrap().success());
        let exe = root.join("Applications/rsqldev.app/Contents/MacOS/rsqldev");
        let got = swap_in(exe.clone(), true, |a| Ok(fs::copy(&zip, a).map(|_| ())?)).unwrap();
        assert_eq!(got, exe);
        assert_eq!(fs::read_to_string(&exe).unwrap(), "new");
        assert!(root.join("Applications").join(UPDATE_DIR).join("old.app").is_dir());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn versions() {
        assert!(is_newer("0.10.0", "0.9.9") && is_newer("0.2.3", "0.2.2") && !is_newer("0.2.2", "0.2.2") && !is_newer("0.2.1", "0.2.2"));
    }

    #[cfg(unix)]
    #[test]
    fn zip_symlinks() {
        use std::io::Write;
        let dir = std::env::temp_dir().join(format!("rsq-zip-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let zf = dir.join("t.zip");
        let mut w = zip::ZipWriter::new(fs::File::create(&zf).unwrap());
        let o = zip::write::SimpleFileOptions::default();
        w.start_file("ic/libclntsh.so.23.1", o).unwrap();
        w.write_all(b"lib").unwrap();
        w.add_symlink("ic/libclntsh.so", "libclntsh.so.23.1", o).unwrap();
        w.add_symlink("ic/evil", "../../etc/passwd", o).unwrap();
        w.finish().unwrap();
        let out = dir.join("out");
        unzip(&zf, &out, 1).unwrap();
        assert_eq!(fs::read(out.join("libclntsh.so")).unwrap(), b"lib");
        assert!(fs::symlink_metadata(out.join("libclntsh.so")).unwrap().file_type().is_symlink());
        assert!(!out.join("evil").exists() && fs::symlink_metadata(out.join("evil")).is_err());
        let _ = fs::remove_dir_all(&dir);
    }

    #[test]
    fn rel_paths() {
        assert_eq!(safe_rel(Path::new("instantclient_23/oci.dll"), 1), Some(PathBuf::from("oci.dll")));
        assert_eq!(safe_rel(Path::new("a/../../etc/passwd"), 0), None);
        assert_eq!(safe_rel(Path::new("/abs"), 0), None);
        assert_eq!(safe_rel(Path::new("top"), 1), None);
    }
}
