//! Checks GitHub once at startup for a newer release, so the app can offer it.
//!
//! Uses the system `curl` (built into macOS and Windows 10/11) to read where
//! `/releases/latest` redirects to (`…/releases/tag/vX.Y.Z`): no HTTP or TLS crates in
//! the binary, no JSON parsing, and no GitHub API rate limit. Any failure (offline,
//! firewall, no curl) just means no update is shown.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::mpsc::{Receiver, channel};

const REPO: &str = "https://github.com/mzrikaz/clearview";

pub struct Update {
    pub version: String,
}

impl Update {
    /// Direct download of this platform's app.
    pub fn download_url(&self) -> String {
        let file = if cfg!(windows) { "ClearView-Windows.zip" } else { "ClearView-macOS.zip" };
        format!("{REPO}/releases/download/v{}/{file}", self.version)
    }

    pub fn notes_url(&self) -> String {
        format!("{REPO}/releases/tag/v{}", self.version)
    }
}

/// Start the check in the background; the receiver gets `Some` only if a newer version exists.
pub fn check() -> Receiver<Option<Update>> {
    let (tx, rx) = channel();
    std::thread::spawn(move || {
        let _ = tx.send(latest().filter(|v| is_newer(v, env!("CARGO_PKG_VERSION"))).map(|version| Update { version }));
    });
    rx
}

fn latest() -> Option<String> {
    let out = quiet(&mut Command::new(system_tool("curl"))).args(["-sI", "--max-time", "15", &format!("{REPO}/releases/latest")]).output().ok()?;
    let headers = String::from_utf8_lossy(&out.stdout);
    let location = headers.lines().find_map(|l| {
        let (k, v) = l.split_once(':')?;
        k.trim().eq_ignore_ascii_case("location").then(|| v.trim().to_string())
    })?;
    let tag = location.rsplit_once("/tag/")?.1;
    let version = tag.trim_start_matches('v').to_string();
    parse(&version).map(|_| version)
}

fn parse(v: &str) -> Option<Vec<u64>> {
    v.split('.').map(|p| p.parse().ok()).collect()
}

fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse(candidate), parse(current)) {
        (Some(a), Some(b)) => a > b,
        _ => false,
    }
}

/// Download and install `update` over the running app, returning what to launch to start
/// the new version. Runs on a background thread; the old version keeps running until the
/// caller relaunches. Any error leaves the installed app untouched or restored.
pub fn install(update: &Update) -> Result<PathBuf, String> {
    let exe = std::env::current_exe().map_err(|e| e.to_string())?;
    let work = std::env::temp_dir().join(format!("clearview-update-{}", update.version));
    let _ = std::fs::remove_dir_all(&work);
    std::fs::create_dir_all(&work).map_err(|e| e.to_string())?;
    let zip = work.join("update.zip");
    let extracted = work.join("new");
    std::fs::create_dir_all(&extracted).map_err(|e| e.to_string())?;

    run(quiet(&mut Command::new(system_tool("curl"))).args(["-fsSL", "--retry", "3", "--max-time", "600", "-o"]).arg(&zip).arg(update.download_url()))
        .map_err(|e| format!("Download failed ({e})"))?;
    unzip(&zip, &extracted).map_err(|e| format!("Could not unpack the update ({e})"))?;
    platform_install(&exe, &extracted)
}

#[cfg(target_os = "macos")]
fn unzip(zip: &Path, to: &Path) -> Result<(), String> {
    run(Command::new("/usr/bin/ditto").args(["-x", "-k"]).arg(zip).arg(to))
}

#[cfg(windows)]
fn unzip(zip: &Path, to: &Path) -> Result<(), String> {
    // tar.exe (bsdtar) is built into Windows 10 1803+ and reads zip files.
    run(quiet(&mut Command::new(system_tool("tar"))).arg("-xf").arg(zip).arg("-C").arg(to))
}

#[cfg(not(any(target_os = "macos", windows)))]
fn unzip(_: &Path, _: &Path) -> Result<(), String> {
    Err("self-update is only available on macOS and Windows".into())
}

/// macOS: swap the whole ClearView.app bundle. A running app can be moved; it keeps
/// running from the files it already has open.
#[cfg(target_os = "macos")]
fn platform_install(exe: &Path, extracted: &Path) -> Result<PathBuf, String> {
    // …/ClearView.app/Contents/MacOS/ClearView
    let bundle = exe.ancestors().nth(3).filter(|b| b.extension().is_some_and(|e| e == "app"))
        .ok_or("ClearView is not running from an app bundle")?.to_path_buf();
    if bundle.to_string_lossy().contains("/AppTranslocation/") {
        return Err("Move ClearView to your Applications folder first, then update".into());
    }
    let new = extracted.join("ClearView.app");
    if !new.join("Contents/MacOS/ClearView").exists() {
        return Err("the download does not contain ClearView.app".into());
    }
    let old = extracted.with_file_name("old.app");
    let _ = std::fs::remove_dir_all(&old);
    // Same volume as the bundle? rename is atomic. Otherwise fall back to a copy.
    move_dir(&bundle, &old).map_err(|e| format!("Could not replace the app ({e}). Is the folder writable?"))?;
    if let Err(e) = move_dir(&new, &bundle) {
        let _ = move_dir(&old, &bundle);
        return Err(format!("Could not install the update ({e})"));
    }
    Ok(bundle)
}

#[cfg(target_os = "macos")]
fn move_dir(from: &Path, to: &Path) -> Result<(), String> {
    if std::fs::rename(from, to).is_ok() {
        return Ok(());
    }
    run(Command::new("/usr/bin/ditto").arg(from).arg(to))?;
    std::fs::remove_dir_all(from).map_err(|e| e.to_string())
}

/// Windows: a running .exe can't be overwritten but can be renamed, so each file that
/// is being replaced is moved to `*.old` first (cleaned up on the next start).
#[cfg(windows)]
fn platform_install(exe: &Path, extracted: &Path) -> Result<PathBuf, String> {
    let dir = exe.parent().ok_or("no install folder")?;
    let new_exe = find_file(extracted, "ClearView.exe").ok_or("the download does not contain ClearView.exe")?;
    let src = new_exe.parent().unwrap().to_path_buf();
    let mut done: Vec<(PathBuf, PathBuf)> = Vec::new();
    let rollback = |done: &[(PathBuf, PathBuf)]| {
        for (target, backup) in done.iter().rev() {
            let _ = std::fs::remove_file(target);
            let _ = std::fs::rename(backup, target);
        }
    };
    for entry in std::fs::read_dir(&src).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        if !entry.path().is_file() {
            continue;
        }
        // Keep the user's own name for the app's exe.
        let target = if entry.file_name().eq_ignore_ascii_case("ClearView.exe") {
            exe.to_path_buf()
        } else {
            dir.join(entry.file_name())
        };
        let backup = PathBuf::from(format!("{}.old", target.display()));
        let _ = std::fs::remove_file(&backup);
        if target.exists() {
            if let Err(e) = std::fs::rename(&target, &backup) {
                rollback(&done);
                return Err(format!("Could not replace {} ({e}). Is the folder writable?", target.display()));
            }
        }
        if let Err(e) = std::fs::copy(entry.path(), &target) {
            let _ = std::fs::rename(&backup, &target);
            rollback(&done);
            return Err(format!("Could not install the update ({e})"));
        }
        done.push((target, backup));
    }
    Ok(exe.to_path_buf())
}

#[cfg(windows)]
fn find_file(dir: &Path, name: &str) -> Option<PathBuf> {
    for entry in std::fs::read_dir(dir).ok()?.flatten() {
        let p = entry.path();
        if p.is_dir() {
            if let Some(f) = find_file(&p, name) {
                return Some(f);
            }
        } else if entry.file_name().eq_ignore_ascii_case(name) {
            return Some(p);
        }
    }
    None
}

#[cfg(not(any(target_os = "macos", windows)))]
fn platform_install(_: &Path, _: &Path) -> Result<PathBuf, String> {
    Err("self-update is only available on macOS and Windows".into())
}

/// Start the newly installed version once this process has exited.
pub fn relaunch(target: &Path) {
    #[cfg(target_os = "macos")]
    {
        // Wait for this process to quit so macOS starts a fresh copy instead of
        // re-activating the old one.
        let script = r#"while kill -0 "$1" 2>/dev/null; do sleep 0.2; done; open "$2""#;
        let _ = Command::new("/bin/sh")
            .args(["-c", script, "sh", &std::process::id().to_string()])
            .arg(target)
            .spawn();
    }
    #[cfg(not(target_os = "macos"))]
    {
        let _ = Command::new(target).spawn();
    }
}

/// Remove what an earlier update left behind (Windows `*.old` files).
pub fn cleanup() {
    #[cfg(windows)]
    {
        if let Some(dir) = std::env::current_exe().ok().and_then(|e| e.parent().map(Path::to_path_buf)) {
            for entry in std::fs::read_dir(dir).into_iter().flatten().flatten() {
                if entry.file_name().to_string_lossy().ends_with(".old") {
                    let _ = std::fs::remove_file(entry.path());
                }
            }
        }
    }
    if let Ok(entries) = std::fs::read_dir(std::env::temp_dir()) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with("clearview-update-") {
                let _ = std::fs::remove_dir_all(entry.path());
            }
        }
    }
}

/// A tool that ships with the OS. On Windows use the System32 copy, so a Git or MSYS
/// `tar`/`curl` earlier on PATH (which may not read zip files) isn't picked up.
fn system_tool(name: &str) -> PathBuf {
    #[cfg(windows)]
    {
        if let Some(root) = std::env::var_os("SystemRoot") {
            let p = Path::new(&root).join("System32").join(format!("{name}.exe"));
            if p.exists() {
                return p;
            }
        }
    }
    #[cfg(target_os = "macos")]
    return Path::new("/usr/bin").join(name);
    #[allow(unreachable_code)]
    PathBuf::from(name)
}

fn quiet(cmd: &mut Command) -> &mut Command {
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        cmd.creation_flags(0x0800_0000); // CREATE_NO_WINDOW
    }
    cmd
}

fn run(cmd: &mut Command) -> Result<(), String> {
    let out = cmd.output().map_err(|e| e.to_string())?;
    if out.status.success() {
        Ok(())
    } else {
        let err = String::from_utf8_lossy(&out.stderr).trim().to_string();
        Err(if err.is_empty() { format!("exit status {}", out.status) } else { err })
    }
}

/// Open a web page in the default browser.
pub fn open_url(url: &str) {
    #[cfg(target_os = "macos")]
    let _ = Command::new("open").arg(url).spawn();
    #[cfg(windows)]
    let _ = Command::new("rundll32").args(["url.dll,FileProtocolHandler", url]).spawn();
    #[cfg(not(any(target_os = "macos", windows)))]
    let _ = Command::new("xdg-open").arg(url).spawn();
}

#[cfg(test)]
mod tests {
    use super::is_newer;

    #[test]
    fn compares_versions_numerically() {
        assert!(is_newer("0.2.0", "0.1.0"));
        assert!(is_newer("0.10.0", "0.9.3"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("0.1.0", "0.1.0"));
        assert!(!is_newer("0.1.0", "0.2.0"));
        assert!(!is_newer("garbage", "0.1.0"));
    }
}
