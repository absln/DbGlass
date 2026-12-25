use std::sync::Mutex;

use async_trait::async_trait;
use dbglass_core::{
    BackupObjectKind, CellValue, ColumnDef, ColumnInfo, Connection, DatabaseInfo, DatabaseOptions,
    DriverId, Error, ObjectDump, PageRequest, QueryResult, Result, RowInsert, RowUpdate, TableInfo,
    TablePage, TableSchema, TableStatus,
};
use duckdb::params_from_iter;

use crate::driver::map_duckdb_error;
use crate::helpers::{
    decode_cell, filter_clause, order_clause, quote_identifier, quote_literal, render_literal,
};

/// One DuckDB connection, serialized behind a mutex because `duckdb::Connection` is `Send` but
/// not `Sync`. `read_only` also covers a `.parquet` file opened as a view.
pub struct DuckDbConnection {
    pub(super) conn: Mutex<duckdb::Connection>,
    pub(super) read_only: bool,
}

impl DuckDbConnection {
    fn ensure_writable(&self) -> Result<()> {
        if self.read_only {
            return Err(Error::Query(
                "this DuckDB connection is read-only".to_string(),
            ));
        }
        Ok(())
    }

    async fn run(&self, sql: &str, binds: &[String]) -> Result<QueryResult> {
        let conn = self
            .conn
            .lock()
            .map_err(|error| Error::Query(error.to_string()))?;
        let mut stmt = conn.prepare(sql).map_err(map_duckdb_error)?;
        // `column_count`/`column_names` panic unless the statement has been executed, so execute
        // once up front (this also gives us the affected-row count for DDL/DML), then step the
        // result set through `query` only when the statement produced columns.
        let affected = stmt
            .execute(params_from_iter(binds.iter().map(String::as_str)))
            .map_err(map_duckdb_error)?;
        if stmt.column_count() > 0 {
            let mut rows = stmt
                .query(params_from_iter(binds.iter().map(String::as_str)))
                .map_err(map_duckdb_error)?;
            let (columns, count) = {
                let statement = rows.as_ref().expect("executed statement has a schema");
                let names = statement.column_names();
                let types = (0..names.len())
                    .map(|i| statement.column_type(i).to_string())
                    .collect::<Vec<_>>();
                let columns = names
                    .into_iter()
                    .zip(types)
                    .map(|(name, data_type)| ColumnInfo {
                        name,
                        data_type,
                        nullable: true,
                        primary_key: false,
                        auto_increment: false,
                        generated: false,
                        comment: String::new(),
                    })
                    .collect::<Vec<_>>();
                let count = columns.len();
                (columns, count)
            };
            let mut result_rows = Vec::new();
            while let Some(row) = rows.next().map_err(map_duckdb_error)? {
                let mut cells = Vec::with_capacity(count);
                for i in 0..count {
                    cells.push(decode_cell(row.get_ref(i).map_err(map_duckdb_error)?));
                }
                result_rows.push(cells);
            }
            Ok(QueryResult {
                statement: sql.to_string(),
                columns,
                rows: result_rows,
                rows_affected: 0,
                has_result_set: true,
                last_insert_id: None,
            })
        } else {
            Ok(QueryResult {
                statement: sql.to_string(),
                columns: Vec::new(),
                rows: Vec::new(),
                rows_affected: affected as u64,
                has_result_set: false,
                last_insert_id: None,
            })
        }
    }

    async fn scalar_string(&self, sql: &str) -> Result<Option<String>> {
        let result = self.run(sql, &[]).await?;
        Ok(result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|cell| match cell {
                CellValue::Text(text) => Some(text.clone()),
                CellValue::Null => None,
                other => Some(format!("{other:?}")),
            }))
    }

    async fn count_rows(&self, table: &str, filter: &[dbglass_core::FilterNode]) -> Result<u64> {
        let (where_clause, binds) = filter_clause(filter);
        let sql = format!(
            "SELECT COUNT(*) FROM {} {}",
            quote_identifier(table),
            where_clause
        );
        let result = self.run(&sql, &binds).await?;
        Ok(result
            .rows
            .first()
            .and_then(|row| row.first())
            .and_then(|cell| match cell {
                CellValue::Int(value) => Some(*value as u64),
                CellValue::Uint(value) => Some(*value),
                _ => None,
            })
            .unwrap_or(0))
    }
}

#[async_trait]
impl Connection for DuckDbConnection {
    fn driver_id(&self) -> DriverId {
        DriverId::new("duckdb")
    }

    fn split_statements(&self, sql: &str) -> Vec<String> {
        dbglass_core::split::split_statements(sql)
    }

    async fn list_databases(&self) -> Result<Vec<DatabaseInfo>> {
        // DuckDB attaches catalogs, but DbGlass's file-based model has one database per file.
        Ok(vec![DatabaseInfo {
            name: "main".to_string(),
        }])
    }

    async fn list_tables(&self, _database: &str) -> Result<Vec<TableInfo>> {
        let sql = "SELECT table_name, table_type FROM information_schema.tables \
                   WHERE table_catalog <> 'system' AND table_schema NOT IN ('information_schema', 'pg_catalog') \
                   ORDER BY table_name";
        let result = self.run(sql, &[]).await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let name = match row.first()? {
                    CellValue::Text(text) => text.clone(),
                    _ => return None,
                };
                let is_view = matches!(row.get(1), Some(CellValue::Text(text)) if text == "VIEW");
                Some(TableInfo {
                    name,
                    kind: if is_view {
                        dbglass_core::ObjectKind::View
                    } else {
                        dbglass_core::ObjectKind::Table
                    },
                    updatable: false,
                })
            })
            .collect())
    }

    async fn columns(&self, _database: &str, table: &str) -> Result<Vec<ColumnInfo>> {
        let sql = "SELECT column_name, data_type, is_nullable FROM information_schema.columns \
                   WHERE table_name = ? AND table_catalog <> 'system' \
                   ORDER BY ordinal_position";
        let result = self.run(sql, &[table.to_string()]).await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                let name = match row.first()? {
                    CellValue::Text(text) => text.clone(),
                    _ => return None,
                };
                let data_type = match row.get(1) {
                    Some(CellValue::Text(text)) => text.clone(),
                    _ => "TEXT".to_string(),
                };
                let nullable = matches!(row.get(2), Some(CellValue::Text(text)) if text == "YES");
                Some(ColumnInfo {
                    name,
                    data_type,
                    nullable,
                    primary_key: false,
                    auto_increment: false,
                    generated: false,
                    comment: String::new(),
                })
            })
            .collect())
    }

    async fn fetch_page(
        &self,
        _database: &str,
        table: &str,
        page: PageRequest,
    ) -> Result<TablePage> {
        let (where_clause, binds) = filter_clause(&page.filter);
        let order = order_clause(&page);
        let offset = page.page.saturating_sub(1).saturating_mul(page.page_size);
        let sql = format!(
            "SELECT * FROM {} {} {} LIMIT {} OFFSET {}",
            quote_identifier(table),
            where_clause,
            order,
            page.page_size,
            offset
        );
        let result = self.run(&sql, &binds).await?;
        let total_rows = if page.skip_total {
            None
        } else {
            Some(self.count_rows(table, &page.filter).await?)
        };
        Ok(TablePage {
            columns: result.columns,
            rows: result.rows,
            page: page.page,
            page_size: page.page_size,
            total_rows,
        })
    }

    async fn count_rows(
        &self,
        _database: &str,
        table: &str,
        _filter: &[dbglass_core::FilterNode],
    ) -> Result<Option<u64>> {
        Ok(Some(
            DuckDbConnection::count_rows(self, table, _filter).await?,
        ))
    }

    async fn update_rows(&self, _database: &str, table: &str, updates: &[RowUpdate]) -> Result<()> {
        self.ensure_writable()?;
        let conn = self
            .conn
            .lock()
            .map_err(|error| Error::Query(error.to_string()))?;
        for update in updates {
            if update.set.is_empty() || update.keys.is_empty() {
                continue;
            }
            let mut binds = Vec::new();
            let sets = update
                .set
                .iter()
                .map(|(column, value)| {
                    binds.push(value.clone().unwrap_or_default());
                    format!("{} = ?", quote_identifier(column))
                })
                .collect::<Vec<_>>()
                .join(", ");
            let keys = key_clause(&update.keys, &mut binds);
            let sql = format!(
                "UPDATE {} SET {} WHERE {}",
                quote_identifier(table),
                sets,
                keys
            );
            conn.execute(
                &sql,
                params_from_iter(binds.iter().map(|value| value.as_str())),
            )
            .map_err(map_duckdb_error)?;
        }
        Ok(())
    }

    async fn insert_rows(&self, _database: &str, table: &str, rows: &[RowInsert]) -> Result<()> {
        self.ensure_writable()?;
        let conn = self
            .conn
            .lock()
            .map_err(|error| Error::Query(error.to_string()))?;
        for row in rows {
            if row.values.is_empty() {
                conn.execute(
                    &format!("INSERT INTO {} DEFAULT VALUES", quote_identifier(table)),
                    [],
                )
                .map_err(map_duckdb_error)?;
                continue;
            }
            let columns = row
                .values
                .iter()
                .map(|(column, _)| quote_identifier(column))
                .collect::<Vec<_>>()
                .join(", ");
            let placeholders = vec!["?"; row.values.len()].join(", ");
            let sql = format!(
                "INSERT INTO {} ({}) VALUES ({})",
                quote_identifier(table),
                columns,
                placeholders
            );
            let binds = row
                .values
                .iter()
                .map(|(_, value)| value.clone().unwrap_or_default())
                .collect::<Vec<_>>();
            conn.execute(
                &sql,
                params_from_iter(binds.iter().map(|value| value.as_str())),
            )
            .map_err(map_duckdb_error)?;
        }
        Ok(())
    }

    async fn delete_rows(
        &self,
        _database: &str,
        table: &str,
        keys: &[Vec<(String, Option<String>)>],
    ) -> Result<()> {
        self.ensure_writable()?;
        let conn = self
            .conn
            .lock()
            .map_err(|error| Error::Query(error.to_string()))?;
        for row_keys in keys {
            if row_keys.is_empty() {
                continue;
            }
            let mut binds = Vec::new();
            let clause = key_clause(row_keys, &mut binds);
            let sql = format!("DELETE FROM {} WHERE {}", quote_identifier(table), clause);
            conn.execute(
                &sql,
                params_from_iter(binds.iter().map(|value| value.as_str())),
            )
            .map_err(map_duckdb_error)?;
        }
        Ok(())
    }

    async fn execute_query(&self, _database: Option<&str>, sql: &str) -> Result<QueryResult> {
        self.run(sql, &[]).await
    }

    async fn create_database(&self, _name: &str, _options: &DatabaseOptions) -> Result<()> {
        Err(Error::Query(
            "DuckDB is file-based; create a new connection to open another .duckdb file"
                .to_string(),
        ))
    }

    fn create_database_sql(&self, _name: &str, _options: &DatabaseOptions) -> String {
        String::new()
    }

    async fn drop_database(&self, _name: &str) -> Result<()> {
        Err(Error::Query("DuckDB has no DROP DATABASE".to_string()))
    }

    async fn drop_table(&self, _database: &str, table: &str) -> Result<()> {
        self.ensure_writable()?;
        self.run(&format!("DROP TABLE {}", quote_identifier(table)), &[])
            .await?;
        Ok(())
    }

    async fn empty_table(&self, _database: &str, table: &str) -> Result<()> {
        self.ensure_writable()?;
        self.run(&format!("DELETE FROM {}", quote_identifier(table)), &[])
            .await?;
        Ok(())
    }

    async fn truncate_table(&self, _database: &str, table: &str) -> Result<()> {
        self.ensure_writable()?;
        self.run(&format!("DELETE FROM {}", quote_identifier(table)), &[])
            .await?;
        Ok(())
    }

    async fn rename_table(&self, _database: &str, table: &str, new_name: &str) -> Result<()> {
        self.ensure_writable()?;
        self.run(
            &format!(
                "ALTER TABLE {} RENAME TO {}",
                quote_identifier(table),
                quote_identifier(new_name)
            ),
            &[],
        )
        .await?;
        Ok(())
    }

    async fn database_options(&self, _name: &str) -> Result<DatabaseOptions> {
        Ok(DatabaseOptions::default())
    }

    async fn server_version(&self) -> Result<String> {
        Ok(self
            .scalar_string("SELECT version()")
            .await?
            .unwrap_or_else(|| "DuckDB".to_string()))
    }

    async fn session_count(&self) -> Result<u64> {
        Ok(1)
    }

    async fn table_status(&self, _database: &str, table: &str) -> Result<TableStatus> {
        Ok(TableStatus {
            rows: Some(DuckDbConnection::count_rows(self, table, &[]).await?),
            ..TableStatus::default()
        })
    }

    async fn object_ddl(
        &self,
        _database: &str,
        name: &str,
        is_view: bool,
    ) -> Result<Option<String>> {
        let sql = if is_view {
            format!("SHOW CREATE VIEW {}", quote_identifier(name))
        } else {
            format!("SHOW CREATE TABLE {}", quote_identifier(name))
        };
        let result = self.run(&sql, &[]).await?;
        Ok(result
            .rows
            .into_iter()
            .filter_map(|row| {
                row.get(1)
                    .or_else(|| row.last())
                    .and_then(|cell| match cell {
                        CellValue::Text(text) => Some(text.clone()),
                        _ => None,
                    })
            })
            .next())
    }

    async fn character_sets(&self) -> Result<Vec<String>> {
        Ok(vec!["UTF8".to_string()])
    }

    async fn collations(&self) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn alter_database_options(
        &self,
        _name: &str,
        _original: &DatabaseOptions,
        _modified: &DatabaseOptions,
    ) -> Result<()> {
        Err(Error::Query("DuckDB has no database options".to_string()))
    }

    fn alter_database_sql(
        &self,
        _name: &str,
        _original: &DatabaseOptions,
        _modified: &DatabaseOptions,
    ) -> String {
        String::new()
    }

    fn column_types(&self) -> Vec<&'static str> {
        vec![
            "BOOLEAN",
            "TINYINT",
            "SMALLINT",
            "INTEGER",
            "BIGINT",
            "HUGEINT",
            "UTINYINT",
            "USMALLINT",
            "UINTEGER",
            "UBIGINT",
            "FLOAT",
            "DOUBLE",
            "DECIMAL",
            "VARCHAR",
            "BLOB",
            "DATE",
            "TIME",
            "TIMESTAMP",
            "TIMESTAMPTZ",
            "INTERVAL",
            "UUID",
            "JSON",
            "LIST",
            "STRUCT",
            "MAP",
        ]
    }

    async fn list_routines(&self, _database: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn list_events(&self, _database: &str) -> Result<Vec<String>> {
        Ok(Vec::new())
    }

    async fn backup_object_metadata(
        &self,
        _database: &str,
        _kind: BackupObjectKind,
        name: &str,
    ) -> Result<ObjectDump> {
        // DuckDB's backup path is intentionally not wired into `.dbbak`; return an empty dump so
        // any caller asking for metadata gets a harmless object rather than a failure.
        Ok(ObjectDump {
            name: name.to_string(),
            kind: BackupObjectKind::Table,
            ddl: String::new(),
            drop_ddl: String::new(),
            references: Vec::new(),
            fields: Vec::new(),
            trigger_ddl: Vec::new(),
            rows: Vec::new(),
        })
    }

    async fn stream_table_rows(
        &self,
        _database: &str,
        table: &str,
        on_row: &mut (dyn for<'a> FnMut(&'a str) -> Result<()> + Send),
    ) -> Result<u64> {
        let sql = format!("SELECT * FROM {}", quote_identifier(table));
        let result = self.run(&sql, &[]).await?;
        let mut count = 0u64;
        for row in result.rows {
            let tuple = format!(
                "({})",
                row.iter()
                    .map(render_literal)
                    .collect::<Vec<_>>()
                    .join(", ")
            );
            on_row(&tuple)?;
            count += 1;
        }
        Ok(count)
    }

    async fn restore_object(&self, _database: &str, object: &ObjectDump) -> Result<()> {
        if !object.ddl.trim().is_empty() {
            self.run(&object.ddl, &[]).await?;
        }
        Ok(())
    }

    fn storage_engines(&self) -> Vec<&'static str> {
        Vec::new()
    }

    async fn table_schema(&self, _database: &str, table: &str) -> Result<TableSchema> {
        let columns = self.columns(_database, table).await?;
        Ok(TableSchema {
            columns: columns
                .into_iter()
                .map(|col| ColumnDef {
                    name: col.name,
                    data_type: col.data_type,
                    nullable: col.nullable,
                    ..ColumnDef::default()
                })
                .collect(),
            ..TableSchema::default()
        })
    }

    fn table_schema_sql(
        &self,
        _database: &str,
        table: &str,
        original: Option<&TableSchema>,
        modified: &TableSchema,
    ) -> String {
        if original.is_some() {
            // Altering column types is not modeled for the first DuckDB release.
            return String::new();
        }
        let columns = modified
            .columns
            .iter()
            .map(|col| {
                let mut text = format!("{} {}", quote_identifier(&col.name), col.data_type);
                if !col.nullable {
                    text.push_str(" NOT NULL");
                }
                if col.primary_key {
                    text.push_str(" PRIMARY KEY");
                }
                if !col.default.trim().is_empty() {
                    text.push_str(" DEFAULT ");
                    text.push_str(&col.default);
                }
                if !col.generated.trim().is_empty() {
                    text.push_str(" GENERATED ALWAYS AS (");
                    text.push_str(&col.generated);
                    text.push(')');
                }
                text
            })
            .collect::<Vec<_>>()
            .join(",\n  ");
        format!("CREATE TABLE {} (\n  {columns}\n)", quote_identifier(table))
    }

    async fn close(&self) -> Result<()> {
        Ok(())
    }
}

/// Build a `WHERE` clause for one row's key columns, binding `NULL` values as `IS NULL`.
fn key_clause(keys: &[(String, Option<String>)], binds: &mut Vec<String>) -> String {
    keys.iter()
        .map(|(column, value)| {
            let quoted = quote_identifier(column);
            match value {
                Some(value) => {
                    binds.push(value.clone());
                    format!("{quoted} = ?")
                }
                None => format!("{quoted} IS NULL"),
            }
        })
        .collect::<Vec<_>>()
        .join(" AND ")
}

/// Escape a path into a SQL string literal usable with `read_parquet`.
pub(super) fn parquet_view_sql(stem: &str, path: &str) -> String {
    format!(
        "CREATE VIEW {} AS SELECT * FROM read_parquet({})",
        quote_identifier(stem),
        quote_literal(path)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn opens_parquet_as_a_read_only_view() {
        // A Parquet file created through DuckDB itself, then opened via the same read_parquet path
        // the driver uses for dropped files.
        let dir = std::env::temp_dir().join(format!("dbglass-duckdb-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let parquet = dir.join("sample.parquet");
        let conn = duckdb::Connection::open_in_memory().unwrap();
        let path = parquet.to_string_lossy().replace('\'', "''");
        conn.execute_batch(&format!(
            "COPY (SELECT 1 AS id, 'alpha' AS name UNION ALL SELECT 2, 'beta') TO '{path}' (FORMAT PARQUET)"
        ))
        .unwrap();
        drop(conn);

        let conn = duckdb::Connection::open_in_memory().unwrap();
        conn.execute_batch(&parquet_view_sql("sample", &parquet.to_string_lossy()))
            .unwrap();
        let db = DuckDbConnection {
            conn: Mutex::new(conn),
            read_only: true,
        };
        let tables = db.list_tables("main").await.unwrap();
        assert_eq!(tables.len(), 1);
        assert_eq!(tables[0].name, "sample");
        let page = db
            .fetch_page("main", "sample", PageRequest::new(1, 10))
            .await
            .unwrap();
        assert_eq!(page.total_rows, Some(2));
        assert_eq!(page.rows.len(), 2);
        assert_eq!(page.columns[0].name, "id");
        assert!(db.ensure_writable().is_err());
        std::fs::remove_dir_all(&dir).ok();
    }
}
