//! Opening a connection, with the questions that may come up on the way.

use std::sync::Arc;

use anyhow::{Result, bail};
use drive_core::{
    profile::{Profile, Store},
    ssh::UnknownHost,
    watched::Watched,
};
use futures::{StreamExt, channel::mpsc};
use gpui::{App, Global, Task, Window};

use crate::{dialogs, runtime, ui::Look};

pub struct Profiles(pub Arc<Store>);
impl Global for Profiles {}

pub fn store(cx: &App) -> Arc<Store> {
    cx.global::<Profiles>().0.clone()
}

/// Reads a saved connection with its secrets. The keychain may stop to ask the user.
pub fn load(id: &str, cx: &App) -> impl Future<Output = Result<Profile>> + use<> {
    let (store, id) = (store(cx), id.to_string());
    runtime::run(cx, async move {
        tokio::task::spawn_blocking(move || store.get(&id)).await?
    })
}

/// Connects. An unknown host key is shown to the user, and saved once trusted. The profile
/// comes back too, with what was learnt on the way (fingerprints, tokens).
pub fn connect(
    mut profile: Profile,
    window: &mut Window,
    cx: &mut App,
) -> Task<Result<(Profile, Arc<Watched>)>> {
    let store = store(cx);
    window.spawn(cx, async move |cx| {
        // An unsaved connection only keeps what it learns in memory.
        let keep = |profile: &mut Profile, key: &str, value: &str| -> Result<()> {
            profile.values.set(key, value);
            if !profile.id.is_empty() {
                store.set_value(&profile.id, key, value)?;
            }
            Ok(())
        };
        loop {
            let (learnt_tx, mut learnt) = mpsc::unbounded::<(String, String)>();
            let (url_tx, mut urls) = mpsc::unbounded::<String>();
            let attempt = profile.clone();
            let job = cx.update(|_, cx| {
                runtime::run(cx, async move {
                    let remember = move |k: &str, v: &str| {
                        let _ = learnt_tx.unbounded_send((k.into(), v.into()));
                    };
                    let open_url = move |url: &str| {
                        let _ = url_tx.unbounded_send(url.into());
                    };
                    attempt
                        .connect(Arc::new(remember), Arc::new(open_url))
                        .await
                })
            })?;
            let browser = cx.update(|_, cx| {
                cx.spawn(async move |cx| {
                    while let Some(url) = urls.next().await {
                        cx.update(|cx| cx.open_url(&url));
                    }
                })
            })?;
            let result = job.await;
            drop(browser);
            while let Ok((key, value)) = learnt.try_recv() {
                keep(&mut profile, &key, &value)?;
            }
            let error = match result {
                Ok(provider) => return Ok((profile, provider)),
                Err(error) => error,
            };
            let Some(unknown) = error.downcast_ref::<UnknownHost>() else {
                return Err(error);
            };
            let answer = cx.update(|window, cx| {
                let text = format!(
                    "Drive connects to {} for the first time. Compare its fingerprint with the \
                     one its administrator gave you:\n\n{}",
                    unknown.host, unknown.fingerprint
                );
                dialogs::confirm(
                    "Trust this server?",
                    text,
                    "Trust",
                    Look::Primary,
                    window,
                    cx,
                )
            })?;
            if answer.await.is_err() {
                bail!("The server was not trusted")
            }
            keep(&mut profile, &unknown.key, &unknown.fingerprint)?;
        }
    })
}
