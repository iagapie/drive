# Adding a provider

A provider is one file in `crates/core/src/providers/` and one line in the list. The connection
dialog, the SSH tunnel, the four views, copying, dragging, Properties, the logs and the state of
the connection work without any other change.

## 1. Describe it

```rust
// crates/core/src/providers/webdav.rs
use std::sync::Arc;

use anyhow::Result;
use async_trait::async_trait;

use crate::{
    net::Http,
    provider::{Connect, Details, Entry, Field, Kind, Provider, ProviderInfo, Reader},
};

pub static INFO: ProviderInfo = ProviderInfo {
    id: "webdav",       // saved with the connection: never change it
    label: "WebDAV",
    icon: "globe",      // a Lucide icon
    note: "",           // shown above the fields
    fields: &[
        Field::text("url", "Address").placeholder("https://dav.example.com").required(),
        Field::text("user", "User"),
        Field::secret("password", "Password"),
    ],
    connect: |c| Box::pin(connect(c)),
};
```

The dialog is made from `fields`. The kinds are `text`, `secret` (kept in the keychain), and with
`Field::of`: `File`, `Switch`, `Select` and `Token` (a secret the provider saves itself after
signing in). `.when("auth", "password")` shows a field only while another one has that value. Do
not start a key with `tunnel.`: those belong to the SSH tunnel.

## 2. Connect

```rust
struct WebDav {
    http: Http,
    url: String,
}

async fn connect(c: Connect) -> Result<Arc<dyn Provider>> {
    let p = WebDav { http: c.net.http()?, url: c.values.get("url").into() };
    p.list("/").await?; // a wrong password has to show now
    Ok(Arc::new(p))
}
```

**Always go through `c.net`**, or the SSH tunnel is silently ignored:

- `c.net.http()?` for HTTP. It is a `reqwest::Client` that keeps the tunnel open.
- `c.net.dial(host, port).await?` for anything else. It returns a `TcpStream`.

`c.remember` saves a value learnt while connecting, and `c.open_url` opens the user's browser.

## 3. Implement `Provider`

The contract is in [`provider.rs`](../crates/core/src/provider.rs). These have to be written:

| Method | What it must do |
| --- | --- |
| `start` | The folders from the root to where a new tab opens |
| `list` | The entries of a folder, all pages, without `.` and `..` |
| `details` | What Properties shows: owner, access list, anything else |
| `read` | A stream. Do not load the file into memory |
| `write` | Create a file, or replace `replace` |
| `mkdir`, `remove`, `rename` | `remove` deletes a folder with everything in it, and never follows links |

These have a default that you replace when the storage can do better:

| Method | Default |
| --- | --- |
| `is_open` | `true`. Return `false` when a session you hold was closed |
| `copy` | `false`: the data goes through this computer |
| `usage` | Lists every subfolder |
| `thumbnail` | None: the app reads image files whole. Replace it when the storage has small pictures |
| `set_mode` | Fails. Set `can_set_mode` in `details` when you write it |
| `removes_forever` | `true`. Return `false` when there is a trash |
| `path` | The id of the entry. Replace it when ids are not paths: it is what *Copy path* gives |
| `download_name`, `clean_name`, `ignores_case` | The name as it is, without `/`; case matters |
| `has_shell`, `shell` | No terminal |

Things that are easy to get wrong:

- **`Entry::id` is yours.** It can be a path or an opaque id. Nothing else looks inside it.
- **An interrupted `write` must leave the old file as it was**, and no partial one under the real
  name. Write to `temp_name(name)` and rename, or use an upload that only appears at the end.
- **Connect again by yourself** when the server closed an idle connection. The reconnect button
  only calls `start` and `list`.
- **Names are data.** Quote them for shells and URLs. The contract test uses quotes, spaces,
  `$(…)`, `%`, `#` and a leading `-`.
- Name the file in errors (`with_context(|| format!("Cannot open {name}"))`): the user sees them.
  Never put a password or a token in one, as they are written to the logs.

## 4. Add it to the list

In [`providers/mod.rs`](../crates/core/src/providers/mod.rs):

```rust
pub mod webdav;

pub static ALL: [&ProviderInfo; 6] =
    [&s3::INFO, &gdrive::INFO, &ftp::INFO, &sftp::INFO, &ssh::INFO, &webdav::INFO];
```

## 5. Test it

One test checks every provider: names, large files, replacing, interrupted writes, renaming,
copying, sizes, permissions and deleting. Add a server to
[`tests/servers/compose.yaml`](../crates/core/tests/servers/compose.yaml) and a test in
[`tests/contract.rs`](../crates/core/tests/contract.rs) for a direct connection and one through
the tunnel, like those that are there. Then:

```bash
docker compose -f crates/core/tests/servers/compose.yaml up -d --build --wait
```

```bash
cargo test -p drive-core --test contract webdav -- --include-ignored
```

A service without a server you can run yourself can be replaced by a small fake one, like
[`tests/fake_gdrive`](../crates/core/tests/fake_gdrive/mod.rs).

## Before you send it

- [ ] The contract test passes, directly and through the tunnel
- [ ] A wrong password and an unreachable server give messages that say what to do
- [ ] Secrets use `Field::secret` or `Token`
- [ ] The table in the README has a line for it
