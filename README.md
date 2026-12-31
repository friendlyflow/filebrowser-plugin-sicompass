# filebrowser-plugin-sicompass

*Your files, in Sicompass.*

This plugin is part of [Sicompass](https://github.com/friendlyflow/sicompass), a
keyboard-first, accessibility-first way to use your entire computer.

The file browser shows your files and folders as a list of lists. Right enters a
folder, i renames what the cursor is on, and ctrl+a and ctrl+i create a file or,
with a name ending in a colon, a folder. Ctrl+c, ctrl+x and ctrl+v copy, cut and
paste, and ctrl+d moves an item to the trash. Every change can be undone with
ctrl+z, a delete too, even after the trash was emptied.

Press v for visual mode: every row gets a checkbox. Enter checks a row, shift+up
and shift+down check as you move, ctrl+a checks them all, and f searches. Then i or
a edits all checked names at once, from their start or their end, and delete, ctrl+x
and ctrl+c work on all of them, as one step for ctrl+z. Copying and deleting go on in
the background, and ctrl+z stops them. A rename never replaces another file.

Press : and run trash mode to see what is in the trash, of every disk, the newest first,
with where each file was, when it was deleted and how big it is. F searches, r reverts a
file to where it was (never over another file, and ctrl+z takes it back), and right looks
inside a deleted folder, where r reverts a single file. Delete is for good there, and asks
first. Visual mode works there too, ctrl+c copies a file out, and empty trash deletes
everything. A setting, off by default, deletes what is in the trash for more than 30 days
when the file browser starts. On macOS, give Sicompass Full Disk Access to read the trash.
Revert works there for what Sicompass deleted, and the rest can be copied out.

Sicompass uses the file browser to pick a place when you save or open a file
(ctrl+s, ctrl+shift+s, ctrl+o), so install it before you do either.

Colon commands: open file with (one of your installed applications), show or
hide properties (permissions, owner, group, size and date, like `ls -l`), show or hide hidden
files (names starting with a dot, and on Windows the files Windows hides), sort alphanumerically or
chronologically, and trash mode. The sort order is also in Settings, under file browser.

The file browser asks for your whole disk, because browsing it is what it is
for. The Store shows that before you install it, and installing it is your
approval.

## Install

In Sicompass, open store, then programs, and press Enter on install next to
filebrowser. The Store checks the release's signature before installing it, and
keeps it up to date.

To install a build of your own instead, copy `plugin.json`, the built
`plugin` program (`plugin.exe` on Windows) and `locales/` into a folder named
`filebrowser` in the Sicompass plugins folder (`~/.config/sicompass/plugins/`
on Linux, `~/Library/Application Support/sicompass/plugins/` on macOS) and
restart Sicompass.

## Building from source

```bash
nix develop          # the toolchain
cargo test
cargo build --release
cp target/release/filebrowser-plugin plugin
```

`./scripts/release-plugin.sh --dry-run` builds this computer's release, packs
it, and signs and verifies it with a throwaway key, the way a release is made.

## Related repositories

- [sicompass](https://github.com/friendlyflow/sicompass), the application
- [sicompass-plugin-sdk](https://github.com/friendlyflow/sicompass-plugin-sdk),
  the SDK, the plugin kit and the cloud backup library

## Community

Join the conversation on
[Discord](https://discord.com/channels/1464152138753249313/1464152139231137894).

## License

#### Open source license

If you are creating an open source application under a license compatible with
the GNU GPL license v3, you may use this project under the terms of the GPLv3.
See [LICENSE](LICENSE).

## Contributing

Contributions are welcome. Whether it is code, documentation, or feedback, your
input helps make computing more accessible for everyone.
