//! The file browser: the filesystem as a list of lists.
//!
//! A sicompass plugin: a program sicompass starts, with the user's rights. It
//! declares the whole disk (`"filesystem": ["/"]` in `plugin.json`, shown at
//! install), and reads and writes it with `std::fs`:
//!
//! - Root is `/`.
//! - Each directory entry is wrapped in `<input>name</input>` so the user can
//!   rename it inline. Directories are `Obj`, files are `Str`.
//! - `plugin.json` declares `markup`, so a name reaches a row through
//!   `tags::escape`: a file called `<b>x.txt` stays a file name. What comes
//!   back goes through [`unescape`], so a rename finds the real file.
//! - Commands: create directory, create file, show/hide properties, show/hide
//!   hidden files, sort alphanumerically or chronologically.
//! - `commit_edit(old, new)` renames, `delete_item` moves to the OS trash
//!   through the app (`desktop::trash`), `copy_item` copies recursively.
//! - Extended search (Ctrl+F) is a breadth-first walk of names on a thread of
//!   its own, up to 100 000 results or 30 seconds. It skips hidden entries
//!   unless they are shown, does not go into `node_modules`, a cache folder
//!   (`CACHEDIR.TAG`), a symlink or another filesystem, and writes nothing.
//!
//! Visual mode is offered in every folder. The app deletes, cuts and pastes files as
//! a file job (`sicompass_sdk::file_job`), on a thread of the runtime's own, so
//! `delete_item`, `undo`, `redo` and `copy_item` are what an app before protocol 1.9
//! calls, and what undoes a delete on an old timeline.
//!
//! A delete is undoable: the item is snapshotted first
//! (`sicompass_sdk::fs_snapshot`) and the snapshot rides in the `ProviderOp`
//! the app keeps on its timeline, so an undo writes it back even after the
//! trash was emptied. Too large to snapshot, it asks the app's
//! `desktop::restore`.
//!
//! Trash mode (the command `trash mode`) shows the system trash instead of the folder,
//! which stays the plugin's path. All of it is in [`trash`]: this file asks
//! `bin.is_open()` first wherever a call could mean a file of the folder.
//!
//! The properties view reads permission bits, owner and group itself (`ls -l`,
//! on Unix). The user's installed applications for "open file with" are the
//! app's (`desktop::applications`, `desktop::open_with`).

mod desktop;
pub mod localize;
mod trash;

use base64::Engine;
use base64::engine::general_purpose::STANDARD as B64;
use desktop::{Desktop, HostDesktop, Stat};
use sicompass_sdk::ffon::FfonElement;
use sicompass_sdk::file_job::{FileDesk, rename_new};
use sicompass_sdk::fs_snapshot;
use sicompass_sdk::placeholders::new_obj_with_i_placeholder;
use sicompass_sdk::plugin::{
    Descriptor, ExtendedSearch, ListItem, Plugin, PollResult, ProviderOp, SearchResult,
    desktop as app_desktop, host,
};
use sicompass_sdk::plugin_abi::{LEAVE_TRASH_COMMAND, REVERT_COMMAND};
use sicompass_sdk::tags;
use sicompass_sdk::timeline::FsSideEffect;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

/// The `ProviderOp` command of an undoable delete.
const OP_DELETE: &str = "delete";

// ---------------------------------------------------------------------------
// Sort mode
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum SortMode {
    #[default]
    Alpha,
    Chrono,
}

// ---------------------------------------------------------------------------
// FilebrowserProvider
// ---------------------------------------------------------------------------

pub struct FilebrowserProvider {
    current_path: PathBuf,
    show_properties: bool,
    /// Toggled by the `show/hide hidden files` command. What counts as hidden
    /// is [`is_hidden`]: a dot prefix everywhere, and on Windows also the
    /// system's hidden attribute.
    show_hidden: bool,
    sort_mode: SortMode,
    /// Undoable deletes since the last drain, each carrying its snapshot.
    /// Create, rename and paste are recorded by the app itself.
    pending_timeline_entries: Vec<ProviderOp>,
    /// Stored between `handle_command("open file with")` and `execute_command`.
    open_with_path: Option<PathBuf>,
    /// The OS trash and the applications, through the app (a fake trash in
    /// the tests), and stat and symlinks from the OS.
    desktop: Box<dyn Desktop>,
    error: Option<String>,
    /// Trash mode.
    bin: trash::Bin,
}

impl FilebrowserProvider {
    pub fn with_desktop(desktop: Box<dyn Desktop>) -> Self {
        FilebrowserProvider {
            current_path: PathBuf::from("/"),
            show_properties: false,
            show_hidden: false,
            sort_mode: SortMode::Alpha,
            pending_timeline_entries: Vec::new(),
            open_with_path: None,
            desktop,
            error: None,
            bin: trash::Bin::default(),
        }
    }

    /// The folder on screen, through any symlinks along its path (see
    /// `sicompass_sdk::fs_links`), while navigation keeps the path the user
    /// took.
    fn dir(&self) -> PathBuf {
        self.desktop.resolve(&self.current_path)
    }

    pub fn take_error(&mut self) -> Option<String> {
        self.error.take().or_else(|| self.bin.take_error())
    }

    /// In trash mode no key may reach a file of the folder it was opened in.
    fn refused_in_trash(&mut self) -> bool {
        if self.bin.is_open() {
            self.error = Some(localize::t("filebrowser-error-in-trash"));
        }
        self.bin.is_open()
    }

    /// The path an undoable delete names, absolute and recorded at the time:
    /// the cursor may have moved since, so it is never rebuilt from the
    /// current directory.
    fn deleted_path(side_effect: &FsSideEffect) -> Option<&Path> {
        match side_effect {
            FsSideEffect::TrashedFile { original_path, .. }
            | FsSideEffect::TrashedDir { original_path, .. } => Some(original_path),
            FsSideEffect::RenameOnly { from, .. } => Some(from),
            FsSideEffect::None => None,
        }
    }

    /// The entry of the folder on screen that `label` means. A row comes back
    /// as it was written, escaped, but the app's cut and undo send a name through
    /// `strip_display` first, and a name such as `<input>y` then reads like a row.
    /// So a name that is there is taken at its word.
    fn entry_on_disk(&self, label: &str) -> String {
        let literal = trim_separators(label);
        if !literal.is_empty() && std::fs::symlink_metadata(self.dir().join(literal)).is_ok() {
            return literal.to_owned();
        }
        trim_separators(&entry_name(label)).to_owned()
    }

    fn list_directory(&self) -> Vec<FfonElement> {
        #[cfg(windows)]
        {
            if self.current_path == Path::new("/") {
                return list_drives();
            }
        }
        let path = &self.current_path;
        let mut raw = collect_raw_entries(
            &self.desktop.resolve(path),
            &*self.desktop,
            self.show_properties,
            self.sort_mode == SortMode::Chrono,
        );

        if !self.show_hidden {
            raw.retain(|e| !e.hidden);
        }

        match self.sort_mode {
            SortMode::Alpha => raw.sort_by_cached_key(|e| natural_key(&e.name)),
            SortMode::Chrono => raw.sort_by_key(|e| std::cmp::Reverse(e.mtime)),
        }
        // Read on stderr, which the app keeps in its log: which order a
        // listing was really given, for a sort that seems to do nothing.
        if std::env::var_os("SICOMPASS_FILEBROWSER_TRACE").is_some() {
            let first: Vec<&str> = raw.iter().take(5).map(|e| e.name.as_str()).collect();
            eprintln!(
                "filebrowser: {} sorted {:?}, hidden {}, first {first:?}",
                path.display(),
                self.sort_mode,
                if self.show_hidden {
                    "shown"
                } else {
                    "left out"
                },
            );
        }

        let mut out = Vec::with_capacity(raw.len());
        for entry in &raw {
            // An owner or group name is as outside as a file name.
            let prop = if self.show_properties {
                tags::escape(&format_properties(entry))
            } else {
                String::new()
            };
            let label = format!(
                "{}{}<input>{}</input>",
                prop,
                // no extra prefix beyond property string
                "",
                tags::escape(&entry.name),
            );
            let elem = if entry.is_dir {
                FfonElement::new_obj(&label)
            } else {
                FfonElement::Str(label)
            };
            out.push(elem);
        }
        out
    }
}

impl Plugin for FilebrowserProvider {
    fn new() -> Self {
        FilebrowserProvider::with_desktop(Box::new(HostDesktop))
    }

    fn describe(&self) -> Descriptor {
        Descriptor {
            name: "filebrowser".to_owned(),
            display_name: localize::t("filebrowser-display-name"),
            version: Some(env!("CARGO_PKG_VERSION").to_owned()),
            // The generic structural-edit keymap. Ctrl+D and Delete still reach
            // the app's file delete, and Ctrl+X/Ctrl+V its file clipboard.
            supports_structural_edit: true,
            path_is_filesystem: true,
            ..Default::default()
        }
    }

    fn init(&mut self) {
        self.current_path = PathBuf::from("/");
        if let Some(v) = host::get_setting("sortOrder") {
            self.on_setting_change("sortOrder", &v);
        }
        if host::get_setting(trash::CLEAN_SETTING).as_deref() == Some("true")
            && let Some(desk) = self.desktop.desk()
        {
            let _on_its_own = trash::clean_up(desk, unix_seconds(SystemTime::now()));
        }
    }

    fn poll(&mut self) -> PollResult {
        PollResult {
            needs_refresh: self.bin.poll(&*self.desktop),
            is_busy: self.bin.is_busy(),
            at_root: self.current_path == Path::new("/"),
            error: self.take_error(),
            structural_edit_here: true,
            dashboard_here: false,
            ..Default::default()
        }
    }

    fn fetch(&mut self) -> Vec<FfonElement> {
        if self.bin.is_open() {
            return self.bin.fetch(&*self.desktop);
        }
        self.list_directory()
    }

    fn push_path(&mut self, segment: &str) {
        if self.bin.is_open() {
            self.bin.push_path(segment);
            return;
        }
        #[cfg(windows)]
        {
            if self.current_path == Path::new("/") {
                // Pushing a drive letter from the sentinel
                self.current_path = PathBuf::from(segment);
                return;
            }
        }
        // Right sends the inside of the row's `<input>`, escaped, and the app's own
        // walks send a real name. A name that is there is taken at its word.
        let segment = trim_separators(segment);
        if std::fs::symlink_metadata(self.dir().join(segment)).is_ok() {
            self.current_path.push(segment);
        } else {
            self.current_path.push(unescape(segment));
        }
    }

    fn pop_path(&mut self) {
        if self.bin.is_open() {
            self.bin.pop_path();
            return;
        }
        #[cfg(windows)]
        {
            // At drive root (e.g. "C:\") → return to sentinel "/"
            if is_drive_root(&self.current_path) {
                self.current_path = PathBuf::from("/");
                return;
            }
            if self.current_path == Path::new("/") {
                return;
            }
        }
        if self.current_path.parent().is_some() && self.current_path != Path::new("/") {
            self.current_path.pop();
        }
    }

    fn current_path(&self) -> &str {
        self.current_path.to_str().unwrap_or("/")
    }

    fn set_current_path(&mut self, path: &str) {
        self.bin.leave();
        self.current_path = PathBuf::from(path);
    }

    fn on_setting_change(&mut self, key: &str, value: &str) {
        if key == "sortOrder" {
            self.sort_mode = match value {
                "chronologically" => SortMode::Chrono,
                _ => SortMode::Alpha,
            };
        }
    }

    fn commit_edit(&mut self, old: &str, new_content: &str) -> bool {
        if self.refused_in_trash() {
            return false;
        }
        let old_name = entry_name(old);
        let new_name = new_value(old, new_content);

        if old_name.is_empty() {
            // Committing an `i` placeholder — treat as a create.
            // The generic handler appends `:` when the user typed `name:`.
            if let Some(dir_name) = new_name.strip_suffix(':') {
                if dir_name.is_empty() {
                    return false;
                }
                return self.create_directory(dir_name);
            }
            if new_name.is_empty() {
                return false;
            }
            return self.create_file(&new_name);
        }

        if old_name == new_name {
            return false;
        }
        // The folder through any symlinks, the entries themselves as they are:
        // renaming a link renames the link.
        let dir = self.dir();
        let old_name = trim_separators(&old_name);
        let new_name = trim_separators(&new_name);
        // Never over another entry: the system would replace a file without a word.
        match rename_new(&dir.join(old_name), &dir.join(new_name)) {
            Ok(()) => true,
            Err(e) => {
                let mut args = localize::Args::new();
                args.set("old", old_name);
                args.set("new", new_name);
                args.set("err", io_reason(&e));
                self.error = Some(localize::t_args("filebrowser-error-rename", &args));
                false
            }
        }
    }

    fn delete_item(&mut self, name: &str) -> bool {
        if self.bin.is_open() {
            // For good. The app asked the user first.
            return match self.bin.delete(name, &*self.desktop) {
                Ok(()) => true,
                Err(why) => {
                    self.error = Some(why);
                    false
                }
            };
        }
        let name_clean = self.entry_on_disk(name);
        let full = self.dir().join(&name_clean);

        // Snapshot the target before deletion so an undo can restore even if
        // the OS trash has been emptied (see `sicompass_sdk::fs_snapshot`).
        let side_effect = fs_snapshot::snapshot_for_delete(&full);
        if let Err(e) = self.desktop.trash(&full) {
            self.error = Some(failed("filebrowser-error-delete", &name_clean, &reason(&e)));
            return false;
        }
        self.pending_timeline_entries.push(ProviderOp {
            command: OP_DELETE.to_owned(),
            payload: encode_side_effect(&side_effect),
            label: format!("delete {name_clean}"),
        });
        true
    }

    /// A folder the user may not write to (one that needs sudo) says so
    /// before a name is typed, in the words a create there would get.
    fn cannot_add_here(&mut self) -> Option<String> {
        if self.bin.is_open() {
            return Some(localize::t("filebrowser-error-in-trash"));
        }
        #[cfg(windows)]
        if self.current_path == Path::new("/") {
            return None; // the drive list
        }
        let dir = self.dir();
        let err = may_create_in(&dir).err()?;
        let mut args = localize::Args::new();
        args.set("dir", dir.display());
        args.set("err", io_reason(&err));
        Some(localize::t_args("filebrowser-error-add-here", &args))
    }

    /// Every folder, and the trash. Not the drives of Windows, which are no files.
    fn visual_here(&self) -> bool {
        self.bin.is_open() || !(cfg!(windows) && self.current_path == Path::new("/"))
    }

    fn visual_begin(&mut self) -> Result<(), String> {
        if self.bin.is_open() {
            self.bin.begin();
        }
        Ok(())
    }

    fn visual_end(&mut self) -> Result<(), String> {
        self.bin.end(&*self.desktop)
    }

    fn trash_here(&self) -> bool {
        self.bin.is_open()
    }

    fn file_of(&self, row: &str) -> Option<String> {
        self.bin.is_open().then(|| self.bin.file_of(row))?
    }

    /// The trashed folder being looked into: names in the trash are not unique.
    fn fetch_subtree_parent_key(&mut self) -> Option<String> {
        self.bin
            .is_open()
            .then(|| self.bin.parent_row(&*self.desktop))?
    }

    fn file_desk(&self) -> Option<Box<dyn FileDesk>> {
        Some(Box::new(app_desktop::Trash))
    }

    fn take_timeline_entries(&mut self) -> Vec<ProviderOp> {
        let mut entries = std::mem::take(&mut self.pending_timeline_entries);
        entries.extend(self.bin.take_entries());
        entries
    }

    /// Put a deleted item back: its snapshot, or the OS trash when it was too
    /// large to keep. A reverted file goes to the trash again.
    fn undo(&mut self, entry: &ProviderOp) -> Result<(), String> {
        if entry.command == REVERT_COMMAND {
            return self.bin.turn(entry, true, &*self.desktop);
        }
        let Some(side_effect) = decode_side_effect(entry) else {
            return Ok(());
        };
        let desktop = &self.desktop;
        fs_snapshot::restore(&side_effect, |p| desktop.restore(p))
    }

    /// Move it to the trash again, at the absolute path recorded at the time.
    fn redo(&mut self, entry: &ProviderOp) -> Result<(), String> {
        if entry.command == REVERT_COMMAND {
            return self.bin.turn(entry, false, &*self.desktop);
        }
        let Some(side_effect) = decode_side_effect(entry) else {
            return Ok(());
        };
        let Some(path) = Self::deleted_path(&side_effect) else {
            return Ok(());
        };
        self.desktop.trash(path).map_err(|e| {
            let mut args = localize::Args::new();
            args.set("err", e);
            localize::t_args("filebrowser-error-redo-delete-trash-failed", &args)
        })
    }

    fn create_directory(&mut self, name: &str) -> bool {
        if name.is_empty() || self.refused_in_trash() {
            return false;
        }
        let full = self.dir().join(name);
        match std::fs::create_dir(&full) {
            Ok(()) => true,
            Err(e) => {
                self.error = Some(failed(
                    "filebrowser-error-create-directory",
                    name,
                    &io_reason(&e),
                ));
                false
            }
        }
    }

    fn create_file(&mut self, name: &str) -> bool {
        if name.is_empty() || self.refused_in_trash() {
            return false;
        }
        let full = self.dir().join(name);
        // Never over a file of that name: `File::create` would empty it.
        match std::fs::File::create_new(&full) {
            Ok(_) => true,
            Err(e) => {
                self.error = Some(failed(
                    "filebrowser-error-create-file",
                    name,
                    &io_reason(&e),
                ));
                false
            }
        }
    }

    fn copy_item(
        &mut self,
        src_dir: &str,
        src_name: &str,
        dest_dir: &str,
        dest_name: &str,
    ) -> bool {
        if self.refused_in_trash() {
            return false;
        }
        let src = self
            .desktop
            .resolve(Path::new(src_dir))
            .join(trim_separators(src_name));
        let dest_name = trim_separators(dest_name);
        let dst = self.desktop.resolve(Path::new(dest_dir)).join(dest_name);
        // A folder copied into itself would copy its own copy, over and over.
        let copied = if src.is_dir() && dst.starts_with(&src) {
            Err(std::io::ErrorKind::InvalidInput.into())
        } else {
            copy_recursive(&src, &dst)
        };
        match copied {
            Ok(()) => true,
            Err(e) => {
                self.error = Some(failed("filebrowser-error-copy", dest_name, &io_reason(&e)));
                false
            }
        }
    }

    fn commands(&self) -> Vec<String> {
        if self.bin.is_open() {
            return trash::Bin::commands();
        }
        vec![
            "create directory".into(),
            "create file".into(),
            "open file with".into(),
            "show/hide properties".into(),
            "show/hide hidden files".into(),
            "sort alphanumerically".into(),
            "sort chronologically".into(),
            trash::TRASH_MODE_COMMAND.into(),
        ]
    }

    fn handle_command(
        &mut self,
        command: &str,
        element_key: &str,
        element_type: i32,
    ) -> Result<Option<FfonElement>, String> {
        if command == trash::TRASH_MODE_COMMAND {
            return self.bin.open(&*self.desktop).map(|()| None);
        }
        if command == LEAVE_TRASH_COMMAND {
            self.bin.leave();
            return Ok(None);
        }
        if self.bin.is_open() {
            return self
                .bin
                .command(command, element_key, &*self.desktop)
                .map(|()| None);
        }
        if matches!(command, "create directory" | "create file")
            && let Some(why) = self.cannot_add_here()
        {
            return Err(why);
        }
        Ok(match command {
            "create directory" => Some(new_obj_with_i_placeholder("<input></input>")),
            "create file" => Some(FfonElement::Str("<input></input>".into())),
            "show/hide properties" => {
                self.show_properties = !self.show_properties;
                None
            }
            "show/hide hidden files" => {
                self.show_hidden = !self.show_hidden;
                None
            }
            "sort alphanumerically" => {
                self.sort_mode = SortMode::Alpha;
                None
            }
            "sort chronologically" => {
                self.sort_mode = SortMode::Chrono;
                None
            }
            "open file with" => {
                // element_type 1 = FFON_OBJECT (directory)
                if element_type == 1 {
                    return Err(localize::t("filebrowser-error-open-with-not-file"));
                }
                let filename = self.entry_on_disk(element_key);
                if filename.is_empty() {
                    return Err(localize::t("filebrowser-error-open-with-no-filename"));
                }
                self.open_with_path = Some(self.dir().join(&filename));
                None
            }
            _ => None,
        })
    }

    /// The user's installed applications, from the app. The data is the id
    /// the app takes back in `open_with`, which accepts only these.
    fn command_list_items(&self, command: &str) -> Vec<ListItem> {
        if self.bin.is_open() {
            return self.bin.command_list_items(command);
        }
        if command != "open file with" {
            return Vec::new();
        }
        self.desktop
            .applications()
            .into_iter()
            .map(|a| ListItem {
                label: a.name,
                data: a.id,
            })
            .collect()
    }

    fn execute_command(&mut self, command: &str, selection: &str) -> bool {
        match (command, &self.open_with_path) {
            ("open file with", Some(path)) => match self.desktop.open_with(selection, path) {
                Ok(()) => true,
                Err(e) => {
                    let name = path
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_default();
                    self.error = Some(failed("filebrowser-error-open-with", &name, &e));
                    false
                }
            },
            _ => false,
        }
    }

    /// The walk below, all at once, for an app from before protocol 1.3. The
    /// app waits for it, drawing nothing meanwhile, hence the short budget.
    fn collect_extended_search_items(&self) -> Option<Vec<SearchResult>> {
        let mut results = Vec::new();
        if self.bin.is_open() {
            return None;
        }
        if let Some(walk) = self.search_walk() {
            let _all = walk.run(Duration::from_secs(5), 50_000, &mut |item| {
                results.push(item);
                true
            });
        }
        Some(results)
    }

    fn extended_search(&self) -> Option<ExtendedSearch> {
        if self.bin.is_open() {
            return self.bin.search();
        }
        let walk = self.search_walk()?;
        Some(Box::new(move |found| {
            walk.run(SEARCH_BUDGET, SEARCH_MAX_ITEMS, found)
        }))
    }
}

/// A delete's snapshot, as a `ProviderOp` payload: FFON text, so the bytes
/// travel base64-encoded.
fn encode_side_effect(side_effect: &FsSideEffect) -> Vec<u8> {
    let text = B64.encode(fs_snapshot::encode(side_effect));
    sicompass_sdk::plugin::encode_one(&FfonElement::Str(text))
}

/// The inverse; `None` for an entry that is not one of this plugin's deletes.
fn decode_side_effect(entry: &ProviderOp) -> Option<FsSideEffect> {
    if entry.command != OP_DELETE {
        return None;
    }
    let payload = sicompass_sdk::plugin::decode_one(&entry.payload)?;
    let bytes = B64.decode(payload.as_str()?).ok()?;
    fs_snapshot::decode(&bytes)
}

impl FilebrowserProvider {
    /// The walk below the folder on screen, or `None` where there is no folder
    /// (the list of drives on Windows).
    fn search_walk(&self) -> Option<SearchWalk> {
        #[cfg(windows)]
        {
            if self.current_path == Path::new("/") {
                return None;
            }
        }
        Some(SearchWalk {
            root: self.dir(),
            nav_root: self.current_path.clone(),
            show_hidden: self.show_hidden,
        })
    }
}

// ---------------------------------------------------------------------------
// Extended search (Ctrl+F)
// ---------------------------------------------------------------------------

/// How much Ctrl+F's walk hands over at most. It runs on a thread of its own
/// ([`Plugin::extended_search`]), so the app goes on drawing meanwhile.
const SEARCH_MAX_ITEMS: usize = 100_000;
/// How long Ctrl+F's walk goes on at most.
const SEARCH_BUDGET: Duration = Duration::from_secs(30);

/// A folder whose contents are someone else's and only get in the way of a
/// search: it is listed, but the walk does not go into it.
const NOT_SEARCHED_INSIDE: &[&str] = &["node_modules"];
/// A folder holding this file is a cache (<https://bford.info/cachedir/>:
/// Rust's `target/`, and many tools' caches), and the walk leaves its contents
/// out.
const CACHEDIR_TAG: &str = "CACHEDIR.TAG";

/// Everything below a folder, by name, breadth first, so the levels nearest
/// the user come first.
///
/// It reads names only, never what a file holds, and writes nothing. It does
/// not follow symlinks (a link to a folder is listed, not entered), does not
/// leave the disk it started on (`/proc` and a network mount are other
/// filesystems), and stops at its budget.
struct SearchWalk {
    /// The folder on disk, through any symlinks.
    root: PathBuf,
    /// The same folder as the app's path, which `nav_path` is built on, so
    /// Enter walks to a result the way the user would.
    nav_root: PathBuf,
    show_hidden: bool,
}

impl SearchWalk {
    /// Hand everything below to `found`, until it answers `false`. `false` when
    /// the budget stopped the walk before it had seen everything.
    fn run(
        self,
        budget: Duration,
        max_items: usize,
        found: &mut dyn FnMut(SearchResult) -> bool,
    ) -> bool {
        let deadline = Instant::now() + budget;
        let root_device = device(&self.root);
        let mut handed = 0usize;
        // (folder on disk, the same folder as the app's path, breadcrumb)
        let mut queue = std::collections::VecDeque::from([(
            self.root.clone(),
            self.nav_root.clone(),
            String::new(),
        )]);

        while let Some((dir, nav_dir, breadcrumb)) = queue.pop_front() {
            if Instant::now() >= deadline {
                return false;
            }
            let Ok(read) = std::fs::read_dir(&dir) else {
                continue;
            };
            // The type comes with the listing on most systems, so a file costs
            // no read of its own. It is the link's own type: a link is never
            // followed.
            let mut entries: Vec<(String, bool, bool)> = read
                .filter_map(Result::ok)
                .map(|e| {
                    let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                    let name = e.file_name().to_string_lossy().into_owned();
                    // Only Windows needs the attributes, which come with its
                    // listing: no read of their own there, and none elsewhere.
                    let meta = if cfg!(windows) {
                        e.metadata().ok()
                    } else {
                        None
                    };
                    let hidden = is_hidden(&name, meta.as_ref());
                    (name, is_dir, hidden)
                })
                .collect();
            if dir != self.root && entries.iter().any(|(name, _, _)| name == CACHEDIR_TAG) {
                continue;
            }
            entries.sort_by_cached_key(|e| natural_key(&e.0));

            for (name, is_dir, hidden) in entries {
                // Agree with `list_directory`: a search that surfaced the
                // contents of `.git` while the listing hides it would be both
                // confusing and, on a large repo, most of the budget.
                if !self.show_hidden && hidden {
                    continue;
                }
                if handed >= max_items {
                    return false;
                }
                let path = dir.join(&name);
                let nav_path = nav_dir.join(&name);
                let item = SearchResult {
                    label: format!("{} {name}", if is_dir { '+' } else { '-' }),
                    breadcrumb: breadcrumb.clone(),
                    nav_path: nav_path.to_string_lossy().into_owned(),
                };
                // The user left the search: what is left was not wanted.
                if !found(item) {
                    return true;
                }
                handed += 1;
                if is_dir
                    && !NOT_SEARCHED_INSIDE.contains(&name.as_str())
                    && device(&path) == root_device
                {
                    queue.push_back((path, nav_path, format!("{breadcrumb}{name} > ")));
                }
            }
        }
        true
    }
}

/// The filesystem `path` is on, where the platform says.
#[cfg(unix)]
fn device(path: &Path) -> Option<u64> {
    use std::os::unix::fs::MetadataExt;
    std::fs::symlink_metadata(path).ok().map(|m| m.dev())
}

#[cfg(not(unix))]
fn device(_path: &Path) -> Option<u64> {
    None
}

// ---------------------------------------------------------------------------
// ---------------------------------------------------------------------------
// Raw directory entry
// ---------------------------------------------------------------------------

struct RawEntry {
    name: String,
    mtime: SystemTime,
    is_dir: bool,
    /// Left out while hidden files are off, see [`is_hidden`].
    hidden: bool,
    size: u64,
    /// Read only while properties are shown.
    stat: Option<Stat>,
}

/// The on-disk name of an entry given its rendered label.
///
/// Entries are wrapped as `<prop><input>name</input>` — with "show properties"
/// on, a permissions/owner/size prefix sits *outside* the `<input>` tag, and
/// `strip_display` would keep it (yielding `drwxr-xr-x … name`). The `<input>`
/// content is the true filename, so prefer it whenever the tag is present and
/// fall back to `strip_display` for labels without one, such as the inside of
/// the `<input>` that `commit_edit` gets as `old`.
///
/// `extract_input` rather than `has_input` first: `has_input` does not see a
/// closing tag right after a backslash, so a name ending in one would fall back.
fn entry_name(label: &str) -> String {
    match tags::extract_input(label) {
        Some(inner) => unescape(&inner),
        None => tags::strip_display(label),
    }
}

/// The new name in a `commit_edit`. The app sends what was typed as it was typed,
/// so it is not read for tags: `a\<b` is a name with a backslash in it. Only an
/// undo or redo replays whole rows, as both `old` and `new`, escaped as rows are.
fn new_value(old: &str, new: &str) -> String {
    match (tags::extract_input(old), tags::extract_input(new)) {
        (Some(_), Some(inner)) => unescape(&inner),
        _ => new.to_owned(),
    }
}

/// Undo `tags::escape`. Safe on text that was never escaped.
fn unescape(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut chars = s.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\\' && matches!(chars.peek(), Some('<' | '>')) {
            continue;
        }
        out.push(c);
    }
    out
}

/// `name` without its trailing separators. A backslash is a separator on Windows
/// only: anywhere else it is part of the name, and trimming it would name another
/// file.
fn trim_separators(name: &str) -> &str {
    let name = name.trim_end_matches('/');
    #[cfg(windows)]
    let name = name.trim_end_matches('\\');
    name
}

// ---------------------------------------------------------------------------
// Error messages
// ---------------------------------------------------------------------------

/// `key` filled in with the item's `name` and the reason it failed.
fn failed(key: &str, name: &str, why: &str) -> String {
    let mut args = localize::Args::new();
    args.set("name", name);
    args.set("err", why);
    localize::t_args(key, &args)
}

/// Why the system refused, short enough to read out: the user's language for
/// a missing right (a folder that needs sudo) and a name that is taken, else the
/// system's own words without their `(os error N)`.
fn io_reason(e: &std::io::Error) -> String {
    if e.kind() == std::io::ErrorKind::PermissionDenied {
        return localize::t("filebrowser-error-reason-permission-denied");
    }
    if e.kind() == std::io::ErrorKind::AlreadyExists {
        return localize::t("filebrowser-error-reason-exists");
    }
    let text = e.to_string();
    match text.rfind(" (os error ") {
        Some(at) => text[..at].to_owned(),
        None => text,
    }
}

/// Whether the user may create entries in `dir`: write and search rights,
/// judged by the system as it will judge the create itself.
#[cfg(unix)]
fn may_create_in(dir: &Path) -> std::io::Result<()> {
    use std::os::unix::ffi::OsStrExt;
    let path = std::ffi::CString::new(dir.as_os_str().as_bytes())
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidInput, e))?;
    // SAFETY: a valid C string, which `access` only reads.
    if unsafe { libc::access(path.as_ptr(), libc::W_OK | libc::X_OK) } == 0 {
        Ok(())
    } else {
        Err(std::io::Error::last_os_error())
    }
}

/// Elsewhere the create itself is the only judge: it says why on Enter.
#[cfg(not(unix))]
fn may_create_in(_dir: &Path) -> std::io::Result<()> {
    Ok(())
}

/// [`io_reason`] for an error that crossed the app as text (the trash): its
/// `(os error N)`, when it has one, says which error it was.
fn reason(text: &str) -> String {
    let code = text
        .strip_suffix(')')
        .and_then(|t| t.rsplit_once("(os error "))
        .and_then(|(_, n)| n.parse::<i32>().ok());
    match code {
        Some(n) => io_reason(&std::io::Error::from_raw_os_error(n)),
        None => text.to_owned(),
    }
}

/// Left out of the listing and the search while hidden files are off. A name
/// starting with a dot on every platform, as `.git` and the user's dotfiles
/// expect. On Windows also an entry the system marks hidden (AppData,
/// `desktop.ini`), since almost nothing there starts with a dot and the toggle
/// would otherwise change nothing.
fn is_hidden(name: &str, meta: Option<&std::fs::Metadata>) -> bool {
    if name.starts_with('.') {
        return true;
    }
    #[cfg(windows)]
    {
        use std::os::windows::fs::MetadataExt;
        const FILE_ATTRIBUTE_HIDDEN: u32 = 0x2;
        if let Some(m) = meta {
            return m.file_attributes() & FILE_ATTRIBUTE_HIDDEN != 0;
        }
    }
    #[cfg(not(windows))]
    let _ = meta;
    false
}

/// The entries of `path`. One that cannot be read is left out.
///
/// `size` and `mtime` are only read for the properties and for the order by date
/// (`with_date`): the rest comes with the listing on most systems, and a read of each
/// entry is slow in a folder with very many.
fn collect_raw_entries(
    path: &Path,
    desktop: &dyn Desktop,
    with_stat: bool,
    with_date: bool,
) -> Vec<RawEntry> {
    let Ok(read) = std::fs::read_dir(path) else {
        return Vec::new();
    };

    let mut entries = Vec::new();
    for entry in read.filter_map(Result::ok) {
        // A row is text, so a name that is none could not be opened by its row.
        let Ok(name) = entry.file_name().into_string() else {
            continue;
        };
        // Neither traverses symlinks, which is what we want for the
        // *properties* view: `format_properties` renders the link's own mode
        // as a leading `l`, and its own size and mtime, the way `ls -l` does.
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // On Windows the attributes say what is hidden, and come with the listing.
        let meta = if with_stat || with_date || cfg!(windows) {
            match entry.metadata() {
                Ok(m) => Some(m),
                Err(_) => continue,
            }
        } else {
            None
        };
        // Navigability is the one thing that has to look through the link.
        // `is_dir` alone decides whether the entry becomes an `Obj` (the user
        // can arrow into it, and `navigate_to_path` can walk through it) or a
        // `Str`, and a symlink to a directory is a directory to anyone using
        // it. `delete_item` and `copy_recursive` already follow links, so
        // without this the listing contradicts them. A broken link resolves to
        // nothing and stays a plain entry.
        let is_dir = if file_type.is_symlink() {
            std::fs::metadata(desktop.resolve(&path.join(&name)))
                .map(|m| m.is_dir())
                .unwrap_or(false)
        } else {
            file_type.is_dir()
        };
        let stat = if with_stat {
            desktop.stat(&path.join(&name))
        } else {
            None
        };
        entries.push(RawEntry {
            hidden: is_hidden(&name, meta.as_ref()),
            name,
            mtime: meta
                .as_ref()
                .and_then(|m| m.modified().ok())
                .unwrap_or(SystemTime::UNIX_EPOCH),
            is_dir,
            size: meta.map_or(0, |m| m.len()),
            stat,
        });
    }
    entries
}

/// What `name` sorts by: numbers by their value ("file2" before "file10"), upper and
/// lower case alike, spaces left out. Two keys compare as `natord::compare_ignore_case`
/// compares the names (a test holds that), but each is worked out once and not at every
/// comparison, which a folder with very many entries needs.
fn natural_key(name: &str) -> Vec<u8> {
    let mut key = Vec::with_capacity(name.len() + 8);
    let mut chars = name.chars().flat_map(char::to_lowercase).peekable();
    while let Some(c) = chars.next() {
        if c.is_whitespace() {
            continue;
        }
        if !c.is_ascii_digit() {
            key.extend_from_slice(c.encode_utf8(&mut [0; 4]).as_bytes());
            continue;
        }
        let mut digits = vec![c as u8];
        while let Some(d) = chars.next_if(char::is_ascii_digit) {
            digits.push(d as u8);
        }
        if c == '0' {
            // As a fraction: digit by digit, and before any other number.
            key.push(b'0');
            key.extend_from_slice(&digits);
            key.push(0);
        } else {
            // The longer number is the larger one.
            key.push(b'1');
            key.extend_from_slice(&(digits.len() as u32).to_be_bytes());
            key.extend_from_slice(&digits);
        }
    }
    key
}

// ---------------------------------------------------------------------------
// Property formatting, like `ls -l`
// ---------------------------------------------------------------------------

/// The POSIX file-type bits of `st_mode`; the same numbers on every Unix.
const S_IFMT: u32 = 0o170_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFLNK: u32 = 0o120_000;

/// `drwxr-xr-x` for a mode.
fn permission_string(mode: u32) -> String {
    let kind = match mode & S_IFMT {
        S_IFDIR => 'd',
        S_IFLNK => 'l',
        _ => '-',
    };
    let bits = [
        (0o400, 'r'),
        (0o200, 'w'),
        (0o100, 'x'),
        (0o040, 'r'),
        (0o020, 'w'),
        (0o010, 'x'),
        (0o004, 'r'),
        (0o002, 'w'),
        (0o001, 'x'),
    ];
    std::iter::once(kind)
        .chain(
            bits.iter()
                .map(|&(b, c)| if mode & b != 0 { c } else { '-' }),
        )
        .collect()
}

const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

/// The date as `ls -l` prints it, in local time: `May 31 12:00` for the last
/// six months, `May 31  2025` before that (or in the future).
fn ls_date(mtime: i64, utc_offset: i32, now: i64) -> String {
    let local = mtime + i64::from(utc_offset);
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    let month = MONTHS[(m - 1) as usize];
    let recent = (0..6 * 30 * 86_400).contains(&(now - mtime));
    if recent {
        let secs = local.rem_euclid(86_400);
        format!("{month} {d:>2} {:02}:{:02}", secs / 3600, secs % 3600 / 60)
    } else {
        format!("{month} {d:>2}  {y}")
    }
}

fn unix_seconds(t: SystemTime) -> i64 {
    t.duration_since(SystemTime::UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// The properties prefix of a row: the whole `ls -l` line where the OS says
/// who owns it and how (Unix), size and date otherwise.
fn format_properties(e: &RawEntry) -> String {
    let now = unix_seconds(SystemTime::now());
    let offset = e.stat.as_ref().map_or(0, |s| s.utc_offset);
    let date = ls_date(unix_seconds(e.mtime), offset, now);
    match &e.stat {
        Some(Stat {
            mode: Some(mode),
            links,
            owner,
            group,
            ..
        }) => format!(
            "{} {:2} {:<8} {:<8} {:5} {date} ",
            permission_string(*mode),
            links.unwrap_or(1),
            owner.as_deref().unwrap_or("?"),
            group.as_deref().unwrap_or("?"),
            e.size,
        ),
        _ => format!("{:>9} {date} ", e.size),
    }
}

// Howard Hinnant's civil_from_days: converts days-since-1970-01-01 to (year,
// month, day) in the proleptic Gregorian calendar.
fn civil_from_days(z: i64) -> (i64, u32, u32) {
    let z = z + 719468;
    let era = if z >= 0 { z } else { z - 146096 } / 146097;
    let doe = (z - era * 146097) as u64;
    let yoe = (doe - doe / 1460 + doe / 36524 - doe / 146096) / 365;
    let y = yoe as i64 + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = (doy - (153 * mp + 2) / 5 + 1) as u32;
    let m = if mp < 10 {
        (mp + 3) as u32
    } else {
        (mp - 9) as u32
    };
    let y = if m <= 2 { y + 1 } else { y };
    (y, m, d)
}

// ---------------------------------------------------------------------------
// Copy
// ---------------------------------------------------------------------------

/// Copy `src` to `dst`, a folder with everything in it. Stops at the first
/// failure, whose error is the one the user is told.
fn copy_recursive(src: &Path, dst: &Path) -> std::io::Result<()> {
    if src.is_dir() {
        std::fs::create_dir_all(dst)?;
        for entry in std::fs::read_dir(src)?.flatten() {
            copy_recursive(&entry.path(), &dst.join(entry.file_name()))?;
        }
        Ok(())
    } else {
        std::fs::copy(src, dst).map(|_| ())
    }
}

// ---------------------------------------------------------------------------
// Windows helpers
// ---------------------------------------------------------------------------

#[cfg(windows)]
fn is_drive_root(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s.len() == 3 && s.as_bytes()[1] == b':' && (s.as_bytes()[2] == b'\\' || s.as_bytes()[2] == b'/')
}

#[cfg(windows)]
fn list_drives() -> Vec<FfonElement> {
    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetLogicalDrives() -> u32;
    }
    // SAFETY: GetLogicalDrives takes no arguments and has no failure mode
    // other than returning 0 (no drives), which we handle gracefully.
    let mask = unsafe { GetLogicalDrives() };
    let mut out = Vec::new();
    for i in 0..26u32 {
        if mask & (1 << i) != 0 {
            let letter = (b'A' + i as u8) as char;
            let drive = format!("{}:\\", letter);
            let label = format!("<input>{}</input>", drive);
            out.push(FfonElement::new_obj(&label));
        }
    }
    out
}

// ---------------------------------------------------------------------------
// Tests — port of tests/lib_filebrowser/ (25 + 27 tests)
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use super::*;
    use crate::desktop::App;
    use sicompass_sdk::fs_snapshot::TRASH_SNAPSHOT_LIMIT_BYTES;
    use std::cell::RefCell;
    use std::rc::Rc;
    use tempfile::TempDir;

    /// The OS trash, simulated: a trashed item is moved into a folder of its
    /// own and can be restored from it, newest first. Nothing a test deletes
    /// ever reaches the developer's real trash.
    #[derive(Clone, Default)]
    struct FakeDesktop(Rc<RefCell<FakeTrash>>);

    #[derive(Default)]
    struct FakeTrash {
        dir: Option<TempDir>,
        /// (original path, where it is kept), oldest first.
        items: Vec<(PathBuf, PathBuf)>,
        restores: Vec<PathBuf>,
        /// Answer restores with this refusal, as macOS's trash does.
        refuse_restore: Option<String>,
        apps: Vec<App>,
        opened: Vec<(String, PathBuf)>,
    }

    impl Desktop for FakeDesktop {
        fn trash(&self, path: &Path) -> Result<(), String> {
            let mut t = self.0.borrow_mut();
            std::fs::symlink_metadata(path).map_err(|e| format!("{}: {e}", path.display()))?;
            let dir = t
                .dir
                .get_or_insert_with(|| TempDir::new().unwrap())
                .path()
                .to_path_buf();
            let kept = dir.join(t.items.len().to_string());
            std::fs::rename(path, &kept).map_err(|e| e.to_string())?;
            t.items.push((path.to_path_buf(), kept));
            Ok(())
        }

        fn restore(&self, path: &Path) -> Result<(), String> {
            let mut t = self.0.borrow_mut();
            t.restores.push(path.to_path_buf());
            if let Some(why) = &t.refuse_restore {
                return Err(why.clone());
            }
            let at = t
                .items
                .iter()
                .rposition(|(orig, _)| orig == path)
                .ok_or("no matching item in the trash")?;
            let (orig, kept) = t.items.remove(at);
            std::fs::rename(kept, orig).map_err(|e| e.to_string())
        }

        fn applications(&self) -> Vec<App> {
            self.0.borrow().apps.clone()
        }

        fn open_with(&self, id: &str, path: &Path) -> Result<(), String> {
            let mut t = self.0.borrow_mut();
            if !t.apps.iter().any(|a| a.id == id) {
                return Err("not an installed application".into());
            }
            t.opened.push((id.to_owned(), path.to_path_buf()));
            Ok(())
        }
    }

    /// A file browser on the fake trash.
    fn fb() -> FilebrowserProvider {
        FilebrowserProvider::with_desktop(Box::new(FakeDesktop::default()))
    }

    fn fb_on(desktop: &FakeDesktop) -> FilebrowserProvider {
        FilebrowserProvider::with_desktop(Box::new(desktop.clone()))
    }

    fn make_provider() -> (FilebrowserProvider, TempDir) {
        let dir = TempDir::new().unwrap();
        let mut p = fb();
        p.set_current_path(dir.path().to_str().unwrap());
        (p, dir)
    }

    /// Outside sicompass there is no app to trash anything: the plugin's own
    /// host desktop refuses rather than deleting anything, so a test can only
    /// ever reach the fake.
    #[test]
    fn outside_sicompass_the_host_desktop_touches_nothing() {
        let dir = TempDir::new().unwrap();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, b"x").unwrap();
        assert!(HostDesktop.trash(&file).is_err());
        assert!(file.exists());
        let mut p = FilebrowserProvider::new();
        p.set_current_path(dir.path().to_str().unwrap());
        assert!(
            !p.delete_item("x.txt"),
            "a delete the trash refused is not done"
        );
        assert!(file.exists());
        let err = p.take_error().expect("a refused delete says why");
        assert!(err.starts_with("could not delete x.txt: "), "{err}");
    }

    /// The fake must really take the item away, or every `!path.exists()`
    /// assertion in this module is inert; and a path that is not there stays
    /// an error, so `delete_item` keeps returning false for it.
    #[test]
    fn the_fake_trash_takes_items_away() {
        let dir = TempDir::new().unwrap();
        let d = FakeDesktop::default();
        let file = dir.path().join("x.txt");
        std::fs::write(&file, b"x").unwrap();
        d.trash(&file).unwrap();
        assert!(!file.exists());
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("inner"), b"x").unwrap();
        d.trash(&sub).unwrap();
        assert!(!sub.exists());
        assert!(d.trash(&dir.path().join("never-existed")).is_err());
    }

    #[test]
    fn test_fetch_empty_dir_only_meta() {
        let (mut p, _dir) = make_provider();
        let items = p.fetch();
        assert_eq!(items.len(), 0);
    }

    #[test]
    fn test_fetch_file_is_str() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("hello.txt"), b"hi").unwrap();
        let items = p.fetch();
        assert!(!items.is_empty());
        assert!(items[0].as_str().is_some());
    }

    #[test]
    fn test_fetch_dir_is_obj() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join("subdir")).unwrap();
        let items = p.fetch();
        assert!(!items.is_empty());
        assert!(items[0].as_obj().is_some());
    }

    #[test]
    fn test_fetch_item_wrapped_in_input_tag() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("notes.txt"), b"").unwrap();
        let items = p.fetch();
        let label = items[0].as_str().unwrap();
        assert!(tags::has_input(label));
        assert_eq!(tags::strip_display(label), "notes.txt");
    }

    // ---- sort modes --------------------------------------------------------

    #[test]
    fn test_sort_alpha() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("zebra.txt"), b"").unwrap();
        std::fs::write(dir.path().join("apple.txt"), b"").unwrap();
        p.sort_mode = SortMode::Alpha;
        let items = p.fetch();
        let names: Vec<_> = items
            .iter()
            .map(|e| {
                tags::strip_display(
                    e.as_str()
                        .or_else(|| e.as_obj().map(|o| o.key.as_str()))
                        .unwrap_or(""),
                )
            })
            .collect();
        assert_eq!(
            names,
            vec!["apple.txt".to_string(), "zebra.txt".to_string()]
        );
    }

    // ---- rename (commit_edit) ---------------------------------------------

    #[test]
    fn test_rename_file() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("old.txt"), b"").unwrap();
        let ok = p.commit_edit("<input>old.txt</input>", "<input>new.txt</input>");
        assert!(ok);
        assert!(dir.path().join("new.txt").exists());
        assert!(!dir.path().join("old.txt").exists());
    }

    #[test]
    fn a_rename_onto_another_name_leaves_both_files_alone() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("a.txt"), b"a").unwrap();
        std::fs::write(dir.path().join("b.txt"), b"b").unwrap();
        assert!(!p.commit_edit("a.txt", "b.txt"));
        assert_eq!(
            p.take_error().unwrap(),
            "could not rename a.txt to b.txt: there is one with that name already"
        );
        assert_eq!(std::fs::read(dir.path().join("a.txt")).unwrap(), b"a");
        assert_eq!(std::fs::read(dir.path().join("b.txt")).unwrap(), b"b");
        // A change of case only is another name, or the same file.
        assert!(p.commit_edit("a.txt", "A.txt"));
        assert_eq!(std::fs::read(dir.path().join("A.txt")).unwrap(), b"a");
    }

    #[test]
    fn a_folder_is_not_pasted_into_itself() {
        let (mut p, dir) = make_provider();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("x"), b"x").unwrap();
        let (here, into) = (dir.path().to_str().unwrap(), sub.to_str().unwrap());
        assert!(!p.copy_item(here, "sub", into, "sub"));
        assert!(p.take_error().is_some());
        assert_eq!(std::fs::read_dir(&sub).unwrap().count(), 1);
        // Beside itself is no trouble, also when the names begin alike.
        assert!(p.copy_item(here, "sub", here, "sub (copy 1)"));
        assert!(dir.path().join("sub (copy 1)/x").exists());
    }

    #[test]
    fn a_folder_offers_visual_mode_and_file_jobs() {
        let (p, _dir) = make_provider();
        assert!(p.visual_here());
        // Its trash is the app's, which refuses outside sicompass.
        let desk = p.file_desk().unwrap();
        assert!(desk.trash(Path::new("/nowhere")).is_err());
    }

    #[test]
    fn test_rename_same_name_returns_false() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("file.txt"), b"").unwrap();
        let ok = p.commit_edit("<input>file.txt</input>", "<input>file.txt</input>");
        assert!(!ok);
    }

    // ---- create_file / create_directory -----------------------------------

    #[test]
    fn test_create_file() {
        let (mut p, dir) = make_provider();
        assert!(p.create_file("new_file.txt"));
        assert!(dir.path().join("new_file.txt").exists());
    }

    #[test]
    fn test_create_directory() {
        let (mut p, dir) = make_provider();
        assert!(p.create_directory("new_dir"));
        assert!(dir.path().join("new_dir").is_dir());
    }

    /// Creating a name that is taken leaves what is there alone.
    #[test]
    fn creating_an_existing_file_keeps_its_contents() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("kept.txt"), b"precious").unwrap();
        assert!(!p.create_file("kept.txt"));
        assert_eq!(
            std::fs::read(dir.path().join("kept.txt")).unwrap(),
            b"precious"
        );
        let err = p.take_error().unwrap();
        assert!(err.starts_with("could not create kept.txt: "), "{err}");
    }

    #[test]
    fn test_create_file_empty_name_fails() {
        let (mut p, _dir) = make_provider();
        assert!(!p.create_file(""));
    }

    // ---- delete_item -------------------------------------------------------

    #[test]
    fn test_delete_file() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("del.txt"), b"x").unwrap();
        assert!(p.delete_item("<input>del.txt</input>"));
        assert!(!dir.path().join("del.txt").exists());
    }

    #[test]
    fn test_delete_file_with_properties_prefix() {
        // With "show properties" on, the label carries a permissions/owner/size
        // prefix *outside* the <input> tag. Deletion must still target the bare
        // filename, not "drwxr-xr-x … del.txt".
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("del.txt"), b"x").unwrap();
        let label = "-rw-r--r-- 1 user group 1 May 31 12:00 <input>del.txt</input>";
        assert!(p.delete_item(label));
        assert!(!dir.path().join("del.txt").exists());
    }

    #[test]
    fn test_entry_name_strips_properties_prefix() {
        assert_eq!(entry_name("<input>file.txt</input>"), "file.txt");
        assert_eq!(
            entry_name("drwxr-xr-x 1 user group 4096 May 31 12:00 <input>Downloads</input>"),
            "Downloads"
        );
        // No input tag → fall back to strip_display.
        assert_eq!(entry_name("plain"), "plain");
    }

    #[test]
    fn test_delete_directory_recursive() {
        let (mut p, dir) = make_provider();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("file.txt"), b"x").unwrap();
        assert!(p.delete_item("<input>sub</input>"));
        assert!(!sub.exists());
    }

    // ---- a folder the user cannot write to ---------------------------------

    /// A folder the test user cannot write to, as `/etc` is for a user
    /// without sudo, holding `kept.txt`. `None` when the user can write there
    /// anyway (root), where the test has nothing to show.
    #[cfg(unix)]
    struct ReadOnlyDir {
        dir: TempDir,
    }

    #[cfg(unix)]
    impl ReadOnlyDir {
        fn new() -> Option<Self> {
            use std::os::unix::fs::PermissionsExt;
            let dir = TempDir::new().unwrap();
            std::fs::write(dir.path().join("kept.txt"), b"x").unwrap();
            std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o555)).unwrap();
            let ro = ReadOnlyDir { dir };
            if std::fs::write(ro.path().join("probe"), b"").is_ok() {
                return None;
            }
            Some(ro)
        }

        fn path(&self) -> &Path {
            self.dir.path()
        }
    }

    #[cfg(unix)]
    impl Drop for ReadOnlyDir {
        fn drop(&mut self) {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(self.path(), std::fs::Permissions::from_mode(0o755));
        }
    }

    #[cfg(unix)]
    fn fb_in(dir: &ReadOnlyDir) -> FilebrowserProvider {
        let mut p = fb();
        p.set_current_path(dir.path().to_str().unwrap());
        p
    }

    /// Where nothing can be created, the plugin says so before a name is
    /// typed, and the create commands are refused with the same words.
    #[cfg(unix)]
    #[test]
    fn a_read_only_folder_says_nothing_can_be_added() {
        let Some(dir) = ReadOnlyDir::new() else {
            return;
        };
        let mut p = fb_in(&dir);
        let why = format!("cannot add to {}: permission denied", dir.path().display());
        assert_eq!(p.cannot_add_here().as_deref(), Some(why.as_str()));
        for cmd in ["create file", "create directory"] {
            assert_eq!(p.handle_command(cmd, "", 0), Err(why.clone()), "{cmd}");
        }
        let (mut writable, _d) = make_provider();
        assert_eq!(writable.cannot_add_here(), None);
        assert!(writable.handle_command("create file", "", 0).is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_file_the_system_refuses_to_create_says_why() {
        let Some(dir) = ReadOnlyDir::new() else {
            return;
        };
        let mut p = fb_in(&dir);
        assert!(!p.create_file("new.txt"));
        assert!(!dir.path().join("new.txt").exists());
        assert_eq!(
            p.take_error().as_deref(),
            Some("could not create new.txt: permission denied")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_folder_the_system_refuses_to_create_says_why() {
        let Some(dir) = ReadOnlyDir::new() else {
            return;
        };
        let mut p = fb_in(&dir);
        assert!(!p.create_directory("new"));
        assert!(!dir.path().join("new").exists());
        assert_eq!(
            p.take_error().as_deref(),
            Some("could not create folder new: permission denied")
        );
    }

    /// The trash's refusal crosses the app as text, its `(os error N)` intact,
    /// and is told the same way as the others.
    #[cfg(unix)]
    #[test]
    fn a_delete_the_system_refuses_says_why() {
        let Some(dir) = ReadOnlyDir::new() else {
            return;
        };
        let mut p = fb_in(&dir);
        assert!(!p.delete_item("<input>kept.txt</input>"));
        assert!(dir.path().join("kept.txt").exists());
        assert_eq!(
            p.take_error().as_deref(),
            Some("could not delete kept.txt: permission denied")
        );
        assert!(
            p.take_timeline_entries().is_empty(),
            "nothing to undo for a delete that did not happen"
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_rename_the_system_refuses_says_why() {
        let Some(dir) = ReadOnlyDir::new() else {
            return;
        };
        let mut p = fb_in(&dir);
        assert!(!p.commit_edit("<input>kept.txt</input>", "<input>moved.txt</input>"));
        assert!(dir.path().join("kept.txt").exists());
        assert_eq!(
            p.take_error().as_deref(),
            Some("could not rename kept.txt to moved.txt: permission denied")
        );
    }

    #[cfg(unix)]
    #[test]
    fn a_paste_the_system_refuses_says_why() {
        let Some(dir) = ReadOnlyDir::new() else {
            return;
        };
        let src = TempDir::new().unwrap();
        std::fs::write(src.path().join("a.txt"), b"x").unwrap();
        let mut p = fb_in(&dir);
        let (from, to) = (src.path().to_str().unwrap(), dir.path().to_str().unwrap());
        assert!(!p.copy_item(from, "a.txt", to, "a.txt"));
        assert!(!dir.path().join("a.txt").exists());
        assert_eq!(
            p.take_error().as_deref(),
            Some("could not paste a.txt: permission denied")
        );
    }

    /// Any other refusal is told in the system's words, without its
    /// `(os error N)`; text that names no OS error is passed on as it is.
    #[test]
    fn a_reason_drops_the_os_error_number() {
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert!(!io_reason(&missing).contains("os error"));
        #[cfg(unix)]
        {
            let enoent = std::io::Error::from_raw_os_error(2);
            assert_eq!(io_reason(&enoent), "No such file or directory");
            assert_eq!(reason(&enoent.to_string()), "No such file or directory");
            assert_eq!(
                reason("Permission denied (os error 13)"),
                "permission denied"
            );
        }
        assert_eq!(reason("the trash is full"), "the trash is full");
    }

    // ---- copy_item ---------------------------------------------------------

    #[test]
    fn test_copy_file() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("src.txt"), b"hello").unwrap();
        let src_dir = dir.path().to_str().unwrap();
        let dst_dir = dir.path().to_str().unwrap();
        assert!(p.copy_item(src_dir, "src.txt", dst_dir, "dst.txt"));
        assert!(dir.path().join("dst.txt").exists());
    }

    // ---- navigation --------------------------------------------------------

    #[test]
    fn test_push_pop_path() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join("child")).unwrap();
        p.push_path("child");
        assert!(p.current_path().ends_with("child"));
        p.pop_path();
        assert_eq!(p.current_path(), dir.path().to_str().unwrap());
    }

    #[test]
    fn test_pop_at_root_is_noop() {
        let mut p = fb();
        p.pop_path();
        assert_eq!(p.current_path(), "/");
    }

    // ---- commands ----------------------------------------------------------

    #[test]
    fn test_commands_list() {
        let p = fb();
        let cmds = p.commands();
        assert!(cmds.contains(&"create directory".to_string()));
        assert!(cmds.contains(&"create file".to_string()));
        assert!(cmds.contains(&"show/hide properties".to_string()));
    }

    #[test]
    fn test_handle_command_create_file_returns_input_elem() {
        let (mut p, _dir) = make_provider();
        let result = p.handle_command("create file", "", 0).unwrap();
        assert!(result.is_some());
        let elem = result.unwrap();
        assert!(elem.as_str().is_some());
    }

    #[test]
    fn test_handle_command_create_directory_returns_obj() {
        let (mut p, _dir) = make_provider();
        let result = p.handle_command("create directory", "", 0).unwrap();
        let elem = result.unwrap();
        let obj = elem.as_obj().expect("create directory must return an Obj");
        assert_eq!(
            obj.children.len(),
            1,
            "new directory Obj must have exactly one child"
        );
        assert!(
            matches!(&obj.children[0], FfonElement::Str(s) if s == sicompass_sdk::placeholders::I_PLACEHOLDER),
            "child must be I_PLACEHOLDER, got: {:?}",
            obj.children[0]
        );
    }

    // ---- commit_edit (create on empty old) ------------------------------------

    #[test]
    fn test_commit_edit_empty_old_creates_file() {
        let (mut p, dir) = make_provider();
        let ok = p.commit_edit("", "notes.txt");
        assert!(ok, "commit_edit with empty old should create the file");
        assert!(
            dir.path().join("notes.txt").exists(),
            "notes.txt should exist on disk"
        );
    }

    #[test]
    fn test_commit_edit_empty_old_creates_directory() {
        let (mut p, dir) = make_provider();
        let ok = p.commit_edit("", "subdir:");
        assert!(
            ok,
            "commit_edit with empty old and trailing colon should create a directory"
        );
        assert!(
            dir.path().join("subdir").is_dir(),
            "subdir should exist as a directory"
        );
    }

    #[test]
    fn test_commit_edit_empty_old_empty_new_returns_false() {
        let (mut p, _dir) = make_provider();
        assert!(
            !p.commit_edit("", ""),
            "empty old + empty new must return false"
        );
        assert!(
            !p.commit_edit("", ":"),
            "empty old + colon-only new must return false"
        );
    }

    #[test]
    fn test_commit_edit_rename_still_works() {
        let (mut p, dir) = make_provider();
        std::fs::File::create(dir.path().join("alpha.txt")).unwrap();
        let ok = p.commit_edit("alpha.txt", "beta.txt");
        assert!(ok, "rename should succeed");
        assert!(
            !dir.path().join("alpha.txt").exists(),
            "alpha.txt should be gone"
        );
        assert!(
            dir.path().join("beta.txt").exists(),
            "beta.txt should exist"
        );
    }

    #[test]
    fn test_handle_command_toggle_properties() {
        let (mut p, _dir) = make_provider();
        assert!(!p.show_properties);
        p.handle_command("show/hide properties", "", 0).unwrap();
        assert!(p.show_properties);
        p.handle_command("show/hide properties", "", 0).unwrap();
        assert!(!p.show_properties);
    }

    /// Names of the entries the provider currently lists, tags stripped.
    fn entry_names(p: &mut FilebrowserProvider) -> Vec<String> {
        p.fetch()
            .iter()
            .map(|e| {
                tags::strip_display(
                    e.as_str()
                        .or_else(|| e.as_obj().map(|o| o.key.as_str()))
                        .unwrap_or(""),
                )
            })
            .collect()
    }

    #[test]
    fn test_handle_command_toggle_hidden_files() {
        let (mut p, _dir) = make_provider();
        assert!(!p.show_hidden, "hidden files are off by default");
        p.handle_command("show/hide hidden files", "", 0).unwrap();
        assert!(p.show_hidden);
        p.handle_command("show/hide hidden files", "", 0).unwrap();
        assert!(!p.show_hidden);
    }

    #[test]
    fn test_list_directory_hides_dotfiles_by_default() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join(".DS_Store"), "").unwrap();
        std::fs::write(dir.path().join("visible.txt"), "").unwrap();
        std::fs::create_dir(dir.path().join(".git")).unwrap();

        let labels = entry_names(&mut p);
        assert!(labels.iter().any(|l| l == "visible.txt"));
        assert!(!labels.iter().any(|l| l == ".DS_Store"));
        assert!(!labels.iter().any(|l| l == ".git"));

        p.handle_command("show/hide hidden files", "", 0).unwrap();
        let labels = entry_names(&mut p);
        assert!(labels.iter().any(|l| l == ".DS_Store"));
        assert!(labels.iter().any(|l| l == ".git"));
    }

    #[test]
    fn test_extended_search_skips_hidden_when_disabled() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git").join("config"), "").unwrap();
        std::fs::write(dir.path().join("visible.txt"), "").unwrap();

        let results = p.collect_extended_search_items().unwrap_or_default();
        assert!(results.iter().any(|r| r.label.contains("visible.txt")));
        assert!(
            !results.iter().any(|r| r.label.contains(".git")),
            "extended search must agree with the listing"
        );
        assert!(
            !results.iter().any(|r| r.label.contains("config")),
            "hidden directories must not be descended into"
        );

        p.handle_command("show/hide hidden files", "", 0).unwrap();
        let results = p.collect_extended_search_items().unwrap_or_default();
        assert!(results.iter().any(|r| r.label.contains(".git")));
        assert!(results.iter().any(|r| r.label.contains("config")));
    }

    #[cfg(unix)]
    #[test]
    fn test_symlinked_directory_is_navigable() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();

        let items = p.fetch();
        let link = items
            .iter()
            .find(|e| {
                tags::strip_display(
                    e.as_str()
                        .or_else(|| e.as_obj().map(|o| o.key.as_str()))
                        .unwrap_or(""),
                ) == "link"
            })
            .expect("symlink should be listed");
        assert!(
            link.as_obj().is_some(),
            "a symlink to a directory must be an Obj, or the user cannot arrow \
             into it and navigate_to_path cannot walk through it"
        );
    }

    /// Through a symlink with an absolute target: still a folder, and its
    /// contents still list.
    #[cfg(unix)]
    #[test]
    fn a_folder_reached_through_an_absolute_link_lists_its_contents() {
        let (mut p, dir) = make_provider();
        let real = dir.path().canonicalize().unwrap();
        std::fs::create_dir(real.join("actual")).unwrap();
        std::fs::write(real.join("actual/11.json"), "[]").unwrap();
        std::os::unix::fs::symlink(real.join("actual"), real.join("via-link")).unwrap();

        let top = p.fetch();
        assert!(
            top.iter()
                .any(|e| matches!(e, FfonElement::Obj(o) if o.key.contains("via-link")))
        );
        p.push_path("via-link");
        let inside = p.fetch();
        assert!(
            inside
                .iter()
                .any(|e| e.as_str().is_some_and(|s| s.contains("11.json"))),
            "{inside:?}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn test_broken_symlink_is_not_a_directory() {
        let (mut p, dir) = make_provider();
        std::os::unix::fs::symlink(dir.path().join("gone"), dir.path().join("dangling")).unwrap();

        let items = p.fetch();
        let link = items
            .iter()
            .find(|e| tags::strip_display(e.as_str().unwrap_or("")) == "dangling")
            .expect("broken symlink should still be listed");
        assert!(link.as_str().is_some(), "a broken link resolves to nothing");
    }

    #[cfg(unix)]
    #[test]
    fn test_symlink_properties_still_show_link_mode() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join("real")).unwrap();
        std::os::unix::fs::symlink(dir.path().join("real"), dir.path().join("link")).unwrap();
        p.show_properties = true;

        let items = p.fetch();
        let key = items
            .iter()
            .filter_map(|e| e.as_obj())
            .find(|o| entry_name(&o.key) == "link")
            .map(|o| o.key.clone())
            .expect("symlink should be listed as a directory");
        assert!(
            key.starts_with('l'),
            "properties must still describe the link itself, got {key}"
        );
    }

    #[test]
    fn test_handle_command_sort_chrono() {
        let (mut p, _dir) = make_provider();
        p.handle_command("sort chronologically", "", 0).unwrap();
        assert_eq!(p.sort_mode, SortMode::Chrono);
        p.handle_command("sort alphanumerically", "", 0).unwrap();
        assert_eq!(p.sort_mode, SortMode::Alpha);
    }

    // ---- extended_search ---------------------------------------------------

    #[test]
    fn test_extended_search_finds_nested_files() {
        let (mut p, dir) = make_provider();
        let sub = dir.path().join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("deep.txt"), b"").unwrap();
        p.set_current_path(dir.path().to_str().unwrap());
        let results = p.collect_extended_search_items().unwrap_or_default();
        assert!(results.iter().any(|r| r.label.contains("deep.txt")));
    }

    /// Everything the threaded walk hands over, run here on the test's thread.
    fn walked(p: &FilebrowserProvider) -> Vec<SearchResult> {
        let walk = p.extended_search().expect("a folder has a walk");
        let mut out = Vec::new();
        let saw_everything = walk(&mut |item| {
            out.push(item);
            true
        });
        assert!(saw_everything, "a small folder is walked whole");
        out
    }

    fn nav_paths(results: &[SearchResult]) -> Vec<String> {
        results.iter().map(|r| r.nav_path.clone()).collect()
    }

    /// Nearest first: the whole of a level before anything below it, in the
    /// listing's order, each with the path Enter walks and its breadcrumb.
    #[test]
    fn test_threaded_search_is_breadth_first_with_paths_and_breadcrumbs() {
        let (p, dir) = make_provider();
        let root = dir.path();
        std::fs::create_dir_all(root.join("b/inner")).unwrap();
        std::fs::write(root.join("b/inner/deep.txt"), b"").unwrap();
        std::fs::write(root.join("a.txt"), b"").unwrap();
        std::fs::write(root.join("c.txt"), b"").unwrap();

        let results = walked(&p);
        let rel: Vec<String> = nav_paths(&results)
            .iter()
            .map(|n| n.strip_prefix(root.to_str().unwrap()).unwrap().to_owned())
            .collect();
        // Native paths, which the app goes to on Enter: `\` on Windows.
        let native = |p: &str| p.replace('/', std::path::MAIN_SEPARATOR_STR);
        assert_eq!(
            rel,
            ["/a.txt", "/b", "/c.txt", "/b/inner", "/b/inner/deep.txt"].map(native)
        );
        let deep = results.last().unwrap();
        assert_eq!(deep.label, "- deep.txt");
        assert_eq!(deep.breadcrumb, "b > inner > ");
        assert_eq!(results[1].label, "+ b");
        assert_eq!(results[1].breadcrumb, "");
    }

    /// `node_modules` and a tagged cache (Rust's `target/`) are listed, so the
    /// user can still find them, but what is inside is left out.
    #[test]
    fn test_threaded_search_does_not_go_into_dependencies_or_caches() {
        let (p, dir) = make_provider();
        let root = dir.path();
        std::fs::create_dir_all(root.join("node_modules/left")).unwrap();
        std::fs::create_dir_all(root.join("target/debug")).unwrap();
        std::fs::write(root.join("target/CACHEDIR.TAG"), b"Signature: x").unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        std::fs::write(root.join("src/main.rs"), b"").unwrap();

        let labels: Vec<String> = walked(&p).into_iter().map(|r| r.label).collect();
        assert!(labels.contains(&"+ node_modules".to_owned()));
        assert!(labels.contains(&"+ target".to_owned()));
        assert!(labels.contains(&"- main.rs".to_owned()));
        assert!(!labels.contains(&"+ left".to_owned()), "{labels:?}");
        assert!(!labels.contains(&"+ debug".to_owned()), "{labels:?}");
        assert!(!labels.contains(&"- CACHEDIR.TAG".to_owned()), "{labels:?}");
    }

    /// Searching from inside a cache folder still searches it: only a cache
    /// met on the way down is skipped.
    #[test]
    fn test_threaded_search_from_inside_a_cache_searches_it() {
        let (p, dir) = make_provider();
        std::fs::write(dir.path().join("CACHEDIR.TAG"), b"Signature: x").unwrap();
        std::fs::write(dir.path().join("build.log"), b"").unwrap();
        let labels: Vec<String> = walked(&p).into_iter().map(|r| r.label).collect();
        assert!(labels.contains(&"- build.log".to_owned()), "{labels:?}");
    }

    /// The walk returns as soon as the app no longer wants more.
    #[test]
    fn test_threaded_search_stops_when_told() {
        let (p, dir) = make_provider();
        for i in 0..20 {
            std::fs::write(dir.path().join(format!("f{i}")), b"").unwrap();
        }
        let walk = p.extended_search().unwrap();
        let mut seen = 0;
        let saw_everything = walk(&mut |_| {
            seen += 1;
            seen < 3
        });
        assert_eq!(seen, 3);
        // Not the budget: the user left, and that is not news to them.
        assert!(saw_everything);
    }

    /// A walk the budget stops says so, so the user is told the results are
    /// incomplete.
    #[test]
    fn test_threaded_search_says_when_its_budget_stopped_it() {
        let (p, dir) = make_provider();
        for i in 0..5 {
            std::fs::write(dir.path().join(format!("f{i}")), b"").unwrap();
        }
        let mut seen = 0;
        let saw_everything = p
            .search_walk()
            .unwrap()
            .run(Duration::from_secs(30), 3, &mut |_| {
                seen += 1;
                true
            });
        assert_eq!(seen, 3);
        assert!(!saw_everything);
        let saw_everything = p
            .search_walk()
            .unwrap()
            .run(Duration::ZERO, 100, &mut |_| true);
        assert!(!saw_everything, "out of time before the first folder");
    }

    /// The walk agrees with the listing about hidden entries.
    #[test]
    fn test_threaded_search_skips_hidden_unless_shown() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join(".git")).unwrap();
        std::fs::write(dir.path().join(".git/config"), b"").unwrap();
        std::fs::write(dir.path().join("visible.txt"), b"").unwrap();
        let labels: Vec<String> = walked(&p).into_iter().map(|r| r.label).collect();
        assert_eq!(labels, ["- visible.txt"]);

        p.handle_command("show/hide hidden files", "", 0).unwrap();
        let labels: Vec<String> = walked(&p).into_iter().map(|r| r.label).collect();
        assert!(labels.contains(&"+ .git".to_owned()), "{labels:?}");
        assert!(labels.contains(&"- config".to_owned()), "{labels:?}");
    }

    /// A link to a folder is listed but not followed: a link back up would
    /// otherwise walk in circles, and the folder is found where it really is.
    #[cfg(unix)]
    #[test]
    fn test_threaded_search_does_not_follow_symlinks() {
        let (p, dir) = make_provider();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("only-once.txt"), b"").unwrap();
        std::os::unix::fs::symlink(&real, dir.path().join("link")).unwrap();
        std::os::unix::fs::symlink(dir.path(), real.join("up")).unwrap();

        let results = walked(&p);
        let once = results
            .iter()
            .filter(|r| r.label == "- only-once.txt")
            .count();
        assert_eq!(once, 1);
        assert!(results.iter().any(|r| r.label == "- link"));
    }

    /// The paths are the app's, not the disk's: from a folder reached through
    /// a link, Enter walks the way the user came.
    #[cfg(unix)]
    #[test]
    fn test_threaded_search_paths_follow_the_users_path() {
        let dir = TempDir::new().unwrap();
        let real = dir.path().join("real");
        std::fs::create_dir(&real).unwrap();
        std::fs::write(real.join("x.txt"), b"").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&real, &link).unwrap();
        let mut p = fb();
        p.set_current_path(link.to_str().unwrap());
        assert_eq!(
            nav_paths(&walked(&p)),
            [link.join("x.txt").to_string_lossy().into_owned()]
        );
    }

    #[test]
    fn test_extended_search_dir_prefix() {
        let (p, dir) = make_provider();
        std::fs::create_dir(dir.path().join("mydir")).unwrap();
        let results = p.collect_extended_search_items().unwrap_or_default();
        assert!(results.iter().any(|r| r.label.starts_with("+ ")));
    }

    #[test]
    fn test_extended_search_file_prefix() {
        let (p, dir) = make_provider();
        std::fs::write(dir.path().join("myfile.txt"), b"").unwrap();
        let results = p.collect_extended_search_items().unwrap_or_default();
        assert!(results.iter().any(|r| r.label.starts_with("- ")));
    }

    #[test]
    fn test_handle_command_sort_alpha() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("cherry.txt"), b"").unwrap();
        std::fs::write(dir.path().join("apple.txt"), b"").unwrap();
        std::fs::write(dir.path().join("banana.txt"), b"").unwrap();
        p.handle_command("sort alphanumerically", "", 0).unwrap();
        assert_eq!(p.sort_mode, SortMode::Alpha);
        let items = p.fetch();
        let file_labels: Vec<_> = items
            .iter()
            .filter_map(|e| e.as_str())
            .map(|s| sicompass_sdk::tags::strip_display(s).to_string())
            .collect();
        assert_eq!(file_labels, vec!["apple.txt", "banana.txt", "cherry.txt"]);
    }

    /// Linux only: macOS refuses to make such a file.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_name_that_is_not_text_is_left_out() {
        use std::os::unix::ffi::OsStrExt;
        let tmp = tempfile::tempdir().unwrap();
        std::fs::write(tmp.path().join("ok"), "").unwrap();
        let bad = std::ffi::OsStr::from_bytes(b"bad\xff");
        std::fs::write(tmp.path().join(bad), "").unwrap();
        let names: Vec<String> = collect_raw_entries(tmp.path(), &HostDesktop, false, false)
            .into_iter()
            .map(|e| e.name)
            .collect();
        assert_eq!(names, ["ok"]);
    }

    #[test]
    fn the_sort_key_orders_as_natord_does() {
        let mut names = vec![String::new()];
        for a in [
            "", "a", "B", "é", "İ", ".", "/", ":", "~", " ", "0", "00", "01", "10", "9",
        ] {
            for b in ["", "b", "A", " ", "-", "0", "05", "5", "12", "120", "日"] {
                for c in ["", "1", "02", "20", " 3", "z", "Z"] {
                    names.push(format!("{a}{b}{c}"));
                }
            }
        }
        for x in &names {
            for y in &names {
                assert_eq!(
                    natural_key(x).cmp(&natural_key(y)),
                    natord::compare_ignore_case(x, y),
                    "{x:?} and {y:?}"
                );
            }
        }
    }

    #[test]
    fn test_sort_alpha_natural_order() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("file10.txt"), b"").unwrap();
        std::fs::write(dir.path().join("file2.txt"), b"").unwrap();
        std::fs::write(dir.path().join("file1.txt"), b"").unwrap();
        p.handle_command("sort alphanumerically", "", 0).unwrap();
        let items = p.fetch();
        let file_labels: Vec<_> = items
            .iter()
            .filter_map(|e| e.as_str())
            .map(|s| sicompass_sdk::tags::strip_display(s).to_string())
            .collect();
        assert_eq!(
            file_labels,
            vec!["file1.txt", "file2.txt", "file10.txt"],
            "natural sort should order file2 before file10"
        );
    }

    fn names(p: &mut FilebrowserProvider) -> Vec<String> {
        p.fetch()
            .iter()
            .map(|e| match e {
                FfonElement::Str(s) => s.clone(),
                FfonElement::Obj(o) => o.key.clone(),
            })
            .map(|s| sicompass_sdk::tags::strip_display(&s).to_string())
            .collect()
    }

    /// Newest first, and back again.
    #[test]
    fn sort_chronologically_lists_the_newest_first() {
        let (mut p, dir) = make_provider();
        let now = SystemTime::now();
        for (name, days_ago) in [("apple.txt", 1u64), ("banana.txt", 3), ("cherry.txt", 2)] {
            let path = dir.path().join(name);
            std::fs::File::create(&path)
                .unwrap()
                .set_modified(now - Duration::from_secs(days_ago * 86_400))
                .unwrap();
        }
        p.handle_command("sort chronologically", "", 0).unwrap();
        assert_eq!(names(&mut p), ["apple.txt", "cherry.txt", "banana.txt"]);
        p.handle_command("sort alphanumerically", "", 0).unwrap();
        assert_eq!(names(&mut p), ["apple.txt", "banana.txt", "cherry.txt"]);
    }

    /// Hidden files are a dot prefix everywhere, and on Windows also the
    /// system's hidden attribute, which nearly every hidden file there has.
    #[test]
    fn show_hidden_files_shows_what_the_system_hides() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join(".dotfile"), b"").unwrap();
        std::fs::write(dir.path().join("plain.txt"), b"").unwrap();
        #[cfg(windows)]
        {
            let marked = dir.path().join("desktop.ini");
            std::fs::write(&marked, b"").unwrap();
            let ok = std::process::Command::new("attrib")
                .arg("+h")
                .arg(&marked)
                .status()
                .unwrap()
                .success();
            assert!(ok, "attrib +h");
        }
        assert_eq!(names(&mut p), ["plain.txt"]);
        p.handle_command("show/hide hidden files", "", 0).unwrap();
        let mut shown = names(&mut p);
        shown.sort();
        let mut want = vec![".dotfile", "plain.txt"];
        if cfg!(windows) {
            want.push("desktop.ini");
        }
        want.sort();
        assert_eq!(shown, want);
    }

    /// An application that cannot open the file says why, instead of the
    /// command ending in silence.
    #[test]
    fn open_with_that_fails_says_why() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("x.txt"), b"x").unwrap();
        let row = row_of(&mut p, "x.txt");
        p.handle_command("open file with", &row, 0).unwrap();
        assert!(!p.execute_command("open file with", "not-an-app"));
        let error = p.take_error().expect("a reason");
        assert!(error.contains("x.txt"), "{error}");
        assert!(error.contains("not an installed application"), "{error}");
    }

    #[test]
    fn test_handle_command_unknown() {
        let (mut p, _dir) = make_provider();
        let result = p.handle_command("nonexistent command", "", 0).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_extended_search_empty_dir() {
        let (mut p, dir) = make_provider();
        p.set_current_path(dir.path().to_str().unwrap());
        let results = p.collect_extended_search_items().unwrap_or_default();
        assert_eq!(results.len(), 0);
    }

    #[test]
    fn test_extended_search_flat_files() {
        let (p, dir) = make_provider();
        std::fs::write(dir.path().join("alpha.txt"), b"").unwrap();
        std::fs::write(dir.path().join("beta.txt"), b"").unwrap();
        std::fs::write(dir.path().join("gamma.txt"), b"").unwrap();
        let results = p.collect_extended_search_items().unwrap_or_default();
        assert_eq!(results.len(), 3);
        for item in &results {
            assert!(
                item.label.starts_with("- "),
                "flat files should have '- ' prefix"
            );
            assert_eq!(
                item.breadcrumb, "",
                "flat files should have empty breadcrumb"
            );
            assert!(item.nav_path.contains(dir.path().to_str().unwrap()));
        }
    }

    #[test]
    fn test_get_command_list_items_non_open_with() {
        let (p, _dir) = make_provider();
        let items = p.command_list_items("create directory");
        assert!(items.is_empty());
    }

    #[test]
    fn test_execute_command_unknown() {
        let (mut p, _dir) = make_provider();
        let result = p.execute_command("nonexistent", "anything");
        assert!(!result);
    }

    #[test]
    #[cfg(unix)]
    fn test_extended_search_symlink_not_followed() {
        let (p, dir) = make_provider();
        // Create a symlink pointing back to the root dir (circular)
        let link_path = dir.path().join("loop");
        std::os::unix::fs::symlink(dir.path(), &link_path).unwrap();
        // Also create a regular file
        std::fs::write(dir.path().join("regular.txt"), b"").unwrap();
        let results = p.collect_extended_search_items().unwrap_or_default();
        // Should find: loop (as non-dir via symlink_metadata) + regular.txt = 2
        assert_eq!(results.len(), 2, "symlink should not be traversed as dir");
        let loop_item = results.iter().find(|r| r.label.contains("loop"));
        assert!(loop_item.is_some(), "loop symlink should appear in results");
        assert!(
            loop_item.unwrap().label.starts_with("- "),
            "symlink should show as file, not dir"
        );
    }

    // ---- additional coverage to match C test suite -------------------------

    #[test]
    fn test_create_file_already_exists() {
        // Creating an already-existing file should not crash; file still exists.
        let (mut p, dir) = make_provider();
        p.create_file("existing.txt");
        p.create_file("existing.txt"); // second call — should not panic
        assert!(dir.path().join("existing.txt").exists());
    }

    #[test]
    fn test_fetch_nonexistent_path_returns_only_meta() {
        let mut p = fb();
        p.set_current_path("/nonexistent/path/xyz/abc");
        let items = p.fetch();
        // On a nonexistent path the listing is empty
        assert_eq!(items.len(), 0);
    }

    #[test]
    fn test_rename_nonexistent_returns_false() {
        let (mut p, _dir) = make_provider();
        let result = p.commit_edit("<input>nonexistent.txt</input>", "<input>new.txt</input>");
        assert!(!result);
    }

    #[test]
    fn test_rename_directory() {
        let (mut p, dir) = make_provider();
        std::fs::create_dir(dir.path().join("olddir")).unwrap();
        let ok = p.commit_edit("<input>olddir</input>", "<input>newdir</input>");
        assert!(ok);
        assert!(!dir.path().join("olddir").exists());
        assert!(dir.path().join("newdir").exists());
    }

    #[test]
    fn test_delete_nonexistent_returns_false() {
        let (mut p, _dir) = make_provider();
        assert!(!p.delete_item("<input>nonexistent_xyz</input>"));
    }

    #[test]
    #[cfg(unix)]
    fn test_copy_directory() {
        let (mut p, dir) = make_provider();
        let src = dir.path().join("srcdir");
        std::fs::create_dir(&src).unwrap();
        std::fs::write(src.join("inner.txt"), b"data").unwrap();
        let src_str = dir.path().to_str().unwrap();
        assert!(p.copy_item(src_str, "srcdir", src_str, "cpdir"));
        assert!(dir.path().join("cpdir").is_dir());
        assert!(dir.path().join("cpdir/inner.txt").exists());
    }

    #[test]
    fn test_fetch_special_chars_in_filename() {
        // Files with spaces and dashes should not crash the listing.
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("hello world.txt"), b"").unwrap();
        std::fs::write(dir.path().join("file-with-dashes.txt"), b"").unwrap();
        let items = p.fetch();
        assert_eq!(items.len(), 2);
    }

    #[test]
    fn test_get_commands_returns_eight() {
        let p = fb();
        let cmds = p.commands();
        assert_eq!(cmds.len(), 8);
        assert!(cmds.contains(&"create directory".to_string()));
        assert!(cmds.contains(&"create file".to_string()));
        assert!(cmds.contains(&"open file with".to_string()));
        assert!(cmds.contains(&"show/hide properties".to_string()));
        assert!(cmds.contains(&"show/hide hidden files".to_string()));
        assert!(cmds.contains(&"sort alphanumerically".to_string()));
        assert!(cmds.contains(&"sort chronologically".to_string()));
        assert!(cmds.contains(&"trash mode".to_string()));
    }

    #[test]
    fn test_provider_path_starts_at_root() {
        // On non-Windows, the initial path is "/".
        #[cfg(not(windows))]
        {
            let p = fb();
            assert_eq!(p.current_path(), "/");
        }
    }

    // ---- chrono sort ordering ----------------------------------------------

    #[test]
    #[cfg(unix)]
    fn test_list_directory_chrono_sort() {
        use std::time::{Duration, UNIX_EPOCH};
        let (mut p, dir) = make_provider();

        // Create three files with distinct mtime set via FileTimes
        let make_file_at = |name: &str, secs: u64| {
            let path = dir.path().join(name);
            std::fs::write(&path, b"").unwrap();
            let mtime = UNIX_EPOCH + Duration::from_secs(secs);
            let ft = std::fs::FileTimes::new().set_modified(mtime);
            let f = std::fs::OpenOptions::new().write(true).open(&path).unwrap();
            f.set_times(ft).unwrap();
        };
        make_file_at("oldest.txt", 1_000_000);
        make_file_at("middle.txt", 2_000_000);
        make_file_at("newest.txt", 3_000_000);

        p.sort_mode = SortMode::Chrono;
        let items = p.fetch();
        let names: Vec<String> = items
            .iter()
            .filter_map(|e| e.as_str())
            .map(|s| tags::strip_display(s).to_string())
            .collect();
        assert_eq!(
            names[0], "newest.txt",
            "newest should come first in chrono sort, got: {:?}",
            names
        );
        assert_eq!(names[1], "middle.txt");
        assert_eq!(names[2], "oldest.txt");
    }

    // ---- executables always shown ------------------------------------------

    #[test]
    #[cfg(unix)]
    fn test_fetch_executable_always_shown() {
        use std::os::unix::fs::PermissionsExt;
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("script.sh"), b"#!/bin/sh").unwrap();
        std::fs::set_permissions(
            dir.path().join("script.sh"),
            std::fs::Permissions::from_mode(0o755),
        )
        .unwrap();
        std::fs::write(dir.path().join("data.txt"), b"").unwrap();

        // Rust filebrowser always shows executables — no separate "commands mode"
        let items = p.fetch();
        // Should have script.sh + data.txt = 2 entries
        assert_eq!(items.len(), 2, "expected 2 files, got {}", items.len());
    }

    #[test]
    #[cfg(unix)]
    fn test_fetch_symlink_appears_in_listing() {
        let (mut p, dir) = make_provider();
        let target = dir.path().join("real.txt");
        std::fs::write(&target, b"content").unwrap();
        let link = dir.path().join("link.txt");
        std::os::unix::fs::symlink(&target, &link).unwrap();
        let items = p.fetch();
        // Should have real.txt + link.txt = 2 entries
        assert_eq!(items.len(), 2);
        let names: Vec<_> = items
            .iter()
            .filter_map(|e| e.as_str())
            .map(|s| tags::strip_display(s).to_string())
            .collect();
        assert!(names.contains(&"link.txt".to_string()));
    }

    /// Every path handed to the app has to be absolute: `real_path` in
    /// sicompass's plugin host refuses anything else outright, and a delete is
    /// the app's to carry out.
    ///
    /// It is a test of its own because the way it broke was invisible here:
    /// `dir()` resolves the folder through `sicompass_sdk::fs_links`, which on
    /// Windows threw the drive away (`C:\dir\new.txt` came back as
    /// `\dir\new.txt`). Creating still worked, because the OS fills in the
    /// drive the process happens to be on, so the first sign of it was a file
    /// the user had just made and could not delete.
    #[test]
    fn a_delete_names_an_absolute_path() {
        let tmp = tempfile::TempDir::new().unwrap();
        assert!(tmp.path().is_absolute(), "the fixture itself is absolute");

        let desktop = FakeDesktop::default();
        let mut p = fb_on(&desktop);
        p.set_current_path(tmp.path().to_str().unwrap());

        // Made through the provider, the way the user makes one.
        assert!(p.commit_edit("", "new.txt"), "{:?}", p.take_error());
        assert!(tmp.path().join("new.txt").exists(), "created on disk");
        assert!(
            p.delete_item("<input>new.txt</input>"),
            "{:?}",
            p.take_error()
        );

        let trashed = desktop.0.borrow().items[0].0.clone();
        assert!(
            trashed.is_absolute(),
            "the app would refuse `{}` as not absolute",
            trashed.display()
        );
        assert_eq!(trashed, tmp.path().join("new.txt"));
    }

    // -- Undoable delete: a ProviderOp carrying the snapshot ----------------

    fn snapshot_of(entry: &ProviderOp) -> FsSideEffect {
        assert_eq!(entry.command, OP_DELETE);
        decode_side_effect(entry).expect("the payload decodes")
    }

    #[test]
    fn delete_item_records_an_undo_with_the_file_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("doomed.txt");
        std::fs::write(&target, b"important content").unwrap();

        let mut p = fb();
        p.set_current_path(tmp.path().to_str().unwrap());
        assert!(p.delete_item("doomed.txt"));

        let entries = p.take_timeline_entries();
        assert_eq!(entries.len(), 1);
        assert!(
            entries[0].label.contains("doomed.txt"),
            "{}",
            entries[0].label
        );
        match snapshot_of(&entries[0]) {
            FsSideEffect::TrashedFile {
                content_snapshot,
                original_path,
            } => {
                assert_eq!(content_snapshot, b"important content");
                assert_eq!(original_path, target);
            }
            other => panic!("expected TrashedFile, got {other:?}"),
        }
    }

    #[test]
    fn undo_restores_a_deleted_file_from_its_snapshot() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("doomed.txt");
        std::fs::write(&target, b"restore me").unwrap();

        let desktop = FakeDesktop::default();
        let mut p = fb_on(&desktop);
        p.set_current_path(tmp.path().to_str().unwrap());
        assert!(p.delete_item("doomed.txt"));
        assert!(!target.exists(), "file is gone from disk");

        let entries = p.take_timeline_entries();
        p.undo(&entries[0]).unwrap();
        assert_eq!(std::fs::read(&target).unwrap(), b"restore me");
        assert!(
            desktop.0.borrow().restores.is_empty(),
            "a snapshot never needs the trash"
        );
    }

    #[test]
    fn undo_restores_a_deleted_directory_tree() {
        let tmp = tempfile::TempDir::new().unwrap();
        let dir = tmp.path().join("a");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("inner.txt"), b"nested").unwrap();
        let sub = dir.join("sub");
        std::fs::create_dir(&sub).unwrap();
        std::fs::write(sub.join("deep.txt"), b"deeper").unwrap();

        let mut p = fb();
        p.set_current_path(tmp.path().to_str().unwrap());
        assert!(p.delete_item("a"));
        assert!(!dir.exists());

        let entries = p.take_timeline_entries();
        p.undo(&entries[0]).unwrap();
        assert!(dir.is_dir());
        assert_eq!(std::fs::read(dir.join("inner.txt")).unwrap(), b"nested");
        assert_eq!(std::fs::read(sub.join("deep.txt")).unwrap(), b"deeper");
    }

    /// Too large to snapshot: the undo asks the trash (`desktop.restore`), and
    /// where the trash cannot restore (macOS) it says so and names the file.
    #[test]
    fn undo_of_an_oversized_delete_restores_it_from_the_trash() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("huge.bin");
        let big = vec![7u8; (TRASH_SNAPSHOT_LIMIT_BYTES + 1024) as usize];
        std::fs::write(&target, &big).unwrap();

        let desktop = FakeDesktop::default();
        let mut p = fb_on(&desktop);
        p.set_current_path(tmp.path().to_str().unwrap());
        assert!(p.delete_item("huge.bin"));
        assert!(!target.exists(), "oversized file is gone from disk");

        let entries = p.take_timeline_entries();
        assert!(
            matches!(snapshot_of(&entries[0]), FsSideEffect::RenameOnly { .. }),
            "an oversized delete keeps no snapshot"
        );
        assert!(
            entries[0].payload.len() < 4096,
            "and its undo payload stays small"
        );

        p.undo(&entries[0]).unwrap();
        assert_eq!(desktop.0.borrow().restores, vec![target.clone()]);
        assert_eq!(std::fs::read(&target).unwrap(), big);

        // Again, on a trash that cannot restore.
        assert!(p.delete_item("huge.bin"));
        desktop.0.borrow_mut().refuse_restore = Some("unsupported here".to_owned());
        let entries = p.take_timeline_entries();
        let err = p.undo(&entries[0]).unwrap_err();
        assert!(
            err.contains("huge.bin") && err.contains("unsupported here"),
            "{err}"
        );
        assert!(!target.exists(), "it stays in the trash");
    }

    #[test]
    fn redo_moves_the_file_to_the_trash_again() {
        let tmp = tempfile::TempDir::new().unwrap();
        let target = tmp.path().join("doomed.txt");
        std::fs::write(&target, b"x").unwrap();

        let desktop = FakeDesktop::default();
        let mut p = fb_on(&desktop);
        p.set_current_path(tmp.path().to_str().unwrap());
        assert!(p.delete_item("doomed.txt"));
        let entries = p.take_timeline_entries();
        p.undo(&entries[0]).unwrap();
        assert!(target.exists());

        // From somewhere else: the recorded path is used, not the cursor's.
        p.set_current_path("/");
        p.redo(&entries[0]).unwrap();
        assert!(!target.exists(), "redo deletes again");
        assert_eq!(desktop.0.borrow().items.len(), 2);
    }

    /// Only this plugin's own deletes are undone; anything else on the tab's
    /// timeline is left alone.
    #[test]
    fn an_entry_that_is_not_a_delete_is_ignored() {
        let mut p = fb();
        let other = ProviderOp {
            command: "something-else".to_owned(),
            payload: sicompass_sdk::plugin::encode_one(&FfonElement::Str("x".into())),
            label: "x".to_owned(),
        };
        assert!(p.undo(&other).is_ok());
        assert!(p.redo(&other).is_ok());
    }

    // ---- property formatting ----------------------------------------------

    #[test]
    fn test_format_properties_permission_string() {
        let mk = |mode: u32| RawEntry {
            name: "x".into(),
            mtime: SystemTime::UNIX_EPOCH,
            is_dir: false,
            hidden: false,
            size: 0,
            stat: Some(Stat {
                mode: Some(mode),
                links: Some(1),
                owner: Some("nico".into()),
                group: Some("users".into()),
                utc_offset: 0,
            }),
        };
        let dir = format_properties(&mk(0o040_755));
        assert!(dir.starts_with("drwxr-xr-x "), "got: {dir}");
        assert!(
            dir.contains(" nico ") && dir.contains(" users "),
            "got: {dir}"
        );

        let file = format_properties(&mk(0o100_644));
        assert!(file.starts_with("-rw-r--r-- "), "got: {file}");

        let link = format_properties(&mk(0o120_777));
        assert!(link.starts_with("lrwxrwxrwx "), "got: {link}");

        // Where the OS gives no mode (Windows): size and date only.
        let bare = format_properties(&RawEntry {
            stat: None,
            ..mk(0)
        });
        assert!(
            bare.trim_start().starts_with('0') && !bare.contains("rw"),
            "got: {bare}"
        );
    }

    /// `ls -l`'s two date forms, in local time at the file's own UTC offset.
    #[test]
    fn dates_read_like_ls_in_local_time() {
        let may_31_noon_utc = 1_748_692_800; // 2025-05-31 12:00:00 UTC
        let now = may_31_noon_utc + 86_400;
        assert_eq!(ls_date(may_31_noon_utc, 0, now), "May 31 12:00");
        assert_eq!(ls_date(may_31_noon_utc, 7200, now), "May 31 14:00");
        assert_eq!(ls_date(may_31_noon_utc, -13 * 3600, now), "May 30 23:00");
        let a_year_later = may_31_noon_utc + 365 * 86_400;
        assert_eq!(ls_date(may_31_noon_utc, 0, a_year_later), "May 31  2025");
        assert_eq!(ls_date(1_738_368_000, 0, now), "Feb  1 00:00", "day padded");
    }

    #[test]
    fn test_handle_command_open_with_directory_error() {
        let (mut p, _dir) = make_provider();
        // element_type 1 = FFON_OBJECT (directory)
        let err = p
            .handle_command("open file with", "<input>somedir</input>", 1)
            .unwrap_err();
        assert!(
            err.contains("directory"),
            "error should mention directory: {err}"
        );
    }

    /// The applications are the app's, and the choice goes back to it with
    /// the file the command was started on.
    #[test]
    fn open_file_with_lists_the_hosts_applications_and_opens_with_one() {
        let desktop = FakeDesktop::default();
        desktop.0.borrow_mut().apps = vec![App {
            name: "Text Editor".into(),
            id: "gedit".into(),
        }];
        let dir = TempDir::new().unwrap();
        std::fs::write(dir.path().join("test.txt"), b"content").unwrap();
        let mut p = fb_on(&desktop);
        p.set_current_path(dir.path().to_str().unwrap());

        p.handle_command("open file with", "<input>test.txt</input>", 0)
            .unwrap();
        let items = p.command_list_items("open file with");
        assert_eq!(items.len(), 1);
        assert_eq!(
            (items[0].label.as_str(), items[0].data.as_str()),
            ("Text Editor", "gedit")
        );
        assert!(p.execute_command("open file with", "gedit"));
        // `canonicalize` for the symlinks along the way, which is the point on
        // macOS (`/tmp` is `/private/tmp`). On Windows it also returns the
        // verbatim form (`\\?\C:\…`), which `fs_links::resolve` never produces
        // and the shell APIs behind `open_with` do not take, so that prefix is
        // the one difference to undo.
        let expected = dir.path().canonicalize().unwrap();
        #[cfg(windows)]
        let expected = PathBuf::from(expected.to_string_lossy().trim_start_matches(r"\\?\"));
        assert_eq!(
            desktop.0.borrow().opened,
            vec![("gedit".to_owned(), expected.join("test.txt"))]
        );
    }

    #[test]
    fn test_execute_command_open_with_no_path_returns_false() {
        // Without first calling handle_command to set the path, execute should return false.
        let (mut p, _dir) = make_provider();
        assert!(
            !p.execute_command("open file with", "firefox"),
            "execute_command should return false when no path is set"
        );
    }

    // --- markup: `plugin.json` asks for it, so every name is this plugin's to escape ---

    /// Names a filesystem can hold that would read as tags. A name cannot hold a
    /// `/`, so `<input>y</input>` itself cannot be one: see
    /// `a_typed_name_with_a_whole_tag_in_it_is_refused_as_a_path`.
    const ODD_NAMES: [&str; 6] = [
        "<b>x.txt",
        "<style>li { color: red }",
        "<input>y",
        "<src=3>z",
        r"a\<b",
        r"ends in a backslash\",
    ];

    fn key(e: &FfonElement) -> &str {
        match e {
            FfonElement::Str(s) => s,
            FfonElement::Obj(o) => &o.key,
        }
    }

    /// The row showing `name`, as the plugin wrote it.
    fn row_of(p: &mut FilebrowserProvider, name: &str) -> String {
        let items = p.fetch();
        let row = items
            .iter()
            .map(key)
            .find(|k| tags::strip_display(k) == name);
        row.unwrap_or_else(|| panic!("no row shows {name:?}"))
            .to_owned()
    }

    /// What the app sends as `old`: the inside of the row's `<input>`.
    // Only the tests of names Windows cannot hold use it.
    #[cfg(unix)]
    fn old_of(row: &str) -> String {
        tags::extract_input(row).expect("every row has an input")
    }

    #[test]
    fn the_manifest_asks_for_markup() {
        assert!(include_str!("../plugin.json").contains(r#""markup": true"#));
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_name_that_looks_like_a_tag_is_shown_as_it_is() {
        for name in ODD_NAMES {
            let (mut p, dir) = make_provider();
            std::fs::write(dir.path().join(name), b"x").unwrap();
            let row = row_of(&mut p, name);
            assert!(!sicompass_sdk::markup::has_markup(&row), "{row}");
            assert_eq!(sicompass_sdk::markup::plain(&row), row, "nothing to lower");
            assert_eq!(sicompass_sdk::markup::style_sheet(&row), None, "{row}");
            assert_eq!(entry_name(&row), name);
        }
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_folder_row_that_looks_like_a_tag_is_shown_as_it_is() {
        for name in ODD_NAMES {
            let (mut p, dir) = make_provider();
            std::fs::create_dir(dir.path().join(name)).unwrap();
            let row = row_of(&mut p, name);
            assert!(!sicompass_sdk::markup::has_markup(&row), "{row}");
        }
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn the_properties_prefix_does_not_get_in_the_way_of_a_name() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("<b>x.txt"), b"x").unwrap();
        p.handle_command("show/hide properties", "", 0).unwrap();
        let items = p.fetch();
        let row = key(&items[0]).to_owned();
        assert!(!sicompass_sdk::markup::has_markup(&row), "{row}");
        assert_eq!(entry_name(&row), "<b>x.txt");
        assert!(p.delete_item(&row));
        assert!(!dir.path().join("<b>x.txt").exists());
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_rename_finds_the_real_file_and_gives_it_the_typed_name() {
        for name in ODD_NAMES {
            let (mut p, dir) = make_provider();
            std::fs::write(dir.path().join(name), b"kept").unwrap();

            let row = row_of(&mut p, name);
            assert!(p.commit_edit(&old_of(&row), "plain.txt"), "from {name:?}");
            assert!(!dir.path().join(name).exists(), "{name:?}");
            assert_eq!(
                std::fs::read(dir.path().join("plain.txt")).unwrap(),
                b"kept"
            );

            // And back, typed: the name on disk is what was typed, no backslash added.
            let row = row_of(&mut p, "plain.txt");
            assert!(p.commit_edit(&old_of(&row), name), "to {name:?}");
            assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), b"kept");
            row_of(&mut p, name);
        }
    }

    /// An undo replays the two rows whole, both escaped.
    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn an_undo_of_a_rename_reads_both_rows() {
        for name in ODD_NAMES {
            let (mut p, dir) = make_provider();
            std::fs::write(dir.path().join(name), b"kept").unwrap();
            let before = row_of(&mut p, name);
            assert!(p.commit_edit(&old_of(&before), "after.txt"));
            let after = row_of(&mut p, "after.txt");
            assert!(p.commit_edit(&after, &before), "undo to {name:?}");
            assert_eq!(std::fs::read(dir.path().join(name)).unwrap(), b"kept");
            assert!(p.commit_edit(&before, &after), "redo from {name:?}");
            assert_eq!(
                std::fs::read(dir.path().join("after.txt")).unwrap(),
                b"kept"
            );
        }
    }

    /// Before, `strip_display` read `new`: `<input>y</input>` named a file `y`.
    #[test]
    fn a_typed_name_with_a_whole_tag_in_it_is_refused_as_a_path() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("kept.txt"), b"x").unwrap();
        assert!(!p.commit_edit("kept.txt", "<input>y</input>"));
        assert!(p.take_error().is_some(), "the system's refusal is told");
        assert!(dir.path().join("kept.txt").exists());
        assert!(!dir.path().join("y").exists());
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_new_file_or_folder_takes_the_typed_name_as_it_is() {
        let (mut p, dir) = make_provider();
        assert!(p.commit_edit("", "<input>y"));
        assert!(dir.path().join("<input>y").is_file());
        assert!(p.commit_edit("", r"a\<b"));
        assert!(dir.path().join(r"a\<b").is_file());
        assert!(p.commit_edit("", "<b>dir:"));
        assert!(dir.path().join("<b>dir").is_dir());
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_delete_finds_the_real_file_from_its_row_and_from_its_name() {
        for name in ODD_NAMES {
            let (mut p, dir) = make_provider();
            // The row, as the structural delete sends it.
            std::fs::write(dir.path().join(name), b"x").unwrap();
            let row = row_of(&mut p, name);
            assert!(p.delete_item(&row), "row of {name:?}");
            assert!(!dir.path().join(name).exists(), "row of {name:?}");
            // The bare name, as cut sends it after `strip_display`.
            std::fs::write(dir.path().join(name), b"x").unwrap();
            assert!(p.delete_item(name), "name {name:?}");
            assert!(!dir.path().join(name).exists(), "name {name:?}");
        }
    }

    /// Cut sends `<input>y` bare. Read as a row that is `y`, another file.
    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_bare_name_that_reads_like_a_row_does_not_delete_another_file() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("<input>y"), b"x").unwrap();
        std::fs::write(dir.path().join("y"), b"x").unwrap();
        assert!(p.delete_item("<input>y"));
        assert!(!dir.path().join("<input>y").exists());
        assert!(dir.path().join("y").exists());
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn opening_a_row_enters_the_real_folder() {
        for name in ODD_NAMES {
            let (mut p, dir) = make_provider();
            std::fs::create_dir(dir.path().join(name)).unwrap();
            std::fs::write(dir.path().join(name).join("inside.txt"), b"x").unwrap();
            let row = row_of(&mut p, name);
            // Right sends the inside of the `<input>` (`nav_segment`), anything else
            // the text of the row. Either is the same folder.
            for segment in [old_of(&row), tags::strip_display(&row)] {
                p.push_path(&segment);
                assert_eq!(
                    p.current_path(),
                    dir.path().join(name).to_str().unwrap(),
                    "{segment:?}"
                );
                assert_eq!(
                    tags::strip_display(key(&p.fetch()[0])),
                    "inside.txt",
                    "{segment:?}"
                );
                p.pop_path();
            }
        }
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_copy_takes_the_bare_names_it_is_given() {
        for name in ODD_NAMES {
            let (mut p, src) = make_provider();
            let dest = TempDir::new().unwrap();
            std::fs::write(src.path().join(name), b"kept").unwrap();
            assert!(p.copy_item(
                src.path().to_str().unwrap(),
                name,
                dest.path().to_str().unwrap(),
                name
            ));
            assert_eq!(std::fs::read(dest.path().join(name)).unwrap(), b"kept");
        }
    }

    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn open_with_finds_the_real_file() {
        let (mut p, dir) = make_provider();
        std::fs::write(dir.path().join("<b>x.txt"), b"x").unwrap();
        let row = row_of(&mut p, "<b>x.txt");
        p.handle_command("open file with", &row, 0).unwrap();
        assert_eq!(p.open_with_path, Some(dir.path().join("<b>x.txt")));
    }

    #[test]
    fn unescape_undoes_escape_and_leaves_other_text_alone() {
        for text in ODD_NAMES {
            assert_eq!(unescape(&tags::escape(text)), text);
        }
        assert_eq!(unescape(r"C:\notes"), r"C:\notes");
        assert_eq!(unescape("plain"), "plain");
    }

    /// `tags::has_input` does not see the `</input>` right after a backslash, so
    /// the app offers no edit on a name that ends in one. The plugin's half works
    /// (`a_rename_finds_the_real_file_and_gives_it_the_typed_name`), the row is
    /// shown right, and Right and delete find the file: only `i` does nothing.
    // A Windows file name cannot hold <, > or a backslash.
    #[cfg(unix)]
    #[test]
    fn a_name_ending_in_a_backslash_can_be_edited_in_the_app() {
        let (mut p, dir) = make_provider();
        let name = r"ends in a backslash\";
        std::fs::write(dir.path().join(name), b"x").unwrap();
        assert!(tags::has_input(&row_of(&mut p, name)));
    }
}

/// The tutorial's paragraphs about this plugin are the plugin's own:
/// `filebrowser-tutorial`, then `filebrowser-tutorial-2` and so on. The tutorial reads them
/// from the installed `locales/*.ftl`, so every language needs the same ones.
#[cfg(test)]
mod tutorial_text_tests {
    const LOCALES: [(&str, &str); 4] = [
        ("en-US", include_str!("../locales/en-US.ftl")),
        ("nl-BE", include_str!("../locales/nl-BE.ftl")),
        ("fr-BE", include_str!("../locales/fr-BE.ftl")),
        ("de-BE", include_str!("../locales/de-BE.ftl")),
    ];

    /// The plugin's name, kept apart from the `-tutorial` suffix so no
    /// half-built id appears quoted in the source.
    const NAME: &str = "filebrowser";

    fn tutorial_id(line: &str) -> Option<&str> {
        let id = line.split_once(" = ")?.0;
        let base = format!("{NAME}-tutorial");
        (id == base || id.starts_with(&format!("{base}-"))).then_some(id)
    }

    fn tutorial_ids(ftl: &str) -> Vec<&str> {
        ftl.lines().filter_map(tutorial_id).collect()
    }

    #[test]
    fn every_language_has_the_same_tutorial_leaves() {
        let en = tutorial_ids(LOCALES[0].1);
        assert_eq!(
            en,
            [
                "filebrowser-tutorial",
                "filebrowser-tutorial-2",
                "filebrowser-tutorial-3"
            ],
            "en-US's tutorial leaves"
        );
        for (locale, ftl) in &LOCALES[1..] {
            assert_eq!(tutorial_ids(ftl), en, "{locale} has drifted from en-US");
        }
    }
}
