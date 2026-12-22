//! One test for every provider: whatever holds here is what the app relies on. Those that
//! need a server are ignored unless asked for:
//!   docker compose -f crates/core/tests/servers/compose.yaml up -d --build --wait
//!   cargo test -p drive-core -- --include-ignored

mod fake_gdrive;

use std::{collections::BTreeSet, sync::Arc};

use drive_core::{
    Entry, Provider,
    profile::{Profile, TUNNEL, TUNNEL_ENABLED},
    provider,
    ssh::UnknownHost,
};
use tokio::io::AsyncReadExt;

/// Spaces, quotes, shell syntax, URL syntax, unicode, and a name that looks like an option.
const NAMES: &[&str] = &[
    "plain.txt",
    "with space.txt",
    "it's \"quoted\" $(rm) `x` ; &.txt",
    "100% + ünïcödé? #1.txt",
    "-rf",
    ".hidden",
];

fn data(bytes: &[u8]) -> provider::Reader {
    Box::pin(std::io::Cursor::new(bytes.to_vec()))
}

async fn read(p: &dyn Provider, e: &Entry) -> Vec<u8> {
    let mut out = Vec::new();
    p.read(e)
        .await
        .unwrap()
        .read_to_end(&mut out)
        .await
        .unwrap();
    out
}

async fn find(p: &dyn Provider, dir: &str, name: &str) -> Option<Entry> {
    p.list(dir)
        .await
        .unwrap()
        .into_iter()
        .find(|e| e.name == name)
}

async fn contract(p: Arc<dyn Provider>, home: Option<&str>) {
    let p = p.as_ref();
    let start = p.start().await.unwrap();
    let home = home.unwrap_or(&start.last().unwrap().id);
    let name = format!("drive test {:08x}", rand::random::<u32>());
    let root = provider::mkdir(p, home, &name).await.unwrap();
    assert!(root.is_dir());
    let mut trail = start.clone();
    trail.push(root.clone());
    let path = p.path(&trail);
    assert!(path.trim_end_matches('/').ends_with(&name), "{path}");
    assert!(
        provider::mkdir(p, home, &name).await.is_err(),
        "the name is taken"
    );
    assert_eq!(p.list(&root.id).await.unwrap(), [], "a new folder is empty");

    // Names and contents survive.
    let mut names = BTreeSet::new();
    for name in NAMES {
        let name = p.clean_name(name);
        p.write(
            &root.id,
            &name,
            Some(name.len() as u64),
            None,
            data(name.as_bytes()),
        )
        .await
        .unwrap();
        names.insert(name);
    }
    // A server may refuse this one, but not store it as something else.
    let odd = p.clean_name("back\\slash.txt");
    if p.write(&root.id, &odd, None, None, data(odd.as_bytes()))
        .await
        .is_ok()
    {
        names.insert(odd);
    }
    let list = p.list(&root.id).await.unwrap();
    assert_eq!(
        list.iter().map(|e| e.name.clone()).collect::<BTreeSet<_>>(),
        names
    );
    for e in &list {
        assert_eq!(read(p, e).await, e.name.as_bytes());
        assert_eq!(e.size, Some(e.name.len() as u64), "{}", e.name);
        let age = jiff::Timestamp::now().as_second() - e.modified.unwrap();
        assert!(age.abs() < 300, "{} is {age}s old", e.name);
        p.details(e).await.unwrap();
    }

    // Large enough for several chunks, parts and round trips.
    let big: Vec<u8> = (0..20_000_000u32)
        .map(|i| (i * 7 + i / 251) as u8)
        .collect();
    p.write(
        &root.id,
        "big.bin",
        Some(big.len() as u64),
        None,
        data(&big),
    )
    .await
    .unwrap();
    let e = find(p, &root.id, "big.bin").await.unwrap();
    assert!(read(p, &e).await == big, "big.bin came back different");

    // Replacing, also with data of unknown size.
    p.write(&root.id, "big.bin", None, Some(&e), data(b"small"))
        .await
        .unwrap();
    let e = find(p, &root.id, "big.bin").await.unwrap();
    assert_eq!(read(p, &e).await, b"small");
    p.write(&root.id, "empty", Some(0), None, data(b""))
        .await
        .unwrap();
    let empty = find(p, &root.id, "empty").await.unwrap();
    assert_eq!((empty.size, read(p, &empty).await), (Some(0), vec![]));

    // A write that fails half way leaves the old file, and nothing else.
    let before = p.list(&root.id).await.unwrap().len();
    let broken =
        data(&big[..9_000_000]).chain(tokio_util::io::StreamReader::new(futures::stream::iter([
            Err::<std::io::Cursor<Vec<u8>>, _>(std::io::Error::other("lost the connection")),
        ])));
    let result = p
        .write(&root.id, "big.bin", None, Some(&e), Box::pin(broken))
        .await;
    assert!(result.is_err());
    let e = find(p, &root.id, "big.bin").await.unwrap();
    assert_eq!(read(p, &e).await, b"small");
    assert_eq!(
        p.list(&root.id).await.unwrap().len(),
        before,
        "a partial file stayed"
    );

    // Folders, renaming, and what a rename must not overwrite.
    let sub = provider::mkdir(p, &root.id, "sub folder's").await.unwrap();
    let deep = provider::mkdir(p, &sub.id, "deep").await.unwrap();
    p.write(&deep.id, "leaf", Some(4), None, data(b"leaf"))
        .await
        .unwrap();
    assert!(
        provider::rename(p, &root.id, &e, "plain.txt")
            .await
            .is_err()
    );
    provider::rename(p, &root.id, &e, "renamed it's.bin")
        .await
        .unwrap();
    let e = find(p, &root.id, "renamed it's.bin").await.unwrap();
    provider::rename(p, &root.id, &sub, "moved").await.unwrap();
    let sub = find(p, &root.id, "moved").await.unwrap();
    let deep = find(p, &sub.id, "deep").await.unwrap();
    let leaf = find(p, &deep.id, "leaf").await.unwrap();
    assert_eq!(read(p, &leaf).await, b"leaf");

    // Copying on the server, where there is such a thing.
    if p.copy(&e, &sub.id, "copy.bin", None).await.unwrap() {
        let copy = find(p, &sub.id, "copy.bin").await.unwrap();
        assert_eq!(read(p, &copy).await, b"small");
        p.remove(&copy).await.unwrap();
    }
    if p.copy(&sub, &root.id, "twin", None).await.unwrap() {
        let twin = find(p, &root.id, "twin").await.unwrap();
        assert!(find(p, &twin.id, "deep").await.is_some());
        p.remove(&twin).await.unwrap();
    }

    let usage = p.usage(&root, &|_| {}).await.unwrap();
    let bytes = names.iter().map(|n| n.len() as u64).sum::<u64>() + 5 + 4;
    assert_eq!((usage.files, usage.bytes), (names.len() as u64 + 3, bytes));

    if e.mode.is_some() && p.details(&e).await.unwrap().can_set_mode {
        p.set_mode(&e, 0o640).await.unwrap();
        let e = find(p, &root.id, &e.name).await.unwrap();
        assert_eq!(e.mode, Some(0o640));
        // Replacing keeps the permissions.
        p.write(&root.id, &e.name, Some(1), Some(&e), data(b"x"))
            .await
            .unwrap();
        assert_eq!(find(p, &root.id, &e.name).await.unwrap().mode, Some(0o640));
    }

    p.remove(&e).await.unwrap();
    assert!(find(p, &root.id, &e.name).await.is_none());
    p.remove(&root).await.unwrap();
    assert!(find(p, home, &name).await.is_none());
    assert!(p.list(&root.id).await.is_err() || p.list(&root.id).await.unwrap().is_empty());
}

fn profile(provider: &str, values: &[(&str, &str)]) -> Profile {
    let mut p = Profile {
        provider: provider.into(),
        ..Default::default()
    };
    for (k, v) in values {
        p.values.set(k, *v);
    }
    p.fill_defaults();
    p
}

fn through_tunnel(mut p: Profile) -> Profile {
    p.values.set(TUNNEL_ENABLED, "true");
    for (k, v) in SSH {
        p.values.set(&format!("{TUNNEL}{k}"), *v);
    }
    p.fill_defaults();
    p
}

const SSH: &[(&str, &str)] = &[
    ("host", "127.0.0.1"),
    ("port", "22022"),
    ("user", "drive"),
    ("auth", "password"),
    ("password", "test"),
];

async fn connect(p: &Profile) -> anyhow::Result<Arc<dyn Provider>> {
    Ok(p.connect(Arc::new(|_, _| {}), Arc::new(|_| {})).await?)
}

/// Connects the way the app does: every new host key is shown to the user, then trusted.
async fn trusting(mut p: Profile) -> Arc<dyn Provider> {
    loop {
        match connect(&p).await {
            Ok(provider) => return provider,
            Err(e) => match e.downcast_ref::<UnknownHost>() {
                Some(u) => p.values.set(&u.key, u.fingerprint.clone()),
                None => panic!("{e:#}"),
            },
        }
    }
}

fn ftp(host: &str, port: &str, tls: &str) -> Profile {
    let login = [
        ("user", "drive"),
        ("password", "test"),
        ("any_cert", "true"),
    ];
    let mut values = vec![("host", host), ("port", port), ("tls", tls)];
    values.extend(login);
    profile("ftp", &values)
}

/// The bucket is not Drive's to create.
fn s3(endpoint: &str) -> Profile {
    let made = std::process::Command::new("curl")
        .args(["-sf", "-X", "PUT", "--user", "drive:drive-test"])
        .args([
            "--aws-sigv4",
            "aws:amz:us-east-1:s3",
            "http://127.0.0.1:22900/bucket",
        ])
        .status();
    // It fails when the bucket exists.
    made.expect("curl is needed to create the test bucket");
    profile(
        "s3",
        &[
            ("access_key", "drive"),
            ("secret_key", "drive-test"),
            ("endpoint", endpoint),
            ("bucket", "bucket"),
            ("path_style", "true"),
        ],
    )
}

#[tokio::test]
async fn local() {
    let dir = tempfile::tempdir().unwrap();
    let p = drive_core::providers::local::Local { trash: false };
    contract(Arc::new(p), dir.path().to_str()).await;
}

#[tokio::test]
async fn gdrive() {
    let p = fake_gdrive::connect().await;
    contract(p.clone(), None).await;

    let home = p.start().await.unwrap().last().unwrap().id.clone();
    p.write(&home, "a.png", None, None, data(b"large"))
        .await
        .unwrap();
    let file = find(p.as_ref(), &home, "a.png").await.unwrap();
    let mut small = String::new();
    let mut picture = p.thumbnail(&file).await.unwrap().unwrap();
    picture.read_to_string(&mut small).await.unwrap();
    assert_eq!(small, "a small a.png");
}

macro_rules! on_servers {
    ($($name:ident: $profile:expr;)*) => {$(
        #[tokio::test]
        #[ignore = "needs the servers in tests/servers"]
        async fn $name() {
            contract(trusting($profile).await, None).await;
        }
    )*};
}

// Through the tunnel, servers go by the names only the SSH server can resolve.
on_servers! {
    sftp: profile("sftp", SSH);
    sftp_tunnel: through_tunnel(profile("sftp", &[&[("host", "ssh")], &SSH[2..]].concat()));
    ssh: profile("ssh", SSH);
    ssh_tunnel: through_tunnel(profile("ssh", &[&[("host", "ssh")], &SSH[2..]].concat()));
    ftp_mlsd: ftp("127.0.0.1", "22021", "none");
    ftp_tls: ftp("127.0.0.1", "22021", "explicit");
    ftp_tls_tunnel: through_tunnel(ftp("ftp", "21", "explicit"));
    ftp_list: ftp("127.0.0.1", "22121", "none");
    ftp_list_tunnel: through_tunnel(ftp("vsftpd", "21", "none"));
    s3_direct: s3("http://127.0.0.1:22900");
    s3_tunnel: through_tunnel(s3("http://s3:9000"));
}

#[tokio::test]
#[ignore = "needs the servers in tests/servers"]
async fn refuses_a_changed_host_key() {
    let mut p = profile("sftp", SSH);
    p.values.set(
        "host_key",
        "SHA256:AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA",
    );
    let e = connect(&p).await.err().unwrap();
    assert!(
        e.downcast_ref::<UnknownHost>().is_none(),
        "it must not offer to trust the new one"
    );
    assert!(format!("{e:#}").contains("changed"), "{e:#}");
}
