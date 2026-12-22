//! Saved connections. Settings live in a JSON file in the user's configuration folder;
//! secrets live in the system keychain.

use std::{
    collections::BTreeMap,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use anyhow::{Context, Result, anyhow, bail};
use serde::{Deserialize, Serialize};

use crate::{
    journal,
    net::Net,
    provider::{Connect, Field, FieldKind, OpenUrl, ProviderInfo, Remember},
    providers,
    ssh::{self, SshConfig},
    watched::Watched,
};

const SERVICE: &str = "com.iagapie.drive";
/// Settings of the tunnel's SSH server start with this.
pub const TUNNEL: &str = "tunnel.";
pub const TUNNEL_ENABLED: &str = "tunnel.enabled";

/// The settings of a connection by field key.
#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct Values(pub BTreeMap<String, String>);

impl Values {
    pub fn get(&self, key: &str) -> &str {
        self.0.get(key).map_or("", |v| v.trim())
    }
    /// The value exactly as typed: spaces may belong to a password.
    pub fn raw(&self, key: &str) -> &str {
        self.0.get(key).map_or("", |v| v)
    }
    pub fn set(&mut self, key: &str, value: impl Into<String>) {
        self.0.insert(key.into(), value.into());
    }
    pub fn is_on(&self, key: &str) -> bool {
        self.get(key) == "true"
    }
    pub fn port(&self, key: &str, default: u16) -> Result<u16> {
        match self.get(key) {
            "" => Ok(default),
            v => v.parse().map_err(|_| anyhow!("“{v}” is not a port number")),
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Serialize, Deserialize)]
pub struct Profile {
    pub id: String,
    pub name: String,
    /// `#rrggbb`, or empty.
    #[serde(default)]
    pub color: String,
    pub provider: String,
    #[serde(default)]
    pub values: Values,
}

impl Profile {
    pub fn info(&self) -> Result<&'static ProviderInfo> {
        providers::find(&self.provider)
            .ok_or_else(|| anyhow!("This version of Drive does not know “{}”", self.provider))
    }

    /// Every setting: the provider's, then the tunnel's with its prefix.
    pub fn fields(&self) -> Vec<(String, Field)> {
        let own = self.info().map_or(&[][..], |i| i.fields);
        own.iter()
            .map(|f| (f.key.to_string(), *f))
            .chain(
                ssh::FIELDS
                    .iter()
                    .map(|f| (format!("{TUNNEL}{}", f.key), *f)),
            )
            .collect()
    }

    /// Whether a field applies, given the values of the others.
    pub fn applies(&self, key: &str, field: &Field) -> bool {
        let prefix = &key[..key.len() - field.key.len()];
        if prefix == TUNNEL && !self.values.is_on(TUNNEL_ENABLED) {
            return false;
        }
        field
            .when
            .is_none_or(|(k, v)| self.values.get(&format!("{prefix}{k}")) == v)
    }

    pub fn fill_defaults(&mut self) {
        for (key, field) in self.fields() {
            if !field.default.is_empty() && !self.values.0.contains_key(&key) {
                self.values.set(&key, field.default);
            }
        }
    }

    pub fn validate(&self) -> Result<()> {
        self.info()?;
        for (key, field) in self.fields() {
            if field.required && self.applies(&key, &field) && self.values.get(&key).is_empty() {
                let place = if key.starts_with(TUNNEL) {
                    "SSH tunnel: "
                } else {
                    ""
                };
                bail!("{place}{} is required", field.label)
            }
        }
        Ok(())
    }

    /// Opens the tunnel, when there is one, and then the provider.
    pub async fn connect(&self, remember: Remember, open_url: OpenUrl) -> Result<Arc<Watched>> {
        self.validate()?;
        journal::info(&self.name, "Connecting");
        let result = self.open(remember, open_url).await;
        match &result {
            Ok(_) => journal::info(&self.name, "Connected"),
            Err(e) if e.is::<ssh::UnknownHost>() => {
                journal::info(&self.name, "The server is not trusted yet")
            }
            Err(e) => journal::error(&self.name, format!("Not connected: {e:#}")),
        }
        result
    }

    async fn open(&self, remember: Remember, open_url: OpenUrl) -> Result<Arc<Watched>> {
        let net = if self.values.is_on(TUNNEL_ENABLED) {
            let config = SshConfig::new(&self.values, TUNNEL)?;
            let through = format!("Open an SSH tunnel through {}", config.host);
            journal::info(&self.name, through);
            Net::tunnel(config).await?
        } else {
            Net::direct()
        };
        let values = self.values.clone();
        let connect = Connect {
            values,
            net: net.clone(),
            remember,
            open_url,
        };
        let provider = (self.info()?.connect)(connect).await?;
        Ok(Watched::new(&self.name, provider, net))
    }

    fn secret_keys(&self) -> Vec<String> {
        self.fields()
            .into_iter()
            .filter(|(_, f)| matches!(f.kind, FieldKind::Secret | FieldKind::Token))
            .map(|(k, _)| k)
            .collect()
    }
}

/// Where secrets are kept. Tests use memory instead of the keychain.
pub trait Secrets: Send + Sync {
    fn load(&self, id: &str) -> Result<BTreeMap<String, String>>;
    fn save(&self, id: &str, values: &BTreeMap<String, String>) -> Result<()>;
    fn delete(&self, id: &str) -> Result<()>;
}

pub struct Keychain;

impl Secrets for Keychain {
    fn load(&self, id: &str) -> Result<BTreeMap<String, String>> {
        match keyring::Entry::new(SERVICE, id)?.get_password() {
            Ok(json) => Ok(serde_json::from_str(&json)?),
            Err(keyring::Error::NoEntry) => Ok(BTreeMap::new()),
            Err(err) => Err(anyhow!(err).context("Cannot read the system keychain")),
        }
    }
    fn save(&self, id: &str, values: &BTreeMap<String, String>) -> Result<()> {
        if values.is_empty() {
            return self.delete(id);
        }
        keyring::Entry::new(SERVICE, id)?
            .set_password(&serde_json::to_string(values)?)
            .context("Cannot save to the system keychain")
    }
    fn delete(&self, id: &str) -> Result<()> {
        match keyring::Entry::new(SERVICE, id)?.delete_credential() {
            Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
            Err(err) => Err(anyhow!(err).context("Cannot delete from the system keychain")),
        }
    }
}

pub struct Store {
    path: PathBuf,
    secrets: Box<dyn Secrets>,
    profiles: Mutex<Vec<Profile>>,
}

pub fn config_dir() -> Result<PathBuf> {
    Ok(dirs::config_dir()
        .ok_or_else(|| anyhow!("No configuration folder"))?
        .join("drive"))
}

impl Store {
    pub fn open(path: PathBuf, secrets: Box<dyn Secrets>) -> Result<Self> {
        let profiles = match std::fs::read(&path) {
            // A damaged file is an error, not an empty list: saving would overwrite it.
            Ok(json) => serde_json::from_slice(&json)
                .with_context(|| format!("{} is damaged", path.display()))?,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => Vec::new(),
            Err(err) => return Err(err).with_context(|| format!("Cannot read {}", path.display())),
        };
        Ok(Self {
            path,
            secrets,
            profiles: Mutex::new(profiles),
        })
    }

    /// The saved connections, without secrets.
    pub fn list(&self) -> Vec<Profile> {
        self.profiles.lock().unwrap().clone()
    }

    /// A saved connection with its secrets.
    pub fn get(&self, id: &str) -> Result<Profile> {
        let mut p = self
            .list()
            .into_iter()
            .find(|p| p.id == id)
            .ok_or_else(|| anyhow!("The connection no longer exists"))?;
        p.values.0.extend(self.secrets.load(id)?);
        Ok(p)
    }

    /// Adds or updates a connection, giving it an id when it has none.
    pub fn save(&self, mut profile: Profile) -> Result<Profile> {
        if profile.id.is_empty() {
            profile.id = format!("{:016x}", rand::random::<u64>());
        }
        let mut secrets = BTreeMap::new();
        let mut public = profile.clone();
        for key in profile.secret_keys() {
            if let Some(v) = public.values.0.remove(&key).filter(|v| !v.is_empty()) {
                secrets.insert(key, v);
            }
        }
        public.values.0.retain(|_, v| !v.is_empty());
        self.secrets.save(&profile.id, &secrets)?;
        let mut list = self.profiles.lock().unwrap();
        let mut next = list.clone();
        match next.iter_mut().find(|p| p.id == public.id) {
            Some(p) => *p = public,
            None => next.push(public),
        }
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        *list = next;
        Ok(profile)
    }

    pub fn set_value(&self, id: &str, key: &str, value: &str) -> Result<()> {
        let mut p = self.get(id)?;
        p.values.set(key, value);
        self.save(p).map(drop)
    }

    pub fn delete(&self, id: &str) -> Result<()> {
        let mut list = self.profiles.lock().unwrap();
        let next: Vec<_> = list.iter().filter(|p| p.id != id).cloned().collect();
        write_atomic(&self.path, &serde_json::to_vec_pretty(&next)?)?;
        *list = next;
        self.secrets.delete(id)
    }
}

/// Writes a file only its owner can read, all at once.
pub fn write_atomic(path: &Path, data: &[u8]) -> Result<()> {
    use std::io::Write;
    let dir = path.parent().ok_or_else(|| anyhow!("bad path"))?;
    std::fs::create_dir_all(dir)?;
    let tmp = path.with_extension(format!("{:08x}.tmp", rand::random::<u32>()));
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    let result = (|| {
        let mut f = options.open(&tmp)?;
        f.write_all(data)?;
        f.sync_all()?;
        std::fs::rename(&tmp, path)
    })();
    if result.is_err() {
        let _ = std::fs::remove_file(&tmp);
    }
    result.with_context(|| format!("Cannot write {}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Default)]
    struct Memory(Mutex<BTreeMap<String, BTreeMap<String, String>>>);
    impl Secrets for Arc<Memory> {
        fn load(&self, id: &str) -> Result<BTreeMap<String, String>> {
            Ok(self.0.lock().unwrap().get(id).cloned().unwrap_or_default())
        }
        fn save(&self, id: &str, v: &BTreeMap<String, String>) -> Result<()> {
            self.0.lock().unwrap().insert(id.into(), v.clone());
            Ok(())
        }
        fn delete(&self, id: &str) -> Result<()> {
            self.0.lock().unwrap().remove(id);
            Ok(())
        }
    }

    #[test]
    fn secrets_stay_out_of_the_file() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("connections.json");
        let secrets = Arc::new(Memory::default());
        let store = Store::open(path.clone(), Box::new(secrets.clone())).unwrap();
        let mut p = Profile {
            name: "Web".into(),
            provider: "sftp".into(),
            ..Default::default()
        };
        for (k, v) in [
            ("host", "h"),
            ("password", "s3cret"),
            ("tunnel.password", "t0psecret"),
        ] {
            p.values.set(k, v);
        }
        let saved = store.save(p).unwrap();

        let file = std::fs::read_to_string(&path).unwrap();
        assert!(
            !file.contains("s3cret") && !file.contains("t0psecret"),
            "{file}"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                std::fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        let again = Store::open(path.clone(), Box::new(secrets.clone())).unwrap();
        assert_eq!(again.get(&saved.id).unwrap().values, saved.values);
        assert_eq!(again.list()[0].values.get("password"), "");

        again.delete(&saved.id).unwrap();
        assert!(again.list().is_empty() && secrets.0.lock().unwrap().is_empty());

        std::fs::write(&path, "{oops").unwrap();
        assert!(Store::open(path, Box::new(secrets)).is_err());
    }

    #[test]
    fn fields_apply_by_section() {
        let mut p = Profile {
            provider: "sftp".into(),
            ..Default::default()
        };
        p.fill_defaults();
        assert_eq!(p.values.get("tunnel.port"), "22");
        assert!(p.validate().unwrap_err().to_string().contains("Host"));
        p.values.set("host", "h");
        p.values.set("user", "u");
        p.validate().unwrap();
        p.values.set(TUNNEL_ENABLED, "true");
        assert!(
            p.validate()
                .unwrap_err()
                .to_string()
                .starts_with("SSH tunnel: ")
        );
        let f = ssh::FIELDS.iter().find(|f| f.key == "password").unwrap();
        p.values.set("tunnel.auth", "password");
        assert!(p.applies("tunnel.password", f) && !p.applies("password", f));
    }
}
