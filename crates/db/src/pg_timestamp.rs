//! PostgreSQL instants shared by the exported schema and Prisma's UTC timestamps.

use chrono::{DateTime, FixedOffset, NaiveDateTime, SecondsFormat, Utc};
use sqlx::{
    Decode, Postgres, Row, Type, ValueRef,
    error::{BoxDynError, UnexpectedNullError},
    postgres::{PgRow, PgTypeInfo, PgValueFormat, PgValueRef},
};

/// An optional instant that can also be decoded by SQLx's derived row readers.
pub struct PgTimestamp(pub Option<DateTime<Utc>>);

impl Type<Postgres> for PgTimestamp {
    fn type_info() -> PgTypeInfo {
        <DateTime<Utc> as Type<Postgres>>::type_info()
    }

    fn compatible(ty: &PgTypeInfo) -> bool {
        <NaiveDateTime as Type<Postgres>>::compatible(ty)
            || <DateTime<Utc> as Type<Postgres>>::compatible(ty)
    }
}

impl<'r> Decode<'r, Postgres> for PgTimestamp {
    fn decode(value: PgValueRef<'r>) -> Result<Self, BoxDynError> {
        let ty = value.type_info();
        if !Self::compatible(&ty) {
            return Err("expected a PostgreSQL timestamp".into());
        }
        if value.is_null() {
            return Ok(Self(None));
        }
        let timestamp = if <NaiveDateTime as Type<Postgres>>::compatible(&ty) {
            // Prisma stores a UTC wall time.
            NaiveDateTime::decode(value)?.and_utc()
        } else if value.format() == PgValueFormat::Text {
            // The text protocol can represent an instant with the session's offset.
            DateTime::<FixedOffset>::decode(value)?.with_timezone(&Utc)
        } else {
            DateTime::<Utc>::decode(value)?
        };
        Ok(Self(Some(timestamp)))
    }
}

impl TryFrom<PgTimestamp> for DateTime<Utc> {
    type Error = UnexpectedNullError;

    fn try_from(value: PgTimestamp) -> Result<Self, Self::Error> {
        value.0.ok_or(UnexpectedNullError)
    }
}

pub fn utc_timestamp(row: &PgRow, column: &str) -> Result<DateTime<Utc>, sqlx::Error> {
    DateTime::try_from(row.try_get::<PgTimestamp, _>(column)?).map_err(|source| {
        sqlx::Error::ColumnDecode {
            index: column.to_owned(),
            source: Box::new(source),
        }
    })
}

pub fn optional_utc_timestamp(
    row: &PgRow,
    column: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    row.try_get::<PgTimestamp, _>(column)
        .map(|timestamp| timestamp.0)
}

/// JavaScript Date.toISOString renders UTC with exactly three fractional digits.
pub fn iso_millis(timestamp: DateTime<Utc>) -> String {
    timestamp.to_rfc3339_opts(SecondsFormat::Millis, true)
}

pub(crate) fn from_epoch_millis(ms: i64) -> Result<DateTime<Utc>, sqlx::Error> {
    DateTime::from_timestamp_millis(ms)
        .ok_or_else(|| sqlx::Error::Protocol("timestamp milliseconds are out of range".to_owned()))
}
