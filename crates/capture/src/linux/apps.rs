// SPDX-License-Identifier: AGPL-3.0-or-later
//! Who is behind an audio stream (launcher app, what it is playing) and which app owns the
//! window picked in the portal. See docs/window-audio-detection.md.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use ashpd::zbus::{self, OwnedVariant, Variant};

use crate::AudioApp;

/// The window shared through the portal, as GNOME's portal backend saved it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SharedWindow {
    /// Desktop app id, e.g. `firefox.desktop` (may be empty for unknown apps).
    pub app_id: String,
    pub title: String,
}

const DBUS_TIMEOUT: Duration = Duration::from_secs(1);

/// The window picked for the share with `restore_token`. xdg-desktop-portal keeps persistent
/// restore data in the permission store (`screencast` table, id = restore token), and
/// xdg-desktop-portal-gnome stores each window stream there as (app id, title). Needs a
/// persistent share (GNOME); `None` elsewhere or on any error.
pub async fn shared_window(restore_token: &str) -> Option<SharedWindow> {
    let lookup = async {
        let conn = zbus::Connection::session().await.ok()?;
        let reply = conn
            .call_method(
                Some("org.freedesktop.impl.portal.PermissionStore"),
                "/org/freedesktop/impl/portal/PermissionStore",
                Some("org.freedesktop.impl.portal.PermissionStore"),
                "Lookup",
                &("screencast", restore_token),
            )
            .await
            .ok()?;
        let (_, data): (HashMap<String, Vec<String>>, OwnedVariant) =
            reply.body().deserialize().ok()?;
        find_window(&data)
    };
    tokio::time::timeout(DBUS_TIMEOUT, lookup)
        .await
        .ok()
        .flatten()
}

/// Finds the first window stream `(u id, u 2 = WINDOW, v (s app_id, s title))` anywhere in the
/// restore data (`('GNOME', u version, v (x, x, a(uuv)))`).
fn find_window(v: &Variant) -> Option<SharedWindow> {
    match v {
        Variant::Variant(inner) => find_window(inner),
        Variant::Array(a) => a.inner().iter().find_map(find_window),
        Variant::Structure(s) => {
            if let [Variant::U32(_), Variant::U32(2), Variant::Variant(w)] = s.fields()
                && let Variant::Structure(w) = &**w
                && let [Variant::Str(app_id), Variant::Str(title)] = w.fields()
            {
                return Some(SharedWindow {
                    app_id: app_id.to_string(),
                    title: title.to_string(),
                });
            }
            s.fields().iter().find_map(find_window)
        }
        _ => None,
    }
}

/// PIDs in `apps` that belong to the app owning `win`: the process (or one of its parents) was
/// launched as that desktop app, or runs the desktop entry's executable.
pub fn window_audio_pids(win: &SharedWindow, apps: &[AudioApp]) -> Vec<u32> {
    let Some((keys, dirs)) = app_keys(win) else { return vec![] };
    apps.iter()
        .filter(|a| process_matches(a.pid, &keys, &dirs))
        .map(|a| a.pid)
        .collect()
}

/// Every running process (except us) of the app owning `win`, also those with no playback
/// stream yet: capturing these PIDs catches audio the app starts later (e.g. a game stream that
/// opens its audio output only once it connects).
pub fn window_process_pids(win: &SharedWindow) -> Vec<u32> {
    let Some((keys, dirs)) = app_keys(win) else { return vec![] };
    let me = std::process::id();
    let Ok(entries) = std::fs::read_dir("/proc") else { return vec![] };
    entries
        .filter_map(|e| e.ok()?.file_name().to_str()?.parse::<u32>().ok())
        .filter(|&p| p != me && process_matches(p, &keys, &dirs))
        .collect()
}

/// Fallback when the window's app can't be identified (unknown app id, games, Wine...): PIDs in
/// `apps` whose name, launcher, what-it-plays or executable resembles the window title. Only the
/// clearly best app counts; ties between different apps or weak matches give nothing.
pub fn title_match_pids(win: &SharedWindow, apps: &[AudioApp]) -> Vec<u32> {
    let title = words(&win.title);
    let score = |a: &AudioApp| {
        let exe = std::fs::read_link(format!("/proc/{}/exe", a.pid)).ok().and_then(|p| file_name(&p));
        [Some(a.name.as_str()), a.launcher.as_deref(), a.title.as_deref(), exe.as_deref()]
            .into_iter()
            .flatten()
            .map(|c| similarity(&title, c))
            .fold(0.0, f64::max)
    };
    let scored: Vec<(f64, &AudioApp)> = apps.iter().map(|a| (score(a), a)).collect();
    let best = scored.iter().map(|s| s.0).fold(0.0, f64::max);
    if best < MIN_TITLE_SIMILARITY {
        return vec![];
    }
    let top: Vec<&AudioApp> = scored.iter().filter(|s| s.0 == best).map(|s| s.1).collect();
    if top.iter().any(|a| a.name != top[0].name) {
        return vec![];
    }
    // Every process of that app (e.g. one stream per sound).
    apps.iter().filter(|a| a.name == top[0].name).map(|a| a.pid).collect()
}

/// Share of a candidate's words that must appear in the window title.
const MIN_TITLE_SIMILARITY: f64 = 0.6;

/// Lowercase words of 3+ letters/digits ("hollow_knight.x86_64" -> hollow, knight, x86).
fn words(s: &str) -> Vec<String> {
    s.split(|c: char| !c.is_alphanumeric())
        .filter(|w| w.chars().count() >= 3)
        .map(str::to_lowercase)
        .collect()
}

/// Share of `candidate`'s words found in `title` (0 when it has no usable word).
fn similarity(title: &[String], candidate: &str) -> f64 {
    let cand = words(candidate);
    if cand.is_empty() {
        return 0.0;
    }
    cand.iter().filter(|w| title.contains(w)).count() as f64 / cand.len() as f64
}

/// Names (lowercase) and executable directories identifying the app owning `win`.
fn app_keys(win: &SharedWindow) -> Option<(Vec<String>, Vec<PathBuf>)> {
    let id = win.app_id.trim_end_matches(".desktop");
    let entry = desktop_entry(id);
    let mut keys: Vec<String> = vec![id.to_lowercase()];
    let mut dirs: Vec<PathBuf> = Vec::new();
    if let Some(e) = &entry {
        keys.extend(e.wm_class.iter().map(|c| c.to_lowercase()));
        if let Some(exec) = &e.exec {
            let path = Path::new(exec);
            keys.extend(file_name(path));
            if let Ok(real) = std::fs::canonicalize(path) {
                keys.extend(file_name(&real));
                dirs.extend(
                    real.parent()
                        .filter(|d| !is_shared_dir(d))
                        .map(Path::to_owned),
                );
            }
        }
    }
    keys.retain(|k| !k.is_empty());
    (!keys.is_empty()).then_some((keys, dirs))
}

fn process_matches(pid: u32, keys: &[String], dirs: &[PathBuf]) -> bool {
    if scope_app_id(pid).is_some_and(|s| keys.contains(&s.to_lowercase())) {
        return true;
    }
    ancestors(pid).into_iter().any(|p| {
        let exe = std::fs::read_link(format!("/proc/{p}/exe")).ok();
        let comm = std::fs::read_to_string(format!("/proc/{p}/comm")).ok();
        exe.as_deref()
            .and_then(file_name)
            .is_some_and(|n| keys.contains(&n))
            || comm.is_some_and(|c| keys.contains(&c.trim().to_lowercase()))
            || exe
                .as_deref()
                .and_then(Path::parent)
                .is_some_and(|d| dirs.iter().any(|x| x == d))
    })
}

fn file_name(p: &Path) -> Option<String> {
    Some(p.file_name()?.to_str()?.to_lowercase())
}

/// Directories holding executables of many apps: a common directory proves nothing.
fn is_shared_dir(d: &Path) -> bool {
    let home = std::env::var_os("HOME")
        .map(PathBuf::from)
        .unwrap_or_default();
    [
        "/usr/bin",
        "/bin",
        "/usr/sbin",
        "/sbin",
        "/usr/local/bin",
        "/usr/games",
        "/usr/libexec",
        "/app/bin",
    ]
    .iter()
    .any(|s| d == Path::new(s))
        || d == home.join(".local/bin")
        || d == home.join("bin")
        || d.as_os_str().is_empty()
}

/// `pid` and its parents, stopping before the session manager (systemd) or the shell.
fn ancestors(pid: u32) -> Vec<u32> {
    let mut out = Vec::new();
    let mut p = pid;
    while p > 1 && out.len() < 8 {
        let Ok(stat) = std::fs::read_to_string(format!("/proc/{p}/stat")) else {
            break;
        };
        // "pid (comm) state ppid ..."; comm may contain spaces/parens.
        let Some((head, rest)) = stat.rsplit_once(')') else {
            break;
        };
        let comm = head.split_once('(').map_or("", |h| h.1);
        if matches!(comm, "systemd" | "gnome-shell" | "gnome-session-b") {
            break;
        }
        out.push(p);
        p = rest
            .split_whitespace()
            .nth(1)
            .and_then(|v| v.parse().ok())
            .unwrap_or(0);
    }
    out
}

/// Desktop app id a process was launched as: GNOME/systemd put launched apps in a scope named
/// `app-[gnome-|flatpak-]<id>-<n>.scope` (`\x2d` escapes `-`).
fn scope_app_id(pid: u32) -> Option<String> {
    let cg = std::fs::read_to_string(format!("/proc/{pid}/cgroup")).ok()?;
    let unit = cg
        .lines()
        .find_map(|l| l.strip_prefix("0::"))?
        .rsplit('/')
        .next()?;
    let name = unit.strip_prefix("app-")?.strip_suffix(".scope")?;
    let name = name
        .strip_prefix("gnome-")
        .or_else(|| name.strip_prefix("flatpak-"))
        .unwrap_or(name);
    let (id, _) = name.rsplit_once('-')?;
    let id = id.replace("\\x2d", "-");
    (!id.is_empty()).then_some(id)
}

struct DesktopEntry {
    name: Option<String>,
    exec: Option<String>,
    wm_class: Option<String>,
}

/// Reads `<id>.desktop` from the XDG data dirs (main `[Desktop Entry]` group only).
fn desktop_entry(id: &str) -> Option<DesktopEntry> {
    if id.is_empty() || id.contains('/') {
        return None;
    }
    let home = std::env::var_os("XDG_DATA_HOME")
        .map(PathBuf::from)
        .or_else(|| std::env::var_os("HOME").map(|h| PathBuf::from(h).join(".local/share")));
    let dirs =
        std::env::var("XDG_DATA_DIRS").unwrap_or_else(|_| "/usr/local/share:/usr/share".into());
    let text = home
        .into_iter()
        .chain(dirs.split(':').map(PathBuf::from))
        .find_map(|d| {
            std::fs::read_to_string(d.join("applications").join(format!("{id}.desktop"))).ok()
        })?;
    let mut e = DesktopEntry {
        name: None,
        exec: None,
        wm_class: None,
    };
    let mut main = false;
    for line in text.lines() {
        if line.starts_with('[') {
            main = line.trim() == "[Desktop Entry]";
            continue;
        }
        let Some((k, v)) = line.split_once('=').filter(|_| main) else {
            continue;
        };
        let v = v.trim().to_owned();
        match k.trim() {
            "Name" => e.name = Some(v),
            "StartupWMClass" => e.wm_class = Some(v),
            // First word that isn't a launcher wrapper (env VAR=x, sh -c, flatpak run).
            "Exec" => {
                e.exec = v
                    .split_whitespace()
                    .find(|w| {
                        !w.contains('=')
                            && !w.starts_with('-')
                            && !matches!(*w, "env" | "sh" | "bash" | "flatpak" | "run")
                    })
                    .map(|w| w.trim_matches('"').to_owned())
            }
            _ => {}
        }
    }
    Some(e)
}

/// Name of the desktop app that launched `pid` (from its systemd scope), e.g. "Terminal" for
/// a player started in a terminal. `None` if unknown.
pub(crate) fn launcher_name(pid: u32) -> Option<String> {
    desktop_entry(&scope_app_id(pid)?)?.name
}

/// Fills `AudioApp::title` from MPRIS players (media players and browsers publish what they
/// play, e.g. "Artist – Song") that are playing or paused. A player matches an app when its
/// D-Bus owner is the app's process or one of its parents (browsers play audio from a child
/// process). Keeps the existing title when no player matches.
pub async fn add_media_titles(apps: &mut [AudioApp]) {
    let Ok(Some(players)) = tokio::time::timeout(DBUS_TIMEOUT, mpris_players()).await else {
        return;
    };
    for app in apps.iter_mut() {
        let chain = ancestors(app.pid);
        if let Some((_, title)) = players.iter().find(|(pid, _)| chain.contains(pid)) {
            app.title = Some(title.clone());
        }
    }
}

/// (owner PID, "artist – title") of every playing or paused MPRIS player with a title.
async fn mpris_players() -> Option<Vec<(u32, String)>> {
    let conn = zbus::Connection::session().await.ok()?;
    let dbus = |method: &'static str, name: Option<String>| {
        let conn = conn.clone();
        async move {
            let (d, p, i) = (
                "org.freedesktop.DBus",
                "/org/freedesktop/DBus",
                "org.freedesktop.DBus",
            );
            match name {
                Some(n) => conn.call_method(Some(d), p, Some(i), method, &(n,)).await,
                None => conn.call_method(Some(d), p, Some(i), method, &()).await,
            }
        }
    };
    let names: Vec<String> = dbus("ListNames", None)
        .await
        .ok()?
        .body()
        .deserialize()
        .ok()?;
    let mut out = Vec::new();
    for name in names
        .into_iter()
        .filter(|n| n.starts_with("org.mpris.MediaPlayer2."))
    {
        let Some(pid) = dbus("GetConnectionUnixProcessID", Some(name.clone()))
            .await
            .ok()
            .and_then(|m| m.body().deserialize::<u32>().ok())
        else {
            continue;
        };
        let Ok(reply) = conn
            .call_method(
                Some(name.as_str()),
                "/org/mpris/MediaPlayer2",
                Some("org.freedesktop.DBus.Properties"),
                "GetAll",
                &("org.mpris.MediaPlayer2.Player",),
            )
            .await
        else {
            continue;
        };
        let Ok(props) = reply.body().deserialize::<HashMap<String, OwnedVariant>>() else {
            continue;
        };
        let status = props.get("PlaybackStatus").and_then(|v| str_of(v));
        if !matches!(status.as_deref(), Some("Playing" | "Paused")) {
            continue;
        }
        if let Some(title) = props.get("Metadata").and_then(|m| media_title(m)) {
            out.push((pid, title));
        }
    }
    Some(out)
}

fn str_of(v: &Variant) -> Option<String> {
    match v {
        Variant::Str(s) => Some(s.to_string()),
        Variant::Variant(v) => str_of(v),
        _ => None,
    }
}

/// "artist – title" (or just the title) from MPRIS `Metadata`.
fn media_title(meta: &Variant) -> Option<String> {
    let Variant::Dict(d) = meta else {
        return match meta {
            Variant::Variant(v) => media_title(v),
            _ => None,
        };
    };
    let get = |key: &str| {
        d.iter()
            .find(|(k, _)| str_of(k).as_deref() == Some(key))
            .map(|(_, v)| v)
    };
    let title = get("xesam:title")
        .and_then(str_of)
        .filter(|t| !t.trim().is_empty())?;
    let artist = get("xesam:artist").and_then(|v| match v {
        Variant::Variant(v) => match &**v {
            Variant::Array(a) => a.inner().first().and_then(str_of),
            other => str_of(other),
        },
        Variant::Array(a) => a.inner().first().and_then(str_of),
        other => str_of(other),
    });
    Some(match artist.filter(|a| !a.trim().is_empty()) {
        Some(a) => format!("{a} – {title}"),
        None => title,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn finds_window_in_restore_data() {
        let win = Variant::from(("firefox.desktop", "Some video - YouTube"));
        let streams = vec![(0u32, 2u32, win)];
        let data = Variant::from(("GNOME", 1u32, Variant::from((1i64, 2i64, streams))));
        let w = find_window(&Variant::Variant(Box::new(data))).unwrap();
        assert_eq!(w.app_id, "firefox.desktop");
        assert_eq!(w.title, "Some video - YouTube");
    }

    #[test]
    fn title_similarity() {
        let app = |pid, name: &str, title: Option<&str>| AudioApp {
            pid,
            name: name.into(),
            icon_name: None,
            title: title.map(Into::into),
            launcher: None,
        };
        let win = |t: &str| SharedWindow { app_id: String::new(), title: t.into() };
        // pids that are no process, so only names/titles count
        let apps = [
            app(u32::MAX, "Hollow Knight", None),
            app(u32::MAX - 1, "Brave", Some("Lofi beats – Some Channel")),
            app(u32::MAX - 2, "Brave", None),
        ];
        assert_eq!(title_match_pids(&win("Hollow Knight"), &apps), [u32::MAX]);
        assert_eq!(title_match_pids(&win("Lofi beats - YouTube — Brave"), &apps), [u32::MAX - 1, u32::MAX - 2]);
        assert!(title_match_pids(&win("Terminal"), &apps).is_empty());
        // Both apps match equally: ambiguous.
        let tie = [app(1, "Game", None), app(2, "Other", Some("Game"))];
        assert!(title_match_pids(&win("Game"), &tie).is_empty());
    }

    #[test]
    fn own_process_matches_own_exe_name() {
        let me = std::process::id();
        let exe = std::fs::read_link("/proc/self/exe").unwrap();
        let name = exe.file_name().unwrap().to_str().unwrap().to_lowercase();
        assert!(process_matches(me, &[name], &[]));
        assert!(!process_matches(me, &["no-such-app".into()], &[]));
    }
}
