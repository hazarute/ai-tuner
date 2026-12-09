//! Which operating-system integration the brain uses for a configured
//! platform selection. The only place where the brain sees the types of a
//! particular operating system.

use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

use aituner_ai::BoxFuture;
use aituner_platform::{
    KernelLog, NoKernelLog, NoSecretStore, PhysicalCore, PlatformError, SecretStore,
};

use crate::config::PlatformSelect;
use crate::idle_gate::{ActivitySource, AwakeLock};

/// Longest a keyring call may take. An unlock prompt that nobody answers
/// would otherwise be waited for forever.
pub const KEYRING_TIMEOUT: Duration = Duration::from_secs(60);

/// The operating-system services the brain can use.
pub struct BrainPlatform {
    pub kernel_log: Arc<dyn KernelLog>,
    pub secrets: Arc<dyn SecretStore>,
    /// `None` where it cannot be told whether the user is away.
    pub activity: Option<Arc<dyn ActivitySource>>,
    /// `None` where the computer cannot be kept awake.
    pub awake: Option<Arc<dyn AwakeLock>>,
    /// Never empty.
    pub cores: Vec<PhysicalCore>,
}

/// A secret store whose every call is given up after a time limit.
pub struct TimedSecretStore {
    inner: Arc<dyn SecretStore>,
    limit: Duration,
}

impl TimedSecretStore {
    pub fn new(inner: Arc<dyn SecretStore>, limit: Duration) -> Self {
        Self { inner, limit }
    }
}

impl TimedSecretStore {
    /// `call`, unless it takes longer than the limit.
    async fn limited<T>(
        &self,
        call: BoxFuture<'_, Result<T, PlatformError>>,
    ) -> Result<T, PlatformError> {
        within(self.limit, call).await
    }
}

/// The error of a keyring call that is given up. It names no secret.
async fn within<T>(
    limit: Duration,
    call: impl Future<Output = Result<T, PlatformError>>,
) -> Result<T, PlatformError> {
    tokio::time::timeout(limit, call).await.unwrap_or_else(|_| {
        Err(PlatformError::Io(format!(
            "the keyring did not answer within {limit:?}"
        )))
    })
}

impl SecretStore for TimedSecretStore {
    fn get<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<Option<String>, PlatformError>> {
        Box::pin(self.limited(self.inner.get(account)))
    }
    fn set<'a>(
        &'a self,
        account: &'a str,
        secret: &'a str,
    ) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(self.limited(self.inner.set(account, secret)))
    }
    fn delete<'a>(&'a self, account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>> {
        Box::pin(self.limited(self.inner.delete(account)))
    }
}

/// Builds the platform for `sel`.
///
/// `Auto` uses the integration of the running operating system. Where there
/// is none, it gives the same result as `None`. A part that cannot be set up
/// is replaced by an empty one, and that is printed.
pub async fn platform_for(sel: PlatformSelect, idle_threshold: Duration) -> BrainPlatform {
    match sel {
        PlatformSelect::None => nothing(),
        PlatformSelect::Auto => auto(idle_threshold).await,
    }
}

/// Only the keyring of [`platform_for`], for who needs nothing else. Every
/// call to it is given up after [`KEYRING_TIMEOUT`].
pub async fn secret_store_for(sel: PlatformSelect) -> Arc<dyn SecretStore> {
    let store = match sel {
        PlatformSelect::None => Arc::new(NoSecretStore),
        PlatformSelect::Auto => keyring().await,
    };
    Arc::new(TimedSecretStore::new(store, KEYRING_TIMEOUT))
}

/// A platform that offers nothing.
fn nothing() -> BrainPlatform {
    BrainPlatform {
        kernel_log: Arc::new(NoKernelLog),
        secrets: Arc::new(NoSecretStore),
        activity: None,
        awake: None,
        cores: cores_or_fallback(Ok(Vec::new()), parallelism()),
    }
}

fn parallelism() -> usize {
    std::thread::available_parallelism().map_or(1, usize::from)
}

/// The cores that were read, or else one core per logical CPU this process
/// may use.
fn cores_or_fallback(
    read: Result<Vec<PhysicalCore>, PlatformError>,
    parallelism: usize,
) -> Vec<PhysicalCore> {
    match read {
        Ok(cores) if !cores.is_empty() => return cores,
        Ok(_) => {}
        Err(e) => eprintln!("brain: cannot read the CPU layout: {e}"),
    }
    let count = u32::try_from(parallelism.max(1)).unwrap_or(u32::MAX);
    (0..count)
        .map(|index| PhysicalCore {
            index,
            logical_cpus: vec![index],
        })
        .collect()
}

#[cfg(target_os = "linux")]
mod linux {
    use aituner_platform::{Activity, Topology};
    use aituner_platform_linux::{
        AwakeGuard, IdleMonitor, JournalKernelLog, RealRunner, SysfsTopology,
    };
    use aituner_platform_linux_secret::SecretServiceStore;
    use tokio::sync::watch;

    use super::*;

    /// Owns the monitor: its sources end when it is dropped.
    struct Idle(IdleMonitor);

    impl ActivitySource for Idle {
        fn subscribe(&self) -> watch::Receiver<Activity> {
            self.0.subscribe()
        }
    }

    /// Sleep blocking through logind.
    struct Awake;

    impl AwakeLock for Awake {
        fn acquire<'a>(
            &'a self,
            why: &'a str,
        ) -> BoxFuture<'a, Result<Box<dyn Send>, PlatformError>> {
            Box::pin(async move {
                let guard = AwakeGuard::acquire(why).await?;
                Ok(Box::new(guard) as Box<dyn Send>)
            })
        }
    }

    pub(super) async fn keyring() -> Arc<dyn SecretStore> {
        match within(KEYRING_TIMEOUT, SecretServiceStore::connect()).await {
            Ok(store) => Arc::new(store),
            Err(e) => {
                eprintln!("brain: no keyring, no API key can be used: {e}");
                Arc::new(NoSecretStore)
            }
        }
    }

    pub(super) async fn auto(idle_threshold: Duration) -> BrainPlatform {
        let activity: Option<Arc<dyn ActivitySource>> =
            match IdleMonitor::start(idle_threshold).await {
                Ok(monitor) if monitor.has_source() => Some(Arc::new(Idle(monitor))),
                Ok(_) => {
                    eprintln!("brain: cannot tell whether the user is away");
                    None
                }
                Err(e) => {
                    eprintln!("brain: cannot tell whether the user is away: {e}");
                    None
                }
            };
        BrainPlatform {
            kernel_log: Arc::new(JournalKernelLog::new(RealRunner)),
            secrets: secret_store_for(PlatformSelect::Auto).await,
            activity,
            awake: Some(Arc::new(Awake)),
            cores: cores_or_fallback(SysfsTopology::default().physical_cores(), parallelism()),
        }
    }
}

#[cfg(target_os = "linux")]
use linux::{auto, keyring};

#[cfg(not(target_os = "linux"))]
async fn auto(_idle_threshold: Duration) -> BrainPlatform {
    nothing()
}

#[cfg(not(target_os = "linux"))]
async fn keyring() -> Arc<dyn SecretStore> {
    Arc::new(NoSecretStore)
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A keyring waiting for an unlock prompt that is never answered.
    struct Hanging;

    impl SecretStore for Hanging {
        fn get<'a>(
            &'a self,
            _account: &'a str,
        ) -> BoxFuture<'a, Result<Option<String>, PlatformError>> {
            Box::pin(std::future::pending())
        }
        fn set<'a>(
            &'a self,
            _account: &'a str,
            _secret: &'a str,
        ) -> BoxFuture<'a, Result<(), PlatformError>> {
            Box::pin(std::future::pending())
        }
        fn delete<'a>(&'a self, _account: &'a str) -> BoxFuture<'a, Result<(), PlatformError>> {
            Box::pin(std::future::pending())
        }
    }

    #[tokio::test]
    async fn every_keyring_call_is_given_up_in_time() {
        let store = TimedSecretStore::new(Arc::new(Hanging), Duration::from_millis(20));
        let all = async {
            [
                store.get("a").await.map(drop),
                store.set("a", "test-key-not-real").await,
                store.delete("a").await,
            ]
        };
        let results = tokio::time::timeout(Duration::from_secs(10), all)
            .await
            .expect("no call hangs");
        for result in results {
            let error = result.unwrap_err().to_string();
            assert!(error.contains("did not answer"), "{error}");
            assert!(!error.contains("test-key-not-real"), "{error}");
        }
    }

    #[tokio::test]
    async fn timed_store_passes_answers_through() {
        let store = TimedSecretStore::new(
            Arc::new(aituner_platform::MemorySecretStore::default()),
            KEYRING_TIMEOUT,
        );
        store.set("a", "test-key-not-real").await.unwrap();
        assert_eq!(store.get("a").await, Ok(Some("test-key-not-real".into())));
        store.delete("a").await.unwrap();
        assert_eq!(store.get("a").await, Ok(None));
    }

    #[tokio::test]
    async fn platform_none_offers_nothing() {
        let p = platform_for(PlatformSelect::None, Duration::from_secs(300)).await;
        assert!(p.activity.is_none());
        assert!(p.awake.is_none());
        assert_eq!(p.kernel_log.boot_id(), None);
        assert_eq!(p.kernel_log.errors_since(0), Ok(Vec::new()));
        // A key is refused, not kept in memory and lost with the process.
        assert!(matches!(
            p.secrets.set("a", "test-key-not-real").await,
            Err(PlatformError::Unsupported(_))
        ));
        assert_eq!(p.secrets.get("a").await, Ok(None));
        let parallelism = std::thread::available_parallelism().map_or(1, usize::from);
        assert_eq!(p.cores.len(), parallelism);
    }

    #[test]
    fn cores_are_never_empty() {
        let own = |index, cpu| PhysicalCore {
            index,
            logical_cpus: vec![cpu],
        };
        let read = vec![own(0, 4)];
        assert_eq!(cores_or_fallback(Ok(read.clone()), 8), read);
        let fallback = [own(0, 0), own(1, 1)];
        assert_eq!(cores_or_fallback(Ok(Vec::new()), 2), fallback);
        let unreadable = Err(PlatformError::Unsupported("no sysfs".into()));
        assert_eq!(cores_or_fallback(unreadable, 2), fallback);
        assert_eq!(cores_or_fallback(Ok(Vec::new()), 0), [own(0, 0)]);
    }
}
