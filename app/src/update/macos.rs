use std::ffi::{CString, OsString};
use std::fs::{self, File};
use std::io;
use std::os::unix::{ffi::OsStrExt, fs::MetadataExt};
use std::path::{Path, PathBuf};
use std::process::Command;

use super::{Kind, REPO, asset_name, blocking, download_verified, parse_version};
use anyhow::{Context, Result, ensure};

pub(super) fn bundle(exe: &Path) -> Option<&Path> {
    let macos = exe.parent()?;
    let contents = macos.parent()?;
    let app = contents.parent()?;
    (exe.file_name()? == "fluxshare"
        && macos.file_name()? == "MacOS"
        && contents.file_name()? == "Contents"
        && app.extension()? == "app"
        && contents.join("Info.plist").is_file())
    .then_some(app)
}

pub(super) fn relaunch(app: &Path, args: impl Iterator<Item = OsString>) -> Command {
    let mut command = Command::new("/usr/bin/open");
    // The previous instance may still be exiting when Launch Services receives this.
    command.arg("-n").arg(app);
    let mut args = args.peekable();
    if args.peek().is_some() {
        command.arg("--args").args(args);
    }
    command
}

pub(super) async fn install(
    version: &str,
    exe: PathBuf,
    status: &(dyn Fn(String) + Sync),
) -> Result<Option<PathBuf>> {
    let app = bundle(&exe)
        .context("could not locate the FluxShare app bundle")?
        .to_owned();
    let parent = app.parent().context("no app bundle directory")?.to_owned();
    let staged = blocking(move || {
        Ok(tempfile::Builder::new()
            .prefix(".fluxshare-update-")
            .tempdir_in(parent))
    })
    .await?;
    let work = match staged {
        Ok(work) => work,
        Err(error)
            if matches!(
                error.raw_os_error(),
                Some(libc::EACCES | libc::EPERM | libc::EROFS)
            ) =>
        {
            open_release(version);
            return Ok(None);
        }
        Err(error) => return Err(error).context("could not stage the update next to the app"),
    };

    // Lock the installed executable across download and swap. An older instance that opened it
    // before a successful swap must also confirm it still points to the installed inode.
    let installed = blocking({
        let exe = exe.clone();
        move || {
            let file = File::open(&exe)?;
            file.try_lock()
                .context("another instance is updating FluxShare")?;
            ensure_same_file(&file, &exe)?;
            Ok(file)
        }
    })
    .await?;
    let asset = asset_name(Kind::Macos, version);
    let archive = work.path().join(&asset);
    download_verified(version, &asset, &archive, status).await?;
    status(crate::i18n::tr!("Installing…").into());
    let version = version.to_owned();
    blocking(move || {
        let installed_version = bundle_value(&app, "CFBundleShortVersionString")?;
        let installed_version =
            parse_version(&installed_version).context("invalid installed app version")?;
        ensure!(
            parse_version(&version).is_some_and(|v| v > installed_version),
            "FluxShare is already up to date"
        );
        let replacement = unpack(&archive, work.path(), &version)?;
        ensure_same_file(&installed, &exe)?;
        match swap(&replacement, &app) {
            Ok(()) => Ok(Some(app)),
            Err(error)
                if matches!(
                    error.raw_os_error(),
                    Some(libc::EACCES | libc::EPERM | libc::EROFS | libc::ENOTSUP)
                ) =>
            {
                open_release(&version);
                Ok(None)
            }
            Err(error) => Err(error).context("could not replace the FluxShare app bundle"),
        }
    })
    .await
}

fn open_release(version: &str) {
    crate::ui::open_url(&format!(
        "https://github.com/{REPO}/releases/tag/v{version}"
    ));
}

fn ensure_same_file(installed: &File, exe: &Path) -> Result<()> {
    let opened = installed.metadata()?;
    let current = fs::metadata(exe)?;
    ensure!(
        (opened.dev(), opened.ino()) == (current.dev(), current.ino()),
        "FluxShare was updated by another instance"
    );
    Ok(())
}

fn unpack(archive: &Path, work: &Path, version: &str) -> Result<PathBuf> {
    let extracted = Command::new("/usr/bin/tar")
        .arg("-xzf")
        .arg(archive)
        .arg("-C")
        .arg(work)
        .arg("FluxShare.app")
        .status()?;
    ensure!(
        extracted.success(),
        "could not extract the FluxShare app bundle"
    );

    let app = work.join("FluxShare.app");
    for (key, expected) in [
        ("CFBundleIdentifier", "io.github.theofbonin.FluxShare"),
        ("CFBundleExecutable", "fluxshare"),
        ("CFBundleShortVersionString", version),
    ] {
        ensure!(
            bundle_value(&app, key)? == expected,
            "unexpected {key} in the update bundle"
        );
    }
    let verified = Command::new("/usr/bin/codesign")
        .args(["--verify", "--strict"])
        .arg(&app)
        .status()?;
    ensure!(
        verified.success(),
        "the update bundle failed code signature verification"
    );
    Ok(app)
}

fn bundle_value(app: &Path, key: &str) -> Result<String> {
    let value = Command::new("/usr/bin/plutil")
        .args(["-extract", key, "raw", "-o", "-"])
        .arg(app.join("Contents/Info.plist"))
        .output()?;
    ensure!(
        value.status.success(),
        "could not read {key} from the app bundle"
    );
    Ok(std::str::from_utf8(&value.stdout)?.trim_end().to_owned())
}

fn swap(replacement: &Path, installed: &Path) -> io::Result<()> {
    let replacement = CString::new(replacement.as_os_str().as_bytes())?;
    let installed = CString::new(installed.as_os_str().as_bytes())?;
    // SAFETY: Both C strings are valid for the call; RENAME_SWAP exchanges the bundles atomically.
    let result =
        unsafe { libc::renamex_np(replacement.as_ptr(), installed.as_ptr(), libc::RENAME_SWAP) };
    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn replaces_the_entire_bundle_and_preserves_its_installed_name() -> Result<()> {
        let temp = tempfile::tempdir()?;
        let installed = temp.path().join("Renamed FluxShare.app");
        let staged = temp.path().join("FluxShare.app");
        for (app, version) in [(&installed, "old"), (&staged, "new")] {
            fs::create_dir_all(app.join("Contents/MacOS"))?;
            fs::write(app.join("Contents/Info.plist"), version)?;
            fs::write(app.join("Contents/MacOS/fluxshare"), version)?;
        }
        let exe = installed.join("Contents/MacOS/fluxshare");
        let running = File::open(&exe)?;

        swap(&staged, &installed)?;

        assert_eq!(bundle(&exe), Some(installed.as_path()));
        assert_eq!(fs::read_to_string(&exe)?, "new");
        assert_eq!(
            fs::read_to_string(installed.join("Contents/Info.plist"))?,
            "new"
        );
        assert_eq!(
            fs::read_to_string(staged.join("Contents/Info.plist"))?,
            "old"
        );
        assert!(ensure_same_file(&running, &exe).is_err());
        Ok(())
    }
}
