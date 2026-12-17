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
    config::{Button, ButtonGroup, Config, Palette},
    document::Document,
    file_icons,
    layout::Dock,
};

macro_rules! features {
    ($($variant:ident => $field:ident),+ $(,)?) => {
        #[cfg_attr(test, derive(serde::Serialize))]
        #[derive(Deserialize)]
        #[serde(default, deny_unknown_fields)]
        pub struct Settings {
            $(pub $field: bool,)+
            pub explorer_width: f32,
            pub explorer_resizable: bool,
            pub bottom_panel_height: f32,
            pub bottom_panel_resizable: bool,
            pub minimap_syntax_colors: bool,
            pub quick_open: bool,
            pub command_palette: bool,
        }

        impl Default for Settings {
            fn default() -> Self {
                Self {
                    $($field: false,)+
                    explorer_width: 248.0,
                    explorer_resizable: false,
                    bottom_panel_height: 156.0,
                    bottom_panel_resizable: false,
                    minimap_syntax_colors: true,
                    quick_open: false,
                    command_palette: false,
                }
            }
        }

        #[derive(Clone, Copy, Debug, Deserialize, serde::Serialize, Eq, Hash, PartialEq)]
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
const STATUS: &[Feature] = &[
    Feature::GitBranch,
    Feature::DiagnosticStatus,
    Feature::Indentation,
    Feature::Language,
];
const DEFAULT_DOCKS: &[(Dock, f32, &[Feature])] = &[
    (Dock::Left, 48.0, &[Feature::Activity]),
    (Dock::Left, 248.0, &[Feature::Explorer]),
    (Dock::Left, 210.0, &[Feature::Outline]),
    (Dock::Left, 248.0, &[Feature::SourceControl]),
    (Dock::Left, 220.0, &[Feature::Timeline]),
    (Dock::Top, 30.0, &[Feature::Split, Feature::Breadcrumbs]),
    (Dock::Bottom, 26.0, STATUS),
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

pub(crate) struct Cancellation {
    requested: AtomicBool,
    child: Mutex<Option<Child>>,
}

impl Cancellation {
    pub(crate) fn stopped(&self) -> bool {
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

pub(crate) struct Job<T> {
    result: mpsc::Receiver<Result<T, String>>,
    cancellation: Arc<Cancellation>,
}

impl<T: Send + 'static> Job<T> {
    pub(crate) fn start(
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

pub(crate) fn poll<T>(job: &mut Option<Job<T>>) -> Option<Result<T, String>> {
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
    trashing: Option<Job<PathBuf>>,
    mutation: Option<Job<ExplorerEdit>>,
    renaming: bool,
    pending_trash: Option<PathBuf>,
    error: Option<String>,
    limited: bool,
    icons: Option<file_icons::Cache>,
}

pub enum ExplorerEdit {
    Created { path: PathBuf, directory: bool },
    Renamed { from: PathBuf, to: PathBuf },
}

pub fn validate_entry_name(name: &std::ffi::OsStr) -> Result<(), String> {
    let path = Path::new(name);
    let mut parts = path.components();
    let text = name.to_string_lossy();
    if !matches!(parts.next(), Some(std::path::Component::Normal(part)) if part == name)
        || parts.next().is_some()
        || text.contains(['/', '\\', '\0'])
        || text.trim().is_empty()
    {
        return Err("Enter a single file or folder name, without slashes".into());
    }
    #[cfg(windows)]
    {
        let base = text
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if text.contains([':', '*', '?', '"', '<', '>', '|'])
            || text.ends_with(['.', ' '])
            || text.chars().any(|ch| ch.is_control())
            || matches!(base.as_str(), "CON" | "NUL" | "PRN" | "AUX")
            || base
                .strip_prefix("COM")
                .or_else(|| base.strip_prefix("LPT"))
                .is_some_and(|number| {
                    matches!(
                        number,
                        "0" | "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
                    )
                })
        {
            return Err("This name is reserved or invalid on Windows".into());
        }
    }
    Ok(())
}

#[cfg(any(target_os = "linux", target_os = "macos"))]
fn rename_without_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};
    let encode = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))
    };
    let from = encode(from)?;
    let to = encode(to)?;
    #[cfg(target_os = "linux")]
    let status = unsafe {
        libc::renameat2(
            libc::AT_FDCWD,
            from.as_ptr(),
            libc::AT_FDCWD,
            to.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    #[cfg(target_os = "macos")]
    let status = unsafe { libc::renamex_np(from.as_ptr(), to.as_ptr(), libc::RENAME_EXCL) };
    if status == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
fn rename_without_replace(from: &Path, to: &Path) -> io::Result<()> {
    use std::os::windows::ffi::OsStrExt;
    use windows_sys::Win32::Storage::FileSystem::MoveFileExW;
    let encode = |path: &Path| {
        path.as_os_str()
            .encode_wide()
            .chain([0])
            .collect::<Vec<_>>()
    };
    let from = encode(from);
    let to = encode(to);
    if unsafe { MoveFileExW(from.as_ptr(), to.as_ptr(), 0) } != 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(not(any(windows, target_os = "linux", target_os = "macos")))]
fn rename_without_replace(_: &Path, _: &Path) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "Safe rename is not supported on this platform",
    ))
}

fn validate_directory(path: &Path, root: &Path) -> Result<(), String> {
    if path == root {
        if fs::symlink_metadata(root).is_ok_and(|metadata| metadata.is_dir())
            && fs::canonicalize(root).ok().as_deref() == Some(root)
        {
            return Ok(());
        }
        return Err("Explorer root changed on disk; choose it again".into());
    }
    trash_target(path, root, true)
}

fn create_entry(
    path: PathBuf,
    root: &Path,
    directory: bool,
    cancel: &Cancellation,
) -> Result<ExplorerEdit, String> {
    let parent = path.parent().ok_or("Expected a parent folder")?;
    validate_directory(parent, root)?;
    if cancel.stopped() {
        return Err("Creation cancelled".into());
    }
    let result = if directory {
        fs::create_dir(&path)
    } else {
        fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&path)
            .map(drop)
    };
    result.map_err(|error| format!("Could not create {}: {error}", path.display()))?;
    Ok(ExplorerEdit::Created { path, directory })
}

fn trash_target(path: &Path, root: &Path, directory: bool) -> Result<(), String> {
    if path == root || !path.starts_with(root) {
        return Err("Only items inside the Explorer root can be modified".into());
    }
    let metadata =
        fs::symlink_metadata(path).map_err(|error| format!("{}: {error}", path.display()))?;
    if (if directory {
        !metadata.is_dir()
    } else {
        !metadata.is_file()
    }) || fs::canonicalize(path).ok().as_deref() != Some(path)
    {
        return Err(
            "Item moved, changed type or became a symbolic link; refresh the Explorer".into(),
        );
    }
    Ok(())
}

fn move_to_trash(
    path: PathBuf,
    root: &Path,
    directory: bool,
    cancel: &Cancellation,
) -> Result<PathBuf, String> {
    trash_target(&path, root, directory)?;
    if cancel.stopped() {
        return Err("Trash cancelled".into());
    }
    trash::delete(&path)
        .map_err(|error| format!("Could not move {} to Trash: {error}", path.display()))?;
    Ok(path)
}

fn creation_menu(
    ui: &mut Ui,
    parent: Option<&Path>,
    enabled: bool,
    contextual: bool,
) -> Option<Command> {
    for directory in [false, true] {
        let label = match (directory, contextual) {
            (false, false) => "New file…",
            (true, false) => "New folder…",
            (false, true) => "New file here…",
            (true, true) => "New folder here…",
        };
        if ui.add_enabled(enabled, egui::Button::new(label)).clicked() {
            let parent = parent.map(|path| path.as_os_str().to_os_string());
            ui.close_menu();
            return Some(Command::Explorer(if directory {
                ExplorerAction::PromptFolder(parent)
            } else {
                ExplorerAction::PromptFile(parent)
            }));
        }
    }
    None
}

impl Explorer {
    fn scan(&mut self, ctx: &egui::Context, path: PathBuf, depth: usize) -> Reply {
        self.error = None;
        self.directory = Some(Job::start(ctx, move |cancel| {
            read_directory(path, depth, cancel)
        })?);
        Ok(String::new())
    }

    fn resolve_location(
        &self,
        path: Option<&std::ffi::OsStr>,
        directory: bool,
    ) -> Result<PathBuf, String> {
        let root = self.root.as_ref().ok_or("Choose an Explorer root first")?;
        let location = path.map_or_else(|| root.clone(), |path| root.join(path));
        if directory && location == *root
            || self
                .entries
                .iter()
                .any(|entry| entry.path == location && (!directory || entry.directory))
        {
            Ok(location)
        } else {
            Err(format!(
                "{} is not a visible Explorer {}",
                location.display(),
                if directory { "folder" } else { "item" }
            ))
        }
    }

    fn insert_group(&mut self, group: Vec<Entry>) {
        let entry = &group[0];
        let depth = entry.depth;
        let parent = entry.path.parent().unwrap();
        let start = if depth == 0 {
            0
        } else {
            let Some(index) = self
                .entries
                .iter()
                .position(|row| row.path == parent && row.expanded)
            else {
                return;
            };
            index + 1
        };
        let index = start
            + self.entries[start..]
                .iter()
                .take_while(|row| {
                    row.depth > depth
                        || (row.depth == depth
                            && row
                                .directory
                                .cmp(&entry.directory)
                                .reverse()
                                .then_with(|| row.path.cmp(&entry.path))
                                .is_lt())
                })
                .count();
        if self.entries.len() + group.len() <= MAX_VISIBLE_ENTRIES {
            self.entries.splice(index..index, group);
        } else {
            self.limited = true;
        }
    }

    fn apply_edit(&mut self, ctx: &egui::Context, edit: &ExplorerEdit) {
        match edit {
            ExplorerEdit::Created { path, directory } => {
                let parent = path.parent().unwrap();
                let depth = if self.root.as_deref() == Some(parent) {
                    0
                } else {
                    let Some(row) = self.entries.iter().find(|row| row.path == parent) else {
                        return;
                    };
                    if !row.expanded {
                        if let Err(error) = self.scan(ctx, parent.to_path_buf(), row.depth + 1) {
                            self.error = Some(error);
                        }
                        return;
                    }
                    row.depth + 1
                };
                self.insert_group(vec![Entry {
                    path: path.clone(),
                    depth,
                    directory: *directory,
                    expanded: false,
                }]);
            }
            ExplorerEdit::Renamed { from, to } => {
                let Some(index) = self.entries.iter().position(|row| row.path == *from) else {
                    return;
                };
                let depth = self.entries[index].depth;
                let count = 1 + self.entries[index + 1..]
                    .iter()
                    .take_while(|row| row.depth > depth)
                    .count();
                let group = self
                    .entries
                    .drain(index..index + count)
                    .map(|mut row| {
                        let relative = row
                            .path
                            .strip_prefix(from)
                            .expect("nested row inside renamed folder");
                        row.path = if relative.as_os_str().is_empty() {
                            to.clone()
                        } else {
                            to.join(relative)
                        };
                        row
                    })
                    .collect();
                self.insert_group(group);
            }
        }
    }

    fn execute(
        &mut self,
        ctx: &egui::Context,
        current: &Document,
        action: ExplorerAction,
    ) -> Reply {
        if (self.trashing.is_some() || self.mutation.is_some())
            && !matches!(action, ExplorerAction::List)
        {
            return Err("Wait for the current Explorer operation".into());
        }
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
            self.pending_trash = None;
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
            if self.trashing.is_some() {
                text.push_str("\nMoving an item to Trash…");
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
        if let ExplorerAction::CreateFile(path) | ExplorerAction::CreateFolder(path) = &action {
            let path = root.join(path);
            let name = path.file_name().ok_or("Expected a file or folder name")?;
            validate_entry_name(name)?;
            let parent = path.parent().ok_or("Expected a parent folder")?;
            self.resolve_location(Some(parent.as_os_str()), true)?;
            let root = root.clone();
            let directory = matches!(action, ExplorerAction::CreateFolder(_));
            self.error = None;
            self.mutation = Some(Job::start(ctx, move |cancel| {
                create_entry(path, &root, directory, cancel)
            })?);
            return Ok(String::new());
        }
        let path = match &action {
            ExplorerAction::Expand(path)
            | ExplorerAction::Collapse(path)
            | ExplorerAction::Open(path)
            | ExplorerAction::CopyPath(path)
            | ExplorerAction::RequestTrash(path)
            | ExplorerAction::ConfirmTrash(path)
            | ExplorerAction::Rename { path, .. } => root.join(path),
            _ => return Err("This Explorer action requires the Synth window".into()),
        };
        let index = self
            .entries
            .iter()
            .position(|row| row.path == path)
            .ok_or_else(|| format!("{} is outside the visible Explorer tree", path.display()))?;
        let row = &self.entries[index];
        self.error = None;
        match action {
            ExplorerAction::Rename { name, .. } => {
                validate_entry_name(&name)?;
                let to = path.with_file_name(name);
                if path == to {
                    return Ok(String::new());
                }
                let root = root.clone();
                let directory = row.directory;
                self.mutation = Some(Job::start(ctx, move |cancel| {
                    trash_target(&path, &root, directory)?;
                    if cancel.stopped() {
                        return Err("Rename cancelled".into());
                    }
                    rename_without_replace(&path, &to).map_err(|error| {
                        format!(
                            "Could not rename {} to {}: {error}",
                            path.display(),
                            to.display()
                        )
                    })?;
                    Ok(ExplorerEdit::Renamed { from: path, to })
                })?);
                self.renaming = true;
                Ok(String::new())
            }
            ExplorerAction::CopyPath(_) => {
                ctx.copy_text(path.to_string_lossy().into_owned());
                Ok(String::new())
            }
            ExplorerAction::RequestTrash(_) => {
                self.pending_trash = Some(path);
                Ok(String::new())
            }
            ExplorerAction::ConfirmTrash(_) => {
                if self.pending_trash.take().as_ref() != Some(&path) {
                    return Err("No matching Trash request is awaiting confirmation".into());
                }
                let root = root.clone();
                let directory = row.directory;
                self.trashing = Some(Job::start(ctx, move |cancel| {
                    move_to_trash(path, &root, directory, cancel)
                })?);
                Ok(String::new())
            }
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

    fn apply_trash(&mut self, result: Result<PathBuf, String>) -> Reply {
        match result {
            Ok(path) => {
                self.entries.retain(|entry| !entry.path.starts_with(&path));
                Ok(format!("Moved {} to Trash", path.display()))
            }
            Err(error) => {
                self.error = Some(error.clone());
                Err(error)
            }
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

    fn show(
        &mut self,
        ui: &mut Ui,
        current: &Document,
        icons: bool,
        icon_size: f32,
    ) -> Option<Command> {
        if !icons {
            self.icons = None;
        }
        let mut action = None;
        let idle = self.directory.is_none()
            && self.opening.is_none()
            && self.trashing.is_none()
            && self.mutation.is_none();
        ui.horizontal(|ui| {
            ui.strong("Explorer");
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                icon_menu_button(ui, UiIcon::More, "Explorer actions", |ui| {
                    if ui.button("Open folder…").clicked() {
                        action = Some(Command::OpenFolderDialog);
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(
                            current.path.is_some(),
                            egui::Button::new("Use active file’s folder"),
                        )
                        .clicked()
                    {
                        action = Some(Command::Explorer(ExplorerAction::FileFolder));
                        ui.close_menu();
                    }
                    if ui
                        .add_enabled(idle && self.root.is_some(), egui::Button::new("Refresh"))
                        .clicked()
                    {
                        action = Some(Command::Explorer(ExplorerAction::Refresh));
                        ui.close_menu();
                    }
                });
                ui.add_enabled_ui(idle && self.root.is_some(), |ui| {
                    icon_menu_button(ui, UiIcon::Add, "New file or folder", |ui| {
                        if let Some(command) = creation_menu(ui, None, true, false) {
                            action = Some(command);
                        }
                    });
                });
            });
        });
        ui.add_space(6.0);
        if self.root.is_none() {
            ui.label(egui::RichText::new("Open a folder to browse its files.").weak());
            ui.add_space(5.0);
            let button = egui::Button::new("Open folder…")
                .fill(ui.visuals().selection.bg_fill)
                .corner_radius(5.0);
            if ui.add_sized([ui.available_width(), 30.0], button).clicked() {
                action = Some(Command::OpenFolderDialog);
            }
            if current.path.is_some()
                && ui
                    .add_sized(
                        [ui.available_width(), 26.0],
                        egui::Button::new("Show active file’s folder").frame(false),
                    )
                    .clicked()
            {
                action = Some(Command::Explorer(ExplorerAction::FileFolder));
            }
            ui.add_space(3.0);
        }
        let edit = ui.add(
            egui::TextEdit::singleline(&mut self.input)
                .desired_width(ui.available_width())
                .margin(egui::Margin::symmetric(8, 6))
                .hint_text("Enter folder path…"),
        );
        let submit = edit.lost_focus() && ui.input(|input| input.key_pressed(egui::Key::Enter));
        if submit {
            let entered = PathBuf::from(&self.input);
            if entered.is_absolute() {
                action = Some(Command::Explorer(ExplorerAction::Root(
                    entered.into_os_string(),
                )));
            } else {
                self.error = Some("Enter an absolute path or choose a folder".into());
            }
        }
        ui.separator();
        if !idle {
            ui.spinner();
        }
        if self.limited {
            ui.label("Entry limit reached. Refresh or choose a smaller folder.");
        }
        if let Some(error) = &self.error {
            ui.colored_label(ui.visuals().error_fg_color, error);
        }
        let row_height = if icons {
            (icon_size + 4.0).max(22.0)
        } else {
            22.0
        };
        let mut clicked = None;
        let available = ui.available_size();
        let mut last_row = None;
        let scroll = egui::ScrollArea::vertical()
            .max_height(available.y.max(1.0))
            .auto_shrink([false, false])
            .show_rows(ui, row_height, self.entries.len(), |ui, rows| {
                for index in rows {
                    let row = &self.entries[index];
                    ui.push_id(&row.path, |ui| {
                        let name = row.path.file_name().unwrap_or_default().to_string_lossy();
                        let selected = current.path.as_ref() == Some(&row.path);
                        let (rect, response) = ui.allocate_exact_size(
                            egui::vec2(ui.available_width().max(1.0), row_height),
                            egui::Sense::click(),
                        );
                        if index + 1 == self.entries.len() {
                            last_row = Some(rect.bottom());
                        }
                        response.widget_info(|| {
                            egui::WidgetInfo::selected(
                                egui::WidgetType::SelectableLabel,
                                ui.is_enabled(),
                                selected,
                                name.as_ref(),
                            )
                        });
                        let palette = ui.visuals();
                        let widget = ui.style().interact(&response);
                        let painter = ui.painter_at(rect);
                        if selected || response.hovered() {
                            painter.rect_filled(
                                rect,
                                3.0,
                                if selected {
                                    palette.selection.bg_fill
                                } else {
                                    widget.weak_bg_fill
                                },
                            );
                        }
                        let ink = if selected {
                            palette.selection.stroke.color
                        } else {
                            widget.fg_stroke.color
                        };
                        let mut x =
                            rect.left() + 4.0 + (row.depth as f32 * 13.0).min(rect.width() * 0.52);
                        let icon_rect = |x, width| {
                            egui::Rect::from_center_size(
                                egui::pos2(x + width * 0.5, rect.center().y),
                                egui::Vec2::splat(width),
                            )
                        };
                        if row.directory {
                            draw_icon(
                                &painter,
                                icon_rect(x, 12.0),
                                if row.expanded {
                                    UiIcon::Down
                                } else {
                                    UiIcon::Right
                                },
                                ink,
                            );
                        }
                        x += 16.0;
                        if icons {
                            let icon = icon_rect(x, icon_size);
                            if row.directory {
                                draw_icon(
                                    &painter,
                                    icon,
                                    if row.expanded {
                                        UiIcon::FolderOpen
                                    } else {
                                        UiIcon::Folder
                                    },
                                    ink,
                                );
                            } else {
                                let texture = self
                                    .icons
                                    .get_or_insert_with(Default::default)
                                    .texture(ui.ctx(), &row.path);
                                file_icons::paint(&painter, icon, texture);
                            }
                            x += icon_size + 5.0;
                        }
                        let mut job = egui::text::LayoutJob::simple(
                            name.into_owned(),
                            egui::TextStyle::Body.resolve(ui.style()),
                            ink,
                            (rect.right() - x - 4.0).max(0.0),
                        );
                        job.wrap.max_rows = 1;
                        job.wrap.break_anywhere = true;
                        let galley = ui.fonts(|fonts| fonts.layout_job(job));
                        let y = rect.center().y - galley.size().y / 2.0;
                        painter.galley(egui::pos2(x, y), galley, ink);
                        response.context_menu(|ui| {
                            let path = || row.path.clone().into_os_string();
                            if row.directory {
                                if ui
                                    .button(if row.expanded {
                                        "Collapse folder"
                                    } else {
                                        "Expand folder"
                                    })
                                    .clicked()
                                {
                                    action = Some(Command::Explorer(if row.expanded {
                                        ExplorerAction::Collapse(path())
                                    } else {
                                        ExplorerAction::Expand(path())
                                    }));
                                    ui.close_menu();
                                }
                                if ui.button("Set as Explorer root").clicked() {
                                    action = Some(Command::Explorer(ExplorerAction::Root(path())));
                                    ui.close_menu();
                                }
                            } else if ui.button("Open").clicked() {
                                action = Some(Command::Explorer(ExplorerAction::Open(path())));
                                ui.close_menu();
                            }
                            ui.separator();
                            let parent = if row.directory {
                                Some(row.path.as_path())
                            } else {
                                row.path.parent()
                            };
                            if let Some(command) = creation_menu(ui, parent, idle, true) {
                                action = Some(command);
                            }
                            if ui.add_enabled(idle, egui::Button::new("Rename…")).clicked() {
                                action =
                                    Some(Command::Explorer(ExplorerAction::PromptRename(path())));
                                ui.close_menu();
                            }
                            if ui.button("Copy path").clicked() {
                                action = Some(Command::Explorer(ExplorerAction::CopyPath(path())));
                                ui.close_menu();
                            }
                            ui.separator();
                            if ui
                                .add_enabled(idle, egui::Button::new("Move to Trash…"))
                                .clicked()
                            {
                                action =
                                    Some(Command::Explorer(ExplorerAction::RequestTrash(path())));
                                ui.close_menu();
                            }
                        });
                        if response
                            .on_hover_text(row.path.display().to_string())
                            .clicked()
                        {
                            clicked = Some(index);
                        }
                    });
                }
            });
        let top = if self.entries.is_empty() {
            Some(scroll.inner_rect.top())
        } else {
            last_row
        };
        if let Some(top) = top {
            let mut background = scroll.inner_rect.intersect(ui.clip_rect());
            background.min.y = background.min.y.max(top);
            if background.is_positive() {
                ui.interact(
                    background,
                    ui.id().with("explorer empty space"),
                    egui::Sense::click(),
                )
                .context_menu(|ui| {
                    if self.root.is_some() {
                        if let Some(command) = creation_menu(ui, None, idle, false) {
                            action = Some(command);
                        }
                    } else if ui.button("Open folder…").clicked() {
                        action = Some(Command::OpenFolderDialog);
                        ui.close_menu();
                    }
                });
            }
        }
        if let Some(index) = clicked
            && idle
        {
            let row = &self.entries[index];
            let path = row.path.clone().into_os_string();
            action = Some(Command::Explorer(if row.expanded {
                ExplorerAction::Collapse(path)
            } else if row.directory {
                ExplorerAction::Expand(path)
            } else {
                ExplorerAction::Open(path)
            }));
        }
        action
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
    if (read.is_err() || bytes.len() as u64 > LIMIT)
        && let Some(child) = cancel.child.lock().unwrap().as_mut()
    {
        let _ = child.kill();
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
    if status.code() == Some(128)
        && std::env::var_os("GIT_DIR").is_none()
        && !directory.ancestors().any(|parent| {
            parent.join(".git").exists()
                || (parent.join("HEAD").is_file() && parent.join("objects").is_dir())
        })
    {
        return Ok("Not a Git repository".into());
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

type Outline = Vec<(usize, usize, String)>;

#[derive(Default)]
pub struct Workspace {
    explorer: Option<Box<Explorer>>,
    outline: Option<Box<Analysis<Outline>>>,
    problems: Option<Box<Analysis<Option<Diagnostic>>>>,
    source_control: Option<Box<GitView>>,
    timeline: Option<Box<GitView>>,
    git_branch: Option<Box<GitView>>,
    output: Option<VecDeque<(String, bool)>>,
    side: Option<Feature>,
    bottom: Option<Feature>,
    terminal_open: bool,
    pub(crate) bottom_hidden: bool,
    side_hidden: bool,
    goto_input: String,
    minimap: Option<Box<Minimap>>,
    quick: Option<Box<Quick>>,
    last_trash_result: Option<Reply>,
}

#[derive(serde::Serialize, Deserialize)]
pub(crate) struct WorkspaceSession {
    side: Option<Feature>,
    bottom: Option<Feature>,
    side_hidden: bool,
    bottom_hidden: bool,
    root: Option<std::ffi::OsString>,
    expanded: Vec<std::ffi::OsString>,
    #[serde(skip)]
    directory: Option<Directory>,
}

impl WorkspaceSession {
    pub fn load_tree(&mut self, cancel: &Cancellation) {
        let Some(root) = self
            .root
            .take()
            .map(PathBuf::from)
            .filter(|p| p.is_absolute())
        else {
            return;
        };
        let Ok(mut tree) = read_directory(root, 0, cancel) else {
            return;
        };
        let expanded: std::collections::HashSet<_> = self.expanded.drain(..).collect();
        let mut index = 0;
        while index < tree.entries.len() && !cancel.stopped() {
            let row = &tree.entries[index];
            if row.directory
                && expanded.contains(row.path.as_os_str())
                && let Ok(mut children) = read_directory(row.path.clone(), row.depth + 1, cancel)
            {
                let space = MAX_VISIBLE_ENTRIES - tree.entries.len();
                tree.limited |= children.limited || children.entries.len() > space;
                children.entries.truncate(space);
                tree.entries[index].expanded = true;
                tree.entries.splice(index + 1..index + 1, children.entries);
            }
            index += 1;
        }
        self.directory = Some(tree);
    }
}

impl Workspace {
    pub fn session(&self) -> WorkspaceSession {
        WorkspaceSession {
            side: self.side,
            bottom: self.bottom,
            side_hidden: self.side_hidden,
            bottom_hidden: self.bottom_hidden,
            root: self
                .explorer
                .as_ref()
                .and_then(|e| e.root.clone())
                .map(PathBuf::into_os_string),
            expanded: self
                .explorer
                .iter()
                .flat_map(|e| &e.entries)
                .filter(|row| row.expanded)
                .map(|row| row.path.as_os_str().to_owned())
                .collect(),
            directory: None,
        }
    }

    pub fn restore_session(&mut self, state: WorkspaceSession, settings: &Settings) {
        if settings.activity {
            self.side = state
                .side
                .filter(|f| SIDE.contains(f) && settings.enabled(*f));
            self.side_hidden = state.side_hidden;
        }
        if settings.panel_tabs {
            self.bottom = state
                .bottom
                .filter(|f| BOTTOM.contains(f) && settings.enabled(*f));
            self.bottom_hidden = state.bottom_hidden;
        }
        if settings.explorer
            && let Some(tree) = state.directory
        {
            let explorer = self.explorer.get_or_insert_with(Default::default);
            explorer.input = tree.path.to_string_lossy().into_owned();
            explorer.apply_directory(Ok(tree));
        }
    }

    pub fn quick_is_open(&self) -> bool {
        self.quick.is_some()
    }

    pub fn cancel_quick(&mut self) -> bool {
        self.quick.take().is_some()
    }

    pub fn open_quick(
        &mut self,
        ctx: &egui::Context,
        config: &Config,
        document: &Document,
        files: bool,
    ) -> Reply {
        if files && !config.workspace.quick_open {
            return Err("Enable workspace.quick_open to find project files".into());
        }
        if !files && !config.workspace.command_palette {
            return Err("Enable workspace.command_palette to find editor commands".into());
        }
        let chosen = self
            .explorer
            .as_ref()
            .and_then(|explorer| explorer.root.clone());
        let search_parent = chosen.is_none();
        let root = chosen.or_else(|| {
            document
                .path
                .as_deref()
                .and_then(Path::parent)
                .map(Path::to_path_buf)
        });
        self.quick = Some(Box::new(Quick::new(ctx, root, files, search_parent)));
        Ok(String::new())
    }

    pub fn show_quick(&mut self, ctx: &egui::Context, config: &Config) -> Option<Command> {
        let quick = self.quick.as_mut()?;
        let (action, close) = quick.show(ctx, config);
        if close || action.is_some() {
            self.quick = None;
        }
        action
    }

    pub fn take_trash_result(&mut self) -> Option<Reply> {
        self.last_trash_result.take()
    }

    pub fn explorer_location(
        &self,
        path: Option<&std::ffi::OsStr>,
        directory: bool,
    ) -> Result<PathBuf, String> {
        self.explorer
            .as_ref()
            .ok_or("Choose an Explorer root first")?
            .resolve_location(path, directory)
    }

    pub fn rename_in_progress(&self) -> bool {
        self.explorer
            .as_ref()
            .is_some_and(|explorer| explorer.renaming)
    }

    pub fn poll_explorer_edit(
        &mut self,
        ctx: &egui::Context,
        enabled: bool,
    ) -> Option<Result<ExplorerEdit, String>> {
        let explorer = self.explorer.as_mut()?;
        let result = poll(&mut explorer.mutation)?;
        explorer.renaming = false;
        match &result {
            Ok(edit) if enabled => explorer.apply_edit(ctx, edit),
            Err(error) if enabled => explorer.error = Some(error.clone()),
            _ => {}
        }
        if !enabled {
            self.explorer = None;
        }
        Some(result)
    }

    pub fn pending_trash(&self) -> Option<&Path> {
        self.explorer.as_ref()?.pending_trash.as_deref()
    }

    pub fn cancel_trash(&mut self) {
        if let Some(explorer) = &mut self.explorer {
            explorer.pending_trash = None;
        }
    }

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
        let feature = activity_feature(view);
        Self::require_placed(config, feature)?;
        self.side_hidden = false;
        self.side = Some(feature);
        Ok(String::new())
    }

    pub fn select_panel(&mut self, config: &Config, view: PanelView) -> Reply {
        Self::require_placed(config, Feature::PanelTabs)?;
        let feature = match view {
            PanelView::Problems => Feature::Problems,
            PanelView::Output => Feature::Output,
            PanelView::Terminal => return Ok(String::new()),
            PanelView::Hide => {
                self.bottom_hidden = true;
                return Ok(String::new());
            }
        };
        Self::require_placed(config, feature)?;
        self.bottom = Some(feature);
        self.bottom_hidden = false;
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
        if self.quick.as_ref().is_some_and(|quick| {
            if quick.files {
                !settings.quick_open
            } else {
                !settings.command_palette
            }
        }) {
            self.quick = None;
        }
        if !self
            .explorer
            .as_ref()
            .is_some_and(|explorer| explorer.mutation.is_some())
        {
            reconcile(settings.explorer, &mut self.explorer);
        }
        reconcile(settings.outline, &mut self.outline);
        reconcile(
            settings.problems || settings.diagnostic_status,
            &mut self.problems,
        );
        reconcile(settings.source_control, &mut self.source_control);
        reconcile(settings.timeline, &mut self.timeline);
        reconcile(settings.git_branch, &mut self.git_branch);
        reconcile(settings.output, &mut self.output);
        reconcile(
            settings.minimap && settings.minimap_syntax_colors,
            &mut self.minimap,
        );
        if !settings.activity || self.side.is_some_and(|feature| !settings.enabled(feature)) {
            self.side = None;
        }
        if !settings.panel_tabs
            || self
                .bottom
                .is_some_and(|feature| !settings.enabled(feature))
        {
            self.bottom = None;
            self.bottom_hidden = false;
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
        let trashed = self.explorer.as_mut().and_then(|explorer| {
            let result = poll(&mut explorer.trashing)?;
            Some(explorer.apply_trash(result))
        });
        if let Some(reply) = trashed {
            self.last_trash_result = Some(reply);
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
        if feature == Feature::Activity && config.layout.is_none() {
            return config
                .interface
                .show_sidebar
                .unwrap_or(config.workspace.activity)
                && !(config.buttons.sidebar.is_empty() && config.buttons.footer.is_empty());
        }
        if feature == Feature::Completion || !config.workspace.enabled(feature) {
            return false;
        }
        let placed = |feature| Self::placed(config, feature);
        if SIDE.contains(&feature) && config.workspace.activity && placed(Feature::Activity) {
            if self.side_hidden {
                return false;
            }
            return self.side.filter(|&feature| placed(feature)).or_else(|| {
                SIDE.iter()
                    .copied()
                    .find(|&feature| config.workspace.enabled(feature) && placed(feature))
            }) == Some(feature);
        }
        if BOTTOM.contains(&feature) && config.workspace.panel_tabs && placed(Feature::PanelTabs) {
            return !self.bottom_hidden
                && self.bottom.filter(|&feature| placed(feature)).or_else(|| {
                    BOTTOM
                        .iter()
                        .copied()
                        .find(|&feature| config.workspace.enabled(feature) && placed(feature))
                }) == Some(feature);
        }
        true
    }

    pub fn status_items(
        &mut self,
        ui: &mut Ui,
        document: &Document,
        config: &Config,
        enabled: bool,
    ) -> Vec<Command> {
        ui.add_enabled_ui(enabled, |ui| {
            let mut events = Vec::new();
            for &feature in STATUS {
                if self.visible(feature, config) && ui.available_width() > 52.0 {
                    events.extend(self.show(feature, ui, document, config));
                }
            }
            events
        })
        .inner
    }

    pub fn show_default(
        &mut self,
        ctx: &egui::Context,
        documents: &crate::document::Documents,
        config: &Config,
        enabled: bool,
    ) -> Vec<Command> {
        let document = documents.current();
        let mut events = Vec::new();
        for &(dock, size, features) in DEFAULT_DOCKS {
            if features[0] == Feature::Split {
                events.extend(crate::editor::tabs(ctx, documents, config, enabled));
                if self.visible(Feature::Activity, config)
                    && config.interface.show_tabs
                    && document.path.is_none()
                {
                    continue;
                }
            }
            if config.interface.show_status_bar && features == STATUS {
                continue;
            }
            if config.workspace.panel_tabs && BOTTOM.contains(&features[0]) {
                continue;
            }
            if !features
                .iter()
                .any(|&feature| self.visible(feature, config))
            {
                continue;
            }
            let bottom = BOTTOM.contains(&features[0]);
            let explorer = features[0] == Feature::Explorer;
            let size = if features[0] == Feature::Activity {
                if config.buttons.show_labels {
                    config.buttons.size + 142.0
                } else {
                    config.buttons.size + 10.0
                }
            } else if bottom {
                config.workspace.bottom_panel_height
            } else if explorer {
                config.workspace.explorer_width
            } else {
                size
            };
            let configured_size = size;
            let max = (dock.span(ctx.available_rect()) - 80.0).max(0.0);
            let size = size.min(max);
            if size < 12.0 {
                continue;
            }
            let rail = features[0] == Feature::Activity;
            let frame = egui::Frame::NONE
                .fill(if rail {
                    config.palette().surface_container_lowest
                } else {
                    config.palette().surface_container
                })
                .inner_margin(if explorer { 10 } else { 5 });
            dock.show_sized(
                ctx,
                egui::Id::new(("workspace", features[0], configured_size.to_bits())),
                size,
                frame,
                if explorer && config.workspace.explorer_resizable && max > 140.0 {
                    Some(140.0..=max.min(640.0))
                } else {
                    (bottom && config.workspace.bottom_panel_resizable && max > 72.0)
                        .then(|| 72.0..=max.min(640.0))
                },
                |ui| {
                    ui.add_enabled_ui(enabled, |ui| {
                        let mut show = |ui: &mut Ui| {
                            for &feature in features {
                                if self.visible(feature, config) {
                                    events.extend(self.show(feature, ui, document, config));
                                }
                            }
                        };
                        if dock.horizontal() && !bottom {
                            ui.horizontal(show);
                        } else {
                            show(ui);
                        }
                    });
                },
            );
        }
        if config.workspace.panel_tabs {
            let selected = BOTTOM
                .iter()
                .copied()
                .find(|&feature| self.visible(feature, config));
            let max = (ctx.available_rect().height() - 80.0).max(0.0);
            let size = if selected.is_some() {
                config.workspace.bottom_panel_height
            } else {
                34.0
            };
            if max >= 34.0 {
                let frame = egui::Frame::NONE
                    .fill(config.palette().surface_container)
                    .inner_margin(5);
                Dock::Bottom.show_sized(
                    ctx,
                    egui::Id::new(("workspace bottom", size.to_bits())),
                    size.min(max),
                    frame,
                    (selected.is_some() && config.workspace.bottom_panel_resizable && max > 72.0)
                        .then(|| 72.0..=max.min(640.0)),
                    |ui| {
                        ui.add_enabled_ui(enabled, |ui| {
                            events.extend(self.show(Feature::PanelTabs, ui, document, config));
                            if let Some(feature) = selected {
                                ui.separator();
                                egui::ScrollArea::vertical()
                                    .id_salt(feature)
                                    .auto_shrink([false, false])
                                    .stick_to_bottom(feature == Feature::Output)
                                    .show(ui, |ui| {
                                        events.extend(self.show(feature, ui, document, config));
                                    });
                            }
                        });
                    },
                );
            }
        }
        events
    }

    pub fn show_default_minimap(
        &mut self,
        ctx: &egui::Context,
        document: &Document,
        config: &Config,
        enabled: bool,
    ) -> Option<Command> {
        if !self.visible(Feature::Minimap, config) || ctx.available_rect().width() < 220.0 {
            return None;
        }
        let mut action = None;
        Dock::Right.show_sized(
            ctx,
            egui::Id::new("editor minimap"),
            88.0,
            egui::Frame::NONE
                .fill(config.palette().surface)
                .inner_margin(4),
            None,
            |ui| {
                action = ui
                    .add_enabled_ui(enabled, |ui| {
                        self.show(Feature::Minimap, ui, document, config)
                    })
                    .inner;
            },
        );
        action
    }

    pub fn show(
        &mut self,
        feature: Feature,
        ui: &mut Ui,
        document: &Document,
        config: &Config,
    ) -> Option<Command> {
        match feature {
            Feature::Activity => return self.button_rail(ui, document, config),
            Feature::Explorer => {
                return self.explorer.get_or_insert_with(Default::default).show(
                    ui,
                    document,
                    config.interface.show_file_icons,
                    config.interface.file_icon_size,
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
                let width = ui.available_width();
                let limit = (width / 7.5).max(10.0) as usize;
                let label = if text.chars().count() > limit {
                    let start = text
                        .char_indices()
                        .rev()
                        .nth(limit.saturating_sub(4))
                        .map_or(0, |(i, _)| i);
                    format!("… {}", &text[start..])
                } else {
                    text
                };
                ui.add(
                    egui::Label::new(
                        egui::RichText::new(label).color(config.palette().on_surface_variant),
                    )
                    .truncate(),
                )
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
                        None => {}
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
                egui::ScrollArea::horizontal()
                    .id_salt("panel buttons")
                    .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                    .show(ui, |ui| {
                        ui.horizontal(|ui| {
                            for (index, id) in config.buttons.panel.iter().enumerate() {
                                let Some(button) = visible_button(config, id) else {
                                    continue;
                                };
                                let Some(command) = &button.command else {
                                    continue;
                                };
                                let selected = self.is_active(command, document, config);
                                let label = egui::RichText::new(&button.label)
                                    .color(button.color.unwrap_or(config.palette().on_surface));
                                let response = ui.selectable_label(selected, label);
                                if response.clicked() {
                                    action = Some(
                                        if selected
                                            && matches!(
                                                command,
                                                Command::Panel(
                                                    PanelView::Problems | PanelView::Output
                                                )
                                            )
                                        {
                                            Command::Panel(PanelView::Hide)
                                        } else {
                                            command.clone()
                                        },
                                    );
                                }
                                if let Some(command) =
                                    button_menu(&response, config, ButtonGroup::Panel, index)
                                {
                                    action = Some(command);
                                }
                            }
                        });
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
                    let contents = |ui: &mut Ui| {
                        for (message, is_error) in output.iter() {
                            let color = if *is_error {
                                ui.visuals().error_fg_color
                            } else {
                                ui.visuals().text_color()
                            };
                            ui.add(
                                egui::Label::new(
                                    egui::RichText::new(message).color(color).monospace(),
                                )
                                .wrap(),
                            );
                        }
                    };
                    if config.layout.is_some() {
                        egui::ScrollArea::vertical()
                            .max_height(ui.available_height())
                            .stick_to_bottom(true)
                            .show(ui, contents);
                    } else {
                        contents(ui);
                    }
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
            Feature::Minimap => {
                let palette = config.palette();
                let colors = if config.workspace.minimap_syntax_colors
                    && config.interface.highlight_syntax(document.text.len())
                {
                    let state = self.minimap.get_or_insert_with(Default::default);
                    state.colors(ui.ctx(), document, palette)
                } else {
                    self.minimap = None;
                    None
                };
                return minimap(ui, document, colors, palette);
            }
            Feature::Completion => {}
        }
        None
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum UiIcon {
    Focus,
    Save,
    Keyboard,
    Menu,
    Minus,
    Split,
    Left,
    Wrap,
    Copy,
    Close,
    Alert,
    Add,
    More,
    Folder,
    FolderOpen,
    Right,
    Down,
    Outline,
    Branch,
    Clock,
    Search,
    Settings,
    QuickFile,
    FileSearch,
    TerminalPrompt,
}

fn icon_menu_button(ui: &mut Ui, icon: UiIcon, label: &str, menu: impl FnOnce(&mut Ui)) {
    let response = egui::menu::menu_custom_button(
        ui,
        egui::Button::new("").min_size(egui::vec2(23.0, 20.0)),
        menu,
    )
    .response;
    response.widget_info(|| {
        egui::WidgetInfo::labeled(egui::WidgetType::Button, ui.is_enabled(), label)
    });
    let rect = egui::Rect::from_center_size(response.rect.center(), egui::Vec2::splat(15.0));
    draw_icon(
        ui.painter(),
        rect,
        icon,
        ui.style().interact(&response).fg_stroke.color,
    );
    response.on_hover_text(label);
}

pub(crate) fn draw_icon(
    painter: &egui::Painter,
    rect: egui::Rect,
    icon: UiIcon,
    color: egui::Color32,
) {
    let point = |x, y| {
        egui::pos2(
            rect.left() + rect.width() * x,
            rect.top() + rect.height() * y,
        )
    };
    let stroke = egui::Stroke::new(1.45_f32, color);
    let path = |points: &[(f32, f32)]| {
        painter.add(egui::Shape::line(
            points.iter().map(|&(x, y)| point(x, y)).collect(),
            stroke,
        ));
    };
    let circle = |x, y, radius| {
        painter.circle_stroke(point(x, y), rect.width() * radius, stroke);
    };
    match icon {
        UiIcon::Keyboard => {
            painter.rect_stroke(
                egui::Rect::from_min_max(point(0.04, 0.17), point(0.96, 0.83)),
                2.5,
                stroke,
                egui::StrokeKind::Inside,
            );
            for y in [0.36, 0.51] {
                for x in [0.22, 0.36, 0.50, 0.64, 0.78] {
                    painter.circle_filled(point(x, y), rect.width() * 0.039, color);
                }
            }
            path(&[(0.31, 0.67), (0.69, 0.67)]);
        }
        UiIcon::Menu => {
            for y in [0.23, 0.5, 0.77] {
                path(&[(0.14, y), (0.86, y)]);
            }
        }
        UiIcon::Minus => path(&[(0.2, 0.5), (0.8, 0.5)]),
        UiIcon::Split => {
            painter.rect_stroke(rect.shrink(2.0), 2.0, stroke, egui::StrokeKind::Inside);
            path(&[(0.5, 0.15), (0.5, 0.85)]);
        }
        UiIcon::Left => path(&[(0.65, 0.21), (0.34, 0.5), (0.65, 0.79)]),
        UiIcon::Wrap => {
            path(&[(0.1, 0.24), (0.88, 0.24)]);
            path(&[
                (0.1, 0.5),
                (0.75, 0.5),
                (0.85, 0.6),
                (0.85, 0.7),
                (0.75, 0.8),
                (0.48, 0.8),
            ]);
            path(&[(0.59, 0.69), (0.48, 0.8), (0.59, 0.91)]);
        }
        UiIcon::Copy => {
            painter.rect_stroke(
                egui::Rect::from_min_max(point(0.32, 0.32), point(0.86, 0.86)),
                2.0,
                stroke,
                egui::StrokeKind::Inside,
            );
            path(&[(0.16, 0.65), (0.16, 0.14), (0.65, 0.14)]);
        }
        UiIcon::Close => {
            path(&[(0.23, 0.23), (0.77, 0.77)]);
            path(&[(0.23, 0.77), (0.77, 0.23)]);
        }
        UiIcon::Alert => {
            circle(0.5, 0.5, 0.38);
            path(&[(0.5, 0.29), (0.5, 0.53)]);
            painter.circle_filled(point(0.5, 0.69), 1.0, color);
        }
        UiIcon::Focus => {
            for (x, y) in [(0.12, 0.12), (0.88, 0.12), (0.12, 0.88), (0.88, 0.88)] {
                path(&[(x, 0.5 * y + 0.25), (x, y), (0.5 * x + 0.25, y)]);
            }
        }
        UiIcon::Save => {
            path(&[
                (0.14, 0.12),
                (0.68, 0.12),
                (0.86, 0.30),
                (0.86, 0.88),
                (0.14, 0.88),
                (0.14, 0.12),
            ]);
            path(&[(0.32, 0.12), (0.32, 0.39), (0.66, 0.39), (0.66, 0.12)]);
            path(&[(0.31, 0.88), (0.31, 0.59), (0.69, 0.59), (0.69, 0.88)]);
        }
        UiIcon::Add => {
            path(&[(0.20, 0.50), (0.80, 0.50)]);
            path(&[(0.50, 0.20), (0.50, 0.80)]);
        }
        UiIcon::More => {
            for x in [0.20, 0.50, 0.80] {
                painter.circle_filled(point(x, 0.50), 1.25, color);
            }
        }
        UiIcon::Folder | UiIcon::FolderOpen => {
            path(&[
                (0.10, 0.82),
                (0.10, 0.30),
                (0.39, 0.30),
                (0.50, 0.42),
                (0.88, 0.42),
                (0.88, 0.82),
                (0.10, 0.82),
            ]);
            if matches!(icon, UiIcon::FolderOpen) {
                path(&[(0.10, 0.82), (0.24, 0.57), (0.98, 0.57), (0.88, 0.82)]);
            }
        }
        UiIcon::Right => path(&[(0.35, 0.21), (0.66, 0.50), (0.35, 0.79)]),
        UiIcon::Down => path(&[(0.21, 0.35), (0.50, 0.66), (0.79, 0.35)]),
        UiIcon::Outline => {
            for y in [0.26, 0.50, 0.74] {
                path(&[(0.22, y), (0.28, y)]);
                path(&[(0.42, y), (0.80, y)]);
            }
        }
        UiIcon::Branch => {
            circle(0.28, 0.23, 0.10);
            circle(0.28, 0.78, 0.10);
            circle(0.75, 0.26, 0.10);
            path(&[(0.28, 0.34), (0.28, 0.67)]);
            path(&[(0.75, 0.37), (0.69, 0.49), (0.54, 0.55), (0.29, 0.55)]);
        }
        UiIcon::Clock => {
            circle(0.50, 0.50, 0.34);
            path(&[(0.50, 0.28), (0.50, 0.51), (0.66, 0.60)]);
        }
        UiIcon::Search => {
            circle(0.44, 0.43, 0.25);
            path(&[(0.63, 0.62), (0.85, 0.84)]);
        }
        UiIcon::FileSearch => {
            path(&[
                (0.40, 0.84),
                (0.17, 0.84),
                (0.17, 0.11),
                (0.58, 0.11),
                (0.78, 0.31),
                (0.78, 0.38),
            ]);
            circle(0.58, 0.59, 0.18);
            path(&[(0.72, 0.73), (0.89, 0.90)]);
        }
        UiIcon::QuickFile => {
            path(&[
                (0.20, 0.12),
                (0.59, 0.12),
                (0.78, 0.33),
                (0.78, 0.86),
                (0.20, 0.86),
                (0.20, 0.12),
            ]);
            path(&[(0.59, 0.12), (0.59, 0.34), (0.78, 0.34)]);
            path(&[(0.33, 0.56), (0.65, 0.56)]);
            path(&[(0.33, 0.72), (0.55, 0.72)]);
        }
        UiIcon::TerminalPrompt => {
            path(&[(0.20, 0.27), (0.41, 0.50), (0.20, 0.72)]);
            path(&[(0.51, 0.74), (0.83, 0.74)]);
        }
        UiIcon::Settings => {
            circle(0.50, 0.50, 0.13);
            let cog: Vec<_> = (0..=24)
                .map(|i| {
                    let angle = std::f32::consts::TAU * i as f32 / 24.0;
                    let radius = if i % 4 < 2 { 0.41 } else { 0.31 };
                    (0.50 + radius * angle.cos(), 0.50 + radius * angle.sin())
                })
                .collect();
            path(&cog);
        }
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

const QUICK_FILES_LIMIT: usize = 12_000;
const QUICK_SCAN_LIMIT: usize = 36_000;
const QUICK_RESULTS_LIMIT: usize = 50;

struct QuickFile {
    path: PathBuf,
    display: String,
    search: String,
    name_start: usize,
}

struct QuickIndex {
    root: PathBuf,
    files: Vec<QuickFile>,
    limited: bool,
}

fn index_files(
    start: PathBuf,
    search_parent: bool,
    cancel: &Cancellation,
) -> Result<QuickIndex, String> {
    let root = if search_parent {
        start
            .ancestors()
            .find(|ancestor| ancestor.join(".git").exists())
            .map_or_else(|| start.clone(), Path::to_path_buf)
    } else {
        start
    };
    let mut result = QuickIndex {
        root: root.clone(),
        files: Vec::new(),
        limited: false,
    };
    let mut dirs = vec![(root.clone(), 0)];
    let mut visited = 0;
    while let Some((dir, depth)) = dirs.pop() {
        if cancel.stopped() {
            break;
        }
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(error) if dir == root => return Err(format!("{}: {error}", dir.display())),
            Err(_) => continue,
        };
        for entry in entries {
            if cancel.stopped() {
                return Ok(result);
            }
            visited += 1;
            if visited > QUICK_SCAN_LIMIT || result.files.len() >= QUICK_FILES_LIMIT {
                result.limited = true;
                return Ok(result);
            }
            let Ok(entry) = entry else {
                continue;
            };
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name.starts_with('.') {
                continue;
            }
            let Ok(kind) = entry.file_type() else {
                continue;
            };
            let path = entry.path();
            if kind.is_dir() {
                if !matches!(
                    name.as_ref(),
                    "target" | "node_modules" | "dist" | "build" | "vendor" | "__pycache__"
                ) {
                    if depth < 24 {
                        dirs.push((path, depth + 1));
                    } else {
                        result.limited = true;
                    }
                }
            } else if kind.is_file() {
                let display = path
                    .strip_prefix(&root)
                    .unwrap_or(&path)
                    .to_string_lossy()
                    .replace('\\', "/");
                let search = display.to_lowercase();
                let name_start = search.rfind('/').map_or(0, |index| index + 1);
                result.files.push(QuickFile {
                    path,
                    display,
                    search,
                    name_start,
                });
            }
        }
    }
    Ok(result)
}

fn quick_score(label: &str, name_start: usize, query: &str) -> Option<usize> {
    let name = &label[name_start..];
    if name == query {
        return Some(0);
    }
    if name.starts_with(query) {
        return Some(100 + name.len().min(99));
    }
    if let Some(position) = name.find(query) {
        return Some(200 + position.min(99));
    }
    if let Some(position) = label.find(query) {
        return Some(300 + position.min(99));
    }
    let mut positions = label.char_indices();
    let mut first = None;
    let mut last = 0;
    for ch in query.chars() {
        let (position, _) = positions.find(|&(_, candidate)| candidate == ch)?;
        first.get_or_insert(position);
        last = position;
    }
    Some(400 + (last - first.unwrap_or(0)))
}

struct Quick {
    files: bool,
    query: String,
    selected: usize,
    focus: bool,
    indexing: Option<Job<QuickIndex>>,
    index: Option<Result<QuickIndex, String>>,
    matches: Vec<usize>,
    last_query: Option<String>,
}

impl Quick {
    fn new(ctx: &egui::Context, root: Option<PathBuf>, files: bool, search_parent: bool) -> Self {
        let mut quick = Self {
            files,
            query: String::new(),
            selected: 0,
            focus: true,
            indexing: None,
            index: None,
            matches: Vec::new(),
            last_query: None,
        };
        if files && let Some(root) = root {
            match Job::start(ctx, move |cancel| index_files(root, search_parent, cancel)) {
                Ok(job) => quick.indexing = Some(job),
                Err(error) => quick.index = Some(Err(error)),
            }
        }
        quick
    }

    fn show(&mut self, ctx: &egui::Context, config: &Config) -> (Option<Command>, bool) {
        if let Some(result) = poll(&mut self.indexing) {
            self.index = Some(result);
            self.last_query = None;
        }
        let mut commands = Vec::new();
        if !self.files {
            commands.extend([
                ("New document", Command::New),
                ("Open file…", Command::OpenDialog),
                ("Save file", Command::Save),
                ("Save all", Command::SaveAll),
                ("Reopen closed tab", Command::Reopen),
                ("Duplicate line", Command::DuplicateLine),
                ("Toggle word wrap", Command::ToggleWrap),
                ("Next tab", Command::NextTab),
                ("Previous tab", Command::PreviousTab),
                ("Toggle terminal", Command::ToggleTerminal),
                ("Edit settings", Command::ConfigEdit),
                ("Reload settings", Command::ConfigReload),
            ]);
            if config.workspace.split {
                commands.extend([
                    ("Split editor right", Command::Split(false)),
                    ("Split editor down", Command::Split(true)),
                    ("Close editor split", Command::SplitClose),
                ]);
            }
            if config.workspace.quick_open {
                commands.push(("Quick open project files…", Command::QuickOpen));
            }
            if config.workspace.explorer {
                commands.push(("Choose project folder…", Command::OpenFolderDialog));
            }
            if config.interface.enable_search_and_replace {
                commands.push(("Find in file", Command::ToggleSearch));
            }
            if config.workspace.panel_tabs {
                if config.workspace.problems {
                    commands.push(("Show Problems", Command::Panel(PanelView::Problems)));
                }
                if config.workspace.output {
                    commands.push(("Show Output", Command::Panel(PanelView::Output)));
                }
                commands.push(("Hide bottom panel", Command::Panel(PanelView::Hide)));
            }
        }
        let title = if self.files {
            "Quick Open"
        } else {
            "Command Palette"
        };
        let response = egui::Modal::new(egui::Id::new("workspace quick input")).show(ctx, |ui| {
            let width = (ctx.screen_rect().width() - 52.0).clamp(180.0, 620.0);
            ui.set_width(width);
            ui.strong(title);
            if let Some(Ok(index)) = &self.index {
                let path = index.root.display().to_string();
                ui.add(egui::Label::new(egui::RichText::new(&path).small()).truncate())
                    .on_hover_text(path);
            }
            let (up, down, enter) = ui.input_mut(|input| {
                (
                    input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowUp),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::ArrowDown),
                    input.consume_key(egui::Modifiers::NONE, egui::Key::Enter),
                )
            });
            let edit = ui.add(
                egui::TextEdit::singleline(&mut self.query)
                    .char_limit(180)
                    .desired_width(width)
                    .hint_text(if self.files {
                        "Type a file name or path…"
                    } else {
                        "Type a command…"
                    }),
            );
            if std::mem::take(&mut self.focus) {
                edit.request_focus();
            }
            let query = self.query.trim().to_lowercase();
            let index = self.index.as_ref().and_then(|index| index.as_ref().ok());
            if !self.files || self.last_query.as_ref() != Some(&query) {
                let mut found = Vec::new();
                if let Some(index) = index {
                    for (i, file) in index.files.iter().enumerate() {
                        let score = if query.is_empty() {
                            Some(file.search.bytes().filter(|&ch| ch == b'/').count())
                        } else {
                            quick_score(&file.search, file.name_start, &query)
                        };
                        if let Some(score) = score {
                            found.push((score, i));
                        }
                    }
                    found.sort_unstable_by(|&(a, i), &(b, j)| {
                        (a, &index.files[i].search).cmp(&(b, &index.files[j].search))
                    });
                } else if !self.files {
                    for (i, (name, _)) in commands.iter().enumerate() {
                        if let Some(score) = if query.is_empty() {
                            Some(i)
                        } else {
                            quick_score(&name.to_lowercase(), 0, &query)
                        } {
                            found.push((score, i));
                        }
                    }
                    found.sort_unstable();
                }
                found.truncate(QUICK_RESULTS_LIMIT);
                self.matches = found.into_iter().map(|(_, i)| i).collect();
                if self.last_query.as_ref() != Some(&query) {
                    self.selected = 0;
                }
                self.last_query = Some(query);
            }
            if self.files && self.index.is_none() {
                if self.indexing.is_some() {
                    ui.spinner();
                    ui.label("Reading project files…");
                } else {
                    ui.label("Choose a project folder or open a file to begin.");
                    if config.workspace.explorer && ui.button("Choose folder…").clicked() {
                        return Some(Command::OpenFolderDialog);
                    }
                    if ui.button("Open file…").clicked() {
                        return Some(Command::OpenDialog);
                    }
                }
                return None;
            }
            if let Some(Err(error)) = &self.index {
                ui.colored_label(ui.visuals().error_fg_color, error);
                return None;
            }
            if self.matches.is_empty() {
                ui.label("No matches");
                return None;
            }
            let last = self.matches.len() - 1;
            self.selected = self.selected.min(last);
            if down {
                self.selected = (self.selected + 1).min(last);
            }
            if up {
                self.selected = self.selected.saturating_sub(1);
            }
            let action = |index_number: usize| {
                if let Some(index) = index {
                    Command::Open(index.files[index_number].path.clone().into_os_string())
                } else {
                    commands[index_number].1.clone()
                }
            };
            if enter {
                return Some(action(self.matches[self.selected]));
            }
            let mut clicked = None;
            egui::ScrollArea::vertical()
                .max_height((ctx.screen_rect().height() * 0.45).max(62.0))
                .auto_shrink([false, true])
                .show(ui, |ui| {
                    for (row, &i) in self.matches.iter().enumerate() {
                        let label = if let Some(index) = index {
                            &index.files[i].display
                        } else {
                            commands[i].0
                        };
                        let response = ui.add(
                            egui::Button::new(label)
                                .selected(self.selected == row)
                                .truncate(),
                        );
                        if self.selected == row && (up || down) {
                            response.scroll_to_me(None);
                        }
                        if response.clicked() {
                            clicked = Some(action(i));
                        }
                    }
                });
            if index.is_some_and(|index| index.limited) {
                ui.small("Project scan limit reached; showing indexed files only.");
            }
            ui.small("↑ ↓ Select    Enter Open    Esc Close");
            clicked
        });
        let close = response.should_close();
        (response.inner, close)
    }
}

type MiniRows = Vec<Vec<(usize, usize, egui::Color32)>>;

#[derive(Default)]
struct Minimap {
    palette: Option<Palette>,
    analysis: Analysis<MiniRows>,
}

impl Minimap {
    fn colors(
        &mut self,
        ctx: &egui::Context,
        document: &Document,
        palette: Palette,
    ) -> Option<&MiniRows> {
        if self.palette != Some(palette) {
            self.palette = Some(palette);
            self.analysis = Analysis::default();
        }
        let path = document.path.clone();
        self.analysis
            .refresh(ctx, document, true, move |text, cancel| {
                crate::editor::minimap_colors(path.as_deref(), text, palette, || cancel.stopped())
            });
        self.analysis.result.as_ref()?.as_ref().ok()
    }
}

fn minimap(
    ui: &mut Ui,
    document: &Document,
    colors: Option<&MiniRows>,
    palette: Palette,
) -> Option<Command> {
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
    let step = (rect.height() / samples as f32).min(3.0);
    let cell = (rect.width() / 80.0).min(1.8);
    let ink = palette.surface.lerp_to_gamma(palette.on_surface, 0.60);
    let cursor = (document.position().0 - 1) * samples / rows;
    painter.rect_filled(
        egui::Rect::from_min_size(
            egui::pos2(rect.left(), rect.top() + cursor as f32 * step),
            egui::vec2(rect.width(), step.max(2.0)),
        ),
        0.0,
        palette.primary_container,
    );
    for sample in 0..samples {
        let y = rect.top() + (sample as f32 + 0.5) * step;
        let row = sample * rows / samples;
        let draw = |start: usize, end: usize, ink| {
            painter.hline(
                (rect.left() + start as f32 * cell)..=(rect.left() + end as f32 * cell),
                y,
                egui::Stroke::new(step.min(1.6), ink),
            );
        };
        if let Some(spans) = colors.and_then(|rows| rows.get(row)) {
            for &(start, end, color) in spans {
                draw(start, end, color);
            }
        } else {
            let mut start = None;
            for (column, ch) in document
                .line_text(row)
                .chars()
                .take(80)
                .chain([' '])
                .enumerate()
            {
                if !ch.is_whitespace() {
                    start.get_or_insert(column);
                } else if let Some(start) = start.take() {
                    draw(start, column, ink);
                }
            }
        }
    }
    if (response.clicked() || response.dragged())
        && let Some(position) = response.interact_pointer_pos()
    {
        let fraction = ((position.y - rect.top()) / (step * samples as f32)).clamp(0.0, 1.0);
        return Some(Command::Goto {
            line: ((fraction * rows as f32) as usize).min(rows - 1) + 1,
            column: 1,
        });
    }
    None
}

fn activity_feature(view: ActivityView) -> Feature {
    match view {
        ActivityView::Explorer => Feature::Explorer,
        ActivityView::Outline => Feature::Outline,
        ActivityView::SourceControl => Feature::SourceControl,
        ActivityView::Timeline => Feature::Timeline,
    }
}

pub(crate) fn visible_button<'a>(config: &'a Config, id: &str) -> Option<&'a Button> {
    let button = config.buttons.actions.get(id)?;
    let enabled = |feature| config.workspace.enabled(feature) && Workspace::placed(config, feature);
    let supported = match button.command.as_ref() {
        Some(Command::Activity(view)) => {
            enabled(Feature::Activity) && enabled(activity_feature(*view))
        }
        Some(Command::ToggleSearch) => config.interface.enable_search_and_replace,
        Some(Command::OpenFolderDialog) => enabled(Feature::Explorer),
        Some(Command::Panel(PanelView::Problems)) => {
            enabled(Feature::PanelTabs) && enabled(Feature::Problems)
        }
        Some(Command::Panel(PanelView::Output)) => {
            enabled(Feature::PanelTabs) && enabled(Feature::Output)
        }
        Some(Command::OpenPalette) => config.workspace.command_palette,
        Some(Command::QuickOpen) => config.workspace.quick_open,
        Some(Command::Format) => config.editor.formatter.is_some(),
        Some(Command::Split(_) | Command::SplitClose | Command::SplitNext) => {
            enabled(Feature::Split)
        }
        _ => true,
    };
    (supported && !button.hidden).then_some(button)
}

impl Button {
    pub fn paint(&self, painter: &egui::Painter, rect: egui::Rect, ink: egui::Color32) {
        let color = self.color.unwrap_or(ink);
        if let Some(glyph) = &self.glyph {
            painter.with_clip_rect(rect).text(
                rect.center(),
                egui::Align2::CENTER_CENTER,
                glyph,
                egui::FontId::proportional(rect.width() * 0.85),
                color,
            );
        } else {
            draw_icon(painter, rect, self.icon, color);
        }
    }

    pub fn tooltip(&self) -> &str {
        self.tooltip.as_deref().unwrap_or(&self.label)
    }
}

pub(crate) fn button_menu(
    response: &egui::Response,
    config: &Config,
    group: ButtonGroup,
    index: usize,
) -> Option<Command> {
    let mut result = None;
    response.context_menu(|ui| {
        let names = config.buttons.group(group);
        let mut save = |ui: &mut Ui, names| {
            result = Some(Command::ArrangeButtons(group, names));
            ui.close_menu();
        };
        let horizontal = matches!(group, ButtonGroup::Tabs | ButtonGroup::Panel);
        if let Some(id) = names.get(index) {
            if let Some(button) = config.buttons.actions.get(id) {
                ui.strong(&button.label);
                ui.separator();
            }
            for (step, label) in [
                (-1, if horizontal { "Move left" } else { "Move up" }),
                (
                    1,
                    if horizontal {
                        "Move right"
                    } else {
                        "Move down"
                    },
                ),
            ] {
                let target = std::iter::successors(index.checked_add_signed(step), |i| {
                    i.checked_add_signed(step)
                })
                .take_while(|&i| i < names.len())
                .find(|&i| names[i] == "separator" || visible_button(config, &names[i]).is_some());
                if ui
                    .add_enabled(target.is_some(), egui::Button::new(label))
                    .clicked()
                    && let Some(target) = target
                {
                    let mut order = names.to_vec();
                    order.swap(index, target);
                    save(ui, order);
                }
            }
            if ui.button("Hide button").clicked() {
                let mut order = names.to_vec();
                order.remove(index);
                save(ui, order);
            }
            ui.separator();
        }
        let targets: &[ButtonGroup] = if matches!(group, ButtonGroup::Sidebar | ButtonGroup::Footer)
        {
            &[
                ButtonGroup::Sidebar,
                ButtonGroup::Footer,
                ButtonGroup::Start,
                ButtonGroup::Tabs,
                ButtonGroup::Panel,
                ButtonGroup::Menu,
            ]
        } else {
            std::slice::from_ref(&group)
        };
        for &target in targets {
            if target == ButtonGroup::Panel && !config.workspace.panel_tabs {
                continue;
            }
            let title = match target {
                ButtonGroup::Sidebar => "Sidebar",
                ButtonGroup::Footer => "Bottom of sidebar",
                ButtonGroup::Start => "Start screen",
                ButtonGroup::Tabs => "Tab bar",
                ButtonGroup::Panel => "Panel bar",
                ButtonGroup::Menu => "Main menu",
            };
            ui.menu_button(title, |ui| {
                let names = config.buttons.group(target);
                ui.set_min_width(168.0);
                egui::ScrollArea::vertical()
                    .max_height((ui.ctx().screen_rect().height() - 110.0).clamp(120.0, 430.0))
                    .id_salt(target.key())
                    .show(ui, |ui| {
                        for id in config.buttons.actions.keys() {
                            if !target.accepts(id) {
                                continue;
                            }
                            let Some(button) = visible_button(config, id) else {
                                continue;
                            };
                            let mut checked = names.contains(id);
                            if ui.checkbox(&mut checked, &button.label).changed() {
                                let mut order = names.to_vec();
                                if checked {
                                    order.push(id.clone());
                                } else {
                                    order.retain(|name| name != id);
                                }
                                result = Some(Command::ArrangeButtons(target, order));
                                ui.close_menu();
                            }
                        }
                    });
                ui.separator();
                if ui.button("Reset this group").clicked() {
                    result = Some(Command::ArrangeButtons(
                        target,
                        crate::config::Buttons::default().group(target).to_vec(),
                    ));
                    ui.close_menu();
                }
            });
        }
        ui.separator();
        if ui.button("Edit config.toml…").clicked() {
            result = Some(Command::ConfigEdit);
            ui.close_menu();
        }
    });
    result
}

impl Workspace {
    fn is_active(&self, command: &Command, doc: &Document, config: &Config) -> bool {
        use crate::command::ViewOption;
        match command {
            Command::Activity(view) => self.visible(activity_feature(*view), config),
            Command::Panel(PanelView::Problems) => self.visible(Feature::Problems, config),
            Command::Panel(PanelView::Output) => self.visible(Feature::Output, config),
            Command::ToggleTerminal | Command::Panel(PanelView::Terminal) => self.terminal_open,
            Command::Save => doc.dirty(),
            Command::ToggleWrap => doc.wrap_lines.unwrap_or(config.editor.wrap_lines),
            Command::View(view) => match view {
                ViewOption::Tabs => config.interface.show_tabs,
                ViewOption::Numbers => config.interface.show_line_numbers,
                ViewOption::Status => config.interface.show_status_bar,
                ViewOption::Highlight => config.interface.highlight_current_line,
                ViewOption::Animations => config.animations.enabled,
                ViewOption::Minimap => config.workspace.minimap,
                _ => false,
            },
            _ => false,
        }
    }

    fn main_menu(&mut self, ui: &mut Ui, doc: &Document, config: &Config) -> Option<Command> {
        use crate::command::ViewOption;
        let mut action = None;
        ui.set_width(264.0);
        egui::ScrollArea::vertical()
            .max_height((ui.ctx().screen_rect().height() - 90.0).max(140.0))
            .show(ui, |ui| {
                for id in &config.buttons.menu {
                    match id.as_str() {
                        "separator" => {
                            ui.separator();
                        }
                        "goto" => {
                            let input = ui.add(
                                egui::TextEdit::singleline(&mut self.goto_input)
                                    .desired_width(ui.available_width() - 10.0)
                                    .hint_text("Go to line or line:column"),
                            );
                            if input.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) {
                                let args = ["goto".into(), self.goto_input.trim().into()];
                                if let Ok(command) = Command::parse(&args, Path::new("")) {
                                    action = Some(command);
                                    self.goto_input.clear();
                                } else {
                                    input.request_focus();
                                }
                            }
                        }
                        "text_size" => {
                            ui.horizontal(|ui| {
                                ui.label("Text size");
                                if ui.button("−").clicked() {
                                    action = Some(Command::View(ViewOption::Smaller));
                                }
                                ui.label(format!("{} pt", config.editor.font_size));
                                if ui.button("+").clicked() {
                                    action = Some(Command::View(ViewOption::Larger));
                                }
                            });
                        }
                        _ => {
                            let Some(button) = visible_button(config, id) else {
                                continue;
                            };
                            let Some(command) = &button.command else {
                                continue;
                            };
                            let palette = config.palette();
                            let selected = self.is_active(command, doc, config);
                            let text = egui::RichText::new(format!("    {}", button.label))
                                .color(button.color.unwrap_or(palette.on_surface));
                            let mut item = egui::Button::new(text)
                                .frame(false)
                                .min_size(egui::vec2(ui.available_width(), 23.0))
                                .truncate();
                            if let Some(key) = button.shortcut {
                                item = item.shortcut_text(ui.ctx().format_shortcut(&key));
                            }
                            let response = ui.add(item);
                            if selected {
                                ui.painter().circle_filled(
                                    response.rect.left_center() + egui::vec2(8.0, 0.0),
                                    2.8,
                                    palette.primary,
                                );
                            }
                            if response.clicked() {
                                action = Some(command.clone());
                            }
                        }
                    }
                }
            });
        if action.is_some() && !matches!(action, Some(Command::View(_) | Command::ToggleWrap)) {
            ui.memory_mut(|mem| mem.close_popup());
        }
        action
    }

    fn button_rail(&mut self, ui: &mut Ui, doc: &Document, config: &Config) -> Option<Command> {
        let buttons = &config.buttons;
        let horizontal = ui.layout().is_horizontal();
        let mut action = None;
        let mut draw = |ui: &mut Ui| {
            ui.spacing_mut().item_spacing = egui::Vec2::splat(buttons.spacing);
            let available = ui.available_height();
            let size = buttons.size;
            let extent = |id: &str| {
                if id == "separator" {
                    9.0 + buttons.spacing
                } else if visible_button(config, id).is_some() {
                    size + buttons.spacing
                } else {
                    0.0
                }
            };
            let needed: f32 = buttons
                .sidebar
                .iter()
                .chain(&buttons.footer)
                .map(|id| extent(id))
                .sum();
            for group in [ButtonGroup::Sidebar, ButtonGroup::Footer] {
                if group == ButtonGroup::Footer && !horizontal && available > needed {
                    ui.add_space(available - needed);
                }
                for (index, id) in buttons.group(group).iter().enumerate() {
                    if id == "separator" {
                        ui.separator();
                        continue;
                    }
                    let Some(button) = visible_button(config, id) else {
                        continue;
                    };
                    let active = button
                        .command
                        .as_ref()
                        .is_some_and(|cmd| self.is_active(cmd, doc, config));
                    let width = if buttons.show_labels {
                        (size + 142.0).min(ui.available_width())
                    } else {
                        size
                    };
                    let (rect, response) =
                        ui.allocate_exact_size(egui::vec2(width, size), egui::Sense::click());
                    response.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::Button,
                            ui.is_enabled(),
                            active,
                            &button.label,
                        )
                    });
                    let palette = config.palette();
                    let hover = ui.ctx().animate_bool_with_time(
                        response.id.with("hover"),
                        response.hovered() || response.has_focus(),
                        ui.style().animation_time,
                    );
                    if active || hover > 0.0 {
                        let fill = if active {
                            palette.primary_container
                        } else {
                            ui.visuals()
                                .widgets
                                .hovered
                                .weak_bg_fill
                                .gamma_multiply(hover)
                        };
                        ui.painter()
                            .rect_filled(rect.shrink(1.0), buttons.rounding, fill);
                    }
                    let ink = if active {
                        palette.primary
                    } else {
                        palette
                            .on_surface_variant
                            .lerp_to_gamma(palette.on_surface, hover)
                    };
                    let center = rect.left_center() + egui::vec2(size * 0.5, 0.0);
                    button.paint(
                        ui.painter(),
                        egui::Rect::from_center_size(center, egui::Vec2::splat(buttons.icon_size)),
                        ink,
                    );
                    if buttons.show_labels {
                        ui.painter_at(rect).text(
                            rect.left_center() + egui::vec2(size + 3.0, 0.0),
                            egui::Align2::LEFT_CENTER,
                            &button.label,
                            egui::FontId::proportional(13.0),
                            ink,
                        );
                    }
                    if let Some(cmd) = &button.command {
                        if response.clicked() {
                            if active && matches!(cmd, Command::Activity(_)) {
                                self.side_hidden = true;
                                ui.ctx().request_repaint();
                            } else {
                                action = Some(cmd.clone());
                            }
                        }
                    } else {
                        let popup = response.id.with("menu");
                        if response.clicked() {
                            ui.memory_mut(|mem| mem.toggle_popup(popup));
                        }
                        if let Some(Some(cmd)) = egui::popup::popup_below_widget(
                            ui,
                            popup,
                            &response,
                            egui::popup::PopupCloseBehavior::CloseOnClickOutside,
                            |ui| self.main_menu(ui, doc, config),
                        ) {
                            action = Some(cmd);
                        }
                    }
                    if let Some(cmd) = button_menu(&response, config, group, index) {
                        action = Some(cmd);
                    }
                    response
                        .on_hover_cursor(egui::CursorIcon::PointingHand)
                        .on_hover_ui(|ui| {
                            ui.label(button.tooltip());
                            if let Some(key) = button.shortcut {
                                ui.weak(ui.ctx().format_shortcut(&key));
                            }
                        });
                }
            }
        };
        if horizontal {
            draw(ui);
        } else {
            egui::ScrollArea::vertical()
                .auto_shrink([false, false])
                .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
                .id_salt("activity buttons")
                .show(ui, draw);
        }
        action
    }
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
    fn session_restores_tabs_panes_and_expanded_folders_from_current_disk_state() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        let dir = root.join("Проект/src");
        fs::create_dir_all(&dir).unwrap();
        let settings = root.join("config.toml");
        fs::write(&settings, "[editor]\nrecover_unsaved_documents=false\n[workspace]\nactivity=true\nexplorer=true\noutline=true\npanel_tabs=true\noutput=true").unwrap();
        let first = dir.join("один");
        let removed = dir.join("removed");
        let last = dir.join("two");
        for path in [&first, &removed, &last] {
            fs::write(path, "abcdef").unwrap();
        }
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, root.join("editor"), settings.clone());
        for action in [
            ExplorerAction::Root(root.join("Проект").into()),
            ExplorerAction::Expand(dir.clone().into()),
        ] {
            app.execute(&ctx, Command::Explorer(action)).unwrap();
            until(|| {
                app.poll_workspace(&ctx);
                app.workspace.explorer.as_ref().unwrap().directory.is_none()
            });
        }
        app.workspace.side = Some(Feature::Outline);
        app.workspace.bottom = Some(Feature::Output);
        app.workspace.bottom_hidden = false;
        app.documents.open(&first).unwrap();
        app.documents.current_mut().cursor = 3;
        app.execute(&ctx, Command::Split(true)).unwrap();
        app.documents.open(&removed).unwrap();
        app.documents.open(&last).unwrap();
        app.documents.current_mut().cursor = 5;
        app.documents.current_mut().wrap_lines = Some(false);
        app.documents.current_mut().text.push_str("private draft");
        app.documents.current_mut().text_changed();
        app.execute(&ctx, Command::SplitNext).unwrap();
        app.save_session().unwrap();
        drop(app);
        assert!(
            !fs::read_to_string(root.join("session.json"))
                .unwrap()
                .contains("private draft")
        );
        fs::remove_file(removed).unwrap();
        fs::write(&last, "я").unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, root.join("restarted"), settings);
        until(|| app.poll_restore(&ctx));
        assert_eq!(app.documents.items.len(), 2);
        assert_eq!(app.documents.current().path.as_ref(), Some(&first));
        assert_eq!(app.documents.current().cursor, 3);
        assert_eq!(app.pane_ids(), [0, 1]);
        app.execute(&ctx, Command::SplitNext).unwrap();
        assert_eq!(app.documents.current().path.as_ref(), Some(&last));
        assert_eq!(app.documents.current().text, "я");
        assert_eq!(app.documents.current().cursor, 1);
        assert_eq!(app.documents.current().wrap_lines, Some(false));
        assert_eq!(app.workspace.side, Some(Feature::Outline));
        assert_eq!(app.workspace.bottom, Some(Feature::Output));
        assert!(!app.workspace.bottom_hidden);
        let tree = app.workspace.explorer.unwrap();
        assert!(tree.entries.iter().any(|e| e.path == dir && e.expanded));
        assert_eq!(tree.entries.len(), 3);
    }

    #[test]
    fn damaged_session_does_not_block_explicit_open_and_can_be_disabled() {
        let temp = tempfile::tempdir().unwrap();
        let settings = temp.path().join("config.toml");
        let cache = temp.path().join("session.json");
        fs::write(&settings, "[editor]\nrecover_unsaved_documents=false").unwrap();
        fs::write(&cache, "{").unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, temp.path().join("editor"), settings.clone());
        app.queue_open(&ctx, settings.clone(), None, None).unwrap();
        until(|| app.poll_restore(&ctx));
        until(|| {
            app.poll_open_files(&ctx);
            app.opening.is_none()
        });
        assert_eq!(
            app.documents.current().path,
            Some(settings.canonicalize().unwrap())
        );
        app.config.editor.restore_session = false;
        app.save_session().unwrap();
        assert!(!cache.exists());
    }

    #[test]
    fn explorer_creates_and_renames_without_overwriting_or_losing_live_edits() {
        let temp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(temp.path()).unwrap();
        let root = base.join("project");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("existing.txt"), "keep").unwrap();
        let settings = base.join("config.toml");
        fs::write(
            &settings,
            "[editor]\nrecover_unsaved_documents = false\n[workspace]\nexplorer = true",
        )
        .unwrap();
        let ctx = egui::Context::default();
        let mut app = Synth::new(&ctx, base.join("synth-test"), settings);
        let run = |app: &mut Synth, action| app.execute(&ctx, Command::Explorer(action));
        run(
            &mut app,
            ExplorerAction::Root(root.clone().into_os_string()),
        )
        .unwrap();
        until(|| {
            app.poll_workspace(&ctx);
            app.workspace
                .explorer
                .as_ref()
                .is_some_and(|explorer| explorer.directory.is_none())
        });
        let finish = |app: &mut Synth| {
            until(|| {
                app.poll_workspace(&ctx);
                app.poll_open_files(&ctx);
                app.opening.is_none()
                    && app.workspace.explorer.as_ref().is_some_and(|explorer| {
                        explorer.mutation.is_none() && explorer.directory.is_none()
                    })
            })
        };
        assert!(
            run(
                &mut app,
                ExplorerAction::CreateFile("../outside.txt".into())
            )
            .is_err()
        );
        assert!(!base.join("outside.txt").exists());
        run(&mut app, ExplorerAction::CreateFile("existing.txt".into())).unwrap();
        finish(&mut app);
        assert!(matches!(app.notice, Some(Err(_))));
        assert_eq!(
            fs::read_to_string(root.join("existing.txt")).unwrap(),
            "keep"
        );

        run(&mut app, ExplorerAction::PromptFolder(None)).unwrap();
        let modal = |app: &mut Synth, events| {
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| app.confirm(ctx),
            );
        };
        modal(&mut app, vec![]);
        modal(&mut app, vec![egui::Event::Text("Src Files".into())]);
        modal(
            &mut app,
            vec![egui::Event::Key {
                key: egui::Key::Enter,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: egui::Modifiers::NONE,
            }],
        );
        finish(&mut app);
        assert!(root.join("Src Files").is_dir());
        run(
            &mut app,
            ExplorerAction::CreateFile("Src Files/новый текст.txt".into()),
        )
        .unwrap();
        finish(&mut app);
        let file = root.join("Src Files/новый текст.txt");
        assert_eq!(
            app.documents.current().path.as_deref(),
            Some(file.as_path())
        );
        let original_id = app.documents.current().id;
        let document = app.documents.current_mut();
        document.text = "unsaved draft".into();
        document.text_changed();

        run(
            &mut app,
            ExplorerAction::Rename {
                path: "Src Files".into(),
                name: "existing.txt".into(),
            },
        )
        .unwrap();
        finish(&mut app);
        assert!(matches!(app.notice, Some(Err(_))));
        assert!(file.is_file());
        assert_eq!(
            fs::read_to_string(root.join("existing.txt")).unwrap(),
            "keep"
        );
        assert!(
            run(
                &mut app,
                ExplorerAction::Rename {
                    path: "Src Files".into(),
                    name: "../escape".into()
                }
            )
            .is_err()
        );

        run(
            &mut app,
            ExplorerAction::Rename {
                path: "Src Files".into(),
                name: "Renamed".into(),
            },
        )
        .unwrap();
        finish(&mut app);
        let renamed = root.join("Renamed/новый текст.txt");
        assert!(!file.exists());
        assert!(renamed.is_file());
        assert_eq!(app.documents.current().id, original_id);
        assert_eq!(
            app.documents.current().path.as_deref(),
            Some(renamed.as_path())
        );
        assert!(app.documents.current().dirty());
        assert_eq!(app.documents.current().text, "unsaved draft");
        app.execute(&ctx, Command::Save).unwrap();
        assert_eq!(fs::read_to_string(renamed).unwrap(), "unsaved draft");
        let list = run(&mut app, ExplorerAction::List).unwrap();
        assert!(list.contains("Renamed/"));
        assert!(list.contains("  новый текст.txt"));
    }

    #[test]
    fn explorer_context_menu_creates_folders_in_the_expected_location() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        let subfolder = root.join("nested");
        for (row, label, expected) in [
            (None, "New folder…", None),
            (Some("nested"), "New folder here…", Some(&subfolder)),
            (Some("file.txt"), "New folder here…", Some(&subfolder)),
        ] {
            let ctx = egui::Context::default();
            let documents = crate::document::Documents::default();
            let mut explorer = Explorer {
                root: Some(root.into()),
                entries: vec![
                    Entry {
                        path: subfolder.clone(),
                        depth: 0,
                        directory: true,
                        expanded: true,
                    },
                    Entry {
                        path: subfolder.join("file.txt"),
                        depth: 1,
                        directory: false,
                        expanded: false,
                    },
                ],
                ..Default::default()
            };
            let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(850.0, 620.0));
            let mut frame = |events| {
                let mut action = None;
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(screen),
                        events,
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| {
                            action = explorer.show(ui, documents.current(), true, 22.0);
                        });
                    },
                );
                (output.shapes, action)
            };
            let locate = |shapes: &[egui::epaint::ClippedShape], label| {
                shapes
                    .iter()
                    .find_map(|shape| position(&shape.shape, label))
                    .unwrap_or_else(|| panic!("Could not find {label}"))
            };
            let pointer = |pos, pressed, button| egui::Event::PointerButton {
                pos,
                pressed,
                button,
                modifiers: egui::Modifiers::NONE,
            };
            let (shapes, _) = frame(vec![]);
            let place = row.map_or(egui::pos2(45.0, 340.0), |label| locate(&shapes, label));
            let secondary = egui::PointerButton::Secondary;
            frame(vec![
                egui::Event::PointerMoved(place),
                pointer(place, true, secondary),
            ]);
            assert!(frame(vec![pointer(place, false, secondary)]).1.is_none());
            let (shapes, _) = frame(vec![]);
            let menu_item = locate(&shapes, label);
            let primary = egui::PointerButton::Primary;
            frame(vec![
                egui::Event::PointerMoved(menu_item),
                pointer(menu_item, true, primary),
            ]);
            let action = frame(vec![pointer(menu_item, false, primary)]).1;
            assert!(
                matches!(action, Some(Command::Explorer(ExplorerAction::PromptFolder(path))) if path.as_deref() == expected.map(|path| path.as_os_str()))
            );
        }
    }

    #[test]
    fn explorer_drag_respects_config_and_keeps_central_space() {
        let temp = tempfile::tempdir().unwrap();
        let config_path = temp.path().join("config.toml");
        fs::write(
            &config_path,
            "[workspace]\nexplorer = true\nexplorer_width = 250\nexplorer_resizable = true",
        )
        .unwrap();
        let (mut config, _) = Config::load(&config_path).unwrap();
        let ctx = egui::Context::default();
        let screen = egui::Rect::from_min_size(egui::Pos2::ZERO, egui::vec2(850.0, 620.0));
        let documents = crate::document::Documents::default();
        let mut workspace = Workspace::default();
        let mut frame = |config: &Config, events| {
            let mut width = 0.0;
            let _ = ctx.run(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ctx| {
                    workspace.show_default(ctx, &documents, config, true);
                    width = ctx.available_rect().left();
                },
            );
            width
        };
        let start = egui::pos2(250.0, 300.0);
        let end = egui::pos2(410.0, 300.0);
        let button = |pos, pressed| egui::Event::PointerButton {
            pos,
            pressed,
            button: egui::PointerButton::Primary,
            modifiers: egui::Modifiers::NONE,
        };
        assert_eq!(frame(&config, vec![]), start.x);
        frame(
            &config,
            vec![egui::Event::PointerMoved(start), button(start, true)],
        );
        frame(&config, vec![egui::Event::PointerMoved(end)]);
        assert_eq!(frame(&config, vec![button(end, false)]), end.x);
        let sizes = crate::layout::panel_sizes(&ctx, |sizes| sizes.clone());
        let next = egui::Context::default();
        crate::layout::panel_sizes(&next, |saved| *saved = sizes);
        let _ = next.run(
            egui::RawInput {
                screen_rect: Some(screen),
                ..Default::default()
            },
            |ctx| {
                Workspace::default().show_default(ctx, &documents, &config, true);
                assert_eq!(ctx.available_rect().left(), end.x);
            },
        );
        config.workspace.explorer_resizable = false;
        assert_eq!(frame(&config, vec![]), start.x);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn explorer_trash_moves_only_confirmed_test_file_into_isolated_trash() {
        const SANDBOX: &str = "SYNTH_TEST_TRASH_SANDBOX";
        let Some(sandbox) = std::env::var_os(SANDBOX) else {
            let temp = tempfile::tempdir().unwrap();
            let xdg = temp.path().join("xdg");
            fs::create_dir(&xdg).unwrap();
            let status = process::Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "workspace::tests::explorer_trash_moves_only_confirmed_test_file_into_isolated_trash"])
                .env(SANDBOX, temp.path())
                .env("XDG_DATA_HOME", &xdg)
                .status().unwrap();
            assert!(status.success());
            return;
        };
        let sandbox = fs::canonicalize(sandbox).unwrap();
        let root = sandbox.join("project");
        fs::create_dir(&root).unwrap();
        let path = root.join("trash fixture.txt");
        fs::write(&path, "temporary fixture").unwrap();
        let outside = sandbox.join("outside.txt");
        fs::write(&outside, "preserve").unwrap();
        let link = root.join("alias");
        std::os::unix::fs::symlink(&outside, &link).unwrap();
        assert!(trash_target(&outside, &root, false).is_err());
        assert!(trash_target(&root, &root, true).is_err());
        assert!(trash_target(&link, &root, false).is_err());
        let documents = crate::document::Documents::default();
        let ctx = egui::Context::default();
        let mut explorer = Explorer {
            root: Some(root.clone()),
            entries: vec![Entry {
                path: path.clone(),
                depth: 0,
                directory: false,
                expanded: false,
            }],
            ..Default::default()
        };
        let doc = documents.current();
        let trash = || ExplorerAction::ConfirmTrash(path.clone().into_os_string());
        assert!(explorer.execute(&ctx, doc, trash()).is_err());
        explorer
            .execute(
                &ctx,
                doc,
                ExplorerAction::RequestTrash(path.clone().into_os_string()),
            )
            .unwrap();
        assert!(path.exists());
        explorer.execute(&ctx, doc, trash()).unwrap();
        let mut result = None;
        until(|| {
            result = poll(&mut explorer.trashing);
            result.is_some()
        });
        explorer.apply_trash(result.unwrap()).unwrap();
        assert!(explorer.entries.is_empty() && !path.exists());
        assert_eq!(fs::read_to_string(outside).unwrap(), "preserve");
        let xdg = sandbox.join("xdg/Trash");
        let trashed = fs::read_dir(xdg.join("files"))
            .unwrap()
            .next()
            .unwrap()
            .unwrap()
            .path();
        assert_eq!(fs::read_to_string(trashed).unwrap(), "temporary fixture");
        assert_eq!(fs::read_dir(xdg.join("info")).unwrap().count(), 1);
    }

    #[test]
    fn quick_index_stays_within_chosen_root_and_ranks_file_names() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path();
        fs::create_dir(root.join(".git")).unwrap();
        let src = root.join("src");
        fs::create_dir_all(src.join("target")).unwrap();
        fs::write(src.join("main.rs"), "").unwrap();
        fs::write(src.join("target/cache.rs"), "").unwrap();
        fs::write(src.join(".hidden"), "").unwrap();
        fs::write(root.join("README.md"), "").unwrap();
        #[cfg(unix)]
        std::os::unix::fs::symlink(root, src.join("alias")).unwrap();
        let cancel = Cancellation {
            requested: AtomicBool::new(false),
            child: Mutex::new(None),
        };
        let explicit = index_files(src.clone(), false, &cancel).unwrap();
        assert_eq!(explicit.root, src);
        assert_eq!(explicit.files.len(), 1);
        assert_eq!(explicit.files[0].display, "main.rs");
        let project = index_files(src, true, &cancel).unwrap();
        assert_eq!(project.root, root);
        assert_eq!(project.files.len(), 2);
        assert!(
            quick_score("lib/main.rs", 4, "main").unwrap()
                < quick_score("main/lib.rs", 5, "main").unwrap()
        );
        assert!(quick_score("src/über.rs", 4, "ür").is_some());
        assert!(quick_score("src/main.rs", 4, "missing").is_none());
    }

    #[test]
    fn command_palette_dispatches_through_the_typed_command() {
        let settings = tempfile::tempdir().unwrap();
        let path = settings.path().join("config.toml");
        fs::write(
            &path,
            "[editor]\nrecover_unsaved_documents = false\n[workspace]\ncommand_palette = true",
        )
        .unwrap();
        let (config, _) = Config::load(&path).unwrap();
        let ctx = egui::Context::default();
        let mut workspace = Workspace::default();
        let documents = crate::document::Documents::default();
        let document = documents.current();
        assert!(workspace.open_quick(&ctx, &config, document, true).is_err());
        assert!(workspace.open_quick(&ctx, &config, document, false).is_ok());
        let mut frame = |events| {
            let mut action = None;
            let _ = ctx.run(
                egui::RawInput {
                    events,
                    ..Default::default()
                },
                |ctx| {
                    action = workspace.show_quick(ctx, &config);
                },
            );
            action
        };
        frame(Vec::new());
        frame(vec![egui::Event::Text("toggle terminal".into())]);
        let action = frame(vec![egui::Event::Key {
            key: egui::Key::Enter,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: egui::Modifiers::NONE,
        }]);
        assert!(matches!(action, Some(Command::ToggleTerminal)));
        assert!(!workspace.quick_is_open());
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
                    commands = app
                        .workspace
                        .show_default(ctx, &app.documents, &app.config, true);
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
        let expanded = click(&mut app, "src");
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
        until(|| {
            app.poll_open_files(&ctx);
            app.opening.is_none()
        });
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
                        .show_default(ctx, &app.documents, &app.config, true);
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
        assert!(app.terminal_open);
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
        until(|| {
            app.poll_open_files(&ctx);
            app.opening.is_none()
        });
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
        until(|| {
            app.poll_open_files(&ctx);
            app.opening.is_none()
        });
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
