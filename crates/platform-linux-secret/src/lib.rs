//! Secret Service keyring for Linux (GNOME Keyring, KWallet and others).
//!
//! Lives in its own crate so that the daemon that touches hardware never
//! links the D-Bus keyring code.

use std::collections::HashMap;
use std::future::Future;

use aituner_platform::{BoxFuture, PlatformError, SecretStore};
use oo7::dbus::{Collection, Service};

const APPLICATION: &str = "aituner";

/// Whether the user may be asked to unlock or create the keyring.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Prompts {
    Allowed,
    Never,
}

/// The part of the Secret Service that decides whether a prompt appears. The
/// real one talks D-Bus; tests use a fake.
trait Keyring: Sync {
    type Collection: Send;

    /// The default collection, if there is one. Never prompts.
    fn find(&self) -> impl Future<Output = Result<Option<Self::Collection>, PlatformError>> + Send;
    /// Never prompts.
    fn is_locked(
        &self,
        collection: &Self::Collection,
    ) -> impl Future<Output = Result<bool, PlatformError>> + Send;
    /// May prompt.
    fn unlock(
        &self,
        collection: &Self::Collection,
    ) -> impl Future<Output = Result<(), PlatformError>> + Send;
    /// Creates the default collection. May prompt.
    fn create(&self) -> impl Future<Output = Result<Self::Collection, PlatformError>> + Send;
}

/// The default collection ready for use, or `None` where there is none and
/// none was to be made.
async fn open<K: Keyring>(
    keyring: &K,
    prompts: Prompts,
    create: bool,
) -> Result<Option<K::Collection>, PlatformError> {
    let Some(collection) = keyring.find().await? else {
        return match prompts {
            Prompts::Allowed if create => keyring.create().await.map(Some),
            _ => Ok(None),
        };
    };
    if keyring.is_locked(&collection).await? {
        match prompts {
            Prompts::Allowed => keyring.unlock(&collection).await?,
            Prompts::Never => {
                return Err(PlatformError::Io(
                    "secret service: the keyring is locked".into(),
                ));
            }
        }
    }
    Ok(Some(collection))
}

impl Keyring for SecretServiceStore {
    type Collection = Collection<'static>;

    async fn find(&self) -> Result<Option<Collection<'static>>, PlatformError> {
        // Not `default_collection`, which creates a missing one.
        self.service
            .with_alias(Service::DEFAULT_COLLECTION)
            .await
            .map_err(|e| keyring_error("open default collection", &e))
    }

    async fn is_locked(&self, collection: &Collection<'static>) -> Result<bool, PlatformError> {
        collection
            .is_locked()
            .await
            .map_err(|e| keyring_error("check lock state", &e))
    }

    async fn unlock(&self, collection: &Collection<'static>) -> Result<(), PlatformError> {
        collection
            .unlock(None)
            .await
            .map_err(|e| keyring_error("unlock", &e))
    }

    async fn create(&self) -> Result<Collection<'static>, PlatformError> {
        self.service
            .default_collection()
            .await
            .map_err(|e| keyring_error("create default collection", &e))
    }
}

/// Secrets kept in the default collection of the Secret Service.
pub struct SecretServiceStore {
    service: Service<'static>,
    prompts: Prompts,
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
    /// The user may be asked to unlock or create the keyring.
    pub async fn connect() -> Result<Self, PlatformError> {
        Self::open_session(Prompts::Allowed).await
    }

    /// Like [`SecretServiceStore::connect`], for a program nobody watches:
    /// no call ever shows a prompt, and a locked keyring is an error.
    pub async fn connect_without_prompts() -> Result<Self, PlatformError> {
        Self::open_session(Prompts::Never).await
    }

    async fn open_session(prompts: Prompts) -> Result<Self, PlatformError> {
        let service = Service::new()
            .await
            .map_err(|e| keyring_error("connect", &e))?;
        Ok(Self { service, prompts })
    }

    async fn get_secret(&self, account: &str) -> Result<Option<String>, PlatformError> {
        let Some(collection) = open(self, self.prompts, false).await? else {
            return Ok(None);
        };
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
        let Some(collection) = open(self, self.prompts, true).await? else {
            return Err(PlatformError::Io(
                "secret service: there is no keyring".into(),
            ));
        };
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
        let Some(collection) = open(self, self.prompts, false).await? else {
            return Ok(());
        };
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

    /// A keyring that records what would have shown a prompt.
    #[derive(Default)]
    struct Fake {
        exists: bool,
        locked: bool,
        prompts: std::sync::Mutex<Vec<&'static str>>,
    }

    impl Keyring for Fake {
        type Collection = ();

        async fn find(&self) -> Result<Option<()>, PlatformError> {
            Ok(self.exists.then_some(()))
        }
        async fn is_locked(&self, _: &()) -> Result<bool, PlatformError> {
            Ok(self.locked)
        }
        async fn unlock(&self, _: &()) -> Result<(), PlatformError> {
            self.prompts.lock().unwrap().push("unlock");
            Ok(())
        }
        async fn create(&self) -> Result<(), PlatformError> {
            self.prompts.lock().unwrap().push("create");
            Ok(())
        }
    }

    #[tokio::test]
    async fn without_prompts_nothing_is_ever_asked_of_the_user() {
        for create in [false, true] {
            let locked = Fake {
                exists: true,
                locked: true,
                ..Fake::default()
            };
            let error = open(&locked, Prompts::Never, create).await.unwrap_err();
            assert!(error.to_string().contains("locked"), "{error}");
            assert!(locked.prompts.lock().unwrap().is_empty());

            let missing = Fake::default();
            assert_eq!(open(&missing, Prompts::Never, create).await, Ok(None));
            assert!(missing.prompts.lock().unwrap().is_empty());
        }
        let ready = Fake {
            exists: true,
            ..Fake::default()
        };
        assert_eq!(open(&ready, Prompts::Never, false).await, Ok(Some(())));
        assert!(ready.prompts.lock().unwrap().is_empty());
    }

    #[tokio::test]
    async fn with_prompts_the_keyring_is_unlocked_or_made_to_store() {
        let locked = Fake {
            exists: true,
            locked: true,
            ..Fake::default()
        };
        assert_eq!(open(&locked, Prompts::Allowed, false).await, Ok(Some(())));
        assert_eq!(*locked.prompts.lock().unwrap(), ["unlock"]);

        // Looking something up does not make a keyring.
        let missing = Fake::default();
        assert_eq!(open(&missing, Prompts::Allowed, false).await, Ok(None));
        assert!(missing.prompts.lock().unwrap().is_empty());
        assert_eq!(open(&missing, Prompts::Allowed, true).await, Ok(Some(())));
        assert_eq!(*missing.prompts.lock().unwrap(), ["create"]);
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
