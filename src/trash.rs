//! Trash mode: what is in the system trash, of every disk, over the folder it was opened
//! in. That folder stays the plugin's path, so nothing here ever joins the two.
//!
//! - The app lists the trash (`desktop::trashed`), and each row carries the item's own
//!   id. A row inside a trashed folder has the id of the item, `/`, and its path in it,
//!   so revert, copy and Ctrl+F's results know it wherever the user is.
//! - A link inside the trash is a row like a file. It is never entered or followed: it
//!   would lead to files that are not in the trash, and a revert would move those.
//! - Revert and delete run as a file job of the plugin's own (`FileJobRun`), so a file
//!   that has to go to another disk does not keep the app waiting. What a job works on
//!   is left out of the list, and is back in it when it failed.
//! - A revert is one `ProviderOp`. Its payload only names the revert: where each file
//!   came to be is known when the job has done it, and stays in [`Bin::reverts`].
//! - Folder sizes are counted on a thread, for [`COUNT_BUDGET`] at most.

use crate::desktop::Desktop;
use crate::localize::{self, t, t_args};
use crate::{MONTHS, SearchWalk, civil_from_days, natural_key, unescape};
use sicompass_sdk::TrashItem;
use sicompass_sdk::ffon::FfonElement;
use sicompass_sdk::file_job::{FileDesk, FileJob, FileJobRun, FileRefusal, FileStep};
use sicompass_sdk::plugin::{ExtendedSearch, ListItem, ProviderOp, SearchResult};
use sicompass_sdk::plugin_abi::{EMPTY_TRASH_COMMAND, NO_TRASH_ACCESS, REVERT_COMMAND};
use sicompass_sdk::tags;
use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

pub(crate) const TRASH_MODE_COMMAND: &str = "trash mode";
const SORT_DATE: &str = "sort by deletion date";
const SORT_NAME: &str = "sort by name";
const SORT_SIZE: &str = "sort by size";

/// The setting of the automatic clean-up, and after how long it deletes.
pub(crate) const CLEAN_SETTING: &str = "cleanTrash";
const KEEP_DAYS: i64 = 30;

/// How long the folders in the trash are counted at most.
const COUNT_BUDGET: Duration = Duration::from_secs(30);
/// The app waits this long for a job that is just starting. Most are over by then, and
/// the list it reads next is the one after it.
const SETTLE: Duration = Duration::from_millis(150);
/// How often the list is read again while a job or the counting goes on.
const REFRESH_EVERY: Duration = Duration::from_secs(1);
/// A refresh clears the app's header. What was said this short ago is said again with it.
const SAID_FOR: Duration = Duration::from_secs(8);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum SortBy {
    /// Newest first.
    #[default]
    Date,
    Name,
    /// Largest first.
    Size,
}

/// An item of the trash and the id its row has.
#[derive(Debug, Clone)]
struct Item {
    key: String,
    trash: TrashItem,
}

/// What a row stands for.
struct Place {
    item: Item,
    /// The path inside a trashed folder, empty for the item itself.
    inner: Vec<String>,
    file: PathBuf,
}

/// The bytes in a folder.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Size {
    All(u64),
    /// There was no time to see all of it.
    AtLeast(u64),
}

/// The rows of one action, from `visual_begin` to `visual_end`.
#[derive(Default)]
struct Gathered {
    revert: Vec<Reverted>,
    purge: Vec<Item>,
}

/// One file or folder of a revert.
#[derive(Debug, Clone)]
struct Reverted {
    name: String,
    key: String,
    item: TrashItem,
    /// Where it is in the trash.
    file: PathBuf,
    /// It is inside a trashed folder, the item.
    inside: bool,
    /// Where it was.
    to: PathBuf,
    now: Now,
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Now {
    InTrash,
    /// Reverted, to this path.
    Out(PathBuf),
    /// Undone: in the trash as an item of its own, that came from this path.
    TrashedFrom(PathBuf),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Goal {
    Reverted,
    Undone,
}

struct Revert {
    files: Vec<Reverted>,
    /// What the user asked for last. A job that ends with the other one is followed by
    /// one for this.
    goal: Goal,
    running: bool,
}

enum Work {
    Purge,
    Revert {
        id: String,
        toward: Goal,
        /// The file of each step, in [`Revert::files`].
        files: Vec<usize>,
        /// (the name it had, the name it has now)
        renamed: Vec<(String, String)>,
    },
}

struct Job {
    work: Work,
    run: FileJobRun,
    /// What each step is about, for a message.
    names: Vec<String>,
    /// The ids of the rows it works on.
    hides: HashSet<String>,
    finished: u32,
    failed: Vec<(String, FileRefusal)>,
}

#[derive(Default)]
pub(crate) struct Bin {
    open: bool,
    /// The id of the folder being looked into, empty for the list of the trash.
    at: String,
    sort: SortBy,
    /// As the app listed them last.
    items: Vec<Item>,
    /// Folder sizes by the item's id, with the date of the item they are of: the system
    /// can give an id again.
    sizes: HashMap<String, (Option<i64>, Size)>,
    counting: Option<Counting>,
    gathered: Option<Gathered>,
    jobs: Vec<Job>,
    reverts: HashMap<String, Revert>,
    /// Reverts for the app's timeline, since it asked last.
    entries: Vec<ProviderOp>,
    refresh: bool,
    refreshed: Option<Instant>,
    error: Option<String>,
    /// The last error the app took, until the user does something else.
    said: Option<(Instant, String)>,
}

impl Bin {
    // -- In, out and what the app asks ------------------------------------------------

    pub(crate) fn is_open(&self) -> bool {
        self.open
    }

    pub(crate) fn open(&mut self, desktop: &dyn Desktop) -> Result<(), String> {
        self.list(desktop)?;
        self.open = true;
        self.at.clear();
        self.gathered = None;
        Ok(())
    }

    pub(crate) fn leave(&mut self) {
        self.open = false;
        self.at.clear();
        self.gathered = None;
        self.counting = None;
        self.said = None;
    }

    pub(crate) fn commands() -> Vec<String> {
        [
            REVERT_COMMAND,
            EMPTY_TRASH_COMMAND,
            SORT_DATE,
            SORT_NAME,
            SORT_SIZE,
        ]
        .map(str::to_owned)
        .to_vec()
    }

    pub(crate) fn command(
        &mut self,
        command: &str,
        row: &str,
        desktop: &dyn Desktop,
    ) -> Result<(), String> {
        self.said = None;
        match command {
            REVERT_COMMAND => return self.revert(row, desktop),
            EMPTY_TRASH_COMMAND => {
                let all = self.shown().into_iter().cloned().collect();
                self.start_purge(all, desktop)?;
                self.settle(desktop);
            }
            SORT_DATE => self.sort = SortBy::Date,
            SORT_NAME => self.sort = SortBy::Name,
            SORT_SIZE => self.sort = SortBy::Size,
            _ => {}
        }
        Ok(())
    }

    /// For the question before `empty trash`: what is in it, or nothing.
    pub(crate) fn command_list_items(&self, command: &str) -> Vec<ListItem> {
        if command != EMPTY_TRASH_COMMAND || self.shown().is_empty() {
            return Vec::new();
        }
        vec![ListItem {
            label: self.total(),
            data: String::new(),
        }]
    }

    pub(crate) fn take_entries(&mut self) -> Vec<ProviderOp> {
        std::mem::take(&mut self.entries)
    }

    pub(crate) fn take_error(&mut self) -> Option<String> {
        let error = self.error.take()?;
        let since = match self.said.take() {
            Some((since, said)) if said == error => since,
            _ => Instant::now(),
        };
        self.said = Some((since, error.clone()));
        Some(error)
    }

    pub(crate) fn is_busy(&self) -> bool {
        !self.jobs.is_empty()
    }

    /// Once a frame: how far the jobs and the counting are. Whether the list is to be
    /// read again.
    pub(crate) fn poll(&mut self, desktop: &dyn Desktop) -> bool {
        self.tick(desktop);
        let mut news = !self.jobs.is_empty();
        if let Some(counting) = &self.counting {
            let (sizes, over) = counting.take();
            news |= !sizes.is_empty();
            for (key, date, size) in sizes {
                self.sizes.insert(key, (date, size));
            }
            if over {
                self.counting = None;
                self.refresh |= self.open;
            }
        }
        let due = self
            .refreshed
            .is_none_or(|at| at.elapsed() >= REFRESH_EVERY);
        self.refresh |= news && due && self.open;
        if self.refresh {
            self.refreshed = Some(Instant::now());
            if self.error.is_none() {
                let said = self.said.take().filter(|(at, _)| at.elapsed() < SAID_FOR);
                self.error = said.as_ref().map(|(_, text)| text.clone());
                self.said = said;
            }
        }
        std::mem::take(&mut self.refresh)
    }

    // -- The list ---------------------------------------------------------------------

    fn list(&mut self, desktop: &dyn Desktop) -> Result<(), String> {
        let desk = desktop.desk().ok_or_else(|| list_error(""))?;
        let items = desk.trashed().map_err(|why| list_error(&why))?;
        self.items = items
            .into_iter()
            .map(|trash| Item {
                key: encode(&trash.id),
                trash,
            })
            .collect();
        let dates: HashMap<&str, Option<i64>> = self
            .items
            .iter()
            .map(|i| (i.key.as_str(), i.trash.deleted))
            .collect();
        self.sizes
            .retain(|key, (date, _)| dates.get(key.as_str()) == Some(date));
        Ok(())
    }

    pub(crate) fn fetch(&mut self, desktop: &dyn Desktop) -> Vec<FfonElement> {
        if !self.at.is_empty() {
            return self
                .inner_rows(&self.at)
                .into_iter()
                .map(|(row, is_dir)| element(row, is_dir))
                .collect();
        }
        if let Err(why) = self.list(desktop) {
            self.error = Some(why);
        }
        self.count();
        self.sort_items();
        let mut rows = vec![FfonElement::Str(tags::escape(&self.first_row()))];
        rows.extend(
            self.shown()
                .into_iter()
                .map(|i| element(self.item_row(i, desktop), i.trash.is_dir)),
        );
        rows
    }

    /// The items no job is working on.
    fn shown(&self) -> Vec<&Item> {
        self.items.iter().filter(|i| !self.hidden(&i.key)).collect()
    }

    fn hidden(&self, key: &str) -> bool {
        self.jobs.iter().any(|j| j.hides.contains(key))
    }

    fn sort_items(&mut self) {
        let mut items = std::mem::take(&mut self.items);
        items.sort_by_cached_key(|i| natural_key(&i.trash.name));
        match self.sort {
            SortBy::Date => items.sort_by_key(|i| Reverse(i.trash.deleted)),
            SortBy::Name => {}
            SortBy::Size => items.sort_by_key(|i| Reverse(self.size(i).map(Size::bytes))),
        }
        self.items = items;
    }

    fn size(&self, item: &Item) -> Option<Size> {
        if item.trash.is_dir {
            return self.sizes.get(&item.key).map(|(_, size)| *size);
        }
        item.trash.size.map(Size::All)
    }

    /// `237 files, 1.2 GB`, the size once all of it is known.
    fn total(&self) -> String {
        let shown = self.shown();
        let files = match shown.len() {
            1 => t("filebrowser-trash-total-one"),
            n => with("filebrowser-trash-total-many", &[("count", &n.to_string())]),
        };
        let Some(sizes) = shown
            .iter()
            .map(|i| self.size(i))
            .collect::<Option<Vec<Size>>>()
        else {
            return files;
        };
        let size = size_text(sizes.iter().map(|s| s.bytes()).sum());
        let key = if sizes.iter().all(|s| matches!(s, Size::All(_))) {
            "filebrowser-trash-total-size"
        } else {
            "filebrowser-trash-total-more"
        };
        with(key, &[("files", &files), ("size", &size)])
    }

    /// The total, and what is being done.
    fn first_row(&self) -> String {
        let mut parts = Vec::new();
        if self.shown().is_empty() {
            if self.jobs.is_empty() {
                parts.push(t("filebrowser-trash-empty"));
            }
        } else {
            parts.push(self.total());
        }
        for job in &self.jobs {
            let key = match &job.work {
                Work::Purge => "filebrowser-trash-deleting",
                Work::Revert {
                    toward: Goal::Reverted,
                    ..
                } => "filebrowser-trash-reverting",
                Work::Revert { .. } => "filebrowser-trash-undoing",
            };
            parts.push(with(
                key,
                &[
                    ("done", &job.finished.to_string()),
                    ("count", &job.names.len().to_string()),
                ],
            ));
        }
        parts.join(", ")
    }

    /// `report.txt, from ~/Documents, deleted 30 Dec 2026 14:02, 1.2 MB`
    fn item_row(&self, item: &Item, desktop: &dyn Desktop) -> String {
        let trash = &item.trash;
        let mut parts = vec![String::new()];
        if let Some(dir) = trash.original.as_ref().and_then(|p| Path::new(p).parent()) {
            let dir = from_home(dir, std::env::home_dir().as_deref());
            parts.push(with("filebrowser-trash-from", &[("folder", &dir)]));
        }
        if let Some(secs) = trash.deleted {
            let date = date_text(secs, desktop.utc_offset(secs));
            parts.push(with("filebrowser-trash-deleted", &[("date", &date)]));
        }
        if let Some(size) = self.size(item) {
            parts.push(match size {
                Size::All(n) => size_text(n),
                Size::AtLeast(n) => with("filebrowser-trash-more-than", &[("size", &size_text(n))]),
            });
        }
        row(&item.key, &trash.name, &parts.join(", "))
    }

    /// The rows of the trashed folder with the id `at`, and which of them are folders.
    fn inner_rows(&self, at: &str) -> Vec<(String, bool)> {
        let Some(place) = self.locate(at) else {
            return Vec::new();
        };
        if !real_dir(&place.file) {
            return Vec::new();
        }
        let Ok(read) = std::fs::read_dir(&place.file) else {
            return Vec::new();
        };
        let mut entries: Vec<(String, bool, Option<u64>)> = read
            .filter_map(Result::ok)
            .filter_map(|e| {
                let name = e.file_name().into_string().ok()?;
                // The entry itself: a link is not followed.
                let meta = std::fs::symlink_metadata(e.path()).ok()?;
                let is_dir = meta.is_dir();
                Some((name, is_dir, (!is_dir).then_some(meta.len())))
            })
            .collect();
        entries.sort_by_cached_key(|e| natural_key(&e.0));
        if self.sort == SortBy::Size {
            entries.sort_by_key(|e| Reverse(e.2));
        }
        entries
            .into_iter()
            .filter_map(|(name, is_dir, size)| {
                let key = format!("{at}/{}", encode(&name));
                let rest = size.map_or(String::new(), |n| format!(", {}", size_text(n)));
                (!self.hidden(&key)).then(|| (row(&key, &name, &rest), is_dir))
            })
            .collect()
    }

    // -- Looking inside a trashed folder ----------------------------------------------

    /// Into the folder `segment` names: a whole row by its id, wherever it is, else the
    /// first row of that name in the list on screen.
    pub(crate) fn push_path(&mut self, segment: &str) {
        self.said = None;
        if let Some(key) = row_key(segment) {
            self.at = key;
            return;
        }
        let name = unescape(segment.trim_end_matches('/'));
        if self.at.is_empty() {
            self.at = self
                .shown()
                .into_iter()
                .find(|i| i.trash.is_dir && i.trash.name == name)
                // Not there any more: an empty list, which Left leaves again.
                .map_or_else(|| encode(&name), |i| i.key.clone());
        } else {
            self.at = format!("{}/{}", self.at, encode(&name));
        }
    }

    pub(crate) fn pop_path(&mut self) {
        self.said = None;
        let item = self.item_of(&self.at).map(|i| i.key.len());
        let up = item.and_then(|len| self.at[len..].rfind('/').map(|i| len + i));
        self.at.truncate(up.unwrap_or(0));
    }

    /// The row being looked into.
    pub(crate) fn parent_row(&self, desktop: &dyn Desktop) -> Option<String> {
        let place = self.locate(&self.at)?;
        Some(match place.inner.last() {
            None => self.item_row(&place.item, desktop),
            Some(name) => row(&self.at, name, ""),
        })
    }

    fn item_of(&self, key: &str) -> Option<&Item> {
        self.items.iter().find(|i| {
            key.strip_prefix(i.key.as_str())
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
        })
    }

    /// What the row with the id `key` stands for. `None` when it is not in the trash as
    /// listed, or when a link is on the way to it.
    fn locate(&self, key: &str) -> Option<Place> {
        let item = self.item_of(key)?.clone();
        let mut file = PathBuf::from(&item.trash.file);
        let mut inner = Vec::new();
        for part in key[item.key.len()..].split('/').skip(1) {
            let name = decode(part);
            let mut parts = Path::new(&name).components();
            let plain = matches!(parts.next(), Some(std::path::Component::Normal(_)))
                && parts.next().is_none();
            if !plain || !real_dir(&file) {
                return None;
            }
            file.push(&name);
            inner.push(name);
        }
        if !inner.is_empty() && std::fs::symlink_metadata(&file).is_err() {
            return None;
        }
        Some(Place { item, inner, file })
    }

    fn place_of_row(&self, raw: &str) -> Result<Place, String> {
        let place = match row_key(raw) {
            Some(key) => self.locate(&key),
            None => return Err(t("filebrowser-trash-no-file")),
        };
        place.ok_or_else(|| t("filebrowser-error-reason-missing"))
    }

    pub(crate) fn file_of(&self, raw: &str) -> Option<String> {
        let place = self.place_of_row(raw).ok()?;
        Some(place.file.to_string_lossy().into_owned())
    }

    // -- Ctrl+F -----------------------------------------------------------------------

    /// Everything in the trash, or in the folder being looked into: names only, and never
    /// through a link. A result is known by the id its row has.
    pub(crate) fn search(&self) -> Option<ExtendedSearch> {
        /// The walk below one folder, whose results get ids.
        struct Below {
            file: PathBuf,
            key: String,
            breadcrumb: String,
        }
        let mut top = Vec::new();
        let mut below = Vec::new();
        if self.at.is_empty() {
            for item in self.shown() {
                let TrashItem {
                    name, is_dir, file, ..
                } = &item.trash;
                top.push(SearchResult {
                    label: format!("{} {name}", if *is_dir { '+' } else { '-' }),
                    breadcrumb: String::new(),
                    nav_path: item.key.clone(),
                });
                if *is_dir {
                    below.push(Below {
                        file: PathBuf::from(file),
                        key: item.key.clone(),
                        breadcrumb: format!("{name} > "),
                    });
                }
            }
        } else {
            below.push(Below {
                file: self.locate(&self.at)?.file,
                key: self.at.clone(),
                breadcrumb: String::new(),
            });
        }
        Some(Box::new(move |found| {
            let until = Instant::now() + crate::SEARCH_BUDGET;
            let mut left = crate::SEARCH_MAX_ITEMS;
            for result in top {
                if left == 0 {
                    return false;
                }
                if !found(result) {
                    return true;
                }
                left -= 1;
            }
            for Below {
                file,
                key,
                breadcrumb,
            } in below
            {
                if !real_dir(&file) {
                    continue;
                }
                let mut wanted = true;
                let walk = SearchWalk {
                    nav_root: file.clone(),
                    root: file.clone(),
                    show_hidden: true,
                };
                let budget = until.saturating_duration_since(Instant::now());
                let all = walk.run(budget, left, &mut |mut result| {
                    let Ok(inner) = Path::new(&result.nav_path).strip_prefix(&file) else {
                        return true;
                    };
                    result.nav_path = inner.components().fold(key.clone(), |at, part| {
                        format!("{at}/{}", encode(&part.as_os_str().to_string_lossy()))
                    });
                    result.breadcrumb = format!("{breadcrumb}{}", result.breadcrumb);
                    left = left.saturating_sub(1);
                    wanted = found(result);
                    wanted
                });
                if !wanted {
                    return true;
                }
                if !all {
                    return false;
                }
            }
            true
        }))
    }

    // -- Revert and delete ------------------------------------------------------------

    pub(crate) fn begin(&mut self) {
        self.said = None;
        self.gathered = Some(Gathered::default());
    }

    /// The rows of the action are all known: start.
    pub(crate) fn end(&mut self, desktop: &dyn Desktop) -> Result<(), String> {
        let Some(Gathered { revert, purge }) = self.gathered.take() else {
            return Ok(());
        };
        if !revert.is_empty() {
            self.add_revert(revert, desktop);
        }
        self.start_purge(purge, desktop)?;
        self.settle(desktop);
        Ok(())
    }

    fn revert(&mut self, raw: &str, desktop: &dyn Desktop) -> Result<(), String> {
        let Place { item, inner, file } = self.place_of_row(raw)?;
        let Some(original) = &item.trash.original else {
            return Err(t("filebrowser-error-revert-unknown"));
        };
        let mut to = PathBuf::from(original);
        to.extend(&inner);
        let reverted = Reverted {
            name: inner.last().unwrap_or(&item.trash.name).clone(),
            key: row_key(raw).unwrap_or_default(),
            inside: !inner.is_empty(),
            item: item.trash,
            file,
            to,
            now: Now::InTrash,
        };
        match &mut self.gathered {
            Some(gathered) => gathered.revert.push(reverted),
            None => {
                self.add_revert(vec![reverted], desktop);
                self.settle(desktop);
            }
        }
        Ok(())
    }

    /// Delete the item of row `raw` for good. The app asked the user.
    pub(crate) fn delete(&mut self, raw: &str, desktop: &dyn Desktop) -> Result<(), String> {
        let place = self.place_of_row(raw)?;
        if !place.inner.is_empty() {
            return Err(t("filebrowser-error-delete-inside"));
        }
        match &mut self.gathered {
            Some(gathered) => gathered.purge.push(place.item),
            None => {
                self.start_purge(vec![place.item], desktop)?;
                self.settle(desktop);
            }
        }
        Ok(())
    }

    fn start_purge(&mut self, items: Vec<Item>, desktop: &dyn Desktop) -> Result<(), String> {
        if items.is_empty() {
            return Ok(());
        }
        let desk = desktop.desk().ok_or_else(|| list_error(""))?;
        self.jobs.push(Job {
            work: Work::Purge,
            names: items.iter().map(|i| i.trash.name.clone()).collect(),
            hides: items.iter().map(|i| i.key.clone()).collect(),
            run: FileJobRun::start(purge_job(items.into_iter().map(|i| i.trash)), desk),
            finished: 0,
            failed: Vec::new(),
        });
        Ok(())
    }

    fn add_revert(&mut self, files: Vec<Reverted>, desktop: &dyn Desktop) {
        let id = revert_id(self.reverts.len());
        let what = match files.as_slice() {
            [one] => one.name.clone(),
            _ => format!("{} files", files.len()),
        };
        self.entries.push(ProviderOp {
            command: REVERT_COMMAND.to_owned(),
            payload: sicompass_sdk::plugin::encode_one(&FfonElement::Str(id.clone())),
            label: format!("revert {what}"),
        });
        for file in files.iter().filter(|f| f.inside) {
            // The folder it leaves gets smaller.
            self.sizes.remove(&encode(&file.item.id));
        }
        self.reverts.insert(
            id.clone(),
            Revert {
                files,
                goal: Goal::Reverted,
                running: false,
            },
        );
        self.go_on(&id, desktop);
    }

    /// Undo a revert, or do it again. Stops one that still runs.
    pub(crate) fn turn(
        &mut self,
        entry: &ProviderOp,
        undo: bool,
        desktop: &dyn Desktop,
    ) -> Result<(), String> {
        let id = sicompass_sdk::plugin::decode_one(&entry.payload)
            .and_then(|e| e.as_str().map(str::to_owned))
            .unwrap_or_default();
        let Some(revert) = self.reverts.get_mut(&id) else {
            return Err(t("filebrowser-error-revert-forgotten"));
        };
        revert.goal = if undo { Goal::Undone } else { Goal::Reverted };
        if revert.running {
            let goal = revert.goal;
            for job in &self.jobs {
                if matches!(&job.work, Work::Revert { id: of, toward, .. } if *of == id && *toward != goal)
                {
                    job.run.stop();
                }
            }
        } else {
            self.go_on(&id, desktop);
        }
        self.settle(desktop);
        Ok(())
    }

    /// Start the job that brings the files of a revert to where the user wants them.
    fn go_on(&mut self, id: &str, desktop: &dyn Desktop) {
        let Some(desk) = desktop.desk() else {
            return;
        };
        let Some(revert) = self.reverts.get_mut(id) else {
            return;
        };
        let trashed = if revert.files.iter().all(|f| f.now == Now::InTrash) {
            Vec::new()
        } else {
            desk.trashed().unwrap_or_default()
        };
        let mut steps = Vec::new();
        let mut files = Vec::new();
        let mut hides = HashSet::new();
        for (n, file) in revert.files.iter().enumerate() {
            let step = match (revert.goal, &file.now) {
                (Goal::Reverted, Now::InTrash) => {
                    hides.insert(file.key.clone());
                    FileStep::Move {
                        from: text(&file.file),
                        to: text(&file.to),
                        trashed: (!file.inside).then(|| file.item.id.clone()),
                    }
                }
                (Goal::Reverted, Now::TrashedFrom(path)) => {
                    let path = text(path);
                    // The newest that came from there is the one the undo put there.
                    let newest = trashed
                        .iter()
                        .filter(|i| i.original.as_ref() == Some(&path))
                        .max_by_key(|i| i.deleted);
                    let (from, trashed) = match newest {
                        Some(item) => {
                            hides.insert(encode(&item.id));
                            (item.file.clone(), Some(item.id.clone()))
                        }
                        // Fails, and says that it is not there any more.
                        None => (text(&file.file), None),
                    };
                    FileStep::Move {
                        from,
                        to: path,
                        trashed,
                    }
                }
                (Goal::Undone, Now::Out(path)) => {
                    let folder_is_there = file.inside
                        && trashed.iter().any(|i| {
                            i.id == file.item.id && i.deleted == file.item.deleted && i.is_dir
                        });
                    if folder_is_there {
                        FileStep::Move {
                            from: text(path),
                            to: text(&file.file),
                            trashed: None,
                        }
                    } else {
                        FileStep::Trash { path: text(path) }
                    }
                }
                _ => continue,
            };
            steps.push(step);
            files.push(n);
        }
        if steps.is_empty() {
            return;
        }
        revert.running = true;
        self.jobs.push(Job {
            names: files
                .iter()
                .map(|&n| revert.files[n].name.clone())
                .collect(),
            work: Work::Revert {
                id: id.to_owned(),
                toward: revert.goal,
                files,
                renamed: Vec::new(),
            },
            run: FileJobRun::start(FileJob { steps }, desk),
            hides,
            finished: 0,
            failed: Vec::new(),
        });
    }

    /// Give the jobs a moment.
    fn settle(&mut self, desktop: &dyn Desktop) {
        let until = Instant::now() + SETTLE;
        loop {
            self.tick(desktop);
            let left = until.saturating_duration_since(Instant::now());
            match self.jobs.last() {
                Some(job) if !left.is_zero() && job.run.wait(left) => {}
                _ => return,
            }
        }
    }

    /// Take what the jobs did.
    fn tick(&mut self, desktop: &dyn Desktop) {
        for at in (0..self.jobs.len()).rev() {
            let job = &mut self.jobs[at];
            let progress = job.run.take();
            job.finished = progress.finished;
            for failed in progress.failed {
                // Deleting what is not there any more is done: another tab, or another
                // program, was first.
                if matches!(job.work, Work::Purge) && failed.reason == FileRefusal::Missing {
                    continue;
                }
                let name = job.names.get(failed.step as usize).cloned();
                job.failed.push((name.unwrap_or_default(), failed.reason));
            }
            if let Work::Revert {
                id,
                toward,
                files,
                renamed,
            } = &mut job.work
                && let Some(revert) = self.reverts.get_mut(id)
            {
                for done in progress.done {
                    let Some(file) = files
                        .get(done.step as usize)
                        .and_then(|&n| revert.files.get_mut(n))
                    else {
                        continue;
                    };
                    let moved = done.moved_to().map(PathBuf::from);
                    file.now = match (*toward, &file.now, moved) {
                        (Goal::Reverted, now, moved) => {
                            let wanted = match now {
                                Now::TrashedFrom(path) => path.clone(),
                                _ => file.to.clone(),
                            };
                            let is = moved.unwrap_or_else(|| wanted.clone());
                            if is != wanted {
                                renamed.push((file_name(&wanted), file_name(&is)));
                            }
                            Now::Out(is)
                        }
                        (Goal::Undone, Now::Out(path), moved) => match moved {
                            // Inside the folder it was in.
                            Some(back) if back.starts_with(&file.item.file) => {
                                file.file = back;
                                Now::InTrash
                            }
                            _ => Now::TrashedFrom(path.clone()),
                        },
                        (Goal::Undone, now, _) => now.clone(),
                    };
                    if file.inside {
                        self.sizes.remove(&encode(&file.item.id));
                    }
                }
            }
            if progress.ended {
                let job = self.jobs.remove(at);
                self.ended(job, desktop);
            }
        }
    }

    fn ended(&mut self, job: Job, desktop: &dyn Desktop) {
        self.refresh = true;
        let (one, many) = match &job.work {
            Work::Revert {
                toward: Goal::Reverted,
                ..
            } => ("filebrowser-error-revert", "filebrowser-error-revert-many"),
            _ => ("filebrowser-error-delete", "filebrowser-error-delete-many"),
        };
        if let Some((name, why)) = job.failed.first() {
            let key = if job.failed.len() == 1 { one } else { many };
            self.error = Some(with(
                key,
                &[
                    ("count", &job.failed.len().to_string()),
                    ("name", name),
                    ("err", &refusal(why)),
                ],
            ));
        }
        let Work::Revert {
            id,
            toward,
            renamed,
            ..
        } = job.work
        else {
            return;
        };
        if let Some((name, new)) = renamed.first()
            && self.error.is_none()
        {
            let key = if renamed.len() == 1 {
                "filebrowser-trash-renamed"
            } else {
                "filebrowser-trash-renamed-many"
            };
            self.error = Some(with(
                key,
                &[
                    ("count", &renamed.len().to_string()),
                    ("name", name),
                    ("new", new),
                ],
            ));
        }
        if let Some(revert) = self.reverts.get_mut(&id) {
            revert.running = false;
            // The user changed their mind while it ran.
            if revert.goal != toward {
                self.go_on(&id, desktop);
            }
        }
    }

    // -- Sizes ------------------------------------------------------------------------

    /// Count the folders whose size is not known yet.
    fn count(&mut self) {
        if self.counting.is_some() {
            return;
        }
        let folders: Vec<Item> = self
            .items
            .iter()
            .filter(|i| i.trash.is_dir && !self.sizes.contains_key(&i.key))
            .cloned()
            .collect();
        if !folders.is_empty() {
            self.counting = Counting::start(folders);
        }
    }
}

impl Size {
    fn bytes(self) -> u64 {
        match self {
            Size::All(n) | Size::AtLeast(n) => n,
        }
    }
}

/// Adding up folders on a thread. Dropping it stops it.
struct Counting {
    shared: Arc<Counted>,
}

/// The id of an item, its date and its size.
type CountedItem = (String, Option<i64>, Size);

#[derive(Default)]
struct Counted {
    sizes: Mutex<Vec<CountedItem>>,
    stop: AtomicBool,
    over: AtomicBool,
}

impl Counting {
    fn start(folders: Vec<Item>) -> Option<Counting> {
        let shared = Arc::new(Counted::default());
        let counted = shared.clone();
        std::thread::Builder::new()
            .name("trash-sizes".into())
            .spawn(move || {
                let until = Instant::now() + COUNT_BUDGET;
                for item in folders {
                    let size = folder_size(Path::new(&item.trash.file), until, &counted.stop);
                    if counted.stop.load(Ordering::Relaxed) {
                        break;
                    }
                    lock(&counted.sizes).push((item.key, item.trash.deleted, size));
                }
                counted.over.store(true, Ordering::Release);
            })
            .ok()?;
        Some(Counting { shared })
    }

    /// The sizes since the last take, and whether these were the last.
    fn take(&self) -> (Vec<CountedItem>, bool) {
        let over = self.shared.over.load(Ordering::Acquire);
        (std::mem::take(&mut *lock(&self.shared.sizes)), over)
    }
}

impl Drop for Counting {
    fn drop(&mut self) {
        self.shared.stop.store(true, Ordering::Relaxed);
    }
}

fn lock<T>(m: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|p| p.into_inner())
}

/// The files below `dir`. A link counts as itself, and is not followed.
fn folder_size(dir: &Path, until: Instant, stop: &AtomicBool) -> Size {
    let mut sum = 0;
    let mut dirs = vec![dir.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        if !real_dir(&dir) {
            continue;
        }
        for entry in std::fs::read_dir(&dir).into_iter().flatten().flatten() {
            if stop.load(Ordering::Relaxed) || Instant::now() >= until {
                return Size::AtLeast(sum);
            }
            let path = entry.path();
            match std::fs::symlink_metadata(&path) {
                Ok(m) if m.is_dir() => dirs.push(path),
                Ok(m) => sum += m.len(),
                Err(_) => {}
            }
        }
    }
    Size::All(sum)
}

// ---------------------------------------------------------------------------
// The automatic clean-up
// ---------------------------------------------------------------------------

/// Delete for good what was deleted more than [`KEEP_DAYS`] ago, on a thread. Another tab
/// that does so at the same time does no harm: what is gone is gone.
pub(crate) fn clean_up(desk: Box<dyn FileDesk>, now: i64) -> Option<std::thread::JoinHandle<()>> {
    std::thread::Builder::new()
        .name("trash-clean-up".into())
        .spawn(move || {
            let old = match desk.trashed() {
                Ok(items) => too_old(items, now),
                Err(why) => {
                    eprintln!("filebrowser: the trash was not cleaned up: {why}");
                    return;
                }
            };
            if old.is_empty() {
                return;
            }
            eprintln!("filebrowser: {} files leave the trash", old.len());
            let run = FileJobRun::start(purge_job(old.into_iter()), desk);
            while !run.wait(Duration::from_secs(60)) {}
        })
        .ok()
}

/// Never one whose date is not known.
fn too_old(items: Vec<TrashItem>, now: i64) -> Vec<TrashItem> {
    let limit = now - KEEP_DAYS * 86_400;
    items
        .into_iter()
        .filter(|i| i.deleted.is_some_and(|at| at < limit))
        .collect()
}

fn purge_job(items: impl Iterator<Item = TrashItem>) -> FileJob {
    FileJob {
        steps: items
            .map(|i| FileStep::Purge {
                id: i.id,
                file: i.file,
            })
            .collect(),
    }
}

// ---------------------------------------------------------------------------
// Rows and ids
// ---------------------------------------------------------------------------

fn element(row: String, is_dir: bool) -> FfonElement {
    if is_dir {
        FfonElement::new_obj(&row)
    } else {
        FfonElement::Str(row)
    }
}

fn row(key: &str, name: &str, rest: &str) -> String {
    format!(
        "<id>{key}</id><input>{}</input>{}",
        tags::escape(name),
        tags::escape(rest)
    )
}

/// The id of a row. Not of what is in its field, which is a file's name.
fn row_key(raw: &str) -> Option<String> {
    tags::extract_id(raw.split("<input>").next().unwrap_or(raw))
}

/// An id or a name as part of a row's id: nothing in it reads as a tag. A `/` stays.
fn encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '<' | '>' | '&' | '%' | '\\') || c.is_ascii_control() {
            out.push_str(&format!("%{:02X}", c as u32));
        } else {
            out.push(c);
        }
    }
    out
}

/// Undo [`encode`].
fn decode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut rest = s;
    while let Some(at) = rest.find('%') {
        out.push_str(&rest[..at]);
        let code = rest.get(at + 1..at + 3);
        match code.and_then(|c| u8::from_str_radix(c, 16).ok()) {
            Some(byte) if byte.is_ascii() => {
                out.push(byte as char);
                rest = &rest[at + 3..];
            }
            _ => {
                out.push('%');
                rest = &rest[at + 1..];
            }
        }
    }
    out.push_str(rest);
    out
}

/// A folder itself, not a link to one.
fn real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path).is_ok_and(|m| m.is_dir())
}

fn text(path: &Path) -> String {
    path.to_string_lossy().into_owned()
}

fn file_name(path: &Path) -> String {
    path.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_default()
}

/// The name of a revert on the app's timeline. Not one an earlier run of this program,
/// whose reverts are forgotten, can have given.
fn revert_id(n: usize) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |d| d.as_nanos());
    format!("{}-{now}-{n}", std::process::id())
}

// ---------------------------------------------------------------------------
// Text
// ---------------------------------------------------------------------------

fn with(key: &str, args: &[(&str, &str)]) -> String {
    let mut all = localize::Args::new();
    for (name, value) in args {
        all.set(name, value);
    }
    t_args(key, &all)
}

fn list_error(why: &str) -> String {
    if why == NO_TRASH_ACCESS {
        return t("filebrowser-error-trash-no-access");
    }
    let why = if why.is_empty() {
        t("filebrowser-error-reason-missing")
    } else {
        crate::reason(why)
    };
    with("filebrowser-error-trash-list", &[("err", &why)])
}

fn refusal(why: &FileRefusal) -> String {
    match why {
        FileRefusal::PermissionDenied => t("filebrowser-error-reason-permission-denied"),
        FileRefusal::Missing => t("filebrowser-error-reason-missing"),
        FileRefusal::Exists => t("filebrowser-error-reason-exists"),
        FileRefusal::NoSpace => t("filebrowser-error-reason-no-space"),
        FileRefusal::IntoItself => t("filebrowser-error-reason-into-itself"),
        FileRefusal::Other(text) if text == NO_TRASH_ACCESS => {
            t("filebrowser-error-trash-no-access")
        }
        FileRefusal::Other(text) => text.clone(),
    }
}

/// `dir` with the user's own folder as `~`, which Windows does not know.
fn from_home(dir: &Path, home: Option<&Path>) -> String {
    match home.and_then(|home| dir.strip_prefix(home).ok()) {
        Some(below) if cfg!(unix) && below.as_os_str().is_empty() => "~".to_owned(),
        Some(below) if cfg!(unix) => format!("~/{}", below.display()),
        _ => text(dir),
    }
}

/// `30 Dec 2026 14:02`
fn date_text(secs: i64, utc_offset: i32) -> String {
    let local = secs + i64::from(utc_offset);
    let (y, m, d) = civil_from_days(local.div_euclid(86_400));
    let names = t("filebrowser-months");
    let month = names
        .split_whitespace()
        .nth(m as usize - 1)
        .unwrap_or(MONTHS[m as usize - 1]);
    let of_day = local.rem_euclid(86_400);
    format!(
        "{d} {month} {y} {:02}:{:02}",
        of_day / 3600,
        of_day % 3600 / 60
    )
}

/// `512 B`, `1.2 MB`, `38 GB`: thousands, as the system's own settings count.
fn size_text(bytes: u64) -> String {
    let units = t("filebrowser-size-units");
    let units: Vec<&str> = units.split_whitespace().collect();
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 999.5 && unit + 1 < units.len() {
        value /= 1000.0;
        unit += 1;
    }
    let number = if unit == 0 || value >= 9.95 {
        format!("{value:.0}")
    } else {
        format!("{value:.1}").replace('.', &t("filebrowser-size-point"))
    };
    format!("{number} {}", units.get(unit).unwrap_or(&""))
}

#[cfg(test)]
#[path = "trash_tests.rs"]
mod tests;
