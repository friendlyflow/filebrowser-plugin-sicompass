//! Trash mode on a trash of its own, in a temp folder: never the developer's.

use super::*;
use crate::FilebrowserProvider;
use sicompass_sdk::plugin::Plugin;
use sicompass_sdk::plugin_abi::LEAVE_TRASH_COMMAND;
use tempfile::TempDir;

/// A trash the jobs can use from their thread. It keeps a file under another name than
/// it had, as every system's does.
#[derive(Clone)]
struct FakeBin {
    kept: Arc<TempDir>,
    items: Arc<Mutex<Vec<TrashItem>>>,
    refuse: Arc<Mutex<Option<String>>>,
}

impl FakeBin {
    fn new() -> Self {
        FakeBin {
            kept: Arc::new(TempDir::new().unwrap()),
            items: Arc::default(),
            refuse: Arc::default(),
        }
    }

    /// Delete `path` at `when`.
    fn put(&self, path: &Path, when: Option<i64>) {
        let mut items = lock(&self.items);
        let n = items.len() + 1000;
        let file = self.kept.path().join(format!("{n}.kept"));
        std::fs::rename(path, &file).unwrap();
        let meta = std::fs::symlink_metadata(&file).unwrap();
        items.push(TrashItem {
            // Looks like a tag, a path and an escape at once.
            id: format!("info/<{n}>%.trashinfo"),
            name: file_name(path),
            original: Some(text(path)),
            deleted: when,
            file: text(&file),
            is_dir: meta.is_dir(),
            size: (!meta.is_dir()).then_some(meta.len()),
        });
    }

    fn names(&self) -> Vec<String> {
        self.trashed()
            .unwrap()
            .into_iter()
            .map(|i| i.name)
            .collect()
    }
}

impl FileDesk for FakeBin {
    fn trash(&self, path: &Path) -> Result<(), String> {
        std::fs::symlink_metadata(path).map_err(|e| e.to_string())?;
        self.put(path, Some(2_000_000_000));
        Ok(())
    }

    fn restore(&self, _path: &Path) -> Result<(), String> {
        Err("not used".into())
    }

    fn trashed(&self) -> Result<Vec<TrashItem>, String> {
        if let Some(why) = lock(&self.refuse).clone() {
            return Err(why);
        }
        let there = |i: &&TrashItem| std::fs::symlink_metadata(&i.file).is_ok();
        Ok(lock(&self.items).iter().filter(there).cloned().collect())
    }

    fn forget(&self, id: &str) -> Result<(), String> {
        for item in lock(&self.items).iter_mut().filter(|i| i.id == id) {
            item.file = "/nowhere".into();
        }
        Ok(())
    }
}

impl Desktop for FakeBin {
    fn trash(&self, path: &Path) -> Result<(), String> {
        FileDesk::trash(self, path)
    }

    fn restore(&self, path: &Path) -> Result<(), String> {
        FileDesk::restore(self, path)
    }

    fn desk(&self) -> Option<Box<dyn FileDesk>> {
        Some(Box::new(self.clone()))
    }

    fn utc_offset(&self, _secs: i64) -> i32 {
        3600
    }
}

/// 30 Dec 2026 13:02 UTC.
const WHEN: i64 = 1_798_635_720;

struct Fixture {
    p: FilebrowserProvider,
    bin: FakeBin,
    dir: TempDir,
}

impl Fixture {
    fn new() -> Self {
        let bin = FakeBin::new();
        let dir = TempDir::new().unwrap();
        let mut p = FilebrowserProvider::with_desktop(Box::new(bin.clone()));
        p.set_current_path(dir.path().to_str().unwrap());
        Fixture { p, bin, dir }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.dir.path().join(name)
    }

    /// A file that was deleted at `when`.
    fn deleted(&self, name: &str, bytes: &[u8], when: Option<i64>) {
        std::fs::create_dir_all(self.path(name).parent().unwrap()).unwrap();
        std::fs::write(self.path(name), bytes).unwrap();
        self.bin.put(&self.path(name), when);
    }

    /// `docs/` with `sub/deep.txt` and `one.txt` in it, deleted.
    fn deleted_folder(&self) {
        std::fs::create_dir_all(self.path("docs/sub")).unwrap();
        std::fs::write(self.path("docs/one.txt"), b"one").unwrap();
        std::fs::write(self.path("docs/sub/deep.txt"), b"deep").unwrap();
        self.bin.put(&self.path("docs"), Some(WHEN));
    }

    fn enter(&mut self) {
        self.command("trash mode", "").unwrap();
        assert!(self.p.trash_here());
    }

    fn command(&mut self, command: &str, row: &str) -> Result<(), String> {
        self.p.handle_command(command, row, 0).map(|_| ())
    }

    /// The rows as the app gets them.
    fn raw(&mut self) -> Vec<String> {
        self.p
            .fetch()
            .iter()
            .map(|e| match e {
                FfonElement::Obj(o) => o.key.clone(),
                FfonElement::Str(s) => s.clone(),
            })
            .collect()
    }

    /// The rows as the user reads them, once the sizes and the jobs are done.
    fn rows(&mut self) -> Vec<String> {
        self.finish();
        self.raw()
            .iter()
            .map(|r| tags::strip_display(r.split_once("</id>").map_or(r.as_str(), |(_, r)| r)))
            .collect()
    }

    fn row(&mut self, name: &str) -> String {
        let field = format!("<input>{}</input>", tags::escape(name));
        let rows = self.raw();
        rows.iter()
            .find(|r| r.contains(&field))
            .unwrap_or_else(|| panic!("no {name} in {rows:?}"))
            .clone()
    }

    fn finish(&mut self) {
        self.p.fetch();
        let until = Instant::now() + Duration::from_secs(20);
        loop {
            let _ = self.p.bin.poll(&self.bin);
            if self.p.bin.jobs.is_empty() && self.p.bin.counting.is_none() {
                return;
            }
            assert!(Instant::now() < until, "a job does not end");
            std::thread::sleep(Duration::from_millis(5));
        }
    }

    fn action(&mut self, call: impl FnOnce(&mut Self)) -> Vec<ProviderOp> {
        self.p.visual_begin().unwrap();
        call(self);
        self.p.visual_end().unwrap();
        self.finish();
        self.p.take_timeline_entries()
    }

    fn revert(&mut self, names: &[&str]) -> ProviderOp {
        let rows: Vec<String> = names.iter().map(|n| self.row(n)).collect();
        let mut ops = self.action(|f| {
            for row in &rows {
                f.command(REVERT_COMMAND, row).unwrap();
            }
        });
        assert_eq!(ops.len(), 1, "one step for undo");
        assert_eq!(ops[0].command, REVERT_COMMAND);
        ops.remove(0)
    }

    fn read(&self, name: &str) -> String {
        std::fs::read_to_string(self.path(name)).unwrap_or_else(|e| format!("({e})"))
    }
}

// -- The list -------------------------------------------------------------------------

#[test]
fn a_row_says_where_from_when_and_how_big() {
    let mut f = Fixture::new();
    f.deleted("report.txt", &vec![b'x'; 1_234_567], Some(WHEN));
    f.enter();
    // The temp folder can be inside the user's own (on GitHub's runners, and always on
    // Windows). That reads as `~` on Linux and macOS, and stays whole on Windows.
    let dir = f.dir.path();
    let home = std::env::home_dir();
    let below = home.as_deref().and_then(|home| dir.strip_prefix(home).ok());
    let from = match below {
        Some(below) if cfg!(unix) => format!("~/{}", below.display()),
        _ => dir.display().to_string(),
    };
    assert_eq!(
        f.rows(),
        [
            "1 file, 1.2 MB".to_owned(),
            format!("report.txt, from {from}, deleted 30 Dec 2026 14:02, 1.2 MB"),
        ]
    );
}

#[test]
fn an_empty_trash_says_so_and_offers_no_question() {
    let mut f = Fixture::new();
    f.enter();
    assert_eq!(f.rows(), ["the trash is empty"]);
    assert!(f.p.command_list_items(EMPTY_TRASH_COMMAND).is_empty());
}

#[test]
fn the_size_of_a_folder_is_all_that_is_in_it() {
    let mut f = Fixture::new();
    f.deleted_folder();
    f.deleted("x", b"123", Some(WHEN));
    f.enter();
    assert_eq!(f.rows()[0], "2 files, 10 B");
    assert!(f.row("docs").ends_with(", 7 B"), "{}", f.row("docs"));
    let label = &f.p.command_list_items(EMPTY_TRASH_COMMAND)[0].label;
    assert_eq!(label, "2 files, 10 B");
}

#[test]
fn an_item_without_a_known_place_or_date_leaves_those_out() {
    let mut f = Fixture::new();
    f.deleted("lost.txt", b"123", None);
    lock(&f.bin.items)[0].original = None;
    f.enter();
    assert_eq!(f.rows()[1], "lost.txt, 3 B");
    let row = f.row("lost.txt");
    let why = f.command(REVERT_COMMAND, &row).unwrap_err();
    assert!(why.contains("not known"), "{why}");
    assert!(f.p.take_timeline_entries().is_empty());
}

#[test]
fn the_newest_deletion_is_first_and_the_order_can_be_another() {
    let mut f = Fixture::new();
    f.deleted("b10", b"1", Some(100));
    f.deleted("b9", b"333", Some(300));
    f.deleted("a", b"22", Some(200));
    f.deleted("undated", b"4444", None);
    f.enter();
    let order = |f: &mut Fixture, command: &str| {
        f.command(command, "").unwrap();
        let rows = f.rows();
        rows[1..]
            .iter()
            .map(|r| r.split(',').next().unwrap().to_owned())
            .collect::<Vec<_>>()
    };
    assert_eq!(order(&mut f, "none"), ["b9", "a", "b10", "undated"]);
    assert_eq!(order(&mut f, SORT_NAME), ["a", "b9", "b10", "undated"]);
    assert_eq!(order(&mut f, SORT_SIZE), ["undated", "b9", "a", "b10"]);
    assert_eq!(order(&mut f, SORT_DATE), ["b9", "a", "b10", "undated"]);
}

/// A name is text, and an id has nothing that reads as a tag.
#[test]
fn a_name_that_looks_like_a_tag_stays_a_name() {
    let mut f = Fixture::new();
    let name = "<id>7<b>x%3C&";
    f.deleted(name, b"x", Some(WHEN));
    f.enter();
    let raw = f.row(name);
    let key = row_key(&raw).unwrap();
    assert!(!key.contains(['<', '>', '&', '\\']), "{key}");
    assert_eq!(decode(&key), lock(&f.bin.items)[0].id);
    assert!(f.rows()[1].starts_with(name), "{:?}", f.rows());
    let _op = f.revert(&[name]);
    assert_eq!(f.read(name), "x");
}

#[test]
fn a_trash_that_cannot_be_read_leaves_the_folder_on_screen() {
    let mut f = Fixture::new();
    *lock(&f.bin.refuse) = Some(NO_TRASH_ACCESS.to_owned());
    let why = f.command("trash mode", "").unwrap_err();
    assert!(why.contains("Full Disk Access"), "{why}");
    assert!(!f.p.trash_here());
}

#[test]
fn the_folder_stays_the_path_and_comes_back() {
    let mut f = Fixture::new();
    std::fs::write(f.path("here.txt"), b"x").unwrap();
    f.deleted_folder();
    let path = f.p.current_path().to_owned();
    f.enter();
    f.p.push_path("docs");
    assert_eq!(f.p.current_path(), path);
    f.command(LEAVE_TRASH_COMMAND, "").unwrap();
    assert!(!f.p.trash_here());
    assert_eq!(f.p.current_path(), path);
    assert_eq!(f.rows(), ["here.txt"]);
}

// -- Nothing reaches the folder ---------------------------------------------------------

/// A file in the folder with the name of one in the trash is the one that must not be hit.
#[test]
fn no_call_in_trash_mode_changes_a_file_of_the_folder() {
    let mut f = Fixture::new();
    f.deleted("same.txt", b"old", Some(WHEN));
    std::fs::write(f.path("same.txt"), b"new").unwrap();
    f.enter();
    let row = f.row("same.txt");
    assert!(!f.p.commit_edit("same.txt", "other.txt"));
    assert!(!f.p.commit_edit(&row, "other.txt"));
    assert!(!f.p.create_file("made.txt"));
    assert!(!f.p.create_directory("made"));
    let dir = f.p.current_path().to_owned();
    assert!(!f.p.copy_item(&dir, "same.txt", &dir, "copied.txt"));
    assert!(f.p.cannot_add_here().is_some());
    assert!(!f.p.delete_item("same.txt"), "a bare name is not a row");
    assert!(f.p.take_error().is_some());
    let left: Vec<_> = std::fs::read_dir(f.dir.path()).unwrap().collect();
    assert_eq!(left.len(), 1);
    assert_eq!(f.read("same.txt"), "new");
    assert_eq!(f.bin.names(), ["same.txt"]);
}

// -- Delete for good --------------------------------------------------------------------

#[test]
fn delete_is_for_good_and_takes_only_its_own_row() {
    let mut f = Fixture::new();
    f.deleted("same.txt", b"older", Some(100));
    f.deleted("same.txt", b"newer", Some(200));
    f.enter();
    // Two items of one name: the second row is the older one.
    let older = f.raw()[2].clone();
    let ops = f.action(|f| assert!(f.p.delete_item(&older)));
    assert!(ops.is_empty(), "there is no undo");
    let left = f.bin.trashed().unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(std::fs::read_to_string(&left[0].file).unwrap(), "newer");
    assert_eq!(f.p.take_error(), None);
}

#[test]
fn what_another_program_deleted_first_is_no_failure() {
    let mut f = Fixture::new();
    f.deleted("gone.txt", b"x", Some(WHEN));
    f.enter();
    let row = f.row("gone.txt");
    std::fs::remove_file(&lock(&f.bin.items)[0].file).unwrap();
    f.action(|f| assert!(f.p.delete_item(&row)));
    assert_eq!(f.p.take_error(), None);
    assert_eq!(f.rows(), ["the trash is empty"]);
}

#[test]
fn delete_inside_a_trashed_folder_is_refused() {
    let mut f = Fixture::new();
    f.deleted_folder();
    f.enter();
    f.p.push_path("docs");
    let row = f.row("one.txt");
    assert!(!f.p.delete_item(&row));
    assert!(f.p.take_error().unwrap().contains("whole folder"));
    assert_eq!(f.rows(), ["one.txt, 3 B", "sub"]);
}

#[test]
fn empty_trash_deletes_what_was_listed() {
    let mut f = Fixture::new();
    f.deleted("a", b"x", Some(WHEN));
    f.deleted_folder();
    f.enter();
    f.finish();
    // Deleted by another program after the question: not what the user agreed to.
    f.deleted("late", b"x", Some(WHEN));
    f.command(EMPTY_TRASH_COMMAND, "").unwrap();
    f.finish();
    assert_eq!(f.bin.names(), ["late"]);
}

// -- Revert -----------------------------------------------------------------------------

#[test]
fn revert_puts_files_back_in_one_step_and_undo_takes_them_to_the_trash() {
    let mut f = Fixture::new();
    f.deleted("gone/a.txt", b"a", Some(100));
    f.deleted("b.txt", b"b", Some(200));
    f.deleted("stays.txt", b"s", Some(300));
    std::fs::remove_dir(f.path("gone")).unwrap();
    f.enter();
    let op = f.revert(&["a.txt", "b.txt"]);
    assert_eq!(f.read("gone/a.txt"), "a", "the folder is made again");
    assert_eq!(f.read("b.txt"), "b");
    assert_eq!(f.bin.names(), ["stays.txt"]);

    f.p.undo(&op).unwrap();
    f.finish();
    assert!(!f.path("gone/a.txt").exists() && !f.path("b.txt").exists());
    assert_eq!(f.bin.names().len(), 3);

    f.p.redo(&op).unwrap();
    f.finish();
    assert_eq!(f.read("gone/a.txt"), "a");
    assert_eq!(f.read("b.txt"), "b");
    assert_eq!(f.bin.names(), ["stays.txt"]);
    assert_eq!(f.p.take_error(), None);
}

/// And the undo takes the file that came back, not the one that has its name.
#[test]
fn revert_never_replaces_a_file() {
    let mut f = Fixture::new();
    f.deleted("report.txt", b"old", Some(WHEN));
    std::fs::write(f.path("report.txt"), b"new").unwrap();
    f.enter();
    let op = f.revert(&["report.txt"]);
    assert_eq!(f.read("report.txt"), "new");
    assert_eq!(f.read("report.txt (copy 1)"), "old");
    let said = f.p.take_error().expect("the other name is said");
    assert!(said.contains("report.txt (copy 1)"), "{said}");

    f.p.undo(&op).unwrap();
    f.finish();
    assert_eq!(f.read("report.txt"), "new");
    assert!(!f.path("report.txt (copy 1)").exists());
    f.p.redo(&op).unwrap();
    f.finish();
    assert_eq!(f.read("report.txt (copy 1)"), "old");
}

/// The app's header is cleared by a refresh, and the sizes come in a moment later.
#[test]
fn a_message_is_said_again_with_a_refresh_until_the_user_goes_on() {
    let mut f = Fixture::new();
    f.deleted("a.txt", b"old", Some(WHEN));
    std::fs::write(f.path("a.txt"), b"new").unwrap();
    f.enter();
    let _op = f.revert(&["a.txt"]);
    let said = f.p.take_error();
    assert!(said.is_some());
    f.p.bin.refresh = true;
    assert_eq!(f.p.poll().error, said);
    assert_eq!(f.p.poll().error, None, "no refresh, nothing to say again");
    f.command(SORT_NAME, "").unwrap();
    f.p.bin.refresh = true;
    assert_eq!(f.p.poll().error, None);
}

#[test]
fn a_revert_that_fails_says_so_and_the_row_is_back() {
    let mut f = Fixture::new();
    f.deleted("in/a.txt", b"a", Some(WHEN));
    std::fs::remove_dir(f.path("in")).unwrap();
    // A file where the folder was.
    std::fs::write(f.path("in"), b"x").unwrap();
    f.enter();
    let _op = f.revert(&["a.txt"]);
    let why = f.p.take_error().unwrap();
    assert!(why.starts_with("could not revert a.txt: "), "{why}");
    assert_eq!(f.bin.names(), ["a.txt"]);
    let _row = f.row("a.txt");
}

#[test]
fn a_revert_of_an_earlier_run_is_not_undone() {
    let mut f = Fixture::new();
    let op = ProviderOp {
        command: REVERT_COMMAND.to_owned(),
        payload: sicompass_sdk::plugin::encode_one(&FfonElement::Str("1-2-0".into())),
        label: String::new(),
    };
    assert!(f.p.undo(&op).is_err());
}

#[test]
fn undo_works_after_leaving_trash_mode_and_the_folder_is_read_again() {
    let mut f = Fixture::new();
    f.deleted("a.txt", b"a", Some(WHEN));
    f.enter();
    let op = f.revert(&["a.txt"]);
    f.command(LEAVE_TRASH_COMMAND, "").unwrap();
    assert_eq!(f.rows(), ["a.txt"]);
    let _ = f.p.poll();
    f.p.undo(&op).unwrap();
    let until = Instant::now() + Duration::from_secs(20);
    while !f.p.poll().needs_refresh {
        assert!(Instant::now() < until);
    }
    assert!(!f.path("a.txt").exists());
}

// -- Inside a trashed folder --------------------------------------------------------------

#[test]
fn one_file_comes_out_of_a_trashed_folder_and_goes_back_in() {
    let mut f = Fixture::new();
    f.deleted_folder();
    f.enter();
    f.p.push_path("docs");
    f.p.push_path("sub");
    assert_eq!(f.rows(), ["deep.txt, 4 B"]);
    let op = f.revert(&["deep.txt"]);
    assert_eq!(f.read("docs/sub/deep.txt"), "deep");
    assert!(f.rows().is_empty());
    assert_eq!(f.bin.names(), ["docs"], "the rest stays");

    f.p.undo(&op).unwrap();
    f.finish();
    assert_eq!(f.rows(), ["deep.txt, 4 B"], "inside the folder again");
    assert_eq!(f.bin.names(), ["docs"]);
    f.p.redo(&op).unwrap();
    f.finish();
    assert_eq!(f.read("docs/sub/deep.txt"), "deep");

    f.p.pop_path();
    f.p.pop_path();
    assert_eq!(f.rows()[0], "1 file, 3 B", "counted again");
    // The folder goes for good: the undo leaves the file in the trash on its own.
    let row = f.row("docs");
    f.action(|f| assert!(f.p.delete_item(&row)));
    f.p.undo(&op).unwrap();
    f.finish();
    assert_eq!(f.bin.names(), ["deep.txt"]);
    f.p.redo(&op).unwrap();
    f.finish();
    assert_eq!(f.read("docs/sub/deep.txt"), "deep");
}

#[test]
fn two_folders_of_one_name_are_told_apart() {
    let mut f = Fixture::new();
    for (content, when) in [("older", 100), ("newer", 200)] {
        std::fs::create_dir(f.path("same")).unwrap();
        std::fs::write(f.path("same/which"), content).unwrap();
        f.bin.put(&f.path("same"), Some(when));
    }
    f.enter();
    f.finish();
    let older = f.raw()[2].clone();
    f.p.push_path("same");
    let opened = f.p.fetch_subtree_parent_key().unwrap();
    assert_ne!(row_key(&opened), row_key(&older), "the first by its name");
    f.p.push_path(&older);
    let opened = f.p.fetch_subtree_parent_key().unwrap();
    assert_eq!(row_key(&opened), row_key(&older));
    let row = f.row("which");
    let file = f.p.file_of(&row).unwrap();
    assert_eq!(std::fs::read_to_string(file).unwrap(), "older");
}

/// What a link in the trash points to is not in the trash.
#[cfg(unix)]
#[test]
fn a_link_is_never_entered_or_followed() {
    let mut f = Fixture::new();
    std::fs::create_dir(f.path("real")).unwrap();
    std::fs::write(f.path("real/precious.txt"), b"precious").unwrap();
    std::os::unix::fs::symlink(f.path("real"), f.path("link")).unwrap();
    std::fs::create_dir(f.path("docs")).unwrap();
    std::os::unix::fs::symlink(f.path("real"), f.path("docs/inner")).unwrap();
    f.bin.put(&f.path("link"), Some(200));
    f.bin.put(&f.path("docs"), Some(100));
    f.enter();
    f.finish();
    let elements = f.p.fetch();
    assert!(elements[1].as_obj().is_none(), "a link is no folder");
    let link = f.row("link");
    let docs = f.row("docs");
    f.p.push_path(&docs);
    let inner = f.row("inner");
    for raw in [&link, &inner] {
        let key = row_key(raw).unwrap();
        f.p.push_path(raw);
        assert!(f.raw().is_empty());
        let behind = row(&format!("{key}/precious.txt"), "precious.txt", "");
        assert!(f.command(REVERT_COMMAND, &behind).is_err());
        assert_eq!(f.p.file_of(&behind), None);
    }
    f.command(LEAVE_TRASH_COMMAND, "").unwrap();
    f.enter();
    assert!(
        search(&f)
            .iter()
            .all(|(_, _, path)| !path.contains("precious"))
    );
    assert_eq!(f.read("real/precious.txt"), "precious");
}

#[test]
fn an_id_cannot_climb_out_of_its_folder() {
    let mut f = Fixture::new();
    f.deleted_folder();
    f.enter();
    let key = row_key(&f.row("docs")).unwrap();
    for inner in ["..", "sub/../..", ".", "", "sub//deep.txt", "nothing"] {
        let raw = row(&format!("{key}/{inner}"), "x", "");
        assert_eq!(f.p.file_of(&raw), None, "{inner}");
        assert!(f.command(REVERT_COMMAND, &raw).is_err(), "{inner}");
    }
}

// -- Ctrl+F -----------------------------------------------------------------------------

fn search(f: &Fixture) -> Vec<(String, String, String)> {
    let mut found = Vec::new();
    let all = f.p.extended_search().unwrap()(&mut |r| {
        found.push((r.breadcrumb, r.label, r.nav_path));
        true
    });
    assert!(all);
    found
}

#[test]
fn a_search_finds_what_is_inside_and_its_ids_are_those_of_the_rows() {
    let mut f = Fixture::new();
    f.deleted_folder();
    f.enter();
    let found = search(&f);
    let read: Vec<String> = found.iter().map(|(at, l, _)| format!("{at}{l}")).collect();
    assert_eq!(
        read,
        [
            "+ docs",
            "docs > - one.txt",
            "docs > + sub",
            "docs > sub > - deep.txt",
        ]
    );
    f.p.push_path("docs");
    f.p.push_path("sub");
    assert_eq!(row_key(&f.row("deep.txt")).as_ref(), Some(&found[3].2));
    let inside = search(&f);
    assert_eq!(inside.len(), 1);
    assert_eq!(inside[0].2, found[3].2);
}

// -- The clean-up -------------------------------------------------------------------------

#[test]
fn the_clean_up_takes_what_is_older_than_30_days() {
    let f = Fixture::new();
    let day = 86_400;
    f.deleted("29", b"x", Some(WHEN - 29 * day));
    f.deleted("31", b"x", Some(WHEN - 31 * day));
    f.deleted("undated", b"x", None);
    f.deleted("tomorrow", b"x", Some(WHEN + day));
    clean_up(Box::new(f.bin.clone()), WHEN)
        .unwrap()
        .join()
        .unwrap();
    assert_eq!(f.bin.names(), ["29", "undated", "tomorrow"]);
}

/// Off unless the user ticks it.
#[test]
fn the_clean_up_is_a_setting_that_is_off() {
    let manifest = include_str!("../plugin.json");
    let at = manifest.find(CLEAN_SETTING).unwrap();
    assert!(manifest[at..].contains("\"defaultChecked\": false"));
}

// -- Text -------------------------------------------------------------------------------

#[test]
fn sizes_read_as_the_system_writes_them() {
    for (bytes, text) in [
        (0, "0 B"),
        (999, "999 B"),
        (1000, "1.0 kB"),
        (1_234_567, "1.2 MB"),
        (9_960_000, "10 MB"),
        (999_600, "1.0 MB"),
        (38_000_000_000, "38 GB"),
        (5_000_000_000_000_000, "5000 TB"),
    ] {
        assert_eq!(size_text(bytes), text);
    }
}

#[cfg(unix)]
#[test]
fn the_users_own_folder_is_a_tilde() {
    let home = Some(Path::new("/home/me"));
    assert_eq!(
        from_home(Path::new("/home/me/Documents"), home),
        "~/Documents"
    );
    assert_eq!(from_home(Path::new("/home/me"), home), "~");
    assert_eq!(from_home(Path::new("/home/meta"), home), "/home/meta");
    assert_eq!(from_home(Path::new("/srv"), None), "/srv");
}

/// Every language has every string, with the same placeables.
#[test]
fn every_language_has_the_same_strings() {
    fn ids(ftl: &str) -> std::collections::BTreeMap<&str, Vec<&str>> {
        ftl.lines()
            .filter(|l| !l.starts_with('#'))
            .filter_map(|l| l.split_once(" = "))
            .map(|(id, text)| {
                let mut args: Vec<&str> = text
                    .split("{ $")
                    .skip(1)
                    .filter_map(|p| p.split(' ').next())
                    .collect();
                args.sort_unstable();
                (id, args)
            })
            .collect()
    }
    let en = ids(include_str!("../locales/en-US.ftl"));
    for (language, ftl) in [
        ("nl-BE", include_str!("../locales/nl-BE.ftl")),
        ("fr-BE", include_str!("../locales/fr-BE.ftl")),
        ("de-BE", include_str!("../locales/de-BE.ftl")),
    ] {
        assert_eq!(ids(ftl), en, "{language}");
        for list in ["filebrowser-months", "filebrowser-size-units"] {
            let words = |ftl: &str| {
                let line = ftl
                    .lines()
                    .find(|l| l.starts_with(list))
                    .unwrap()
                    .to_owned();
                line.split_whitespace().count()
            };
            assert_eq!(
                words(ftl),
                words(include_str!("../locales/en-US.ftl")),
                "{language} {list}"
            );
        }
    }
}
