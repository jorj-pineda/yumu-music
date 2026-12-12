//! Yumu's own copy of yt-dlp, downloaded on first run into its data folder.
//!
//! It comes from yt-dlp's GitHub releases, is checked against the SHA-256 sums
//! published with the same release, and is unpacked next to a version file.
//! Playback runs this copy when it exists, and a yt-dlp on PATH otherwise, so
//! a system copy carries playback until the download finishes.
//!
//! yt-dlp's folder builds (`yt-dlp_macos.zip` and friends) are used instead of
//! its single-file builds: those unpack themselves on every start, and on
//! macOS that cost about 10 s before each song (measured 2026-12-11).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// Where yt-dlp's releases are listed and downloaded.
const YT_DLP_LATEST: &str = "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest";
const YT_DLP_DOWNLOAD: &str = "https://github.com/yt-dlp/yt-dlp/releases/download";

/// The largest download accepted, well above yt-dlp's (about 55 MB).
const MAX_DOWNLOAD: u64 = 300 * 1024 * 1024;

/// The folder under the tools folder that holds yt-dlp.
const YT_DLP_DIR: &str = "yt-dlp";

/// The file in that folder naming the release it came from.
const VERSION_FILE: &str = "yumu-version.txt";

/// Where Yumu keeps the programs it downloads, or `None` when the system
/// does not say where the user's data goes.
pub fn tools_dir() -> Option<PathBuf> {
    #[cfg(target_os = "macos")]
    {
        let home = std::env::var_os("HOME")?;
        Some(PathBuf::from(home).join("Library/Application Support/Yumu/tools"))
    }
    #[cfg(target_os = "windows")]
    {
        let local = std::env::var_os("LOCALAPPDATA")?;
        Some(PathBuf::from(local).join("Yumu").join("tools"))
    }
    #[cfg(not(any(target_os = "macos", target_os = "windows")))]
    {
        let data = std::env::var_os("XDG_DATA_HOME")
            .filter(|dir| !dir.is_empty())
            .map(PathBuf::from)
            .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")))?;
        Some(data.join("yumu").join("tools"))
    }
}

/// A yt-dlp folder build: the zip to download and the program inside it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Asset {
    pub zip: &'static str,
    pub program: &'static str,
}

/// The yt-dlp build for this computer, or `None` where yt-dlp publishes none.
pub fn yt_dlp_asset() -> Option<Asset> {
    let (zip, program) = if cfg!(target_os = "macos") {
        // A universal build: Apple silicon and Intel.
        ("yt-dlp_macos.zip", "yt-dlp_macos")
    } else if cfg!(target_os = "windows") {
        if cfg!(target_arch = "aarch64") {
            ("yt-dlp_win_arm64.zip", "yt-dlp_arm64.exe")
        } else if cfg!(target_arch = "x86_64") {
            ("yt-dlp_win.zip", "yt-dlp.exe")
        } else {
            return None;
        }
    } else if cfg!(target_os = "linux") {
        let musl = cfg!(target_env = "musl");
        if cfg!(target_arch = "x86_64") {
            if musl {
                ("yt-dlp_musllinux.zip", "yt-dlp_musllinux")
            } else {
                ("yt-dlp_linux.zip", "yt-dlp_linux")
            }
        } else if cfg!(target_arch = "aarch64") {
            if musl {
                ("yt-dlp_musllinux_aarch64.zip", "yt-dlp_musllinux_aarch64")
            } else {
                ("yt-dlp_linux_aarch64.zip", "yt-dlp_linux_aarch64")
            }
        } else {
            return None;
        }
    } else {
        return None;
    };
    Some(Asset { zip, program })
}

/// Yumu's own yt-dlp under `tools`, when it is installed.
pub fn installed_yt_dlp(tools: &Path) -> Option<PathBuf> {
    let program = tools.join(YT_DLP_DIR).join(yt_dlp_asset()?.program);
    program.is_file().then_some(program)
}

/// The yt-dlp playback runs: Yumu's own copy when it is installed, otherwise
/// whatever `yt-dlp` the system finds on PATH.
pub fn yt_dlp_program() -> PathBuf {
    tools_dir()
        .and_then(|tools| installed_yt_dlp(&tools))
        .unwrap_or_else(|| PathBuf::from("yt-dlp"))
}

/// Whether a `yt-dlp` is on PATH, to carry playback while Yumu's own copy
/// downloads. Reads directories, so call it off the UI thread.
pub fn system_yt_dlp_exists() -> bool {
    let Some(path) = std::env::var_os("PATH") else {
        return false;
    };
    let name = if cfg!(windows) {
        "yt-dlp.exe"
    } else {
        "yt-dlp"
    };
    std::env::split_paths(&path).any(|dir| dir.join(name).is_file())
}

/// The expected SHA-256 of `name` in a `SHA2-256SUMS` file
/// (`<64 hex digits>  <name>` per line).
pub fn expected_sha256(sums: &str, name: &str) -> Option<[u8; 32]> {
    sums.lines().find_map(|line| {
        let (hash, file) = line.split_once(char::is_whitespace)?;
        if file.trim_start().trim_start_matches('*') != name {
            return None;
        }
        decode_hex(hash)
    })
}

fn decode_hex(hex: &str) -> Option<[u8; 32]> {
    let bytes = hex.as_bytes();
    if bytes.len() != 64 {
        return None;
    }
    let mut out = [0u8; 32];
    for (i, pair) in bytes.chunks(2).enumerate() {
        let digit = |b: u8| (b as char).to_digit(16);
        out[i] = (digit(pair[0])? * 16 + digit(pair[1])?) as u8;
    }
    Some(out)
}

/// How far a download has come, for the player bar.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Progress {
    pub done: u64,
    pub total: Option<u64>,
}

/// Downloads, checks and unpacks the latest yt-dlp into `tools`, replacing
/// any copy already there in one step. Returns the release installed.
///
/// `progress` is called as bytes arrive. Writing the download to disk happens
/// here, so run this on the backend runtime, never the UI thread.
pub async fn install_yt_dlp(
    client: &reqwest::Client,
    tools: &Path,
    progress: impl Fn(Progress),
) -> Result<String, String> {
    let asset = yt_dlp_asset().ok_or("yt-dlp has no build for this computer.")?;
    let release: serde_json::Value = get(client, YT_DLP_LATEST)
        .await?
        .json()
        .await
        .map_err(|_| "GitHub sent an unreadable release list.".to_string())?;
    let tag = release["tag_name"]
        .as_str()
        .filter(|tag| {
            !tag.is_empty()
                && tag
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '.' || c == '-')
        })
        .ok_or("GitHub sent no usable yt-dlp release.")?
        .to_string();
    let sums = get(client, &format!("{YT_DLP_DOWNLOAD}/{tag}/SHA2-256SUMS"))
        .await?
        .text()
        .await
        .map_err(|_| "Could not read yt-dlp's checksums.".to_string())?;
    let expected = expected_sha256(&sums, asset.zip)
        .ok_or("yt-dlp's checksums do not list this computer's build.")?;

    std::fs::create_dir_all(tools)
        .map_err(|e| format!("Could not create {}: {e}", tools.display()))?;
    let zip_path = tools.join(format!("{}.part", asset.zip));
    let result = download_checked(
        client,
        &format!("{YT_DLP_DOWNLOAD}/{tag}/{}", asset.zip),
        &zip_path,
        expected,
        &progress,
    )
    .await;
    if let Err(why) = result {
        let _ = std::fs::remove_file(&zip_path);
        return Err(why);
    }
    let tools = tools.to_path_buf();
    let unpacked = tokio::task::spawn_blocking({
        let tag = tag.clone();
        move || {
            let result = unpack_into_place(&zip_path, &tools, YT_DLP_DIR, &tag);
            let _ = std::fs::remove_file(&zip_path);
            result?;
            // macOS checks a new program on its first start, which took
            // about 10 s for yt-dlp: pay that now instead of on a song.
            if let Some(program) = installed_yt_dlp(&tools) {
                let _ = std::process::Command::new(program)
                    .arg("--version")
                    .stdin(std::process::Stdio::null())
                    .stdout(std::process::Stdio::null())
                    .stderr(std::process::Stdio::null())
                    .status();
            }
            Ok::<_, String>(())
        }
    })
    .await;
    match unpacked {
        Ok(Ok(())) => Ok(tag),
        Ok(Err(why)) => Err(why),
        Err(_) => Err("Unpacking yt-dlp stopped unexpectedly.".into()),
    }
}

async fn get(client: &reqwest::Client, url: &str) -> Result<reqwest::Response, String> {
    let response = client
        .get(url)
        .send()
        .await
        .map_err(|_| "Could not reach GitHub. Check your connection.".to_string())?;
    if !response.status().is_success() {
        return Err(format!("GitHub answered {} for {url}", response.status()));
    }
    Ok(response)
}

/// Streams `url` to `path`, hashing as it goes, and fails unless the bytes
/// match `expected`.
async fn download_checked(
    client: &reqwest::Client,
    url: &str,
    path: &Path,
    expected: [u8; 32],
    progress: &impl Fn(Progress),
) -> Result<(), String> {
    let mut response = get(client, url).await?;
    let total = response.content_length();
    if total.is_some_and(|len| len > MAX_DOWNLOAD) {
        return Err("The yt-dlp download is unexpectedly large.".into());
    }
    let mut file =
        std::fs::File::create(path).map_err(|e| format!("Could not save the download: {e}"))?;
    let mut hasher = Sha256::new();
    let mut done = 0u64;
    progress(Progress { done, total });
    loop {
        let chunk = response
            .chunk()
            .await
            .map_err(|_| "The download was interrupted. Check your connection.".to_string())?;
        let Some(chunk) = chunk else { break };
        done += chunk.len() as u64;
        if done > MAX_DOWNLOAD {
            return Err("The yt-dlp download is unexpectedly large.".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .map_err(|e| format!("Could not save the download: {e}"))?;
        progress(Progress { done, total });
    }
    file.sync_all()
        .map_err(|e| format!("Could not save the download: {e}"))?;
    if hasher.finalize().as_slice() != expected {
        return Err("The yt-dlp download did not match its checksum, so it was deleted.".into());
    }
    Ok(())
}

/// Unpacks `zip` into `tools/<name>` with a version file, through a fresh
/// `<name>.new` folder swapped in only once complete.
fn unpack_into_place(zip: &Path, tools: &Path, name: &str, version: &str) -> Result<(), String> {
    let fresh = tools.join(format!("{name}.new"));
    let old = tools.join(format!("{name}.old"));
    let target = tools.join(name);
    let _ = std::fs::remove_dir_all(&fresh);
    let _ = std::fs::remove_dir_all(&old);
    let file = std::fs::File::open(zip).map_err(|e| format!("Could not open the download: {e}"))?;
    let unpacked = unpack(file, &fresh).and_then(|()| {
        std::fs::write(fresh.join(VERSION_FILE), version)
            .map_err(|e| format!("Could not write {VERSION_FILE}: {e}"))
    });
    if let Err(why) = unpacked {
        let _ = std::fs::remove_dir_all(&fresh);
        return Err(why);
    }
    if target.exists() {
        std::fs::rename(&target, &old)
            .map_err(|e| format!("Could not replace the old yt-dlp: {e}"))?;
    }
    if let Err(e) = std::fs::rename(&fresh, &target) {
        // Put the old copy back rather than leave none.
        let _ = std::fs::rename(&old, &target);
        return Err(format!("Could not put the new yt-dlp in place: {e}"));
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Unpacks a zip into `into`, refusing entries that would land outside it
/// and keeping Unix permission bits so programs stay runnable.
fn unpack(reader: impl Read + std::io::Seek, into: &Path) -> Result<(), String> {
    let bad = |e: zip::result::ZipError| format!("The download is not a valid zip: {e}");
    let mut archive = zip::ZipArchive::new(reader).map_err(bad)?;
    std::fs::create_dir_all(into).map_err(|e| format!("Could not unpack: {e}"))?;
    for i in 0..archive.len() {
        let mut entry = archive.by_index(i).map_err(bad)?;
        let Some(relative) = entry.enclosed_name() else {
            return Err("The download has a file outside its folder.".into());
        };
        let path = into.join(relative);
        if entry.is_dir() {
            std::fs::create_dir_all(&path).map_err(|e| format!("Could not unpack: {e}"))?;
            continue;
        }
        if entry.is_symlink() {
            return Err("The download has a link, which Yumu does not unpack.".into());
        }
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|e| format!("Could not unpack: {e}"))?;
        }
        let mut out = std::fs::File::create(&path).map_err(|e| format!("Could not unpack: {e}"))?;
        std::io::copy(&mut entry, &mut out).map_err(|e| format!("Could not unpack: {e}"))?;
        #[cfg(unix)]
        if let Some(mode) = entry.unix_mode() {
            use std::os::unix::fs::PermissionsExt;
            // Only the permission bits: no setuid, setgid or sticky.
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode & 0o777))
                .map_err(|e| format!("Could not unpack: {e}"))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn checksums_are_found_by_file_name() {
        let sums = "\
a8ecb0d968723bfadfe7df1f68153ac9e95f61beec5382b0f5059081b66969f3  yt-dlp_linux.zip
c3cbf6c48e3bfcee55a645b4d801b3840641ba49e1223afc2c2db42e7d91f58a  yt-dlp_macos.zip
";
        let hash = expected_sha256(sums, "yt-dlp_macos.zip").expect("listed");
        assert_eq!(hash[0], 0xc3);
        assert_eq!(hash[31], 0x8a);
        assert_eq!(
            expected_sha256(sums, "yt-dlp_macos"),
            None,
            "exact names only"
        );
        assert_eq!(
            expected_sha256("zz  yt-dlp_macos.zip", "yt-dlp_macos.zip"),
            None
        );
    }

    #[test]
    fn every_supported_computer_has_a_build() {
        if cfg!(any(
            target_os = "macos",
            target_os = "windows",
            target_os = "linux"
        )) && cfg!(any(target_arch = "x86_64", target_arch = "aarch64"))
        {
            let asset = yt_dlp_asset().expect("a build");
            assert!(asset.zip.ends_with(".zip"));
        }
    }

    fn zip_bytes(entries: &[(&str, &[u8], u32)]) -> Vec<u8> {
        let mut out = std::io::Cursor::new(Vec::new());
        let mut writer = zip::ZipWriter::new(&mut out);
        for (name, data, mode) in entries {
            let options = zip::write::SimpleFileOptions::default()
                .compression_method(zip::CompressionMethod::Deflated)
                .unix_permissions(*mode);
            writer.start_file(*name, options).unwrap();
            writer.write_all(data).unwrap();
        }
        writer.finish().unwrap();
        out.into_inner()
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::current_dir()
            .unwrap()
            .join("target")
            .join("test-tools")
            .join(name);
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    #[test]
    fn a_zip_unpacks_into_place_with_its_version_and_replaces_the_old_copy() {
        let tools = scratch("unpack");
        let zip = tools.join("build.zip");
        std::fs::write(
            &zip,
            zip_bytes(&[("prog", b"new", 0o755), ("_internal/lib", b"x", 0o644)]),
        )
        .unwrap();
        std::fs::create_dir_all(tools.join("yt-dlp")).unwrap();
        std::fs::write(tools.join("yt-dlp/stale"), b"old").unwrap();
        unpack_into_place(&zip, &tools, "yt-dlp", "2026.12.06").unwrap();
        let dir = tools.join("yt-dlp");
        assert_eq!(std::fs::read(dir.join("prog")).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("_internal/lib")).unwrap(), b"x");
        assert_eq!(
            std::fs::read_to_string(dir.join(VERSION_FILE)).unwrap(),
            "2026.12.06"
        );
        assert!(!dir.join("stale").exists(), "the old copy is gone");
        assert!(!tools.join("yt-dlp.new").exists() && !tools.join("yt-dlp.old").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(dir.join("prog"))
                .unwrap()
                .permissions()
                .mode();
            assert_eq!(mode & 0o777, 0o755);
        }
    }

    #[test]
    fn a_zip_reaching_outside_its_folder_is_refused_and_leaves_the_old_copy() {
        let tools = scratch("escape");
        let zip = tools.join("bad.zip");
        std::fs::write(&zip, zip_bytes(&[("../evil", b"x", 0o644)])).unwrap();
        std::fs::create_dir_all(tools.join("yt-dlp")).unwrap();
        std::fs::write(tools.join("yt-dlp/prog"), b"old").unwrap();
        assert!(unpack_into_place(&zip, &tools, "yt-dlp", "v").is_err());
        assert!(!tools.join("evil").exists());
        assert_eq!(std::fs::read(tools.join("yt-dlp/prog")).unwrap(), b"old");
        assert!(!tools.join("yt-dlp.new").exists());
    }
}
