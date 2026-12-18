//! PostgreSQL backup metadata assembly, row streaming and restore.

use dbglass_core::{BackupObjectKind, Error, ObjectDump, Result, RoutineKind};
use futures_util::TryStreamExt;
use sqlx::{AssertSqlSafe, Column, Row, TypeInfo};

use crate::connection::{PostgresConnection, map_query_error};
use crate::helpers::{decode_text_cell_with_type, qualify, quote_identifier, render_literal};
use dbglass_core::Connection;

/// Rows per `INSERT` while restoring a table.
const RESTORE_INSERT_BATCH_ROWS: usize = 1_000;
/// Byte budget per `INSERT` while restoring a table.
const RESTORE_INSERT_BATCH_BYTES: usize = 4 * 1024 * 1024;

pub(crate) async fn backup_object_metadata(
    connection: &PostgresConnection,
    database: &str,
    kind: BackupObjectKind,
    name: &str,
) -> Result<ObjectDump> {
    match kind {
        BackupObjectKind::Table => {
            let schema = connection.table_schema(database, name).await?;
            let mut ddl = connection.table_schema_sql(database, name, None, &schema);
            let (schema_name, bare) = connection.resolve_object(database, name).await?;
            // The schema renderer only knows plain column indexes; an index on an expression
            // (`lower(email)`) would otherwise be missing from every backup and dump.
            for statement in expression_index_ddl(connection, database, &schema_name, &bare).await?
            {
                ddl.push_str(";\n");
                ddl.push_str(&statement);
            }
            let references = schema
                .foreign_keys
                .iter()
                .map(|foreign_key| {
                    let referenced_schema = if foreign_key.referenced_schema.trim().is_empty() {
                        schema_name.as_str()
                    } else {
                        foreign_key.referenced_schema.trim()
                    };
                    if referenced_schema.is_empty() {
                        foreign_key.referenced_table.clone()
                    } else {
                        format!("{referenced_schema}.{}", foreign_key.referenced_table)
                    }
                })
                .collect();
            let fields = connection
                .columns(database, name)
                .await?
                .into_iter()
                .map(|column| column.name)
                .collect();
            let trigger_ddl = schema
                .triggers
                .iter()
                .map(|trigger| trigger.statement.clone())
                .collect();
            Ok(ObjectDump {
                name: name.to_string(),
                kind,
                ddl,
                drop_ddl: format!(
                    "DROP TABLE IF EXISTS {} CASCADE",
                    qualify(&schema_name, &bare)
                ),
                references,
                fields,
                trigger_ddl,
                rows: Vec::new(),
            })
        }
        BackupObjectKind::View => {
            let (schema_name, bare) = connection.resolve_object(database, name).await?;
            Ok(ObjectDump {
                name: name.to_string(),
                kind,
                ddl: connection.view_details(database, name).await?.definition,
                drop_ddl: format!(
                    "DROP VIEW IF EXISTS {} CASCADE",
                    qualify(&schema_name, &bare)
                ),
                references: Vec::new(),
                fields: Vec::new(),
                trigger_ddl: Vec::new(),
                rows: Vec::new(),
            })
        }
        BackupObjectKind::Function => {
            let definition = match connection
                .routine_details(database, RoutineKind::Procedure, name)
                .await
            {
                Ok(details) => details.definition,
                Err(_) => {
                    connection
                        .routine_details(database, RoutineKind::Function, name)
                        .await?
                        .definition
                }
            };
            let (schema_name, bare) = connection.resolve_object(database, name).await?;
            let keyword = if definition.to_ascii_uppercase().contains(" PROCEDURE ") {
                "PROCEDURE"
            } else {
                "FUNCTION"
            };
            let identity = routine_drop_identity(&schema_name, &bare, &definition);
            Ok(ObjectDump {
                name: name.to_string(),
                kind,
                ddl: definition,
                drop_ddl: format!("DROP {keyword} IF EXISTS {identity}"),
                references: Vec::new(),
                fields: Vec::new(),
                trigger_ddl: Vec::new(),
                rows: Vec::new(),
            })
        }
        BackupObjectKind::Event => Ok(ObjectDump {
            name: name.to_string(),
            kind,
            ddl: String::new(),
            drop_ddl: String::new(),
            references: Vec::new(),
            fields: Vec::new(),
            trigger_ddl: Vec::new(),
            rows: Vec::new(),
        }),
        BackupObjectKind::Type => {
            let (schema_name, bare) = connection.resolve_object(database, name).await?;
            let ddl = type_ddl(connection, database, &schema_name, &bare).await?;
            let keyword = if ddl.to_ascii_uppercase().starts_with("CREATE DOMAIN") {
                "DOMAIN"
            } else {
                "TYPE"
            };
            Ok(ObjectDump {
                name: name.to_string(),
                kind,
                ddl,
                drop_ddl: format!(
                    "DROP {keyword} IF EXISTS {} CASCADE",
                    qualify(&schema_name, &bare)
                ),
                references: Vec::new(),
                fields: Vec::new(),
                trigger_ddl: Vec::new(),
                rows: Vec::new(),
            })
        }
    }
}

/// The user-defined types of a database: enums and domains, schema-qualified and ordered by name.
/// Composite types are left out; they are created by `CREATE TYPE … AS (…)` and would need a
/// column-by-column render for little gain.
pub(crate) async fn list_types(
    connection: &PostgresConnection,
    database: &str,
) -> Result<Vec<String>> {
    let pool = connection.pool_for(database).await?;
    let rows = sqlx::query(
        "SELECT n.nspname || '.' || t.typname \
         FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE t.typtype IN ('e', 'd') \
           AND n.nspname NOT IN ('pg_catalog', 'information_schema') \
           AND n.nspname NOT LIKE 'pg\\_%' \
         ORDER BY 1",
    )
    .fetch_all(&pool)
    .await
    .map_err(map_query_error)?;
    Ok(rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>(0).ok())
        .collect())
}

/// Render a type's `CREATE` statement from the catalogue: `CREATE TYPE … AS ENUM (…)` for an enum,
/// `CREATE DOMAIN … AS …` (with default, not-null and checks) for a domain.
async fn type_ddl(
    connection: &PostgresConnection,
    database: &str,
    schema: &str,
    name: &str,
) -> Result<String> {
    let pool = connection.pool_for(database).await?;
    let qualified = qualify(schema, name);
    let row = sqlx::query(
        "SELECT t.typtype::text, \
                (SELECT string_agg(quote_literal(e.enumlabel), ', ' ORDER BY e.enumsortorder) \
                   FROM pg_enum e WHERE e.enumtypid = t.oid) AS labels, \
                format_type(t.typbasetype, t.typtypmod) AS base, \
                t.typnotnull, \
                t.typdefault, \
                (SELECT string_agg(pg_get_constraintdef(c.oid), ' ' ORDER BY c.conname) \
                   FROM pg_constraint c WHERE c.contypid = t.oid) AS checks \
         FROM pg_type t \
         JOIN pg_namespace n ON n.oid = t.typnamespace \
         WHERE n.nspname = $1 AND t.typname = $2",
    )
    .bind(schema)
    .bind(name)
    .fetch_optional(&pool)
    .await
    .map_err(map_query_error)?
    .ok_or_else(|| Error::Query(format!("type {qualified} does not exist")))?;
    let type_kind: String = row.try_get(0).unwrap_or_default();
    match type_kind.as_str() {
        "e" => {
            let labels: Option<String> = row.try_get(1).ok().flatten();
            Ok(format!(
                "CREATE TYPE {qualified} AS ENUM ({})",
                labels.unwrap_or_default()
            ))
        }
        "d" => {
            let base: String = row.try_get(2).unwrap_or_default();
            let not_null: bool = row.try_get(3).unwrap_or(false);
            let default: Option<String> = row.try_get(4).ok().flatten();
            let checks: Option<String> = row.try_get(5).ok().flatten();
            let mut ddl = format!("CREATE DOMAIN {qualified} AS {base}");
            if let Some(default) = default.filter(|value| !value.trim().is_empty()) {
                ddl.push_str(&format!(" DEFAULT {default}"));
            }
            if not_null {
                ddl.push_str(" NOT NULL");
            }
            if let Some(checks) = checks.filter(|value| !value.trim().is_empty()) {
                ddl.push(' ');
                ddl.push_str(&checks);
            }
            Ok(ddl)
        }
        other => Err(Error::Query(format!(
            "type {qualified} has unsupported type kind {other}"
        ))),
    }
}

pub(crate) async fn stream_table_rows(
    connection: &PostgresConnection,
    database: &str,
    table: &str,
    on_row: &mut (dyn for<'a> FnMut(&'a str) -> Result<()> + Send),
) -> Result<u64> {
    let (schema, bare) = connection.resolve_object(database, table).await?;
    let qualified = qualify(&schema, &bare);
    let pool = connection.pool_for(database).await?;
    let mut pinned = pool.acquire().await.map_err(map_query_error)?;
    // The simple query protocol streams text values, which render directly to literals.
    let mut stream =
        sqlx::raw_sql(AssertSqlSafe(format!("SELECT * FROM {qualified}"))).fetch(&mut *pinned);
    let mut count = 0u64;
    let mut column_count = 0usize;
    let mut types: Vec<String> = Vec::new();
    while let Some(item) = stream.try_next().await.map_err(map_query_error)? {
        if column_count == 0 {
            column_count = item.columns().len();
            types = item
                .columns()
                .iter()
                .map(|column| column.type_info().name().to_ascii_uppercase())
                .collect();
        }
        let mut tuple = String::from("(");
        for index in 0..column_count {
            if index > 0 {
                tuple.push_str(", ");
            }
            tuple.push_str(&render_literal(&decode_text_cell_with_type(
                &item,
                index,
                types.get(index).map(String::as_str).unwrap_or(""),
            )));
        }
        tuple.push(')');
        on_row(&tuple)?;
        count += 1;
    }
    Ok(count)
}

/// `CREATE INDEX` statements for a table's indexes that carry an expression, rendered by the
/// server so the exact expression text survives.
async fn expression_index_ddl(
    connection: &PostgresConnection,
    database: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<String>> {
    let pool = connection.pool_for(database).await?;
    let rows = sqlx::query(
        "SELECT pg_get_indexdef(ix.indexrelid) \
         FROM pg_index ix \
         JOIN pg_class i ON i.oid = ix.indexrelid \
         JOIN pg_class t ON t.oid = ix.indrelid \
         JOIN pg_namespace n ON n.oid = t.relnamespace \
         WHERE n.nspname = $1 AND t.relname = $2 \
           AND ix.indexprs IS NOT NULL \
           AND NOT EXISTS (SELECT 1 FROM pg_constraint u WHERE u.conindid = ix.indexrelid) \
         ORDER BY i.relname",
    )
    .bind(schema)
    .bind(table)
    .fetch_all(&pool)
    .await
    .map_err(map_query_error)?;
    Ok(rows
        .iter()
        .filter_map(|row| row.try_get::<String, _>(0).ok())
        .collect())
}

/// Stream a table's rows as `COPY … TO STDOUT` text, one row per callback.
///
/// COPY's text format escapes embedded newlines, tabs and backslashes, so a row never spans two
/// lines; the archive stores those lines verbatim and `COPY … FROM STDIN` reads them back.
pub(crate) async fn stream_table_copy(
    connection: &PostgresConnection,
    database: &str,
    table: &str,
    on_row: &mut (dyn for<'a> FnMut(&'a str) -> Result<()> + Send),
) -> Result<u64> {
    let (schema, bare) = connection.resolve_object(database, table).await?;
    let qualified = qualify(&schema, &bare);
    let pool = connection.pool_for(database).await?;
    let mut pinned = pool.acquire().await.map_err(map_query_error)?;
    let mut stream = pinned
        .copy_out_raw(&format!("COPY {qualified} TO STDOUT"))
        .await
        .map_err(map_query_error)?;
    let mut pending: Vec<u8> = Vec::new();
    let mut count = 0u64;
    while let Some(chunk) = stream.try_next().await.map_err(map_query_error)? {
        pending.extend_from_slice(&chunk);
        let mut consumed = 0usize;
        while let Some(offset) = pending[consumed..].iter().position(|byte| *byte == b'\n') {
            let end = consumed + offset;
            let line = String::from_utf8_lossy(&pending[consumed..end]);
            if !line.is_empty() {
                on_row(&line)?;
                count += 1;
            }
            consumed = end + 1;
        }
        pending.drain(..consumed);
    }
    // COPY terminates every row, so anything left has no final newline; keep it anyway.
    if !pending.is_empty() {
        let line = String::from_utf8_lossy(&pending);
        if !line.is_empty() {
            on_row(&line)?;
            count += 1;
        }
    }
    Ok(count)
}

pub(crate) async fn restore_object(
    connection: &PostgresConnection,
    database: &str,
    object: &ObjectDump,
) -> Result<()> {
    restore_object_inner(connection, database, object, None).await
}

/// Restore an object whose rows were stored as `COPY … TO STDOUT` text.
pub(crate) async fn restore_object_bulk(
    connection: &PostgresConnection,
    database: &str,
    object: &ObjectDump,
    data: &str,
) -> Result<()> {
    restore_object_inner(connection, database, object, Some(data)).await
}

async fn restore_object_inner(
    connection: &PostgresConnection,
    database: &str,
    object: &ObjectDump,
    bulk: Option<&str>,
) -> Result<()> {
    let (schema, bare) = connection
        .resolve_object(database, &object.name)
        .await
        .unwrap_or_else(|_| ("public".to_string(), object.name.clone()));
    let qualified = qualify(&schema, &bare);
    let ddl = object.ddl.trim().trim_end_matches(';').trim().to_string();

    match object.kind {
        BackupObjectKind::Table => {
            if ddl.is_empty() {
                return Err(Error::Query(format!(
                    "no CREATE TABLE statement for {}",
                    object.name
                )));
            }
            connection
                .run_text(
                    Some(database),
                    &format!("DROP TABLE IF EXISTS {qualified} CASCADE"),
                )
                .await?;
            connection.run_text(Some(database), &ddl).await?;
            // Switch the table's triggers (including the foreign-key check triggers) off while
            // its rows load, so a table referenced later in the restore can still receive data.
            connection
                .run_text(
                    Some(database),
                    &format!("ALTER TABLE {qualified} DISABLE TRIGGER ALL"),
                )
                .await?;

            let sequences = identity_columns(connection, database, &schema, &bare).await?;
            let columns = object
                .fields
                .iter()
                .map(|field| quote_identifier(field))
                .collect::<Vec<_>>()
                .join(", ");
            // `COPY` cannot override a `GENERATED ALWAYS AS IDENTITY` column, so such tables keep
            // the `INSERT … OVERRIDING SYSTEM VALUE` path even when the archive holds bulk text.
            let bulk = match bulk {
                Some(data)
                    if !columns.is_empty()
                        && !data.trim().is_empty()
                        && !has_always_identity(connection, database, &schema, &bare).await? =>
                {
                    Some(data)
                }
                _ => None,
            };
            if let Some(data) = bulk {
                copy_rows(connection, database, &qualified, &columns, data).await?;
            } else if !object.fields.is_empty() && !object.rows.is_empty() {
                let overriding = if sequences.iter().any(|(_, identity)| *identity) {
                    " OVERRIDING SYSTEM VALUE"
                } else {
                    ""
                };
                let mut batch: Vec<&str> = Vec::new();
                let mut bytes = 0usize;
                for row in &object.rows {
                    if !batch.is_empty()
                        && (batch.len() >= RESTORE_INSERT_BATCH_ROWS
                            || bytes + row.len() + 2 > RESTORE_INSERT_BATCH_BYTES)
                    {
                        insert_batch(
                            connection, database, &qualified, &columns, overriding, &batch,
                        )
                        .await?;
                        batch.clear();
                        bytes = 0;
                    }
                    bytes += row.len() + 2;
                    batch.push(row);
                }
                if !batch.is_empty() {
                    insert_batch(
                        connection, database, &qualified, &columns, overriding, &batch,
                    )
                    .await?;
                }
            }

            connection
                .run_text(
                    Some(database),
                    &format!("ALTER TABLE {qualified} ENABLE TRIGGER ALL"),
                )
                .await?;

            for trigger in &object.trigger_ddl {
                let trigger = trigger.trim().trim_end_matches(';').trim();
                if !trigger.is_empty() {
                    connection.run_text(Some(database), trigger).await?;
                }
            }

            reset_sequences(connection, database, &qualified, &sequences).await?;
        }
        BackupObjectKind::View => {
            connection
                .run_text(
                    Some(database),
                    &format!("DROP VIEW IF EXISTS {qualified} CASCADE"),
                )
                .await?;
            if !ddl.is_empty() {
                connection.run_text(Some(database), &ddl).await?;
            }
        }
        BackupObjectKind::Function => {
            if !ddl.is_empty() {
                let keyword = if ddl.to_ascii_uppercase().contains(" PROCEDURE ") {
                    "PROCEDURE"
                } else {
                    "FUNCTION"
                };
                // The identity (including argument types) is embedded in `object.name`.
                let identity = routine_identity(&schema, &bare, &ddl);
                let _ = connection
                    .run_text(
                        Some(database),
                        &format!("DROP {keyword} IF EXISTS {identity}"),
                    )
                    .await;
                connection.run_text(Some(database), &ddl).await?;
            }
        }
        BackupObjectKind::Event => {}
        BackupObjectKind::Type => {
            // A type restored over a live one takes dependent columns with it, exactly as a table
            // restore does with `CASCADE`; a whole-database restore recreates those tables next.
            connection
                .run_text(
                    Some(database),
                    &format!("DROP TYPE IF EXISTS {qualified} CASCADE"),
                )
                .await?;
            if !ddl.is_empty() {
                connection.run_text(Some(database), &ddl).await?;
            }
        }
    }
    Ok(())
}

/// The `<schema>.<name>(args)` identity for dropping a routine. PostgreSQL routine names already
/// carry their argument list (`public.get_user(integer)`), so their brackets are kept as-is rather
/// than re-derived from the DDL (which would add them twice).
fn routine_drop_identity(schema: &str, bare: &str, ddl: &str) -> String {
    if let Some((base, args)) = bare.split_once('(') {
        return format!("{}({}", qualify(schema, base.trim_end()), args);
    }
    routine_identity(schema, bare, ddl)
}

/// A `schema.name(args)` identity derived from a routine's DDL, for a best-effort `DROP`.
fn routine_identity(schema: &str, name: &str, ddl: &str) -> String {
    if let Some(open) = ddl.find('(')
        && let Some(close) = ddl[open..].find(')')
    {
        let args = ddl[open + 1..open + close].trim();
        if !args.is_empty() {
            return format!("{}({args})", qualify(schema, name));
        }
    }
    qualify(schema, name)
}

async fn insert_batch(
    connection: &PostgresConnection,
    database: &str,
    qualified: &str,
    columns: &str,
    overriding: &str,
    rows: &[&str],
) -> Result<()> {
    let sql = format!(
        "INSERT INTO {qualified} ({columns}){overriding} VALUES {}",
        rows.join(", ")
    );
    connection.run_text(Some(database), &sql).await.map(|_| ())
}

/// Feed an archive's bulk text into a table through the server-side `COPY` channel.
async fn copy_rows(
    connection: &PostgresConnection,
    database: &str,
    qualified: &str,
    columns: &str,
    data: &str,
) -> Result<()> {
    /// Bytes per `COPY` packet: keeps the wire in step with the archive's own chunk size.
    const COPY_SEND_BYTES: usize = 4 * 1024 * 1024;

    let pool = connection.pool_for(database).await?;
    let mut pinned = pool.acquire().await.map_err(map_query_error)?;
    let mut copy_in = pinned
        .copy_in_raw(&format!("COPY {qualified} ({columns}) FROM STDIN"))
        .await
        .map_err(map_query_error)?;
    let mut payload = data.to_string();
    if !payload.ends_with('\n') {
        payload.push('\n');
    }
    for piece in payload.as_bytes().chunks(COPY_SEND_BYTES) {
        copy_in.send(piece).await.map_err(map_query_error)?;
    }
    copy_in.finish().await.map_err(map_query_error)?;
    Ok(())
}

/// Whether the table has a column declared `GENERATED ALWAYS AS IDENTITY`, which `COPY` cannot
/// write to.
async fn has_always_identity(
    connection: &PostgresConnection,
    database: &str,
    schema: &str,
    table: &str,
) -> Result<bool> {
    if !connection.catalog_features().identity {
        return Ok(false);
    }
    let pool = connection.pool_for(database).await?;
    let row = sqlx::query(
        "SELECT count(*) FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         WHERE n.nspname = $1 AND c.relname = $2 AND a.attidentity = 'a'",
    )
    .bind(schema)
    .bind(table)
    .fetch_one(&pool)
    .await
    .map_err(map_query_error)?;
    Ok(row.try_get::<i64, _>(0).unwrap_or(0) > 0)
}

/// The serial/identity columns of a table: `(column, is_identity)`.
async fn identity_columns(
    connection: &PostgresConnection,
    database: &str,
    schema: &str,
    table: &str,
) -> Result<Vec<(String, bool)>> {
    let pool = connection.pool_for(database).await?;
    // `attidentity` arrived in PostgreSQL 10; older servers only have serial defaults.
    let identity = if connection.catalog_features().identity {
        "a.attidentity <> ''"
    } else {
        "false"
    };
    let rows = sqlx::query(AssertSqlSafe(format!(
        "SELECT a.attname, {identity} AS is_identity, \
                pg_get_expr(d.adbin, d.adrelid) LIKE 'nextval(%' AS is_serial \
         FROM pg_attribute a \
         JOIN pg_class c ON c.oid = a.attrelid \
         JOIN pg_namespace n ON n.oid = c.relnamespace \
         LEFT JOIN pg_attrdef d ON d.adrelid = a.attrelid AND d.adnum = a.attnum \
         WHERE n.nspname = $1 AND c.relname = $2 \
           AND a.attnum > 0 AND NOT a.attisdropped"
    )))
    .bind(schema)
    .bind(table)
    .fetch_all(&pool)
    .await
    .map_err(map_query_error)?;
    Ok(rows
        .iter()
        .filter_map(|row| {
            let name: String = row.try_get(0).ok()?;
            let identity: bool = row.try_get(1).unwrap_or(false);
            let serial: bool = row.try_get(2).unwrap_or(false);
            (identity || serial).then_some((name, identity))
        })
        .collect())
}

/// Reset each sequence so subsequent inserts do not collide, tolerating empty tables.
async fn reset_sequences(
    connection: &PostgresConnection,
    database: &str,
    qualified: &str,
    sequences: &[(String, bool)],
) -> Result<()> {
    for (column, _identity) in sequences {
        let sequence = format!(
            "pg_get_serial_sequence({}, {})",
            crate::helpers::quote_literal(qualified),
            crate::helpers::quote_literal(column)
        );
        let sql = format!(
            "SELECT setval({sequence}, COALESCE(m, 1), m IS NOT NULL) \
             FROM (SELECT max({column}) AS m FROM {qualified}) sub",
            column = quote_identifier(column)
        );
        // A column with no owned sequence (or a non-numeric one) simply skips the reset.
        let _ = connection.run_text(Some(database), &sql).await;
    }
    Ok(())
}
