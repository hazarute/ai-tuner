//! Which language-model provider the brain asks. The only place where the
//! brain sees the types of a particular provider.

use std::sync::Arc;

use aituner_ai::Provider;
use aituner_ai_groq::groq;
use aituner_ai_openrouter::openrouter;
use aituner_platform::{PlatformError, SecretStore};

use crate::config::{BrainConfig, ProviderSelect};
use crate::executor::{ProviderLookup, ProviderSource};

/// The name the API key of `provider` is stored under.
pub fn account(provider: ProviderSelect) -> &'static str {
    match provider {
        ProviderSelect::Openrouter => "openrouter",
        ProviderSelect::Groq => "groq",
    }
}

/// Looks the provider of `cfg` up with the key that is in `secrets` at the
/// time of the call.
pub fn provider_source(cfg: &BrainConfig, secrets: Arc<dyn SecretStore>) -> ProviderSource {
    let provider = cfg.provider;
    let model = cfg.model.trim().to_owned();
    Arc::new(move || {
        let (secrets, model) = (secrets.clone(), model.clone());
        Box::pin(async move {
            let key = match secrets.get(account(provider)).await {
                Ok(key) => key.unwrap_or_default(),
                // The keyring answered with something that is not a key.
                Err(e @ PlatformError::Parse(_)) => {
                    eprintln!("brain: cannot use the stored API key: {e}");
                    String::new()
                }
                Err(e) => {
                    eprintln!("brain: cannot read the keyring: {e}");
                    return ProviderLookup::KeyringUnavailable;
                }
            };
            let key = key.trim();
            if key.is_empty() {
                return ProviderLookup::NoKey;
            }
            if model.is_empty() {
                return ProviderLookup::NoModel;
            }
            let ready: Arc<dyn Provider> = match provider {
                ProviderSelect::Openrouter => Arc::new(openrouter(key, model)),
                ProviderSelect::Groq => Arc::new(groq(key, model)),
            };
            ProviderLookup::Ready(ready)
        })
    })
}

#[cfg(test)]
mod tests {
    use aituner_ai::BoxFuture;
    use aituner_platform::MemorySecretStore;

    use super::*;

    fn cfg(provider: ProviderSelect, model: &str) -> BrainConfig {
        BrainConfig {
            provider,
            model: model.into(),
            ..BrainConfig::default()
        }
    }

    async fn lookup(
        cfg: &BrainConfig,
        secrets: Arc<dyn SecretStore>,
    ) -> Result<String, &'static str> {
        match provider_source(cfg, secrets)().await {
            ProviderLookup::Ready(provider) => Ok(provider.name().to_owned()),
            ProviderLookup::NoKey => Err("no key"),
            ProviderLookup::KeyringUnavailable => Err("keyring unavailable"),
            ProviderLookup::NoModel => Err("no model"),
        }
    }

    #[tokio::test]
    async fn each_provider_uses_its_own_key() {
        for (select, name, other) in [
            (ProviderSelect::Openrouter, "openrouter", "groq"),
            (ProviderSelect::Groq, "groq", "openrouter"),
        ] {
            assert_eq!(account(select), name);
            let secrets = Arc::new(MemorySecretStore::default());
            secrets.set(other, "test-key-not-real").await.unwrap();
            let cfg = cfg(select, "m");
            assert_eq!(lookup(&cfg, secrets.clone()).await, Err("no key"));
            secrets.set(name, "test-key-not-real").await.unwrap();
            assert_eq!(lookup(&cfg, secrets).await, Ok(name.to_owned()));
        }
    }

    #[tokio::test]
    async fn a_missing_model_or_a_blank_key_is_told_apart() {
        let secrets = Arc::new(MemorySecretStore::default());
        let blank = cfg(ProviderSelect::Openrouter, "  ");
        assert_eq!(lookup(&blank, secrets.clone()).await, Err("no key"));
        secrets.set("openrouter", " \n").await.unwrap();
        assert_eq!(lookup(&blank, secrets.clone()).await, Err("no key"));
        secrets
            .set("openrouter", "test-key-not-real")
            .await
            .unwrap();
        assert_eq!(lookup(&blank, secrets).await, Err("no model"));
    }

    /// A keyring that cannot be read.
    struct Broken(PlatformError);

    impl SecretStore for Broken {
        fn get<'a>(
            &'a self,
            _account: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, PlatformError>> {
            let error = self.0.clone();
            Box::pin(async move { Err(error) })
        }
        fn set<'a>(
            &'a self,
            _account: &'a str,
            _secret: &'a str,
        ) -> BoxFuture<'a, Result<(), PlatformError>> {
            Box::pin(async { Ok(()) })
        }
        fn delete<'a>(&'a self, _account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>> {
            Box::pin(async { Ok(()) })
        }
    }

    #[tokio::test]
    async fn an_unreadable_keyring_is_not_taken_for_a_missing_key() {
        let cfg = cfg(ProviderSelect::Openrouter, "m");
        let locked = Broken(PlatformError::Io("locked".into()));
        assert_eq!(
            lookup(&cfg, Arc::new(locked)).await,
            Err("keyring unavailable")
        );
        // The keyring answered; what it holds is no key.
        let garbled = Broken(PlatformError::Parse("not text".into()));
        assert_eq!(lookup(&cfg, Arc::new(garbled)).await, Err("no key"));
    }
}
