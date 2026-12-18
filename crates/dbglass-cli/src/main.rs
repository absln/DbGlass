//! `dbg` (in `crates/dbglass-cli`) — the headless half of DbGlass's backup feature.
//!
//! It speaks the same `.dbbak` container as the GUI (same magic, same chunks, same SHA-1
//! checksums, same object ordering), because both go through `dbglass-backup` and the drivers'
//! `Connection` trait. A file written here restores in the GUI and the other way round.
//!
//! Arguments are parsed by hand: the offline lock file cannot resolve clap's derive macros, and
//! the surface is small enough that a real parser would only add weight.
//!
//! Exit codes are stable so scripts can branch on them: `0` success, `1` bad arguments, `2`
//! could not connect, `3` the backup or restore failed, `4` the archive is damaged.

use std::collections::BTreeMap;
use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use dbglass_backup::{BackupReader, BackupWriter};
use dbglass_core::{
    BackupObjectKind, Connection, ConnectionConfig, Driver, ObjectKind, TableDataFormat,
};

const EXIT_OK: u8 = 0;
const EXIT_USAGE: u8 = 1;
const EXIT_CONNECT: u8 = 2;
const EXIT_FAILED: u8 = 3;
const EXIT_INTEGRITY: u8 = 4;

const USAGE: &str = "\
dbg — back up and restore databases through DbGlass's .dbbak container

Usage:
  dbg backup --driver ID --database NAME (--host HOST | --host FILE) [options] --out FILE
  dbg restore FILE --driver ID --database NAME [--host HOST] [options]
  dbg inspect FILE [--json]
  dbg verify FILE

Connection options (backup/restore):
  --driver ID           postgresql, mysql, mariadb, sqlite, sqlserver, oracle
  --host HOST           server host; for sqlite, the database file
  --port PORT           defaults to the driver's default port
  --user NAME           login name
  --password VALUE      password on the command line (visible in the process list)
  --password-stdin      read the password from standard input instead
  --database NAME       database to read from (backup) or write into (restore)
  --param KEY=VALUE     extra driver option, repeatable (for example sslmode=require)

Backup options:
  --out FILE            the .dbbak file to write; the extension is appended when missing
  --objects LIST        types,tables,views,functions,events (default: all)
  --tables LIST         only these objects, by exact name
  --schema-only         write the DDL but no table rows
  --comment TEXT        stored in the archive's manifest

Restore options:
  --objects LIST        which kinds to restore (default: everything in the archive)
  --tables LIST         only these objects, by exact name
  --allow-cross-dialect keep going when the archive came from another engine

Examples:
  dbg backup --driver postgresql --host 127.0.0.1 --user postgres \\
      --password-stdin --database litellm --out litellm.dbbak
  dbg restore litellm.dbbak --driver postgresql --host 127.0.0.1 \\
      --user postgres --password-stdin --database litellm_copy
  dbg inspect litellm.dbbak
  dbg verify litellm.dbbak

Exit codes: 0 ok, 1 bad arguments, 2 connect failed, 3 backup/restore failed, 4 damaged archive.";

/// A failure carrying the exit code it should produce.
struct Failure {
    code: u8,
    message: String,
}

impl Failure {
    fn new(code: u8, message: impl std::fmt::Display) -> Self {
        Self {
            code,
            message: message.to_string(),
        }
    }
}

type Outcome<T> = std::result::Result<T, Failure>;

/// Everything the command line can carry, for every subcommand.
#[derive(Default)]
struct Opts {
    // positionals
    file: Option<PathBuf>,
    // connection
    driver: Option<String>,
    host: Option<String>,
    port: Option<u16>,
    user: Option<String>,
    password: Option<String>,
    password_stdin: bool,
    database: Option<String>,
    params: Vec<String>,
    // backup / restore
    out: Option<PathBuf>,
    objects: Vec<BackupObjectKind>,
    objects_given: bool,
    tables: Vec<String>,
    schema_only: bool,
    comment: String,
    allow_cross_dialect: bool,
    // inspect
    json: bool,
}

fn kind_from_name(name: &str) -> Outcome<BackupObjectKind> {
    match name.trim().to_ascii_lowercase().as_str() {
        "tables" | "table" => Ok(BackupObjectKind::Table),
        "views" | "view" => Ok(BackupObjectKind::View),
        "functions" | "function" | "routines" | "routine" => Ok(BackupObjectKind::Function),
        "events" | "event" => Ok(BackupObjectKind::Event),
        "types" | "type" => Ok(BackupObjectKind::Type),
        other => Err(Failure::new(
            EXIT_USAGE,
            format!("unknown object kind '{other}' (types, tables, views, functions, events)"),
        )),
    }
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(|part| part.trim().to_string())
        .filter(|part| !part.is_empty())
        .collect()
}

fn parse(args: &[String]) -> Outcome<Opts> {
    let mut opts = Opts::default();
    let mut rest = args.iter();
    while let Some(arg) = rest.next() {
        let mut value = || -> Outcome<String> {
            rest.next()
                .cloned()
                .ok_or_else(|| Failure::new(EXIT_USAGE, format!("{arg} expects a value")))
        };
        match arg.as_str() {
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(EXIT_OK as i32);
            }
            "-V" | "--version" => {
                println!("dbg {}", env!("CARGO_PKG_VERSION"));
                std::process::exit(EXIT_OK as i32);
            }
            "--driver" => opts.driver = Some(value()?),
            "--host" => opts.host = Some(value()?),
            "--port" => {
                let raw = value()?;
                opts.port = Some(raw.parse().map_err(|_| {
                    Failure::new(EXIT_USAGE, format!("--port expects a number, got '{raw}'"))
                })?);
            }
            "--user" => opts.user = Some(value()?),
            "--password" => opts.password = Some(value()?),
            "--password-stdin" => opts.password_stdin = true,
            "--database" => opts.database = Some(value()?),
            "--param" => opts.params.push(value()?),
            "--out" | "-o" => opts.out = Some(PathBuf::from(value()?)),
            "--objects" => {
                opts.objects_given = true;
                for name in split_list(&value()?) {
                    opts.objects.push(kind_from_name(&name)?);
                }
            }
            "--tables" => opts.tables.extend(split_list(&value()?)),
            "--schema-only" => opts.schema_only = true,
            "--comment" => opts.comment = value()?,
            "--allow-cross-dialect" => opts.allow_cross_dialect = true,
            "--json" => opts.json = true,
            other if other.starts_with('-') => {
                return Err(Failure::new(
                    EXIT_USAGE,
                    format!("unknown option '{other}' (see --help)"),
                ));
            }
            _ => {
                if opts.file.is_some() {
                    return Err(Failure::new(
                        EXIT_USAGE,
                        format!("unexpected extra argument '{arg}'"),
                    ));
                }
                opts.file = Some(PathBuf::from(arg));
            }
        }
    }
    if opts.password.is_some() && opts.password_stdin {
        return Err(Failure::new(
            EXIT_USAGE,
            "--password and --password-stdin cannot be combined",
        ));
    }
    Ok(opts)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    // `--help` / `--version` before a subcommand still mean this tool, not an unknown command.
    match args.first().map(String::as_str) {
        None => {
            println!("{USAGE}");
            return ExitCode::from(EXIT_USAGE);
        }
        Some("-h" | "--help") => {
            println!("{USAGE}");
            return ExitCode::from(EXIT_OK);
        }
        Some("-V" | "--version") => {
            println!("dbg {}", env!("CARGO_PKG_VERSION"));
            return ExitCode::from(EXIT_OK);
        }
        Some(_) => {}
    }
    let command = args[0].clone();
    let rest = &args[1..];
    let opts = match parse(rest) {
        Ok(opts) => opts,
        Err(failure) => {
            eprintln!("dbg: {}", failure.message);
            return ExitCode::from(failure.code);
        }
    };
    let runtime = match tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime,
        Err(error) => {
            eprintln!("dbg: cannot start the async runtime: {error}");
            return ExitCode::from(EXIT_FAILED);
        }
    };
    let result = runtime.block_on(async {
        match command.as_str() {
            "backup" => backup(opts).await,
            "restore" => restore(opts).await,
            "inspect" => inspect(opts),
            "verify" => verify(opts),
            other => Err(Failure::new(
                EXIT_USAGE,
                format!("unknown command '{other}' (backup, restore, inspect, verify)"),
            )),
        }
    });
    match result {
        Ok(()) => ExitCode::from(EXIT_OK),
        Err(failure) => {
            eprintln!("dbg: {}", failure.message);
            ExitCode::from(failure.code)
        }
    }
}

// ---------------------------------------------------------------------------------------------
// Connecting
// ---------------------------------------------------------------------------------------------

/// Every driver this build can talk to. Only engines that implement the backup methods are here;
/// MongoDB, Redis and ClickHouse refuse backups in the GUI and have no business in this tool.
fn drivers() -> Vec<Arc<dyn Driver>> {
    vec![
        Arc::new(dbglass_postgresql::PostgresDriver::new()),
        Arc::new(dbglass_mysql::MysqlDriver::new()),
        Arc::new(dbglass_mysql::MariaDbDriver::new()),
        Arc::new(dbglass_sqlite::SqliteDriver::new()),
        Arc::new(dbglass_sqlserver::SqlServerDriver::new()),
        Arc::new(dbglass_oracle::OracleDriver::new()),
    ]
}

fn driver_ids() -> String {
    let mut ids: Vec<String> = drivers()
        .iter()
        .map(|driver| driver.id().as_str().to_string())
        .collect();
    ids.sort();
    ids.join(", ")
}

fn find_driver(id: Option<&str>) -> Outcome<Arc<dyn Driver>> {
    let id = id.ok_or_else(|| Failure::new(EXIT_USAGE, "--driver is required"))?;
    drivers()
        .into_iter()
        .find(|driver| driver.id().as_str() == id)
        .ok_or_else(|| {
            Failure::new(
                EXIT_USAGE,
                format!("unknown driver '{id}' (available: {})", driver_ids()),
            )
        })
}

fn read_password(opts: &Opts) -> Outcome<Option<String>> {
    if let Some(password) = &opts.password {
        return Ok(Some(password.clone()));
    }
    if opts.password_stdin {
        let mut buffer = String::new();
        std::io::stdin()
            .read_to_string(&mut buffer)
            .map_err(|error| Failure::new(EXIT_USAGE, format!("cannot read stdin: {error}")))?;
        // One line, Windows or POSIX endings, and nothing else.
        let password = buffer.lines().next().unwrap_or_default().to_string();
        return Ok(Some(password));
    }
    Ok(None)
}

fn parse_params(opts: &Opts) -> Outcome<BTreeMap<String, String>> {
    let mut options = BTreeMap::new();
    for param in &opts.params {
        let (key, value) = param.split_once('=').ok_or_else(|| {
            Failure::new(
                EXIT_USAGE,
                format!("--param expects KEY=VALUE, got '{param}'"),
            )
        })?;
        options.insert(key.trim().to_string(), value.to_string());
    }
    Ok(options)
}

fn require_database(opts: &Opts) -> Outcome<String> {
    opts.database
        .clone()
        .filter(|name| !name.is_empty())
        .ok_or_else(|| Failure::new(EXIT_USAGE, "--database is required"))
}

/// Open the connection, mapping failures to the connect exit code.
async fn connect(opts: &Opts) -> Outcome<Arc<dyn Connection>> {
    let driver = find_driver(opts.driver.as_deref())?;
    let database = require_database(opts)?;
    // sqlite keeps its database in a file: `--host` is the path, the port is meaningless.
    let host = opts.host.clone().unwrap_or_default();
    if host.is_empty() && opts.driver.as_deref() != Some("sqlite") {
        return Err(Failure::new(EXIT_USAGE, "--host is required"));
    }
    let config = ConnectionConfig {
        driver: driver.id(),
        host,
        port: opts.port.unwrap_or_else(|| driver.default_port()),
        username: opts.user.clone().unwrap_or_default(),
        password: read_password(opts)?,
        database: Some(database),
        options: parse_params(opts)?,
        settings: Default::default(),
    };
    let connection = driver
        .connect(&config)
        .await
        .map_err(|error| Failure::new(EXIT_CONNECT, format!("cannot connect: {error}")))?;
    Ok(Arc::from(connection))
}

// ---------------------------------------------------------------------------------------------
// backup
// ---------------------------------------------------------------------------------------------

/// The kinds to act on: the requested ones, or every kind when none were named.
fn selected_kinds(opts: &Opts) -> Vec<BackupObjectKind> {
    if opts.objects_given {
        opts.objects.clone()
    } else {
        BackupObjectKind::ALL.to_vec()
    }
}

/// Every object of the database, filtered by kind and by the optional name list.
async fn list_objects(
    connection: &Arc<dyn Connection>,
    database: &str,
    kinds: &[BackupObjectKind],
    names: &[String],
) -> Outcome<Vec<(BackupObjectKind, String)>> {
    let wants = |kind: BackupObjectKind| kinds.contains(&kind);
    let keep = |name: &str| names.is_empty() || names.iter().any(|wanted| wanted == name);
    let mut objects = Vec::new();
    if wants(BackupObjectKind::Table) || wants(BackupObjectKind::View) {
        let tables = connection
            .list_tables(database)
            .await
            .map_err(|error| Failure::new(EXIT_FAILED, format!("cannot list tables: {error}")))?;
        for table in tables {
            let kind = if matches!(table.kind, ObjectKind::View) {
                BackupObjectKind::View
            } else {
                BackupObjectKind::Table
            };
            if wants(kind) && keep(&table.name) {
                objects.push((kind, table.name));
            }
        }
    }
    if wants(BackupObjectKind::Function) {
        let routines = connection
            .list_routines(database)
            .await
            .map_err(|error| Failure::new(EXIT_FAILED, format!("cannot list routines: {error}")))?;
        objects.extend(
            routines
                .into_iter()
                .filter(|name| keep(name))
                .map(|name| (BackupObjectKind::Function, name)),
        );
    }
    if wants(BackupObjectKind::Event) {
        let events = connection
            .list_events(database)
            .await
            .map_err(|error| Failure::new(EXIT_FAILED, format!("cannot list events: {error}")))?;
        objects.extend(
            events
                .into_iter()
                .filter(|name| keep(name))
                .map(|name| (BackupObjectKind::Event, name)),
        );
    }
    if wants(BackupObjectKind::Type) {
        let types = connection
            .list_types(database)
            .await
            .map_err(|error| Failure::new(EXIT_FAILED, format!("cannot list types: {error}")))?;
        objects.extend(
            types
                .into_iter()
                .filter(|name| keep(name))
                .map(|name| (BackupObjectKind::Type, name)),
        );
    }
    Ok(objects)
}

fn with_extension(path: &Path) -> PathBuf {
    if path
        .extension()
        .is_some_and(|ext| ext == dbglass_backup::FILE_EXTENSION)
    {
        path.to_path_buf()
    } else {
        let mut name = path.as_os_str().to_os_string();
        name.push(".");
        name.push(dbglass_backup::FILE_EXTENSION);
        PathBuf::from(name)
    }
}

async fn backup(opts: Opts) -> Outcome<()> {
    let database = require_database(&opts)?;
    let out = opts
        .out
        .clone()
        .ok_or_else(|| Failure::new(EXIT_USAGE, "--out is required"))?;
    let driver = find_driver(opts.driver.as_deref())?;
    let dialect = driver.dialect();
    let connection = connect(&opts).await?;
    let kinds = selected_kinds(&opts);
    let objects = list_objects(&connection, &database, &kinds, &opts.tables).await?;
    if objects.is_empty() {
        return Err(Failure::new(
            EXIT_FAILED,
            "nothing to back up: no object matched the selection",
        ));
    }
    let path = with_extension(&out);
    if let Some(parent) = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty())
    {
        std::fs::create_dir_all(parent).map_err(|error| {
            Failure::new(
                EXIT_FAILED,
                format!("cannot create {}: {error}", parent.display()),
            )
        })?;
    }
    let mut writer =
        BackupWriter::create(&path, &database, dialect, &opts.comment).map_err(|error| {
            Failure::new(EXIT_FAILED, format!("cannot create the archive: {error}"))
        })?;

    println!(
        "backing up {database} into {} ({} objects)",
        path.display(),
        objects.len()
    );
    let mut failures = 0usize;
    let mut rows_total = 0u64;
    for (kind, name) in objects {
        // One object's failure is reported and skipped: a broken view should not cost the tables.
        let metadata = match connection
            .backup_object_metadata(&database, kind, &name)
            .await
        {
            Ok(metadata) => metadata,
            Err(error) => {
                eprintln!("  ! {name}: {error}");
                failures += 1;
                continue;
            }
        };
        if let Err(error) = writer.begin_object(&metadata) {
            return Err(Failure::new(
                EXIT_FAILED,
                format!("cannot write {name}: {error}"),
            ));
        }
        let bulk = kind == BackupObjectKind::Table
            && !opts.schema_only
            && connection.supports_copy_stream();
        if bulk && let Err(error) = writer.set_data_format(TableDataFormat::Copy) {
            return Err(Failure::new(
                EXIT_FAILED,
                format!("cannot write {name}: {error}"),
            ));
        }
        let mut rows = 0u64;
        if kind == BackupObjectKind::Table && !opts.schema_only {
            let mut on_row =
                |tuple: &str| writer.write_row(tuple).map_err(dbglass_core::Error::other);
            let streamed = if bulk {
                connection
                    .stream_table_copy(&database, &name, &mut on_row)
                    .await
            } else {
                connection
                    .stream_table_rows(&database, &name, &mut on_row)
                    .await
            };
            match streamed {
                Ok(count) => rows = count,
                Err(error) => {
                    eprintln!("  ! {name}: {error}");
                    failures += 1;
                    // The object is half-written; close it so the manifest stays consistent.
                    writer.end_object().map_err(|error| {
                        Failure::new(EXIT_FAILED, format!("cannot write {name}: {error}"))
                    })?;
                    continue;
                }
            }
        }
        writer
            .end_object()
            .map_err(|error| Failure::new(EXIT_FAILED, format!("cannot write {name}: {error}")))?;
        rows_total += rows;
        println!("  {name}: {rows} rows");
    }
    writer.finish().map_err(|error| {
        Failure::new(EXIT_FAILED, format!("cannot finish the archive: {error}"))
    })?;
    let size = std::fs::metadata(&path).map(|meta| meta.len()).unwrap_or(0);
    println!(
        "done: {} ({size} bytes, {rows_total} rows, {failures} failed objects)",
        path.display()
    );
    if failures > 0 {
        return Err(Failure::new(
            EXIT_FAILED,
            format!("{failures} object(s) could not be backed up"),
        ));
    }
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// restore
// ---------------------------------------------------------------------------------------------

fn dialect_name(dialect: dbglass_core::DriverDialect) -> &'static str {
    use dbglass_core::DriverDialect as D;
    match dialect {
        D::Mysql => "MySQL",
        D::SqlServer => "SQL Server",
        D::Sqlite => "SQLite",
        D::Postgres => "PostgreSQL",
        D::Oracle => "Oracle",
        D::ClickHouse => "ClickHouse",
        _ => "generic",
    }
}

async fn restore(opts: Opts) -> Outcome<()> {
    let file = opts
        .file
        .clone()
        .ok_or_else(|| Failure::new(EXIT_USAGE, "restore needs a .dbbak file"))?;
    let database = require_database(&opts)?;
    let driver = find_driver(opts.driver.as_deref())?;
    let dialect = driver.dialect();
    let reader = BackupReader::open(&file)
        .map_err(|error| Failure::new(EXIT_USAGE, format!("cannot read the archive: {error}")))?;
    let manifest = reader.manifest().clone();
    if manifest.dialect != dialect && !opts.allow_cross_dialect {
        return Err(Failure::new(
            EXIT_USAGE,
            format!(
                "the archive holds {} objects but the target is {}: the stored DDL and row \
                 literals are engine-specific. Restore into a {} server, or pass \
                 --allow-cross-dialect to try anyway.",
                dialect_name(manifest.dialect),
                dialect_name(dialect),
                dialect_name(manifest.dialect)
            ),
        ));
    }
    let kinds = selected_kinds(&opts);
    let selected: Vec<(BackupObjectKind, String)> = manifest
        .objects
        .iter()
        .filter(|object| kinds.contains(&object.kind))
        .filter(|object| {
            opts.tables.is_empty() || opts.tables.iter().any(|name| name == &object.name)
        })
        .map(|object| (object.kind, object.name.clone()))
        .collect();
    if selected.is_empty() {
        return Err(Failure::new(
            EXIT_FAILED,
            "nothing to restore: no object matched the selection",
        ));
    }
    let selected = dbglass_backup::order_restore_objects(&manifest, selected);
    let connection = connect(&opts).await?;
    println!(
        "restoring {} into {database} ({} objects)",
        file.display(),
        selected.len()
    );
    let mut failures = 0usize;
    for (kind, name) in selected {
        let object = match reader.read_object(kind, &name) {
            Ok(Some(object)) => object,
            Ok(None) => {
                eprintln!("  ! {name}: missing from the archive");
                failures += 1;
                continue;
            }
            Err(error) => {
                eprintln!("  ! {name}: {error}");
                failures += 1;
                continue;
            }
        };
        let dump = object.to_object_dump();
        let rows = dump.rows.len();
        let restored = connection
            .restore_object_with_data(&database, &dump, object.data_format, &object.data)
            .await;
        match restored {
            Ok(()) => println!("  {name}: restored ({rows} rows)"),
            Err(error) => {
                eprintln!("  ! {name}: {error}");
                failures += 1;
            }
        }
    }
    if failures > 0 {
        return Err(Failure::new(
            EXIT_FAILED,
            format!("{failures} object(s) could not be restored"),
        ));
    }
    println!("done");
    Ok(())
}

// ---------------------------------------------------------------------------------------------
// inspect / verify
// ---------------------------------------------------------------------------------------------

fn inspect(opts: Opts) -> Outcome<()> {
    let file = opts
        .file
        .ok_or_else(|| Failure::new(EXIT_USAGE, "inspect needs a .dbbak file"))?;
    let manifest = dbglass_backup::read_manifest(&file)
        .map_err(|error| Failure::new(EXIT_USAGE, format!("cannot read the archive: {error}")))?;
    if opts.json {
        let json = serde_json::to_string_pretty(&manifest)
            .map_err(|error| Failure::new(EXIT_FAILED, format!("cannot render JSON: {error}")))?;
        println!("{json}");
        return Ok(());
    }
    let total_rows: usize = manifest.objects.iter().map(|object| object.row_count).sum();
    println!("file:       {}", file.display());
    println!("format:     v{}", manifest.format_version);
    println!("written by: DbGlass {}", manifest.app_version);
    println!("database:   {}", manifest.schema);
    println!("dialect:    {}", dialect_name(manifest.dialect));
    println!("created:    {}", manifest.created_unix);
    if !manifest.comment.is_empty() {
        println!("comment:    {}", manifest.comment);
    }
    println!(
        "objects:    {} ({} rows)",
        manifest.objects.len(),
        total_rows
    );
    for object in &manifest.objects {
        println!(
            "  {:<9} {:<40} {:>8} rows  {} chunks",
            format!("{:?}", object.kind),
            object.name,
            object.row_count,
            object.chunks.len()
        );
    }
    Ok(())
}

fn verify(opts: Opts) -> Outcome<()> {
    use sha1::Digest;
    use std::io::{Seek, SeekFrom};

    let file = opts
        .file
        .ok_or_else(|| Failure::new(EXIT_USAGE, "verify needs a .dbbak file"))?;
    let manifest = dbglass_backup::read_manifest(&file).map_err(|error| {
        Failure::new(EXIT_INTEGRITY, format!("cannot read the archive: {error}"))
    })?;
    let mut handle = std::fs::File::open(&file)
        .map_err(|error| Failure::new(EXIT_INTEGRITY, format!("cannot open the file: {error}")))?;
    let mut checked = 0usize;
    let mut damaged = 0usize;
    for object in &manifest.objects {
        for chunk in &object.chunks {
            handle
                .seek(SeekFrom::Start(chunk.offset))
                .map_err(|error| Failure::new(EXIT_INTEGRITY, format!("cannot seek: {error}")))?;
            let mut bytes = vec![0u8; chunk.compressed_len as usize];
            handle.read_exact(&mut bytes).map_err(|error| {
                Failure::new(
                    EXIT_INTEGRITY,
                    format!("{}: truncated chunk: {error}", object.name),
                )
            })?;
            let sum = sha1::Sha1::digest(&bytes);
            let actual: String = sum.iter().map(|byte| format!("{byte:02X}")).collect();
            checked += 1;
            if actual != chunk.checksum {
                damaged += 1;
                eprintln!(
                    "  ! {}: chunk at {} is damaged ({} != {})",
                    object.name, chunk.offset, actual, chunk.checksum
                );
            }
        }
    }
    if damaged > 0 {
        return Err(Failure::new(
            EXIT_INTEGRITY,
            format!("{damaged} of {checked} chunks are damaged"),
        ));
    }
    println!("ok: {checked} chunks verified");
    Ok(())
}
