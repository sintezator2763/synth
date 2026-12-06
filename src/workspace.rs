use std::{
    collections::VecDeque,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    process::{self, Child, Stdio},
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc,
    },
};

use eframe::egui::{self, Ui};
use serde::Deserialize;

use crate::{
    command::{ActivityView, Command, ExplorerAction, GitQuery, PanelView, Reply},
    config::Config,
    document::Document,
    file_icons,
    layout::Dock,
};

macro_rules! features {
    ($($variant:ident => $field:ident),+ $(,)?) => {
        #[derive(Default, Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct Settings {
            $(pub $field: bool,)+
        }

        #[derive(Clone, Copy, Debug, Deserialize, Eq, Hash, PartialEq)]
        #[serde(rename_all = "snake_case")]
        pub enum Feature {
            $($variant,)+
        }

        impl Settings {
            pub fn enabled(&self, feature: Feature) -> bool {
                match feature {
                    $(Feature::$variant => self.$field,)+
                }
            }
        }

        impl Feature {
            #[cfg(test)]
            pub const ALL: &'static [(Self, &'static str)] = &[$((Self::$variant, stringify!($field)),)+];
        }
    }
}

features! {
    Activity => activity,
    Explorer => explorer,
    Outline => outline,
    SourceControl => source_control,
    Timeline => timeline,
    Split => split,
    Breadcrumbs => breadcrumbs,
    Completion => completion,
    Minimap => minimap,
    PanelTabs => panel_tabs,
    Problems => problems,
    DiagnosticStatus => diagnostic_status,
    Output => output,
    GitBranch => git_branch,
    Indentation => indentation,
    Language => language,
}

const SIDE: &[Feature] = &[
    Feature::Explorer,
    Feature::Outline,
    Feature::SourceControl,
    Feature::Timeline,
];
const BOTTOM: &[Feature] = &[Feature::Problems, Feature::Output];
const DEFAULT_DOCKS: &[(Dock, f32, &[Feature])] = &[
    (Dock::Left, 108.0, &[Feature::Activity]),
    (Dock::Left, 248.0, &[Feature::Explorer]),
    (Dock::Left, 210.0, &[Feature::Outline]),
    (Dock::Left, 248.0, &[Feature::SourceControl]),
    (Dock::Left, 220.0, &[Feature::Timeline]),
    (Dock::Top, 30.0, &[Feature::Split, Feature::Breadcrumbs]),
    (Dock::Right, 88.0, &[Feature::Minimap]),
    (
        Dock::Bottom,
        26.0,
        &[
            Feature::GitBranch,
            Feature::DiagnosticStatus,
            Feature::Indentation,
            Feature::Language,
        ],
    ),
    (Dock::Bottom, 30.0, &[Feature::PanelTabs]),
    (Dock::Bottom, 156.0, &[Feature::Problems]),
    (Dock::Bottom, 156.0, &[Feature::Output]),
];

impl Feature {
    pub fn label(self) -> &'static str {
        match self {
            Self::Activity => "Activity",
            Self::Explorer => "Explorer",
            Self::Outline => "Outline",
            Self::SourceControl => "Source Control",
            Self::Timeline => "Timeline",
            Self::Split => "Split",
            Self::Breadcrumbs => "Breadcrumbs",
            Self::Completion => "Completion",
            Self::Minimap => "Minimap",
            Self::PanelTabs => "Panels",
            Self::Problems => "Problems",
            Self::DiagnosticStatus => "Syntax diagnostics",
            Self::Output => "Output",
            Self::GitBranch => "Git branch",
            Self::Indentation => "Indentation",
            Self::Language => "Language",
        }
    }
}

struct Cancellation {
    requested: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Cancellation {
    fn stopped(&self) -> bool {
        self.requested.load(Ordering::Relaxed)
    }

    fn stop(&self) {
        self.requested.store(true, Ordering::Relaxed);
        if let Ok(mut slot) = self.child.try_lock()
            && let Some(child) = slot.as_mut()
        {
            let _ = child.kill();
        }
    }
}

struct Job<T> {
    result: mpsc::Receiver<Result<T, String>>,
    cancellation: Arc<Cancellation>,
}

impl<T: Send + 'static> Job<T> {
    fn start(
        ctx: &egui::Context,
        work: impl FnOnce(&Cancellation) -> Result<T, String> + Send + 'static,
    ) -> Result<Self, String> {
        let (send, result) = mpsc::channel();
        let cancellation = Arc::new(Cancellation {
            requested: AtomicBool::new(false),
            child: Mutex::new(None),
        });
        let token = cancellation.clone();
        let ctx = ctx.clone();
        std::thread::Builder::new()
            .name("synth-workspace".into())
            .spawn(move || {
                if !token.stopped() {
                    let result = work(&token);
                    if !token.stopped() && send.send(result).is_ok() {
                        ctx.request_repaint();
                    }
                }
            })
            .map_err(|error| error.to_string())?;
        Ok(Self {
            result,
            cancellation,
        })
    }
}

impl<T> Drop for Job<T> {
    fn drop(&mut self) {
        self.cancellation.stop();
    }
}

fn poll<T>(job: &mut Option<Job<T>>) -> Option<Result<T, String>> {
    let result = match job.as_ref()?.result.try_recv() {
        Ok(result) => result,
        Err(mpsc::TryRecvError::Disconnected) => Err("Background task ended early".into()),
        Err(mpsc::TryRecvError::Empty) => return None,
    };
    *job = None;
    Some(result)
}

const MAX_DIRECTORY_ENTRIES: usize = 4096;
const MAX_VISIBLE_ENTRIES: usize = 8192;

struct Entry {
    path: PathBuf,
    depth: usize,
    directory: bool,
    expanded: bool,
}

struct Directory {
    depth: usize,
    path: PathBuf,
    entries: Vec<Entry>,
    limited: bool,
}

fn read_directory(path: PathBuf, depth: usize, cancel: &Cancellation) -> Result<Directory, String> {
    let canonical =
        fs::canonicalize(&path).map_err(|error| format!("{}: {error}", path.display()))?;
    if depth != 0 && canonical != path {
        return Err("Folder moved or became a symbolic link; refresh the root".into());
    }
    let path = canonical;
    let read = || -> io::Result<Directory> {
        if depth != 0 && !fs::symlink_metadata(&path)?.is_dir() {
            return Err(io::Error::other("Folder changed on disk; refresh the root"));
        }
        let mut entries = Vec::new();
        let mut limited = false;
        for (index, entry) in fs::read_dir(&path)?.enumerate() {
            if cancel.stopped() {
                break;
            }
            if index == MAX_DIRECTORY_ENTRIES {
                limited = true;
                break;
            }
            let entry = entry?;
            let kind = entry.file_type()?;
            if kind.is_file() || kind.is_dir() {
                entries.push(Entry {
                    path: entry.path(),
                    depth,
                    directory: kind.is_dir(),
                    expanded: false,
                });
            }
        }
        entries.sort_unstable_by(|a, b| {
            b.directory
                .cmp(&a.directory)
                .then_with(|| a.path.cmp(&b.path))
        });
        Ok(Directory {
            depth,
            path: path.clone(),
            entries,
            limited,
        })
    };
    read().map_err(|error| format!("{}: {error}", path.display()))
}

#[derive(Default)]
struct Explorer {
    input: String,
    root: Option<PathBuf>,
    entries: Vec<Entry>,
    directory: Option<Job<Directory>>,
    opening: Option<Job<Document>>,
    error: Option<String>,
    limited: bool,
    icons: Option<file_icons::Cache>,
}

impl Explorer {
    fn scan(&mut self, ctx: &egui::Context, path: PathBuf, depth: usize) -> Reply {
        self.error = None;
        self.directory = Some(Job::start(ctx, move |cancel| {
            read_directory(path, depth, cancel)
        })?);
        Ok(String::new())
    }

    fn execute(
        &mut self,
        ctx: &egui::Context,
        current: &Document,
        action: ExplorerAction,
    ) -> Reply {
        let root = match &action {
            ExplorerAction::Root(path) => Some(PathBuf::from(path)),
            ExplorerAction::FileFolder => Some(
                current
                    .path
                    .as_deref()
                    .and_then(Path::parent)
                    .ok_or("Open a file before selecting its folder")?
                    .to_owned(),
            ),
            ExplorerAction::Refresh => {
                Some(self.root.clone().ok_or("Choose an Explorer root first")?)
            }
            _ => None,
        };
        if let Some(root) = root {
            if !root.is_absolute() {
                return Err("Explorer root must be an absolute path".into());
            }
            self.opening = None;
            self.input = root.to_string_lossy().into_owned();
            return self.scan(ctx, root, 0);
        }
        if matches!(action, ExplorerAction::List) {
            use std::fmt::Write as _;
            let mut text = self.root.as_ref().map_or_else(
                || "No Explorer root selected".into(),
                |root| root.display().to_string(),
            );
            for row in &self.entries {
                if text.len() >= 96 * 1024 {
                    text.push_str("\n…");
                    break;
                }
                let name = row.path.file_name().unwrap_or_default().to_string_lossy();
                let suffix = if row.directory { "/" } else { "" };
                let indent = (row.depth * 2).min(60);
                let _ = write!(text, "\n{:<indent$}{name}{suffix}", "");
            }
            if self.directory.is_some() {
                text.push_str("\nLoading folder…");
            }
            if let Some(error) = &self.error {
                let _ = write!(text, "\n{error}");
            }
            return Ok(text);
        }
        let root = self.root.as_ref().ok_or("Choose an Explorer root first")?;
        if self.directory.is_some() || self.opening.is_some() {
            return Err("Wait for the current Explorer operation".into());
        }
        let path = match &action {
            ExplorerAction::Expand(path)
            | ExplorerAction::Collapse(path)
            | ExplorerAction::Open(path) => root.join(path),
            _ => unreachable!(),
        };
        let index = self
            .entries
            .iter()
            .position(|row| row.path == path)
            .ok_or_else(|| format!("{} is outside the visible Explorer tree", path.display()))?;
        let row = &self.entries[index];
        self.error = None;
        match action {
            ExplorerAction::Expand(_) if row.directory && !row.expanded => {
                self.scan(ctx, path, row.depth + 1)
            }
            ExplorerAction::Collapse(_) if row.directory && row.expanded => {
                let first = index + 1;
                let descendants = self.entries[first..]
                    .iter()
                    .take_while(|child| child.depth > row.depth)
                    .count();
                self.entries.drain(first..first + descendants);
                self.entries[index].expanded = false;
                Ok(String::new())
            }
            ExplorerAction::Expand(_) | ExplorerAction::Collapse(_) if row.directory => {
                Ok(String::new())
            }
            ExplorerAction::Open(_) if !row.directory => {
                if current.path.as_ref() == Some(&path) {
                    return Ok(String::new());
                }
                self.opening = Some(Job::start(ctx, move |cancel| {
                    let canonical = fs::canonicalize(&path)
                        .map_err(|error| format!("{}: {error}", path.display()))?;
                    if path != canonical {
                        return Err(
                            "File moved or became a symbolic link; refresh the folder".into()
                        );
                    }
                    Document::read_path(canonical, None, Some(&|| cancel.stopped()))
                })?);
                Ok(String::new())
            }
            ExplorerAction::Open(_) => Err("Explorer open requires a visible file".into()),
            _ => Err("Explorer expand and collapse require visible folders".into()),
        }
    }

    fn apply_directory(&mut self, result: Result<Directory, String>) {
        match result {
            Ok(mut listing) => {
                if listing.depth == 0 {
                    self.root = Some(listing.path);
                    self.entries = listing.entries;
                    self.limited = listing.limited;
                } else if let Some(index) =
                    self.entries.iter().position(|row| row.path == listing.path)
                {
                    self.entries[index].expanded = true;
                    let space = MAX_VISIBLE_ENTRIES - self.entries.len();
                    self.limited |= listing.limited || listing.entries.len() > space;
                    listing.entries.truncate(space);
                    self.entries.splice(index + 1..index + 1, listing.entries);
                }
            }
            Err(error) => self.error = Some(error),
        }
    }

    fn show(&mut self, ui: &mut Ui, current: &Document, icons: bool) -> Option<Command> {
        if !icons {
            self.icons = None;
        }
        ui.strong("Explorer");
        let edit = ui.add(
            egui::TextEdit::singleline(&mut self.input)
                .desired_width(ui.available_width())
                .hint_text("Absolute folder path"),
        );
        let submit = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        let entered = PathBuf::from(&self.input);
        let mut action = None;
        ui.horizontal_wrapped(|ui| {
            if (ui
                .add_enabled(entered.is_absolute(), egui::Button::new("Open folder"))
                .clicked()
                || submit)
                && entered.is_absolute()
            {
                action = Some(ExplorerAction::Root(entered.into_os_string()));
            }
            if current.path.as_deref().and_then(Path::parent).is_some()
                && ui.button("Use file folder").clicked()
            {
                action = Some(ExplorerAction::FileFolder);
            }
            if self.root.is_some() && ui.button("Refresh").clicked() {
                action = Some(ExplorerAction::Refresh);
            }
        });
        if let Some(root) = &self.root {
            ui.add(egui::Label::new(root.display().to_string()).truncate())
                .on_hover_text(root.display().to_string());
        }
        if self.directory.is_some() || self.opening.is_some() {
            ui.spinner();
        }
        if self.limited {
            ui.label("Entry limit reached. Refresh or choose a smaller folder.");
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let row_height = ui.spacing().interact_size.y;
        let mut clicked = None;
        let available = ui.available_size();
        let width = available.x;
        egui::ScrollArea::vertical()
            .max_height(available.y.max(1.0))
            .auto_shrink([false, false])
            .show_rows(ui, row_height, self.entries.len(), |ui, rows| {
                for index in rows {
                    let row = &self.entries[index];
                    ui.push_id(&row.path, |ui| {
                        ui.horizontal(|ui| {
                            ui.set_min_height(row_height);
                            ui.add_space(row.depth as f32 * 12.0);
                            if icons && !row.directory {
                                self.icons
                                    .get_or_insert_with(Default::default)
                                    .show(ui, &row.path, 16.0);
                            }
                            let name = row.path.file_name().unwrap_or_default().to_string_lossy();
                            let caption = if row.directory {
                                format!("{} {name}", if row.expanded { "▾" } else { "▸" })
                            } else {
                                name.into_owned()
                            };
                            let selected = current.path.as_ref() == Some(&row.path);
                            if ui
                                .add_sized(
                                    [width.min(ui.available_width()).max(1.0), row_height],
                                    egui::Button::new(caption).selected(selected).truncate(),
                                )
                                .on_hover_text(row.path.display().to_string())
                                .clicked()
                            {
                                clicked = Some(index);
                            }
                        });
                    });
                }
            });
        if let Some(index) = clicked
            && self.directory.is_none()
            && self.opening.is_none()
        {
            let row = &self.entries[index];
            let path = row.path.clone().into_os_string();
            action = Some(if row.expanded {
                ExplorerAction::Collapse(path)
            } else if row.directory {
                ExplorerAction::Expand(path)
            } else {
                ExplorerAction::Open(path)
            });
        }
        action.map(Command::Explorer)
    }
}

#[derive(Default)]
struct GitView {
    target: Option<PathBuf>,
    job: Option<Job<String>>,
    result: Option<Result<String, String>>,
}

impl GitView {
    fn show(
        view: Option<&Self>,
        ui: &mut Ui,
        query: GitQuery,
        target: Option<&Path>,
    ) -> Option<Command> {
        let Some(target) = target else {
            ui.label(match query {
                GitQuery::Status => "Choose a workspace folder or open a file",
                _ => "Open a file",
            });
            return None;
        };
        let view = view.filter(|view| view.target.as_deref() == Some(target));
        let result = view.and_then(|view| view.result.as_ref());
        let trigger = if query == GitQuery::Branch {
            match result {
                Some(Ok(branch)) => format!("Git: {branch}"),
                Some(Err(_)) => "Git branch unavailable".into(),
                None => "Read Git branch".into(),
            }
        } else {
            ui.strong(git_feature(query).label());
            "Refresh Git".into()
        };
        let busy = view.is_some_and(|view| view.job.is_some());
        let response = ui.add_enabled(!busy, egui::Button::new(trigger));
        let command = response
            .on_hover_text("Read from Git")
            .clicked()
            .then_some(Command::GitRefresh(query));
        if busy {
            ui.spinner();
        }
        if let Some(result) = result {
            match result {
                Ok(text) if query != GitQuery::Branch => {
                    let available = ui.available_height().max(1.0);
                    egui::ScrollArea::vertical()
                        .max_height(available)
                        .show(ui, |ui| {
                            ui.add(egui::Label::new(egui::RichText::new(text).monospace()).wrap());
                        });
                }
                Ok(_) => {}
                Err(error) => {
                    ui.colored_label(ui.visuals().error_fg_color, error);
                }
            }
        }
        command
    }
}

fn git_feature(query: GitQuery) -> Feature {
    match query {
        GitQuery::Branch => Feature::GitBranch,
        GitQuery::Status => Feature::SourceControl,
        GitQuery::Timeline => Feature::Timeline,
    }
}

fn git(query: GitQuery, target: &Path, cancel: &Cancellation) -> Result<String, String> {
    let directory = if query == GitQuery::Timeline {
        target.parent().ok_or("File has no parent folder")?
    } else {
        target
    };
    let mut command = process::Command::new("git");
    command
        .current_dir(directory)
        .env("GIT_OPTIONAL_LOCKS", "0")
        .args([
            "--no-pager",
            "--literal-pathspecs",
            "-c",
            "core.fsmonitor=false",
        ])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null());
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        command.creation_flags(0x08000000);
    }
    match query {
        GitQuery::Status => {
            command.args([
                "status",
                "--porcelain=v1",
                "--untracked-files=normal",
                "--ignore-submodules=all",
            ]);
        }
        GitQuery::Branch => {
            command.args(["symbolic-ref", "--quiet", "--short", "HEAD"]);
        }
        GitQuery::Timeline => {
            command
                .args([
                    "log",
                    "-n",
                    "40",
                    "--follow",
                    "--no-ext-diff",
                    "--no-textconv",
                    "--format=%h  %as  %s",
                    "--",
                ])
                .arg(target.file_name().ok_or("Expected a file name")?);
        }
    }
    let stream = {
        let mut slot = cancel.child.lock().unwrap();
        if cancel.stopped() {
            return Err("Canceled".into());
        }
        let mut child = command.spawn().map_err(|error| format!("Git: {error}"))?;
        let stream = child.stdout.take().unwrap();
        *slot = Some(child);
        stream
    };
    if cancel.stopped() {
        cancel.stop();
    }
    const LIMIT: u64 = 128 * 1024;
    let mut bytes = Vec::new();
    let read = stream.take(LIMIT + 1).read_to_end(&mut bytes);
    if read.is_err() || bytes.len() as u64 > LIMIT {
        if let Some(child) = cancel.child.lock().unwrap().as_mut() {
            let _ = child.kill();
        }
    }
    let status = loop {
        {
            let mut slot = cancel.child.lock().unwrap();
            let child = slot.as_mut().unwrap();
            if cancel.stopped() {
                let _ = child.kill();
            }
            match child.try_wait() {
                Ok(None) => {}
                Ok(Some(status)) => {
                    *slot = None;
                    break Ok(status);
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = child.wait();
                    *slot = None;
                    break Err(error);
                }
            }
        }
        std::thread::sleep(std::time::Duration::from_millis(10));
    }
    .map_err(|error| format!("Git: {error}"))?;
    read.map_err(|error| format!("Git: {error}"))?;
    if bytes.len() as u64 > LIMIT {
        return Err("Git output exceeded 128 KiB".into());
    }
    if query == GitQuery::Branch && status.code() == Some(1) {
        return Ok("Detached HEAD".into());
    }
    if !status.success() {
        return Err(format!(
            "Git exited with {status} in {}",
            directory.display()
        ));
    }
    let text = String::from_utf8_lossy(&bytes);
    let text = text.trim_end();
    Ok(if text.is_empty() {
        match query {
            GitQuery::Status => "No changes reported by Git",
            GitQuery::Timeline => "No commits for this file",
            GitQuery::Branch => "Branch name unavailable",
        }
        .into()
    } else {
        text.into()
    })
}

const ANALYSIS_BYTES: usize = 128 * 1024;

#[derive(Clone, PartialEq, Eq)]
struct AnalysisKey {
    id: u64,
    revision: u64,
    path: Option<PathBuf>,
}

struct Analysis<T> {
    key: Option<AnalysisKey>,
    result: Option<Result<T, String>>,
    task: Option<Job<T>>,
    ready_at: f64,
}

impl<T> Default for Analysis<T> {
    fn default() -> Self {
        Self {
            key: None,
            result: None,
            task: None,
            ready_at: 0.0,
        }
    }
}

impl<T: Send + 'static> Analysis<T> {
    fn refresh(
        &mut self,
        ctx: &egui::Context,
        document: &Document,
        supported: bool,
        analyze: impl FnOnce(&str, &Cancellation) -> T + Send + 'static,
    ) {
        let key = AnalysisKey {
            id: document.id,
            revision: document.revision,
            path: document.path.clone(),
        };
        if !supported {
            *self = Self::default();
        } else if self.key.as_ref() != Some(&key) {
            self.key = Some(key);
            self.task = None;
            self.result = None;
            self.ready_at = ctx.input(|input| input.time) + 0.15;
        }
        if let Some(result) = poll(&mut self.task) {
            self.result = Some(result);
        }
        if self.key.is_none() || self.result.is_some() || self.task.is_some() {
            return;
        }
        let delay = self.ready_at - ctx.input(|input| input.time);
        if delay > 0.0 {
            ctx.request_repaint_after(std::time::Duration::from_secs_f64(delay));
            return;
        }
        if document.text.len() > ANALYSIS_BYTES {
            self.result = Some(Err("File exceeds the 128 KiB analysis limit".into()));
            return;
        }
        let text = document.text.clone();
        match Job::start(ctx, move |cancel| Ok(analyze(&text, cancel))) {
            Ok(job) => self.task = Some(job),
            Err(error) => self.result = Some(Err(error)),
        }
    }
}

fn extension(document: &Document) -> Option<String> {
    Some(
        document
            .path
            .as_ref()?
            .extension()?
            .to_str()?
            .to_ascii_lowercase(),
    )
}

fn headings(text: &str, cancel: &Cancellation) -> Vec<(usize, usize, String)> {
    let mut headings = Vec::new();
    let mut fence: Option<(u8, usize)> = None;
    for (index, line) in text.lines().enumerate() {
        if cancel.stopped() || headings.len() == 512 {
            break;
        }
        let trimmed = line.trim_start_matches(' ');
        let indent = line.len() - trimmed.len();
        let line = trimmed;
        if indent > 3 || line.is_empty() {
            continue;
        }
        let first = line.as_bytes()[0];
        let count = line.bytes().take_while(|&byte| byte == first).count();
        if let Some((marker, width)) = fence {
            if first == marker && count >= width && line[count..].trim().is_empty() {
                fence = None;
            }
        } else if matches!(first, b'`' | b'~') && count >= 3 {
            fence = Some((first, count));
        } else if first == b'#' && count <= 6 {
            let tail = &line[count..];
            if tail.is_empty() || tail.starts_with([' ', '\t']) {
                let title = tail.trim_end();
                let without_marker = title.trim_end_matches('#');
                let title = if without_marker.ends_with([' ', '\t']) {
                    without_marker.trim()
                } else {
                    title.trim_start()
                };
                if !title.is_empty() {
                    headings.push((index + 1, count, title.chars().take(200).collect()));
                }
            }
        }
    }
    headings
}

struct Diagnostic {
    line: usize,
    column: usize,
    message: String,
}

fn diagnose(text: &str, is_toml: bool) -> Option<Diagnostic> {
    if is_toml {
        toml::from_str::<toml::Table>(text).err().map(|error| {
            let byte = error.span().map_or(0, |span| span.start.min(text.len()));
            let before = &text[..text.floor_char_boundary(byte)];
            Diagnostic {
                line: before.bytes().filter(|&byte| byte == b'\n').count() + 1,
                column: before.rsplit('\n').next().unwrap_or("").chars().count() + 1,
                message: error.message().chars().take(500).collect(),
            }
        })
    } else {
        serde_json::from_str::<serde_json::Value>(text)
            .err()
            .map(|error| {
                let line = error.line().max(1);
                let row = text.split('\n').nth(line - 1).unwrap_or("");
                let byte = error.column().saturating_sub(1).min(row.len());
                Diagnostic {
                    line,
                    column: row[..row.floor_char_boundary(byte)].chars().count() + 1,
                    message: error.to_string(),
                }
            })
    }
}

#[derive(Default)]
pub struct Workspace {
    explorer: Option<Box<Explorer>>,
    outline: Option<Box<Analysis<Vec<(usize, usize, String)>>>>,
    problems: Option<Box<Analysis<Option<Diagnostic>>>>,
    source_control: Option<Box<GitView>>,
    timeline: Option<Box<GitView>>,
    git_branch: Option<Box<GitView>>,
    output: Option<Box<VecDeque<(String, bool)>>>,
    side: Option<Feature>,
    bottom: Option<Feature>,
    terminal_open: bool,
}

impl Workspace {
    pub fn explorer(
        &mut self,
        ctx: &egui::Context,
        config: &Config,
        document: &Document,
        action: ExplorerAction,
    ) -> Reply {
        Self::require(config, Feature::Explorer)?;
        self.explorer
            .get_or_insert_with(Default::default)
            .execute(ctx, document, action)
    }

    pub fn activity(&mut self, config: &Config, view: ActivityView) -> Reply {
        Self::require_placed(config, Feature::Activity)?;
        let feature = match view {
            ActivityView::Explorer => Feature::Explorer,
            ActivityView::Outline => Feature::Outline,
            ActivityView::SourceControl => Feature::SourceControl,
            ActivityView::Timeline => Feature::Timeline,
        };
        Self::require_placed(config, feature)?;
        self.side = Some(feature);
        Ok(String::new())
    }

    pub fn select_panel(&mut self, config: &Config, view: PanelView) -> Reply {
        Self::require_placed(config, Feature::PanelTabs)?;
        let feature = match view {
            PanelView::Problems => Feature::Problems,
            PanelView::Output => Feature::Output,
            PanelView::Terminal => return Ok(String::new()),
        };
        Self::require_placed(config, feature)?;
        self.bottom = Some(feature);
        Ok(String::new())
    }

    pub fn clear_output(&mut self, config: &Config) -> Reply {
        Self::require(config, Feature::Output)?;
        self.output = None;
        Ok(String::new())
    }

    pub fn git(
        &mut self,
        ctx: &egui::Context,
        config: &Config,
        document: &Document,
        query: GitQuery,
        refresh: bool,
    ) -> Reply {
        Self::require(config, git_feature(query))?;
        let (slot, target) = self.git_target(document, query);
        let target = target.ok_or("Choose a workspace folder or open a file before reading Git")?;
        if refresh {
            let view = slot.get_or_insert_with(Default::default);
            let path = target.to_owned();
            let job = Job::start(ctx, move |cancel| git(query, &path, cancel))?;
            view.target = Some(target.to_owned());
            view.job = Some(job);
            view.result = None;
            Ok(String::new())
        } else {
            let view = slot
                .as_mut()
                .filter(|view| view.target.as_deref() == Some(target))
                .ok_or("Run git refresh for this view first")?;
            if let Some(result) = poll(&mut view.job) {
                view.result = Some(result);
            }
            view.result.clone().unwrap_or_else(|| {
                if view.job.is_some() {
                    Ok("Reading Git…".into())
                } else {
                    Err("Run git refresh for this view first".into())
                }
            })
        }
    }

    fn git_target<'a>(
        &'a mut self,
        document: &'a Document,
        query: GitQuery,
    ) -> (&'a mut Option<Box<GitView>>, Option<&'a Path>) {
        let folder = self
            .explorer
            .as_ref()
            .and_then(|explorer| explorer.root.as_deref())
            .or_else(|| document.path.as_deref().and_then(Path::parent));
        match query {
            GitQuery::Status => (&mut self.source_control, folder),
            GitQuery::Timeline => (&mut self.timeline, document.path.as_deref()),
            GitQuery::Branch => (&mut self.git_branch, folder),
        }
    }

    fn require(config: &Config, feature: Feature) -> Result<(), String> {
        if config.workspace.enabled(feature) {
            Ok(())
        } else {
            Err(format!("{} is disabled in [workspace]", feature.label()))
        }
    }

    fn require_placed(config: &Config, feature: Feature) -> Result<(), String> {
        Self::require(config, feature)?;
        if Self::placed(config, feature) {
            Ok(())
        } else {
            Err(format!("{} is missing from the layout", feature.label()))
        }
    }

    fn placed(config: &Config, feature: Feature) -> bool {
        config
            .layout
            .as_ref()
            .is_none_or(|layout| layout.has_feature(feature))
    }

    pub fn reconcile(&mut self, settings: &Settings) {
        fn reconcile<T>(enabled: bool, slot: &mut Option<T>) {
            if !enabled {
                *slot = None;
            }
        }
        reconcile(settings.explorer, &mut self.explorer);
        reconcile(settings.outline, &mut self.outline);
        reconcile(
            settings.problems || settings.diagnostic_status,
            &mut self.problems,
        );
        reconcile(settings.source_control, &mut self.source_control);
        reconcile(settings.timeline, &mut self.timeline);
        reconcile(settings.git_branch, &mut self.git_branch);
        reconcile(settings.output, &mut self.output);
        if !settings.activity || self.side.is_some_and(|feature| !settings.enabled(feature)) {
            self.side = None;
        }
        if !settings.panel_tabs
            || self
                .bottom
                .is_some_and(|feature| !settings.enabled(feature))
        {
            self.bottom = None;
        }
    }

    pub fn record(&mut self, settings: &Settings, reply: &Reply) {
        if !settings.output {
            return;
        }
        let (message, is_error) = match reply {
            Ok(message) => (message, false),
            Err(message) => (message, true),
        };
        if message.is_empty() {
            return;
        }
        let output = self.output.get_or_insert_with(Default::default);
        if output.len() == 200 {
            output.pop_front();
        }
        output.push_back((message.chars().take(1024).collect(), is_error));
    }

    pub fn poll(&mut self, terminal_open: bool, current: &Document) -> Option<Document> {
        self.terminal_open = terminal_open;
        let folder = self
            .explorer
            .as_ref()
            .and_then(|explorer| explorer.root.as_deref())
            .or_else(|| current.path.as_deref().and_then(Path::parent));
        for (view, target) in [
            (&mut self.source_control, folder),
            (&mut self.timeline, current.path.as_deref()),
            (&mut self.git_branch, folder),
        ] {
            if let Some(view) = view {
                if view.target.as_deref() != target {
                    view.job = None;
                    view.result = None;
                } else if let Some(result) = poll(&mut view.job) {
                    view.result = Some(result);
                }
            }
        }
        let explorer = self.explorer.as_mut()?;
        if let Some(result) = poll(&mut explorer.directory) {
            explorer.apply_directory(result);
        }
        match poll(&mut explorer.opening)? {
            Ok(document) => Some(document),
            Err(error) => {
                explorer.error = Some(error);
                None
            }
        }
    }

    pub fn visible(&self, feature: Feature, config: &Config) -> bool {
        if feature == Feature::Completion || !config.workspace.enabled(feature) {
            return false;
        }
        let placed = |feature| Self::placed(config, feature);
        if SIDE.contains(&feature) && config.workspace.activity && placed(Feature::Activity) {
            return self.side.filter(|&feature| placed(feature)).or_else(|| {
                SIDE.iter()
                    .copied()
                    .find(|&feature| config.workspace.enabled(feature) && placed(feature))
            }) == Some(feature);
        }
        if BOTTOM.contains(&feature) && config.workspace.panel_tabs && placed(Feature::PanelTabs) {
            return !self.terminal_open
                && self.bottom.filter(|&feature| placed(feature)).or_else(|| {
                    BOTTOM
                        .iter()
                        .copied()
                        .find(|&feature| config.workspace.enabled(feature) && placed(feature))
                }) == Some(feature);
        }
        true
    }

    pub fn show_default(
        &mut self,
        ctx: &egui::Context,
        document: &Document,
        config: &Config,
        enabled: bool,
    ) -> Vec<Command> {
        let mut events = Vec::new();
        for &(dock, size, features) in DEFAULT_DOCKS {
            if !features
                .iter()
                .any(|&feature| self.visible(feature, config))
            {
                continue;
            }
            let size = size.min((dock.span(ctx.available_rect()) - 64.0).max(0.0));
            if size < 12.0 {
                continue;
            }
            let frame = egui::Frame::NONE
                .fill(config.palette().surface_container)
                .inner_margin(5);
            dock.show(
                ctx,
                egui::Id::new(("workspace", features[0])),
                size,
                frame,
                false,
                |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        let mut show = |ui: &mut Ui| {
                            for &feature in features {
                                if self.visible(feature, config) {
                                    events.extend(self.show(feature, ui, document, config));
                                }
                            }
                        };
                        if dock.horizontal() && !BOTTOM.contains(&features[0]) {
                            ui.horizontal(show);
                        } else {
                            show(ui);
                        }
                    });
                },
            );
        }
        events
    }

    pub fn show(
        &mut self,
        feature: Feature,
        ui: &mut Ui,
        document: &Document,
        config: &Config,
    ) -> Option<Command> {
        let placed = |feature| Self::placed(config, feature);
        match feature {
            Feature::Activity => {
                for (side, view) in [
                    (Feature::Explorer, ActivityView::Explorer),
                    (Feature::Outline, ActivityView::Outline),
                    (Feature::SourceControl, ActivityView::SourceControl),
                    (Feature::Timeline, ActivityView::Timeline),
                ] {
                    if config.workspace.enabled(side)
                        && placed(side)
                        && ui
                            .selectable_label(self.visible(side, config), side.label())
                            .clicked()
                    {
                        return Some(Command::Activity(view));
                    }
                }
                if config.interface.enable_search_and_replace && ui.button("Search").clicked() {
                    return Some(Command::ToggleSearch);
                }
                if ui.button("Settings").clicked() {
                    return Some(Command::ConfigEdit);
                }
            }
            Feature::Explorer => {
                return self.explorer.get_or_insert_with(Default::default).show(
                    ui,
                    document,
                    config.interface.show_file_icons,
                );
            }
            Feature::Split => {
                let mut action = None;
                ui.menu_button("Split", |ui| {
                    for (label, command) in [
                        ("Split right", Command::Split(false)),
                        ("Split down", Command::Split(true)),
                        ("Focus next pane", Command::SplitNext),
                        ("Close pane", Command::SplitClose),
                    ] {
                        if ui.button(label).clicked() {
                            action = Some(command);
                            ui.close_menu();
                        }
                    }
                });
                return action;
            }
            Feature::Breadcrumbs => {
                let text = document.path.as_deref().map_or_else(
                    || document.name(),
                    |path| {
                        path.components()
                            .map(|part| part.as_os_str().to_string_lossy())
                            .collect::<Vec<_>>()
                            .join("  ›  ")
                    },
                );
                ui.add(egui::Label::new(text).truncate())
                    .on_hover_text(document.display_path());
            }
            Feature::Outline => {
                ui.strong("Outline");
                let supported = matches!(extension(document).as_deref(), Some("md" | "markdown"));
                let state = self.outline.get_or_insert_with(Default::default);
                state.refresh(ui.ctx(), document, supported, headings);
                match &state.result {
                    Some(Ok(rows)) if !rows.is_empty() => {
                        return egui::ScrollArea::vertical()
                            .max_height(ui.available_height())
                            .show(ui, |ui| {
                                let mut action = None;
                                for (line, depth, text) in rows {
                                    ui.horizontal(|ui| {
                                        ui.add_space((*depth - 1) as f32 * 8.0);
                                        if ui.add(egui::Button::new(text).truncate()).clicked() {
                                            action = Some(Command::Goto {
                                                line: *line,
                                                column: 1,
                                            });
                                        }
                                    });
                                }
                                action
                            })
                            .inner;
                    }
                    Some(Ok(_)) => {
                        ui.label("No ATX headings");
                    }
                    Some(Err(error)) => {
                        ui.label(error);
                    }
                    None if supported => {
                        ui.spinner();
                    }
                    None => {
                        ui.label("Open a Markdown file");
                    }
                }
            }
            Feature::Problems | Feature::DiagnosticStatus => {
                if feature == Feature::Problems {
                    ui.strong("Problems");
                }
                let ext = extension(document);
                let is_toml = ext.as_deref() == Some("toml");
                let supported = is_toml || ext.as_deref() == Some("json");
                let state = self.problems.get_or_insert_with(Default::default);
                state.refresh(ui.ctx(), document, supported, move |text, _| {
                    diagnose(text, is_toml)
                });
                if feature == Feature::DiagnosticStatus {
                    match &state.result {
                        Some(Ok(Some(diagnostic))) => {
                            if ui
                                .button("1 syntax error")
                                .on_hover_text(&diagnostic.message)
                                .clicked()
                            {
                                return Some(Command::Goto {
                                    line: diagnostic.line,
                                    column: diagnostic.column,
                                });
                            }
                        }
                        Some(Ok(None)) => {
                            ui.label("0 syntax errors");
                        }
                        Some(Err(error)) => {
                            ui.label("Syntax unavailable").on_hover_text(error);
                        }
                        None if supported => {
                            ui.label("Checking syntax…");
                        }
                        None => {
                            ui.label("Syntax: JSON/TOML");
                        }
                    }
                    return None;
                }
                match &state.result {
                    Some(Ok(Some(diagnostic))) => {
                        let label = format!(
                            "{}:{}  {}",
                            diagnostic.line, diagnostic.column, diagnostic.message
                        );
                        if ui.add(egui::Button::new(label).wrap()).clicked() {
                            return Some(Command::Goto {
                                line: diagnostic.line,
                                column: diagnostic.column,
                            });
                        }
                    }
                    Some(Ok(None)) => {
                        ui.label("No syntax errors");
                    }
                    Some(Err(error)) => {
                        ui.label(error);
                    }
                    None if supported => {
                        ui.spinner();
                    }
                    None => {
                        ui.label("Open a JSON or TOML file");
                    }
                }
            }
            Feature::SourceControl | Feature::Timeline | Feature::GitBranch => {
                let query = match feature {
                    Feature::SourceControl => GitQuery::Status,
                    Feature::Timeline => GitQuery::Timeline,
                    _ => GitQuery::Branch,
                };
                let (view, target) = self.git_target(document, query);
                return GitView::show(view.as_deref(), ui, query, target);
            }
            Feature::PanelTabs => {
                let mut action = None;
                ui.horizontal(|ui| {
                    for (panel, view) in [
                        (Feature::Problems, PanelView::Problems),
                        (Feature::Output, PanelView::Output),
                    ] {
                        if config.workspace.enabled(panel)
                            && placed(panel)
                            && ui
                                .selectable_label(self.visible(panel, config), panel.label())
                                .clicked()
                        {
                            action = Some(Command::Panel(view));
                        }
                    }
                    if ui
                        .selectable_label(self.terminal_open, "Terminal")
                        .clicked()
                    {
                        action = Some(Command::Panel(PanelView::Terminal));
                    }
                });
                return action;
            }
            Feature::Output => {
                let mut action = None;
                ui.horizontal(|ui| {
                    ui.strong("Output");
                    if self.output.is_some() && ui.button("Clear").clicked() {
                        action = Some(Command::ClearOutput);
                    }
                });
                if let Some(output) = &self.output {
                    egui::ScrollArea::vertical()
                        .max_height(ui.available_height())
                        .stick_to_bottom(true)
                        .show(ui, |ui| {
                            for (message, is_error) in output.iter() {
                                let color = if *is_error {
                                    ui.visuals().error_fg_color
                                } else {
                                    ui.visuals().text_color()
                                };
                                ui.colored_label(color, message);
                            }
                        });
                } else {
                    ui.label("Command messages appear here");
                }
                return action;
            }
            Feature::Indentation => {
                let kind = if config.editor.insert_spaces {
                    "Spaces"
                } else {
                    "Tab size"
                };
                ui.label(format!("{kind}: {}", config.editor.tab_size));
            }
            Feature::Language => {
                ui.label(language(document));
            }
            Feature::Minimap => return minimap(ui, document),
            Feature::Completion => {}
        }
        None
    }
}

fn language(document: &Document) -> &'static str {
    match extension(document).as_deref() {
        Some("rs") => "Rust",
        Some("c" | "h") => "C",
        Some("cpp" | "cc" | "cxx" | "hpp") => "C++",
        Some("py" | "pyw") => "Python",
        Some("js" | "mjs" | "cjs" | "jsx") => "JavaScript",
        Some("ts" | "tsx") => "TypeScript",
        Some("html" | "htm") => "HTML",
        Some("css") => "CSS",
        Some("svg" | "xml") => "XML",
        Some("toml") => "TOML",
        Some("json") => "JSON",
        Some("yaml" | "yml") => "YAML",
        Some("md" | "markdown") => "Markdown",
        Some("sh" | "bash" | "zsh") => "Shell",
        Some("go") => "Go",
        Some("java") => "Java",
        Some("lua") => "Lua",
        _ => "Plain text",
    }
}

fn minimap(ui: &mut Ui, document: &Document) -> Option<Command> {
    let (response, painter) = ui.allocate_painter(
        ui.available_size().max(egui::Vec2::splat(1.0)),
        egui::Sense::click_and_drag(),
    );
    let rect = response.rect.intersect(ui.clip_rect());
    if !rect.is_positive() {
        return None;
    }
    let rows = document.line_count();
    let samples = rows.min((rect.height() / 2.0) as usize).clamp(1, 512);
    let step = rect.height() / samples as f32;
    let cell = (rect.width() / 80.0).min(1.8);
    let ink = ui.visuals().weak_text_color().gamma_multiply(0.65);
    let cursor = (document.position().0 - 1) * samples / rows;
    painter.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(rect.left(), rect.top() + cursor as f32 * step),
            egui::vec2(rect.width(), step.max(2.0)),
        ),
        0.0,
        ui.visuals().selection.bg_fill,
    );
    for sample in 0..samples {
        let y = rect.top() + (sample as f32 + 0.5) * step;
        let line = document.line_text(sample * rows / samples);
        let mut start = None;
        for (column, ch) in line.chars().take(80).chain([' ']).enumerate() {
            if !ch.is_whitespace() {
                start.get_or_insert(column);
            } else if let Some(start) = start.take() {
                painter.hline(
                    (rect.left() + start as f32 * cell)..=(rect.left() + column as f32 * cell),
                    y,
                    egui::Stroke::new(step.min(1.5), ink),
                );
            }
        }
    }
    if (response.clicked() || response.dragged())
        && let Some(position) = response.interact_pointer_pos()
    {
        let fraction = ((position.y - rect.top()) / rect.height()).clamp(0.0, 1.0);
        return Some(Command::Goto {
            line: ((fraction * rows as f32) as usize).min(rows - 1) + 1,
            column: 1,
        });
    }
    None
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use super::*;
    use crate::{Synth, command::CompletionAction};

    fn until(mut condition: impl FnMut() -> bool) {
        let deadline = Instant::now() + Duration::from_secs(3);
        while !condition() {
            assert!(
                Instant::now() < deadline,
                "Timed out waiting for workspace work"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn position(shape: &egui::Shape, text: &str) -> Option<egui::Pos2> {
        match shape {
            egui::Shape::Text(galley) if galley.galley.job.text == text => {
                Some(galley.pos + galley.galley.rect.center().to_vec2())
            }
            egui::Shape::Vec(shapes) => shapes.iter().find_map(|shape| position(shape, text)),
            _ => None,
        }
    }

    #[test]
    fn typed_explorer_commands_load_only_explicitly_requested_folders_and_open_a_file() {
        let sandbox = tempfile::tempdir().unwrap();
        let root = sandbox.path().canonicalize().unwrap().join("A project");
        let nested = root.join("src");
        fs::create_dir_all(nested.join("deeper")).unwrap();
        let file = nested.join("note é.md");
        fs::write(&file, "# file").unwrap();
        fs::write(nested.join("deeper/hidden.txt"), "not discovered").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(&nested, root.join("shortcut")).unwrap();
        let settings = sandbox.path().join("config.toml");
        fs::write(
            &settings,
            "[editor]\nrecover_unsaved_documents = false\n[workspace]\nexplorer = true\n",
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, sandbox.path().join("synth-test"), settings);
        let parse = |words: &[&str]| {
            Command::parse(
                &words.iter().map(Into::into).collect::<Vec<_>>(),
                sandbox.path(),
            )
            .unwrap()
        };
        assert!(app.workspace.explorer.is_none());
        let root_command = parse(&["explorer", "root", "A", "project"]);
        app.execute(&ctx, root_command).unwrap();
        until(|| {
            app.poll_workspace(&ctx);
            app.workspace.explorer.as_ref().unwrap().directory.is_none()
        });
        let list = |app: &mut Synth| app.execute(&ctx, parse(&["explorer", "list"])).unwrap();
        let opened = list(&mut app);
        assert!(opened.contains("src/"));
        assert!(!opened.contains("note é.md") && !opened.contains("shortcut"));
        assert!(
            app.execute(&ctx, parse(&["explorer", "open", "src/note", "é.md"]))
                .is_err()
        );

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(880.0, 660.0));
        let frame = |app: &mut Synth, input| {
            let mut commands = Vec::new();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events: input,
                    ..Default::default()
                },
                |ctx| {
                    commands =
                        app.workspace
                            .show_default(ctx, app.documents.current(), &app.config, true);
                },
            );
            (output.shapes, commands)
        };
        let click = |app: &mut Synth, label| {
            let (shapes, _) = frame(app, Vec::new());
            let pos = shapes
                .iter()
                .find_map(|shape| position(&shape.shape, label))
                .unwrap_or_else(|| panic!("Missing Explorer row {label:?}"));
            let pointer = |pressed| egui::Event::PointerButton {
                pos,
                pressed,
                button: egui::PointerButton::Primary,
                modifiers: egui::Modifiers::NONE,
            };
            frame(app, vec![egui::Event::PointerMoved(pos), pointer(true)]);
            frame(app, vec![pointer(false)]).1
        };
        let expanded = click(&mut app, "▸ src");
        assert!(
            matches!(expanded.as_slice(), [Command::Explorer(ExplorerAction::Expand(path))] if *path == nested)
        );
        assert!(!list(&mut app).contains("note é.md"));
        app.execute(&ctx, expanded.into_iter().next().unwrap())
            .unwrap();
        until(|| {
            app.poll_workspace(&ctx);
            app.workspace.explorer.as_ref().unwrap().directory.is_none()
        });
        let expanded = list(&mut app);
        assert!(expanded.contains("note é.md"));
        assert!(!expanded.contains("hidden.txt"));

        let opened = click(&mut app, "note é.md");
        assert!(
            matches!(opened.as_slice(), [Command::Explorer(ExplorerAction::Open(path))] if *path == file)
        );
        app.execute(&ctx, opened.into_iter().next().unwrap())
            .unwrap();
        until(|| {
            app.poll_workspace(&ctx);
            app.documents.current().path.as_deref() == Some(&file)
        });
        assert_eq!(app.documents.current().text, "# file");
        app.execute(&ctx, parse(&["explorer", "collapse", "src"]))
            .unwrap();
        assert!(!list(&mut app).contains("note é.md"));
        app.execute(&ctx, parse(&["explorer", "file-folder"]))
            .unwrap();
        until(|| {
            app.poll_workspace(&ctx);
            app.workspace.explorer.as_ref().unwrap().directory.is_none()
        });
        assert!(list(&mut app).starts_with(&nested.display().to_string()));
        fs::write(nested.join("new.txt"), "new").unwrap();
        app.execute(&ctx, parse(&["explorer", "refresh"])).unwrap();
        until(|| {
            app.poll_workspace(&ctx);
            app.workspace.explorer.as_ref().unwrap().directory.is_none()
        });
        assert!(list(&mut app).contains("new.txt"));
    }

    #[test]
    fn live_reload_disables_commands_and_cancels_workspace_work() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("config.toml");
        let base = "[editor]\nrecover_unsaved_documents = false\n";
        fs::write(&settings, base).unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, directory.path().join("synth-test"), settings.clone());
        let explorer = || {
            Command::Explorer(ExplorerAction::Root(
                directory.path().to_owned().into_os_string(),
            ))
        };
        assert!(app.execute(&ctx, explorer()).is_err());
        assert!(
            app.execute(&ctx, Command::GitRefresh(GitQuery::Status))
                .is_err()
        );
        assert!(
            app.execute(&ctx, Command::Complete(CompletionAction::Start))
                .is_err()
        );
        assert!(app.workspace.explorer.is_none());
        assert!(app.workspace.output.is_none());
        assert!(app.workspace.source_control.is_none());
        assert!(app.workspace.outline.is_none());
        assert!(app.workspace.problems.is_none());

        fs::write(
            &settings,
            format!("{base}[workspace]\nexplorer = true\nsource_control = true\noutput = true\n"),
        )
        .unwrap();
        until(|| {
            app.poll_settings_reload(&ctx);
            app.config.workspace.explorer
        });
        assert!(app.workspace.explorer.is_none());
        assert!(app.workspace.source_control.is_none());
        assert!(app.workspace.output.is_none());
        let (ready, running) = mpsc::channel();
        let (finished, stopped) = mpsc::channel();
        let job = Job::start(&ctx, move |cancel| {
            ready.send(()).unwrap();
            while !cancel.stopped() {
                std::thread::yield_now();
            }
            finished.send(()).unwrap();
            Err("canceled".into())
        })
        .unwrap();
        app.workspace.explorer = Some(Box::new(Explorer {
            directory: Some(job),
            ..Explorer::default()
        }));
        running.recv_timeout(Duration::from_secs(2)).unwrap();
        fs::write(
            &settings,
            format!("{base}[workspace]\nexplorer = 'invalid'\n"),
        )
        .unwrap();
        until(|| {
            app.poll_settings_reload(&ctx);
            app.config_error.is_some()
        });
        assert!(app.config.workspace.explorer);
        assert!(app.workspace.explorer.as_ref().unwrap().directory.is_some());
        fs::write(&settings, base).unwrap();
        until(|| {
            app.poll_settings_reload(&ctx);
            !app.config.workspace.explorer
        });
        stopped.recv_timeout(Duration::from_secs(2)).unwrap();
        assert!(app.workspace.explorer.is_none());
        assert!(app.workspace.output.is_none());
        assert!(app.workspace.source_control.is_none());
        assert!(app.execute(&ctx, explorer()).is_err());
    }

    #[test]
    fn completion_hotkeys_use_commands_and_insert_unicode_without_changing_line_endings() {
        let directory = tempfile::tempdir().unwrap();
        let settings = directory.path().join("config.toml");
        fs::write(
            &settings,
            r#"
[editor]
recover_unsaved_documents = false
[workspace]
completion = true
[keybinds]
"Ctrl+Space" = "synth complete"
Esc = "synth terminal toggle-edit"
"#,
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, directory.path().join("synth-test"), settings);
        let document = app.documents.current_mut();
        document.text = "αlpha αlgebra\r\nαl".into();
        document.text_changed();
        app.execute(&ctx, Command::Goto { line: 2, column: 3 })
            .unwrap();

        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(880.0, 660.0));
        let frame = |app: &mut Synth, events| {
            let mut fired = Vec::new();
            let output = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    for action in app.shortcut_commands(ctx) {
                        if let crate::config::ShortcutAction::Synth(command) = action {
                            fired.push(command.clone());
                            app.execute(ctx, command).unwrap();
                        }
                    }
                    if app.pending_focus.take().is_some() {
                        let id =
                            crate::editor::Editor::id(app.documents.current(), app.active_pane);
                        ctx.memory_mut(|memory| memory.request_focus(id));
                    }
                    egui::CentralPanel::default().show(ctx, |ui| {
                        if let Some(command) = app.show_panes(ui) {
                            fired.push(command.clone());
                            app.execute_from_ui(ctx, command);
                        }
                    });
                },
            );
            (output.shapes, fired)
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            modifiers,
            pressed: true,
            repeat: false,
            physical_key: None,
        };
        frame(&mut app, Vec::new());
        let (_, commands) = frame(&mut app, vec![key(egui::Key::Space, egui::Modifiers::CTRL)]);
        assert!(matches!(
            commands.as_slice(),
            [Command::Complete(CompletionAction::Start)]
        ));
        frame(&mut app, Vec::new());
        assert_eq!(
            app.execute(&ctx, Command::Complete(CompletionAction::List))
                .unwrap(),
            "* 1  αlpha\n  2  αlgebra"
        );
        let (_, commands) = frame(
            &mut app,
            vec![key(egui::Key::ArrowDown, egui::Modifiers::NONE)],
        );
        assert!(matches!(
            commands.as_slice(),
            [Command::Complete(CompletionAction::Next)]
        ));
        let (_, commands) = frame(&mut app, vec![key(egui::Key::Enter, egui::Modifiers::NONE)]);
        assert!(matches!(
            commands.as_slice(),
            [Command::Complete(CompletionAction::Accept(None))]
        ));
        assert_eq!(app.documents.current().text, "αlpha αlgebra\r\nαlgebra");
        assert!(
            app.execute(&ctx, Command::Complete(CompletionAction::List))
                .is_err()
        );

        let doc = app.documents.current_mut();
        doc.text = "αlpha αlgebra\r\nαl".into();
        doc.text_changed();
        app.execute(&ctx, Command::Goto { line: 2, column: 3 })
            .unwrap();
        frame(&mut app, Vec::new());
        app.execute(&ctx, Command::Complete(CompletionAction::Start))
            .unwrap();
        frame(&mut app, Vec::new());
        let (_, commands) = frame(
            &mut app,
            vec![key(egui::Key::Escape, egui::Modifiers::NONE)],
        );
        assert!(matches!(
            commands.as_slice(),
            [Command::Complete(CompletionAction::Cancel)]
        ));
        assert!(!app.terminal_open);
        assert!(
            app.execute(&ctx, Command::Complete(CompletionAction::List))
                .is_err()
        );

        app.execute(&ctx, Command::Complete(CompletionAction::Start))
            .unwrap();
        frame(&mut app, Vec::new());
        let (shapes, _) = frame(&mut app, Vec::new());
        let pos = shapes
            .iter()
            .find_map(|shape| position(&shape.shape, "αlpha"))
            .expect("A completion row was rendered at the caret");
        let pointer = |pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        frame(&mut app, vec![egui::Event::PointerMoved(pos)]);
        frame(&mut app, vec![pointer(true)]);
        let (_, commands) = frame(&mut app, vec![pointer(false)]);
        assert!(matches!(
            commands.as_slice(),
            [Command::Complete(CompletionAction::Accept(Some(1)))]
        ));
        assert_eq!(app.documents.current().text, "αlpha αlgebra\r\nαlpha");
    }

    #[test]
    fn navigation_panels_and_local_analysis_use_the_active_document() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a.md");
        fs::write(&file, "# C#\n```rust\n# Not a heading\n```\n## Second ##\n").unwrap();
        let json = directory.path().join("broken.json");
        fs::write(&json, "{\n  \"x\": ???\n}").unwrap();
        let settings = directory.path().join("config.toml");
        fs::write(&settings, "[editor]\nrecover_unsaved_documents = false\n[workspace]\nactivity = true\nexplorer = true\noutline = true\npanel_tabs = true\noutput = true\nproblems = true\ndiagnostic_status = true\n").unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, directory.path().join("synth-test"), settings);
        app.execute(&ctx, Command::Open(file.into_os_string()))
            .unwrap();
        app.execute(&ctx, Command::Activity(ActivityView::Outline))
            .unwrap();
        assert!(app.workspace.visible(Feature::Outline, &app.config));
        assert!(!app.workspace.visible(Feature::Explorer, &app.config));

        let mut time = 0.0;
        let mut frame = |app: &mut Synth| {
            time += 0.2;
            let _ = ctx.run(
                egui::RawInput {
                    time: Some(time),
                    ..Default::default()
                },
                |ctx| {
                    app.poll_workspace(ctx);
                    app.workspace
                        .show_default(ctx, app.documents.current(), &app.config, true);
                },
            );
        };
        until(|| {
            frame(&mut app);
            app.workspace
                .outline
                .as_ref()
                .and_then(|analysis| analysis.result.as_ref())
                .is_some()
        });
        let result = app
            .workspace
            .outline
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!(result, &[(1, 1, "C#".into()), (5, 2, "Second".into())]);
        app.execute(&ctx, Command::Activity(ActivityView::Explorer))
            .unwrap();

        app.execute(&ctx, Command::Panel(PanelView::Terminal))
            .unwrap();
        assert!(app.terminal_open);
        assert!(app.terminal.is_none());
        app.execute(&ctx, Command::Panel(PanelView::Output))
            .unwrap();
        assert!(!app.terminal_open);
        assert!(app.workspace.visible(Feature::Output, &app.config));
        assert!(
            app.workspace
                .output
                .as_ref()
                .unwrap()
                .iter()
                .any(|(text, _)| text.contains("Opened"))
        );
        app.execute(&ctx, Command::ClearOutput).unwrap();
        assert!(app.workspace.output.is_none());

        app.execute(&ctx, Command::Open(json.into_os_string()))
            .unwrap();
        app.execute(&ctx, Command::Panel(PanelView::Problems))
            .unwrap();
        until(|| {
            frame(&mut app);
            app.workspace
                .problems
                .as_ref()
                .and_then(|analysis| analysis.result.as_ref())
                .is_some()
        });
        let result = app
            .workspace
            .problems
            .as_ref()
            .unwrap()
            .result
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap()
            .as_ref()
            .unwrap();
        assert_eq!((result.line, result.column), (2, 8));
        assert!(diagnose("key = [", true).is_some());
        assert!(diagnose("key = [1]", true).is_none());
    }

    #[test]
    fn git_queries_return_real_repository_data_only_after_refresh() {
        if process::Command::new("git")
            .arg("--version")
            .output()
            .is_err()
        {
            return;
        }
        let folder = tempfile::tempdir().unwrap();
        let git_fixture = |args: &[&str]| {
            let output = process::Command::new("git")
                .current_dir(folder.path())
                .env("GIT_CONFIG_NOSYSTEM", "1")
                .env("GIT_CONFIG_GLOBAL", folder.path().join("global-config"))
                .args([
                    "-c",
                    "core.hooksPath=.git/disabled-hooks",
                    "-c",
                    "commit.gpgsign=false",
                ])
                .args(args)
                .output()
                .unwrap();
            assert!(
                output.status.success(),
                "{}",
                String::from_utf8_lossy(&output.stderr)
            );
        };
        git_fixture(&["init", "--initial-branch=main"]);
        let file = folder.path().join("note [1].md");
        fs::write(&file, "# First").unwrap();
        git_fixture(&["add", "--", "note [1].md"]);
        git_fixture(&[
            "-c",
            "user.name=Synth",
            "-c",
            "user.email=synth@example.invalid",
            "commit",
            "-m",
            "Original subject",
        ]);
        fs::write(&file, "# Changed").unwrap();
        fs::write(folder.path().join("untracked.txt"), "new").unwrap();

        let ctx = egui::Context::default();
        let settings = folder.path().join("config.toml");
        fs::write(&settings, "[editor]\nrecover_unsaved_documents = false\n[workspace]\nsource_control = true\ntimeline = true\ngit_branch = true\n").unwrap();
        let mut app = Synth::new(&ctx, folder.path().join("synth-test"), settings);
        app.execute(&ctx, Command::Open(file.into_os_string()))
            .unwrap();
        for (query, expected) in [
            (GitQuery::Status, "?? untracked.txt"),
            (GitQuery::Timeline, "Original subject"),
            (GitQuery::Branch, "main"),
        ] {
            assert!(app.execute(&ctx, Command::GitShow(query)).is_err());
            app.execute(&ctx, Command::GitRefresh(query)).unwrap();
            until(|| {
                let output = app.execute(&ctx, Command::GitShow(query)).unwrap();
                if output == "Reading Git…" {
                    return false;
                }
                assert!(output.contains(expected), "{query:?}: {output}");
                true
            });
        }
    }
}
