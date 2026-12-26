//! Fixed protected credential records. Container deployments supply credentials via environment
//! variables and mounted read-only secret files rather than macOS Keychain.
use crate::providers::{Environment, Failure, signing::Key};
use serde::{Deserialize, Serialize};
use std::{
    path::{Path, PathBuf},
    sync::atomic::{AtomicBool, Ordering},
};

const RECORD_BYTES: usize = 20 * 1024;
const MAX_PEM_BYTES: usize = 16 * 1024;
const DEFAULT_PRODUCTION_KEY_PATH: &str = "/run/secrets/kalshi.pem";
const DEFAULT_DEMO_KEY_PATH: &str = "/run/secrets/kalshi-demo.pem";

#[derive(Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
struct Record {
    version: u8,
    key_id: String,
    private_key: String,
}

pub fn valid_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && id.bytes().all(|b| b.is_ascii() && !b.is_ascii_control())
}

impl Record {
    fn validate(&self) -> Result<Key, Failure> {
        if self.version != 1 || !valid_id(&self.key_id) {
            return Err(Failure::InvalidCredential);
        }
        Key::parse(&self.private_key)
    }

    fn decode(bytes: &[u8]) -> Result<Self, Failure> {
        if bytes.len() > RECORD_BYTES {
            return Err(Failure::InvalidCredential);
        }
        let record: Self = serde_json::from_slice(bytes).map_err(|_| Failure::InvalidCredential)?;
        record.validate()?;
        Ok(record)
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum Status {
    Missing,
    Saved {
        key_id: String,
        key_type: &'static str,
    },
}

#[derive(Clone, Copy)]
pub enum Mutation {
    Save,
    Replace,
    Remove,
}

// A store seam is required for deterministic failure/ambiguous-outcome tests.
pub trait Store {
    fn read(&mut self, environment: Environment) -> Result<Option<Vec<u8>>, Failure>;
    fn mutate(
        &mut self,
        environment: Environment,
        operation: Mutation,
        record: Option<&[u8]>,
    ) -> Result<(), Failure>;
}

pub struct Credentials<S> {
    store: S,
}

impl<S: Store> Credentials<S> {
    pub fn new(store: S) -> Self {
        Self { store }
    }

    pub fn status(&mut self, environment: Environment) -> Result<Status, Failure> {
        match self.store.read(environment)? {
            None => Ok(Status::Missing),
            Some(bytes) => {
                let record = Record::decode(&bytes)?;
                Ok(Status::Saved {
                    key_type: record.validate()?.kind(),
                    key_id: record.key_id,
                })
            }
        }
    }

    pub fn change(
        &mut self,
        environment: Environment,
        operation: Mutation,
        material: Option<(&str, &str)>,
        owner: &mut crate::providers::Coordinator,
    ) -> Result<(), Failure> {
        let bytes = match operation {
            Mutation::Save | Mutation::Replace => {
                let (id, pem) = material.ok_or(Failure::InvalidCredential)?;
                if !valid_id(id) || pem.len() > MAX_PEM_BYTES {
                    return Err(Failure::InvalidCredential);
                }
                let record = Record {
                    version: 1,
                    key_id: id.into(),
                    private_key: pem.into(),
                };
                record.validate()?;
                Some(serde_json::to_vec(&record).map_err(|_| Failure::InvalidCredential)?)
            }
            Mutation::Remove if material.is_none() => None,
            _ => return Err(Failure::InvalidRequest),
        };
        if bytes
            .as_ref()
            .is_some_and(|bytes| bytes.len() > RECORD_BYTES)
        {
            return Err(Failure::InvalidCredential);
        }
        if !matches!(operation, Mutation::Save) {
            crate::block_on(owner.stop_provider(
                crate::providers::Provider::Kalshi,
                tokio::time::Instant::now() + crate::providers::SHUTDOWN,
            ))?;
        }
        let previous = self.store.read(environment)?;
        match operation {
            Mutation::Save if previous.is_some() => return Err(Failure::AlreadySaved),
            Mutation::Replace | Mutation::Remove if previous.is_none() => {
                return Err(Failure::Missing);
            }
            _ => (),
        }
        let outcome = self.store.mutate(environment, operation, bytes.as_deref());
        let actual = self
            .store
            .read(environment)
            .map_err(|_| Failure::Ambiguous)?;
        if actual.as_deref() == bytes.as_deref() && outcome.is_ok() {
            return Ok(());
        }
        if let Err(error) = outcome {
            return Err(if actual == previous {
                error
            } else {
                Failure::Ambiguous
            });
        }
        Err(Failure::Ambiguous)
    }

    // Trusted transport code alone consumes this material; never log or persist private keys.
    pub fn with_signer<T>(
        &mut self,
        environment: Environment,
        use_key: impl FnOnce(&str, &Key) -> Result<T, Failure>,
    ) -> Result<T, Failure> {
        let bytes = self.store.read(environment)?.ok_or(Failure::Missing)?;
        let record = Record::decode(&bytes)?;
        use_key(&record.key_id, &record.validate()?)
    }
}

/// Configuration for one environment's container-mounted Kalshi credential.
#[derive(Clone, Debug, Default)]
pub struct EnvFileSource {
    pub key_id: Option<String>,
    pub private_key_path: Option<PathBuf>,
}

/// Read-only container credential store loading a Kalshi API key ID and PEM private key from
/// environment variables and a mounted secret file (e.g., `/run/secrets/kalshi.pem`).
#[derive(Clone, Debug, Default)]
pub struct FileEnvStore {
    production: EnvFileSource,
    demo: EnvFileSource,
}

impl FileEnvStore {
    pub fn from_env() -> Self {
        let first_env = |names: &[&str]| -> Option<String> {
            names.iter().find_map(|name| {
                std::env::var(name)
                    .ok()
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            })
        };
        let path_or_default = |names: &[&str], default_path: &str| -> Option<PathBuf> {
            if let Some(explicit) = first_env(names) {
                return Some(PathBuf::from(explicit));
            }
            let default = PathBuf::from(default_path);
            default.is_file().then_some(default)
        };
        Self {
            production: EnvFileSource {
                key_id: first_env(&["KALSHI_KEY_ID", "METTEN_KALSHI_KEY_ID"]),
                private_key_path: path_or_default(
                    &["KALSHI_PRIVATE_KEY_PATH", "METTEN_KALSHI_PRIVATE_KEY_PATH"],
                    DEFAULT_PRODUCTION_KEY_PATH,
                ),
            },
            demo: EnvFileSource {
                key_id: first_env(&["KALSHI_DEMO_KEY_ID", "METTEN_KALSHI_DEMO_KEY_ID"]),
                private_key_path: path_or_default(
                    &[
                        "KALSHI_DEMO_PRIVATE_KEY_PATH",
                        "METTEN_KALSHI_DEMO_PRIVATE_KEY_PATH",
                    ],
                    DEFAULT_DEMO_KEY_PATH,
                ),
            },
        }
    }

    /// Configured key IDs and key paths, which must never appear in exported text.
    pub fn secret_texts(&self) -> Vec<String> {
        [&self.production, &self.demo]
            .into_iter()
            .flat_map(|source| {
                let path = source.private_key_path.as_ref();
                [
                    source.key_id.clone(),
                    path.map(|p| p.to_string_lossy().into_owned()),
                ]
            })
            .flatten()
            .chain([DEFAULT_PRODUCTION_KEY_PATH, DEFAULT_DEMO_KEY_PATH].map(str::to_owned))
            .collect()
    }

    pub fn with_sources(production: EnvFileSource, demo: EnvFileSource) -> Self {
        Self { production, demo }
    }

    fn source_for(&self, environment: Environment) -> &EnvFileSource {
        match environment {
            Environment::Production => &self.production,
            Environment::Demo => &self.demo,
        }
    }
}

fn warn_permissive_key_file(path: &Path) {
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        static WARNED: AtomicBool = AtomicBool::new(false);
        if let Ok(meta) = std::fs::metadata(path)
            && meta.mode() & 0o077 != 0
            && !WARNED.swap(true, Ordering::Relaxed)
        {
            eprintln!(
                "warning: private key file {} has permissive mode {:04o}; recommend 0400 or 0600",
                path.display(),
                meta.mode() & 0o777
            );
        }
    }
}

impl Store for FileEnvStore {
    fn read(&mut self, environment: Environment) -> Result<Option<Vec<u8>>, Failure> {
        let source = self.source_for(environment);
        match (&source.key_id, &source.private_key_path) {
            (None, None) => Ok(None),
            (Some(_), None) | (None, Some(_)) => Err(Failure::Missing),
            (Some(key_id), Some(path)) => {
                if !valid_id(key_id) {
                    return Err(Failure::InvalidCredential);
                }
                let meta = std::fs::metadata(path).map_err(|e| {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        Failure::Missing
                    } else {
                        Failure::Unavailable
                    }
                })?;
                if !meta.is_file() {
                    return Err(Failure::InvalidCredential);
                }
                if meta.len() > MAX_PEM_BYTES as u64 {
                    return Err(Failure::InvalidCredential);
                }
                warn_permissive_key_file(path);
                let pem = std::fs::read_to_string(path).map_err(|_| Failure::Unavailable)?;
                if pem.len() > MAX_PEM_BYTES {
                    return Err(Failure::InvalidCredential);
                }
                let record = Record {
                    version: 1,
                    key_id: key_id.clone(),
                    private_key: pem,
                };
                record.validate()?;
                let encoded =
                    serde_json::to_vec(&record).map_err(|_| Failure::InvalidCredential)?;
                if encoded.len() > RECORD_BYTES {
                    return Err(Failure::InvalidCredential);
                }
                Ok(Some(encoded))
            }
        }
    }

    fn mutate(
        &mut self,
        _environment: Environment,
        _operation: Mutation,
        _record: Option<&[u8]>,
    ) -> Result<(), Failure> {
        // Container secrets are mounted read-only; rotate keys via host/orchestrator secrets.
        Err(Failure::Unavailable)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::providers::{Coordinator, Provider};
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };

    fn ed25519_pem(seed: u8) -> String {
        use ed25519_dalek::pkcs8::EncodePrivateKey;
        ed25519_dalek::SigningKey::from_bytes(&[seed; 32])
            .to_pkcs8_pem(rsa::pkcs8::LineEnding::LF)
            .unwrap()
            .to_string()
    }

    #[test]
    fn failed_mutation_preserves_existing_record() {
        let pem = ed25519_pem(9);
        let previous = serde_json::to_vec(&Record {
            version: 1,
            key_id: "old".into(),
            private_key: pem.clone(),
        })
        .unwrap();
        struct Failed(Vec<u8>);
        impl Store for Failed {
            fn read(&mut self, _: Environment) -> Result<Option<Vec<u8>>, Failure> {
                Ok(Some(self.0.clone()))
            }
            fn mutate(
                &mut self,
                _: Environment,
                _: Mutation,
                _: Option<&[u8]>,
            ) -> Result<(), Failure> {
                Err(Failure::Unavailable)
            }
        }
        let mut credentials = Credentials::new(Failed(previous));
        let mut owner = Coordinator::new();
        owner.revoke();
        assert_eq!(
            credentials.change(
                Environment::Demo,
                Mutation::Replace,
                Some(("new", &pem)),
                &mut owner
            ),
            Err(Failure::Unavailable)
        );
        assert_eq!(
            credentials.change(Environment::Demo, Mutation::Remove, None, &mut owner),
            Err(Failure::Unavailable)
        );
        assert_eq!(
            credentials.status(Environment::Demo),
            Ok(Status::Saved {
                key_id: "old".into(),
                key_type: "ed25519"
            })
        );
    }

    #[test]
    fn replacement_validates_then_joins_shared_kalshi_work_without_stopping_spot() {
        let pem = ed25519_pem(10);
        let exited = Arc::new(AtomicBool::new(false));
        struct Memory {
            bytes: Vec<u8>,
            exited: Arc<AtomicBool>,
        }
        impl Store for Memory {
            fn read(&mut self, _: Environment) -> Result<Option<Vec<u8>>, Failure> {
                Ok(Some(self.bytes.clone()))
            }
            fn mutate(
                &mut self,
                _: Environment,
                _: Mutation,
                bytes: Option<&[u8]>,
            ) -> Result<(), Failure> {
                assert!(self.exited.load(Ordering::SeqCst));
                self.bytes = bytes.unwrap().to_vec();
                Ok(())
            }
        }
        let bytes = serde_json::to_vec(&Record {
            version: 1,
            key_id: "old".into(),
            private_key: pem.clone(),
        })
        .unwrap();
        let mut credentials = Credentials::new(Memory {
            bytes,
            exited: exited.clone(),
        });
        let mut owner = Coordinator::new();
        let old = owner.fence(Provider::Kalshi);
        let spot = owner.fence(Provider::Coinbase);
        let mut cancel = owner.cancellation(Provider::Kalshi);
        crate::block_on(async {
            owner
                .spawn(Provider::Kalshi, async move {
                    let _ = cancel.changed().await;
                    exited.store(true, Ordering::SeqCst);
                })
                .unwrap();
        });
        assert_eq!(
            credentials.change(
                Environment::Demo,
                Mutation::Replace,
                Some(("new", "bad")),
                &mut owner
            ),
            Err(Failure::InvalidCredential)
        );
        assert!(old.current(old.token()));
        credentials
            .change(
                Environment::Demo,
                Mutation::Replace,
                Some(("new", &pem)),
                &mut owner,
            )
            .unwrap();
        assert!(!old.current(old.token()));
        assert!(spot.current(spot.token()));
        owner.recover_provider(Provider::Kalshi, false).unwrap();
        assert!(!old.current(old.token()));
        assert!(owner.fence(Provider::Kalshi).current(1));
    }

    #[test]
    fn file_env_store_validates_mounted_pem_and_isolates_environments() {
        let dir = std::env::temp_dir().join(format!(
            "metten-cred-test-{}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let pem_path = dir.join("kalshi.pem");
        let pem = ed25519_pem(42);
        std::fs::write(&pem_path, &pem).unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&pem_path, std::fs::Permissions::from_mode(0o600)).unwrap();
        }

        let store = FileEnvStore::with_sources(
            EnvFileSource {
                key_id: Some("prod-key-id".into()),
                private_key_path: Some(pem_path.clone()),
            },
            EnvFileSource::default(),
        );
        let mut creds = Credentials::new(store);
        assert_eq!(
            creds.status(Environment::Production),
            Ok(Status::Saved {
                key_id: "prod-key-id".into(),
                key_type: "ed25519",
            })
        );
        assert_eq!(creds.status(Environment::Demo), Ok(Status::Missing));

        creds
            .with_signer(Environment::Production, |id, key| {
                assert_eq!(id, "prod-key-id");
                let sig = key.sign(&crate::providers::Route::Socket, 123)?;
                assert!(!sig.is_empty());
                Ok(())
            })
            .unwrap();

        // Invalid PEM is rejected without leaking contents.
        let bad_path = dir.join("bad.pem");
        std::fs::write(&bad_path, "not-a-valid-pem").unwrap();
        let mut bad = Credentials::new(FileEnvStore::with_sources(
            EnvFileSource {
                key_id: Some("prod-key-id".into()),
                private_key_path: Some(bad_path),
            },
            EnvFileSource::default(),
        ));
        assert_eq!(
            bad.status(Environment::Production),
            Err(Failure::InvalidCredential)
        );

        // Oversized file is rejected.
        let huge_path = dir.join("huge.pem");
        std::fs::write(&huge_path, vec![b'A'; MAX_PEM_BYTES + 64]).unwrap();
        let mut huge = Credentials::new(FileEnvStore::with_sources(
            EnvFileSource {
                key_id: Some("prod-key-id".into()),
                private_key_path: Some(huge_path),
            },
            EnvFileSource::default(),
        ));
        assert_eq!(
            huge.status(Environment::Production),
            Err(Failure::InvalidCredential)
        );

        // Missing file path is reported as Missing.
        let mut missing = Credentials::new(FileEnvStore::with_sources(
            EnvFileSource {
                key_id: Some("prod-key-id".into()),
                private_key_path: Some(dir.join("absent.pem")),
            },
            EnvFileSource::default(),
        ));
        assert_eq!(
            missing.status(Environment::Production),
            Err(Failure::Missing)
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
