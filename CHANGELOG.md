# Changelog

## Unreleased

- Trash mode: the colon command `trash mode` shows the system trash, on Linux, Windows and macOS. Search it, revert files with r, look inside deleted folders, copy files out, delete for good after a question, or empty it. Visual mode works there too. Needs an app with plugin protocol 1.10.
- A setting to delete what is in the trash for more than 30 days when the file browser starts, off by default.
- Visual mode: v puts a checkbox on every row, and one action (rename, delete, cut, copy, paste) works on all checked ones, as one undo step. Needs an app with plugin protocol 1.9.
- Files are deleted, cut and pasted in the background, with their progress in the header, and Ctrl+Z stops it.
- A rename no longer replaces another file of that name on Linux and macOS. It is refused, and says why.
- A folder pasted into itself is refused. It copied its own copy, over and over.
- A folder with very many entries opens much faster: names are sorted by a key worked out once each, in the same order as before, and sizes and dates are only read when they are shown or sorted by.

## 0.3.6

- On Windows the plugin needs no Visual C++ Redistributable any more: the C runtime is built into it.
- Dependencies updated.

## 0.3.5

- Show/hide hidden files also hides what Windows marks hidden (AppData, `desktop.ini`), in the listing and in Ctrl+F. Before, only names starting with a dot counted, so on Windows the command changed nothing.
- Open file with says why it could not open the file, in the header.
- Needs sicompass 0.2.14, which lists the applications of Windows and macOS by their full path (the system's own, TextEdit and Preview, too), and which no longer loses the commands of this plugin while an update banner shows.

## 0.3.4

- Ctrl+F searches the whole folder tree on a thread of its own, names only, breadth first, up to 100 000 results or 30 seconds, and says when that stopped it. It skips hidden entries unless shown, and goes into no symlink, other filesystem, `node_modules` or cache folder.
- Needs sicompass 0.2.6.

## 0.3.3

- File names and owners are shown exactly as they are, and a rename, open or delete reads back the real name. A backslash is only a separator on Windows.
- Needs sicompass 0.2.4.
- Intel macs are not built any more.

## 0.3.2

- On Windows, a path you open or delete keeps its drive letter, so it stays absolute.

## 0.3.1

- When creating, deleting, renaming or pasting fails, it says why.
- In a folder you cannot write to, adding is refused before you type a name.
- Creating a file never empties a file that already exists.

## 0.3.0

File Browser is a program of its own now, instead of a sandboxed WebAssembly component.
Sicompass starts it and talks to it, one per tab, and it runs with your rights, so
its entry in the Store says what it does before you install it, and installing it is
your approval.

- Deleting still goes to the trash and can be undone. Owner and group names in the properties come from the system, and the extended search stops after 5 seconds with what it found.
- One build for each of Linux (x86_64 and arm64, static), macOS (Apple Silicon and
  Intel) and Windows.
- Needs a Sicompass that runs plugin programs. An older Sicompass keeps the 0.2
  version it has.
