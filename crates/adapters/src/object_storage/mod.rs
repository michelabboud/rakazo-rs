//! Object storage (TOOL-47 S3, TOOL-48 Azure): put/get/list/delete
//! over byte streams, configured by `OBJECT_STORAGE_*` settings.
//! TS sources: `packages/adapters/src/storage/
//! object-storage-common.ts`, `.../providers/object-storage/
//! s3/s3-object-storage.ts`, `.../storage/create-object-storage.ts`.

pub mod azure;
pub mod entra;
pub mod s3;
pub mod shared_key;
pub mod sigv4;

mod config;
mod parts;

use std::{collections::HashMap, fmt, future::Future, pin::Pin, sync::Arc};

use chrono::{DateTime, Utc};
use futures_util::Stream;

pub use bytes::Bytes;
pub use config::{ObjectStorageTarget, S3Config};
pub use parts::PART_BYTES;

/// Settings handed to [`create_object_storage`]: the process env
/// as a map, so tests pass fixtures instead of touching globals.
pub type EnvMap = HashMap<String, String>;

/// A streamed object body: chunks in order, `StorageError` when
/// the source (or the store mid-body) fails.
pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, StorageError>> + Send>>;

pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;
pub type BoxStream<'a, T> = Pin<Box<dyn Stream<Item = T> + Send + 'a>>;

#[derive(Clone, Debug)]
pub struct StoredObject {
    pub key: String,
    pub last_modified: DateTime<Utc>,
}

/// One storage failure. `Unavailable` is the passing-outage text
/// clients see; `NotFound` is a missing object; `Refused` carries
/// the store's own refusal; `Source` is the caller's stream (or a
/// protocol surprise) failing.
#[derive(Debug)]
pub enum StorageError {
    Unavailable,
    NotFound,
    Refused(String),
    Source(String),
}

impl fmt::Display for StorageError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            StorageError::Unavailable => {
                write!(f, "File storage is not responding. Try again in a moment.")
            }
            StorageError::NotFound => write!(f, "Object storage object not found"),
            StorageError::Refused(text) | StorageError::Source(text) => write!(f, "{text}"),
        }
    }
}

impl std::error::Error for StorageError {}

/// A wrong `OBJECT_STORAGE_*` setting, named at startup exactly
/// as TypeScript names it.
#[derive(Debug)]
pub struct ConfigError(pub String);

impl fmt::Display for ConfigError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}", self.0)
    }
}

impl std::error::Error for ConfigError {}

/// The four object actions (TS adapter-kit `ObjectStorage`).
pub trait ObjectStorage: Send + Sync {
    /// Write the whole stream as one object, replacing any object
    /// with that key.
    fn put(&self, key: &str, body: ByteStream) -> BoxFuture<'_, Result<(), StorageError>>;
    /// The object's body as a stream; errors when it does not exist.
    fn get(&self, key: &str) -> BoxFuture<'_, Result<ByteStream, StorageError>>;
    fn list<'a>(&'a self, prefix: &'a str) -> BoxStream<'a, Result<StoredObject, StorageError>>;
    /// Delete the named objects; missing keys are not an error.
    fn delete(&self, keys: &[String]) -> BoxFuture<'_, Result<(), StorageError>>;
}

pub fn env_from_process() -> EnvMap {
    std::env::vars().collect()
}

fn setting<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    env.get(key).map(|value| value.trim())
}

/// The storage this deployment is configured for, or `None` when
/// `OBJECT_STORAGE_BUCKET` is unset. `OBJECT_STORAGE_PROTOCOL`
/// picks the backend and defaults to `s3`; an Entra setting under
/// any other protocol is refused here (T47-2).
pub fn create_object_storage(env: &EnvMap) -> Result<Option<Arc<dyn ObjectStorage>>, ConfigError> {
    let protocol = setting(env, "OBJECT_STORAGE_PROTOCOL")
        .map(str::to_lowercase)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "s3".to_owned());
    match protocol.as_str() {
        "azure-blob" => Ok(azure::AzureConfig::from_env(env)?.map(|config| {
            Arc::new(azure::AzureBlobObjectStorage::new(config)) as Arc<dyn ObjectStorage>
        })),
        "s3" => {
            refuse_entra_auth_under_other_protocol(env)?;
            Ok(S3Config::from_env(env)?
                .map(|config| Arc::new(s3::S3ObjectStorage::new(config)) as Arc<dyn ObjectStorage>))
        }
        _ => Err(ConfigError(
            "OBJECT_STORAGE_PROTOCOL must be \"s3\" or \"azure-blob\"".to_owned(),
        )),
    }
}

/// TS `refuseEntraAuthUnderOtherProtocol`: an Entra kind selected
/// while S3 is active must not be silently ignored.
fn refuse_entra_auth_under_other_protocol(env: &EnvMap) -> Result<(), ConfigError> {
    let auth = setting(env, "OBJECT_STORAGE_AUTH")
        .map(str::to_lowercase)
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "account-key".to_owned());
    let bucket_set = setting(env, "OBJECT_STORAGE_BUCKET").is_some_and(|v| !v.is_empty());
    if auth != "account-key" && bucket_set {
        return Err(ConfigError(
            "OBJECT_STORAGE_AUTH applies only with OBJECT_STORAGE_PROTOCOL=azure-blob; unset it for S3"
                .to_owned(),
        ));
    }
    Ok(())
}
