//! Yumu's own copies of yt-dlp and Deno, downloaded on first run into its
//! data folder.
//!
//! Each comes from its project's GitHub releases, is checked against the
//! SHA-256 sums published with the same release, and is unpacked next to a
//! version file. Playback runs Yumu's yt-dlp when it exists, and a yt-dlp on
//! PATH otherwise, so a system copy carries playback until the download
//! finishes. yt-dlp needs Deno only for its default clients, the fallback
//! when the fast visionOS client gives no audio.
//!
//! yt-dlp's folder builds (`yt-dlp_macos.zip` and friends) are used instead of
//! its single-file builds: those unpack themselves on every start, and on
//! macOS that cost about 10 s before each song (measured 2026-12-11).

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use sha2::{Digest, Sha256};

/// The largest download accepted, well above yt-dlp's (about 55 MB on macOS,
/// 24 MB on Windows) and Deno's (about 45 MB).
const MAX_DOWNLOAD: u64 = 300 * 1024 * 1024;

/// A program Yumu downloads and keeps up to date itself.
#[derive(Debug)]
pub struct Tool {
    /// Its name in messages.
    pub name: &'static str,
    /// The folder under the tools folder that holds it.
    dir: &'static str,
    /// Where its latest release is described, and its files downloaded.
    latest: &'static str,
    download: &'static str,
    /// Its build for this computer.
    asset: fn() -> Option<Asset>,
    /// How each release publishes its checksums.
    sums: Sums,
    /// How often to look for a newer release.
    check_every: std::time::Duration,
}

#[derive(Debug)]
enum Sums {
    /// One file listing every file of the release (`<hash>  <name>`).
    Listing(&'static str),
    /// A `<file>.sha256sum` next to each file.
    PerFile,
}

pub const YT_DLP: Tool = Tool {
    name: "yt-dlp",
    dir: "yt-dlp",
    latest: "https://api.github.com/repos/yt-dlp/yt-dlp/releases/latest",
    download: "https://github.com/yt-dlp/yt-dlp/releases/download",
    asset: yt_dlp_asset,
    sums: Sums::Listing("SHA2-256SUMS"),
    // YouTube breaks yt-dlp often; fixes ship within days.
    check_every: std::time::Duration::from_secs(24 * 60 * 60),
};

pub const DENO: Tool = Tool {
    name: "Deno",
    dir: "deno",
    latest: "https://api.github.com/repos/denoland/deno/releases/latest",
    download: "https://github.com/denoland/deno/releases/download",
    asset: deno_asset,
    sums: Sums::PerFile,
    check_every: std::time::Duration::from_secs(7 * 24 * 60 * 60),
};

/// Whether [`install`] gets a missing copy or brings one up to date.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Mode {
    /// Only when no copy is installed.
    Missing,
    /// Replace the installed copy when a newer release is out and the last
    /// look is older than the tool's interval (or always, when forced).
    Update { forced: bool },
}

/// The file recording when each tool last looked for a newer release.
const CHECKS_FILE: &str = "last-checks.json";

/// When `tool` last looked for a newer release, in seconds since 1970.
fn last_check(tool: &Tool, tools: &Path) -> Option<u64> {
    let text = std::fs::read_to_string(tools.join(CHECKS_FILE)).ok()?;
    let json: serde_json::Value = serde_json::from_str(&text).ok()?;
    json[tool.dir].as_u64()
}

fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

/// Whether `tool` is due to look for a newer release at `now`. A clock set
/// back counts as due, so a wrong future time cannot stop updates.
fn update_due(tool: &Tool, tools: &Path, now: u64) -> bool {
    match last_check(tool, tools) {
        Some(last) if last <= now => now - last >= tool.check_every.as_secs(),
        _ => true,
    }
}

/// Records that `tool` looked for a newer release at `now`, keeping the
/// other tools' times. Written whole to a temporary file and renamed, so a
/// crash never leaves half a file. Only called while holding the lock.
fn record_check(tool: &Tool, tools: &Path, now: u64) {
    let path = tools.join(CHECKS_FILE);
    let mut json = std::fs::read_to_string(&path)
        .ok()
        .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        .filter(serde_json::Value::is_object)
        .unwrap_or_else(|| serde_json::json!({}));
    json[tool.dir] = now.into();
    let temp = tools.join(format!("{CHECKS_FILE}.tmp"));
    if std::fs::write(&temp, json.to_string()).is_ok() {
        let _ = std::fs::rename(&temp, &path);
    }
}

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

/// A build of a tool: the zip to download and the program inside it.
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

/// The Deno build for this computer. Deno publishes none for musl Linux.
fn deno_asset() -> Option<Asset> {
    let zip = match (std::env::consts::OS, std::env::consts::ARCH) {
        ("macos", "aarch64") => "deno-aarch64-apple-darwin.zip",
        ("macos", "x86_64") => "deno-x86_64-apple-darwin.zip",
        ("windows", "aarch64") => "deno-aarch64-pc-windows-msvc.zip",
        ("windows", "x86_64") => "deno-x86_64-pc-windows-msvc.zip",
        ("linux", "aarch64") if !cfg!(target_env = "musl") => "deno-aarch64-unknown-linux-gnu.zip",
        ("linux", "x86_64") if !cfg!(target_env = "musl") => "deno-x86_64-unknown-linux-gnu.zip",
        _ => return None,
    };
    let program = if cfg!(windows) { "deno.exe" } else { "deno" };
    Some(Asset { zip, program })
}

/// Yumu's own copy of `tool` under `tools`, when it is installed.
///
/// The version file is written only once the copy has been checked to run,
/// so a copy still being checked, or one an interrupted install left, is not
/// used.
pub fn installed(tool: &Tool, tools: &Path) -> Option<PathBuf> {
    let dir = tools.join(tool.dir);
    let program = dir.join((tool.asset)()?.program);
    (program.is_file() && dir.join(VERSION_FILE).is_file()).then_some(program)
}

/// Yumu's own yt-dlp under `tools`, when it is installed.
pub fn installed_yt_dlp(tools: &Path) -> Option<PathBuf> {
    installed(&YT_DLP, tools)
}

/// The yt-dlp playback runs: Yumu's own copy when it is installed, otherwise
/// whatever `yt-dlp` the system finds on PATH.
pub fn yt_dlp_program() -> PathBuf {
    tools_dir()
        .and_then(|tools| installed_yt_dlp(&tools))
        .unwrap_or_else(|| PathBuf::from("yt-dlp"))
}

/// Yumu's own Deno, for yt-dlp's fallback clients, when it is installed.
/// Without it yt-dlp looks for a Deno on PATH itself.
pub fn deno_program() -> Option<PathBuf> {
    installed(&DENO, &tools_dir()?)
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

/// The SHA-256 in a single-file checksum: the one 64-digit hex word in it,
/// whether `sha256sum` wrote it or PowerShell's `Get-FileHash` (Deno's
/// Windows builds).
fn single_sha256(text: &str) -> Option<[u8; 32]> {
    let mut hashes = text
        .split(|c: char| c.is_whitespace() || c == ':')
        .filter_map(decode_hex);
    let hash = hashes.next()?;
    hashes.next().is_none().then_some(hash)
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

/// Downloads, checks and unpacks the latest `tool` into `tools`, replacing
/// any copy already there in one step. Returns the release installed.
///
/// `progress` is called as bytes arrive. Writing the download to disk happens
/// here, so run this on the backend runtime, never the UI thread.
///
/// In [`Mode::Update`], the copy in place keeps working until the new one has
/// been checked; if the swap fails (Windows will not move a program that is
/// running), the old copy stays and the next start tries again.
pub async fn install(
    tool: &'static Tool,
    mode: Mode,
    client: &reqwest::Client,
    tools: &Path,
    progress: impl Fn(Progress),
) -> Result<String, String> {
    let name = tool.name;
    let asset = (tool.asset)().ok_or(format!("{name} has no build for this computer."))?;
    std::fs::create_dir_all(tools)
        .map_err(|e| format!("Could not create {}: {e}", tools.display()))?;
    // One install at a time, even across two Yumu windows: the other one
    // waits, and finds the copy this one put in place.
    let _lock = InstallLock::acquire(tools).await?;
    recover(tools, tool.dir);
    remove_leftovers(tools, tool);
    let current = installed(tool, tools).and_then(|_| installed_version(tool, tools));
    match (mode, &current) {
        (Mode::Missing, Some(version)) => return Ok(version.clone()),
        // Another window may have just looked, while this one waited.
        (Mode::Update { forced: false }, Some(version)) if !update_due(tool, tools, now_secs()) => {
            return Ok(version.clone());
        }
        _ => {}
    }
    let release: serde_json::Value = get(client, tool.latest)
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
        .ok_or(format!("GitHub sent no usable {name} release."))?
        .to_string();
    if current.as_deref() == Some(tag.as_str()) {
        record_check(tool, tools, now_secs());
        return Ok(tag);
    }
    let base = format!("{}/{tag}", tool.download);
    let sums_url = match tool.sums {
        Sums::Listing(file) => format!("{base}/{file}"),
        Sums::PerFile => format!("{base}/{}.sha256sum", asset.zip),
    };
    let sums = get(client, &sums_url)
        .await?
        .text()
        .await
        .map_err(|_| format!("Could not read {name}'s checksums."))?;
    let expected = match tool.sums {
        Sums::Listing(_) => expected_sha256(&sums, asset.zip),
        Sums::PerFile => single_sha256(&sums),
    }
    .ok_or(format!(
        "{name}'s checksums do not list this computer's build."
    ))?;
    let zip_path = tools.join(format!("{}.part-{}", asset.zip, std::process::id()));
    let result = download_checked(
        client,
        &format!("{base}/{}", asset.zip),
        &zip_path,
        expected,
        &progress,
    )
    .await;
    if let Err(why) = result {
        let _ = std::fs::remove_file(&zip_path);
        return Err(format!("{name}: {why}"));
    }
    let tools_path = tools.to_path_buf();
    let unpacked = tokio::task::spawn_blocking({
        let tools = tools_path.clone();
        let tag = tag.clone();
        move || {
            let result = unpack_into_place(&zip_path, &tools, tool.dir, &tag, |dir| {
                runs(name, &dir.join(asset.program))
            });
            let _ = std::fs::remove_file(&zip_path);
            result
        }
    })
    .await;
    match unpacked {
        Ok(Ok(())) => {
            record_check(tool, &tools_path, now_secs());
            Ok(tag)
        }
        Ok(Err(why)) => Err(why),
        Err(_) => Err(format!("Unpacking {name} stopped unexpectedly.")),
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
        return Err("The download is unexpectedly large.".into());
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
            return Err("The download is unexpectedly large.".into());
        }
        hasher.update(&chunk);
        file.write_all(&chunk)
            .map_err(|e| format!("Could not save the download: {e}"))?;
        progress(Progress { done, total });
    }
    file.sync_all()
        .map_err(|e| format!("Could not save the download: {e}"))?;
    if hasher.finalize().as_slice() != expected {
        return Err("The download did not match its checksum, so it was deleted.".into());
    }
    Ok(())
}

/// Unpacks `zip` into `tools/<name>` with a version file, through a fresh
/// `<name>.new` folder swapped in only once complete.
///
/// `check` runs on the copy once it is in place; if it fails, the copy is
/// removed and the one before it, if any, comes back.
fn unpack_into_place(
    zip: &Path,
    tools: &Path,
    name: &str,
    version: &str,
    check: impl Fn(&Path) -> Result<(), String>,
) -> Result<(), String> {
    recover(tools, name);
    let fresh = tools.join(format!("{name}.new-{}", std::process::id()));
    let old = tools.join(format!("{name}.old"));
    let target = tools.join(name);
    let _ = std::fs::remove_dir_all(&fresh);
    if target.exists() {
        // The copy in place is the one to keep; a leftover old one is not.
        let _ = std::fs::remove_dir_all(&old);
    }
    let file = std::fs::File::open(zip).map_err(|e| format!("Could not open the download: {e}"))?;
    if let Err(why) = unpack(file, &fresh) {
        let _ = std::fs::remove_dir_all(&fresh);
        return Err(why);
    }
    if target.exists() {
        std::fs::rename(&target, &old)
            .map_err(|e| format!("Could not replace the old {name}: {e}"))?;
    }
    if let Err(e) = std::fs::rename(&fresh, &target) {
        // Put the old copy back rather than leave none.
        let _ = std::fs::remove_dir_all(&fresh);
        let _ = std::fs::rename(&old, &target);
        return Err(format!("Could not put the new {name} in place: {e}"));
    }
    // Checked where it will run, so macOS's first-start check is paid now.
    let checked = check(&target).and_then(|()| {
        std::fs::write(target.join(VERSION_FILE), version)
            .map_err(|e| format!("Could not write {VERSION_FILE}: {e}"))
    });
    if let Err(why) = checked {
        let _ = std::fs::remove_dir_all(&target);
        let _ = std::fs::rename(&old, &target);
        return Err(why);
    }
    let _ = std::fs::remove_dir_all(&old);
    Ok(())
}

/// Removes downloads and unpacked folders an interrupted install left.
/// Only called while holding the install lock.
fn remove_leftovers(tools: &Path, tool: &Tool) {
    let (Some(asset), Ok(entries)) = ((tool.asset)(), std::fs::read_dir(tools)) else {
        return;
    };
    let part = format!("{}.part", asset.zip);
    let fresh = format!("{}.new", tool.dir);
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().into_owned();
        if name.starts_with(&part) {
            let _ = std::fs::remove_file(entry.path());
        } else if name.starts_with(&fresh) {
            let _ = std::fs::remove_dir_all(entry.path());
        }
    }
}

/// Brings back the previous copy of `name` when an install stopped between
/// moving it aside and putting the new one in place.
/// A copy in place without its version file was still being checked.
fn recover(tools: &Path, name: &str) {
    let target = tools.join(name);
    let old = tools.join(format!("{name}.old"));
    if !old.exists() {
        return;
    }
    if target.exists() && !target.join(VERSION_FILE).exists() {
        let _ = std::fs::remove_dir_all(&target);
    }
    if !target.exists() {
        let _ = std::fs::rename(&old, &target);
    }
}

/// Removes what an interrupted install left, unless another Yumu is
/// installing right now. Touches the disk: call it off the UI thread.
pub fn tidy(tools: &Path) {
    let Ok(file) = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(tools.join("install.lock"))
    else {
        return;
    };
    if file.try_lock().is_ok() {
        remove_leftovers(tools, &YT_DLP);
        remove_leftovers(tools, &DENO);
    }
}

/// The release of Yumu's copy of `tool`, from its version file.
fn installed_version(tool: &Tool, tools: &Path) -> Option<String> {
    std::fs::read_to_string(tools.join(tool.dir).join(VERSION_FILE)).ok()
}

/// Whether `program` starts and answers `--version`. On macOS this also pays,
/// once, for the system's check of a new program (about 10 s for yt-dlp),
/// so the first song does not.
fn runs(name: &str, program: &Path) -> Result<(), String> {
    let status = std::process::Command::new(program)
        .arg("--version")
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::null())
        .stderr(std::process::Stdio::null())
        .status();
    match status {
        Ok(status) if status.success() => Ok(()),
        Ok(_) => Err(format!(
            "The downloaded {name} does not run on this computer."
        )),
        Err(e) => Err(format!("The downloaded {name} could not start: {e}")),
    }
}

/// An OS lock on a file in the tools folder, held while one Yumu installs.
/// The system releases it when the file closes, even if Yumu crashes.
struct InstallLock {
    /// Held, never read: closing it releases the lock.
    _file: std::fs::File,
}

impl InstallLock {
    /// Waits for any other Yumu's install to finish.
    async fn acquire(tools: &Path) -> Result<Self, String> {
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .write(true)
            .open(tools.join("install.lock"))
            .map_err(|e| format!("Could not start setting up yt-dlp: {e}"))?;
        loop {
            match file.try_lock() {
                Ok(()) => return Ok(Self { _file: file }),
                Err(std::fs::TryLockError::WouldBlock) => {
                    tokio::time::sleep(std::time::Duration::from_secs(1)).await;
                }
                Err(std::fs::TryLockError::Error(e)) => {
                    return Err(format!("Could not start setting up yt-dlp: {e}"));
                }
            }
        }
    }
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
    fn a_single_file_checksum_is_read_in_either_format() {
        let unix = "09a92f9c78ae8f6215631156dd5585f038aa81f9e20d185d6f8a7dcfe925e17f  deno.zip\n";
        assert_eq!(single_sha256(unix).unwrap()[0], 0x09);
        let powershell = "\nAlgorithm : SHA256\nHash      : \
EFDEB5D780FABA02B4AF2DDDAAAE6B360C188F97F0E43774DF56E0240B7AEADE\n\
Path      : C:\\a\\deno\\target\\release\\deno-x86_64-pc-windows-msvc.zip\n";
        assert_eq!(single_sha256(powershell).unwrap()[0], 0xef);
        assert_eq!(single_sha256("no hash here"), None);
        let two = format!("{} {}", "a".repeat(64), "b".repeat(64));
        assert_eq!(single_sha256(&two), None, "ambiguous");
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
            if !cfg!(target_env = "musl") {
                assert!(deno_asset().expect("a Deno build").zip.starts_with("deno-"));
            }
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
        unpack_into_place(&zip, &tools, "yt-dlp", "2026.12.06", |_| Ok(())).unwrap();
        let dir = tools.join("yt-dlp");
        assert_eq!(std::fs::read(dir.join("prog")).unwrap(), b"new");
        assert_eq!(std::fs::read(dir.join("_internal/lib")).unwrap(), b"x");
        assert_eq!(
            std::fs::read_to_string(dir.join(VERSION_FILE)).unwrap(),
            "2026.12.06"
        );
        assert!(!dir.join("stale").exists(), "the old copy is gone");
        let leftovers = std::fs::read_dir(&tools)
            .unwrap()
            .filter_map(|e| e.ok())
            .filter(|e| e.file_name().to_string_lossy().starts_with("yt-dlp."))
            .count();
        assert_eq!(leftovers, 0, "no .new or .old folders are left");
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
        assert!(unpack_into_place(&zip, &tools, "yt-dlp", "v", |_| Ok(())).is_err());
        assert!(!tools.join("evil").exists());
        assert_eq!(std::fs::read(tools.join("yt-dlp/prog")).unwrap(), b"old");
    }

    #[test]
    fn a_copy_that_does_not_run_is_rolled_back() {
        let tools = scratch("rollback");
        let zip = tools.join("build.zip");
        std::fs::write(&zip, zip_bytes(&[("prog", b"new", 0o755)])).unwrap();
        std::fs::create_dir_all(tools.join("yt-dlp")).unwrap();
        std::fs::write(tools.join("yt-dlp/prog"), b"old").unwrap();
        let result = unpack_into_place(&zip, &tools, "yt-dlp", "v", |_| Err("no".into()));
        assert_eq!(result, Err("no".into()));
        assert_eq!(std::fs::read(tools.join("yt-dlp/prog")).unwrap(), b"old");
        // With no copy before it, a failing one leaves none.
        let tools = scratch("rollback-none");
        let zip = tools.join("build.zip");
        std::fs::write(&zip, zip_bytes(&[("prog", b"new", 0o755)])).unwrap();
        assert!(unpack_into_place(&zip, &tools, "yt-dlp", "v", |_| Err("no".into())).is_err());
        assert!(!tools.join("yt-dlp").exists());
    }

    #[test]
    fn an_install_stopped_mid_swap_gets_its_old_copy_back() {
        let tools = scratch("recover");
        std::fs::create_dir_all(tools.join("yt-dlp.old")).unwrap();
        std::fs::write(tools.join("yt-dlp.old/prog"), b"old").unwrap();
        recover(&tools, YT_DLP.dir);
        assert_eq!(std::fs::read(tools.join("yt-dlp/prog")).unwrap(), b"old");
        assert!(!tools.join("yt-dlp.old").exists());
        // Stopped while checking the new copy: it has no version file yet.
        std::fs::rename(tools.join("yt-dlp"), tools.join("yt-dlp.old")).unwrap();
        std::fs::create_dir_all(tools.join("yt-dlp")).unwrap();
        std::fs::write(tools.join("yt-dlp/prog"), b"unchecked").unwrap();
        recover(&tools, YT_DLP.dir);
        assert_eq!(std::fs::read(tools.join("yt-dlp/prog")).unwrap(), b"old");
    }

    #[test]
    fn leftovers_of_an_interrupted_install_are_removed() {
        let tools = scratch("leftovers");
        let part = tools.join(format!("{}.part-123", yt_dlp_asset().unwrap().zip));
        std::fs::write(&part, b"half").unwrap();
        std::fs::create_dir_all(tools.join("yt-dlp.new-123")).unwrap();
        std::fs::create_dir_all(tools.join("yt-dlp")).unwrap();
        remove_leftovers(&tools, &YT_DLP);
        assert!(!part.exists());
        assert!(!tools.join("yt-dlp.new-123").exists());
        assert!(tools.join("yt-dlp").exists(), "the installed copy stays");
    }

    #[tokio::test]
    async fn a_second_install_waits_for_the_first() {
        let tools = scratch("lock");
        let first = InstallLock::acquire(&tools).await.unwrap();
        let waiting = tokio::spawn({
            let tools = tools.clone();
            async move { InstallLock::acquire(&tools).await.map(|_| ()) }
        });
        tokio::time::sleep(std::time::Duration::from_millis(1500)).await;
        assert!(!waiting.is_finished(), "held by the first");
        drop(first);
        tokio::time::timeout(std::time::Duration::from_secs(5), waiting)
            .await
            .expect("taken once released")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn tidying_leaves_another_installs_download_alone() {
        let tools = scratch("tidy");
        let part = tools.join(format!("{}.part-1", yt_dlp_asset().unwrap().zip));
        std::fs::write(&part, b"half").unwrap();
        let busy = InstallLock::acquire(&tools).await.unwrap();
        tidy(&tools);
        assert!(part.exists(), "another Yumu is downloading it");
        drop(busy);
        tidy(&tools);
        assert!(!part.exists(), "left by an interrupted install");
    }

    #[test]
    fn each_tool_looks_for_updates_on_its_own_schedule() {
        let tools = scratch("checks");
        let day = 24 * 60 * 60;
        let now = 100 * day;
        assert!(update_due(&YT_DLP, &tools, now), "never looked");
        record_check(&YT_DLP, &tools, now);
        record_check(&DENO, &tools, now);
        assert!(!update_due(&YT_DLP, &tools, now + day - 1));
        assert!(update_due(&YT_DLP, &tools, now + day), "daily");
        assert!(!update_due(&DENO, &tools, now + 6 * day));
        assert!(update_due(&DENO, &tools, now + 7 * day), "weekly");
        assert!(update_due(&YT_DLP, &tools, now - 1), "a clock set back");
        // Recording one keeps the other.
        record_check(&YT_DLP, &tools, now + day);
        assert_eq!(last_check(&DENO, &tools), Some(now));
        // A broken file counts as never looked.
        std::fs::write(tools.join(CHECKS_FILE), "not json").unwrap();
        assert!(update_due(&DENO, &tools, now));
    }
}
