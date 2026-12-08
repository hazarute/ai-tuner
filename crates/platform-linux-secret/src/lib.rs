//! Secret Service keyring for Linux (GNOME Keyring, KWallet and others).
//!
//! Lives in its own crate so that the daemon that touches hardware never
//! links the D-Bus keyring code.

use std::collections::HashMap;

use aituner_platform::{BoxFuture, PlatformError, SecretStore};
use oo7::dbus::{Collection, Service};

const APPLICATION: &str = "aituner";

/// Secrets kept in the default collection of the Secret Service.
pub struct SecretServiceStore {
    service: Service<'static>,
}

impl std::fmt::Debug for SecretServiceStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("SecretServiceStore(***)")
    }
}

/// Error text that never carries a secret: only the failed step and the
/// keyring's own description of the failure.
fn keyring_error(step: &str, error: &oo7::dbus::Error) -> PlatformError {
    PlatformError::Io(format!("secret service: {step}: {error}"))
}

fn attributes(account: &str) -> HashMap<&str, &str> {
    HashMap::from([("application", APPLICATION), ("account", account)])
}

fn label(account: &str) -> String {
    format!("AI Tuner ({account})")
}

impl SecretServiceStore {
    /// Opens a session with the Secret Service on the user's session bus.
    pub async fn connect() -> Result<Self, PlatformError> {
        let service = Service::new()
            .await
            .map_err(|e| keyring_error("connect", &e))?;
        Ok(Self { service })
    }

    /// The default collection, unlocked. Unlocking may show a prompt.
    async fn collection(&self) -> Result<Collection<'static>, PlatformError> {
        let collection = self
            .service
            .default_collection()
            .await
            .map_err(|e| keyring_error("open default collection", &e))?;
        let locked = collection
            .is_locked()
            .await
            .map_err(|e| keyring_error("check lock state", &e))?;
        if locked {
            collection
                .unlock(None)
                .await
                .map_err(|e| keyring_error("unlock", &e))?;
        }
        Ok(collection)
    }

    async fn get_secret(&self, account: &str) -> Result<Option<String>, PlatformError> {
        let collection = self.collection().await?;
        let items = collection
            .search_items(&attributes(account))
            .await
            .map_err(|e| keyring_error("search", &e))?;
        let Some(item) = items.first() else {
            return Ok(None);
        };
        let secret = item
            .secret()
            .await
            .map_err(|e| keyring_error("read secret", &e))?;
        String::from_utf8(secret.as_bytes().to_vec())
            .map(Some)
            .map_err(|_| PlatformError::Parse("stored secret is not valid text".into()))
    }

    async fn set_secret(&self, account: &str, secret: &str) -> Result<(), PlatformError> {
        let collection = self.collection().await?;
        collection
            .create_item(
                &label(account),
                &attributes(account),
                oo7::Secret::text(secret),
                true,
                None,
            )
            .await
            .map_err(|e| keyring_error("store secret", &e))?;
        Ok(())
    }

    async fn delete_secret(&self, account: &str) -> Result<(), PlatformError> {
        let collection = self.collection().await?;
        let items = collection
            .search_items(&attributes(account))
            .await
            .map_err(|e| keyring_error("search", &e))?;
        for item in items {
            item.delete(None)
                .await
                .map_err(|e| keyring_error("delete", &e))?;
        }
        Ok(())
    }
}

impl SecretStore for SecretServiceStore {
    fn get<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<Option<String>, PlatformError>> {
        Box::pin(self.get_secret(account))
    }

    fn set<'a>(
        &'a self,
        account: &'a str,
        secret: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(self.set_secret(account, secret))
    }

    fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(self.delete_secret(account))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn attributes_and_label_follow_the_contract() {
        let attrs = attributes("openrouter");
        assert_eq!(attrs.len(), 2);
        assert_eq!(attrs["application"], "aituner");
        assert_eq!(attrs["account"], "openrouter");
        assert_eq!(label("openrouter"), "AI Tuner (openrouter)");
    }

    /// Writes to the real keyring of the logged-in user. Run by hand only.
    #[tokio::test]
    #[ignore = "writes to the user's real keyring"]
    async fn real_secret_service_round_trip() {
        let store = SecretServiceStore::connect().await.unwrap();
        let account = "aituner-test";
        store.set(account, "test-key-not-real").await.unwrap();
        assert_eq!(
            store.get(account).await.unwrap(),
            Some("test-key-not-real".into())
        );
        store.delete(account).await.unwrap();
        assert_eq!(store.get(account).await.unwrap(), None);
    }
}
