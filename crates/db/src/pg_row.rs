use sqlx::{Column, Decode, Postgres, Row, Type, postgres::PgRow};

/// Check the column type even when SQLx would accept a NULL without checking it.
pub fn column<'r, T: Decode<'r, Postgres> + Type<Postgres>>(
    row: &'r PgRow,
    name: &str,
) -> Result<T, sqlx::Error> {
    let ty = row.try_column(name)?.type_info();
    if !T::compatible(ty) {
        return Err(sqlx::Error::ColumnDecode {
            index: name.to_owned(),
            source: "unexpected PostgreSQL column type".into(),
        });
    }
    row.try_get(name)
}
