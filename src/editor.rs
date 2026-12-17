use std::{
    collections::{HashMap, HashSet},
    sync::{Arc, Weak},
};

use eframe::egui::{
    self, Align, Align2, Color32, FontId, Layout, RichText, ScrollArea, TextEdit, Ui, UiBuilder,
    text::{CCursor, CCursorRange, LayoutJob, TextFormat},
};
use syntect::{
    easy::HighlightLines,
    highlighting::{HighlightState, StyleModifier, Theme as SyntaxTheme, ThemeItem},
    parsing::{ParseState, SyntaxSet},
    util::LinesWithEndings,
};

use crate::{
    command::{Command, CompletionAction, Reply},
    config::{Config, Palette},
    cursor_trail::{Cursor, Target, Trail},
    document::{Document, Documents, LineEnding},
};

fn insertion_text<'a>(
    document: &Document,
    config: &crate::config::Editor,
    cursor: usize,
    text: &'a str,
) -> std::borrow::Cow<'a, str> {
    let mut insertion = std::borrow::Cow::Borrowed(text);
    if text == "\t" && config.insert_spaces {
        let column = document.column_at(cursor);
        insertion = " "
            .repeat(config.tab_size - (column - 1) % config.tab_size)
            .into();
    } else if text == "\n" && config.auto_indent {
        insertion = format!("\n{}", document.leading_spaces_at(cursor)).into();
    }
    if document.ending == LineEnding::Crlf && insertion.contains('\n') {
        insertion = insertion.replace("\r\n", "\n").replace('\n', "\r\n").into();
    } else if document.ending == LineEnding::Lf && insertion.contains("\r\n") {
        insertion = insertion.replace("\r\n", "\n").into();
    }
    insertion
}

struct EditBuffer<'a> {
    document: &'a mut Document,
    config: &'a crate::config::Editor,
}

impl EditBuffer<'_> {
    fn deletion_range(&self, mut range: std::ops::Range<usize>) -> std::ops::Range<usize> {
        if range.is_empty() {
            return range;
        }
        let text = &self.document.text;
        let start = self.document.byte_at_char(range.start);
        let end = self.document.byte_at_char(range.end);
        if text[..start].ends_with('\r') && text[start..].starts_with('\n') {
            range.start -= 1;
        }
        if text[..end].ends_with('\r') && text[end..].starts_with('\n') {
            range.end += 1;
        }
        range
    }
}

impl egui::TextBuffer for EditBuffer<'_> {
    fn is_mutable(&self) -> bool {
        true
    }
    fn as_str(&self) -> &str {
        &self.document.text
    }

    fn insert_text(&mut self, text: &str, cursor: usize) -> usize {
        let cursor = self.document.edit_cursor(cursor);
        let insertion = insertion_text(self.document, self.config, cursor, text);
        self.document.replace_chars(cursor..cursor, &insertion)
    }

    fn insert_text_at(&mut self, cursor: &mut CCursor, text: &str, char_limit: usize) {
        cursor.index = self.document.edit_cursor(cursor.index);
        let text = if char_limit == usize::MAX {
            text
        } else {
            let remaining = char_limit.saturating_sub(self.as_str().chars().count());
            text.char_indices()
                .nth(remaining)
                .map_or(text, |(byte, _)| &text[..byte])
        };
        cursor.index += self.insert_text(text, cursor.index);
    }

    fn decrease_indentation(&mut self, cursor: &mut CCursor) {
        let doc = &mut self.document;
        let column = doc.column_at(cursor.index);
        let row = doc.clamp_cursor(cursor.index) + 1 - column;
        let suffix = &doc.text[doc.byte_at_char(row)..];
        let remove = if suffix.starts_with('\t') {
            1
        } else {
            suffix
                .bytes()
                .take(self.config.tab_size)
                .take_while(|&byte| byte == b' ')
                .count()
        };
        doc.replace_chars(row..row + remove, "");
        cursor.index = cursor.index.saturating_sub(remove).max(row);
    }

    fn delete_previous_char(&mut self, mut cursor: CCursor) -> CCursor {
        cursor.index = self.document.edit_cursor(cursor.index);
        if cursor.index == 0 {
            return cursor;
        }
        self.delete_selected_ccursor_range([cursor - 1, cursor])
    }

    fn delete_next_char(&mut self, mut cursor: CCursor) -> CCursor {
        cursor.index = self.document.edit_cursor(cursor.index);
        self.delete_selected_ccursor_range([cursor, cursor + 1])
    }

    fn delete_char_range(&mut self, range: std::ops::Range<usize>) {
        let range = self.deletion_range(range);
        self.document.replace_chars(range, "");
    }

    fn delete_selected_ccursor_range(&mut self, [min, max]: [CCursor; 2]) -> CCursor {
        let range = self.deletion_range(min.index..max.index);
        let cursor = self.document.edit_cursor(range.start);
        self.document.replace_chars(range, "");
        CCursor::new(cursor)
    }

    fn byte_index_from_char_index(&self, index: usize) -> usize {
        self.document.byte_at_char(index)
    }

    fn replace_with(&mut self, text: &str) {
        if text.contains('\n') {
            self.document.ending = LineEnding::detect(text);
        }
        self.document.text.clear();
        self.document.text.push_str(text);
        self.document.text_changed();
    }
}

fn resize_tabs(job: &mut LayoutJob, width: usize, ui: &Ui) {
    let mut sections = Vec::with_capacity(job.sections.len());
    for section in std::mem::take(&mut job.sections) {
        let mut start = section.byte_range.start;
        let mut leading = section.leading_space;
        for (offset, _) in job.text[section.byte_range.clone()].match_indices('\t') {
            let tab = section.byte_range.start + offset;
            if start < tab {
                sections.push(egui::text::LayoutSection {
                    byte_range: start..tab,
                    leading_space: std::mem::take(&mut leading),
                    format: section.format.clone(),
                });
            }
            let mut format = section.format.clone();
            format.line_height = Some(ui.fonts(|fonts| fonts.row_height(&format.font_id)));
            format.font_id.size *= width as f32 / 4.0;
            sections.push(egui::text::LayoutSection {
                byte_range: tab..tab + 1,
                leading_space: std::mem::take(&mut leading),
                format,
            });
            start = tab + 1;
        }
        if start < section.byte_range.end {
            sections.push(egui::text::LayoutSection {
                byte_range: start..section.byte_range.end,
                leading_space: leading,
                format: section.format,
            });
        }
    }
    job.sections = sections;
}

fn word_char(ch: char) -> bool {
    ch.is_alphanumeric() || ch == '_'
}

struct Completion {
    document: u64,
    pane: u64,
    revision: u64,
    cursor: usize,
    range: std::ops::Range<usize>,
    words: Vec<String>,
    selected: usize,
}

impl Completion {
    fn matches(&self, document: &Document, pane: u64) -> bool {
        (self.document, self.pane, self.revision, self.cursor)
            == (document.id, pane, document.revision, document.cursor)
            && document.selected_range.is_none()
    }

    fn from_document(document: &Document, pane: u64) -> Option<Self> {
        if document.selected_range.is_some() || document.text.len() > 128 * 1024 {
            return None;
        }
        let text = &document.text;
        let byte = document.byte_at_char(document.cursor);
        let before = text.floor_char_boundary(byte.saturating_sub(256));
        let after = text.ceil_char_boundary((byte + 256).min(text.len()));
        let left = text[before..byte]
            .chars()
            .rev()
            .take_while(|&ch| word_char(ch))
            .count();
        let right = text[byte..after]
            .chars()
            .take_while(|&ch| word_char(ch))
            .count();
        if left == 0 || left + right > 64 {
            return None;
        }
        let start = document.byte_at_char(document.cursor - left);
        let end = document.byte_at_char(document.cursor + right);
        let prefix = &text[start..byte];
        let current = &text[start..end];
        let lower = text.floor_char_boundary(byte.saturating_sub(32 * 1024));
        let upper = text.ceil_char_boundary((byte + 32 * 1024).min(text.len()));
        let snippet = &text[lower..upper];
        let snippet = if upper == text.len() {
            snippet
        } else {
            snippet
                .rsplit_once(|ch| !word_char(ch))
                .map_or("", |(before, _)| before)
        };
        let words = snippet.split(|ch| !word_char(ch));
        let words = words.skip(usize::from(lower != 0)).filter(|word| {
            *word != current
                && word.len() > prefix.len()
                && word.len() <= 256
                && word.starts_with(prefix)
                && word.chars().count() <= 64
        });
        let mut suggestions = Vec::new();
        for word in words {
            if !suggestions.iter().any(|existing| existing == word) {
                suggestions.push(word.to_owned());
            }
            if suggestions.len() == 8 {
                break;
            }
        }
        (!suggestions.is_empty()).then_some(Self {
            document: document.id,
            pane,
            revision: document.revision,
            cursor: document.cursor,
            range: (document.cursor - left)..(document.cursor + right),
            words: suggestions,
            selected: 0,
        })
    }
}

#[derive(PartialEq)]
struct LayoutKey {
    id: u64,
    revision: u64,
    path: Option<std::path::PathBuf>,
    font: FontId,
    foreground: Color32,
    tab_size: usize,
    syntax: bool,
    width: f32,
}

struct PaneLayoutCache {
    key: LayoutKey,
    atlas: Weak<egui::epaint::mutex::Mutex<egui::epaint::TextureAtlas>>,
    galley: Arc<egui::Galley>,
    wrapped_starts: Vec<usize>,
}

#[derive(Default)]
pub struct Editor {
    views: HashMap<u64, VirtualView>,
    layouts: HashMap<u64, PaneLayoutCache>,
    syntax: Option<SyntaxLayouts>,
    completion: Option<Completion>,
    trail: Trail,
    shared_state: HashMap<u64, egui::text_edit::TextEditState>,
    prepared_views: std::collections::HashSet<(u64, u64)>,
}

impl Editor {
    pub fn close_completion(&mut self) {
        self.completion = None;
    }

    pub fn completion_shortcut(
        &self,
        document: &Document,
        pane: u64,
        key: egui::Key,
        modifiers: egui::Modifiers,
    ) -> Option<Command> {
        if !modifiers.is_none()
            || !self
                .completion
                .as_ref()
                .is_some_and(|completion| completion.matches(document, pane))
        {
            return None;
        }
        let action = match key {
            egui::Key::ArrowUp => CompletionAction::Previous,
            egui::Key::ArrowDown => CompletionAction::Next,
            egui::Key::Enter | egui::Key::Tab => CompletionAction::Accept(None),
            egui::Key::Escape => CompletionAction::Cancel,
            _ => return None,
        };
        Some(Command::Complete(action))
    }

    pub fn complete(
        &mut self,
        ctx: &egui::Context,
        document: &mut Document,
        pane: u64,
        action: CompletionAction,
    ) -> Reply {
        if action == CompletionAction::Start {
            self.completion = Completion::from_document(document, pane);
            return Ok(if self.completion.is_some() {
                String::new()
            } else {
                "No matching document words at the caret".into()
            });
        }
        if action == CompletionAction::Cancel {
            self.close_completion();
            return Ok(String::new());
        }
        let completion = self
            .completion
            .as_mut()
            .filter(|completion| completion.matches(document, pane))
            .ok_or("Run synth complete at the current caret first")?;
        match action {
            CompletionAction::List => {
                return Ok(completion
                    .words
                    .iter()
                    .enumerate()
                    .map(|(index, word)| {
                        let marker = if index == completion.selected {
                            "*"
                        } else {
                            " "
                        };
                        format!("{marker} {}  {word}", index + 1)
                    })
                    .collect::<Vec<_>>()
                    .join("\n"));
            }
            CompletionAction::Previous => {
                completion.selected = completion.selected.saturating_sub(1)
            }
            CompletionAction::Next => {
                completion.selected = (completion.selected + 1).min(completion.words.len() - 1)
            }
            CompletionAction::Accept(number) => {
                let index = match number {
                    Some(number) => number
                        .checked_sub(1)
                        .filter(|&index| index < completion.words.len())
                        .ok_or("Suggestion number is outside the completion list")?,
                    None => completion.selected,
                };
                let completion = self.completion.take().unwrap();
                self.add_undo(ctx, document, pane);
                let start = completion.range.start;
                let added = document.replace_chars(completion.range, &completion.words[index]);
                document.cursor = start + added;
                document.selection = Some(document.cursor..document.cursor);
                document.selected_range = None;
                ctx.memory_mut(|memory| memory.request_focus(Self::id(document, pane)));
            }
            CompletionAction::Start | CompletionAction::Cancel => unreachable!(),
        }
        Ok(String::new())
    }

    fn completion_popup(
        &mut self,
        ctx: &egui::Context,
        document: &Document,
        pane: u64,
        output: &egui::text_edit::TextEditOutput,
    ) -> Option<Command> {
        let completion = self
            .completion
            .as_ref()
            .filter(|completion| completion.pane == pane)?;
        if !completion.matches(document, pane) {
            self.close_completion();
            return None;
        }
        let cursor = output.cursor_range.map_or_else(
            || output.galley.from_ccursor(CCursor::new(completion.cursor)),
            |range| range.primary,
        );
        let caret = output
            .galley
            .pos_from_cursor(&cursor)
            .translate(output.galley_pos.to_vec2());
        if !output.text_clip_rect.intersects(caret.expand(1.0)) {
            self.close_completion();
            return None;
        }
        let id = Self::id(document, pane);
        ctx.memory_mut(|memory| {
            memory.set_focus_lock_filter(
                id,
                egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                },
            );
        });
        let mut accept = None;
        let response = egui::Area::new(id.with("word completion"))
            .order(egui::Order::Foreground)
            .movable(false)
            .fade_in(false)
            .fixed_pos(caret.left_bottom())
            .show(ctx, |ui| {
                egui::Frame::popup(ui.style()).show(ui, |ui| {
                    for (index, word) in completion.words.iter().enumerate() {
                        if ui
                            .selectable_label(index == completion.selected, word)
                            .clicked()
                        {
                            accept = Some(index + 1);
                        }
                    }
                });
            });
        let pointer_in_popup = ctx
            .pointer_interact_pos()
            .is_some_and(|position| response.response.rect.contains(position));
        if let Some(index) = accept {
            Some(Command::Complete(CompletionAction::Accept(Some(index))))
        } else if response.response.clicked_elsewhere()
            || (!output.response.has_focus() && !pointer_in_popup)
        {
            Some(Command::Complete(CompletionAction::Cancel))
        } else {
            None
        }
    }

    pub fn reset_highlighting(&mut self) {
        self.syntax = None;
        self.layouts.clear();
    }
    pub fn id(document: &Document, pane: u64) -> egui::Id {
        egui::Id::new(("document", document.id, pane))
    }

    pub fn prepare_state(&mut self, ctx: &egui::Context, document: &Document, pane: u64) {
        if document.virtualized() || !self.prepared_views.insert((document.id, pane)) {
            return;
        }
        let id = Self::id(document, pane);
        let local = TextEdit::load_state(ctx, id).unwrap_or_default();
        let mut state = self
            .shared_state
            .entry(document.id)
            .or_insert_with(|| {
                let mut state = egui::text_edit::TextEditState::default();
                let snapshot_budget = 64 * 1024 * 1024;
                let max_undos = (snapshot_budget / document.text.len().max(1)).clamp(2, 100);
                state.set_undoer(egui::util::undoer::Undoer::with_settings(
                    egui::util::undoer::Settings {
                        max_undos,
                        ..Default::default()
                    },
                ));
                state
            })
            .clone();
        state.cursor = local.cursor;
        state.store(ctx, id);
    }

    pub fn add_undo(&mut self, ctx: &egui::Context, document: &Document, pane: u64) {
        if document.virtualized() {
            return;
        }
        self.prepare_state(ctx, document, pane);
        let id = Self::id(document, pane);
        let mut state = TextEdit::load_state(ctx, id).unwrap_or_default();
        let mut undoer = state.undoer();
        undoer.add_undo(&(
            CCursorRange::one(CCursor::new(document.cursor)),
            document.text.clone(),
        ));
        state.set_undoer(undoer);
        state.store(ctx, id);
    }

    pub fn forget_pane(&mut self, ctx: &egui::Context, pane: u64) {
        self.layouts.remove(&pane);
        self.views.remove(&pane);
        if self
            .completion
            .as_ref()
            .is_some_and(|completion| completion.pane == pane)
        {
            self.close_completion();
        }
        self.prepared_views.retain(|&(id, view)| {
            if pane == view {
                ctx.data_mut(|data| {
                    data.remove::<egui::text_edit::TextEditState>(egui::Id::new((
                        "document", id, view,
                    )))
                });
            }
            pane != view
        });
    }

    pub fn retain_documents(&mut self, ctx: &egui::Context, open: &HashSet<u64>) {
        self.views.retain(|_, view| open.contains(&view.document));
        self.layouts
            .retain(|_, layout| open.contains(&layout.key.id));
        if self
            .completion
            .as_ref()
            .is_some_and(|completion| !open.contains(&completion.document))
        {
            self.close_completion();
        }
        self.prepared_views.retain(|&(id, pane)| {
            let keep = open.contains(&id);
            if !keep {
                ctx.data_mut(|data| {
                    data.remove::<egui::text_edit::TextEditState>(egui::Id::new((
                        "document", id, pane,
                    )))
                });
            }
            keep
        });
        self.shared_state.retain(|id, _| open.contains(id));
        if let Some(syntax) = &mut self.syntax {
            syntax.cached.retain(|id, _| open.contains(id));
        }
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        document: &mut Document,
        config: &Config,
        pane: u64,
        search_match: Option<&std::ops::Range<usize>>,
    ) -> (bool, Option<Command>) {
        let id = Self::id(document, pane);
        if !document.virtualized() && ui.is_enabled() && ui.memory(|mem| mem.has_focus(id)) {
            ui.input(|input| {
                for event in &input.events {
                    if let egui::Event::Paste(text) = event {
                        document.prepare_paste(text);
                    }
                }
            });
        }
        if document.virtualized() {
            self.layouts.remove(&pane);
            let view = self.views.entry(pane).or_default();
            if view.document != document.id {
                if document.cursor != 0 && document.selection.is_none() {
                    document.selection = Some(document.cursor..document.cursor);
                }
                *view = VirtualView {
                    document: document.id,
                    ..Default::default()
                };
            }
            return view.show(ui, document, config, id, search_match, &mut self.syntax);
        }
        self.views.remove(&pane);
        if document.cursor != 0
            && document.selection.is_none()
            && !self.prepared_views.contains(&(document.id, pane))
        {
            document.selection = Some(document.cursor..document.cursor);
        }
        self.prepare_state(ui.ctx(), document, pane);
        let font = FontId::monospace(config.editor.font_size);
        let selected = document.selection.take();
        if let Some(range) = &selected {
            let mut state = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            let mut selection =
                CCursorRange::two(CCursor::new(range.start), CCursor::new(range.end));
            if document.cursor == range.start {
                std::mem::swap(&mut selection.primary, &mut selection.secondary);
            }
            state.cursor.set_char_range(Some(selection));
            state.store(ui.ctx(), id);
        }
        let show_numbers = config.animations.line_numbers.progress(
            ui.ctx(),
            "line numbers animation",
            config.interface.show_line_numbers,
            config.animations.enabled,
        );
        let gutter = if show_numbers > 0.0 {
            let digits = document.line_count().ilog10() + 1;
            let digit_width = ui.fonts(|fonts| fonts.glyph_width(&font, '0'));
            show_numbers * (digits as f32 * digit_width + 16.0)
        } else {
            0.0
        };
        let number_color = ui
            .visuals()
            .weak_text_color()
            .gamma_multiply(show_numbers.min(1.0));
        let foreground = config.palette().on_surface;
        let wrap_lines = document.wrap_lines.unwrap_or(config.editor.wrap_lines);
        let document_id = document.id;
        let revision = document.revision;
        let path = document.path.clone();
        let scroll = ScrollArea::new([!wrap_lines, true]).id_salt(id);
        scroll
            .show(ui, |ui| {
                let mut area = ui.available_rect_before_wrap();
                let gutter_right = area.left() + gutter;
                area.min.x = gutter_right;
                let mut editor = ui.new_child(
                    UiBuilder::new()
                        .max_rect(area)
                        .layout(Layout::top_down(Align::Min)),
                );
                let line_shape = ui.painter().add(egui::Shape::Noop);
                let mut first_layout = true;
                let atlas = ui.fonts(|fonts| Arc::downgrade(&fonts.texture_atlas()));
                let mut layout = |ui: &Ui, text: &str, wrap_width: f32| {
                    let wrap_width = if wrap_lines {
                        wrap_width
                    } else {
                        f32::INFINITY
                    };
                    let key = LayoutKey {
                        id: document_id,
                        revision,
                        path: path.clone(),
                        font: font.clone(),
                        foreground,
                        tab_size: config.editor.tab_size,
                        syntax: config.interface.highlight_syntax(text.len()),
                        width: wrap_width,
                    };
                    if std::mem::take(&mut first_layout)
                        && let Some(cache) = self.layouts.get(&pane)
                        && cache.key == key
                        && cache.atlas.ptr_eq(&atlas)
                    {
                        return cache.galley.clone();
                    }
                    let mut job = if key.syntax {
                        self.syntax
                            .get_or_insert_with(|| SyntaxLayouts::new(config.palette()))
                            .highlight(document_id, path.as_deref(), text, &font, foreground)
                    } else {
                        if let Some(syntax) = &mut self.syntax {
                            syntax.cached.remove(&document_id);
                        }
                        LayoutJob::simple(text.to_owned(), font.clone(), foreground, wrap_width)
                    };
                    if config.editor.tab_size != 4 && job.text.contains('\t') {
                        resize_tabs(&mut job, config.editor.tab_size, ui);
                    }
                    job.wrap.max_width = wrap_width;
                    let galley = ui.fonts(|fonts| fonts.layout_job(job));
                    let wrapped_starts = if wrap_lines {
                        galley
                            .rows
                            .iter()
                            .enumerate()
                            .filter_map(|(i, row)| row.ends_with_newline.then_some(i + 1))
                            .collect()
                    } else {
                        Vec::new()
                    };
                    self.layouts.insert(
                        pane,
                        PaneLayoutCache {
                            key,
                            atlas: atlas.clone(),
                            galley: galley.clone(),
                            wrapped_starts,
                        },
                    );
                    galley
                };
                let mut buffer = EditBuffer {
                    document,
                    config: &config.editor,
                };
                let output = TextEdit::multiline(&mut buffer)
                    .cursor_at_end(false)
                    .id(id)
                    .font(font.clone())
                    .lock_focus(true)
                    .frame(false)
                    .margin(egui::Margin::ZERO)
                    .min_size(area.size())
                    .desired_width(f32::INFINITY)
                    .desired_rows(1)
                    .layouter(&mut layout)
                    .show(&mut editor);
                if let Some(cache) = self.layouts.get_mut(&pane) {
                    cache.key.revision = document.revision;
                }
                ui.advance_cursor_after_rect(editor.min_rect().union(area));
                if let Some(range) = output.cursor_range {
                    document.cursor = document.edit_cursor(range.primary.ccursor.index);
                    let other = document.edit_cursor(range.secondary.ccursor.index);
                    document.selected_range = (document.cursor != other)
                        .then_some(document.cursor.min(other)..document.cursor.max(other));
                    if config.interface.highlight_current_line && output.response.has_focus() {
                        let caret = output
                            .galley
                            .pos_from_cursor(&range.primary)
                            .translate(output.galley_pos.to_vec2());
                        let line =
                            egui::Rect::from_x_y_ranges(ui.clip_rect().x_range(), caret.y_range())
                                .intersect(ui.clip_rect());
                        if line.is_positive() {
                            ui.painter().set(
                                line_shape,
                                egui::Shape::rect_filled(
                                    line,
                                    0.0,
                                    config.palette().surface_container_low,
                                ),
                            );
                        }
                    }
                }
                if let Some(found) = search_match {
                    let galley = &output.galley;
                    let start = galley.from_ccursor(CCursor::new(found.start)).rcursor;
                    let end = galley.from_ccursor(CCursor::new(found.end)).rcursor;
                    let painter = ui.painter().with_clip_rect(output.text_clip_rect);
                    let color = ui.visuals().selection.stroke.color.gamma_multiply(0.75);
                    for index in start.row..=end.row {
                        let Some(row) = galley.rows.get(index) else {
                            break;
                        };
                        let left = if index == start.row {
                            row.x_offset(start.column)
                        } else {
                            row.rect.left()
                        };
                        let right = if index == end.row {
                            row.x_offset(end.column)
                        } else {
                            row.rect.right()
                        };
                        if right > left {
                            let rect = egui::Rect::from_min_max(
                                egui::pos2(left, row.min_y()),
                                egui::pos2(right, row.max_y()),
                            )
                            .translate(output.galley_pos.to_vec2());
                            painter.rect_stroke(
                                rect,
                                2.0,
                                egui::Stroke::new(1.0_f32, color),
                                egui::StrokeKind::Inside,
                            );
                        }
                    }
                }
                let cursor_style = ui.visuals().text_cursor.stroke;
                let cursor = if config.cursor_trail.enabled_for(Target::Editor)
                    && output.response.has_focus()
                    && let Some(range) = output.cursor_range
                {
                    let caret = output.galley.pos_from_cursor(&range.primary);
                    let rect = egui::Rect::from_center_size(
                        caret.center(),
                        egui::vec2(cursor_style.width.max(1.0), caret.height()),
                    );
                    let cell_width = ui.fonts(|fonts| fonts.glyph_width(&font, 'M'));
                    Some(Cursor {
                        surface: id,
                        rect,
                        origin: output.galley_pos.to_vec2(),
                        cell: egui::vec2(cell_width, caret.height()),
                        color: cursor_style.color,
                    })
                } else {
                    None
                };
                self.trail.draw(
                    &ui.painter().with_clip_rect(output.text_clip_rect),
                    &config.cursor_trail,
                    cursor,
                );
                if let Some(range) = selected {
                    let cursor = output.galley.from_ccursor(CCursor::new(
                        if document.cursor == range.start {
                            range.start
                        } else {
                            range.end
                        },
                    ));
                    ui.scroll_to_rect(
                        output
                            .galley
                            .pos_from_cursor(&cursor)
                            .translate(output.galley_pos.to_vec2()),
                        Some(Align::Center),
                    );
                }
                if gutter > 0.0 {
                    let mut line = 1;
                    let mut start = true;
                    let painter = ui.painter().with_clip_rect(ui.clip_rect().intersect(
                        egui::Rect::from_min_max(
                            egui::pos2(gutter_right - gutter, ui.clip_rect().top()),
                            egui::pos2(gutter_right, ui.clip_rect().bottom()),
                        ),
                    ));
                    let number_x = gutter_right - 10.0;
                    if config.interface.show_line_number_divider {
                        painter.vline(
                            (number_x + gutter_right) * 0.5,
                            painter.clip_rect().y_range(),
                            egui::Stroke::new(1.0_f32, number_color),
                        );
                    }
                    let top = ui.clip_rect().top() - output.galley_pos.y;
                    let bottom = ui.clip_rect().bottom() - output.galley_pos.y;
                    let rows = &output.galley.rows;
                    let first = rows.partition_point(|row| row.rect.bottom() < top);
                    if !wrap_lines {
                        line = first + 1;
                    } else {
                        line += self.layouts[&pane]
                            .wrapped_starts
                            .partition_point(|&row| row <= first);
                        start = first == 0 || rows[first - 1].ends_with_newline;
                    }
                    for row in rows[first..]
                        .iter()
                        .take_while(|row| row.rect.top() <= bottom)
                    {
                        let y = output.galley_pos.y + row.rect.top();
                        if start
                            && y + row.rect.height() >= ui.clip_rect().top()
                            && y <= ui.clip_rect().bottom()
                        {
                            painter.text(
                                egui::pos2(number_x, y),
                                Align2::RIGHT_TOP,
                                line,
                                font.clone(),
                                number_color,
                            );
                        }
                        start = row.ends_with_newline;
                        line += usize::from(start);
                    }
                }
                let mut action = None;
                editor_menu(&output.response, document, config, &mut action);
                let command = action.or_else(|| {
                    config
                        .workspace
                        .completion
                        .then(|| self.completion_popup(ui.ctx(), document, pane, &output))
                        .flatten()
                });
                (output.response.has_focus(), command)
            })
            .inner
    }
}

fn editor_menu(
    response: &egui::Response,
    document: &Document,
    config: &Config,
    action: &mut Option<Command>,
) {
    response.context_menu(|ui| {
        use crate::command::EditorClipboard;
        let selected = document.selected_range.is_some();
        for (label, action_enabled, command) in [
            (
                "Cut",
                selected,
                Command::EditorClipboard(EditorClipboard::Cut),
            ),
            (
                "Copy",
                selected,
                Command::EditorClipboard(EditorClipboard::Copy),
            ),
            (
                "Paste",
                true,
                Command::EditorClipboard(EditorClipboard::Paste),
            ),
            ("Duplicate line", true, Command::DuplicateLine),
            (
                "Find in file",
                config.interface.enable_search_and_replace,
                Command::ToggleSearch,
            ),
            ("Save", document.path.is_some(), Command::Save),
        ] {
            if ui
                .add_enabled(action_enabled, egui::Button::new(label))
                .clicked()
            {
                *action = Some(command);
                ui.close_menu();
            }
        }
    });
}

pub fn tabs(
    ctx: &egui::Context,
    documents: &Documents,
    config: &Config,
    enabled: bool,
) -> Option<Command> {
    let height = config.interface.tab_height
        * config.animations.tabs.progress(
            ctx,
            "tabs animation",
            config.interface.show_tabs,
            config.animations.enabled,
        );
    if height <= 0.0 {
        return None;
    }
    let palette = config.palette();
    egui::TopBottomPanel::top("tabs")
        .resizable(false)
        .show_separator_line(false)
        .frame(egui::Frame::NONE.fill(palette.surface_container))
        .exact_height(height)
        .show(ctx, |ui| {
            let mut area = ui.max_rect().shrink2(egui::vec2(10.0, 0.0));
            area.max.y = area.min.y + config.interface.tab_height;
            let mut bar = ui.new_child(
                UiBuilder::new()
                    .max_rect(area)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            bar.spacing_mut().item_spacing.x = 0.0;
            bar.add_space(1.0);
            let mut action = None;
            ScrollArea::horizontal()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(&mut bar, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    action = ui
                        .add_enabled_ui(enabled, |ui| tab_items(ui, documents, config, None, None))
                        .inner;
                    for (index, id) in config.buttons.tabs.iter().enumerate() {
                        let Some(button) = crate::workspace::visible_button(config, id) else {
                            continue;
                        };
                        let side = config.interface.tab_height.min(30.0);
                        let (rect, response) =
                            ui.allocate_exact_size(egui::Vec2::splat(side), egui::Sense::click());
                        if response.hovered() {
                            ui.painter().rect_filled(
                                rect,
                                config.buttons.rounding,
                                ui.visuals().widgets.hovered.weak_bg_fill,
                            );
                        }
                        button.paint(
                            ui.painter(),
                            egui::Rect::from_center_size(
                                rect.center(),
                                egui::Vec2::splat(config.buttons.icon_size.min(side - 2.0)),
                            ),
                            palette.on_surface_variant,
                        );
                        if enabled {
                            if response.clicked() {
                                action = button.command.clone();
                            }
                            if let Some(command) = crate::workspace::button_menu(
                                &response,
                                config,
                                crate::config::ButtonGroup::Tabs,
                                index,
                            ) {
                                action = Some(command);
                            }
                        }
                        response.on_hover_text(button.tooltip());
                    }
                });
            action
        })
        .inner
}

pub(crate) fn tab_items(
    ui: &mut egui::Ui,
    documents: &Documents,
    config: &Config,
    color: Option<Color32>,
    accent: Option<Color32>,
) -> Option<Command> {
    let palette = config.palette();
    let style = config.layout.as_ref().map(|layout| &layout.tabs);
    let accent = accent.unwrap_or(palette.primary);
    let vertical = !ui.layout().is_horizontal();
    let mut action = None;
    let close = config.interface.show_tab_close_button;
    let close_size = egui::vec2(20.0, 20.0);
    let icon_size = config
        .interface
        .file_icon_size
        .min(config.interface.tab_height - 8.0);
    for (index, document) in documents.items.iter().enumerate() {
        let active = index == documents.active;
        let foreground = color.unwrap_or_else(|| palette.tab_text(active));
        let (foreground, fill) = if active {
            (
                style
                    .and_then(|style| style.active_foreground)
                    .map_or(foreground, |color| color.0),
                style
                    .and_then(|style| style.active_background)
                    .map_or(palette.secondary_container, |color| color.0),
            )
        } else {
            (foreground, Color32::TRANSPARENT)
        };
        let mut close_rect = None;
        let tab = egui::Frame::NONE
            .fill(fill)
            .corner_radius(5.0)
            .inner_margin(egui::Margin::symmetric(10, 4))
            .show(ui, |ui| {
                let min_width = if vertical {
                    config.interface.tab_min_width.min(ui.available_width())
                } else {
                    config.interface.tab_min_width
                };
                ui.set_min_width(min_width);
                ui.horizontal(|ui| {
                    ui.spacing_mut().item_spacing.x = 8.0;
                    if document.dirty() {
                        match style.and_then(|style| style.dirty_marker.as_deref()) {
                            Some("") => {}
                            Some(marker) => {
                                ui.label(
                                    RichText::new(marker)
                                        .size(config.interface.tab_font_size)
                                        .color(accent),
                                );
                            }
                            None => {
                                let (dot, _) = ui.allocate_exact_size(
                                    egui::vec2(6.0, config.interface.tab_font_size),
                                    egui::Sense::hover(),
                                );
                                ui.painter().circle_filled(dot.center(), 2.5, accent);
                            }
                        }
                    }
                    if config.interface.show_file_icons {
                        let path = document.path.as_deref();
                        if let Some(icons) = style.and_then(|style| style.icons.as_ref()) {
                            let icon = path
                                .and_then(std::path::Path::extension)
                                .and_then(std::ffi::OsStr::to_str)
                                .and_then(|ext| icons.extensions.get(&ext.to_lowercase()))
                                .map_or(icons.default.as_str(), String::as_str);
                            if !icon.is_empty() {
                                ui.label(
                                    RichText::new(icon)
                                        .size(icon_size)
                                        .color(color.unwrap_or(palette.on_surface_variant)),
                                );
                            }
                        } else {
                            crate::file_icons::show(ui, path, icon_size);
                        }
                    }
                    let label = egui::Label::new(
                        RichText::new(truncate_tab_name(
                            &document.name(),
                            config.interface.tab_max_chars,
                        ))
                        .size(config.interface.tab_font_size)
                        .color(foreground),
                    );
                    if vertical {
                        let space = if close {
                            close_size.x + ui.spacing().item_spacing.x
                        } else {
                            0.0
                        };
                        ui.add_sized(
                            egui::vec2((ui.available_width() - space).max(0.0), 0.0),
                            label.truncate(),
                        );
                    } else {
                        ui.add(label);
                    }
                    if close {
                        close_rect = Some(ui.allocate_space(close_size).1);
                    }
                });
            });
        if active {
            ui.painter().hline(
                tab.response.rect.x_range(),
                tab.response.rect.bottom(),
                egui::Stroke::new(2.0_f32, accent),
            );
            let key = ui.id().with("visible active tab");
            let previous = ui.data_mut(|data| data.get_temp::<u64>(key));
            if previous != Some(document.id) {
                tab.response.scroll_to_me(None);
                ui.data_mut(|data| data.insert_temp(key, document.id));
            }
        }
        let mut hit_rect = tab.response.rect;
        if let Some(rect) = close_rect {
            hit_rect.max.x = rect.left();
        }
        let response = ui.interact(
            hit_rect,
            ui.make_persistent_id(("synth_tab", document.id)),
            egui::Sense::click(),
        );
        response.widget_info(|| {
            egui::WidgetInfo::selected(
                egui::WidgetType::SelectableLabel,
                ui.is_enabled(),
                active,
                document.name(),
            )
        });
        if response.middle_clicked() {
            action = Some(Command::CloseTab(document.id));
        } else if response.clicked() {
            action = Some(Command::FocusTab(index + 1));
        }
        let menu = |ui: &mut egui::Ui, action: &mut Option<Command>| {
            if ui.button("Close tab").clicked() {
                *action = Some(Command::CloseTab(document.id));
                ui.close_menu();
            }
            if ui
                .add_enabled(
                    documents.can_reopen(),
                    egui::Button::new("Reopen closed tab"),
                )
                .clicked()
            {
                *action = Some(Command::Reopen);
                ui.close_menu();
            }
            if document.path.is_some() && ui.button("Copy file path").clicked() {
                *action = Some(Command::CopyTabPath(document.id));
                ui.close_menu();
            }
        };
        response.context_menu(|ui| menu(ui, &mut action));
        response
            .on_hover_cursor(egui::CursorIcon::PointingHand)
            .on_hover_text(document.display_path());
        if let Some(rect) = close_rect {
            let response = ui.interact(
                rect,
                ui.make_persistent_id(("close_synth_tab", document.id)),
                egui::Sense::click(),
            );
            response.widget_info(|| {
                egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), "Close tab")
            });
            let widget = ui.style().interact(&response);
            if response.hovered() || response.has_focus() {
                ui.painter()
                    .rect_filled(rect.shrink(1.0), 3.0, widget.weak_bg_fill);
            }
            let ink = if response.hovered() || response.has_focus() {
                widget.fg_stroke.color
            } else {
                foreground
            };
            let center = rect.center();
            let delta = egui::vec2(3.2, 3.2);
            let opposite = egui::vec2(3.2, -3.2);
            let stroke = egui::Stroke::new(1.45_f32, ink);
            ui.painter()
                .line_segment([center - delta, center + delta], stroke);
            ui.painter()
                .line_segment([center - opposite, center + opposite], stroke);
            if response.clicked() {
                action = Some(Command::CloseTab(document.id));
            }
            response.context_menu(|ui| menu(ui, &mut action));
            response.on_hover_text("Close tab");
        }
    }
    action
}

fn truncate_tab_name(name: &str, max_chars: usize) -> String {
    let mut chars = name.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}...")
    } else {
        prefix
    }
}

pub fn status(
    ctx: &egui::Context,
    document: &Document,
    config: &Config,
    extra: impl FnOnce(&mut Ui),
) {
    let height = config.interface.status_bar_height
        * config.animations.status_bar.progress(
            ctx,
            "status animation",
            config.interface.show_status_bar,
            config.animations.enabled,
        );
    if height <= 0.0 {
        return;
    }
    egui::TopBottomPanel::bottom("status")
        .frame(egui::Frame::NONE.fill(config.palette().surface_container_high))
        .show_separator_line(false)
        .exact_height(height)
        .show(ctx, |ui| {
            let mut area = ui.max_rect().shrink2(egui::vec2(12.0, 0.0));
            area.max.y = area.min.y + config.interface.status_bar_height;
            let mut bar = ui.new_child(
                UiBuilder::new()
                    .max_rect(area)
                    .layout(Layout::left_to_right(Align::Center)),
            );
            let name = document.name();
            let label = if document.dirty() {
                format!("{name} *")
            } else {
                name
            };
            let (line, column) = document.position();
            let lines = document.line_count();
            let encoding = document.encoding();
            let ending = document.ending.label();
            let unit = if lines == 1 { "line" } else { "lines" };
            bar.with_layout(Layout::right_to_left(Align::Center), |ui| {
                ui.label(
                    RichText::new(if ui.available_width() < 520.0 {
                        format!("Ln {line}, Col {column}")
                    } else {
                        format!(
                            "{lines} {unit}     {encoding}     {ending}     Ln {line}, Col {column}"
                        )
                    })
                    .size(config.interface.status_bar_font_size),
                );
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
                    if document.virtualized() && ui.available_width() > 320.0 {
                        ui.label(RichText::new("Large file").color(config.palette().primary))
                            .on_hover_text("Only visible rows are rendered");
                    }
                    extra(ui);
                    ui.add(
                        egui::Label::new(
                            RichText::new(label).size(config.interface.status_bar_font_size),
                        )
                        .truncate(),
                    )
                    .on_hover_text(document.display_path());
                });
            });
        });
}

struct SyntaxLayouts {
    syntaxes: &'static SyntaxSet,
    theme: SyntaxTheme,
    cached: HashMap<u64, HighlightedDocument>,
}

#[derive(Clone, PartialEq)]
struct SyntaxStyle {
    syntax: usize,
    font: FontId,
}

struct HighlightedDocument {
    style: SyntaxStyle,
    job: LayoutJob,
    checkpoints: Vec<HighlightCheckpoint>,
}

struct HighlightCheckpoint {
    byte: usize,
    sections: usize,
    highlight: HighlightState,
    parse: ParseState,
}

const HIGHLIGHT_CHECKPOINT_LINES: usize = 64;

fn syntaxes() -> &'static SyntaxSet {
    static SYNTAXES: std::sync::OnceLock<SyntaxSet> = std::sync::OnceLock::new();
    SYNTAXES.get_or_init(two_face::syntax::extra_newlines)
}

fn find_syntax<'a>(
    syntaxes: &'a SyntaxSet,
    path: Option<&std::path::Path>,
    text: &str,
) -> Option<&'a syntect::parsing::SyntaxReference> {
    path.and_then(|path| {
        let name = path.file_name()?.to_str()?;
        syntaxes
            .find_syntax_by_extension(name)
            .or_else(|| syntaxes.find_syntax_by_name(name))
            .or_else(|| syntaxes.find_syntax_by_extension(path.extension()?.to_str()?))
    })
    .or_else(|| {
        text.lines()
            .next()
            .and_then(|first| syntaxes.find_syntax_by_first_line(first))
    })
}

pub(crate) fn minimap_colors(
    path: Option<&std::path::Path>,
    text: &str,
    palette: Palette,
    stopped: impl Fn() -> bool,
) -> Vec<Vec<(usize, usize, Color32)>> {
    let layouts = SyntaxLayouts::new(palette);
    let Some(syntax) = find_syntax(layouts.syntaxes, path, text) else {
        return Vec::new();
    };
    let mut highlighter = HighlightLines::new(syntax, &layouts.theme);
    let mut lines = Vec::new();
    for line in LinesWithEndings::from(text).take(16_384) {
        if stopped() {
            break;
        }
        if line.len() > 4096 {
            return Vec::new();
        }
        let Ok(tokens) = highlighter.highlight_line(line, layouts.syntaxes) else {
            return Vec::new();
        };
        let mut spans = Vec::new();
        let mut column = 0;
        for (style, part) in tokens {
            let color =
                Color32::from_rgb(style.foreground.r, style.foreground.g, style.foreground.b);
            for ch in part.chars() {
                if column >= 80 {
                    break;
                }
                if !ch.is_whitespace() {
                    let start = column;
                    column += 1;
                    match spans.last_mut() {
                        Some((_, end, ink)) if *end == start && *ink == color => *end = column,
                        _ => spans.push((start, column, color)),
                    }
                } else {
                    column += if ch == '\t' { 4 } else { 1 };
                }
            }
        }
        lines.push(spans);
    }
    lines
}

impl SyntaxLayouts {
    fn new(palette: Palette) -> Self {
        let color = |value: Color32| syntect::highlighting::Color {
            r: value.r(),
            g: value.g(),
            b: value.b(),
            a: 255,
        };
        let mut theme = SyntaxTheme::default();
        theme.settings.foreground = Some(color(palette.on_surface));
        for (scope, ink) in [
            ("keyword, storage, entity.name.tag", palette.primary),
            ("string", palette.secondary),
            ("constant, support.type", palette.tertiary),
            ("comment", palette.outline),
        ] {
            theme.scopes.push(ThemeItem {
                scope: scope.parse().expect("built-in syntax scope"),
                style: StyleModifier {
                    foreground: Some(color(ink)),
                    ..Default::default()
                },
            });
        }
        Self {
            syntaxes: syntaxes(),
            theme,
            cached: HashMap::new(),
        }
    }

    fn highlight(
        &mut self,
        id: u64,
        path: Option<&std::path::Path>,
        text: &str,
        font: &FontId,
        foreground: Color32,
    ) -> LayoutJob {
        let syntax = find_syntax(self.syntaxes, path, text);
        let Some(syntax) = syntax else {
            self.cached.remove(&id);
            return LayoutJob::simple(text.to_owned(), font.clone(), foreground, f32::INFINITY);
        };
        let style = SyntaxStyle {
            syntax: self
                .syntaxes
                .syntaxes()
                .iter()
                .position(|candidate| std::ptr::eq(candidate, syntax))
                .expect("syntax in this set"),
            font: font.clone(),
        };
        let cached = self
            .cached
            .entry(id)
            .or_insert_with(|| HighlightedDocument {
                style: style.clone(),
                job: LayoutJob::default(),
                checkpoints: Vec::new(),
            });
        if cached.style == style && cached.job.text == text {
            return cached.job.clone();
        }
        if cached.style != style {
            cached.style = style;
            cached.job = LayoutJob::default();
            cached.checkpoints.clear();
        }
        let theme = &self.theme;
        let prefix = cached
            .job
            .text
            .bytes()
            .zip(text.bytes())
            .take_while(|(previous, current)| previous == current)
            .count();
        let old_len = cached.job.text.len();
        let suffix = cached.job.text.as_bytes()[prefix..]
            .iter()
            .rev()
            .zip(text.as_bytes()[prefix..].iter().rev())
            .take_while(|(old, new)| old == new)
            .count();
        let prefix_points = cached
            .checkpoints
            .partition_point(|point| point.byte <= prefix);
        let old_points = cached.checkpoints.split_off(prefix_points);
        let old_section_start = cached.checkpoints.last().map_or(0, |point| point.sections);
        let old_sections = cached.job.sections.split_off(old_section_start);
        let shift = text.len() as isize - old_len as isize;
        let mut suffix_points = old_points
            .into_iter()
            .filter(|point| point.byte >= old_len - suffix)
            .peekable();
        let (offset, mut highlighter) = if let Some(checkpoint) = cached.checkpoints.last() {
            cached.job.text.truncate(checkpoint.byte);
            cached.job.sections.truncate(checkpoint.sections);
            (
                checkpoint.byte,
                HighlightLines::from_state(
                    theme,
                    checkpoint.highlight.clone(),
                    checkpoint.parse.clone(),
                ),
            )
        } else {
            cached.job = LayoutJob::default();
            (0, HighlightLines::new(syntax, theme))
        };
        let mut old_sections = old_sections.into_iter();
        for (index, line) in LinesWithEndings::from(&text[offset..]).enumerate() {
            let byte = cached.job.text.len();
            while suffix_points
                .peek()
                .is_some_and(|point| point.byte.saturating_add_signed(shift) < byte)
            {
                suffix_points.next();
            }
            let candidate = suffix_points
                .peek()
                .filter(|point| point.byte.saturating_add_signed(shift) == byte);
            if (index > 0 && index % HIGHLIGHT_CHECKPOINT_LINES == 0) || candidate.is_some() {
                let (highlight, parse) = highlighter.state();
                if let Some(old) = candidate
                    && old.highlight == highlight
                    && old.parse == parse
                {
                    let section_shift = cached.job.sections.len() as isize - old.sections as isize;
                    let skip = old.sections - old_section_start;
                    cached.job.text.push_str(&text[byte..]);
                    cached
                        .job
                        .sections
                        .extend(old_sections.by_ref().skip(skip).map(|mut section| {
                            section.byte_range =
                                section.byte_range.start.saturating_add_signed(shift)
                                    ..section.byte_range.end.saturating_add_signed(shift);
                            section
                        }));
                    cached.checkpoints.extend(suffix_points.map(|mut point| {
                        point.byte = point.byte.saturating_add_signed(shift);
                        point.sections = point.sections.saturating_add_signed(section_shift);
                        point
                    }));
                    break;
                }
                highlighter = HighlightLines::from_state(theme, highlight.clone(), parse.clone());
                if cached
                    .checkpoints
                    .last()
                    .is_none_or(|point| point.byte < byte)
                {
                    cached.checkpoints.push(HighlightCheckpoint {
                        byte,
                        sections: cached.job.sections.len(),
                        highlight,
                        parse,
                    });
                }
            }
            let Ok(segments) = highlighter.highlight_line(line, self.syntaxes) else {
                self.cached.remove(&id);
                return LayoutJob::simple(text.to_owned(), font.clone(), foreground, f32::INFINITY);
            };
            for (style, segment) in segments {
                let color = style.foreground;
                cached.job.append(
                    segment,
                    0.0,
                    TextFormat::simple(font.clone(), Color32::from_rgb(color.r, color.g, color.b)),
                );
            }
        }
        cached.job.clone()
    }
}

#[derive(Default)]
pub struct SearchBar {
    open: bool,
    focus_query: bool,
    direction: Option<bool>,
    show_replacement: bool,
    query: String,
    replacement: String,
    document: Option<(u64, u64)>,
    matches: Vec<usize>,
    current: usize,
    highlight: Option<std::ops::Range<usize>>,
}

impl SearchBar {
    pub fn toggle(&mut self) {
        if self.open {
            self.close();
        } else {
            self.open = true;
            self.focus_query = true;
        }
    }

    pub fn close(&mut self) {
        self.open = false;
        self.direction = None;
        self.matches = Vec::new();
        self.document = None;
        self.highlight = None;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn highlight(&self) -> Option<&std::ops::Range<usize>> {
        self.highlight.as_ref().filter(|_| self.open)
    }

    fn update_matches(&mut self, document: &Document) {
        let previous = self.document.replace((document.id, document.revision));
        if self.query.is_empty() {
            self.matches.clear();
        } else if let Some(edit) = document.last_edit
            && previous == Some((document.id, document.revision.saturating_sub(1)))
        {
            self.repair_matches(&document.text, edit);
        } else {
            self.matches.clear();
            self.matches.extend(
                document
                    .text
                    .match_indices(&self.query)
                    .map(|(start, _)| start),
            );
        }
    }

    fn repair_matches(&mut self, text: &str, edit: crate::document::Edit) {
        let width = self.query.len();
        let first = self
            .matches
            .partition_point(|&start| start + width <= edit.start);
        let preserved = first.checked_sub(1).map_or(0, |i| self.matches[i] + width);
        let from = text.ceil_char_boundary(edit.start.saturating_sub(width - 1).max(preserved));
        let delta = edit.new_end as isize - edit.old_end as isize;
        let mut suffix = self.matches.len();
        let mut changed = Vec::new();
        for (offset, _) in text[from..].match_indices(&self.query) {
            let start = from + offset;
            if start >= edit.new_end
                && let Ok(index) = self
                    .matches
                    .binary_search(&start.saturating_add_signed(-delta))
            {
                suffix = index;
                break;
            }
            changed.push(start);
        }
        if delta != 0 {
            for start in &mut self.matches[suffix..] {
                *start = start.saturating_add_signed(delta);
            }
        }
        self.matches.splice(first..suffix, changed);
    }

    fn refresh_after_edit(&mut self, document: &Document) {
        self.update_matches(document);
        let byte = document.byte_at_char(document.cursor);
        self.current = self
            .matches
            .partition_point(|&start| start + self.query.len() < byte);
        if self.current == self.matches.len() {
            self.current = 0;
        }
        self.highlight = self.matches.get(self.current).map(|found| {
            let start = document.char_at_byte(*found);
            start..start + self.query.chars().count()
        });
    }

    fn select(&mut self, document: &mut Document) {
        self.highlight = None;
        if let Some(found) = self.matches.get(self.current) {
            let start = document.char_at_byte(*found);
            let end = start + self.query.chars().count();
            document.cursor = end;
            document.selection = Some(start..end);
            self.highlight = Some(start..end);
        }
    }

    fn replace_all(&mut self, document: &mut Document) {
        let cursor = document.byte_at_char(document.cursor);
        let mut position = cursor;
        for &start in &self.matches {
            if start >= cursor {
                break;
            }
            position = position - (start + self.query.len()).min(cursor).saturating_sub(start)
                + self.replacement.len();
        }
        let replaced = document.text.replace(&self.query, &self.replacement);
        document.replace_chars(0..usize::MAX, &replaced);
        let cursor = document.char_at_byte(position);
        document.cursor = cursor;
        document.selection = Some(cursor..cursor);
        document.selected_range = None;
        self.refresh_after_edit(document);
    }

    pub fn query_id() -> egui::Id {
        egui::Id::new("search query")
    }

    pub fn request_match(&mut self, forward: bool) {
        self.direction = Some(forward);
    }

    pub fn show(&mut self, ui: &mut Ui, document: &mut Document, pane: u64) {
        if !self.open {
            return;
        }
        let direction = self.direction.take();
        let mut previous = direction == Some(false);
        let mut next = direction == Some(true);
        let mut replace = false;
        let mut replace_all = false;
        ui.horizontal_wrapped(|ui| {
            let query_width = (ui.available_width() - 170.0).clamp(65.0, 180.0);
            let query = ui.add(
                TextEdit::singleline(&mut self.query)
                    .id(Self::query_id())
                    .desired_width(query_width)
                    .margin(egui::Margin::symmetric(8, 5))
                    .hint_text("Find in file"),
            );
            if std::mem::take(&mut self.focus_query) {
                query.request_focus();
            }
            if query.changed() {
                self.document = None;
                self.update_matches(document);
                self.current = 0;
                self.select(document);
            } else if self.document != Some((document.id, document.revision)) {
                self.refresh_after_edit(document);
            }
            let count = self.matches.len();
            ui.label(if count == 0 {
                "0 matches".to_owned()
            } else {
                format!("{} of {count}", self.current + 1)
            });
            previous |= ui
                .add_enabled(count > 0, egui::Button::new("↑"))
                .on_hover_text("Previous match")
                .clicked();
            next |= ui
                .add_enabled(count > 0, egui::Button::new("↓"))
                .on_hover_text("Next match")
                .clicked();
            ui.toggle_value(&mut self.show_replacement, "Replace…");
            if ui.button("×").on_hover_text("Close search").clicked() {
                self.close();
                ui.memory_mut(|memory| memory.request_focus(Editor::id(document, pane)));
            }
        });
        if self.show_replacement {
            ui.horizontal_wrapped(|ui| {
                ui.add(
                    TextEdit::singleline(&mut self.replacement)
                        .desired_width(155.0)
                        .hint_text("Replace with"),
                );
                replace = ui
                    .add_enabled(!self.matches.is_empty(), egui::Button::new("Replace"))
                    .clicked();
                replace_all = ui
                    .add_enabled(!self.matches.is_empty(), egui::Button::new("Replace all"))
                    .clicked();
            });
        }
        ui.separator();

        if (replace || replace_all) && self.replacement != self.query {
            let id = Editor::id(document, pane);
            if !document.virtualized() {
                let mut state = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
                let before = CCursorRange::one(CCursor::new(document.cursor));
                let mut undoer = state.undoer();
                undoer.add_undo(&(before, document.text.clone()));
                state.set_undoer(undoer);
                state.store(ui.ctx(), id);
            }
            if replace_all {
                self.replace_all(document);
            } else {
                let byte = self.matches[self.current];
                let end = byte + self.replacement.len();
                let start = document.char_at_byte(byte);
                document
                    .replace_chars(start..start + self.query.chars().count(), &self.replacement);
                self.update_matches(document);
                self.current = self.matches.partition_point(|&start| start < end);
                if self.current == self.matches.len() {
                    self.current = 0;
                }
                self.select(document);
                if self.matches.is_empty() {
                    let cursor = document.char_at_byte(end);
                    document.cursor = cursor;
                    document.selection = Some(cursor..cursor);
                }
            }
            ui.memory_mut(|memory| memory.request_focus(id));
        } else if !self.matches.is_empty() && (next || previous || replace) {
            let step = if previous { self.matches.len() - 1 } else { 1 };
            self.current = (self.current + step) % self.matches.len();
            self.select(document);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn editor_frame(
        ctx: &egui::Context,
        editor: &mut Editor,
        doc: &mut Document,
        pane: u64,
        keys: &[egui::Key],
    ) {
        let input = egui::RawInput {
            events: keys
                .iter()
                .map(|&key| egui::Event::Key {
                    key,
                    physical_key: None,
                    pressed: true,
                    repeat: false,
                    modifiers: egui::Modifiers::NONE,
                })
                .collect(),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            ctx.memory_mut(|memory| memory.request_focus(Editor::id(doc, pane)));
            egui::CentralPanel::default().show(ctx, |ui| {
                editor.show(ui, doc, &Config::default(), pane, None);
            });
        });
    }

    #[test]
    fn tab_close_button_is_optional_and_targets_the_clicked_document_id() {
        fn close_icon(shape: &egui::Shape) -> Option<egui::Pos2> {
            match shape {
                egui::Shape::LineSegment { points, .. }
                    if ((points[1].x - points[0].x).abs() - 6.4).abs() < 0.1
                        && ((points[1].y - points[0].y).abs() - 6.4).abs() < 0.1 =>
                {
                    Some(points[0].lerp(points[1], 0.5))
                }
                egui::Shape::Vec(shapes) => shapes.iter().find_map(close_icon),
                _ => None,
            }
        }

        let ctx = egui::Context::default();
        let mut config = Config::default();
        config.interface.show_tabs = true;
        let mut documents = Documents::default();
        let first = documents.current().id;
        documents.create();
        let frame = |config: &Config, events| {
            let mut action = None;
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(egui::Rect::from_min_size(
                        egui::Pos2::ZERO,
                        egui::vec2(640.0, 420.0),
                    )),
                    events,
                    ..Default::default()
                },
                |ctx| action = tabs(ctx, &documents, config, true),
            );
            (
                action,
                output
                    .shapes
                    .iter()
                    .find_map(|shape| close_icon(&shape.shape)),
            )
        };
        assert!(frame(&config, Vec::new()).1.is_none());
        config.interface.show_tab_close_button = true;
        let pos = frame(&config, Vec::new()).1.expect("close icon painted");
        let button = |pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&config, vec![egui::Event::PointerMoved(pos), button(true)]);
        assert!(
            matches!(frame(&config, vec![button(false)]).0, Some(Command::CloseTab(id)) if id == first)
        );
    }

    #[test]
    fn line_number_divider_respects_interface_settings() {
        for (settings, expected) in [
            ("show_line_numbers = true", true),
            (
                "show_line_numbers = true\nshow_line_number_divider = false",
                false,
            ),
            (
                "show_line_numbers = false\nshow_line_number_divider = true",
                false,
            ),
        ] {
            let config: Config = toml::from_str(&format!("[interface]\n{settings}")).unwrap();
            let ctx = egui::Context::default();
            let mut editor = Editor::default();
            let mut documents = Documents::default();
            let output = ctx.run(egui::RawInput::default(), |ctx| {
                egui::CentralPanel::default().show(ctx, |ui| {
                    editor.show(ui, documents.current_mut(), &config, 0, None);
                });
            });
            let has_divider = output.shapes.iter().any(|clipped| {
                matches!(&clipped.shape, egui::Shape::LineSegment { points, .. }
                    if points[0].x == points[1].x
                        && points[0].y == clipped.clip_rect.top()
                        && points[1].y == clipped.clip_rect.bottom())
            });
            assert_eq!(has_divider, expected, "{settings}");
        }
    }

    #[test]
    fn text_edit_backspace_at_visual_line_boundaries() {
        use egui::Key::{Backspace, Delete, End};
        for (source, line, column, keys, expected, position) in [
            ("abc\nnext", 1, 1, &[End, Backspace][..], "ab\nnext", (1, 3)),
            (
                "abc\r\nnext",
                1,
                1,
                &[End, Backspace][..],
                "ab\r\nnext",
                (1, 3),
            ),
            (
                "猫🦀\r\n次",
                1,
                1,
                &[End, Backspace][..],
                "猫\r\n次",
                (1, 2),
            ),
            ("abc\nnext", 2, 1, &[Backspace][..], "abcnext", (1, 4)),
            ("abc\r\nnext", 2, 1, &[Backspace][..], "abcnext", (1, 4)),
            ("abc\nnext", 1, 1, &[End, Delete][..], "abcnext", (1, 4)),
            ("abc\r\nnext", 1, 1, &[End, Delete][..], "abcnext", (1, 4)),
            (
                "abc\n\nnext",
                2,
                1,
                &[End, Backspace][..],
                "abc\nnext",
                (1, 4),
            ),
            (
                "abc\r\n\r\nnext",
                2,
                1,
                &[End, Backspace][..],
                "abc\r\nnext",
                (1, 4),
            ),
            ("\r\nnext", 1, 1, &[End, Backspace][..], "\r\nnext", (1, 1)),
            ("a\n猫🦀", 2, 1, &[End, Backspace][..], "a\n猫", (2, 2)),
            ("a\r\n猫🦀", 2, 1, &[End, Backspace][..], "a\r\n猫", (2, 2)),
            ("a\r\n", 2, 1, &[Backspace][..], "a", (1, 2)),
        ] {
            let ctx = egui::Context::default();
            let mut editor = Editor::default();
            let mut documents = Documents::default();
            let doc = documents.current_mut();
            doc.text = source.to_owned();
            doc.text_changed();
            doc.goto(line, column).unwrap();
            editor_frame(&ctx, &mut editor, doc, 0, &[]);
            editor_frame(&ctx, &mut editor, doc, 0, keys);
            assert_eq!(doc.text, expected, "{source:?} at {line}:{column}");
            assert_eq!(doc.position(), position, "{source:?} at {line}:{column}");
        }
    }

    #[test]
    fn text_edit_backspace_after_editing_and_switching_panes() {
        use egui::Key::{Backspace, End, Enter};

        let ctx = egui::Context::default();
        let mut editor = Editor::default();
        let mut documents = Documents::default();
        let doc = documents.current_mut();
        doc.text = "猫🦀\r\nnext".into();
        doc.set_ending(LineEnding::Crlf).unwrap();

        doc.goto(1, 1).unwrap();
        editor_frame(&ctx, &mut editor, doc, 0, &[End]);
        assert_eq!(doc.cursor, 2);
        doc.goto(2, 5).unwrap();
        editor_frame(&ctx, &mut editor, doc, 1, &[Enter]);
        assert_eq!(doc.text, "猫🦀\r\nnext\r\n");
        editor_frame(&ctx, &mut editor, doc, 0, &[Backspace]);
        assert_eq!(doc.text, "猫\r\nnext\r\n");
        assert_eq!(doc.position(), (1, 2));
        editor_frame(&ctx, &mut editor, doc, 1, &[Backspace]);
        assert_eq!(doc.text, "猫\r\nnext");
        assert_eq!(doc.position(), (2, 5));
    }

    #[test]
    fn editor_insertions_and_deletions_preserve_indentation_and_crlf() {
        use egui::TextBuffer;
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.text = "  猫".into();
        doc.set_ending(LineEnding::Crlf).unwrap();
        let config = crate::config::Editor {
            tab_size: 3,
            insert_spaces: true,
            auto_indent: true,
            ..Default::default()
        };
        let mut buffer = EditBuffer {
            document: doc,
            config: &config,
        };
        assert_eq!(buffer.insert_text("\n", 3), 4);
        assert_eq!(buffer.as_str(), "  猫\r\n  ");
        assert_eq!(buffer.insert_text("\t", 7), 1);
        assert_eq!(buffer.as_str(), "  猫\r\n   ");
        let cursor = buffer.delete_previous_char(CCursor::new(5));
        assert_eq!(cursor.index, 3);
        assert_eq!(buffer.as_str(), "  猫   ");
    }

    #[test]
    fn search_index_tracks_overlapping_patterns_and_unicode_edits() {
        for query in ["a", "aa", "aba", "猫猫", "а猫", "\r\n", "a猫a"] {
            let mut docs = Documents::default();
            let doc = docs.current_mut();
            doc.replace_chars(0..0, &"aaaaaababa猫猫猫а猫\r\na猫a".repeat(12));
            let mut bar = SearchBar {
                query: query.into(),
                ..Default::default()
            };
            bar.refresh_after_edit(doc);
            let mut seed = 41_u32;
            for step in 0..500 {
                seed = seed.wrapping_mul(1664525).wrapping_add(1013904223);
                let start = seed as usize % (doc.text.chars().count() + 1);
                let end = start + (seed >> 16) as usize % 5;
                let replacement = ["", "a", "猫", "а猫", "aba", "aaaaa", "\r\n"][step % 7];
                doc.replace_chars(start..end, replacement);
                if step % 13 == 0 {
                    doc.replace_chars(0..0, "猫");
                }
                bar.refresh_after_edit(doc);
                let expected: Vec<_> = doc.text.match_indices(query).map(|(i, _)| i).collect();
                assert_eq!(bar.matches, expected, "{query:?} step {step}");
            }
            bar.close();
            assert_eq!(bar.matches.capacity(), 0);
        }
    }

    #[test]
    fn large_view_keeps_global_cursors_and_only_paints_the_viewport() {
        let ctx = egui::Context::default();
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.text = "abc猫\r\n".repeat(100_000);
        doc.text_changed();
        assert!(doc.virtualized());
        let mut editor = Editor::default();
        let mut frame = |doc: &mut Document, events| {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    egui::vec2(800.0, 480.0),
                )),
                events,
                ..Default::default()
            };
            let output = ctx.run(input, |ctx| {
                ctx.memory_mut(|mem| mem.request_focus(Editor::id(doc, 0)));
                egui::CentralPanel::default().show(ctx, |ui| {
                    editor.show(ui, doc, &Config::default(), 0, None);
                });
            });
            assert!(output.shapes.len() < 200);
            output
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        frame(doc, vec![]);
        doc.goto(90_001, 1).unwrap();
        frame(doc, vec![]);
        let output = frame(doc, vec![egui::Event::Text("Ж".into())]);
        assert!(
            output
                .shapes
                .iter()
                .any(|s| matches!(&s.shape,egui::Shape::Text(t) if t.galley.text() == "Жabc猫"))
        );
        assert_eq!(doc.position(), (90_001, 2));
        frame(doc, vec![key(egui::Key::Z, egui::Modifiers::COMMAND)]);
        assert_eq!(doc.position(), (90_001, 1));
        frame(doc, vec![key(egui::Key::Backspace, egui::Modifiers::NONE)]);
        assert_eq!(doc.position(), (90_000, 5));
        assert_eq!(doc.line_count(), 100_000);
        frame(
            doc,
            vec![
                key(egui::Key::A, egui::Modifiers::COMMAND),
                egui::Event::Paste("全".into()),
            ],
        );
        assert_eq!(doc.text, "全");
        frame(doc, vec![key(egui::Key::Z, egui::Modifiers::COMMAND)]);
        assert_eq!(doc.line_count(), 100_000);
        frame(doc, vec![key(egui::Key::Y, egui::Modifiers::COMMAND)]);
        assert_eq!(doc.text, "全");
        assert!(editor.layouts.is_empty());
    }

    #[test]
    fn large_paste_keeps_selection_and_undo_across_renderer_change() {
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.replace_chars(0..0, "one two");
        doc.cursor = 7;
        doc.selected_range = Some(4..7);
        let ctx = egui::Context::default();
        let mut editor = Editor::default();
        let text = "猫".repeat(200_000);
        let input = egui::RawInput {
            events: vec![egui::Event::Paste(text.clone())],
            screen_rect: Some(egui::Rect::from_min_size(
                egui::Pos2::ZERO,
                egui::vec2(640.0, 480.0),
            )),
            ..Default::default()
        };
        let _ = ctx.run(input, |ctx| {
            ctx.memory_mut(|mem| mem.request_focus(Editor::id(doc, 0)));
            egui::CentralPanel::default().show(ctx, |ui| {
                editor.show(ui, doc, &Config::default(), 0, None);
            });
        });
        assert!(doc.virtualized());
        assert_eq!(&doc.text[4..], text);
        assert!(editor.layouts.is_empty());
        assert_eq!(doc.byte_at_char(150_004), 450_004);
        doc.replay(false);
        assert_eq!(doc.text, "one two");
        doc.replay(true);
        assert_eq!(doc.byte_at_char(190_004), 570_004);
    }

    #[test]
    fn wrapped_row_index_matches_fresh_layout_after_edits() {
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.replace_chars(0..0, "ab\tcd猫abcdef\r\n\txyz\n1234567890");
        let mut rows = RowMap::default();
        rows.update(doc, 4, 4);
        for (start, end, text) in [
            (0, 2, ""),
            (2, 2, "🐈🐈🐈🐈🐈"),
            (1, 4, "\n"),
            (5, 6, "a"),
            (0, 0, "\t"),
        ] {
            doc.replace_chars(start..end, text);
            rows.update(doc, 4, 4);
            let mut reference = RowMap::default();
            reference.update(doc, 4, 4);
            assert_eq!(rows.count(doc), reference.count(doc));
            for i in 0..rows.count(doc) {
                let (line, range) = rows.span(doc, i);
                assert_eq!((line, range.clone()), reference.span(doc, i));
                assert_eq!(rows.locate(doc, range.start), i);
                assert!(cell_count(doc.slice_chars(range), 4) <= 4);
            }
        }
    }

    #[test]
    fn pane_layout_survives_idle_frames_and_releases_closed_documents() {
        let ctx = egui::Context::default();
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.replace_chars(0..0, "one\ntwo");
        let mut editor = Editor::default();
        editor_frame(&ctx, &mut editor, doc, 0, &[]);
        let original = editor.layouts[&0].galley.clone();
        editor_frame(&ctx, &mut editor, doc, 0, &[]);
        assert!(Arc::ptr_eq(&original, &editor.layouts[&0].galley));
        doc.replace_chars(0..3, "猫");
        editor_frame(&ctx, &mut editor, doc, 0, &[]);
        assert_eq!(editor.layouts[&0].galley.text(), "猫\ntwo");
        assert_eq!(editor.layouts[&0].wrapped_starts, [1]);
        editor.retain_documents(&ctx, &HashSet::new());
        assert!(editor.layouts.is_empty());
        assert!(editor.shared_state.is_empty());
        assert!(editor.prepared_views.is_empty());
    }

    #[test]
    fn previous_match_wraps_to_last_unicode_selection() {
        let ctx = egui::Context::default();
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.replace_chars(0..0, "猫 a 猫");
        let mut search = SearchBar {
            open: true,
            query: "猫".into(),
            ..Default::default()
        };
        search.request_match(false);
        let _ = ctx.run(Default::default(), |ctx| {
            egui::CentralPanel::default().show(ctx, |ui| search.show(ui, doc, 0));
        });
        assert_eq!(doc.selection, Some(4..5));
    }

    #[test]
    #[ignore = "manual large-document timing"]
    fn large_document_edit_latency() {
        use std::{hint::black_box, time::Instant};

        let source = "let token = \"猫\";\n".repeat(100_000);
        for at_end in [false, true] {
            for search_open in [false, true] {
                let mut docs = Documents::default();
                let doc = docs.current_mut();
                doc.text.clone_from(&source);
                doc.text_changed();
                let mut bar = SearchBar {
                    open: search_open,
                    query: "token".into(),
                    ..Default::default()
                };
                if search_open {
                    bar.refresh_after_edit(doc);
                }
                let cursor = if at_end { source.chars().count() } else { 0 };
                let mut times = Vec::new();
                for sample in 0..35 {
                    let start = Instant::now();
                    doc.replace_chars(cursor..cursor, "x");
                    doc.cursor = cursor + 1;
                    let indexed = start.elapsed();
                    if search_open {
                        bar.refresh_after_edit(doc);
                        assert_eq!(bar.matches.len(), 100_000);
                    }
                    black_box((&*doc, &bar));
                    let elapsed = start.elapsed();
                    if sample >= 4 {
                        times.push((elapsed, indexed));
                    }
                    doc.replace_chars(cursor..cursor + 1, "");
                    doc.cursor = cursor;
                    if search_open {
                        bar.refresh_after_edit(doc);
                    }
                }
                times.sort_unstable();
                let (total, index) = times[times.len() / 2];
                println!(
                    "end={at_end} search={search_open} median={total:?} edit_and_index={index:?}"
                );
            }
        }
    }

    #[test]
    fn replace_all_tracks_the_cursor_across_unicode_replacements() {
        for (replacement, expected) in [("ёж", 7), ("", 3), ("猫猫猫", 9)] {
            let mut docs = Documents::default();
            let doc = docs.current_mut();
            doc.replace_chars(0..0, "猫猫\r\nя猫猫!");
            doc.cursor = 6;
            let mut bar = SearchBar {
                query: "猫猫".into(),
                replacement: replacement.into(),
                ..Default::default()
            };
            bar.refresh_after_edit(doc);
            bar.replace_all(doc);
            assert_eq!(doc.cursor, expected);
            assert_eq!(doc.selection, Some(expected..expected));
            assert_eq!(doc.text, format!("{replacement}\r\nя{replacement}!"));
        }
    }

    #[test]
    fn restoring_a_reverse_selection_keeps_the_active_end() {
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.replace_chars(0..0, "абвгд");
        doc.cursor = 1;
        doc.selection = Some(1..4);
        editor_frame(
            &egui::Context::default(),
            &mut Editor::default(),
            doc,
            0,
            &[],
        );
        assert_eq!(doc.cursor, 1);
        assert_eq!(doc.selected_range, Some(1..4));
    }

    #[test]
    fn refreshing_search_preserves_the_editing_cursor() {
        let mut docs = Documents::default();
        let doc = docs.current_mut();
        doc.text = "cat cat\nxsecond".into();
        doc.text_changed();
        doc.cursor = 9;
        let mut bar = SearchBar {
            query: "cat".into(),
            ..Default::default()
        };
        bar.refresh_after_edit(doc);
        assert_eq!(bar.matches.len(), 2);
        assert_eq!(doc.cursor, 9);
        assert_eq!(doc.selection, None);
    }

    #[test]
    fn minimap_uses_syntax_roles_and_ignores_whitespace() {
        let palette = Config::default().palette();
        let rows = minimap_colors(
            Some(std::path::Path::new("sample.rs")),
            "\tconst NAME: &str = \"a\";\n// note\n",
            palette,
            || false,
        );
        assert_eq!(rows[0][0], (4, 9, palette.primary));
        assert!(
            rows[0]
                .iter()
                .any(|&(_, _, color)| color == palette.secondary)
        );
        assert!(
            rows[1]
                .iter()
                .all(|&(_, _, color)| color == palette.outline)
        );
    }

    #[test]
    fn extra_languages_produce_styled_tokens() {
        let mut layouts = SyntaxLayouts::new(Config::default().palette());
        let font = FontId::monospace(16.0);
        for (path, text) in [
            ("app.ts", "const greeting: string = 'hello';"),
            ("main.tsx", "export const App = () => <div>Hello</div>;"),
            ("build.zig", "const name = \"synth\";"),
            ("app.kt", "val name = \"synth\""),
            ("theme.toml", "mode = 'dark'"),
            ("Dockerfile", "FROM alpine:latest"),
        ] {
            let job = layouts.highlight(
                0,
                Some(std::path::Path::new(path)),
                text,
                &font,
                Color32::WHITE,
            );
            assert_eq!(job.text, text);
            assert!(
                job.sections
                    .iter()
                    .any(|s| s.format.color != job.sections[0].format.color),
                "{path}"
            );
        }
    }

    #[test]
    fn incremental_highlighting_matches_a_full_pass_after_multiline_edits() {
        let mut layouts = SyntaxLayouts::new(Config::default().palette());
        let path = Some(std::path::Path::new("file.rs"));
        let font = FontId::monospace(16.0);
        let mut text = "let value = 1;\n".repeat(90);
        text.push_str("/* begin\n");
        text.push_str(&"inside\n".repeat(80));
        text.push_str("*/\nlet tail = 2;\n");
        layouts.highlight(1, path, &text, &font, Color32::WHITE);
        layouts.highlight(2, path, "fn main() {}", &font, Color32::WHITE);
        assert!(layouts.cached.contains_key(&1));
        for edited in [
            text.replace("inside\n*/", "changed\n*/"),
            text.replace("/* begin", "// begin"),
            text[..text.find("/* begin").unwrap()].to_owned(),
        ] {
            let incremental = layouts.highlight(1, path, &edited, &font, Color32::WHITE);
            let full = SyntaxLayouts::new(Config::default().palette()).highlight(
                1,
                path,
                &edited,
                &font,
                Color32::WHITE,
            );
            assert_eq!(incremental, full);
        }
    }

    #[test]
    fn truncation_respects_unicode_characters() {
        assert_eq!(truncate_tab_name("document.txt", 8), "document...");
        assert_eq!(truncate_tab_name("猫猫猫", 2), "猫猫...");
        assert_eq!(truncate_tab_name("short", 8), "short");
    }
}

#[derive(Default)]
struct RowMap {
    revision: Option<u64>,
    columns: usize,
    tab: usize,
    width: usize,
    breaks: Vec<WrapBreak>,
}

struct WrapBreak {
    row: usize,
    line: usize,
    column: usize,
}

impl RowMap {
    fn update(&mut self, doc: &Document, columns: usize, tab: usize) {
        if self.columns == columns && self.tab == tab {
            if self.revision == Some(doc.revision) {
                return;
            }
            if self.revision.and_then(|v| v.checked_add(1)) == Some(doc.revision)
                && let Some(edit) = doc.last_edit
            {
                self.revision = Some(doc.revision);
                let first = self.breaks.partition_point(|b| b.line < edit.line);
                let end = self.breaks.partition_point(|b| b.line <= edit.old_last);
                let mut replacement = Vec::new();
                for line in edit.line..=edit.new_last {
                    self.width =
                        self.width
                            .max(Self::measure(doc, line, columns, tab, &mut replacement));
                }
                let count = replacement.len();
                let delta = edit.new_last as isize - edit.old_last as isize;
                for (i, b) in replacement.iter_mut().enumerate() {
                    b.row = b.line + first + i + 1;
                }
                if delta != 0 || count != end - first {
                    for (i, b) in self.breaks[end..].iter_mut().enumerate() {
                        b.line = b.line.saturating_add_signed(delta);
                        b.row = b.line + first + count + i + 1;
                    }
                }
                if count > 0 || first != end {
                    self.breaks.splice(first..end, replacement);
                }
                return;
            }
        }
        self.columns = columns;
        self.tab = tab;
        self.revision = Some(doc.revision);
        self.breaks.clear();
        self.width = 0;
        for line in 0..doc.line_count() {
            self.width = self
                .width
                .max(Self::measure(doc, line, columns, tab, &mut self.breaks));
        }
    }

    fn measure(
        doc: &Document,
        line: usize,
        columns: usize,
        tab: usize,
        breaks: &mut Vec<WrapBreak>,
    ) -> usize {
        let len = doc.line_range(line).len();
        if columns != 0 && len.saturating_mul(tab) <= columns {
            return len;
        }
        let text = doc.line_text(line);
        if !text.contains('\t') {
            if columns != 0 {
                for column in (columns..len).step_by(columns) {
                    breaks.push(WrapBreak {
                        row: line + breaks.len() + 1,
                        line,
                        column,
                    });
                }
            }
            return len;
        }
        let mut width = 0;
        for (column, ch) in text.chars().take(len).enumerate() {
            let advance = if ch == '\t' { tab } else { 1 };
            if columns != 0 && width > 0 && width + advance > columns {
                breaks.push(WrapBreak {
                    row: line + breaks.len() + 1,
                    line,
                    column,
                });
                width = 0;
            }
            width += advance;
        }
        width
    }

    fn count(&self, doc: &Document) -> usize {
        doc.line_count() + self.breaks.len()
    }

    fn locate(&self, doc: &Document, pos: usize) -> usize {
        let line = doc.line_index(pos);
        let column = pos.saturating_sub(doc.line_range(line).start);
        line + self
            .breaks
            .partition_point(|b| (b.line, b.column) <= (line, column))
    }

    fn span(&self, doc: &Document, row: usize) -> (usize, std::ops::Range<usize>) {
        let row = row.min(self.count(doc) - 1);
        let index = self.breaks.partition_point(|b| b.row <= row);
        let line = row - index;
        let mut range = doc.line_range(line);
        if let Some(next) = self.breaks.get(index).filter(|b| b.line == line) {
            range.end = range.start + next.column;
        }
        if index > 0 && self.breaks[index - 1].line == line {
            range.start += self.breaks[index - 1].column;
        }
        (line, range)
    }
}

#[derive(Default)]
struct VirtualView {
    document: u64,
    rows: RowMap,
    anchor: Option<usize>,
    goal: Option<usize>,
    last_input: f64,
    preedit: String,
}

fn step_cursor(doc: &Document, at: usize, right: bool, word: bool) -> usize {
    let byte = doc.byte_at_char(at);
    if word {
        let advance = |chars: &mut dyn Iterator<Item = char>| {
            let mut distance = 0;
            for ch in chars {
                if word_char(ch) {
                    distance += 1;
                } else if distance > 0 {
                    break;
                } else {
                    return 1;
                }
            }
            distance
        };
        if right {
            let n = advance(&mut doc.text[byte..].chars());
            return doc.edit_cursor(
                at + n.max(if doc.text[byte..].starts_with("\r\n") {
                    2
                } else {
                    1
                }),
            );
        }
        return doc.edit_cursor(at.saturating_sub(advance(&mut doc.text[..byte].chars().rev())));
    }
    if right {
        doc.edit_cursor(at + 1 + usize::from(doc.text[byte..].starts_with("\r\n")))
    } else {
        doc.edit_cursor(at.saturating_sub(1))
    }
}

impl VirtualView {
    fn select(&mut self, doc: &mut Document, target: usize, extend: bool) {
        let anchor = if extend {
            *self.anchor.get_or_insert(doc.cursor)
        } else {
            self.anchor = None;
            target
        };
        doc.cursor = doc.edit_cursor(target);
        let anchor = doc.edit_cursor(anchor);
        doc.selected_range =
            (anchor != doc.cursor).then_some(anchor.min(doc.cursor)..anchor.max(doc.cursor));
    }

    fn replace(&mut self, doc: &mut Document, config: &Config, text: &str) {
        let range = doc.selected_range.take().unwrap_or(doc.cursor..doc.cursor);
        let start = range.start;
        let insertion = insertion_text(doc, &config.editor, start, text);
        let added = doc.replace_chars(range, &insertion);
        self.select(doc, start + added, false);
    }

    fn input(&mut self, ui: &Ui, doc: &mut Document, config: &Config, page: usize) -> bool {
        use egui::{Event, Key};
        let mut moved = false;
        let events = ui.input_mut(|input| {
            let mut events = Vec::new();
            for event in &mut input.events {
                match event {
                    Event::Paste(text) => events.push(Event::Paste(std::mem::take(text))),
                    Event::Text(_)
                    | Event::Ime(_)
                    | Event::Key { pressed: true, .. }
                    | Event::Cut
                    | Event::Copy => events.push(event.clone()),
                    _ => {}
                }
            }
            events
        });
        for event in events {
            let mut vertical = false;
            match event {
                Event::Copy | Event::Cut => {
                    if let Some(range) = &doc.selected_range {
                        ui.ctx()
                            .copy_text(doc.slice_chars(range.clone()).to_owned());
                        if matches!(event, Event::Cut) {
                            self.replace(doc, config, "");
                        }
                    }
                }
                Event::Paste(text) | Event::Text(text) if !text.is_empty() => {
                    self.replace(doc, config, &text)
                }
                Event::Ime(egui::ImeEvent::Preedit(text)) => self.preedit = text,
                Event::Ime(egui::ImeEvent::Commit(text)) => {
                    self.preedit.clear();
                    if !text.is_empty() {
                        self.replace(doc, config, &text);
                    }
                }
                Event::Ime(_) => self.preedit.clear(),
                Event::Key {
                    key,
                    pressed: true,
                    modifiers: m,
                    ..
                } => {
                    let at = doc.cursor;
                    let command = m.command || m.ctrl;
                    match key {
                        Key::A if command => {
                            self.anchor = Some(0);
                            self.select(doc, doc.clamp_cursor(usize::MAX), true);
                        }
                        Key::Z | Key::Y if command => {
                            doc.replay(key == Key::Y || m.shift);
                            self.anchor = None;
                        }
                        Key::ArrowLeft | Key::ArrowRight => {
                            let right = key == Key::ArrowRight;
                            let target = if !m.shift
                                && !command
                                && let Some(range) = &doc.selected_range
                            {
                                if right { range.end } else { range.start }
                            } else {
                                step_cursor(doc, at, right, command || m.alt)
                            };
                            self.select(doc, target, m.shift);
                        }
                        Key::Home | Key::End => {
                            let range = if command {
                                0..doc.clamp_cursor(usize::MAX)
                            } else {
                                doc.line_range(doc.line_index(at))
                            };
                            self.select(
                                doc,
                                if key == Key::End {
                                    range.end
                                } else {
                                    range.start
                                },
                                m.shift,
                            );
                        }
                        Key::ArrowUp | Key::ArrowDown | Key::PageUp | Key::PageDown => {
                            vertical = true;
                            let row = self.rows.locate(doc, at);
                            let column = *self
                                .goal
                                .get_or_insert(at - self.rows.span(doc, row).1.start);
                            let count = if matches!(key, Key::PageUp | Key::PageDown) {
                                page
                            } else {
                                1
                            };
                            let next = if matches!(key, Key::PageUp | Key::ArrowUp) {
                                row.saturating_sub(count)
                            } else {
                                row + count
                            };
                            let (line, range) = self.rows.span(doc, next);
                            let end = range.end - usize::from(range.end < doc.line_range(line).end);
                            self.select(doc, (range.start + column).min(end), m.shift);
                        }
                        Key::Backspace | Key::Delete => {
                            if doc.selected_range.is_none() {
                                self.select(
                                    doc,
                                    step_cursor(doc, at, key == Key::Delete, command || m.alt),
                                    true,
                                );
                            }
                            self.replace(doc, config, "");
                        }
                        Key::Enter if !command => self.replace(doc, config, "\n"),
                        Key::Tab if m.shift || doc.selected_range.is_some() => {
                            let _ = doc.indent(
                                !m.shift,
                                config.editor.insert_spaces,
                                config.editor.tab_size,
                            );
                            self.anchor = doc.selected_range.as_ref().map(|r| r.start);
                        }
                        Key::Tab => self.replace(doc, config, "\t"),
                        _ => continue,
                    }
                }
                _ => continue,
            }
            if !vertical {
                self.goal = None;
            }
            self.rows.update(doc, self.rows.columns, self.rows.tab);
            moved = true;
        }
        moved
    }
}

struct VisibleRow {
    line: usize,
    range: std::ops::Range<usize>,
    skip: usize,
    pos: egui::Pos2,
    galley: Arc<egui::Galley>,
}

fn cell_count(text: &str, tab: usize) -> usize {
    text.chars().count() + text.as_bytes().iter().filter(|&&b| b == b'\t').count() * (tab - 1)
}

impl VirtualView {
    fn show(
        &mut self,
        ui: &mut Ui,
        doc: &mut Document,
        config: &Config,
        id: egui::Id,
        search: Option<&std::ops::Range<usize>>,
        syntax: &mut Option<SyntaxLayouts>,
    ) -> (bool, Option<Command>) {
        use egui::{Rect, pos2, vec2};
        let font = FontId::monospace(config.editor.font_size);
        let (cell, height) = ui.fonts(|fonts| {
            (
                fonts.glyph_width(&font, 'M').max(1.0),
                fonts.row_height(&font).ceil() + 2.0,
            )
        });
        let palette = config.palette();
        let wrap = doc.wrap_lines.unwrap_or(config.editor.wrap_lines);
        let tab = config.editor.tab_size;
        let numbers = config.animations.line_numbers.progress(
            ui.ctx(),
            "line numbers animation",
            config.interface.show_line_numbers,
            config.animations.enabled,
        );
        let gutter = (doc.line_count().ilog10() as f32 * cell + cell + 22.0) * numbers;
        let now = ui.input(|input| input.time);
        let mut action = None;
        let mut focused = false;
        ScrollArea::new([!wrap, true])
            .id_salt(id)
            .auto_shrink([false, false])
            .drag_to_scroll(false)
            .animated(false)
            .show_viewport(ui, |ui, viewport| {
                let origin = ui.max_rect().min;
                let screen = viewport.translate(origin.to_vec2());
                let rect = screen.intersect(ui.clip_rect());
                let response = ui
                    .interact(rect, id, egui::Sense::click_and_drag())
                    .on_hover_cursor(egui::CursorIcon::Text);
                focused = response.has_focus();
                let page = ((rect.height() / height).floor() as usize).max(1);
                let visible_columns =
                    (((rect.width() - gutter - 14.0) / cell).floor() as usize).max(1);
                let columns = if wrap { visible_columns.max(8) } else { 0 };
                let reflow = self.rows.columns != columns || self.rows.tab != tab;
                self.rows.update(doc, columns, tab);
                doc.cursor = doc.edit_cursor(doc.cursor);
                let requested = doc.selection.take();
                if let Some(range) = &requested {
                    self.goal = None;
                    self.anchor = (!range.is_empty()).then_some(if doc.cursor == range.start {
                        range.end
                    } else {
                        range.start
                    });
                }
                self.select(doc, doc.cursor, self.anchor.is_some());
                let mut reveal = requested.is_some() || reflow && doc.cursor > 0;
                if focused && ui.is_enabled() {
                    ui.memory_mut(|mem| {
                        mem.set_focus_lock_filter(
                            id,
                            egui::EventFilter {
                                tab: true,
                                horizontal_arrows: true,
                                vertical_arrows: true,
                                escape: false,
                            },
                        )
                    });
                    if self.input(ui, doc, config, page) {
                        doc.selection = None;
                        reveal = true;
                        self.last_input = now;
                    }
                }
                let total = self.rows.count(doc);
                let width = if wrap {
                    viewport.width()
                } else {
                    (self.rows.width + 2) as f32 * cell + gutter
                };
                ui.set_min_size(vec2(
                    width.max(viewport.width()),
                    (height * total as f32).max(viewport.height()),
                ));
                let first = ((viewport.top() / height) as usize).min(total - 1);
                let end = (first + page + 3).min(total);
                let left = screen.left() + gutter;
                let clip = Rect::from_min_max(pos2(left, rect.top()), rect.max);
                let painter = ui.painter().with_clip_rect(clip);
                let mut fragments = Vec::with_capacity(end - first);
                let mut text = String::new();
                for row in first..end {
                    let (line, mut range) = self.rows.span(doc, row);
                    let mut skip = 0;
                    if !wrap && range.len() > visible_columns + 16 {
                        let desired = ((viewport.left() / cell) as usize).saturating_sub(4);
                        let raw = doc.line_text(line);
                        let count = if !raw.contains('\t') {
                            skip = desired.min(range.len());
                            skip
                        } else {
                            raw.chars()
                                .take(range.len())
                                .take_while(|&ch| {
                                    let next = skip + if ch == '\t' { tab } else { 1 };
                                    if next > desired {
                                        return false;
                                    }
                                    skip = next;
                                    true
                                })
                                .count()
                        };
                        range.start += count;
                        range.end = range.end.min(range.start + visible_columns + 16);
                    }
                    let start = text.len();
                    text.push_str(doc.slice_chars(range.clone()));
                    fragments.push((line, range, skip, start..text.len()));
                    text.push('\n');
                }
                let styled = if config.interface.highlight_syntax(doc.text.len()) {
                    Some(
                        syntax
                            .get_or_insert_with(|| SyntaxLayouts::new(palette))
                            .highlight(
                                doc.id,
                                doc.path.as_deref(),
                                &text,
                                &font,
                                palette.on_surface,
                            ),
                    )
                } else {
                    if let Some(syntax) = syntax {
                        syntax.cached.remove(&doc.id);
                    }
                    None
                };
                let rows: Vec<_> = fragments
                    .into_iter()
                    .enumerate()
                    .map(|(i, (line, range, skip, bytes))| {
                        let mut job = LayoutJob::simple(
                            text[bytes.clone()].to_owned(),
                            font.clone(),
                            palette.on_surface,
                            f32::INFINITY,
                        );
                        if let Some(styled) = &styled
                            && !bytes.is_empty()
                        {
                            let from = styled
                                .sections
                                .partition_point(|s| s.byte_range.end <= bytes.start);
                            job.sections = styled.sections[from..]
                                .iter()
                                .take_while(|s| s.byte_range.start < bytes.end)
                                .map(|s| {
                                    let mut section = s.clone();
                                    section.byte_range =
                                        s.byte_range.start.saturating_sub(bytes.start)
                                            ..s.byte_range.end.min(bytes.end) - bytes.start;
                                    section
                                })
                                .collect();
                        }
                        if tab != 4 && job.text.contains('\t') {
                            resize_tabs(&mut job, tab, ui);
                        }
                        let galley = ui.fonts(|fonts| fonts.layout_job(job));
                        let pos = pos2(
                            origin.x + gutter + skip as f32 * cell,
                            origin.y + (first + i) as f32 * height,
                        );
                        VisibleRow {
                            line,
                            range,
                            skip,
                            pos,
                            galley,
                        }
                    })
                    .collect();
                if (response.is_pointer_button_down_on()
                    || response.dragged()
                    || response.clicked())
                    && let Some(point) = response.interact_pointer_pos()
                    && (response.clicked() || ui.input(|i| i.pointer.primary_down()))
                {
                    response.request_focus();
                    focused = true;
                    self.goal = None;
                    self.last_input = now;
                    let index = (((point.y - origin.y) / height) as usize)
                        .saturating_sub(first)
                        .min(rows.len() - 1);
                    let row = &rows[index];
                    let column = row
                        .galley
                        .rows
                        .first()
                        .map_or(0, |r| r.char_at(point.x - row.pos.x));
                    let target = (row.range.start + column).min(row.range.end);
                    if response.triple_clicked() || (point.x < left && !response.dragged()) {
                        self.anchor = Some(doc.line_range(row.line).start);
                        self.select(doc, doc.line_range(row.line).end, true);
                    } else if response.double_clicked() {
                        let byte = doc.byte_at_char(target);
                        self.anchor = Some(
                            target
                                - doc.text[..byte]
                                    .chars()
                                    .rev()
                                    .take_while(|&ch| word_char(ch))
                                    .count(),
                        );
                        self.select(
                            doc,
                            target
                                + doc.text[byte..]
                                    .chars()
                                    .take_while(|&ch| word_char(ch))
                                    .count(),
                            true,
                        );
                    } else {
                        let extend = response.dragged() || ui.input(|i| i.modifiers.shift);
                        self.select(doc, target, extend);
                    }
                    if response.dragged() && !rect.contains(point) {
                        ui.scroll_to_rect(Rect::from_center_size(point, vec2(cell, height)), None);
                        ui.ctx().request_repaint();
                    }
                }
                let current = self.rows.locate(doc, doc.cursor);
                if reveal {
                    let (_, span) = self.rows.span(doc, current);
                    let prefix = doc.slice_chars(span.start..doc.cursor);
                    let x = cell_count(prefix, tab) as f32 * cell;
                    let target = Rect::from_min_size(
                        origin + vec2(x, current as f32 * height),
                        vec2(gutter + cell * 2.0, height),
                    );
                    ui.scroll_to_rect(target, requested.is_some().then_some(Align::Center));
                }
                if gutter > 0.0 && config.interface.show_line_number_divider {
                    ui.painter().vline(
                        left - 6.0,
                        rect.y_range(),
                        egui::Stroke::new(1.0_f32, palette.outline.gamma_multiply(0.35)),
                    );
                }
                for (i, row) in rows.iter().enumerate() {
                    let active = first + i == current;
                    let y = row.pos.y;
                    if active && focused && config.interface.highlight_current_line {
                        painter.rect_filled(
                            Rect::from_x_y_ranges(clip.x_range(), y..=y + height),
                            0.0,
                            palette.surface_container_low,
                        );
                    }
                    if gutter > 0.0
                        && (row.skip > 0 || row.range.start == doc.line_range(row.line).start)
                    {
                        let ink = if active {
                            palette.primary
                        } else {
                            palette.outline
                        };
                        ui.painter().text(
                            pos2(left - 12.0, y),
                            Align2::RIGHT_TOP,
                            row.line + 1,
                            font.clone(),
                            ink.gamma_multiply(numbers.min(1.0)),
                        );
                    }
                    let x_at =
                        |cursor: usize| {
                            row.pos.x
                                + row.galley.rows.first().map_or(0.0, |r| {
                                    r.x_offset(cursor.saturating_sub(row.range.start))
                                })
                        };
                    let highlight = |range: &std::ops::Range<usize>, color: Color32| {
                        if range.start <= row.range.end && range.end > row.range.start {
                            let right = x_at(range.end)
                                + if range.end > row.range.end {
                                    cell * 0.5
                                } else {
                                    0.0
                                };
                            painter.rect_filled(
                                Rect::from_x_y_ranges(x_at(range.start)..=right, y..=y + height),
                                2.0,
                                color,
                            );
                        }
                    };
                    if let Some(range) = &doc.selected_range {
                        highlight(range, palette.primary_container);
                    }
                    if let Some(range) = search {
                        highlight(range, palette.primary.gamma_multiply(0.4));
                    }
                    painter.galley(row.pos, row.galley.clone(), palette.on_surface);
                    if active && focused && (row.range.start..=row.range.end).contains(&doc.cursor)
                    {
                        let caret =
                            Rect::from_min_size(pos2(x_at(doc.cursor), y), vec2(1.5, height));
                        if ui.input(|i| i.focused) {
                            egui::text_selection::visuals::paint_text_cursor(
                                ui,
                                &painter,
                                caret,
                                now - self.last_input,
                            );
                        }
                        if !self.preedit.is_empty() {
                            painter.text(
                                caret.min,
                                Align2::LEFT_TOP,
                                &self.preedit,
                                font.clone(),
                                palette.primary,
                            );
                        }
                        ui.ctx().output_mut(|output| {
                            output.ime = Some(egui::output::IMEOutput {
                                rect,
                                cursor_rect: caret,
                            })
                        });
                    }
                }
                editor_menu(&response, doc, config, &mut action);
            });
        (focused, action)
    }
}
