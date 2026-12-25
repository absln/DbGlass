//! Columnar writers shared by the `.parquet` and `.arrow` (Arrow IPC) export formats.
//!
//! Unlike the streaming text writers, Parquet and Arrow IPC need a fixed schema before any batch
//! is written. Rows are therefore buffered per column and flushed as Arrow [`RecordBatch`]es every
//! [`BATCH_ROWS`] rows: memory stays bounded while `ArrowWriter`/`FileWriter` handle the framing
//! and compression. Column names always live in the schema, so `include_header` does not add a
//! header row for these formats.

use std::fs::File;
use std::path::Path;
use std::sync::Arc;

use arrow::array::{
    ArrayRef, BinaryBuilder, BooleanArray, Date32Array, Float64Array, Int64Array, StringArray,
    TimestampMicrosecondArray, UInt64Array,
};
use arrow::datatypes::{DataType, Field, Schema, SchemaRef, TimeUnit};
use arrow::ipc::writer::FileWriter as IpcWriter;
use arrow::record_batch::RecordBatch;
use chrono::{NaiveDate, NaiveDateTime};
use dbglass_core::CellValue;
use parquet::arrow::ArrowWriter;
use parquet::basic::Compression;
use parquet::file::properties::WriterProperties;

use crate::{ExportFormat, Result};

/// Rows buffered before a `RecordBatch` is written. Small enough to keep memory bounded, large
/// enough to give Parquet a useful row group size.
const BATCH_ROWS: usize = 8_192;

/// Which columnar container the sink writes.
enum ColumnarWriter {
    Parquet(ArrowWriter<File>),
    Arrow(IpcWriter<File>),
}

impl ColumnarWriter {
    fn write(&mut self, batch: &RecordBatch) -> Result<()> {
        match self {
            ColumnarWriter::Parquet(writer) => writer.write(batch)?,
            ColumnarWriter::Arrow(writer) => writer.write(batch)?,
        }
        Ok(())
    }

    fn finish(self) -> Result<()> {
        match self {
            ColumnarWriter::Parquet(writer) => {
                writer.close()?;
            }
            ColumnarWriter::Arrow(mut writer) => writer.finish()?,
        }
        Ok(())
    }
}

/// Buffer rows into Arrow record batches and write them to a Parquet or Arrow IPC file.
pub(crate) struct ColumnarSink {
    format: ExportFormat,
    path: std::path::PathBuf,
    columns: Vec<String>,
    /// Arrow types suggested by the engine's SQL column types, or `None` to infer from values.
    hints: Vec<Option<DataType>>,
    buffer: Vec<Vec<CellValue>>,
    rows: usize,
    writer: Option<ColumnarWriter>,
}

impl ColumnarSink {
    pub(crate) fn create(
        path: &Path,
        columns: &[String],
        column_types: &[String],
        format: ExportFormat,
    ) -> Result<Self> {
        let hints = (0..columns.len())
            .map(|index| column_types.get(index).and_then(|t| hint_type(t)))
            .collect();
        Ok(Self {
            format,
            path: path.to_path_buf(),
            columns: columns.to_vec(),
            hints,
            buffer: vec![Vec::new(); columns.len()],
            rows: 0,
            writer: None,
        })
    }

    pub(crate) fn write_rows(&mut self, rows: &[Vec<CellValue>]) -> Result<()> {
        for row in rows {
            for (index, cell) in row.iter().enumerate() {
                if let Some(column) = self.buffer.get_mut(index) {
                    column.push(cell.clone());
                }
            }
            self.rows += 1;
            if self.rows >= BATCH_ROWS {
                self.flush()?;
            }
        }
        Ok(())
    }

    pub(crate) fn finish(mut self) -> Result<()> {
        // Flush even when there are no data rows, so the file still carries a valid schema.
        self.flush()?;
        match self.writer {
            Some(writer) => writer.finish(),
            None => Ok(()),
        }
    }

    /// Convert the buffer into one `RecordBatch`, creating the output writer on the first flush
    /// (once column types can be inferred from real values).
    fn flush(&mut self) -> Result<()> {
        if self.rows == 0 {
            return Ok(());
        }
        let fields: Vec<Field> = self
            .columns
            .iter()
            .enumerate()
            .map(|(index, name)| {
                let data_type = self.hints[index]
                    .clone()
                    .unwrap_or_else(|| infer_type(self.buffer[index].as_slice()));
                Field::new(name, data_type, true)
            })
            .collect();
        let schema: SchemaRef = Arc::new(Schema::new(fields));
        let arrays: Vec<ArrayRef> = schema
            .fields()
            .iter()
            .enumerate()
            .map(|(index, field)| build_array(field.data_type(), &self.buffer[index]))
            .collect();
        let batch = RecordBatch::try_new(schema.clone(), arrays)?;
        if self.writer.is_none() {
            self.writer = Some(match self.format {
                ExportFormat::Parquet => {
                    let properties = WriterProperties::builder()
                        .set_compression(Compression::SNAPPY)
                        .build();
                    ColumnarWriter::Parquet(ArrowWriter::try_new(
                        File::create(&self.path)?,
                        schema,
                        Some(properties),
                    )?)
                }
                ExportFormat::Arrow => {
                    ColumnarWriter::Arrow(IpcWriter::try_new(File::create(&self.path)?, &schema)?)
                }
                _ => unreachable!("ColumnarSink is only constructed for columnar formats"),
            });
        }
        if let Some(writer) = self.writer.as_mut() {
            writer.write(&batch)?;
        }
        for column in &mut self.buffer {
            column.clear();
        }
        self.rows = 0;
        Ok(())
    }
}

/// Map a SQL column type declaration to an Arrow type. Types whose precision or timezone must be
/// preserved exactly (such as `DECIMAL`) are left to value inference, which renders them as text.
fn hint_type(column_type: &str) -> Option<DataType> {
    let base = column_type
        .split('(')
        .next()
        .unwrap_or(column_type)
        .trim()
        .to_ascii_lowercase();
    match base.as_str() {
        "bool" | "boolean" => Some(DataType::Boolean),
        "tinyint" | "smallint" | "mediumint" | "int" | "integer" | "bigint" => {
            Some(DataType::Int64)
        }
        "float" | "double" | "real" => Some(DataType::Float64),
        "date" => Some(DataType::Date32),
        "datetime" | "timestamp" => Some(DataType::Timestamp(TimeUnit::Microsecond, None)),
        "binary" | "varbinary" | "blob" | "longblob" | "bytea" => Some(DataType::Binary),
        _ => None,
    }
}

/// Infer a column's Arrow type from its decoded values when the SQL type gives no hint.
fn infer_type(values: &[CellValue]) -> DataType {
    let mut integer = true;
    let mut unsigned = true;
    let mut float = true;
    let mut boolean = true;
    let mut bytes = true;
    let mut any = false;
    for value in values
        .iter()
        .filter(|value| !matches!(value, CellValue::Null))
    {
        any = true;
        match value {
            CellValue::Int(_) => {
                float = true;
                unsigned = false;
            }
            CellValue::Uint(_) => {
                float = true;
                integer = false;
            }
            CellValue::Float(_) => {
                integer = false;
                unsigned = false;
            }
            CellValue::Bool(_) => {
                integer = false;
                unsigned = false;
                float = false;
                bytes = false;
            }
            CellValue::Bytes(_) => {
                integer = false;
                unsigned = false;
                float = false;
                boolean = false;
            }
            CellValue::Text(_) | CellValue::Geometry { .. } => {
                integer = false;
                unsigned = false;
                float = false;
                boolean = false;
                bytes = false;
            }
            CellValue::Null => {}
        }
    }
    if !any {
        return DataType::Utf8;
    }
    if integer {
        DataType::Int64
    } else if unsigned {
        DataType::UInt64
    } else if float {
        DataType::Float64
    } else if boolean {
        DataType::Boolean
    } else if bytes {
        DataType::Binary
    } else {
        DataType::Utf8
    }
}

fn is_null(value: &CellValue) -> bool {
    matches!(value, CellValue::Null)
}

/// Build one Arrow array for `data_type`. Every non-null value must be convertible; if a hinted
/// type cannot represent a value, callers fall back to `DataType::Utf8` so no data is silently
/// dropped.
fn build_array(data_type: &DataType, values: &[CellValue]) -> ArrayRef {
    match try_build_array(data_type, values) {
        Some(array) => array,
        None => Arc::new(StringArray::from(
            values
                .iter()
                .map(|value| {
                    if is_null(value) {
                        None
                    } else {
                        Some(value.as_display())
                    }
                })
                .collect::<Vec<_>>(),
        )),
    }
}

fn try_build_array(data_type: &DataType, values: &[CellValue]) -> Option<ArrayRef> {
    match data_type {
        DataType::Int64 => {
            let cells = values
                .iter()
                .map(|value| match value {
                    CellValue::Null => Some(None),
                    CellValue::Int(number) => Some(Some(*number)),
                    CellValue::Uint(number) => Some(i64::try_from(*number).ok()),
                    CellValue::Float(number) if number.is_finite() => {
                        Some(Some(number.trunc() as i64))
                    }
                    CellValue::Text(text) => Some(text.trim().parse::<i64>().ok()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Arc::new(Int64Array::from(cells)))
        }
        DataType::UInt64 => {
            let cells = values
                .iter()
                .map(|value| match value {
                    CellValue::Null => Some(None),
                    CellValue::Uint(number) => Some(Some(*number)),
                    CellValue::Int(number) => Some(u64::try_from(*number).ok()),
                    CellValue::Text(text) => Some(text.trim().parse::<u64>().ok()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Arc::new(UInt64Array::from(cells)))
        }
        DataType::Float64 => {
            let cells = values
                .iter()
                .map(|value| match value {
                    CellValue::Null => Some(None),
                    CellValue::Int(number) => Some(Some(*number as f64)),
                    CellValue::Uint(number) => Some(Some(*number as f64)),
                    CellValue::Float(number) => Some(Some(*number)),
                    CellValue::Text(text) => Some(text.trim().parse::<f64>().ok()),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Arc::new(Float64Array::from(cells)))
        }
        DataType::Boolean => {
            let cells = values
                .iter()
                .map(|value| match value {
                    CellValue::Null => Some(None),
                    CellValue::Bool(flag) => Some(Some(*flag)),
                    CellValue::Text(text) => match text.trim().to_ascii_lowercase().as_str() {
                        "1" | "true" | "yes" => Some(Some(true)),
                        "0" | "false" | "no" => Some(Some(false)),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Arc::new(BooleanArray::from(cells)))
        }
        DataType::Binary => {
            let mut builder = BinaryBuilder::new();
            for value in values {
                match value {
                    CellValue::Null => builder.append_null(),
                    CellValue::Bytes(bytes) => builder.append_value(bytes),
                    CellValue::Text(text) => builder.append_value(text.as_bytes()),
                    other => builder.append_value(other.as_display().as_bytes()),
                }
            }
            Some(Arc::new(builder.finish()))
        }
        DataType::Date32 => {
            let epoch = NaiveDate::from_ymd_opt(1970, 1, 1)?;
            let cells = values
                .iter()
                .map(|value| match value {
                    CellValue::Null => Some(None),
                    CellValue::Text(text) => Some(parse_date(text).and_then(|date| {
                        i32::try_from(date.signed_duration_since(epoch).num_days()).ok()
                    })),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Arc::new(Date32Array::from(cells)))
        }
        DataType::Timestamp(TimeUnit::Microsecond, _) => {
            let cells = values
                .iter()
                .map(|value| match value {
                    CellValue::Null => Some(None),
                    CellValue::Text(text) => Some(parse_timestamp(text)),
                    _ => None,
                })
                .collect::<Option<Vec<_>>>()?;
            Some(Arc::new(TimestampMicrosecondArray::from(cells)))
        }
        DataType::Utf8 => {
            let cells = values
                .iter()
                .map(|value| {
                    if is_null(value) {
                        None
                    } else {
                        Some(value.as_display())
                    }
                })
                .collect::<Vec<_>>();
            Some(Arc::new(StringArray::from(cells)))
        }
        _ => None,
    }
}

/// Parse a `YYYY-MM-DD` (or ISO datetime prefix) date into days since the Unix epoch.
fn parse_date(text: &str) -> Option<NaiveDate> {
    let text = text.trim();
    let date = text.split(['T', ' ']).next().unwrap_or(text);
    NaiveDate::parse_from_str(date, "%Y-%m-%d").ok()
}

/// Parse an ISO-ish date/time into microseconds since the Unix epoch.
fn parse_timestamp(text: &str) -> Option<i64> {
    let text = text.trim();
    if let Ok(parsed) = chrono::DateTime::parse_from_rfc3339(text) {
        return Some(parsed.timestamp_micros());
    }
    let naive = NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S%.f")
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S%.f"))
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%dT%H:%M:%S"))
        .or_else(|_| NaiveDateTime::parse_from_str(text, "%Y-%m-%d %H:%M:%S"));
    naive.ok().map(|value| value.and_utc().timestamp_micros())
}
