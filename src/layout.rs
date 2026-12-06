use std::{collections::BTreeMap, path::Path};

use eframe::egui::{self, Align, FontId, ScrollArea, Ui};
use serde::Deserialize;

use crate::{
    command::Command,
    config::{Config, HexColor},
    document::{Document, Documents},
    editor,
    workspace::{Feature, Workspace},
};

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct Layout {
    pub panels: Vec<Panel>,
    pub terminal: Option<TerminalDock>,
    pub tabs: TabStyle,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Dock {
    Top,
    Bottom,
    Left,
    Right,
}

impl Dock {
    pub fn horizontal(self) -> bool {
        matches!(self, Self::Top | Self::Bottom)
    }

    pub fn span(self, rect: egui::Rect) -> f32 {
        if self.horizontal() {
            rect.height()
        } else {
            rect.width()
        }
    }

    pub fn show(
        self,
        ctx: &egui::Context,
        id: egui::Id,
        size: f32,
        frame: egui::Frame,
        separator: bool,
        contents: impl FnOnce(&mut Ui),
    ) {
        self.show_sized(ctx, id, size, frame, separator, None, contents);
    }

    pub fn show_sized(
        self,
        ctx: &egui::Context,
        id: egui::Id,
        size: f32,
        frame: egui::Frame,
        separator: bool,
        resize: Option<std::ops::RangeInclusive<f32>>,
        contents: impl FnOnce(&mut Ui),
    ) {
        let fill = |ui: &mut Ui| {
            if self.horizontal() {
                ui.set_min_height(ui.max_rect().height());
            } else {
                ui.set_min_width(ui.max_rect().width());
            }
            contents(ui);
        };
        match self {
            Self::Top | Self::Bottom => {
                let panel = match self {
                    Self::Top => egui::TopBottomPanel::top(id),
                    _ => egui::TopBottomPanel::bottom(id),
                }
                .show_separator_line(separator)
                .frame(frame);
                let panel = if let Some(range) = resize {
                    panel
                        .resizable(true)
                        .default_height(size)
                        .height_range(range)
                } else {
                    panel.resizable(false).exact_height(size)
                };
                panel.show(ctx, fill);
            }
            Self::Left | Self::Right => {
                let panel = match self {
                    Self::Left => egui::SidePanel::left(id),
                    _ => egui::SidePanel::right(id),
                }
                .show_separator_line(separator)
                .frame(frame);
                let panel = if let Some(range) = resize {
                    panel.resizable(true).default_width(size).width_range(range)
                } else {
                    panel.resizable(false).exact_width(size)
                };
                panel.show(ctx, fill);
            }
        }
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct TerminalDock {
    pub dock: Dock,
    pub fraction: f32,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Panel {
    id: String,
    dock: Dock,
    size: f32,
    #[serde(default)]
    resizable: bool,
    #[serde(default)]
    style: PanelStyle,
    widgets: Vec<Widget>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Alignment {
    Start,
    Center,
    End,
}

impl Alignment {
    fn offset(self, free: f32) -> f32 {
        match self {
            Self::Start => 0.0,
            Self::Center => free / 2.0,
            Self::End => free,
        }
    }
}

#[derive(Deserialize)]
#[serde(default, deny_unknown_fields)]
struct PanelStyle {
    align: Alignment,
    padding: u8,
    spacing: f32,
    rounding: u8,
    font_size: f32,
    background: Option<HexColor>,
    foreground: Option<HexColor>,
    accent: Option<HexColor>,
    button_background: Option<HexColor>,
}

impl Default for PanelStyle {
    fn default() -> Self {
        Self {
            align: Alignment::Start,
            padding: 6,
            spacing: 6.0,
            rounding: 4,
            font_size: 13.0,
            background: None,
            foreground: None,
            accent: None,
            button_background: None,
        }
    }
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct TabStyle {
    pub icons: Option<FileIcons>,
    pub active_background: Option<HexColor>,
    pub active_foreground: Option<HexColor>,
    pub dirty_marker: Option<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct FileIcons {
    pub default: String,
    pub extensions: BTreeMap<String, String>,
}

#[derive(Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
enum Widget {
    Tabs,
    Workspace {
        feature: Feature,
    },
    Label {
        #[serde(default)]
        text: String,
        field: Option<Field>,
    },
    Button {
        text: String,
        icon: Option<String>,
        tooltip: Option<String>,
        command: String,
        #[serde(skip)]
        action: Option<Command>,
    },
    Menu {
        text: String,
        icon: Option<String>,
        items: Vec<MenuItem>,
    },
    Separator,
    Space {
        size: f32,
    },
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct MenuItem {
    text: String,
    icon: Option<String>,
    tooltip: Option<String>,
    command: String,
    #[serde(skip)]
    action: Option<Command>,
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Field {
    Document,
    Path,
    Encoding,
    LineEnding,
    Lines,
    Line,
    Column,
    Dirty,
}

impl Field {
    fn value(self, document: &Document) -> String {
        match self {
            Self::Document => document.name(),
            Self::Path => document.display_path(),
            Self::Encoding => document.encoding().to_string(),
            Self::LineEnding => document.ending.label().to_owned(),
            Self::Lines => document.line_count().to_string(),
            Self::Line => document.position().0.to_string(),
            Self::Column => document.position().1.to_string(),
            Self::Dirty => if document.dirty() { "*" } else { "" }.into(),
        }
    }
}

impl Layout {
    pub fn validate(&self) -> Result<(), String> {
        if let Some(terminal) = self.terminal
            && !(0.15..=0.85).contains(&terminal.fraction)
        {
            return Err("layout.terminal.fraction must be between 0.15 and 0.85".into());
        }
        if let Some(icons) = &self.tabs.icons {
            for extension in icons.extensions.keys() {
                if extension.is_empty()
                    || extension.contains('.')
                    || extension.to_lowercase() != *extension
                {
                    return Err(format!(
                        "layout.tabs.icons.extensions: use a lowercase extension without a dot: {extension:?}"
                    ));
                }
            }
        }
        let mut ids = std::collections::HashSet::new();
        for panel in &self.panels {
            if panel.id.trim().is_empty() || !ids.insert(&panel.id) {
                return Err(format!(
                    "layout.panels: expected a unique, nonempty id: {:?}",
                    panel.id
                ));
            }
            let range = if panel.dock.horizontal() {
                24.0..=200.0
            } else {
                48.0..=500.0
            };
            if !range.contains(&panel.size) {
                return Err(format!(
                    "layout panel {:?}: size must be between {} and {}",
                    panel.id,
                    range.start(),
                    range.end()
                ));
            }
            let style = &panel.style;
            if f32::from(style.padding) * 2.0 >= panel.size
                || !(0.0..=64.0).contains(&style.spacing)
                || !(8.0..=48.0).contains(&style.font_size)
            {
                return Err(format!(
                    "layout panel {:?}: padding must fit inside the panel, spacing must be 0–64 and font_size must be 8–48",
                    panel.id
                ));
            }
            for (index, widget) in panel.widgets.iter().enumerate() {
                let error = match widget {
                    Widget::Label { text, field: None } if text.trim().is_empty() => {
                        Some("expected label text or a field")
                    }
                    Widget::Button { text, .. } if text.trim().is_empty() => {
                        Some("expected button text")
                    }
                    Widget::Menu { text, items, .. }
                        if text.trim().is_empty()
                            || items.is_empty()
                            || items.iter().any(|item| item.text.trim().is_empty()) =>
                    {
                        Some("expected menu text and at least one named item")
                    }
                    Widget::Workspace {
                        feature: Feature::Completion,
                    } => Some("completion is positioned at the caret and does not use a panel"),
                    Widget::Workspace { feature }
                        if panel.widgets.len() != 1
                            && matches!(
                                feature,
                                Feature::Explorer
                                    | Feature::Outline
                                    | Feature::SourceControl
                                    | Feature::Timeline
                                    | Feature::Minimap
                                    | Feature::Problems
                                    | Feature::Output
                            ) =>
                    {
                        Some("this workspace feature needs its own panel")
                    }
                    Widget::Space { size } if !(0.0..=500.0).contains(size) => {
                        Some("space size must be between 0 and 500")
                    }
                    _ => None,
                };
                if let Some(error) = error {
                    return Err(format!(
                        "layout panel {:?}, widget {}: {error}",
                        panel.id,
                        index + 1
                    ));
                }
            }
        }
        Ok(())
    }

    pub fn resolve_actions(&mut self, directory: &Path) -> Result<(), String> {
        for panel in &mut self.panels {
            for (index, widget) in panel.widgets.iter_mut().enumerate() {
                let parse = |text: &str| -> Result<Command, String> {
                    let words = shell_words::split(text).map_err(|error| error.to_string())?;
                    if !words.first().is_some_and(|word| word == "synth") || text.contains('\0') {
                        return Err("expected a built-in command beginning with synth".into());
                    }
                    let args = words
                        .into_iter()
                        .skip(1)
                        .map(Into::into)
                        .collect::<Vec<_>>();
                    Command::parse(&args, directory)
                };
                let result = match widget {
                    Widget::Button {
                        command, action, ..
                    } => parse(command).map(|value| *action = Some(value)),
                    Widget::Menu { items, .. } => {
                        items.iter_mut().enumerate().try_for_each(|(index, item)| {
                            item.action =
                                Some(parse(&item.command).map_err(|error| {
                                    format!("menu item {}: {error}", index + 1)
                                })?);
                            Ok(())
                        })
                    }
                    _ => Ok(()),
                };
                result.map_err(|error| {
                    format!("layout panel {:?}, widget {}: {error}", panel.id, index + 1)
                })?;
            }
        }
        Ok(())
    }

    pub fn has_feature(&self, feature: Feature) -> bool {
        self.panels.iter().any(|panel| {
            panel.widgets.iter().any(|widget| {
            matches!(widget, Widget::Workspace { feature: placed } if *placed == feature)
        })
        })
    }

    pub fn show(
        &self,
        ctx: &egui::Context,
        documents: &Documents,
        config: &Config,
        enabled: bool,
        workspace: &mut Workspace,
    ) -> Vec<Command> {
        let mut events = Vec::new();
        let palette = config.palette();
        for panel in &self.panels {
            if !panel.widgets.is_empty() && panel.widgets.iter().all(|widget| {
                matches!(widget, Widget::Workspace { feature } if !workspace.visible(*feature, config))
            }) {
                continue;
            }
            let id = egui::Id::new((
                "custom layout",
                &panel.id,
                panel.size.to_bits(),
                panel.resizable,
            ));
            let available = panel.dock.span(ctx.available_rect());
            let size = panel.size.min((available - 64.0).max(0.0));
            let padding = panel.style.padding.min(((size - 1.0) / 2.0).max(0.0) as u8) as i8;
            if size <= 0.0 {
                continue;
            }
            let background = panel
                .style
                .background
                .map_or(palette.surface_container, |color| color.0);
            let frame = egui::Frame::NONE.fill(background);
            let max = (available - 64.0).max(0.0);
            let resize = (panel.resizable && max > 48.0).then(|| 48.0..=max);
            panel
                .dock
                .show_sized(ctx, id, size, frame, false, resize, |ui| {
                    let rect = ui.max_rect().shrink(f32::from(padding));
                    if !rect.is_positive() {
                        return;
                    }
                    let horizontal = panel.dock.horizontal();
                    let mut ui = ui.new_child(egui::UiBuilder::new().max_rect(rect));
                    ui.set_clip_rect(ui.clip_rect().intersect(rect));
                    if let Some(foreground) = panel.style.foreground {
                        ui.visuals_mut().override_text_color = Some(foreground.0);
                    }
                    ui.style_mut().override_font_id =
                        Some(FontId::proportional(panel.style.font_size));
                    ui.spacing_mut().item_spacing = egui::Vec2::splat(panel.style.spacing);
                    if let [Widget::Workspace { feature }] = panel.widgets.as_slice()
                        && matches!(
                            feature,
                            Feature::Explorer
                                | Feature::Outline
                                | Feature::SourceControl
                                | Feature::Timeline
                                | Feature::Minimap
                                | Feature::Problems
                                | Feature::Output
                        )
                    {
                        ui.add_enabled_ui(enabled, |ui| {
                            events.extend(workspace.show(
                                *feature,
                                ui,
                                documents.current(),
                                config,
                            ));
                        });
                        return;
                    }
                    let scroll = if horizontal {
                        ScrollArea::horizontal()
                    } else {
                        ScrollArea::vertical()
                    };
                    let contents = if horizontal {
                        egui::Layout::left_to_right(Align::Center)
                    } else {
                        egui::Layout::top_down(Align::Center)
                    };
                    let along = |rect: egui::Rect| {
                        if horizontal {
                            rect.width()
                        } else {
                            rect.height()
                        }
                    };
                    let measured_id = id.with("contents size");
                    scroll
                        .auto_shrink([false, false])
                        .show_viewport(&mut ui, |ui, viewport| {
                            let measured = ctx.data_mut(|data| data.get_temp::<f32>(measured_id));
                            let offset = measured.map_or(0.0, |measured| {
                                panel
                                    .style
                                    .align
                                    .offset((along(viewport) - measured).max(0.0))
                            });
                            ui.with_layout(contents, |ui| {
                                ui.add_space(offset);
                                let widgets = ui.add_enabled_ui(enabled, |ui| {
                                    for (index, widget) in panel.widgets.iter().enumerate() {
                                        ui.push_id(index, |ui| {
                                            events.extend(widget.show(
                                                ui,
                                                documents,
                                                config,
                                                &panel.style,
                                                workspace,
                                            ));
                                        });
                                    }
                                });
                                let length = along(widgets.response.rect);
                                if !matches!(panel.style.align, Alignment::Start)
                                    && measured != Some(length)
                                {
                                    ctx.data_mut(|data| data.insert_temp(measured_id, length));
                                    ctx.request_repaint();
                                }
                            });
                        });
                });
        }
        events
    }
}

impl Widget {
    fn show(
        &self,
        ui: &mut Ui,
        documents: &Documents,
        config: &Config,
        style: &PanelStyle,
        workspace: &mut Workspace,
    ) -> Option<Command> {
        match self {
            Self::Workspace { feature } => workspace
                .visible(*feature, config)
                .then(|| workspace.show(*feature, ui, documents.current(), config))
                .flatten(),
            Self::Tabs => editor::tab_items(
                ui,
                documents,
                config,
                style.foreground.map(|color| color.0),
                style.accent.map(|color| color.0),
            ),
            Self::Label { text, field } => {
                let value = field.map_or_else(
                    || text.clone(),
                    |field| format!("{text}{}", field.value(documents.current())),
                );
                let label = egui::Label::new(value);
                ui.add(if ui.layout().is_horizontal() {
                    label.extend()
                } else {
                    label.truncate()
                });
                None
            }
            Self::Button {
                text,
                icon,
                tooltip,
                action,
                ..
            } => button(ui, text, icon.as_deref(), tooltip.as_deref(), style)
                .then(|| action.clone())
                .flatten(),
            Self::Menu { text, icon, items } => {
                let mut selected = None;
                let trigger = styled_button(text, icon.as_deref(), style);
                egui::menu::menu_custom_button(ui, trigger, |ui| {
                    for item in items {
                        if button(
                            ui,
                            &item.text,
                            item.icon.as_deref(),
                            item.tooltip.as_deref(),
                            style,
                        ) {
                            selected = item.action.clone();
                            ui.close_menu();
                        }
                    }
                });
                selected
            }
            Self::Separator => {
                ui.separator();
                None
            }
            Self::Space { size } => {
                ui.add_space(*size);
                None
            }
        }
    }
}

fn caption(text: &str, icon: Option<&str>) -> String {
    match icon.filter(|icon| !icon.is_empty()) {
        Some(icon) => format!("{icon} {text}"),
        None => text.to_owned(),
    }
}

fn button(
    ui: &mut Ui,
    text: &str,
    icon: Option<&str>,
    tooltip: Option<&str>,
    style: &PanelStyle,
) -> bool {
    let response = ui.add(styled_button(text, icon, style));
    let response = match tooltip {
        Some(tooltip) => response.on_hover_text(tooltip),
        None => response,
    };
    response.clicked()
}

fn styled_button(text: &str, icon: Option<&str>, style: &PanelStyle) -> egui::Button<'static> {
    let button = egui::Button::new(caption(text, icon)).corner_radius(style.rounding);
    match style.button_background {
        Some(color) => button.fill(color.0),
        None => button,
    }
}

#[cfg(test)]
mod tests {
    use std::fs;

    use super::*;

    fn text_rect(shapes: &[egui::epaint::ClippedShape], expected: &str) -> egui::Rect {
        fn find(shape: &egui::Shape, expected: &str) -> Option<egui::Rect> {
            match shape {
                egui::Shape::Text(text) if text.galley.job.text == expected => {
                    Some(text.galley.rect.translate(text.pos.to_vec2()))
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| find(shape, expected)),
                _ => None,
            }
        }
        shapes
            .iter()
            .find_map(|shape| find(&shape.shape, expected))
            .unwrap_or_else(|| panic!("Widget with text {expected:?} was not painted"))
    }

    #[test]
    fn side_dock_padding_does_not_leave_an_unpainted_strip() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let _ = ctx.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                Dock::Left.show(
                    ctx,
                    egui::Id::new("sidebar"),
                    248.0,
                    egui::Frame::NONE.inner_margin(5),
                    false,
                    |ui| assert_eq!(ui.max_rect().width(), 238.0),
                );
                assert_eq!(ctx.available_rect().left(), 248.0);
            },
        );
    }

    #[test]
    fn bottom_dock_resizes_from_its_upper_edge() {
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(800.0, 600.0));
        let frame = |events| {
            let mut bottom = 0.0;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    Dock::Bottom.show_sized(
                        ctx,
                        egui::Id::new("resize"),
                        140.0,
                        egui::Frame::NONE.inner_margin(5),
                        false,
                        Some(72.0..=500.0),
                        |_| {},
                    );
                    bottom = ctx.available_rect().bottom();
                },
            );
            bottom
        };
        let start = egui::pos2(350.0, 460.0);
        let end = egui::pos2(350.0, 350.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(vec![]), start.y);
        frame(vec![egui::Event::PointerMoved(start), button(start, true)]);
        frame(vec![egui::Event::PointerMoved(end)]);
        assert_eq!(frame(vec![button(end, false)]), end.y);
        assert_eq!(frame(vec![]), end.y);
    }

    #[test]
    fn workspace_layout_toggles_place_each_feature_independently() {
        let directory = tempfile::tempdir().unwrap();
        let path = directory.path().join("config.toml");
        let layout_path = path.with_file_name("layout.toml");
        let template = crate::config::DEFAULT_CONFIG;
        let mut combined = String::new();
        for &(feature, key) in Feature::ALL {
            if feature == Feature::Completion {
                continue;
            }
            let (dock, size) = match feature {
                Feature::Activity
                | Feature::Explorer
                | Feature::Outline
                | Feature::SourceControl
                | Feature::Timeline => ("left", 88),
                Feature::Minimap => ("right", 88),
                Feature::Split | Feature::Breadcrumbs => ("top", 30),
                _ => ("bottom", 30),
            };
            combined.push_str(&format!("\n[[layout.panels]]\nid = '{key}'\ndock = '{dock}'\nsize = {size}\nwidgets = [{{ kind = 'workspace', feature = '{key}' }}]\n"));
        }
        combined.push_str("\n[layout.terminal]\ndock = 'bottom'\nfraction = 0.33\n");
        fs::write(layout_path, combined).unwrap();

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(1440.0, 900.0));
        let documents = Documents::default();
        for &(feature, key) in Feature::ALL {
            for active in [false, true] {
                fs::write(
                    &path,
                    template.replace(&format!("{key} = false"), &format!("{key} = {active}")),
                )
                .unwrap();
                let (mut config, _) = Config::load(&path).unwrap();
                config.interface.show_status_bar = false;
                for &(other, _) in Feature::ALL {
                    assert_eq!(config.workspace.enabled(other), active && feature == other);
                }
                let layout = config.layout.as_ref().unwrap();
                assert_eq!(
                    layout.has_feature(feature),
                    feature != Feature::Completion,
                    "{key}"
                );
                for custom in [false, true] {
                    let ctx = egui::Context::default();
                    let mut workspace = Workspace::default();
                    let _ = ctx.run(
                        egui::RawInput {
                            screen_rect: Some(screen),
                            ..Default::default()
                        },
                        |ctx| {
                            if custom {
                                assert!(
                                    layout
                                        .show(ctx, &documents, &config, true, &mut workspace)
                                        .is_empty()
                                );
                            } else {
                                assert!(
                                    workspace
                                        .show_default(ctx, documents.current(), &config, true)
                                        .is_empty()
                                );
                                workspace.show_default_minimap(
                                    ctx,
                                    documents.current(),
                                    &config,
                                    true,
                                );
                            }
                            assert_eq!(
                                screen != ctx.available_rect(),
                                active && feature != Feature::Completion,
                                "{key}, custom={custom}"
                            );
                        },
                    );
                }
            }
        }
        let old = "[interface]\nenable_tabs = true\n[terminal]\nwidth_fraction = 0.44\n";
        fs::write(&path, old).unwrap();
        let old = Config::load(&path).unwrap().0;
        assert!(old.interface.show_tabs);
        assert!(
            Feature::ALL
                .iter()
                .all(|&(feature, _)| !old.workspace.enabled(feature))
        );
    }

    #[test]
    fn example_layout_renders_docks_and_dispatches_widgets() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let example = r####"
[layout]

[[layout.panels]]
id = "toolbar"
dock = "top"
size = 44
style = { padding = 8, spacing = 8, rounding = 4, font_size = 13, background = "#211B2A", foreground = "#F4EEF4", accent = "#DE916D", button_background = "#392E46" }
widgets = [
  { kind = "menu", text = "File", items = [
    { text = "New tab", command = "synth new" },
    { text = "Open", command = "synth open-dialog" },
    { text = "Save all", command = "synth saveall" },
    { text = "Close tab", command = "synth close" },
    { text = "Edit config", command = "synth config edit" },
  ] },
  { kind = "button", text = "New", icon = "+", command = "synth new", tooltip = "Create a document" },
  { kind = "space", size = 8 },
  { kind = "button", text = "Save", command = "synth save" },
  { kind = "button", text = "Terminal", icon = ">_", command = "synth terminal toggle" },
]

[[layout.panels]]
id = "documents"
dock = "left"
size = 168
widgets = [{ kind = "tabs" }]

[[layout.panels]]
id = "status"
dock = "bottom"
size = 30
style = { align = "end" }
widgets = [
  { kind = "label", field = "document" },
  { kind = "label", field = "dirty" },
  { kind = "separator" },
  { kind = "label", field = "encoding" },
  { kind = "label", field = "line_ending" },
  { kind = "label", text = "Ln ", field = "line" },
  { kind = "label", text = "Col ", field = "column" },
]

[layout.terminal]
dock = "bottom"
fraction = 0.33

[layout.tabs]
active_background = "#392E46"
active_foreground = "#F4EEF4"
dirty_marker = "*"

[layout.tabs.icons]
default = "—"
extensions = { rs = "<>", toml = "{}", json = "{}", md = "#" }
"####;
        fs::write(&path, crate::config::DEFAULT_CONFIG).unwrap();
        assert!(Config::load(&path).unwrap().0.layout.is_none());
        fs::write(path.with_file_name("layout.toml"), example).unwrap();
        let (config, _) = Config::load(&path).unwrap();
        let layout = config.layout.as_ref().unwrap();
        assert!(matches!(layout.terminal.unwrap().dock, Dock::Bottom));

        let ctx = egui::Context::default();
        let mut documents = Documents::default();
        documents.create();
        documents.active = 0;
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(640.0, 460.0));
        let frame = |input: Vec<egui::Event>, enabled| {
            let mut events = Vec::new();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: input,
                    ..Default::default()
                },
                |ctx| {
                    events =
                        layout.show(ctx, &documents, &config, enabled, &mut Workspace::default());
                    assert_eq!(ctx.available_rect().left(), 168.0);
                    assert_eq!(ctx.available_rect().top(), 44.0);
                    assert_eq!(ctx.available_rect().bottom(), 430.0);
                },
            );
            (output.shapes, events)
        };
        let click = |position, enabled| {
            let pointer = |pressed| egui::Event::PointerButton {
                pos: position,
                button: egui::PointerButton::Primary,
                pressed,
                modifiers: egui::Modifiers::NONE,
            };
            frame(
                vec![egui::Event::PointerMoved(position), pointer(true)],
                enabled,
            );
            frame(vec![pointer(false)], enabled)
        };
        frame(Vec::new(), true);
        let (shapes, _) = frame(Vec::new(), true);
        let new_button = text_rect(&shapes, "+ New").center();
        let second_tab = text_rect(&shapes, &documents.items[1].name()).center();
        assert!(text_rect(&shapes, "Col 1").right() > 590.0);
        let (_, events) = click(new_button, true);
        assert!(matches!(events.as_slice(), [Command::New]));
        let (_, events) = click(second_tab, true);
        assert!(matches!(events.as_slice(), [Command::FocusTab(2)]));
        let (_, events) = click(new_button, false);
        assert!(events.is_empty());
        frame(Vec::new(), true);
        click(text_rect(&shapes, "File").center(), true);
        let (menu, _) = frame(Vec::new(), true);
        let (_, events) = click(text_rect(&menu, "Save all").center(), true);
        assert!(matches!(events.as_slice(), [Command::SaveAll]));
    }

    #[test]
    fn layout_config_checks_panel_ids_and_command_paths() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let panel = r#"
[[layout.panels]]
id = "files"
dock = "left"
size = 120
widgets = [{ kind = "button", text = "Open", command = "synth open 'notes with spaces.md'" }]
"#;
        fs::write(&path, panel).unwrap();
        let config = Config::load(&path).unwrap().0;
        let widgets = &config.layout.unwrap().panels.remove(0).widgets;
        assert!(
            matches!(&widgets[0], Widget::Button { action: Some(Command::Open(file)), .. }
            if Path::new(file) == dir.path().join("notes with spaces.md"))
        );
        fs::write(&path, panel.repeat(2)).unwrap();
        assert!(
            Config::load(&path)
                .err()
                .unwrap()
                .contains("unique, nonempty id")
        );
        fs::write(&path, panel.replace("synth open", "unknown open")).unwrap();
        let error = Config::load(&path).err().unwrap();
        assert!(error.contains("layout panel \"files\", widget 1"));
        assert!(error.contains("built-in command"));

        let layout_path = path.with_file_name("layout.toml");
        fs::write(&path, "").unwrap();
        fs::write(&layout_path, panel.replace("size = 120", "size = 12")).unwrap();
        assert!(
            Config::load(&path)
                .err()
                .unwrap()
                .contains("layout.toml: layout panel")
        );
        fs::write(&path, panel).unwrap();
        assert!(
            Config::load(&path)
                .err()
                .unwrap()
                .contains("one layout active at a time")
        );
    }
}
