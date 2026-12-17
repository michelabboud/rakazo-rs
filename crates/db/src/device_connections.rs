//! Paired-computer connection records (ACC-14): the persisted
//! half of the socket hub — connection rows written with the
//! database clock, heartbeat refreshes, routing reads — plus the
//! Postgres `DeviceStore` the hub and client run on. All freshness
//! compares use `clock_timestamp()`, never the process clock.
//! TS sources: packages/adapters/src/devices/registry/
//! paired-device-socket-records.ts, user-device-gateway.ts
//! (lookup, route, list, pairedSince).

use sqlx::{PgPool, Row};

use chrono::NaiveDateTime;

use rakazo_adapters::paired_computer::hub::{
    ConnectionRow, DeviceRef, DeviceSession, DeviceStore, LiveComputerRow, ReleaseRow, RouteRow,
};
use rakazo_adapters::paired_computer::protocol::RevokeReason;
use rakazo_contracts::devices::PAIRED_DEVICE_KIND_COMPUTER;

use crate::error::DbError;
use crate::paired_devices::{
    AuthenticatedDevice, ReleaseDevice, STALE_AFTER_MS, bearer_token, constant_time_eq,
    hash_device_token, revoke_signed_out,
};
use crate::security_events::Caller;
use crate::system_tx::{Isolation, begin};

pub type Result<T> = std::result::Result<T, DbError>;

/// The outcome of a connect-path credential lookup (C2): the
/// device, a refusal with its reason word when the revocation
/// carries one, or no credential at all.
pub enum ConnectAuth {
    Device(AuthenticatedDevice),
    Refused(Option<RevokeReason>),
    Anonymous,
}

fn revoke_reason_of(revoked_by: Option<&str>) -> Option<RevokeReason> {
    match revoked_by {
        Some("session") => Some(RevokeReason::SessionEnded),
        _ => None,
    }
}

/// C2/D5: authenticate a connecting computer, naming the refusal
/// reason the refused upgrade must carry. Errors are the caller's
/// 500.
pub async fn authenticate_connect(
    pool: &PgPool,
    caller: &Caller,
    authorization: Option<&str>,
) -> Result<ConnectAuth> {
    let Some(token) = bearer_token(authorization) else {
        return Ok(ConnectAuth::Anonymous);
    };
    let presented_hash = hash_device_token(token);
    let row = sqlx::query(
        r#"SELECT id, "userId", name, platform, kind, "revokedAt", "revokedBy", "sessionId", "tokenHash"
           FROM user_devices WHERE "tokenHash" = $1"#,
    )
    .bind(&presented_hash)
    .fetch_optional(pool)
    .await?;
    let Some(row) = row else {
        return Ok(ConnectAuth::Anonymous);
    };
    let stored_hash: String = row.try_get("tokenHash")?;
    if !constant_time_eq(stored_hash.as_bytes(), presented_hash.as_bytes()) {
        return Ok(ConnectAuth::Anonymous);
    }
    let kind: String = row.try_get("kind")?;
    if kind != PAIRED_DEVICE_KIND_COMPUTER {
        return Ok(ConnectAuth::Anonymous);
    }
    let revoked_by: Option<String> = row.try_get("revokedBy")?;
    if row
        .try_get::<Option<NaiveDateTime>, _>("revokedAt")?
        .is_some()
    {
        return Ok(ConnectAuth::Refused(revoke_reason_of(
            revoked_by.as_deref(),
        )));
    }
    let device = AuthenticatedDevice {
        id: row.try_get("id")?,
        user_id: row.try_get("userId")?,
        name: row.try_get("name")?,
        platform: row.try_get("platform")?,
    };
    let release = ReleaseDevice {
        id: device.id.clone(),
        session_id: row.try_get("sessionId")?,
        kind,
    };
    let revoked = revoke_signed_out(
        pool,
        caller,
        &device.user_id,
        std::slice::from_ref(&release),
    )
    .await?;
    if !revoked.is_empty() {
        return Ok(ConnectAuth::Refused(Some(RevokeReason::SessionEnded)));
    }
    Ok(ConnectAuth::Device(device))
}

/// The Postgres `DeviceStore`: one pool, the database clock.
pub struct PgDeviceStore {
    pool: PgPool,
}

impl PgDeviceStore {
    pub fn new(pool: PgPool) -> Self {
        Self { pool }
    }

    pub fn pool(&self) -> &PgPool {
        &self.pool
    }
}

type StoreResult<T> = std::result::Result<T, String>;

fn db<T, E>(result: std::result::Result<T, E>) -> StoreResult<T>
where
    E: Into<DbError>,
{
    result.map_err(|error| error.into().to_string())
}

async fn record_connection(
    pool: &PgPool,
    device_id: &str,
    connection_id: &str,
    address: &str,
) -> Result<()> {
    let mut tx = begin(
        pool,
        "record a user device connection",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"INSERT INTO user_device_connections
               ("deviceId", "connectionId", address, "connectedAt", "heartbeatAt")
           VALUES ($1, $2, $3, clock_timestamp(), clock_timestamp())
           ON CONFLICT ("deviceId") DO UPDATE SET
               "connectionId" = EXCLUDED."connectionId",
               address = EXCLUDED.address,
               "connectedAt" = EXCLUDED."connectedAt",
               "heartbeatAt" = EXCLUDED."heartbeatAt""#,
    )
    .bind(device_id)
    .bind(connection_id)
    .bind(address)
    .execute(&mut *tx)
    .await?;
    sqlx::query(r#"UPDATE user_devices SET "lastSeenAt" = clock_timestamp() WHERE id = $1"#)
        .bind(device_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    Ok(())
}

async fn refresh_connections(
    pool: &PgPool,
    live: &[(String, String)],
) -> Result<Vec<DeviceSession>> {
    let device_ids: Vec<&str> = live.iter().map(|(device, _)| device.as_str()).collect();
    let connection_ids: Vec<&str> = live.iter().map(|(_, conn)| conn.as_str()).collect();
    let mut tx = begin(
        pool,
        "refresh user device connections",
        Isolation::ReadCommitted,
    )
    .await?;
    sqlx::query(
        r#"UPDATE user_device_connections
           SET "heartbeatAt" = clock_timestamp() WHERE "connectionId" = ANY($1)"#,
    )
    .bind(&connection_ids)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        r#"UPDATE user_devices SET "lastSeenAt" = clock_timestamp()
           WHERE id = ANY($1)"#,
    )
    .bind(&device_ids)
    .execute(&mut *tx)
    .await?;
    let rows = sqlx::query(
        r#"SELECT id, "userId", "revokedAt", "revokedBy", "sessionId"
           FROM user_devices WHERE id = ANY($1)"#,
    )
    .bind(&device_ids)
    .fetch_all(&mut *tx)
    .await?;
    tx.commit().await?;
    rows.iter()
        .map(|row| {
            Ok(DeviceSession {
                id: row.try_get("id")?,
                user_id: row.try_get("userId")?,
                revoked_at: row.try_get("revokedAt")?,
                revoked_by: row.try_get("revokedBy")?,
                session_id: row.try_get("sessionId")?,
            })
        })
        .collect()
}

async fn connection_session(pool: &PgPool, device_id: &str) -> Result<Option<DeviceSession>> {
    let row = sqlx::query(
        r#"SELECT id, "userId", "revokedAt", "revokedBy", "sessionId"
           FROM user_devices WHERE id = $1"#,
    )
    .bind(device_id)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(DeviceSession {
            id: row.try_get("id")?,
            user_id: row.try_get("userId")?,
            revoked_at: row.try_get("revokedAt")?,
            revoked_by: row.try_get("revokedBy")?,
            session_id: row.try_get("sessionId")?,
        })
    })
    .transpose()
}

async fn route(pool: &PgPool, user_id: &str, device_id: Option<&str>) -> Result<Option<RouteRow>> {
    let row = sqlx::query(
        r#"SELECT c."deviceId" AS "deviceId", c."connectionId" AS "connectionId",
                  c.address AS address, d.name AS name, d.platform AS platform
           FROM user_device_connections c
           JOIN user_devices d ON d.id = c."deviceId"
           WHERE c."heartbeatAt" > clock_timestamp() - make_interval(secs => $3)
             AND d."userId" = $1
             AND d."revokedAt" IS NULL
             AND d.kind = $4
             AND ($2::text IS NULL OR c."deviceId" = $2)
           ORDER BY d."createdAt" ASC, c."deviceId" ASC
           LIMIT 1"#,
    )
    .bind(user_id)
    .bind(device_id)
    .bind(STALE_AFTER_MS as f64 / 1000.0)
    .bind(PAIRED_DEVICE_KIND_COMPUTER)
    .fetch_optional(pool)
    .await?;
    row.map(|row| {
        Ok(RouteRow {
            device_id: row.try_get("deviceId")?,
            connection_id: row.try_get("connectionId")?,
            address: row.try_get("address")?,
            name: row.try_get("name")?,
            platform: row.try_get("platform")?,
        })
    })
    .transpose()
}

impl DeviceStore for PgDeviceStore {
    fn record_connection<'a>(
        &'a self,
        device_id: &'a str,
        connection_id: &'a str,
        address: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = StoreResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db(record_connection(&self.pool, device_id, connection_id, address).await)
        })
    }

    fn forget_connection<'a>(
        &'a self,
        connection_id: &'a str,
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = StoreResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db(
                sqlx::query(r#"DELETE FROM user_device_connections WHERE "connectionId" = $1"#)
                    .bind(connection_id)
                    .execute(&self.pool)
                    .await
                    .map(|_| ()),
            )
        })
    }

    fn forget_connections<'a>(
        &'a self,
        connection_ids: &'a [String],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = StoreResult<()>> + Send + 'a>> {
        Box::pin(async move {
            db(
                sqlx::query(
                    r#"DELETE FROM user_device_connections WHERE "connectionId" = ANY($1)"#,
                )
                .bind(connection_ids)
                .execute(&self.pool)
                .await
                .map(|_| ()),
            )
        })
    }

    fn refresh_connections<'a>(
        &'a self,
        live: &'a [(String, String)],
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Vec<DeviceSession>>> + Send + 'a>,
    > {
        Box::pin(async move { db(refresh_connections(&self.pool, live).await) })
    }

    fn connection_session<'a>(
        &'a self,
        device_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Option<DeviceSession>>> + Send + 'a>,
    > {
        Box::pin(async move { db(connection_session(&self.pool, device_id).await) })
    }

    fn revoke_signed_out<'a>(
        &'a self,
        devices: &'a [DeviceRef],
    ) -> std::pin::Pin<Box<dyn std::future::Future<Output = StoreResult<Vec<String>>> + Send + 'a>>
    {
        Box::pin(async move {
            let caller = Caller::default();
            let mut grouped: std::collections::HashMap<&str, Vec<ReleaseDevice>> =
                std::collections::HashMap::new();
            for device in devices {
                grouped
                    .entry(device.user_id.as_str())
                    .or_default()
                    .push(ReleaseDevice {
                        id: device.id.clone(),
                        session_id: device.session_id.clone(),
                        kind: String::new(),
                    });
            }
            let mut revoked = Vec::new();
            for (user_id, group) in grouped {
                let mut ids = db(revoke_signed_out(&self.pool, &caller, user_id, &group).await)?;
                revoked.append(&mut ids);
            }
            Ok(revoked)
        })
    }

    fn route<'a>(
        &'a self,
        user_id: &'a str,
        device_id: Option<&'a str>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Option<RouteRow>>> + Send + 'a>,
    > {
        Box::pin(async move { db(route(&self.pool, user_id, device_id).await) })
    }

    fn connection_for<'a>(
        &'a self,
        device_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Option<ConnectionRow>>> + Send + 'a>,
    > {
        Box::pin(async move {
            let row = db(sqlx::query(
                r#"SELECT "deviceId", "connectionId", address
                       FROM user_device_connections WHERE "deviceId" = $1"#,
            )
            .bind(device_id)
            .fetch_optional(&self.pool)
            .await)?;
            row.map(|row| {
                Ok(ConnectionRow {
                    device_id: row.try_get("deviceId")?,
                    connection_id: row.try_get("connectionId")?,
                    address: row.try_get("address")?,
                })
            })
            .transpose()
            .map_err(|error: DbError| error.to_string())
        })
    }

    fn live_computers<'a>(
        &'a self,
        user_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Vec<LiveComputerRow>>> + Send + 'a>,
    > {
        Box::pin(async move {
            let rows = db(
                sqlx::query(
                    r#"SELECT d.id, d.name, d.platform,
                              EXISTS (SELECT 1 FROM user_device_connections uc
                                      WHERE uc."deviceId" = d.id
                                        AND uc."heartbeatAt" > clock_timestamp() - make_interval(secs => $2)) AS connected
                       FROM user_devices d
                       WHERE d."userId" = $1 AND d."revokedAt" IS NULL AND d.kind = $3
                       ORDER BY d."createdAt" DESC"#,
                )
                .bind(user_id)
                .bind(STALE_AFTER_MS as f64 / 1000.0)
                .bind(PAIRED_DEVICE_KIND_COMPUTER)
                .fetch_all(&self.pool)
                .await,
            )?;
            rows.iter()
                .map(|row| {
                    Ok(LiveComputerRow {
                        device_id: row.try_get("id")?,
                        name: row.try_get("name")?,
                        platform: row.try_get("platform")?,
                        connected: row.try_get("connected")?,
                    })
                })
                .collect::<Result<Vec<_>>>()
                .map_err(|error| error.to_string())
        })
    }

    fn paired_since<'a>(
        &'a self,
        user_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Option<NaiveDateTime>>> + Send + 'a>,
    > {
        Box::pin(async move {
            db(sqlx::query_scalar(
                r#"SELECT "createdAt" FROM user_devices
                       WHERE "userId" = $1 AND "revokedAt" IS NULL AND kind = $2
                       ORDER BY "createdAt" ASC LIMIT 1"#,
            )
            .bind(user_id)
            .bind(PAIRED_DEVICE_KIND_COMPUTER)
            .fetch_optional(&self.pool)
            .await)
        })
    }

    fn unrevoked_devices<'a>(
        &'a self,
        user_id: &'a str,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = StoreResult<Vec<ReleaseRow>>> + Send + 'a>,
    > {
        Box::pin(async move {
            let rows = db(sqlx::query(
                r#"SELECT id, "userId", "sessionId", kind FROM user_devices
                       WHERE "userId" = $1 AND "revokedAt" IS NULL"#,
            )
            .bind(user_id)
            .fetch_all(&self.pool)
            .await)?;
            rows.iter()
                .map(|row| {
                    Ok(ReleaseRow {
                        device: DeviceRef {
                            id: row.try_get("id")?,
                            user_id: row.try_get("userId")?,
                            session_id: row.try_get("sessionId")?,
                        },
                        kind: row.try_get("kind")?,
                    })
                })
                .collect::<Result<Vec<_>>>()
                .map_err(|error| error.to_string())
        })
    }
}
