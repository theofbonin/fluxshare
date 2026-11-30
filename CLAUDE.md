# FluxShare: notes for AI coding sessions

Minimal low-memory Rust + Slint client for Fluxer. **Linux and Windows are both ship targets**:
check every change on both (see Build). Goal: lowest memory (~25-40 MB RSS), smooth streaming.

## Translations (required)

Every user-visible string must exist in **English (source/fallback) and Brazilian Portuguese**.

- `.slint` text: wrap in `@tr("...")`; use `@tr("Signed in as {}", value)` instead of `+` concatenation.
  Add the pt-BR text to `app/translations/pt_BR/LC_MESSAGES/fluxshare.po` (bundled into the binary by
  `app/build.rs`, no default context: one entry per distinct English text). Brand/technical names
  (FluxShare, VP8, H.264, 720p30...) may stay bare on a line ending in `// no-tr`.
- Rust-made text (errors, status lines, updater, picker titles): `tr!("...")` / `tr!("... {}", x)` from
  `app/src/i18n.rs`, and add the pt-BR entry to its `pt()` table. Library/server error details stay English.
- When English text changes, update the translation in the same commit; remove unused `.po` entries.
- pt-BR tone: natural and short, "você"; technical terms untranslated.
- Check: `cargo test -p fluxshare i18n` fails on unwrapped strings, missing/empty translations and stale
  `.po` entries. List the .slint strings: `slint-tr-extractor --no-default-translation-context -o /tmp/f.pot app/ui/*.slint`
  (`cargo install slint-tr-extractor --version 1.19.1`).
- Layout check (Portuguese is longer): `SCREENSHOT_LANG=pt cargo test -p fluxshare -- --ignored screenshot`
  writes `target/ui-pt.png`.
- Language: system (`LANGUAGE`/`LC_ALL`/`LC_MESSAGES`/`LANG`, Windows UI language; any `pt*` -> pt-BR),
  overridable in Settings (`language=system|en|pt` in the settings file).

## Build

- Linux: `webrtc-sys` needs clang >= 21: `.cargo/config.toml` points `CXX` at `tools/clang/` (Chromium clang,
  gitignored; fetch command in CONTRIBUTING.md). Don't change that.
- Windows check from Linux: `cargo xwin check --target x86_64-pc-windows-msvc -p fluxshare` (also `cargo xwin clippy`).
- **Never `cargo clean`** (rebuilding libwebrtc/LTO takes a long time); run one cargo build at a time.
- Verify: `cargo build -p fluxshare`, `cargo clippy -p fluxshare --all-targets`, `cargo test -p fluxshare`, plus the xwin check.
- Release: bump the version, push master, `gh workflow run release.yml` (GitHub builds Linux + Windows, publishes the
  Flatpak repo and the release; `-f platforms=all` adds macOS; see CONTRIBUTING.md, "Releasing"). Local fallback:
  `packaging/build-release.sh` (Linux tar.gz/.deb/Flatpak + Windows .exe into `dist/`, publishes the Flatpak repo).
- Try the UI without network: `target/release/fluxshare --mock` / `--mock-demo`.
