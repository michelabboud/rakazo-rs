use chrono::{DateTime, NaiveDateTime, Utc};
use sqlx::{Column, Postgres, Row, Type, postgres::PgRow};

pub(crate) fn utc_timestamp(
    row: &PgRow,
    column: &str,
) -> Result<DateTime<Utc>, sqlx::Error> {
    optional_utc_timestamp(row, column)?.ok_or_else(|| sqlx::Error::ColumnDecode {
        index: column.to_owned(),
        source: Box::new(sqlx::error::UnexpectedNullError),
    })
}

pub(crate) fn optional_utc_timestamp(
    row: &PgRow,
    column: &str,
) -> Result<Option<DateTime<Utc>>, sqlx::Error> {
    // Prisma stores naive UTC timestamps. The exported Rust schema uses timestamptz.
    if <NaiveDateTime as Type<Postgres>>::compatible(row.try_column(column)?.type_info()) {
        return row.try_get::<Option<NaiveDateTime>, _>(column)
            .map(|value| value.map(|timestamp| timestamp.and_utc()));
    }
    row.try_get(column)
}
