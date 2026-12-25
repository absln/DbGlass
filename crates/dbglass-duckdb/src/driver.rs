use std::sync::Mutex;

use async_trait::async_trait;
use dbglass_core::{
    AdvancedFields, AutoIncrementRule, Connection, ConnectionConfig, ConnectionFieldChoice,
    ConnectionFieldKind, ConnectionFieldPlacement, ConnectionFieldSpec, ConnectionFormSpec,
    ConnectionHomePage, ConnectionPage, DatabaseEditorSpec, DefaultSuggestion,
    DesignerColumnOption, DesignerFieldColumn, DesignerIndexColumn, DesignerIndexKind, DesignerTab,
    Driver, DriverCapabilities, DriverDescriptor, DriverDialect, DriverIconStyle, DriverId, Error,
    Result, TableDesignerSpec,
};
use duckdb::{AccessMode, Config};

use crate::connection::DuckDbConnection;

/// Whether a file-based profile opens a persistent `.duckdb` database or a `.parquet` file as a
/// read-only view. Auto-detected from the extension when the option is unset.
pub(super) const OPTION_MODE: &str = "duckdb.mode";
pub(super) const MODE_DATABASE: &str = "database";
pub(super) const MODE_PARQUET: &str = "parquet";

/// The DuckDB driver. Like SQLite, a connection is one local file — either a persistent DuckDB
/// database or a Parquet file exposed as a single read-only view.
#[derive(Debug, Default)]
pub struct DuckDbDriver;

impl DuckDbDriver {
    pub fn new() -> Self {
        Self
    }
}

#[async_trait]
impl Driver for DuckDbDriver {
    fn id(&self) -> DriverId {
        DriverId::new("duckdb")
    }

    fn display_name(&self) -> String {
        "DuckDB".to_string()
    }

    fn default_port(&self) -> u16 {
        0
    }

    fn is_file_based(&self) -> bool {
        true
    }

    fn supports_database_management(&self) -> bool {
        false
    }

    fn supports_users(&self) -> bool {
        false
    }

    fn supports_routines(&self) -> bool {
        false
    }

    fn database_editor(&self) -> DatabaseEditorSpec {
        DatabaseEditorSpec::default()
    }

    fn descriptor(&self) -> DriverDescriptor {
        DriverDescriptor {
            table_designer: TableDesignerSpec {
                tabs: vec![DesignerTab::Fields, DesignerTab::Indexes, DesignerTab::Sql],
                column_options: vec![DesignerColumnOption::Default],
                field_columns: vec![
                    DesignerFieldColumn::NotNull,
                    DesignerFieldColumn::Generated,
                    DesignerFieldColumn::Key,
                ],
                option_fields: Vec::new(),
                default_suggestions: vec![
                    DefaultSuggestion::for_types(
                        "CURRENT_TIMESTAMP",
                        &["timestamp", "timestamptz", "date", "text", "varchar"],
                    ),
                    DefaultSuggestion::for_types("CURRENT_DATE", &["date", "text", "varchar"]),
                    DefaultSuggestion::every("NULL"),
                ],
                on_update: None,
                length_default: None,
                auto_increment: AutoIncrementRule {
                    types: Vec::new(),
                    ..AutoIncrementRule::default()
                },
                index_columns: vec![DesignerIndexColumn::Sort],
                index_kinds: vec![
                    DesignerIndexKind {
                        label: "NORMAL",
                        unique: false,
                        types: None,
                    },
                    DesignerIndexKind {
                        label: "UNIQUE",
                        unique: true,
                        types: None,
                    },
                ],
                index_comment: false,
                trigger_definition: Default::default(),
            },
            id: DriverId::new("duckdb"),
            display_name: "DuckDB".to_string(),
            default_port: 0,
            is_file_based: true,
            icon: "icons/duckdb.svg",
            icon_style: DriverIconStyle::Brand(0xFFC000),
            capabilities: DriverCapabilities::none(),
            database_editor: DatabaseEditorSpec::default(),
            connection_form: ConnectionFormSpec {
                home: ConnectionHomePage::File,
                tabs: vec![ConnectionPage::Advanced],
                optional_fields: Vec::new(),
                labels: Vec::new(),
                options: vec![ConnectionFieldSpec {
                    key: OPTION_MODE,
                    label_key: "form.duckdb.mode",
                    hint_key: None,
                    kind: ConnectionFieldKind::Select(vec![
                        ConnectionFieldChoice {
                            value: MODE_DATABASE,
                            label_key: "form.duckdb.mode_database",
                        },
                        ConnectionFieldChoice {
                            value: MODE_PARQUET,
                            label_key: "form.duckdb.mode_parquet",
                        },
                    ]),
                    page: ConnectionPage::General,
                    visible_when: None,
                    placement: ConnectionFieldPlacement::Trailing,
                    required: false,
                }],
                advanced: AdvancedFields {
                    connect_timeout: true,
                    read_only: true,
                    init_sql: true,
                    ..AdvancedFields::NONE
                },
            },
            order: 45,
        }
    }

    fn dialect(&self) -> DriverDialect {
        DriverDialect::DuckDb
    }

    fn supports_table_designer(&self, profile: &dbglass_core::ConnectionProfile) -> bool {
        mode_for(profile.database.as_deref(), &profile.options) == MODE_DATABASE
    }

    fn supports_backup(&self, profile: &dbglass_core::ConnectionProfile) -> bool {
        mode_for(profile.database.as_deref(), &profile.options) == MODE_DATABASE
    }

    async fn connect(&self, config: &ConnectionConfig) -> Result<Box<dyn Connection>> {
        let path = config
            .database
            .clone()
            .filter(|path| !path.trim().is_empty())
            .or_else(|| (!config.host.trim().is_empty()).then(|| config.host.trim().to_string()))
            .ok_or_else(|| Error::Connection("a DuckDB or Parquet file is required".to_string()))?;
        let mode = mode_for(Some(&path), &config.options);

        let raw = if mode == MODE_PARQUET {
            let conn = duckdb::Connection::open_in_memory().map_err(map_duckdb_error)?;
            let stem = std::path::Path::new(&path)
                .file_stem()
                .and_then(|stem| stem.to_str())
                .unwrap_or("parquet_data");
            let view = crate::connection::parquet_view_sql(stem, &path);
            conn.execute_batch(&view).map_err(map_duckdb_error)?;
            conn
        } else {
            let config = if config.settings.read_only {
                Config::default()
                    .access_mode(AccessMode::ReadOnly)
                    .map_err(map_duckdb_error)?
            } else {
                Config::default()
            };
            duckdb::Connection::open_with_flags(&path, config).map_err(map_duckdb_error)?
        };

        if !config.settings.init_sql.trim().is_empty() {
            for statement in dbglass_core::split::split_statements(&config.settings.init_sql) {
                raw.execute_batch(&statement).map_err(map_duckdb_error)?;
            }
        }

        Ok(Box::new(DuckDbConnection {
            conn: Mutex::new(raw),
            read_only: config.settings.read_only || mode == MODE_PARQUET,
        }))
    }
}

/// Resolve the file role from an explicit engine option or the file extension.
pub(super) fn mode_for(
    path: Option<&str>,
    options: &std::collections::BTreeMap<String, String>,
) -> &'static str {
    if let Some(mode) = options.get(OPTION_MODE).map(String::as_str) {
        return if mode == MODE_PARQUET {
            MODE_PARQUET
        } else {
            MODE_DATABASE
        };
    }
    if path
        .and_then(|path| std::path::Path::new(path).extension())
        .and_then(|ext| ext.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("parquet"))
    {
        MODE_PARQUET
    } else {
        MODE_DATABASE
    }
}

pub(super) fn map_duckdb_error(error: duckdb::Error) -> Error {
    Error::Query(error.to_string())
}
