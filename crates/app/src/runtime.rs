//! Providers run on tokio, the interface on GPUI's own executor. This is the bridge.

use anyhow::Result;
use gpui::{App, Global};
use tokio_util::task::AbortOnDropHandle;

pub struct Runtime(tokio::runtime::Runtime);

impl Global for Runtime {}

impl Runtime {
    pub fn install(cx: &mut App) -> Result<()> {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            // The work is waiting for the network and the disk.
            .worker_threads(2)
            .enable_all()
            .build()?;
        cx.set_global(Self(runtime));
        Ok(())
    }
}

/// Runs work for a provider; await the result in `cx.spawn`. Dropping it stops the work.
pub fn run<T: Send + 'static, F: Future<Output = Result<T>> + Send + 'static>(
    cx: &App,
    work: F,
) -> impl Future<Output = Result<T>> + use<T, F> {
    let handle = AbortOnDropHandle::new(cx.global::<Runtime>().0.spawn(work));
    async move { handle.await? }
}
