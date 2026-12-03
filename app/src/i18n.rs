//! UI language: English (source and fallback) or Brazilian Portuguese.
//!
//! - Text in `.slint` files: `@tr("...")`, translated by `translations/pt_BR/LC_MESSAGES/fluxshare.po`,
//!   which build.rs bundles into the binary (no files to ship).
//! - Text made in Rust (status lines, errors): `tr!("...")` / `tr!("... {}", arg)` and the [`pt`] table
//!   below. Details coming from libraries or the server (e.g. after "Capture failed: ") stay English.
//!
//! The tests at the bottom fail when a string is not wrapped or has no pt-BR translation.

use std::sync::atomic::{AtomicBool, Ordering};

static PT: AtomicBool = AtomicBool::new(false);

/// `tr!("text")` -> translated `&'static str`; `tr!("a {} b", x)` -> `String` with each `{}` replaced
/// in order by the arguments (`Display`).
macro_rules! tr {
    ($en:literal) => {
        $crate::i18n::translate($en)
    };
    ($en:literal, $($arg:expr),+ $(,)?) => {
        $crate::i18n::fill($crate::i18n::translate($en), &[$(&$arg as &dyn std::fmt::Display),+])
    };
}
pub(crate) use tr;

/// Language setting: 0 = system, 1 = English, 2 = Português (index of the Settings buttons).
/// Selects the slint bundle too, so it must run after the window is created.
pub fn apply(setting: i32) {
    let pt = match setting {
        1 => false,
        2 => true,
        _ => sys_locale::get_locale().is_some_and(|l| is_pt(&l)),
    };
    PT.store(pt, Ordering::Relaxed);
    if let Err(e) = slint::select_bundled_translation(if pt { "pt_BR" } else { "en" }) {
        tracing::warn!("selecting translation: {e}");
    }
}

/// pt, pt-BR, pt_PT.UTF-8, ... (Linux: LANGUAGE, LC_ALL, LC_MESSAGES, LANG; Windows: user UI language).
fn is_pt(locale: &str) -> bool {
    let l = locale.as_bytes();
    l.len() >= 2 && l[..2].eq_ignore_ascii_case(b"pt") && l.get(2).is_none_or(|c| !c.is_ascii_alphabetic())
}

pub fn translate(en: &'static str) -> &'static str {
    if PT.load(Ordering::Relaxed) { pt(en).unwrap_or(en) } else { en }
}

pub fn fill(template: &str, args: &[&dyn std::fmt::Display]) -> String {
    let mut out = String::with_capacity(template.len() + 16);
    let mut parts = template.split("{}");
    out += parts.next().unwrap_or_default();
    for (i, part) in parts.enumerate() {
        if let Some(a) = args.get(i) {
            out += &a.to_string();
        }
        out += part;
    }
    out
}

/// pt-BR text of the strings made in Rust. Keep `{}` placeholders in the same order.
fn pt(en: &str) -> Option<&'static str> {
    Some(match en {
        // watched stream quality badge (ui.rs)
        "Low quality from the streamer" => "Qualidade baixa de quem transmite",
        "Unstable connection" => "Conexão instável",
        // login / connection (real.rs, mock.rs)
        "Can't reach {}: {}" => "Não foi possível acessar {}: {}",
        "Your session expired. Please log in again." => "Sua sessão expirou. Entre novamente.",
        "Could not connect: {}" => "Não foi possível conectar: {}",
        "New location: open the link we emailed to {} to approve this login. Waiting…" => {
            "Novo local: abra o link que enviamos para {} para aprovar este login. Aguardando…"
        }
        "New location: open the link we emailed to approve this login. Waiting…" => {
            "Novo local: abra o link que enviamos por e-mail para aprovar este login. Aguardando…"
        }
        "Login expired, start again." => "O login expirou, comece de novo.",
        // servers (real.rs, mock.rs)
        "That doesn't look like an invite link." => "Isso não parece um link de convite.",
        "Could not save the server order: {}" => "Não foi possível salvar a ordem dos servidores: {}",
        "Server {}" => "Servidor {}",
        "Disconnected: {}" => "Desconectado: {}",
        "Invalid code." => "Código inválido.",
        "Invalid email or password." => "E-mail ou senha inválidos.",
        // voice / sharing / watching
        "Screen sharing is unavailable on this platform." => "O compartilhamento de tela está indisponível nesta plataforma.",
        "Voice is unavailable." => "A conexão de voz está indisponível.",
        "Enter six hex digits per color, e.g. #263956." => "Insira seis dígitos hexadecimais por cor, como #263956.",
        "Theme applied, but it could not be saved." => "O tema foi aplicado, mas não pôde ser salvo.",
        "Unknown channel." => "Canal desconhecido.",
        "Voice disconnected: {}" => "Voz desconectada: {}",
        "Could not join voice: {}" => "Não foi possível entrar na voz: {}",
        "Joining the voice channel timed out." => "Tempo esgotado ao entrar no canal de voz.",
        "Screen share failed: {}" => "Falha ao compartilhar a tela: {}",
        "Join a voice channel first." => "Entre em um canal de voz primeiro.",
        "Nothing to share was found." => "Nada para compartilhar foi encontrado.",
        "Listing sources failed: {}" => "Falha ao listar as fontes: {}",
        "Share which screen?" => "Compartilhar qual tela?",
        "Share which window?" => "Compartilhar qual janela?",
        "Screen" => "Tela",
        ", main" => ", principal",
        "Could not publish the stream: {}" => "Não foi possível publicar a transmissão: {}",
        "Capture failed: {}" => "Falha na captura: {}",
        "App audio capture failed: {}" => "Falha ao capturar o áudio do app: {}",
        "Audio: {}" => "Áudio: {}",
        "Audio: all apps" => "Áudio: todos os apps",
        "Auto" => "Automático",
        "Join this voice channel to watch." => "Entre neste canal de voz para assistir.",
        "That user is not streaming." => "Essa pessoa não está transmitindo.",
        "Still connecting to voice." => "Ainda conectando à voz.",
        "Could not watch: {}" => "Não foi possível assistir: {}",
        "{} (P2P, unsupported)" => "{} (P2P, sem suporte)",
        // updates (update.rs)
        "Downloading…" => "Baixando…",
        "Downloading {}%" => "Baixando {}%",
        "Installing…" => "Instalando…",
        "Restarting…" => "Reiniciando…",
        "Update failed: {}" => "Falha na atualização: {}",
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::{BTreeMap, BTreeSet};
    use std::path::Path;

    const DIR: &str = env!("CARGO_MANIFEST_DIR");

    fn files(dir: &str, ext: &str) -> Vec<(String, String)> {
        let mut v: Vec<_> = std::fs::read_dir(Path::new(DIR).join(dir))
            .unwrap()
            .map(|e| e.unwrap().path())
            .filter(|p| p.extension().is_some_and(|e| e == ext))
            .map(|p| (p.file_name().unwrap().to_string_lossy().into_owned(), std::fs::read_to_string(&p).unwrap()))
            .collect();
        v.sort();
        v
    }

    /// The string literal starting at `s[0] == '"'`: (raw content with escapes, length incl. quotes).
    fn literal(s: &str) -> (&str, usize) {
        let b = s.as_bytes();
        let mut i = 1;
        while b[i] != b'"' {
            i += if b[i] == b'\\' { 2 } else { 1 };
        }
        (&s[1..i], i + 1)
    }

    /// msgid -> msgstr of the pt-BR .po file (raw, escapes kept; multi-line strings joined).
    fn po() -> BTreeMap<String, String> {
        let text = std::fs::read_to_string(Path::new(DIR).join("translations/pt_BR/LC_MESSAGES/fluxshare.po")).unwrap();
        let (mut map, mut key, mut cur, mut field) = (BTreeMap::new(), None::<String>, String::new(), "");
        let mut flush = |field: &str, cur: &mut String, key: &mut Option<String>| {
            match field {
                "msgid" => *key = Some(std::mem::take(cur)),
                "msgstr" => {
                    map.insert(key.take().expect("msgstr without msgid"), std::mem::take(cur));
                }
                _ => cur.clear(),
            }
        };
        for line in text.lines().map(str::trim) {
            if let Some(rest) = line.strip_prefix('"') {
                cur += literal(&format!("\"{rest}")).0;
            } else if let Some((f, rest)) = line.split_once(' ').filter(|(f, _)| f.starts_with("msg")) {
                flush(field, &mut cur, &mut key);
                assert!(f == "msgid" || f == "msgstr", "unsupported .po entry {f} (no contexts/plurals)");
                field = if f == "msgid" { "msgid" } else { "msgstr" };
                cur = literal(rest).0.to_owned();
            }
        }
        flush(field, &mut cur, &mut key);
        map.remove("");
        map
    }

    /// Every user-visible .slint string is in @tr() and translated in the .po; no stale .po entries.
    /// Bare strings on lines ending in `// no-tr` (brand and technical names) are allowed.
    #[test]
    fn slint_strings_translated() {
        let po = po();
        let mut used = BTreeSet::new();
        let mut errors = vec![];
        for (name, text) in files("ui", "slint") {
            for (n, line) in text.lines().enumerate() {
                let code = line.split("//").next().unwrap();
                let exempt = line.trim_end().ends_with("// no-tr");
                if code.trim_start().starts_with("import ") {
                    continue;
                }
                let mut i = 0;
                while let Some(off) = code[i..].find('"') {
                    let at = i + off;
                    let (s, len) = literal(&code[at..]);
                    let before = code[..at].trim_end();
                    if before.ends_with("@tr(") {
                        used.insert(s.to_owned());
                        if po.get(s).is_none_or(String::is_empty) {
                            errors.push(format!("{name}:{}: no pt-BR translation for {s:?}", n + 1));
                        }
                    } else if !exempt && !before.ends_with("@image-url(") && s.chars().any(char::is_alphabetic) {
                        errors.push(format!("{name}:{}: {s:?} is not in @tr()", n + 1));
                    }
                    i = at + len;
                }
            }
        }
        for k in po.keys().filter(|k| !used.contains(*k)) {
            errors.push(format!("fluxshare.po: {k:?} is not used in any .slint file"));
        }
        assert!(errors.is_empty(), "\n{}", errors.join("\n"));
    }

    /// Every tr!("...") in the Rust sources has a pt-BR entry with the same placeholders.
    #[test]
    fn rust_strings_translated() {
        let mut errors = vec![];
        for (name, text) in files("src", "rs").into_iter().filter(|(n, _)| n != "i18n.rs") {
            for (at, _) in text.match_indices("tr!(\"") {
                let (s, _) = literal(&text[at + 4..]);
                match pt(s) {
                    None => errors.push(format!("{name}: no pt-BR translation for {s:?}")),
                    Some(p) if p.matches("{}").count() != s.matches("{}").count() => {
                        errors.push(format!("{name}: placeholders differ for {s:?}"))
                    }
                    _ => {}
                }
            }
        }
        assert!(errors.is_empty(), "\n{}", errors.join("\n"));
    }

    #[test]
    fn locale_and_fill() {
        for l in ["pt", "pt-BR", "pt_BR.UTF-8", "PT_pt", "pt@euro"] {
            assert!(is_pt(l), "{l}");
        }
        for l in ["en-US", "C", "", "p", "ptx", "es_ES"] {
            assert!(!is_pt(l), "{l}");
        }
        assert_eq!(fill("a {} b {}", &[&1, &"x"]), "a 1 b x");
        assert_eq!(fill("no args", &[]), "no args");
    }
}
