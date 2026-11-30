use std::cell::RefCell;
use std::time::{SystemTime, UNIX_EPOCH};

use slint::{Color, ComponentHandle, Weak};

use crate::i18n::tr;
use crate::ui::{AppWindow, UiState};

const PRESETS: [(bool, u32, u32); 3] = [
    (false, 0x111822, 0x111822),
    (true, 0x202045, 0x124a50),
    (true, 0x391c38, 0x5c3225),
];
const CUSTOM: i32 = PRESETS.len() as i32;

struct Appearance {
    preset: i32,
    gradient: bool,
    start: u32,
    end: u32,
}

impl Default for Appearance {
    fn default() -> Self {
        Self { preset: 0, gradient: false, start: 0x111822, end: 0x263956 }
    }
}

impl Appearance {
    fn load() -> Self {
        let Some(data) = crate::real::config_dir()
            .and_then(|dir| std::fs::read_to_string(dir.join("appearance")).ok())
        else { return Self::default() };
        let fields: Vec<_> = data.split_whitespace().collect();
        let [preset, gradient, start, end] = fields.as_slice() else { return Self::default() };
        let (Ok(preset), Ok(gradient), Some(start), Some(end)) =
            (preset.parse::<i32>(), gradient.parse::<bool>(), parse_color(start), parse_color(end))
        else { return Self::default() };
        Self { preset: preset.clamp(0, CUSTOM), gradient, start, end }
    }

    fn save(&self) -> std::io::Result<()> {
        let dir = crate::real::config_dir()
            .ok_or_else(|| std::io::Error::other("no configuration directory"))?;
        std::fs::create_dir_all(&dir)?;
        let temp = dir.join(format!("appearance-{}.tmp", std::process::id()));
        let data = format!("{} {} #{:06X} #{:06X}\n",
            self.preset, self.gradient, self.start, self.end);
        let saved = std::fs::write(&temp, data)
            .and_then(|()| std::fs::rename(&temp, dir.join("appearance")));
        if saved.is_err() {
            let _ = std::fs::remove_file(&temp);
        }
        saved
    }

    fn apply(&self, state: &UiState) {
        let (gradient, start, end) = PRESETS.get(self.preset as usize).copied()
            .unwrap_or((self.gradient, self.start, self.end));
        state.set_theme_preset(self.preset);
        state.set_theme_gradient(gradient);
        state.set_custom_gradient(self.gradient);
        state.set_theme_start(dark_color(start));
        state.set_theme_end(dark_color(end));
        state.set_theme_start_hex(format!("#{:06X}", self.start).into());
        state.set_theme_end_hex(format!("#{:06X}", self.end).into());
    }
}

pub fn install(state: &UiState<'_>, app: Weak<AppWindow>) {
    let appearance = RefCell::new(Appearance::load());
    appearance.borrow().apply(state);
    let generate_app = app.clone();
    state.on_generate_theme(move |gradient| {
        let Some(app) = generate_app.upgrade() else { return };
        let state = app.global::<UiState>();
        let seed = SystemTime::now().duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_nanos() as u64);
        let colors = seed.wrapping_mul(0x9E3779B97F4A7C15);
        let start = format!("#{:06X}", (colors >> 40) as u32);
        let end = format!("#{:06X}", (colors >> 16) as u32 & 0xFFFFFF);
        state.invoke_apply_theme(CUSTOM, gradient, start.into(), end.into());
    });
    state.on_apply_theme(move |preset, gradient, start, end| {
        let Some(app) = app.upgrade() else { return };
        let state = app.global::<UiState>();
        let mut appearance = appearance.borrow_mut();
        if preset == CUSTOM {
            let start = parse_color(start.as_str());
            let end = if gradient { parse_color(end.as_str()) } else { Some(appearance.end) };
            let (Some(start), Some(end)) = (start, end) else {
                state.set_theme_error(tr!("Enter six hex digits per color, e.g. #263956.").into());
                return;
            };
            appearance.gradient = gradient;
            appearance.start = start;
            appearance.end = end;
        }
        appearance.preset = preset.clamp(0, CUSTOM);
        appearance.apply(&state);
        state.set_theme_error(match appearance.save() {
            Ok(()) => "".into(),
            Err(error) => {
                tracing::warn!(%error, "saving appearance");
                tr!("Theme applied, but it could not be saved.").into()
            }
        });
    });
}

fn parse_color(value: &str) -> Option<u32> {
    let value = value.trim();
    let hex = value.strip_prefix('#').unwrap_or(value);
    if hex.len() != 6 || !hex.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

fn dark_color(value: u32) -> Color {
    let [_, red, green, blue] = value.to_be_bytes();
    // Preserve hue while keeping light foreground text legible.
    let peak = u16::from(red.max(green).max(blue)).max(96);
    let channel = |value: u8| (u16::from(value) * 96 / peak) as u8;
    Color::from_rgb_u8(channel(red), channel(green), channel(blue))
}
