//! In-app updater. Checks GitHub releases ~3 s after startup and every hour (one small HTTPS
//! request, nothing kept afterwards), shows "Update to vX.Y.Z" when a newer release has a build
//! for this install type, and on click checks again and downloads the newest one (streamed to
//! disk), verifies it against the release's SHA256SUMS and installs it:
//! - Windows: swap the running exe (old one renamed to `<exe>.old`, deleted on next start).
//! - macOS: replace the signed app bundle atomically.
//! - .deb (`/usr/bin/fluxshare` owned by dpkg): `pkexec apt-get install -y <deb>`.
//! - Other Linux: replace the binary in place if its directory is writable, else open the release
//!   page. Flatpak: no self-update (no check at all).
//!
//! Then the app quits through the normal path (leaves voice) and [`relaunch_if_requested`]
//! starts the new app with the same arguments.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};
use slint::ComponentHandle;
use tokio::sync::mpsc::UnboundedSender;

use crate::backend::UiCommand;
use crate::i18n::tr;
use crate::ui::{AppWindow, UiState};

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
mod macos;

const REPO: &str = "theofbonin/fluxshare";
const CHECK_EVERY: Duration = Duration::from_secs(3600);
const USER_AGENT: &str = concat!("FluxShare/", env!("CARGO_PKG_VERSION"));

static INSTALLING: AtomicBool = AtomicBool::new(false);
/// Executable or app bundle to start once the app has shut down.
static RELAUNCH: Mutex<Option<PathBuf>> = Mutex::new(None);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Windows,
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    Macos,
    Deb,
    Standalone,
}

/// False with `--no-update-check` or `FLUXSHARE_NO_UPDATE_CHECK` set.
pub fn enabled(args: &[String]) -> bool {
    !args.iter().any(|a| a == "--no-update-check") && std::env::var_os("FLUXSHARE_NO_UPDATE_CHECK").is_none()
}

/// Binds the update button and starts the periodic check on the backend runtime.
pub fn start(app: &AppWindow, rt: &tokio::runtime::Handle, quit: UnboundedSender<UiCommand>, check: bool) {
    let state = app.global::<UiState>();
    let notes_app = app.as_weak();
    let notes_runtime = rt.clone();
    state.on_load_patch_notes(move || {
        let Some(app) = notes_app.upgrade() else { return };
        let state = app.global::<UiState>();
        if state.get_patch_notes_loading() || !state.get_patch_notes().is_empty()
            || env!("CARGO_PKG_VERSION") == "0.9.3"
        {
            return;
        }
        state.set_patch_notes_loading(true);
        let weak = app.as_weak();
        notes_runtime.spawn(async move {
            let notes = installed_release_notes().await;
            if let Err(error) = &notes {
                tracing::debug!(%error, "could not load release notes");
            }
            let _ = weak.upgrade_in_event_loop(move |app| {
                let state = app.global::<UiState>();
                state.set_patch_notes_loading(false);
                if let Ok(notes) = notes {
                    state.set_patch_notes(notes.into());
                }
            });
        });
    });
    let weak = app.as_weak();
    let handle = rt.clone();
    app.global::<UiState>().on_install_update(move || {
        let Some(app) = weak.upgrade() else { return };
        let s = app.global::<UiState>();
        if s.get_update_version().is_empty() || INSTALLING.swap(true, Ordering::SeqCst) {
            return;
        }
        s.set_update_status(tr!("Downloading…").into());
        handle.spawn(install(s.get_update_version().to_string(), weak.clone(), quit.clone()));
    });

    let weak = app.as_weak();
    rt.spawn(async move {
        tokio::time::sleep(Duration::from_secs(3)).await;
        #[cfg(windows)]
        if let Ok(exe) = std::env::current_exe() {
            let _ = tokio::task::spawn_blocking(move || std::fs::remove_file(with_suffix(&exe, ".old"))).await;
        }
        if !check {
            return;
        }
        loop {
            match newer_release().await {
                Ok(Some(v)) => {
                    tracing::debug!("update available: v{v}");
                    let _ = weak.upgrade_in_event_loop(move |app| {
                        if !INSTALLING.load(Ordering::SeqCst) {
                            app.global::<UiState>().set_update_version(v.into());
                        }
                    });
                }
                Ok(None) => tracing::debug!("no update"),
                Err(e) => tracing::debug!("update check failed: {e:#}"),
            }
            tokio::time::sleep(CHECK_EVERY).await;
        }
    });
}

/// Called by main after shutdown: starts the updated app with the same arguments.
pub fn relaunch_if_requested() {
    let Some(path) = RELAUNCH.lock().unwrap().take() else { return };
    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    let mut command = macos::relaunch(&path, std::env::args_os().skip(1));
    #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
    let mut command = {
        let mut command = Command::new(&path);
        command.args(std::env::args_os().skip(1));
        command
    };
    if let Err(e) = command.spawn() {
        tracing::warn!("could not restart {}: {e}", path.display());
    }
}

fn current_version() -> String {
    // Testing only: pretend to be an older version.
    #[cfg(debug_assertions)]
    if let Ok(v) = std::env::var("FLUXSHARE_FAKE_VERSION") {
        return v;
    }
    env!("CARGO_PKG_VERSION").to_string()
}

/// None for install types without a matching self-update asset.
async fn kind() -> Option<Kind> {
    if cfg!(windows) {
        return Some(Kind::Windows);
    }
    if cfg!(target_os = "macos") {
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        return std::env::current_exe().ok().and_then(|exe| macos::bundle(&exe).map(|_| Kind::Macos));
        #[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
        return None;
    }
    if std::env::var_os("FLATPAK_ID").is_some() {
        return None;
    }
    let deb = std::env::current_exe().is_ok_and(|e| e == Path::new("/usr/bin/fluxshare"))
        && tokio::task::spawn_blocking(|| {
            Command::new("dpkg")
                .args(["-S", "/usr/bin/fluxshare"])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status()
                .is_ok_and(|s| s.success())
        })
        .await
        .unwrap_or(false);
    Some(if deb { Kind::Deb } else { Kind::Standalone })
}

fn asset_name(kind: Kind, version: &str) -> String {
    match kind {
        Kind::Windows => format!("fluxshare-{version}-windows-x64.exe"),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Kind::Macos => format!("fluxshare-{version}-macos-arm64.tar.gz"),
        Kind::Deb => format!("fluxshare-{version}-amd64.deb"),
        Kind::Standalone => format!("fluxshare-{version}-linux-x64.tar.gz"),
    }
}

fn client() -> Result<reqwest::Client> {
    Ok(reqwest::Client::builder()
        .user_agent(USER_AGENT)
        .connect_timeout(Duration::from_secs(15))
        .read_timeout(Duration::from_secs(30))
        .build()?)
}

pub fn installed_release_url() -> String {
    format!("https://github.com/{REPO}/releases/tag/v{}", env!("CARGO_PKG_VERSION"))
}

async fn installed_release_notes() -> Result<String> {
    let release: serde_json::Value = client()?
        .get(format!("https://api.github.com/repos/{REPO}/releases/tags/v{}", env!("CARGO_PKG_VERSION")))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(10))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    let body = release.get("body").and_then(serde_json::Value::as_str).context("release notes missing")?;
    // Generated GitHub notes use Markdown headings. The app presents them as plain text.
    Ok(body.lines()
        .filter(|line| !line.starts_with("**Full Changelog**:") && !line.starts_with("Windows code signing:"))
        .map(|line| line.trim_start_matches('#').trim_end().trim_start())
        .collect::<Vec<_>>().join("\n").trim().to_owned())
}

async fn newer_release() -> Result<Option<String>> {
    let Some(kind) = kind().await else { return Ok(None) };
    let json = client()?
        .get(format!("https://api.github.com/repos/{REPO}/releases?per_page=10"))
        .header(reqwest::header::ACCEPT, "application/vnd.github+json")
        .timeout(Duration::from_secs(30))
        .send()
        .await?
        .error_for_status()?
        .text()
        .await?;
    pick(&json, &current_version(), kind)
}

fn parse_version(s: &str) -> Option<(u64, u64, u64)> {
    let mut it = s.split('.').map(|p| p.parse::<u64>().ok().filter(|_| p.bytes().all(|b| b.is_ascii_digit())));
    let v = (it.next()??, it.next()??, it.next()??);
    it.next().is_none().then_some(v)
}

/// Highest `vX.Y.Z` release (pre-releases included) newer than `current` that has this install
/// type's asset and SHA256SUMS.
fn pick(json: &str, current: &str, kind: Kind) -> Result<Option<String>> {
    let cur = parse_version(current).context("bad current version")?;
    let releases: Vec<serde_json::Value> = serde_json::from_str(json)?;
    let best = releases
        .iter()
        .filter(|r| r["draft"].as_bool() != Some(true))
        .filter_map(|r| {
            let v = parse_version(r["tag_name"].as_str()?.strip_prefix('v')?)?;
            let ver = format!("{}.{}.{}", v.0, v.1, v.2);
            let names: Vec<&str> = r["assets"].as_array()?.iter().filter_map(|a| a["name"].as_str()).collect();
            (v > cur && names.contains(&"SHA256SUMS") && names.contains(&asset_name(kind, &ver).as_str()))
                .then_some((v, ver))
        })
        .max();
    Ok(best.map(|(_, ver)| ver))
}

/// The lowercase hex SHA-256 of `name` in a `sha256sum` output.
fn sha256_for(sums: &str, name: &str) -> Option<String> {
    sums.lines().find_map(|l| {
        let (hash, file) = l.split_once(char::is_whitespace)?;
        let file = file.trim_start().trim_start_matches('*').trim_end();
        (file == name && hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()))
            .then(|| hash.to_ascii_lowercase())
    })
}

async fn blocking<T: Send + 'static>(f: impl FnOnce() -> Result<T> + Send + 'static) -> Result<T> {
    tokio::task::spawn_blocking(f).await?
}

async fn install(version: String, app: slint::Weak<AppWindow>, quit: UnboundedSender<UiCommand>) {
    let ui = |f: Box<dyn FnOnce(&UiState) + Send>| {
        let _ = app.upgrade_in_event_loop(move |app| f(&app.global::<UiState>()));
    };
    let status = |s: String| ui(Box::new(move |st| st.set_update_status(s.into())));
    // The button may be hours old: install whatever is newest now (else the one shown).
    let version = match newer_release().await {
        Ok(Some(v)) => v,
        _ => version,
    };
    match install_for(&version, &status).await {
        Ok(Some(path)) => {
            *RELAUNCH.lock().unwrap() = Some(path);
            status(tr!("Restarting…").into());
            let _ = quit.send(UiCommand::Quit);
            return; // stay "installing"
        }
        Ok(None) => status(String::new()), // release page opened instead
        Err(e) => {
            let msg = tr!("Update failed: {}", format!("{e:#}"));
            ui(Box::new(move |st| {
                st.set_update_status("".into());
                st.set_error_text(msg.into());
            }));
        }
    }
    INSTALLING.store(false, Ordering::SeqCst);
}

/// Some(path to relaunch) on success; None when the release page was opened instead.
async fn install_for(version: &str, status: &(dyn Fn(String) + Sync)) -> Result<Option<PathBuf>> {
    let kind = kind().await.context("this installation does not support in-app updates")?;
    let exe = std::env::current_exe()?;
    match kind {
        Kind::Deb => install_deb(version, status).await.map(Some),
        #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
        Kind::Macos => macos::install(version, exe, status).await,
        Kind::Windows | Kind::Standalone => {
            let dir = exe.parent().context("no exe directory")?.to_owned();
            if !blocking(move || Ok(dir_writable(&dir))).await? {
                crate::ui::open_url(&format!("https://github.com/{REPO}/releases/tag/v{version}"));
                return Ok(None);
            }
            if kind == Kind::Windows {
                install_windows(version, exe, status).await.map(Some)
            } else {
                install_standalone(version, exe, status).await.map(Some)
            }
        }
    }
}

fn dir_writable(dir: &Path) -> bool {
    let probe = dir.join(".fluxshare-write-test");
    let ok = std::fs::File::create(&probe).is_ok();
    let _ = std::fs::remove_file(&probe);
    ok
}

fn with_suffix(p: &Path, suffix: &str) -> PathBuf {
    let mut s = p.as_os_str().to_owned();
    s.push(suffix);
    s.into()
}

async fn install_windows(version: &str, exe: PathBuf, status: &(dyn Fn(String) + Sync)) -> Result<PathBuf> {
    let new = with_suffix(&exe, ".new");
    if let Err(e) = download_verified(version, &asset_name(Kind::Windows, version), &new, status).await {
        let _ = blocking(move || Ok(std::fs::remove_file(new))).await;
        return Err(e);
    }
    blocking(move || {
        let old = with_suffix(&exe, ".old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(&exe, &old).context("could not move the running exe aside")?;
        if let Err(e) = std::fs::rename(&new, &exe) {
            let _ = std::fs::rename(&old, &exe);
            return Err(e).context("could not move the new exe into place");
        }
        Ok(exe)
    })
    .await
}

async fn install_deb(version: &str, status: &(dyn Fn(String) + Sync)) -> Result<PathBuf> {
    let asset = asset_name(Kind::Deb, version);
    let dir = std::env::temp_dir().join(format!("fluxshare-update-{version}"));
    let d = dir.clone();
    blocking(move || Ok(std::fs::create_dir_all(d)?)).await?;
    let path = dir.join(&asset);
    download_verified(version, &asset, &path, status).await?;
    status(tr!("Installing…").into());
    let p = path.clone();
    let run = blocking(move || Ok(Command::new("pkexec").args(["apt-get", "install", "-y"]).arg(p).status())).await?;
    match run {
        Ok(s) if s.success() => {
            let _ = blocking(move || Ok(std::fs::remove_dir_all(dir))).await;
            Ok(PathBuf::from("/usr/bin/fluxshare"))
        }
        Ok(s) => bail!("installer {s}; install {} manually", path.display()),
        Err(e) => bail!("could not run pkexec ({e}); install {} manually", path.display()),
    }
}

/// Downloads the tar.gz into a work dir next to `exe`, extracts only the binary there and renames
/// it over `exe` (same filesystem: atomic).
async fn install_standalone(version: &str, exe: PathBuf, status: &(dyn Fn(String) + Sync)) -> Result<PathBuf> {
    let asset = asset_name(Kind::Standalone, version);
    let work = exe.parent().context("no exe directory")?.join(".fluxshare-update");
    let w = work.clone();
    blocking(move || {
        let _ = std::fs::remove_dir_all(&w);
        Ok(std::fs::create_dir(&w)?)
    })
    .await?;
    let archive = work.join(&asset);
    let result = match download_verified(version, &asset, &archive, status).await {
        Ok(()) => {
            let (inner, w) = (format!("fluxshare-{version}/fluxshare"), work.clone());
            blocking(move || {
                let ok = Command::new("tar").arg("-xzf").arg(&archive).arg("-C").arg(&w).arg(&inner).status()?;
                ensure!(ok.success(), "could not extract the update");
                let new = w.join(&inner);
                #[cfg(unix)]
                {
                    use std::os::unix::fs::PermissionsExt;
                    std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
                }
                std::fs::rename(&new, &exe).context("could not replace the binary")?;
                Ok(exe)
            })
            .await
        }
        Err(e) => Err(e),
    };
    let _ = blocking(move || Ok(std::fs::remove_dir_all(work))).await;
    result
}

/// Streams the release asset to `dest` (written off the runtime thread in 256 KiB blocks),
/// reporting percent progress, and checks its SHA-256 against the release's SHA256SUMS.
async fn download_verified(version: &str, asset: &str, dest: &Path, status: &(dyn Fn(String) + Sync)) -> Result<()> {
    use std::io::Write;
    const BLOCK: usize = 256 * 1024;

    let http = client()?;
    let base = format!("https://github.com/{REPO}/releases/download/v{version}/");
    let sums = http.get(format!("{base}SHA256SUMS")).send().await?.error_for_status()?.text().await?;
    let want = sha256_for(&sums, asset).with_context(|| format!("no checksum for {asset}"))?;

    let mut resp = http.get(format!("{base}{asset}")).send().await?.error_for_status()?;
    let total = resp.content_length().filter(|&n| n > 0);
    let d = dest.to_owned();
    let mut file = blocking(move || Ok(std::fs::File::create(d)?)).await?;
    let mut buf = Vec::with_capacity(BLOCK);
    let mut hash = ring::digest::Context::new(&ring::digest::SHA256);
    let (mut done, mut shown) = (0u64, u64::MAX);
    loop {
        let chunk = resp.chunk().await?;
        if let Some(c) = &chunk {
            hash.update(c);
            buf.extend_from_slice(c);
            done += c.len() as u64;
            if let Some(pct) = total.map(|t| done * 100 / t)
                && pct != shown
            {
                shown = pct;
                status(tr!("Downloading {}%", pct));
            }
        }
        if buf.len() >= BLOCK || (chunk.is_none() && !buf.is_empty()) {
            (file, buf) = blocking(move || {
                file.write_all(&buf)?;
                buf.clear();
                Ok((file, buf))
            })
            .await?;
        }
        if chunk.is_none() {
            break;
        }
    }
    blocking(move || Ok(file.sync_all()?)).await?;
    let got: String = hash.finish().as_ref().iter().map(|b| format!("{b:02x}")).collect();
    if got != want {
        let d = dest.to_owned();
        let _ = blocking(move || Ok(std::fs::remove_file(d))).await;
        bail!("checksum mismatch for {asset}");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert_eq!(parse_version("0.2.0"), Some((0, 2, 0)));
        assert_eq!(parse_version("10.0.12"), Some((10, 0, 12)));
        for bad in ["0.2", "0.2.0.1", "0.2.x", "0.2.0-rc1", "", "+1.0.0", "1..0"] {
            assert_eq!(parse_version(bad), None, "{bad}");
        }
        assert!(parse_version("0.10.0") > parse_version("0.9.9"));
        assert!(parse_version("1.0.0") > parse_version("0.99.99"));
    }

    #[test]
    fn picks_highest_newer_with_asset() {
        let assets = |v: &str, sums: bool| {
            let mut a = vec![format!(r#"{{"name":"fluxshare-{v}-amd64.deb"}}"#)];
            if sums {
                a.push(r#"{"name":"SHA256SUMS"}"#.into());
            }
            a.join(",")
        };
        let json = format!(
            r#"[{{"tag_name":"v0.10.0","draft":true,"assets":[{}]}},
               {{"tag_name":"v0.4.0","prerelease":true,"assets":[{}]}},
               {{"tag_name":"v0.9.0","assets":[{}]}},
               {{"tag_name":"nightly","assets":[{}]}},
               {{"tag_name":"v0.3.0","prerelease":true,"assets":[{}]}},
               {{"tag_name":"v0.1.0","assets":[{}]}}]"#,
            assets("0.10.0", true),
            assets("0.4.0", true),
            assets("0.9.0", false),
            assets("0.11.0", true),
            assets("0.3.0", true),
            assets("0.1.0", true),
        );
        assert_eq!(pick(&json, "0.2.0", Kind::Deb).unwrap().as_deref(), Some("0.4.0"));
        assert_eq!(pick(&json, "0.4.0", Kind::Deb).unwrap(), None);
        assert_eq!(pick(&json, "0.2.0", Kind::Windows).unwrap(), None);
    }

    #[cfg(all(target_os = "macos", target_arch = "aarch64"))]
    #[test]
    fn waits_for_the_macos_release_asset_and_checksum() {
        let json = r#"[
            {"tag_name":"v1.0.3","assets":[{"name":"SHA256SUMS"},{"name":"fluxshare-1.0.3-windows-x64.exe"}]},
            {"tag_name":"v1.0.2","assets":[{"name":"fluxshare-1.0.2-macos-arm64.tar.gz"}]},
            {"tag_name":"v1.0.1","assets":[{"name":"SHA256SUMS"},{"name":"fluxshare-1.0.1-macos-arm64.tar.gz"}]}
        ]"#;
        assert_eq!(pick(json, "1.0.0", Kind::Macos).unwrap().as_deref(), Some("1.0.1"));
    }

    #[test]
    fn sums() {
        let h = "a".repeat(64);
        let sums = format!(
            "{}  fluxshare-0.2.0-amd64.deb\n{}  fluxshare-0.2.0-linux-x64.tar.gz\r\n{} *fluxshare-0.2.0-windows-x64.exe\nbad  x\n",
            "B".repeat(64),
            h,
            "c".repeat(64)
        );
        assert_eq!(sha256_for(&sums, "fluxshare-0.2.0-amd64.deb"), Some("b".repeat(64)));
        assert_eq!(sha256_for(&sums, "fluxshare-0.2.0-linux-x64.tar.gz"), Some(h));
        assert_eq!(sha256_for(&sums, "fluxshare-0.2.0-windows-x64.exe"), Some("c".repeat(64)));
        assert_eq!(sha256_for(&sums, "x"), None);
        assert_eq!(sha256_for(&sums, "fluxshare-0.2.0"), None);
    }

    /// Real GitHub API (network): `cargo test -p fluxshare -- --ignored update::tests::api`.
    #[tokio::test]
    #[ignore]
    async fn api() {
        // SAFETY: test-only, set before anything reads the environment.
        unsafe { std::env::set_var("FLUXSHARE_FAKE_VERSION", "0.1.0") };
        let found = newer_release().await.unwrap();
        assert!(found.as_deref().and_then(parse_version) >= Some((0, 2, 0)), "{found:?}");
        unsafe { std::env::set_var("FLUXSHARE_FAKE_VERSION", "99.0.0") };
        assert_eq!(newer_release().await.unwrap(), None);
        unsafe { std::env::remove_var("FLUXSHARE_FAKE_VERSION") };
    }

    /// Standalone replace end to end in a temp dir (network, downloads the v0.2.0 tar.gz):
    /// `cargo test -p fluxshare -- --ignored update::tests::standalone`.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    #[ignore]
    async fn standalone() {
        let dir = std::env::temp_dir().join(format!("fluxshare-update-test-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("fluxshare");
        std::fs::copy(std::env::current_exe().unwrap(), &exe).unwrap();
        let before = std::fs::read(&exe).unwrap();

        let progress = Mutex::new(Vec::new());
        let status = |s: String| progress.lock().unwrap().push(s);
        let out = install_standalone("0.2.0", exe.clone(), &status).await.unwrap();
        assert_eq!(out, exe);

        let after = std::fs::read(&exe).unwrap();
        assert_ne!(before, after);
        assert_eq!(&after[..4], b"\x7fELF");
        use std::os::unix::fs::PermissionsExt;
        assert_eq!(std::fs::metadata(&exe).unwrap().permissions().mode() & 0o777, 0o755);
        // Only the binary is left (work dir cleaned up).
        assert_eq!(std::fs::read_dir(&dir).unwrap().count(), 1);
        assert_eq!(progress.lock().unwrap().last().map(String::as_str), Some("Downloading 100%"));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
