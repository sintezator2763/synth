use std::{
    collections::BTreeMap,
    env, fs, io,
    path::{Path, PathBuf},
    sync::mpsc,
    time::{Duration, Instant},
};

use eframe::egui::{self, Color32};
use notify::{Event, EventKind, RecommendedWatcher, RecursiveMode, Watcher};
use serde::Deserialize;

use crate::{
    animation::{Animation, Direction, Style},
    command::Command,
    cursor_trail,
    layout::Layout,
    workspace,
};

pub const DEFAULT_CONFIG: &str = include_str!("../config.toml");

pub const FONT_SIZE_RANGE: std::ops::RangeInclusive<f32> = 8.0..=48.0;

pub type Bindings = Vec<(egui::KeyboardShortcut, ShortcutAction)>;

#[derive(Clone)]
pub enum ShortcutAction {
    Synth(Command),
    Shell(String),
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Config {
    pub editor: Editor,
    pub colors: Colors,
    pub terminal: Terminal,
    pub interface: Interface,
    pub buttons: Buttons,
    pub layout: Option<Layout>,
    pub workspace: workspace::Settings,
    pub animations: Animations,
    pub cursor_trail: cursor_trail::Settings,
    #[serde(rename = "matugen")]
    _retired_matugen: Option<serde::de::IgnoredAny>,
    keybinds: Option<BTreeMap<String, Keybind>>,
    keybindings: Option<BTreeMap<String, Keybind>>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct LayoutFile {
    layout: Layout,
}

#[derive(Deserialize)]
#[serde(untagged)]
enum Keybind {
    Command(String),
    Fallbacks(Vec<String>),
}

impl Keybind {
    fn commands(&self) -> &[String] {
        match self {
            Self::Command(command) => std::slice::from_ref(command),
            Self::Fallbacks(commands) => commands,
        }
    }
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Editor {
    pub theme: Theme,
    pub tab_size: usize,
    pub insert_spaces: bool,
    pub auto_indent: bool,
    pub formatter: Option<String>,
    pub wrap_lines: bool,
    pub recover_unsaved_documents: bool,
    pub restore_session: bool,
    pub font_size: f32,
}

impl Default for Editor {
    fn default() -> Self {
        Self {
            theme: Theme::Dark,
            tab_size: 4,
            insert_spaces: false,
            auto_indent: false,
            formatter: None,
            wrap_lines: true,
            recover_unsaved_documents: true,
            restore_session: true,
            font_size: 16.0,
        }
    }
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Clone, Copy, PartialEq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Theme {
    Dark,
    Light,
}

#[derive(Clone, Copy)]
pub(crate) struct HexColor(pub(crate) Color32);

#[cfg(test)]
impl serde::Serialize for HexColor {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        let [red, green, blue, _] = self.0.to_array();
        serializer.serialize_str(&format!("#{red:02X}{green:02X}{blue:02X}"))
    }
}

impl<'de> Deserialize<'de> for HexColor {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: serde::Deserializer<'de>,
    {
        let value = String::deserialize(deserializer)?;
        let hex = value
            .strip_prefix('#')
            .filter(|hex| hex.len() == 6 && hex.bytes().all(|byte| byte.is_ascii_hexdigit()))
            .ok_or_else(|| serde::de::Error::custom("Expected a color in #RRGGBB format"))?;
        let rgb = u32::from_str_radix(hex, 16)
            .map_err(|_| serde::de::Error::custom("Expected a color in #RRGGBB format"))?;
        Ok(Self(Color32::from_rgb(
            (rgb >> 16) as u8,
            (rgb >> 8) as u8,
            rgb as u8,
        )))
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Colors {
    dark: ColorOverrides,
    light: ColorOverrides,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ThemeFile {
    mode: Theme,
    #[serde(default)]
    palette: ColorOverrides,
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ColorOverrides {
    #[serde(alias = "accent")]
    primary: Option<HexColor>,
    #[serde(alias = "syntax_string")]
    secondary: Option<HexColor>,
    #[serde(alias = "syntax_literal")]
    tertiary: Option<HexColor>,
    #[serde(alias = "syntax_comment")]
    outline: Option<HexColor>,
    #[serde(alias = "selection_bg", alias = "selection")]
    primary_container: Option<HexColor>,
    #[serde(alias = "tab_active_bg", alias = "active_tab_background")]
    secondary_container: Option<HexColor>,
    #[serde(alias = "tab_active_fg", alias = "tab_text_active")]
    on_secondary_container: Option<HexColor>,
    #[serde(alias = "editor_bg", alias = "editor_background")]
    surface: Option<HexColor>,
    #[serde(alias = "text_fg", alias = "foreground")]
    on_surface: Option<HexColor>,
    #[serde(alias = "tab_inactive_fg", alias = "tab_text_inactive")]
    on_surface_variant: Option<HexColor>,
    #[serde(alias = "terminal_bg", alias = "terminal_background")]
    surface_container_lowest: Option<HexColor>,
    #[serde(alias = "current_line")]
    surface_container_low: Option<HexColor>,
    #[serde(alias = "tab_bar_bg", alias = "tabs_background")]
    surface_container: Option<HexColor>,
    #[serde(alias = "status_bar_bg", alias = "status_background")]
    surface_container_high: Option<HexColor>,
    #[serde(alias = "surface_bg", alias = "muted_surface")]
    surface_container_highest: Option<HexColor>,
    error: Option<HexColor>,
    #[serde(rename = "decoration_accent_1", alias = "window_dot_red")]
    _legacy_decoration_accent_1: Option<HexColor>,
    #[serde(rename = "decoration_accent_2", alias = "window_dot_yellow")]
    _legacy_decoration_accent_2: Option<HexColor>,
    #[serde(rename = "decoration_accent_3", alias = "window_dot_green")]
    _legacy_decoration_accent_3: Option<HexColor>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Palette {
    pub primary: Color32,
    pub secondary: Color32,
    pub tertiary: Color32,
    pub outline: Color32,
    pub primary_container: Color32,
    pub secondary_container: Color32,
    pub on_secondary_container: Color32,
    pub surface: Color32,
    pub on_surface: Color32,
    pub on_surface_variant: Color32,
    pub surface_container_lowest: Color32,
    pub surface_container_low: Color32,
    pub surface_container: Color32,
    pub surface_container_high: Color32,
    pub surface_container_highest: Color32,
    error: Option<Color32>,
}

impl Palette {
    fn defaults(theme: Theme) -> Self {
        match theme {
            Theme::Dark => Self {
                primary: Color32::from_rgb(222, 145, 109),
                secondary: Color32::from_rgb(173, 190, 145),
                tertiary: Color32::from_rgb(222, 184, 131),
                outline: Color32::from_rgb(156, 151, 140),
                primary_container: Color32::from_rgb(85, 69, 59),
                secondary_container: Color32::from_rgb(52, 51, 47),
                on_secondary_container: Color32::from_rgb(243, 233, 215),
                surface: Color32::from_rgb(34, 35, 34),
                on_surface: Color32::from_rgb(232, 223, 206),
                on_surface_variant: Color32::from_rgb(183, 174, 161),
                surface_container_lowest: Color32::from_rgb(28, 29, 28),
                surface_container_low: Color32::from_rgb(42, 43, 41),
                surface_container: Color32::from_rgb(41, 41, 39),
                surface_container_high: Color32::from_rgb(41, 41, 39),
                surface_container_highest: Color32::from_rgb(46, 45, 43),
                error: None,
            },
            Theme::Light => Self {
                primary: Color32::from_rgb(155, 77, 40),
                secondary: Color32::from_rgb(75, 112, 46),
                tertiary: Color32::from_rgb(133, 90, 40),
                outline: Color32::from_rgb(89, 102, 116),
                primary_container: Color32::from_rgb(179, 214, 247),
                secondary_container: Color32::from_rgb(255, 255, 255),
                on_secondary_container: Color32::from_rgb(28, 43, 61),
                surface: Color32::from_rgb(246, 249, 253),
                on_surface: Color32::from_rgb(28, 43, 61),
                on_surface_variant: Color32::from_rgb(92, 103, 118),
                surface_container_lowest: Color32::from_rgb(234, 241, 249),
                surface_container_low: Color32::from_rgb(232, 237, 243),
                surface_container: Color32::from_rgb(230, 235, 243),
                surface_container_high: Color32::from_rgb(234, 239, 246),
                surface_container_highest: Color32::from_rgb(234, 239, 246),
                error: None,
            },
        }
    }

    pub fn visuals(self, theme: Theme) -> egui::Visuals {
        let mut visuals = match theme {
            Theme::Dark => egui::Visuals::dark(),
            Theme::Light => egui::Visuals::light(),
        };
        visuals.text_cursor.stroke.color = self.primary;
        visuals.selection.stroke.color = self.primary;
        visuals.window_fill = self.surface_container_highest;
        visuals.panel_fill = self.surface;
        visuals.override_text_color = Some(self.on_surface);
        visuals.selection.bg_fill = self.primary_container;
        visuals.extreme_bg_color = self.surface;
        visuals.faint_bg_color = self.surface_container_highest;
        let blend = |amount| {
            self.surface_container
                .lerp_to_gamma(self.on_surface, amount)
        };
        let edge = blend(0.20);
        for (widget, fill) in [
            (&mut visuals.widgets.noninteractive, self.surface_container),
            (&mut visuals.widgets.inactive, blend(0.08)),
            (&mut visuals.widgets.hovered, blend(0.15)),
            (&mut visuals.widgets.active, blend(0.23)),
            (&mut visuals.widgets.open, blend(0.13)),
        ] {
            widget.bg_fill = fill;
            widget.weak_bg_fill = fill;
            widget.bg_stroke.color = edge;
            widget.fg_stroke.color = legible(self.on_surface, fill);
        }
        visuals.override_text_color = None;
        visuals.selection.stroke.color = legible(self.on_surface, self.primary_container);
        let error = self.error.unwrap_or(match theme {
            Theme::Dark => Color32::from_rgb(240, 145, 137),
            Theme::Light => Color32::from_rgb(158, 32, 34),
        });
        visuals.error_fg_color = error;
        visuals
    }

    pub fn tab_text(self, active: bool) -> Color32 {
        if active {
            legible(self.on_secondary_container, self.secondary_container)
        } else {
            legible(self.on_surface_variant, self.surface_container)
        }
    }
}

fn contrast_ratio(a: Color32, b: Color32) -> f32 {
    fn luminance(c: Color32) -> f32 {
        let c = egui::Rgba::from(c);
        0.2126 * c.r() + 0.7152 * c.g() + 0.0722 * c.b()
    }
    let (a, b) = (luminance(a), luminance(b));
    (a.max(b) + 0.05) / (a.min(b) + 0.05)
}

pub(crate) fn legible(ink: Color32, fill: Color32) -> Color32 {
    if contrast_ratio(ink, fill) >= 4.5 {
        ink
    } else if contrast_ratio(Color32::BLACK, fill) >= 4.5 {
        Color32::BLACK
    } else {
        Color32::WHITE
    }
}

impl Colors {
    fn palette(&self, theme: Theme) -> Palette {
        let overrides = match theme {
            Theme::Dark => &self.dark,
            Theme::Light => &self.light,
        };
        let defaults = Palette::defaults(theme);
        let color = |value: Option<HexColor>, base| value.map_or(base, |value| value.0);
        Palette {
            primary: color(overrides.primary, defaults.primary),
            secondary: color(overrides.secondary, defaults.secondary),
            tertiary: color(overrides.tertiary, defaults.tertiary),
            outline: color(overrides.outline, defaults.outline),
            primary_container: color(overrides.primary_container, defaults.primary_container),
            secondary_container: color(overrides.secondary_container, defaults.secondary_container),
            on_secondary_container: color(
                overrides.on_secondary_container,
                defaults.on_secondary_container,
            ),
            surface: color(overrides.surface, defaults.surface),
            on_surface: color(overrides.on_surface, defaults.on_surface),
            on_surface_variant: color(overrides.on_surface_variant, defaults.on_surface_variant),
            surface_container_lowest: color(
                overrides.surface_container_lowest,
                defaults.surface_container_lowest,
            ),
            surface_container_low: color(
                overrides.surface_container_low,
                defaults.surface_container_low,
            ),
            surface_container: color(overrides.surface_container, defaults.surface_container),
            surface_container_high: color(
                overrides.surface_container_high,
                defaults.surface_container_high,
            ),
            surface_container_highest: color(
                overrides.surface_container_highest,
                defaults.surface_container_highest,
            ),
            error: overrides.error.map(|value| value.0),
        }
    }
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Side {
    Left,
    Right,
    Bottom,
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Clone, Copy, Default, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CommandTarget {
    #[default]
    Window,
    Shared,
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Terminal {
    pub side: Side,
    pub width_fraction: f32,
    pub resizable: bool,
    pub command_target: CommandTarget,
    animation_ms: Option<u16>,
    pub font_size: f32,
    pub toggle_key: Option<String>,
    pub shell: Option<String>,
    pub args: Vec<String>,
}

impl Default for Terminal {
    fn default() -> Self {
        Self {
            side: Side::Right,
            width_fraction: 0.44,
            resizable: false,
            command_target: CommandTarget::default(),
            animation_ms: None,
            font_size: 14.0,
            toggle_key: None,
            shell: None,
            args: Vec::new(),
        }
    }
}

impl Terminal {
    pub fn shortcut(&self) -> Result<Option<egui::KeyboardShortcut>, String> {
        self.toggle_key
            .as_deref()
            .filter(|key| !key.trim().is_empty())
            .map(parse_shortcut)
            .transpose()
    }
}

fn bare_escape(shortcut: egui::KeyboardShortcut) -> bool {
    shortcut.logical_key == egui::Key::Escape && shortcut.modifiers.is_none()
}

fn legacy_escape_commands() -> [Command; 3] {
    [
        Command::CancelDialog,
        Command::CloseSearch,
        Command::ToggleEditorTerminal,
    ]
}

fn parse_shortcut(text: &str) -> Result<egui::KeyboardShortcut, String> {
    let mut parts = text.split('+').map(str::trim);
    let key = parts
        .next_back()
        .and_then(egui::Key::from_name)
        .ok_or_else(|| format!("Invalid keyboard shortcut: {text}"))?;
    let mut modifiers = egui::Modifiers::NONE;
    for part in parts {
        match part {
            "Ctrl" => modifiers.ctrl = true,
            "Alt" => modifiers.alt = true,
            "Shift" => modifiers.shift = true,
            "Command" => modifiers.command = true,
            "Cmd" => modifiers.mac_cmd = true,
            _ => return Err(format!("Invalid keyboard modifier: {part}")),
        }
    }
    Ok(egui::KeyboardShortcut::new(modifiers, key))
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Interface {
    #[serde(alias = "show_toolbar")]
    pub show_sidebar: Option<bool>,
    pub show_start_actions: bool,
    #[serde(alias = "enable_tabs")]
    pub show_tabs: bool,
    #[serde(alias = "enable_line_numbers")]
    pub show_line_numbers: bool,
    pub show_line_number_divider: bool,
    #[serde(alias = "enable_syntax_highlighting")]
    pub syntax_highlighting: bool,
    pub syntax_max_bytes: usize,
    pub highlight_current_line: bool,
    #[serde(alias = "enable_status_bar")]
    pub show_status_bar: bool,
    pub status_bar_height: f32,
    pub status_bar_font_size: f32,
    pub show_file_icons: bool,
    pub file_icon_size: f32,
    pub show_tab_close_button: bool,
    pub show_external_file_changes: bool,
    pub enable_search_and_replace: bool,
    pub tab_height: f32,
    pub tab_max_chars: usize,
    pub tab_font_size: f32,
    pub tab_min_width: f32,
    #[serde(rename = "tab_new_button")]
    _legacy_tab_new_button: Option<bool>,
    pub editor_padding: i8,
}

impl Interface {
    pub fn highlight_syntax(&self, bytes: usize) -> bool {
        self.syntax_highlighting
            && bytes > 0
            && (self.syntax_max_bytes == 0 || bytes <= self.syntax_max_bytes)
    }
}

impl Default for Interface {
    fn default() -> Self {
        Self {
            show_sidebar: None,
            show_start_actions: true,
            show_tabs: false,
            show_line_numbers: false,
            show_line_number_divider: true,
            syntax_highlighting: false,
            syntax_max_bytes: 1048576,
            highlight_current_line: true,
            show_status_bar: false,
            status_bar_height: 26.0,
            status_bar_font_size: 12.0,
            show_file_icons: true,
            file_icon_size: 22.0,
            show_tab_close_button: false,
            show_external_file_changes: true,
            enable_search_and_replace: false,
            tab_height: 36.0,
            tab_max_chars: 28,
            tab_font_size: 12.0,
            tab_min_width: 96.0,
            _legacy_tab_new_button: None,
            editor_padding: 18,
        }
    }
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Clone, Copy, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TerminalAnimation {
    pub open_ms: u16,
    pub close_ms: u16,
    #[serde(alias = "easing")]
    pub direction: Direction,
    pub style: Style,
}

impl Default for TerminalAnimation {
    fn default() -> Self {
        Self {
            open_ms: 180,
            close_ms: 140,
            direction: Direction::Out,
            style: Style::Quadratic,
        }
    }
}

#[cfg_attr(test, derive(serde::Serialize))]
#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Animations {
    pub enabled: bool,
    pub terminal: Option<TerminalAnimation>,
    pub tabs: Animation,
    pub status_bar: Animation,
    pub line_numbers: Animation,
}

impl Default for Animations {
    fn default() -> Self {
        Self {
            enabled: false,
            terminal: None,
            tabs: Animation::default(),
            line_numbers: Animation::default(),
            status_bar: Animation {
                duration_ms: 100,
                direction: Direction::Out,
                style: Style::Linear,
            },
        }
    }
}

pub struct FileWatch {
    _watcher: RecommendedWatcher,
    changes: mpsc::Receiver<notify::Result<()>>,
    next_reload: Option<Instant>,
}

impl FileWatch {
    pub fn new(path: &Path, ctx: egui::Context) -> notify::Result<Self> {
        Self::watch(path, ctx, false)
    }

    pub fn watch_settings(path: &Path, ctx: egui::Context) -> notify::Result<Self> {
        Self::watch(path, ctx, true)
    }

    fn watch(path: &Path, ctx: egui::Context, include_settings: bool) -> notify::Result<Self> {
        let directory = path
            .parent()
            .ok_or_else(|| notify::Error::generic("File has no parent directory"))?;
        let filename = path.file_name().map(ToOwned::to_owned);
        let (sender, changes) = mpsc::channel();
        let mut watcher = notify::recommended_watcher(move |result: notify::Result<Event>| {
            let changed = result.map(|event| {
                event.need_rescan()
                    || (!matches!(event.kind, EventKind::Access(_))
                        && event.paths.iter().any(|path| {
                            path.file_name() == filename.as_deref()
                                || (include_settings
                                    && matches!(
                                        path.file_name().and_then(std::ffi::OsStr::to_str),
                                        Some("theme.toml" | "layout.toml")
                                    ))
                        }))
            });
            match changed {
                Ok(false) => return,
                Ok(true) => {
                    let _ = sender.send(Ok(()));
                }
                Err(error) => {
                    let _ = sender.send(Err(error));
                }
            }
            ctx.request_repaint();
        })?;
        watcher.watch(directory, RecursiveMode::NonRecursive)?;
        Ok(Self {
            _watcher: watcher,
            changes,
            next_reload: None,
        })
    }

    pub fn ready(&mut self, ctx: &egui::Context) -> notify::Result<bool> {
        let now = Instant::now();
        for change in self.changes.try_iter() {
            change?;
            self.next_reload = Some(now + Duration::from_millis(120));
        }
        if let Some(deadline) = self.next_reload {
            if deadline <= now {
                self.next_reload = None;
                return Ok(true);
            }
            ctx.request_repaint_after(deadline.duration_since(now));
        }
        Ok(false)
    }
}

pub fn installation_path() -> io::Result<PathBuf> {
    #[cfg(target_os = "linux")]
    if let Some(path) = env::var_os("APPIMAGE") {
        return Ok(path.into());
    }

    let executable = env::current_exe()?;
    #[cfg(target_os = "macos")]
    if let Some(bundle) = executable
        .ancestors()
        .find(|path| path.extension().is_some_and(|ext| ext == "app"))
    {
        return Ok(bundle.to_path_buf());
    }
    Ok(executable)
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn user_home() -> io::Result<PathBuf> {
    env::home_dir()
        .filter(|path| path.is_absolute())
        .ok_or_else(|| io::Error::other("Home directory is unavailable"))
}

impl Config {
    pub fn palette(&self) -> Palette {
        self.colors.palette(self.editor.theme)
    }

    pub fn terminal_dock(&self) -> crate::layout::TerminalDock {
        use crate::layout::{Dock, TerminalDock};
        self.layout
            .as_ref()
            .and_then(|layout| layout.terminal)
            .unwrap_or(TerminalDock {
                dock: match self.terminal.side {
                    Side::Left => Dock::Left,
                    Side::Right => Dock::Right,
                    Side::Bottom => Dock::Bottom,
                },
                fraction: self.terminal.width_fraction,
            })
    }

    pub fn path(_installation: &Path) -> io::Result<PathBuf> {
        #[cfg(windows)]
        return Ok(_installation.with_file_name("config.toml"));

        #[cfg(target_os = "linux")]
        {
            if let Some(directory) = env::var_os("XDG_CONFIG_HOME")
                .map(PathBuf::from)
                .filter(|path| path.is_absolute())
            {
                return Ok(directory.join("synth/config.toml"));
            }
            Ok(user_home()?.join(".config/synth/config.toml"))
        }

        #[cfg(target_os = "macos")]
        Ok(user_home()?.join("Library/Application Support/Synth/config.toml"))
    }

    pub fn ensure_file(path: &Path, installation: &Path) -> io::Result<()> {
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::other("File has no parent directory"))?;
        fs::create_dir_all(directory)?;
        let legacy = installation.with_file_name("config.toml");
        let default = DEFAULT_CONFIG.as_bytes();
        let theme = path.with_file_name("theme.toml");
        if !path.try_exists()? {
            if legacy != path && legacy.try_exists()? {
                Self::write_new(path, &fs::read(&legacy)?)?;
                let adjacent_theme = legacy.with_file_name("theme.toml");
                if adjacent_theme.try_exists()? {
                    Self::write_new(&theme, &fs::read(adjacent_theme)?)?;
                }
            } else {
                Self::write_new(path, default)?;
            }
        }
        if theme.try_exists()? {
            return Ok(());
        }
        let settings: toml::Table =
            toml::from_str(&fs::read_to_string(path)?).map_err(io::Error::other)?;
        let mode = settings
            .get("editor")
            .and_then(|editor| editor.get("theme"))
            .and_then(toml::Value::as_str);
        if mode.is_some() || settings.contains_key("colors") {
            let mode = mode.unwrap_or("dark");
            let mut migrated = toml::Table::new();
            migrated.insert("mode".into(), mode.into());
            if let Some(colors) = settings.get("colors").and_then(|colors| colors.get(mode)) {
                migrated.insert("palette".into(), colors.clone());
            }
            let source = toml::to_string_pretty(&migrated).map_err(io::Error::other)?;
            toml::from_str::<ThemeFile>(&source).map_err(io::Error::other)?;
            return Self::write_new(&theme, source.as_bytes());
        }
        Self::write_new(&theme, include_bytes!("../theme.toml"))
    }

    fn write_new(path: &Path, contents: &[u8]) -> io::Result<()> {
        use std::io::Write;
        let directory = path
            .parent()
            .ok_or_else(|| io::Error::other("Missing parent directory"))?;
        let mut output = tempfile::NamedTempFile::new_in(directory)?;
        output.write_all(contents)?;
        match output.persist_noclobber(path) {
            Ok(_) => Ok(()),
            Err(error) if error.error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
            Err(error) => Err(error.error),
        }
    }

    pub fn load(path: &Path) -> Result<(Self, Bindings), String> {
        let mut config = match fs::read_to_string(path) {
            Ok(source) => {
                Self::parse(&source).map_err(|error| format!("{}: {error}", path.display()))?
            }
            Err(error) => return Err(format!("{}: {}", path.display(), crate::io_message(&error))),
        };
        config
            .buttons
            .resolve(path.parent().unwrap_or_else(|| Path::new("")))
            .map_err(|error| format!("{}: {error}", path.display()))?;
        let theme_path = path.with_file_name("theme.toml");
        match fs::read_to_string(&theme_path) {
            Ok(source) => {
                let theme: ThemeFile = toml::from_str(&source)
                    .map_err(|error| format!("{}: {error}", theme_path.display()))?;
                config.editor.theme = theme.mode;
                match theme.mode {
                    Theme::Dark => config.colors.dark = theme.palette,
                    Theme::Light => config.colors.light = theme.palette,
                }
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(format!("{}: {error}", theme_path.display())),
        }
        let layout_path = path.with_file_name("layout.toml");
        let layout_source = match fs::read_to_string(&layout_path) {
            Ok(source) => {
                if config.layout.is_some() {
                    return Err(format!(
                        "Use [layout] in either {} or {}, with one layout active at a time",
                        path.display(),
                        layout_path.display(),
                    ));
                }
                let file: LayoutFile = toml::from_str(&source)
                    .map_err(|error| format!("{}: {error}", layout_path.display()))?;
                config.layout = Some(file.layout);
                layout_path.as_path()
            }
            Err(error) if error.kind() == io::ErrorKind::NotFound => path,
            Err(error) => return Err(format!("{}: {error}", layout_path.display())),
        };
        if let Some(layout) = &mut config.layout {
            layout
                .validate()
                .and_then(|()| {
                    layout.resolve_actions(layout_source.parent().unwrap_or_else(|| Path::new("")))
                })
                .map_err(|error| format!("{}: {error}", layout_source.display()))?;
        }
        let bindings = config
            .bindings(path)
            .map_err(|error| format!("{}: {error}", path.display()))?;
        if config.buttons.show_shortcuts {
            for button in config.buttons.actions.values_mut() {
                button.shortcut = bindings.iter().find_map(|(shortcut, action)| match action {
                    ShortcutAction::Synth(bound) if Some(bound) == button.command.as_ref() => {
                        Some(*shortcut)
                    }
                    _ => None,
                });
            }
        }
        Ok((config, bindings))
    }

    pub fn bindings(&self, path: &Path) -> Result<Bindings, String> {
        if self.keybinds.is_some() && self.keybindings.is_some() {
            return Err("Use only one of [keybinds] or [keybindings]".into());
        }
        let Some(configured) = self.keybinds.as_ref().or(self.keybindings.as_ref()) else {
            let Some(shortcut) = self.terminal.shortcut()? else {
                return Ok(Vec::new());
            };
            return Ok(if bare_escape(shortcut) {
                legacy_escape_commands()
                    .into_iter()
                    .map(|command| (shortcut, ShortcutAction::Synth(command)))
                    .collect()
            } else {
                vec![(shortcut, ShortcutAction::Synth(Command::ToggleTerminal))]
            });
        };
        let directory = path.parent().ok_or("File has no parent directory")?;
        let mut bindings = Vec::new();
        for (key, binding) in configured {
            let shortcut = parse_shortcut(key)?;
            if bindings.iter().any(|(existing, _)| *existing == shortcut) {
                return Err(format!("Duplicate shortcut: {key}"));
            }
            if binding.commands().is_empty() {
                return Err(format!("{key}: Expected at least one command"));
            }
            for text in binding.commands() {
                let text = text.trim();
                let words = shell_words::split(text);
                let internal = match &words {
                    Ok(words) => words.first().is_some_and(|program| program == "synth"),
                    Err(_) => text.split_whitespace().next() == Some("synth"),
                };
                if !internal {
                    let script = text.strip_prefix("shell:").unwrap_or(text).trim();
                    if script.is_empty() || script.contains('\0') {
                        return Err(format!("{key}: Expected a nonempty shell command"));
                    }
                    bindings.push((shortcut, ShortcutAction::Shell(script.to_owned())));
                    continue;
                }
                let words = words.map_err(|error| format!("{key}: {error}"))?;
                let args = &words[1..];
                let args = args.iter().map(Into::into).collect::<Vec<_>>();
                let command =
                    Command::parse(&args, directory).map_err(|error| format!("{key}: {error}"))?;
                if self.keybindings.is_some()
                    && bare_escape(shortcut)
                    && matches!(command, Command::ToggleTerminal)
                {
                    bindings.extend(
                        legacy_escape_commands()
                            .into_iter()
                            .map(|command| (shortcut, ShortcutAction::Synth(command))),
                    );
                } else {
                    bindings.push((shortcut, ShortcutAction::Synth(command)));
                }
            }
        }
        Ok(bindings)
    }

    pub fn terminal_animation(&self, opening: bool) -> Animation {
        let configured = self.animations.terminal.unwrap_or_else(|| {
            if let Some(duration) = self.terminal.animation_ms {
                TerminalAnimation {
                    open_ms: duration,
                    close_ms: duration,
                    ..Default::default()
                }
            } else {
                TerminalAnimation::default()
            }
        });
        Animation {
            duration_ms: if opening {
                configured.open_ms
            } else {
                configured.close_ms
            },
            direction: configured.direction,
            style: configured.style,
        }
    }

    fn parse(source: &str) -> Result<Self, String> {
        let config: Self = toml::from_str(source).map_err(|error| error.to_string())?;
        if !FONT_SIZE_RANGE.contains(&config.editor.font_size)
            || !FONT_SIZE_RANGE.contains(&config.terminal.font_size)
        {
            return Err("Font sizes must be between 8 and 48".into());
        }
        if !(0.15..=0.85).contains(&config.terminal.width_fraction) {
            return Err("terminal.width_fraction must be between 0.15 and 0.85".into());
        }
        if !(1..=16).contains(&config.editor.tab_size) {
            return Err("editor.tab_size must be between 1 and 16".into());
        }
        if !(16.0..=64.0).contains(&config.interface.status_bar_height)
            || !(8.0..=24.0).contains(&config.interface.status_bar_font_size)
        {
            return Err("Status bar height must be 16–64 and font size 8–24".into());
        }
        if config
            .editor
            .formatter
            .as_ref()
            .is_some_and(|command| command.trim().is_empty())
        {
            return Err("editor.formatter must be a nonempty command".into());
        }
        if !(28.0..=64.0).contains(&config.interface.tab_height) {
            return Err("interface.tab_height must be between 28 and 64".into());
        }
        if !(8..=128).contains(&config.interface.tab_max_chars) {
            return Err("interface.tab_max_chars must be between 8 and 128".into());
        }
        if !(14.0..=36.0).contains(&config.interface.file_icon_size) {
            return Err("interface.file_icon_size must be between 14 and 36".into());
        }
        if !(9.0..=20.0).contains(&config.interface.tab_font_size) {
            return Err("interface.tab_font_size must be between 9 and 20".into());
        }
        if !(60.0..=260.0).contains(&config.interface.tab_min_width) {
            return Err("interface.tab_min_width must be between 60 and 260".into());
        }
        if !(0..=64).contains(&config.interface.editor_padding) {
            return Err("interface.editor_padding must be between 0 and 64".into());
        }
        if config
            .terminal
            .shell
            .as_ref()
            .is_some_and(|shell| shell.trim().is_empty())
        {
            return Err("terminal.shell must name an executable".into());
        }
        if config.terminal.shell.is_none() && !config.terminal.args.is_empty() {
            return Err("terminal.args requires terminal.shell".into());
        }
        if config.keybinds.is_none() && config.keybindings.is_none() {
            config.terminal.shortcut()?;
        }
        if !(140.0..=640.0).contains(&config.workspace.explorer_width) {
            return Err("workspace.explorer_width must be between 140 and 640".into());
        }
        if !(72.0..=640.0).contains(&config.workspace.bottom_panel_height) {
            return Err("workspace.bottom_panel_height must be between 72 and 640".into());
        }
        config.cursor_trail.validate()?;
        Ok(config)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_template_covers_current_schema_and_theme() {
        use std::collections::BTreeSet;

        fn check(documented: &toml::Value, schema: impl serde::Serialize, compatibility: &[&str]) {
            let actual: BTreeSet<_> = documented.as_table().unwrap().keys().cloned().collect();
            let schema = serde_json::to_value(schema).unwrap();
            let expected: BTreeSet<_> = schema
                .as_object()
                .unwrap()
                .keys()
                .filter(|key| !compatibility.contains(&key.as_str()))
                .cloned()
                .collect();
            assert_eq!(actual, expected);
        }

        let inventory = DEFAULT_CONFIG
            .replace("# formatter =", "formatter =")
            .replace("# shell =", "shell =");
        let template: toml::Value = toml::from_str(&inventory).unwrap();
        let config = Config::parse(&inventory).unwrap();
        check(&template["editor"], config.editor, &["theme"]);
        check(
            &template["interface"],
            config.interface,
            &["tab_new_button"],
        );
        check(
            &template["terminal"],
            config.terminal,
            &["animation_ms", "toggle_key"],
        );
        check(&template["animations"], &config.animations, &[]);
        check(
            &template["animations"]["terminal"],
            config.animations.terminal.unwrap(),
            &[],
        );
        check(&template["animations"]["tabs"], config.animations.tabs, &[]);
        check(
            &template["animations"]["line_numbers"],
            config.animations.line_numbers,
            &[],
        );
        check(
            &template["animations"]["status_bar"],
            config.animations.status_bar,
            &[],
        );
        check(&template["cursor_trail"], config.cursor_trail, &[]);

        check(&template["workspace"], config.workspace, &[]);

        let theme_template = include_str!("../theme.toml");
        let theme: ThemeFile = toml::from_str(theme_template).unwrap();
        assert_eq!(
            serde_json::to_value(&theme.palette).unwrap()["primary"],
            "#DE916D"
        );
        let inventory = theme_template.replace("# error =", "error =");
        let parsed: ThemeFile = toml::from_str(&inventory).unwrap();
        let inventory: toml::Value = toml::from_str(&inventory).unwrap();
        check(
            &inventory["palette"],
            &parsed.palette,
            &[
                "decoration_accent_1",
                "decoration_accent_2",
                "decoration_accent_3",
            ],
        );
    }

    #[test]
    fn retired_matugen_table_does_not_override_the_theme() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[matugen]\nenabled = true").unwrap();
        fs::write(
            path.with_file_name("theme.toml"),
            "mode = 'light'\n[palette]\nprimary = '#995511'",
        )
        .unwrap();
        fs::write(
            path.with_file_name("matugen.toml"),
            "[light]\nprimary = '#112233'",
        )
        .unwrap();

        let (config, _) = Config::load(&path).unwrap();
        assert!(config.editor.theme == Theme::Light);
        assert_eq!(
            config.palette().primary,
            Color32::from_rgb(0x99, 0x55, 0x11)
        );
    }

    #[test]
    fn buttons_remain_legible_in_dark_and_light_themes() {
        for theme in [Theme::Light, Theme::Dark] {
            let palette = Palette::defaults(theme);
            let visuals = palette.visuals(theme);
            for widget in [
                visuals.widgets.inactive,
                visuals.widgets.hovered,
                visuals.widgets.active,
                visuals.widgets.open,
            ] {
                assert!(contrast_ratio(widget.fg_stroke.color, widget.weak_bg_fill) >= 4.5);
            }
            assert!(
                contrast_ratio(visuals.selection.stroke.color, palette.primary_container) >= 4.5
            );
            assert!(contrast_ratio(palette.tab_text(true), palette.secondary_container) >= 4.5);
        }
    }

    #[test]
    fn terminal_dock_is_independent_of_panel_tabs() {
        let config =
            Config::parse("[terminal]\nside = 'right'\n[workspace]\npanel_tabs = true").unwrap();
        assert!(matches!(
            config.terminal_dock().dock,
            crate::layout::Dock::Right
        ));
        let config = Config::parse("[terminal]\nside = 'bottom'\n").unwrap();
        assert!(matches!(
            config.terminal_dock().dock,
            crate::layout::Dock::Bottom
        ));
    }

    #[test]
    fn legacy_interface_visibility_keys_are_still_accepted() {
        let config = Config::parse(
            "[interface]\nenable_tabs = true\nenable_line_numbers = true\nenable_syntax_highlighting = true\nenable_status_bar = true",
        ).unwrap();
        assert!(config.interface.show_tabs);
        assert!(config.interface.show_line_numbers);
        assert!(config.interface.show_line_number_divider);
        assert!(config.interface.syntax_highlighting);
        assert!(config.interface.show_status_bar);
    }

    #[test]
    fn imports_theme_and_preserves_legacy_settings() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let installation = dir.path().join("synth");
        let theme = path.with_file_name("theme.toml");
        let original = "[editor]\ntheme='light'\n[colors.light]\ntext_fg='#123456'";
        fs::write(&path, original).unwrap();
        Config::ensure_file(&path, &installation).unwrap();
        assert!(theme.is_file());
        assert_eq!(
            Config::load(&path).unwrap().0.palette().on_surface,
            Color32::from_rgb(18, 52, 86)
        );
        fs::write(&theme, "mode='dark'\n[palette]\naccent='#123456'").unwrap();
        Config::ensure_file(&path, &installation).unwrap();
        let palette = Config::load(&path).unwrap().0.palette();
        assert_eq!(palette.primary, Color32::from_rgb(18, 52, 86));
        assert_eq!(
            palette.on_surface,
            Palette::defaults(Theme::Dark).on_surface
        );
        fs::write(&theme, "accent='wrong'").unwrap();
        assert!(Config::load(&path).err().unwrap().contains("theme.toml"));
        assert_eq!(fs::read_to_string(path).unwrap(), original);
    }

    #[test]
    fn bundled_config_uses_default_preferences_and_shortcuts() {
        let config = Config::parse(include_str!("../config.toml")).unwrap();
        assert!(matches!(config.terminal.side, Side::Right));
        assert!(matches!(
            config.terminal.command_target,
            CommandTarget::Window
        ));
        assert!(config.animations.enabled);
        assert_eq!(config.cursor_trail.target, cursor_trail::Target::Both);
        assert!(config.editor.wrap_lines);
        assert!(config.editor.recover_unsaved_documents);
        assert!(config.interface.enable_search_and_replace);
        assert!(!config.interface.show_tabs);
        assert!(!config.interface.show_line_number_divider);
        assert_eq!(config.interface.file_icon_size, 14.0);
        assert_eq!(config.interface.editor_padding, 0);
        assert!(config.workspace.explorer_resizable);
        assert!(!config.workspace.explorer);
        assert!(config.workspace.language);
        assert!(config.interface.show_line_numbers);
        assert!(config.interface.syntax_highlighting);
        assert!(config.interface.show_status_bar);
        let bindings = config.bindings(Path::new("/tmp/config.toml")).unwrap();
        assert!(bindings.iter().any(|(shortcut, command)| *shortcut
            == egui::KeyboardShortcut::new(egui::Modifiers::NONE, egui::Key::Escape)
            && matches!(
                command,
                ShortcutAction::Synth(Command::ToggleEditorTerminal)
            )));
        assert!(bindings.iter().any(|(shortcut, command)| *shortcut
            == egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::Escape)
            && matches!(command, ShortcutAction::Synth(Command::HideTerminal))));
        for (modifiers, key, expected) in [
            (egui::Modifiers::CTRL, egui::Key::S, Command::Save),
            (
                egui::Modifiers::CTRL | egui::Modifiers::SHIFT,
                egui::Key::S,
                Command::SaveAll,
            ),
            (egui::Modifiers::CTRL, egui::Key::N, Command::New),
        ] {
            assert!(bindings.iter().any(|(shortcut, command)| {
                *shortcut == egui::KeyboardShortcut::new(modifiers, key)
                    && matches!(command, ShortcutAction::Synth(command) if std::mem::discriminant(command) == std::mem::discriminant(&expected))
            }));
        }
    }

    #[test]
    fn buttons_validate_commands_and_protect_external_edits() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let source = r##"[buttons]
sidebar = ["custom", "save"]
[buttons.items.custom]
label = "Сохранить всё"
glyph = "S"
color = "#4080ff"
command = "synth saveall"
"##;
        fs::write(&path, source).unwrap();
        let (config, _) = Config::load(&path).unwrap();
        let buttons = config.buttons;
        let custom = &buttons.actions["custom"];
        assert_eq!(custom.command, Some(Command::SaveAll));
        assert_eq!(custom.glyph.as_deref(), Some("S"));
        assert_eq!(custom.color, Some(Color32::from_rgb(64, 128, 255)));
        let reversed = vec!["save".to_owned(), "custom".to_owned()];
        let updated = buttons
            .edit(source, ButtonGroup::Sidebar, &reversed, directory.path())
            .unwrap();
        assert!(updated.contains("Сохранить всё"));
        assert!(
            buttons
                .edit(&updated, ButtonGroup::Sidebar, &[], directory.path())
                .is_err()
        );
        for invalid in [
            source.replace("saveall", "unknown"),
            source.replace("custom", "goto"),
            source.replace("save\"", "missing\""),
        ] {
            fs::write(&path, invalid).unwrap();
            assert!(Config::load(&path).is_err());
        }
    }

    #[test]
    fn first_launch_creates_config_and_theme_and_preserves_user_changes() {
        let workspace = tempfile::tempdir().unwrap();
        let installation = workspace.path().join("synth");
        let path = workspace.path().join("settings/config.toml");
        let theme = path.with_file_name("theme.toml");
        assert!(Config::load(&path).is_err());

        Config::ensure_file(&path, &installation).unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            include_str!("../config.toml")
        );
        assert_eq!(
            fs::read_to_string(&theme).unwrap(),
            include_str!("../theme.toml")
        );
        let bindings = Config::load(&path).unwrap().1;
        assert_eq!(bindings.len(), 25);
        assert!(bindings.iter().any(|(shortcut, action)| {
            *shortcut == egui::KeyboardShortcut::new(egui::Modifiers::SHIFT, egui::Key::Enter)
                && matches!(action, ShortcutAction::Synth(Command::SearchPrevious))
        }));

        let custom_theme = "mode = 'light'";
        fs::write(&theme, custom_theme).unwrap();
        fs::write(&path, "[keybindings]").unwrap();
        Config::ensure_file(&path, &installation).unwrap();
        assert_eq!(fs::read_to_string(theme).unwrap(), custom_theme);
        assert!(Config::load(&path).unwrap().1.is_empty());
    }

    #[test]
    fn search_shortcut_uses_the_configured_table() {
        let path = Path::new("config.toml");
        let empty =
            Config::parse("[interface]\nenable_search_and_replace=true\n[keybindings]").unwrap();
        assert!(empty.bindings(path).unwrap().is_empty());
        let custom = Config::parse("[interface]\nenable_search_and_replace=true\n[keybindings]\n'Alt+F'='synth search toggle'").unwrap();
        let bindings = custom.bindings(path).unwrap();
        assert_eq!(bindings.len(), 1);
        assert_eq!(
            bindings[0].0,
            egui::KeyboardShortcut::new(egui::Modifiers::ALT, egui::Key::F)
        );
        assert!(matches!(
            bindings[0].1,
            ShortcutAction::Synth(Command::ToggleSearch)
        ));
    }

    #[test]
    fn external_keybinds_preserve_shell_syntax() {
        let settings = Config::parse(
            r#"
[keybinds]
F7 = ['synth search next', "printf '%s' 'hello world' > out.txt"]
F8 = 'shell: synth properties | cat'
"#,
        )
        .unwrap();
        let bindings = settings.bindings(Path::new("config.toml")).unwrap();
        assert!(matches!(
            bindings[0].1,
            ShortcutAction::Synth(Command::SearchNext)
        ));
        assert!(
            matches!(&bindings[1].1, ShortcutAction::Shell(script) if script == "printf '%s' 'hello world' > out.txt")
        );
        assert!(
            matches!(&bindings[2].1, ShortcutAction::Shell(script) if script == "synth properties | cat")
        );
        assert!(
            Config::parse("[keybinds]\nF7='shell:'")
                .unwrap()
                .bindings(Path::new("config.toml"))
                .is_err()
        );
        assert!(
            Config::parse("[keybinds]\nF7='synth typo'")
                .unwrap()
                .bindings(Path::new("config.toml"))
                .is_err()
        );
    }

    #[test]
    fn keybinds_keep_contextual_fallbacks_in_order() {
        let path = Path::new("config.toml");
        let config = Config::parse(
            "[keybinds]\nF7 = ['synth dialog cancel', 'synth search close', 'synth terminal toggle-edit']",
        ).unwrap();
        let bindings = config.bindings(path).unwrap();
        let commands: Vec<_> = bindings.into_iter().map(|(_, cmd)| cmd).collect();
        assert!(matches!(
            &commands[..],
            [
                ShortcutAction::Synth(Command::CancelDialog),
                ShortcutAction::Synth(Command::CloseSearch),
                ShortcutAction::Synth(Command::ToggleEditorTerminal)
            ]
        ));
        assert!(
            Config::parse("[keybinds]\n[keybindings]")
                .unwrap()
                .bindings(path)
                .is_err()
        );
        assert!(
            Config::parse("[keybinds]\nF7 = []")
                .unwrap()
                .bindings(path)
                .is_err()
        );
    }

    #[test]
    fn inactive_legacy_shortcut_does_not_break_keybinds() {
        let source = "[terminal]\ntoggle_key='UnknownKey'\n[keybinds]\nF7='synth new'";
        let config = Config::parse(source).unwrap();
        assert_eq!(config.bindings(Path::new("config.toml")).unwrap().len(), 1);
    }

    #[test]
    fn shortcut_can_be_changed_or_disabled() {
        let changed = Config::parse("[terminal]\ntoggle_key = 'Ctrl+F2'").unwrap();
        assert_eq!(
            changed.terminal.shortcut().unwrap(),
            Some(egui::KeyboardShortcut::new(
                egui::Modifiers::CTRL,
                egui::Key::F2
            ))
        );
        let disabled = Config::parse("[terminal]\ntoggle_key = ''").unwrap();
        assert_eq!(disabled.terminal.shortcut().unwrap(), None);
    }

    #[test]
    fn invalid_terminal_settings_are_reported() {
        assert!(Config::parse("[terminal]\nwidth_fraction = 1.0").is_err());
        assert!(Config::parse("[terminal]\ntoggle_key = 'Hyper+X'").is_err());
    }

    #[test]
    fn interface_layout_limits_are_validated() {
        assert!(Config::parse("[interface]\ntab_height = 24.0").is_err());
        assert!(Config::parse("[interface]\ntab_max_chars = 0").is_err());
        assert!(Config::parse("[interface]\neditor_padding = 65").is_err());
        let config =
            Config::parse("[interface]\ntab_height = 42.0\ntab_max_chars = 32\neditor_padding = 8")
                .unwrap();
        assert_eq!(config.interface.tab_height, 42.0);
        assert_eq!(config.interface.tab_max_chars, 32);
        assert_eq!(config.interface.editor_padding, 8);
    }

    #[test]
    fn dark_palette_matches_tab_reference() {
        let dark = Palette::defaults(Theme::Dark);
        let light = Palette::defaults(Theme::Light);
        assert_eq!(dark.surface_container, Color32::from_rgb(41, 41, 39));
        assert_eq!(dark.secondary_container, Color32::from_rgb(52, 51, 47));
        assert_eq!(dark.surface_container_lowest, Color32::from_rgb(28, 29, 28));
        assert_eq!(dark.surface_container_high, Color32::from_rgb(41, 41, 39));
        assert_ne!(light.surface_container, dark.surface_container);
    }

    #[test]
    fn palette_overrides_are_partial_and_theme_specific() {
        let config = Config::parse(
            "[colors.dark]\neditor_bg = '#12A0ef'\ntab_inactive_fg = '#000000'\n[colors.light]\neditor_bg = '#445566'",
        )
        .unwrap();
        let dark = config.colors.palette(Theme::Dark);
        let light = config.colors.palette(Theme::Light);
        assert_eq!(dark.surface, Color32::from_rgb(18, 160, 239));
        assert_eq!(dark.on_surface_variant, Color32::BLACK);
        assert_eq!(
            dark.surface_container_lowest,
            Palette::defaults(Theme::Dark).surface_container_lowest
        );
        assert_eq!(light.surface, Color32::from_rgb(68, 85, 102));
        assert_eq!(
            light.on_surface_variant,
            Palette::defaults(Theme::Light).on_surface_variant
        );
    }

    #[test]
    fn color_roles_accept_legacy_aliases() {
        let aliases = [
            ("primary", &["accent"][..]),
            ("secondary", &["syntax_string"]),
            ("tertiary", &["syntax_literal"]),
            ("outline", &["syntax_comment"]),
            ("primary_container", &["selection_bg", "selection"]),
            (
                "secondary_container",
                &["tab_active_bg", "active_tab_background"],
            ),
            (
                "on_secondary_container",
                &["tab_active_fg", "tab_text_active"],
            ),
            ("surface", &["editor_bg", "editor_background"]),
            ("on_surface", &["text_fg", "foreground"]),
            (
                "on_surface_variant",
                &["tab_inactive_fg", "tab_text_inactive"],
            ),
            (
                "surface_container_lowest",
                &["terminal_bg", "terminal_background"],
            ),
            ("surface_container_low", &["current_line"]),
            ("surface_container", &["tab_bar_bg", "tabs_background"]),
            (
                "surface_container_high",
                &["status_bar_bg", "status_background"],
            ),
            (
                "surface_container_highest",
                &["surface_bg", "muted_surface"],
            ),
        ];
        for (role, legacy_names) in aliases {
            let current = format!("[colors.dark]\n{role} = '#123ABC'");
            let palette = Config::parse(&current).unwrap().palette();
            assert_ne!(palette, Palette::defaults(Theme::Dark), "{role}");
            for legacy in legacy_names {
                let old = Config::parse(&format!("[colors.dark]\n{legacy} = '#123ABC'"))
                    .unwrap()
                    .palette();
                assert_eq!(old, palette, "{legacy}");
                let duplicate = format!("{current}\n{legacy} = '#654321'");
                assert!(Config::parse(&duplicate).is_err(), "{legacy} and {role}");
            }
        }
    }

    #[test]
    fn legacy_decoration_colors_remain_accepted_and_unused() {
        let baseline = Config::parse("[colors.dark]").unwrap().palette();
        let legacy = Config::parse(
            "[colors.dark]\nwindow_dot_red = '#010203'\nwindow_dot_yellow = '#040506'\nwindow_dot_green = '#070809'",
        )
        .unwrap()
        .palette();
        let recent = Config::parse(
            "[colors.dark]\ndecoration_accent_1 = '#010203'\ndecoration_accent_2 = '#040506'\ndecoration_accent_3 = '#070809'",
        )
        .unwrap()
        .palette();
        assert_eq!(baseline.surface, legacy.surface);
        assert_eq!(baseline.surface, recent.surface);
        assert_eq!(baseline.surface_container, legacy.surface_container);
        assert_eq!(baseline.surface_container, recent.surface_container);
    }

    #[test]
    fn invalid_hex_colors_are_rejected() {
        assert!(Config::parse("[colors.dark]\neditor_bg = '#+abcde'").is_err());
        for color in ["'123456'", "'#12345'", "'#GG0000'", "'#12345678'", "42"] {
            let source = format!("[colors.dark]\neditor_bg = {color}");
            assert!(Config::parse(&source).is_err(), "{color}");
        }
        assert!(Config::parse("[colors.dark]\nunknown = '#010203'").is_err());
        assert!(Config::parse("[colors.unknown]").is_err());
    }

    #[test]
    fn bundled_theme_preserves_the_default_dark_palette() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        Config::ensure_file(&path, &dir.path().join("synth")).unwrap();
        let (config, _) = Config::load(&path).unwrap();
        assert_eq!(config.palette(), Palette::defaults(Theme::Dark));
    }

    #[test]
    fn theme_file_applies_color_roles_over_mode_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        fs::write(&path, "[colors.light]\non_surface = '#010203'").unwrap();
        fs::write(
            path.with_file_name("theme.toml"),
            r##"mode = "light"

[palette]
primary = "#123456"
secondary = "#345678"
tertiary = "#56789A"
primary_container = "#ABCDEF"
error = "#9A5678"
"##,
        )
        .unwrap();

        let (config, _) = Config::load(&path).unwrap();
        let palette = config.palette();
        let defaults = Palette::defaults(Theme::Light);
        assert_eq!(palette.primary, Color32::from_rgb(18, 52, 86));
        assert_eq!(palette.secondary, Color32::from_rgb(52, 86, 120));
        assert_eq!(palette.tertiary, Color32::from_rgb(86, 120, 154));
        assert_eq!(palette.surface, defaults.surface);
        assert_eq!(palette.on_surface, defaults.on_surface);
        let visuals = palette.visuals(config.editor.theme);
        assert_eq!(visuals.text_cursor.stroke.color, palette.primary);
        assert_eq!(visuals.selection.bg_fill, Color32::from_rgb(171, 205, 239));
        assert_eq!(visuals.error_fg_color, Color32::from_rgb(154, 86, 120));
    }

    #[test]
    fn legacy_new_tab_button_setting_does_not_change_the_interface() {
        let old_config = Config::parse("[interface]\ntab_new_button = true").unwrap();
        let new_config = Config::parse("[interface]").unwrap();
        assert_eq!(
            old_config.interface.tab_height,
            new_config.interface.tab_height
        );
        assert_eq!(
            old_config.interface.tab_min_width,
            new_config.interface.tab_min_width
        );
        assert!(Config::parse("[interface]\ntab_new_button = false").is_ok());
    }

    #[test]
    fn configurable_tab_dimensions_validate() {
        assert!(Config::parse("[interface]\ntab_font_size = 8.0").is_err());
        assert!(Config::parse("[interface]\ntab_min_width = 40.0").is_err());
        let config =
            Config::parse("[interface]\ntab_font_size = 13.0\ntab_min_width = 120.0").unwrap();
        assert_eq!(config.interface.tab_font_size, 13.0);
        assert_eq!(config.interface.tab_min_width, 120.0);
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ButtonGroup {
    Sidebar,
    Footer,
    Start,
    Tabs,
    Panel,
    Menu,
}

impl ButtonGroup {
    pub const ALL: [Self; 6] = [
        Self::Sidebar,
        Self::Footer,
        Self::Start,
        Self::Tabs,
        Self::Panel,
        Self::Menu,
    ];

    pub fn key(self) -> &'static str {
        match self {
            Self::Sidebar => "sidebar",
            Self::Footer => "footer",
            Self::Start => "start",
            Self::Tabs => "tabs",
            Self::Panel => "panel",
            Self::Menu => "menu",
        }
    }

    pub fn accepts(self, id: &str) -> bool {
        match id {
            "menu" => matches!(self, Self::Sidebar | Self::Footer),
            "separator" => matches!(self, Self::Sidebar | Self::Footer | Self::Menu),
            "goto" | "text_size" => self == Self::Menu,
            _ => true,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct ButtonOverride {
    label: Option<String>,
    tooltip: Option<String>,
    icon: Option<workspace::UiIcon>,
    glyph: Option<String>,
    color: Option<HexColor>,
    command: Option<String>,
    hidden: bool,
}

pub struct Button {
    pub label: String,
    pub shortcut: Option<egui::KeyboardShortcut>,
    pub tooltip: Option<String>,
    pub icon: workspace::UiIcon,
    pub glyph: Option<String>,
    pub color: Option<Color32>,
    pub command: Option<Command>,
    pub hidden: bool,
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Buttons {
    pub sidebar: Vec<String>,
    pub footer: Vec<String>,
    pub start: Vec<String>,
    pub tabs: Vec<String>,
    pub panel: Vec<String>,
    pub menu: Vec<String>,
    pub size: f32,
    pub icon_size: f32,
    pub spacing: f32,
    pub rounding: u8,
    pub show_labels: bool,
    pub show_shortcuts: bool,
    items: BTreeMap<String, ButtonOverride>,
    #[serde(skip)]
    pub actions: BTreeMap<String, Button>,
}

impl Default for Buttons {
    fn default() -> Self {
        use crate::command::{ActivityView, PanelView, ViewOption};
        use crate::workspace::UiIcon as Icon;
        use Command::*;
        let list = |names: &str| names.split_whitespace().map(str::to_owned).collect();
        let mut actions = BTreeMap::new();
        for (id, label, icon, command) in [
            ("menu", "Main menu", Icon::Menu, None),
            ("new", "New file", Icon::Add, Some(New)),
            ("open", "Open file", Icon::QuickFile, Some(OpenDialog)),
            (
                "folder",
                "Open folder",
                Icon::FolderOpen,
                Some(OpenFolderDialog),
            ),
            ("save", "Save", Icon::Save, Some(Save)),
            ("save_all", "Save all", Icon::Save, Some(SaveAll)),
            (
                "close",
                "Close tab",
                Icon::Close,
                Some(Close { discard: false }),
            ),
            ("reopen", "Reopen closed tab", Icon::Clock, Some(Reopen)),
            ("previous", "Previous tab", Icon::Left, Some(PreviousTab)),
            ("next", "Next tab", Icon::Right, Some(NextTab)),
            (
                "explorer",
                "Explorer",
                Icon::Folder,
                Some(Activity(ActivityView::Explorer)),
            ),
            (
                "outline",
                "Outline",
                Icon::Outline,
                Some(Activity(ActivityView::Outline)),
            ),
            (
                "source_control",
                "Source control",
                Icon::Branch,
                Some(Activity(ActivityView::SourceControl)),
            ),
            (
                "timeline",
                "Timeline",
                Icon::Clock,
                Some(Activity(ActivityView::Timeline)),
            ),
            (
                "search",
                "Find and replace",
                Icon::Search,
                Some(ToggleSearch),
            ),
            (
                "quick_open",
                "Quick open",
                Icon::FileSearch,
                Some(QuickOpen),
            ),
            (
                "palette",
                "Command palette",
                Icon::Keyboard,
                Some(OpenPalette),
            ),
            (
                "terminal",
                "Terminal",
                Icon::TerminalPrompt,
                Some(ToggleTerminal),
            ),
            (
                "output",
                "Output",
                Icon::Outline,
                Some(Panel(PanelView::Output)),
            ),
            (
                "problems",
                "Problems",
                Icon::Alert,
                Some(Panel(PanelView::Problems)),
            ),
            (
                "settings",
                "Edit settings",
                Icon::Settings,
                Some(ConfigEdit),
            ),
            (
                "reload_settings",
                "Restore saved settings",
                Icon::Settings,
                Some(ConfigReload),
            ),
            (
                "duplicate",
                "Duplicate line",
                Icon::Copy,
                Some(DuplicateLine),
            ),
            ("format", "Format document", Icon::Outline, Some(Format)),
            ("wrap", "Word wrap", Icon::Wrap, Some(ToggleWrap)),
            (
                "numbers",
                "Line numbers",
                Icon::Outline,
                Some(View(ViewOption::Numbers)),
            ),
            (
                "highlight",
                "Highlight current line",
                Icon::Outline,
                Some(View(ViewOption::Highlight)),
            ),
            ("tabs", "Tabs", Icon::Split, Some(View(ViewOption::Tabs))),
            (
                "status",
                "Status bar",
                Icon::Outline,
                Some(View(ViewOption::Status)),
            ),
            (
                "minimap",
                "Minimap",
                Icon::Split,
                Some(View(ViewOption::Minimap)),
            ),
            (
                "focus",
                "Focus mode",
                Icon::Focus,
                Some(View(ViewOption::Focus)),
            ),
            (
                "animations",
                "Animations",
                Icon::Clock,
                Some(View(ViewOption::Animations)),
            ),
            (
                "larger",
                "Larger text",
                Icon::Add,
                Some(View(ViewOption::Larger)),
            ),
            (
                "smaller",
                "Smaller text",
                Icon::Minus,
                Some(View(ViewOption::Smaller)),
            ),
            (
                "split_right",
                "Split right",
                Icon::Split,
                Some(Split(false)),
            ),
            ("split_down", "Split down", Icon::Down, Some(Split(true))),
            ("close_pane", "Close pane", Icon::Close, Some(SplitClose)),
        ] {
            actions.insert(
                id.to_owned(),
                Button {
                    label: label.into(),
                    tooltip: None,
                    shortcut: None,
                    icon,
                    glyph: None,
                    color: None,
                    command,
                    hidden: false,
                },
            );
        }
        Self {
            sidebar: list(
                "menu new open save separator explorer search quick_open source_control timeline outline",
            ),
            footer: list("palette terminal focus settings"),
            start: Vec::new(),
            panel: list("problems output terminal"),
            tabs: Vec::new(),
            menu: list(
                "new open folder save save_all close reopen separator search duplicate format goto separator wrap numbers highlight tabs status minimap focus animations text_size separator split_right split_down close_pane settings reload_settings",
            ),
            size: 36.0,
            icon_size: 21.0,
            spacing: 4.0,
            rounding: 7,
            show_labels: false,
            show_shortcuts: true,
            items: BTreeMap::new(),
            actions,
        }
    }
}

impl Buttons {
    pub fn group(&self, group: ButtonGroup) -> &[String] {
        match group {
            ButtonGroup::Sidebar => &self.sidebar,
            ButtonGroup::Footer => &self.footer,
            ButtonGroup::Start => &self.start,
            ButtonGroup::Tabs => &self.tabs,
            ButtonGroup::Panel => &self.panel,
            ButtonGroup::Menu => &self.menu,
        }
    }

    fn resolve(&mut self, directory: &Path) -> Result<(), String> {
        if !(24.0..=64.0).contains(&self.size)
            || !(10.0..=self.size).contains(&self.icon_size)
            || !(0.0..=24.0).contains(&self.spacing)
            || self.rounding > 32
        {
            return Err(
                "buttons: size 24–64, icon_size 10–size, spacing 0–24, rounding 0–32".into(),
            );
        }
        for (id, item) in std::mem::take(&mut self.items) {
            if id.trim().is_empty() || matches!(id.as_str(), "separator" | "goto" | "text_size") {
                return Err(format!("buttons.items: invalid or reserved name {id:?}"));
            }
            if item.glyph.is_some() && item.icon.is_some() {
                return Err(format!("buttons.items.{id}: choose either icon or glyph"));
            }
            let button = self.actions.entry(id.clone()).or_insert_with(|| Button {
                label: id.clone(),
                icon: workspace::UiIcon::More,
                command: None,
                glyph: None,
                tooltip: None,
                shortcut: None,
                color: None,
                hidden: false,
            });
            if let Some(command) = item.command {
                button.command = Some(
                    Command::parse_button(&command, directory)
                        .map_err(|error| format!("buttons.items.{id}.command: {error}"))?,
                );
            }
            if button.command.is_none() && id != "menu" {
                return Err(format!("buttons.items.{id}: missing command"));
            }
            if let Some(label) = item.label {
                button.label = label;
            }
            if let Some(icon) = item.icon {
                button.icon = icon;
            }
            button.glyph = item.glyph;
            button.color = item.color.map(|color| color.0);
            button.tooltip = item.tooltip;
            button.hidden = item.hidden;
        }
        for group in ButtonGroup::ALL {
            for id in self.group(group) {
                if !group.accepts(id)
                    || !(self.actions.contains_key(id)
                        || matches!(id.as_str(), "separator" | "goto" | "text_size"))
                {
                    return Err(format!(
                        "buttons.{}: unknown or misplaced button {id:?}",
                        group.key()
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn edit(
        &self,
        source: &str,
        group: ButtonGroup,
        names: &[String],
        directory: &Path,
    ) -> Result<String, String> {
        let mut current = Config::parse(source)?.buttons;
        current.resolve(directory)?;
        if current.group(group) != self.group(group) {
            return Err("Buttons changed on disk. Reload settings first.".into());
        }
        let mut file = source
            .parse::<toml_edit::DocumentMut>()
            .map_err(|e| e.to_string())?;
        if !file.contains_key("buttons") {
            file["buttons"] = toml_edit::Item::Table(toml_edit::Table::new());
        }
        let table = file["buttons"]
            .as_table_like_mut()
            .ok_or("Expected a buttons table")?;
        let array = names
            .iter()
            .map(String::as_str)
            .collect::<toml_edit::Array>();
        table.insert(group.key(), toml_edit::value(array));
        let updated = file.to_string();
        Config::parse(&updated)?.buttons.resolve(directory)?;
        Ok(updated)
    }
}
