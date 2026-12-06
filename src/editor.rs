use std::collections::HashMap;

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
        let mut insertion = std::borrow::Cow::Borrowed(text);
        if text == "\t" && self.config.insert_spaces {
            let column = self.document.column_at(cursor);
            insertion = " "
                .repeat(self.config.tab_size - (column - 1) % self.config.tab_size)
                .into();
        } else if text == "\n" && self.config.auto_indent {
            insertion = format!("\n{}", self.document.leading_spaces_at(cursor)).into();
        }
        if self.document.ending == LineEnding::Crlf && insertion.contains('\n') {
            insertion = insertion.replace("\r\n", "\n").replace('\n', "\r\n").into();
        } else if self.document.ending == LineEnding::Lf && insertion.contains("\r\n") {
            insertion = insertion.replace("\r\n", "\n").into();
        }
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

#[derive(Default)]
pub struct Editor {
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
        let Some(completion) = self
            .completion
            .as_ref()
            .filter(|completion| completion.pane == pane)
        else {
            return None;
        };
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
    }
    pub fn id(document: &Document, pane: u64) -> egui::Id {
        egui::Id::new(("document", document.id, pane))
    }

    pub fn prepare_state(&mut self, ctx: &egui::Context, document: &Document, pane: u64) {
        if !self.prepared_views.insert((document.id, pane)) {
            return;
        }
        let id = Self::id(document, pane);
        let local = TextEdit::load_state(ctx, id).unwrap_or_default();
        let mut state = self.shared_state.entry(document.id).or_default().clone();
        state.cursor = local.cursor;
        state.store(ctx, id);
    }

    pub fn add_undo(&mut self, ctx: &egui::Context, document: &Document, pane: u64) {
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

    pub fn retain_documents(&mut self, ctx: &egui::Context, documents: &Documents) {
        self.prepared_views.retain(|&(id, pane)| {
            let keep = documents.items.iter().any(|doc| doc.id == id);
            if !keep {
                ctx.data_mut(|data| {
                    data.remove::<egui::text_edit::TextEditState>(egui::Id::new((
                        "document", id, pane,
                    )))
                });
            }
            keep
        });
        self.shared_state
            .retain(|id, _| documents.items.iter().any(|document| document.id == *id));
        if let Some(syntax) = &mut self.syntax {
            syntax
                .cached
                .retain(|id, _| documents.items.iter().any(|document| document.id == *id));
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
        self.prepare_state(ui.ctx(), document, pane);
        let font = FontId::monospace(config.editor.font_size);
        let id = Self::id(document, pane);
        let selected = document.selection.take();
        if let Some(range) = &selected {
            let mut state = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            state.cursor.set_char_range(Some(CCursorRange::two(
                CCursor::new(range.start),
                CCursor::new(range.end),
            )));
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
                let mut layout = |ui: &Ui, text: &str, wrap_width: f32| {
                    let wrap_width = if wrap_lines {
                        wrap_width
                    } else {
                        f32::INFINITY
                    };
                    let mut job = if config.interface.syntax_highlighting {
                        self.syntax
                            .get_or_insert_with(|| SyntaxLayouts::new(config.palette()))
                            .highlight(document_id, path.as_deref(), text, &font, foreground)
                    } else {
                        LayoutJob::simple(text.to_owned(), font.clone(), foreground, wrap_width)
                    };
                    if config.editor.tab_size != 4 && job.text.contains('\t') {
                        resize_tabs(&mut job, config.editor.tab_size, ui);
                    }
                    job.wrap.max_width = wrap_width;
                    ui.fonts(|fonts| fonts.layout_job(job))
                };
                let mut buffer = EditBuffer {
                    document,
                    config: &config.editor,
                };
                let output = TextEdit::multiline(&mut buffer)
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
                ui.advance_cursor_after_rect(editor.min_rect().union(area));
                if let Some(range) = output.cursor_range {
                    document.cursor = document.edit_cursor(range.primary.ccursor.index);
                    let other = document.edit_cursor(range.secondary.ccursor.index);
                    document.selected_range = (document.cursor != other)
                        .then_some(document.cursor.min(other)..document.cursor.max(other));
                    if output.response.has_focus() {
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
                    let cursor = output.galley.from_ccursor(CCursor::new(range.end));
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
                        line += rows[..first]
                            .iter()
                            .filter(|row| row.ends_with_newline)
                            .count();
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
                output.response.context_menu(|ui| {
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
                            action = Some(command);
                            ui.close_menu();
                        }
                    }
                });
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
            bar.add_space(8.0);
            let mut action = None;
            ScrollArea::horizontal()
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .show(&mut bar, |ui| {
                    ui.spacing_mut().item_spacing.x = 6.0;
                    action = ui
                        .add_enabled_ui(enabled, |ui| tab_items(ui, documents, config, None, None))
                        .inner;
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
        if response.clicked() {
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
                    RichText::new(format!(
                        "{encoding}  |  {ending}  |  {lines} {unit}  |  {line}:{column}"
                    ))
                    .size(config.interface.status_bar_font_size),
                );
                ui.with_layout(Layout::left_to_right(Align::Center), |ui| {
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
            let Ok(segments) = highlighter.highlight_line(line, &self.syntaxes) else {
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
    next_requested: bool,
    show_replacement: bool,
    query: String,
    replacement: String,
    document: Option<(u64, u64)>,
    matches: Vec<std::ops::Range<usize>>,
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
        self.next_requested = false;
    }

    pub fn is_open(&self) -> bool {
        self.open
    }

    pub fn highlight(&self) -> Option<&std::ops::Range<usize>> {
        self.highlight.as_ref().filter(|_| self.open)
    }

    fn update_matches(&mut self, document: &Document) {
        self.document = Some((document.id, document.revision));
        self.matches.clear();
        if !self.query.is_empty() {
            self.matches.extend(
                document
                    .text
                    .match_indices(&self.query)
                    .map(|(start, text)| start..start + text.len()),
            );
        }
    }

    fn refresh_after_edit(&mut self, document: &Document) {
        self.update_matches(document);
        let byte = document.byte_at_char(document.cursor);
        self.current = self.matches.partition_point(|found| found.end < byte);
        if self.current == self.matches.len() {
            self.current = 0;
        }
        self.highlight = self.matches.get(self.current).map(|found| {
            let start = document.text[..found.start].chars().count();
            start..start + self.query.chars().count()
        });
    }

    fn select(&mut self, document: &mut Document) {
        self.highlight = None;
        if let Some(found) = self.matches.get(self.current) {
            let start = document.text[..found.start].chars().count();
            let end = start + self.query.chars().count();
            document.cursor = end;
            document.selection = Some(start..end);
            self.highlight = Some(start..end);
        }
    }

    pub fn query_id() -> egui::Id {
        egui::Id::new("search query")
    }

    pub fn request_next(&mut self) {
        self.next_requested = true;
    }

    pub fn show(&mut self, ui: &mut Ui, document: &mut Document, pane: u64) {
        if !self.open {
            return;
        }
        let mut previous = false;
        let mut next = std::mem::take(&mut self.next_requested);
        let mut replace = false;
        let mut replace_all = false;
        ui.horizontal_wrapped(|ui| {
            let query_width = (ui.available_width() - 170.0).clamp(65.0, 180.0);
            let query = ui.add(
                TextEdit::singleline(&mut self.query)
                    .id(Self::query_id())
                    .desired_width(query_width)
                    .hint_text("Find"),
            );
            if std::mem::take(&mut self.focus_query) {
                query.request_focus();
            }
            if query.changed() {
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
            previous = ui
                .add_enabled(count > 0, egui::Button::new("<"))
                .on_hover_text("Previous match")
                .clicked();
            next |= ui
                .add_enabled(count > 0, egui::Button::new(">"))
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
            let mut state = TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
            let before = CCursorRange::one(CCursor::new(document.cursor));
            let mut undoer = state.undoer();
            undoer.add_undo(&(before, document.text.clone()));
            let byte = if replace_all {
                document.text = document.text.replace(&self.query, &self.replacement);
                0
            } else {
                let range = self.matches[self.current].clone();
                let end = range.start + self.replacement.len();
                document.text.replace_range(range, &self.replacement);
                end
            };
            document.text_changed();
            self.update_matches(document);
            self.current = self
                .matches
                .iter()
                .position(|found| found.start >= byte)
                .unwrap_or(0);
            self.select(document);
            if self.matches.is_empty() {
                let cursor = document.text[..byte].chars().count();
                document.cursor = cursor;
                document.selection = Some(cursor..cursor);
            }
            state.set_undoer(undoer);
            state.store(ui.ctx(), id);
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
