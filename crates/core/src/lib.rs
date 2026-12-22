//! Everything Drive knows about storage: the provider contract, the providers, the SSH
//! tunnel, saved connections and the copy engine. No UI code lives here.

pub mod journal;
pub mod net;
pub mod profile;
pub mod provider;
pub mod providers;
pub mod ssh;
pub mod transfer;
pub mod watched;

pub use provider::{Details, Entry, Kind, Provider, ProviderInfo, Reader, Usage};
