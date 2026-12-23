# Drive

A file manager for S3, Google Drive, FTP, SFTP and SSH servers, next to the files on your
own computer. A native app for Linux, macOS and Windows, written in Rust with
[GPUI](https://github.com/zed-industries/gpui) and the look of
[Quire](https://github.com/iagapie/quire).

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshot-dark.png">
  <img alt="Drive showing a folder of an SSH server as a tree" src="docs/screenshot-light.png">
</picture>

## Connections

| Type | What it opens | Permissions | Delete | Copy on the server |
| --- | --- | --- | --- | --- |
| This computer | Your home folder and all disks | rwx, editable (read-only on Windows) | To the trash | – |
| S3 | Amazon S3 and compatible storage (MinIO, Cloudflare R2, Backblaze B2, Wasabi…) | Access list, shown | Forever | Yes |
| Google Drive | My Drive, shared with me, shared drives | Access list, shown | To Drive's trash | Files |
| FTP | FTP, and FTPS with explicit or implicit TLS | rwx, editable if the server allows it | Forever | – |
| SFTP | Any SSH server with SFTP | rwx, editable | Forever | – |
| SSH | Unix servers through shell commands, also without SFTP | rwx, editable | Forever | Yes |

**SFTP or SSH?** SFTP is the better choice for files. SSH works where SFTP is turned off, and
copies large files inside the server quickly. Both can open a terminal.

Add one with **+** at the top of the sidebar. *Test connection* tries the settings without
saving them. Passwords, keys and tokens are kept in the system keychain (Keychain on macOS,
Credential Manager on Windows, Secret Service on Linux); everything else is in
`connections.json` in the configuration folder of the app.

### SSH tunnel

Every connection has an **SSH tunnel** page. When it is on, all traffic goes through that
server, FTP data connections and Google's API included, and host names are looked up there.

The first time Drive meets an SSH server, it shows the server's fingerprint and asks whether
you trust it. If the key changes later, Drive refuses to connect: that is what an attack looks
like. If you know why it changed, clear **Trusted fingerprint** in the connection.

### Google Drive

Google requires an OAuth client of your own, unless the build you use comes with one:

1. Open the [Google Cloud console](https://console.cloud.google.com/), create a project, and
   turn on the **Google Drive API** for it.
2. Set up the OAuth consent screen. Add your account as a test user, or publish the app: Google
   ends the sign-ins of apps in testing after 7 days.
3. Create credentials: **OAuth client ID**, type **Desktop app**.
4. Put the client ID and the secret in the connection. Your browser opens to sign in.

Google documents have no file of their own: they are downloaded as Word, Excel or PowerPoint.

To build Drive with a client included, set `DRIVE_GOOGLE_CLIENT_ID` and
`DRIVE_GOOGLE_CLIENT_SECRET` while building.

## Using it

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/screenshot-split-dark.png">
  <img alt="A tab split between this computer and a server, with a folder dragged across" src="docs/screenshot-split.png">
</picture>

- **Views**: icons, list, tree and columns. Click a column title to sort, or use the sort button.
- **Thumbnails**: the icons view shows PNG, JPEG, WebP, GIF, BMP, TIFF, ICO and SVG images. On
  servers it downloads the images you can see for that, up to 10 MB each; Google Drive has small
  ones ready. They are kept in the cache folder of your system (up to 200 MB), so that the next
  time nothing is downloaded, and deleted with the connection. To save traffic, right-click an
  empty place on a server and turn off *Thumbnails from servers*.
- **Hidden files**: the button with the eye shows or hides them.
- **Tabs**: open a folder in a new tab from its menu. Dropping files on a tab copies them there.
- **Split a tab** with the button at the right of the tabs, and drag files from one side to the
  other. The sidebar opens places and connections in the side you used last, so each side can be
  on a different server. Drag the border between them to resize.
- **Copy to…** lets you choose a connection and a folder on it. It connects first when needed.
- **Copy path** puts the full path on the clipboard: `/var/www/index.html`, `bucket/photos/a.jpg`,
  or `My Drive/Photos/a.jpg`.
- **Right-click** for Open, Open with, Copy, Copy to, Copy path, Paste, Rename, New folder,
  Download to, Delete and Properties. Properties shows the size of a folder, adding it up while you watch, and the
  permissions, which you can change.
- **Drag and drop always copies**, between folders, tabs, connections and other apps. When a name
  is taken you choose: replace, keep both or skip.
- **Dragging out of a server** needs the files on your disk first. Drive starts downloading them
  when the drag begins. If they are not there yet when you leave the window, it tells you, and
  the next drag works at once. *Download to…* does the same without dragging.
- **Opening a file** from a server opens a copy. Changes to it are **not** sent back: copy the
  file to the server again yourself.
- **The bar at the bottom** shows whether the connection works. When it was lost, click it to
  connect again. S3, Google Drive and FTP only notice this when they are used, as they keep no
  connection open.
- **Logs**: the button at the right of that bar shows what happens on all connections. Drag the
  upper edge of the panel to resize it. Logs are kept in memory only, and are gone when you quit.
- **The sidebar** can be hidden, and resized by dragging its edge.

| Keys (Ctrl instead of ⌘ on Linux and Windows) | |
| --- | --- |
| ⏎, ⌘↓ / ⌘↑, ⌫ | Open / enclosing folder |
| ⌘[ ⌘], side buttons of the mouse | Back, forward |
| Arrows, with ⇧ to extend, ⌘A | Select |
| ⌘C ⌘V | Copy, paste |
| ⌘⇧C, ⌘⌥C | Copy to…, copy path |
| F2, ⌘⇧N, ⌘⌫ | Rename, new folder, delete |
| ⌘I | Properties |
| ⌘1 … ⌘4 | Icons, list, tree, columns |
| ⌘⇧. | Hidden files |
| ⌘R | Refresh |
| ⌘T, ⌘W, Ctrl+Tab | New tab, close tab, next tab |
| ⌘\, F6 | Split the tab or join it, other side |
| ⌘N | New connection |
| ⌘B, ⌘J | Sidebar, logs |

In a terminal, Ctrl keys go to the server. On Linux and Windows, use Ctrl+Shift with C, V, T
and W there.

### Limits

- Moving files (cut and paste), syncing, searching in subfolders, and thumbnails of videos, HEIC
  and RAW photos are not there.
- On Linux with X11, files cannot be dragged out to other apps, only under Wayland. *Download
  to…* works everywhere.
- On Windows, *Open with* shows the dialog of Windows.
- The terminal does not send mouse clicks to programs, and has no support for input methods.

## Installing

Get the file for your system from the [releases page](https://github.com/iagapie/drive/releases).

- **Linux** (amd64, arm64): `.deb`, `.rpm`, or the `.AppImage`, which runs without installing. A
  working Vulkan driver is needed.
- **macOS** (Apple silicon): `.dmg`. The app is not notarized, so macOS blocks it the first
  time: open **System Settings → Privacy & Security** and choose **Open Anyway**.
- **Windows** (amd64, arm64): the installer, or the `.zip` with only the program. It is not
  signed, so SmartScreen may warn: **More info → Run anyway**.

## Development

You need a current stable Rust, and on Linux the packages listed in
[`.github/actions/setup/action.yml`](.github/actions/setup/action.yml).

```bash
cargo run -p drive
```

| Folder | |
| --- | --- |
| `crates/core` | Providers, tunnel, saved connections, copying, the journal. Knows nothing of the UI. |
| `crates/app` | The app |
| `assets` | Icons |

To add a kind of connection, see [Adding a provider](docs/adding-a-provider.md).

```bash
cargo test --workspace
```

The tests against real servers need Docker:

```bash
docker compose -f crates/core/tests/servers/compose.yaml up -d --build --wait
```

```bash
cargo test -p drive-core -- --include-ignored
```

`crates/app/tests/window.rs` drives the real window without a screen. It can also play a script
and take pictures; the commands are in the file.

### Releasing

Set the version in `Cargo.toml`, commit, and push a tag with the same version (`v0.2.0`). GitHub
Actions builds the packages and publishes the release. To build one yourself, install
`cargo-packager` and run `cargo packager --release`.

## License

[MIT](LICENSE)
