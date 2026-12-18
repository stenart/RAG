//! Obtain a provider's API key only when building a client or checking credentials.
//! The CLI can manage platform entries, but never displays their contents.
use std::{env, sync::Arc};

use anyhow::{Context, Result, anyhow, ensure};
use keyring_core::{CredentialStore, Entry, Error};
use reqwest::Url;
use zeroize::Zeroizing;

use crate::config::Model;

/// A named entry in the platform password store. Only the account label lives in TOML.
pub struct StoredKey(Entry);

// Select a store only for an actual credential operation. Using an explicit
// store also leaves the embedding application's default keyring untouched.
fn native_store() -> keyring_core::Result<Arc<CredentialStore>> {
    #[cfg(target_os = "windows")]
    {
        // Preserve the existing Windows Credential Manager target "account.service".
        Ok(windows_native_keyring_store::Store::new()?)
    }
    #[cfg(target_os = "macos")]
    {
        Ok(apple_native_keyring_store::keychain::Store::new()?)
    }
    #[cfg(target_os = "ios")]
    {
        Ok(apple_native_keyring_store::protected::Store::new()?)
    }
    #[cfg(any(target_os = "linux", target_os = "freebsd", target_os = "openbsd"))]
    {
        Ok(dbus_secret_service_keyring_store::Store::new()?)
    }
    #[cfg(not(any(
        target_os = "windows",
        target_os = "macos",
        target_os = "ios",
        target_os = "linux",
        target_os = "freebsd",
        target_os = "openbsd"
    )))]
    {
        Err(Error::NoDefaultStore)
    }
}

// Keep a different base URL from reusing a credential, even if a project
// supplies the same account name. Preserve path case even on Windows, where
// the OS can compare target names case-insensitively.
fn service(url: &Url, account: &str) -> String {
    let mut scope = blake3::Hasher::new();
    scope.update(url.as_str().trim_end_matches('/').as_bytes());
    scope.update(&[0]);
    scope.update(account.as_bytes());
    format!("rust-rag:{}", scope.finalize().to_hex())
}

pub(crate) fn loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    host == "localhost"
        || host
            .trim_matches(['[', ']'])
            .parse::<std::net::IpAddr>()
            .is_ok_and(|ip| ip.is_loopback())
}

// Do not forward provider diagnostics. Some contain data from the entry.
fn store_error(error: Error) -> anyhow::Error {
    match error {
        Error::NoEntry => anyhow!(
            "no matching key in the OS password store. Find the target with rust-rag credential list, then run rust-rag credential set <target>"
        ),
        Error::Ambiguous(_) => anyhow!(
            "multiple matching OS credentials. Resolve the duplicate entries in your password manager"
        ),
        Error::TooLong(..) => anyhow!("credential exceeds the OS password store's size limit"),
        Error::BadEncoding(_) | Error::Invalid(..) => anyhow!("invalid OS credential"),
        _ => anyhow!(
            "OS password store unavailable or locked. Check your login session and unlock the store, or configure api_key_env instead"
        ),
    }
}

fn validate_key(key: &str) -> Result<()> {
    ensure!(
        !key.is_empty() && key.bytes().all(|byte| byte.is_ascii_graphic()),
        "expected a nonempty, single-line API key without whitespace"
    );
    Ok(())
}

impl StoredKey {
    /// Select this model's entry without fetching or creating a password.
    pub fn for_model(model: &Model, section: &str) -> Result<Self> {
        let url = model.endpoint_url(section)?;
        Self::open(model, section, &url)
    }

    /// Validate a target without initializing or accessing the password store.
    pub(crate) fn check_target(model: &Model, section: &str) -> Result<()> {
        Self::account(model, section, &model.endpoint_url(section)?).map(drop)
    }

    fn account<'a>(model: &'a Model, section: &str, url: &Url) -> Result<&'a str> {
        let account = model.api_key_keyring.as_deref().with_context(|| {
            if model.provider.is_empty() {
                format!("configure a keyring account for {section} first")
            } else {
                format!(
                    "set providers.{0}.api_key_keyring to an account label first and remove any explicit providers.{0}.api_key_env",
                    model.provider
                )
            }
        })?;
        ensure!(
            model.api_key_env.is_none(),
            "configure only one API key source"
        );
        ensure!(
            url.scheme() == "https" || loopback(url),
            "OS credentials require HTTPS except for a loopback model server"
        );
        // Check platform support without connecting to a credential service.
        ensure!(
            cfg!(any(
                target_os = "windows",
                target_os = "macos",
                target_os = "ios",
                target_os = "linux",
                target_os = "freebsd",
                target_os = "openbsd"
            )),
            "no OS password store backend on this platform. Use api_key_env"
        );
        Ok(account)
    }

    fn open(model: &Model, section: &str, url: &Url) -> Result<Self> {
        let account = Self::account(model, section, url)?;
        let store = native_store().map_err(store_error)?;
        Entry::new_in_store(&store, &service(url, account), account)
            .map(Self)
            .map_err(store_error)
    }

    /// Save or replace the key. It is never written to the index or configuration.
    pub fn set(&self, key: &str) -> Result<()> {
        validate_key(key)?;
        self.0.set_password(key).map_err(store_error)
    }

    fn read(&self) -> Result<Zeroizing<String>> {
        let key = Zeroizing::new(self.0.get_password().map_err(store_error)?);
        validate_key(&key)?;
        Ok(key)
    }

    /// Check local availability without invoking a model or returning the key.
    pub fn check(&self) -> Result<()> {
        self.read().map(drop)
    }

    pub fn delete(&self) -> Result<()> {
        self.0.delete_credential().map_err(store_error)
    }
}

pub(crate) fn resolve(
    model: &Model,
    section: &str,
    url: &Url,
) -> Result<Option<Zeroizing<String>>> {
    if model.api_key_keyring.is_some() {
        return StoredKey::open(model, section, url)?
            .read()
            .with_context(|| format!("cannot read {section} API key"))
            .map(Some);
    }
    let Some(name) = model.api_key_env.as_deref() else {
        return Ok(None);
    };
    let key = Zeroizing::new(env::var(name).ok().with_context(|| {
        if model.provider.is_empty() {
            format!("set the {name} environment variable for {section}")
        } else {
            format!(
                "set {name} for providers.{0}.api_key_env or configure providers.{0}.api_key_keyring instead",
                model.provider
            )
        }
    })?);
    validate_key(&key).with_context(|| format!("invalid key in {name}"))?;
    Ok(Some(key))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn credential_errors_identify_the_provider_instead_of_inline_model_settings() -> Result<()> {
        let mut model = crate::Config::default().provider_model("claude")?;
        model.api_key_env = Some("RUST_RAG_TEST_MISSING_PROVIDER_KEY_4B8F711".into());
        let url = model.endpoint_url("chat")?;
        let missing = resolve(&model, "chat", &url).unwrap_err().to_string();
        assert!(missing.contains("providers.claude.api_key_env"));
        assert!(!missing.contains("chat.api_key_env"));
        assert!(!missing.contains("unauthenticated"));
        for target in ["provider.claude", "chat"] {
            let error = StoredKey::check_target(&model, target).unwrap_err();
            assert!(
                error
                    .to_string()
                    .contains("providers.claude.api_key_keyring")
            );
        }
        Ok(())
    }

    #[test]
    fn stored_key_lifecycle_validates_before_replacing() -> Result<()> {
        // This mock is scoped to the entry, never installed as a global backend.
        let store: Arc<CredentialStore> = keyring_core::mock::Store::new()?;
        let key = StoredKey(Entry::new_in_store(&store, "rust-rag:test", "work")?);
        assert!(key.check().is_err());
        key.set("first")?;
        key.check()?;
        key.set("replacement")?;
        for invalid in ["", " ", "two keys", "sensitive\r\nheader"] {
            let error = key.set(invalid).unwrap_err();
            assert!(!error.to_string().contains("sensitive"));
        }
        assert_eq!(key.read()?.as_str(), "replacement");
        key.delete()?;
        assert!(key.check().is_err());
        Ok(())
    }

    #[test]
    fn scope_isolates_accounts_and_servers() -> Result<()> {
        let scope =
            |url: &str, user: &str| Ok::<_, anyhow::Error>(service(&Url::parse(url)?, user));
        let base = scope("https://models.example.org/v1", "work")?;
        assert_eq!(base, scope("https://MODELS.example.org:443/v1/", "work")?);
        for url in [
            "https://other.example.org/v1",
            "https://models.example.org:8443/v1",
            "https://models.example.org/V1",
            "https://models.example.org/other/v1",
            "http://models.example.org/v1",
        ] {
            assert_ne!(base, scope(url, "work")?);
        }
        assert_ne!(base, scope("https://models.example.org/v1", "personal")?);
        Ok(())
    }

    #[test]
    fn only_loopback_is_eligible_for_plain_http() -> Result<()> {
        for host in ["localhost", "127.0.0.1", "[::1]"] {
            assert!(loopback(&Url::parse(&format!("http://{host}:8080/v1"))?));
        }
        for host in [
            "localhost.example.org",
            "127.0.0.1.example.org",
            "192.168.1.1",
            "[::]",
        ] {
            let cfg = Model {
                api_key_keyring: Some("example".into()),
                base_url: format!("http://{host}/v1"),
                ..Model::default()
            };
            assert!(StoredKey::for_model(&cfg, "embeddings").is_err());
        }
        Ok(())
    }

    #[test]
    fn platform_errors_are_redacted() {
        let error = Error::PlatformFailure(std::io::Error::other("sensitive diagnostic").into());
        assert!(!format!("{:#}", store_error(error)).contains("sensitive"));
    }
}
