//! The registry. Adding a provider means adding a module and one line here.

pub mod ftp;
pub mod gdrive;
pub mod local;
pub mod s3;
pub mod sftp;
pub mod ssh;

use crate::provider::ProviderInfo;

/// The kinds of connection offered in the dialog, in order.
pub static ALL: [&ProviderInfo; 5] = [
    &s3::INFO,
    &gdrive::INFO,
    &ftp::INFO,
    &sftp::INFO,
    &ssh::INFO,
];

pub fn find(id: &str) -> Option<&'static ProviderInfo> {
    ALL.iter().copied().find(|p| p.id == id)
}
