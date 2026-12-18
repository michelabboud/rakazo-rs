//! The `OBJECT_STORAGE_*` settings every backend shares, apart
//! from credentials (bucket, endpoint, prefix), plus the S3
//! additions (T47-1). TS: `object-storage-common.ts:37-72` and
//! `s3-object-storage.ts:126-139`.

use super::{ConfigError, EnvMap};

fn setting<'a>(env: &'a EnvMap, key: &str) -> Option<&'a str> {
    env.get(key).map(|value| value.trim())
}

/// Bucket, endpoint and key prefix. `None` when the bucket is
/// unset or blank — object storage off, and every other setting
/// ignored.
#[derive(Clone, Debug, PartialEq)]
pub struct ObjectStorageTarget {
    pub bucket: String,
    /// Service URL; `None` uses the backend's default endpoint.
    pub endpoint: Option<String>,
    /// Prepended to every key (trailing slash or empty).
    pub prefix: String,
}

pub(crate) fn target_from_env(env: &EnvMap) -> Result<Option<ObjectStorageTarget>, ConfigError> {
    let bucket = setting(env, "OBJECT_STORAGE_BUCKET").filter(|v| !v.is_empty());
    let Some(bucket) = bucket else {
        return Ok(None);
    };
    let endpoint = setting(env, "OBJECT_STORAGE_ENDPOINT").filter(|v| !v.is_empty());
    if let Some(endpoint) = endpoint
        && !endpoint.starts_with("http://")
        && !endpoint.starts_with("https://")
    {
        return Err(ConfigError(
            "OBJECT_STORAGE_ENDPOINT must be an http(s) URL".to_owned(),
        ));
    }
    let prefix = setting(env, "OBJECT_STORAGE_PREFIX")
        .unwrap_or("")
        .trim_matches('/');
    Ok(Some(ObjectStorageTarget {
        bucket: bucket.to_owned(),
        endpoint: endpoint.map(str::to_owned),
        prefix: if prefix.is_empty() {
            String::new()
        } else {
            format!("{prefix}/")
        },
    }))
}

/// Target plus key credentials. Credentials are required rather
/// than taken from an SDK default chain, so object storage never
/// borrows credentials configured for something else.
pub(crate) fn connection_from_env(
    env: &EnvMap,
) -> Result<Option<(ObjectStorageTarget, String, String)>, ConfigError> {
    let Some(target) = target_from_env(env)? else {
        return Ok(None);
    };
    let access_key_id = setting(env, "OBJECT_STORAGE_ACCESS_KEY_ID").filter(|v| !v.is_empty());
    let secret = setting(env, "OBJECT_STORAGE_SECRET_ACCESS_KEY").filter(|v| !v.is_empty());
    let (Some(access_key_id), Some(secret)) = (access_key_id, secret) else {
        return Err(ConfigError(
            "OBJECT_STORAGE_ACCESS_KEY_ID and OBJECT_STORAGE_SECRET_ACCESS_KEY are required with OBJECT_STORAGE_BUCKET"
                .to_owned(),
        ));
    };
    Ok(Some((target, access_key_id.to_owned(), secret.to_owned())))
}

/// S3 settings: the shared connection plus region and addressing
/// style.
#[derive(Clone, Debug, PartialEq)]
pub struct S3Config {
    pub bucket: String,
    pub endpoint: Option<String>,
    pub prefix: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    pub region: String,
    /// Address the bucket in the path instead of the host name.
    pub path_style: bool,
}

impl S3Config {
    pub fn from_env(env: &EnvMap) -> Result<Option<Self>, ConfigError> {
        let Some((target, access_key_id, secret_access_key)) = connection_from_env(env)? else {
            return Ok(None);
        };
        let path_style = setting(env, "OBJECT_STORAGE_PATH_STYLE").map(str::to_lowercase);
        if let Some(path_style) = path_style.as_deref()
            && !path_style.is_empty()
            && path_style != "true"
            && path_style != "false"
        {
            return Err(ConfigError(
                "OBJECT_STORAGE_PATH_STYLE must be \"true\" or \"false\"".to_owned(),
            ));
        }
        Ok(Some(Self {
            bucket: target.bucket,
            endpoint: target.endpoint,
            prefix: target.prefix,
            access_key_id,
            secret_access_key,
            region: setting(env, "OBJECT_STORAGE_REGION")
                .filter(|v| !v.is_empty())
                .unwrap_or("us-east-1")
                .to_owned(),
            path_style: path_style.as_deref() == Some("true"),
        }))
    }

    pub fn target(&self) -> ObjectStorageTarget {
        ObjectStorageTarget {
            bucket: self.bucket.clone(),
            endpoint: self.endpoint.clone(),
            prefix: self.prefix.clone(),
        }
    }
}
