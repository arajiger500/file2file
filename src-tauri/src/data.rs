//! Native conversions between structured data formats.
//!
//! Every reader produces one JSON value and every writer consumes one, so column order,
//! types and warnings behave the same for all pairs.
use calamine::{Reader, Xlsx};
use rusqlite::Connection;
use rust_xlsxwriter::Workbook;
use serde_json::{Map, Number, Value};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::fs::{self, File};
use std::path::Path;
use tokio::sync::watch::Receiver;

const MAX_INPUT_BYTES: u64 = 32 * 1024 * 1024;
const MAX_DEPTH: usize = 64;
/// Integers beyond 2^53 are not exact in spreadsheets, which store every number as a double.
const MAX_EXACT_INTEGER: f64 = 9_007_199_254_740_991.0;

pub struct Context<'a> {
    cancellation: Option<&'a Receiver<bool>>,
    warnings: Vec<String>,
}

impl Context<'_> {
    fn check(&self) -> Result<(), String> {
        if self.cancellation.is_some_and(|receiver| *receiver.borrow()) {
            Err("Conversion cancelled".to_string())
        } else {
            Ok(())
        }
    }
    fn warn(&mut self, warning: impl Into<String>) {
        let warning = warning.into();
        if !self.warnings.contains(&warning) {
            self.warnings.push(warning);
        }
    }
}

pub fn convert(
    input: &Path,
    output: &Path,
    from: &str,
    to: &str,
    cancellation: Option<&Receiver<bool>>,
) -> Result<Vec<String>, String> {
    let mut context = Context {
        cancellation,
        warnings: Vec::new(),
    };
    let context = &mut context;
    context.check()?;
    if fs::metadata(input).map_err(|e| e.to_string())?.len() > MAX_INPUT_BYTES {
        return Err("Structured input exceeds 32 MiB safety limit".into());
    }

    if to == "sql" {
        let table = read_csv(&read_text(input, context)?, from, context)?;
        write(output, table_to_sql(&table, input, context)?)?;
        return Ok(std::mem::take(&mut context.warnings));
    }
    let value = match from {
        "csv" | "tsv" => read_csv(&read_text(input, context)?, from, context)?
            .into_value(|cell| infer_scalar(&cell)),
        "json" => serde_json::from_str(&read_text(input, context)?)
            .map_err(|e| format!("JSON parse error: {e}"))?,
        "yaml" => read_yaml(&read_text(input, context)?, context)?,
        "toml" => toml_to_json(
            toml::from_str(&read_text(input, context)?)
                .map_err(|e| format!("TOML parse error: {e}"))?,
        ),
        "xml" => read_xml(&read_text(input, context)?, context)?,
        "xlsx" => read_xlsx(input, context)?,
        "log" => read_log(&read_text(input, context)?, context)?,
        "sqlite" | "db" => read_sqlite(input, context)?,
        "bib" => read_bibtex(&read_text(input, context)?, context)?,
        "ics" => read_ics(&read_text(input, context)?, context)?,
        _ => return Err(format!("Unsupported data conversion: {from} to {to}")),
    };
    if value.is_null() {
        return Err("The input holds no data".into());
    }
    validate_depth(&value, 0)?;

    match to {
        "json" => write(
            output,
            serde_json::to_string_pretty(&value)
                .map_err(|e| format!("JSON serialization error: {e}"))?,
        )?,
        "yaml" => write(
            output,
            serde_yaml::to_string(&value).map_err(|e| format!("YAML serialization error: {e}"))?,
        )?,
        "toml" => write(output, value_to_toml(value, context)?)?,
        "xml" => write(output, value_to_xml(&value)?)?,
        "csv" => write_csv(&tabular_rows(value, context)?, output, context)?,
        "xlsx" => write_xlsx(&tabular_rows(value, context)?, output, context)?,
        _ => return Err(format!("Unsupported data conversion: {from} to {to}")),
    }
    Ok(std::mem::take(&mut context.warnings))
}

fn write(output: &Path, content: String) -> Result<(), String> {
    fs::write(output, content).map_err(|e| format!("Failed to write output: {e}"))
}

fn read_text(input: &Path, context: &mut Context) -> Result<String, String> {
    let bytes = fs::read(input).map_err(|e| format!("Failed to read input file: {e}"))?;
    let (text, warning) = crate::text::decode(&bytes);
    if let Some(warning) = warning {
        context.warn(warning);
    }
    Ok(text)
}

fn validate_depth(value: &Value, depth: usize) -> Result<(), String> {
    if depth > MAX_DEPTH {
        return Err("Structured data exceeds 64 nesting levels".into());
    }
    match value {
        Value::Array(values) => values.iter().try_for_each(|v| validate_depth(v, depth + 1)),
        Value::Object(map) => map.values().try_for_each(|v| validate_depth(v, depth + 1)),
        _ => Ok(()),
    }
}

// --- CSV -------------------------------------------------------------------------------

struct Table<T> {
    headers: Vec<String>,
    rows: Vec<Vec<T>>,
}

impl<T> Table<T> {
    /// Spreadsheets export styled but unused columns. Dropping one loses nothing; any other
    /// unnamed or repeated column would, so it is an error.
    fn new(
        headers: Vec<String>,
        mut rows: Vec<Vec<T>>,
        is_blank: impl Fn(&T) -> bool,
    ) -> Result<Self, String> {
        let keep: Vec<bool> = (0..headers.len())
            .map(|i| !headers[i].is_empty() || rows.iter().any(|row| !is_blank(&row[i])))
            .collect();
        let mut seen = HashSet::new();
        for (header, _) in headers.iter().zip(&keep).filter(|(_, keep)| **keep) {
            if header.is_empty() || !seen.insert(header) {
                return Err("Empty or duplicate column names would lose data".into());
            }
        }
        for row in &mut rows {
            let mut keep = keep.iter();
            row.retain(|_| *keep.next().unwrap_or(&true));
        }
        let mut kept = keep.iter();
        let mut headers = headers;
        headers.retain(|_| *kept.next().unwrap_or(&true));
        Ok(Self { headers, rows })
    }

    fn into_value(self, convert: impl Fn(T) -> Value) -> Value {
        let headers = self.headers;
        let rows = self.rows.into_iter().map(|row| {
            let cells = row.into_iter().map(&convert);
            Value::Object(headers.iter().cloned().zip(cells).collect())
        });
        Value::Array(rows.collect())
    }
}

/// Spreadsheets in locales with a decimal comma export `;`-separated "CSV". Pick the
/// separator that splits the first records into the same number of columns, more than one.
fn detect_delimiter(text: &str) -> u8 {
    let columns = |delimiter: u8| {
        let mut reader = csv::ReaderBuilder::new()
            .delimiter(delimiter)
            .has_headers(false)
            .flexible(true)
            .from_reader(text.as_bytes());
        let mut widths = reader.records().take(50).map(|r| r.map_or(0, |r| r.len()));
        let first = widths.next().unwrap_or(0);
        if widths.all(|width| width == first) {
            first
        } else {
            0
        }
    };
    let mut best = (b',', columns(b','));
    for delimiter in *b";\t|" {
        let width = columns(delimiter);
        if width > best.1.max(1) {
            best = (delimiter, width);
        }
    }
    best.0
}

fn read_csv(text: &str, from: &str, context: &mut Context) -> Result<Table<String>, String> {
    // Excel accepts, and some exporters write, an explicit `sep=;` line before the header.
    let (declared, text) = match text.split_once('\n') {
        Some((line, rest)) if line.len() <= 6 => match line.trim_end().strip_prefix("sep=") {
            Some(delimiter) if delimiter.len() == 1 => (Some(delimiter.as_bytes()[0]), rest),
            _ => (None, text),
        },
        _ => (None, text),
    };
    let delimiter = match (from, declared) {
        ("tsv", _) => b'\t',
        (_, Some(delimiter)) => delimiter,
        _ => detect_delimiter(text),
    };
    let mut reader = csv::ReaderBuilder::new()
        .delimiter(delimiter)
        .from_reader(text.as_bytes());
    let cells = |record: &csv::StringRecord| record.iter().map(str::to_owned).collect::<Vec<_>>();
    let headers = cells(
        reader
            .headers()
            .map_err(|e| format!("CSV headers error: {e}"))?,
    );
    let mut rows = Vec::new();
    for record in reader.records() {
        context.check()?;
        rows.push(cells(
            &record.map_err(|e| format!("CSV record error: {e}"))?,
        ));
    }
    Table::new(headers, rows, String::is_empty)
}

/// Give CSV text a type only when it is unmistakably that value. Phone numbers (`+90...`),
/// codes (`007`, `12E3`) and digits beyond the precision of a double stay text.
fn infer_scalar(text: &str) -> Value {
    if text.is_empty() {
        return Value::Null;
    }
    if text.eq_ignore_ascii_case("true") {
        return Value::Bool(true);
    }
    if text.eq_ignore_ascii_case("false") {
        return Value::Bool(false);
    }
    if let Ok(integer) = text.parse::<i64>() {
        if integer.to_string() == text {
            return Value::Number(integer.into());
        }
    } else if is_plain_decimal(text) {
        if let Some(number) = text.parse().ok().and_then(Number::from_f64) {
            return Value::Number(number);
        }
    }
    Value::String(text.to_string())
}

fn is_plain_decimal(text: &str) -> bool {
    let Some((whole, fraction)) = text.strip_prefix('-').unwrap_or(text).split_once('.') else {
        return false;
    };
    let digits = |part: &str| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit());
    digits(whole)
        && digits(fraction)
        && (whole == "0" || !whole.starts_with('0'))
        && whole.len() + fraction.len() <= 15
}

/// Spreadsheets evaluate text starting with these characters. Plain numbers are harmless,
/// so negative values must not be altered.
fn safe_csv_text(value: &str) -> Cow<'_, str> {
    let is_number = || {
        let digits = value.trim_start_matches(['+', '-']);
        value.len() - digits.len() <= 1
            && digits.starts_with(|c: char| c.is_ascii_digit())
            && digits.parse::<f64>().is_ok()
    };
    if value.starts_with(['=', '+', '-', '@', '\t', '\r']) && !is_number() {
        Cow::Owned(format!("'{value}"))
    } else {
        Cow::Borrowed(value)
    }
}

fn write_csv(rows: &Rows, output: &Path, context: &Context) -> Result<(), String> {
    let mut writer =
        csv::Writer::from_path(output).map_err(|e| format!("Failed to create CSV writer: {e}"))?;
    writer
        .write_record(
            rows.columns
                .iter()
                .map(|c| safe_csv_text(&c.title).into_owned()),
        )
        .map_err(|e| format!("CSV header write error: {e}"))?;
    for row in &rows.rows {
        context.check()?;
        let cells = rows
            .columns
            .iter()
            .map(|column| match row.get(&column.field) {
                None | Some(Value::Null) => String::new(),
                Some(Value::String(text)) => safe_csv_text(text).into_owned(),
                Some(other) => other.to_string(),
            });
        writer
            .write_record(cells)
            .map_err(|e| format!("CSV row write error: {e}"))?;
    }
    writer
        .flush()
        .map_err(|e| format!("Failed to flush CSV: {e}"))
}

// --- Tabular output --------------------------------------------------------------------

struct Column {
    field: String,
    title: String,
}

struct Rows {
    columns: Vec<Column>,
    rows: Vec<Map<String, Value>>,
}

/// Find the records in a value. TOML and XML documents always wrap them in a root object,
/// and JSON APIs usually do, so a bare top-level array cannot be required.
fn tabular_rows(mut value: Value, context: &mut Context) -> Result<Rows, String> {
    const NOT_TABULAR: &str =
        "Tabular output requires a nonempty array of objects; scalar rows would lose data";
    let is_records = |value: &Value| {
        value
            .as_array()
            .is_some_and(|rows| !rows.is_empty() && rows.iter().all(Value::is_object))
    };
    while let Value::Object(mut map) = value {
        let records: Vec<String> = map
            .iter()
            .filter(|(_, value)| is_records(value))
            .map(|(key, _)| key.clone())
            .collect();
        value = match records.as_slice() {
            [key] => {
                if map.len() > 1 {
                    context.warn(format!(
                        "Only the records in \"{key}\" were exported; {} other top-level field(s) do not fit in a table.",
                        map.len() - 1
                    ));
                }
                map.remove(key).unwrap_or_default()
            }
            [] if map.len() == 1 && map.values().all(Value::is_object) => {
                map.into_iter().next().map_or(Value::Null, |(_, v)| v)
            }
            [] if !map.is_empty() => Value::Array(vec![Value::Object(map)]),
            [] => return Err(NOT_TABULAR.into()),
            several => {
                return Err(format!(
                    "The input holds several tables ({}); a single table cannot represent them",
                    several.join(", ")
                ))
            }
        };
    }
    if !is_records(&value) {
        return Err(NOT_TABULAR.into());
    }
    let Value::Array(items) = value else {
        return Err(NOT_TABULAR.into());
    };
    let rows: Vec<_> = items
        .into_iter()
        .filter_map(|item| match item {
            Value::Object(map) => Some(map),
            _ => None,
        })
        .collect();
    // Later records may add fields; list columns in order of first appearance.
    let mut seen = HashSet::new();
    let fields: Vec<&String> = rows
        .iter()
        .flat_map(Map::keys)
        .filter(|field| seen.insert(field.as_str()))
        .collect();
    let columns: Vec<Column> = fields
        .into_iter()
        .map(|field| Column {
            // The `@` of an XML attribute only matters next to an element of the same name.
            // Spreadsheets would read it as the start of a formula.
            title: match field.strip_prefix('@') {
                Some(name) if !name.is_empty() && !seen.contains(name) => name.to_string(),
                _ => field.clone(),
            },
            field: field.clone(),
        })
        .collect();
    if columns.is_empty() {
        return Err(NOT_TABULAR.into());
    }
    Ok(Rows { columns, rows })
}

fn write_xlsx(rows: &Rows, output: &Path, context: &Context) -> Result<(), String> {
    if rows.columns.len() > 16_384 || rows.rows.len() > 1_048_575 {
        return Err("Data exceeds XLSX row or column limits".into());
    }
    let error = |e: rust_xlsxwriter::XlsxError| format!("Excel write error: {e}");
    let mut workbook = Workbook::new();
    let sheet = workbook.add_worksheet();
    for (index, column) in rows.columns.iter().enumerate() {
        sheet
            .write_string(0, index as u16, &column.title)
            .map_err(error)?;
    }
    for (row, item) in rows.rows.iter().enumerate() {
        context.check()?;
        for (index, column) in rows.columns.iter().enumerate() {
            let (row, field) = (row as u32 + 1, item.get(&column.field));
            let column = index as u16;
            match field {
                None | Some(Value::Null) => (),
                Some(Value::Bool(value)) => {
                    sheet.write_boolean(row, column, *value).map_err(error)?;
                }
                Some(Value::String(text)) => {
                    sheet.write_string(row, column, text).map_err(error)?;
                }
                Some(Value::Number(number)) => match number.as_f64() {
                    Some(value) if number.is_f64() || value.abs() <= MAX_EXACT_INTEGER => {
                        sheet.write_number(row, column, value).map_err(error)?;
                    }
                    _ => {
                        sheet
                            .write_string(row, column, number.to_string())
                            .map_err(error)?;
                    }
                },
                Some(nested) => {
                    sheet
                        .write_string(row, column, nested.to_string())
                        .map_err(error)?;
                }
            }
        }
    }
    workbook
        .save(output)
        .map_err(|e| format!("Failed to save XLSX: {e}"))
}

// --- XLSX ------------------------------------------------------------------------------

fn check_xlsx_size(path: &Path) -> Result<(), String> {
    let mut zip = zip::ZipArchive::new(File::open(path).map_err(|e| e.to_string())?)
        .map_err(|e| e.to_string())?;
    if zip.len() > 10_000 {
        return Err("XLSX contains too many entries".into());
    }
    let mut total = 0u64;
    for i in 0..zip.len() {
        total = total
            .checked_add(zip.by_index(i).map_err(|e| e.to_string())?.size())
            .ok_or("XLSX size overflow")?;
        if total > 128 * 1024 * 1024 {
            return Err("Expanded XLSX exceeds 128 MiB safety limit".into());
        }
    }
    Ok(())
}

fn read_xlsx(input: &Path, context: &mut Context) -> Result<Value, String> {
    check_xlsx_size(input)?;
    let mut workbook: Xlsx<_> =
        calamine::open_workbook(input).map_err(|e| format!("Excel open error: {e}"))?;
    let sheet = workbook
        .sheet_names()
        .first()
        .ok_or("No sheets in excel")?
        .clone();
    let range = workbook
        .worksheet_range(&sheet)
        .map_err(|e| format!("Range error: {e}"))?;
    let mut rows = range.rows();
    let headers: Vec<String> = rows
        .next()
        .ok_or("Empty excel sheet")?
        .iter()
        .map(|cell| match cell_value(cell) {
            Value::String(text) => text,
            Value::Null => String::new(),
            other => other.to_string(),
        })
        .collect();
    let mut records = Vec::new();
    for row in rows {
        context.check()?;
        let cells: Vec<Value> = row.iter().map(cell_value).collect();
        if !cells.iter().all(Value::is_null) {
            records.push(cells);
        }
    }
    Ok(Table::new(headers, records, Value::is_null)?.into_value(|cell| cell))
}

fn cell_value(cell: &calamine::Data) -> Value {
    match cell {
        calamine::Data::Empty => Value::Null,
        calamine::Data::String(text) => Value::String(text.clone()),
        calamine::Data::Bool(value) => Value::Bool(*value),
        calamine::Data::Int(value) => Value::Number((*value).into()),
        // Excel has no integer type; 42 is stored as 42.0.
        calamine::Data::Float(value)
            if value.fract() == 0.0 && value.abs() <= MAX_EXACT_INTEGER =>
        {
            Value::Number((*value as i64).into())
        }
        calamine::Data::Float(value) => Number::from_f64(*value).map_or(Value::Null, Value::Number),
        calamine::Data::DateTime(value) => Value::String(format_excel_date(value)),
        calamine::Data::DateTimeIso(text) | calamine::Data::DurationIso(text) => {
            Value::String(text.clone())
        }
        calamine::Data::Error(error) => Value::String(error.to_string()),
    }
}

/// Dates are stored as day counts, which mean nothing outside a spreadsheet.
fn format_excel_date(value: &calamine::ExcelDateTime) -> String {
    let days = value.as_f64();
    if value.is_duration() || (0.0..1.0).contains(&days) {
        let seconds = (days.abs() * 86_400.0).round() as u64;
        return format!(
            "{}{:02}:{:02}:{:02}",
            if days < 0.0 { "-" } else { "" },
            seconds / 3600,
            seconds / 60 % 60,
            seconds % 60
        );
    }
    let Some(date) = value.as_datetime() else {
        return days.to_string();
    };
    let format = if days.fract() == 0.0 {
        "%Y-%m-%d"
    } else {
        "%Y-%m-%dT%H:%M:%S"
    };
    date.format(format).to_string()
}

// --- YAML and TOML ---------------------------------------------------------------------

fn read_yaml(text: &str, context: &mut Context) -> Result<Value, String> {
    use serde::Deserialize;
    let mut documents = Vec::new();
    for document in serde_yaml::Deserializer::from_str(text) {
        context.check()?;
        let mut value = serde_yaml::Value::deserialize(document)
            .map_err(|e| format!("YAML parse error: {e}"))?;
        value
            .apply_merge()
            .map_err(|e| format!("YAML merge error: {e}"))?;
        documents.push(yaml_to_json(value, 0)?);
    }
    // A trailing `---` is not a document of its own.
    documents.retain(|document| !document.is_null());
    match documents.len() {
        0 => Ok(Value::Null),
        1 => Ok(documents.remove(0)),
        count => {
            context.warn(format!(
                "The file holds {count} YAML documents; they were combined into one list."
            ));
            Ok(Value::Array(documents))
        }
    }
}

/// JSON keys must be text and JSON numbers must be finite; YAML requires neither.
fn yaml_to_json(value: serde_yaml::Value, depth: usize) -> Result<Value, String> {
    use serde_yaml::Value as Yaml;
    if depth > MAX_DEPTH {
        return Err("Structured data exceeds 64 nesting levels".into());
    }
    Ok(match value {
        Yaml::Null => Value::Null,
        Yaml::Bool(value) => Value::Bool(value),
        Yaml::String(text) => Value::String(text),
        Yaml::Number(number) => {
            if let Some(integer) = number.as_i64() {
                Value::Number(integer.into())
            } else if let Some(integer) = number.as_u64() {
                Value::Number(integer.into())
            } else {
                let finite = number.as_f64().and_then(Number::from_f64);
                finite.map_or_else(|| Value::String(number.to_string()), Value::Number)
            }
        }
        Yaml::Sequence(items) => Value::Array(
            items
                .into_iter()
                .map(|item| yaml_to_json(item, depth + 1))
                .collect::<Result<_, _>>()?,
        ),
        Yaml::Mapping(entries) => {
            let mut map = Map::new();
            for (key, value) in entries {
                let key = match yaml_to_json(key, depth + 1)? {
                    Value::String(text) => text,
                    Value::Array(_) | Value::Object(_) => {
                        return Err("YAML lists or mappings used as keys are not supported".into())
                    }
                    scalar => scalar.to_string(),
                };
                if map.insert(key, yaml_to_json(value, depth + 1)?).is_some() {
                    return Err("YAML keys collide after conversion to text".into());
                }
            }
            Value::Object(map)
        }
        Yaml::Tagged(tagged) => yaml_to_json(tagged.value, depth + 1)?,
    })
}

fn toml_to_json(value: toml::Value) -> Value {
    match value {
        toml::Value::String(text) => Value::String(text),
        toml::Value::Integer(integer) => Value::Number(integer.into()),
        toml::Value::Float(float) => {
            Number::from_f64(float).map_or_else(|| Value::String(float.to_string()), Value::Number)
        }
        toml::Value::Boolean(value) => Value::Bool(value),
        toml::Value::Datetime(datetime) => Value::String(datetime.to_string()),
        toml::Value::Array(items) => Value::Array(items.into_iter().map(toml_to_json).collect()),
        toml::Value::Table(table) => Value::Object(
            table
                .into_iter()
                .map(|(key, value)| (key, toml_to_json(value)))
                .collect(),
        ),
    }
}

fn value_to_toml(value: Value, context: &mut Context) -> Result<String, String> {
    // A TOML document is always a table.
    let mut root = match value {
        Value::Object(_) => value,
        Value::Array(_) => Value::Object(Map::from_iter([("items".to_string(), value)])),
        scalar => Value::Object(Map::from_iter([("value".to_string(), scalar)])),
    };
    if remove_nulls(&mut root)? {
        context.warn("Empty fields were left out because TOML has no null value.");
    }
    toml::to_string(&root).map_err(|e| format!("TOML serialization error: {e}"))
}

fn remove_nulls(value: &mut Value) -> Result<bool, String> {
    let mut removed = false;
    match value {
        Value::Object(map) => {
            let before = map.len();
            map.retain(|_, value| !value.is_null());
            removed = map.len() != before;
            for value in map.values_mut() {
                removed |= remove_nulls(value)?;
            }
        }
        Value::Array(items) => {
            for item in items {
                if item.is_null() {
                    return Err("TOML lists cannot contain empty values".into());
                }
                removed |= remove_nulls(item)?;
            }
        }
        _ => (),
    }
    Ok(removed)
}

// --- XML -------------------------------------------------------------------------------

#[derive(Default)]
struct Element {
    name: String,
    /// Attributes (`@name`) and child elements in document order.
    fields: Vec<(String, Value)>,
    text: String,
}

impl Element {
    fn into_value(self) -> Value {
        let text = self.text.trim();
        if self.fields.is_empty() {
            return match text {
                "" => Value::Null,
                text => Value::String(text.to_string()),
            };
        }
        // The XML writer spells arrays as `<item>` children.
        if text.is_empty() && self.fields.iter().all(|(name, _)| name == "item") {
            return Value::Array(self.fields.into_iter().map(|(_, value)| value).collect());
        }
        let text = (!text.is_empty()).then(|| ("#text".to_string(), Value::String(text.into())));
        group_repeated(self.fields.into_iter().chain(text))
    }
}

/// Collect named values into an object, turning names that occur more than once into lists.
fn group_repeated(fields: impl IntoIterator<Item = (String, Value)>) -> Value {
    let mut groups: Map<String, Value> = Map::new();
    for (name, value) in fields {
        if let Value::Array(values) = groups
            .entry(name)
            .or_insert_with(|| Value::Array(Vec::new()))
        {
            values.push(value);
        }
    }
    for group in groups.values_mut() {
        if let Value::Array(values) = group {
            if values.len() == 1 {
                *group = values.remove(0);
            }
        }
    }
    Value::Object(groups)
}

fn read_xml(text: &str, context: &mut Context) -> Result<Value, String> {
    use quick_xml::events::{BytesStart, Event};
    let error = |e: &dyn std::fmt::Display| format!("XML parse error: {e}");
    let open = |tag: &BytesStart| -> Result<Element, String> {
        let mut element = Element {
            name: String::from_utf8_lossy(tag.name().as_ref()).into_owned(),
            ..Element::default()
        };
        for attribute in tag.attributes() {
            let attribute = attribute.map_err(|e| error(&e))?;
            let name = String::from_utf8_lossy(attribute.key.as_ref()).into_owned();
            let value = attribute.unescape_value().map_err(|e| error(&e))?;
            element
                .fields
                .push((format!("@{name}"), Value::String(value.into_owned())));
        }
        Ok(element)
    };

    let mut reader = quick_xml::Reader::from_str(text);
    let mut stack: Vec<Element> = Vec::new();
    let mut root = None;
    loop {
        context.check()?;
        let closed = match reader.read_event().map_err(|e| error(&e))? {
            Event::Start(tag) => {
                if stack.len() >= MAX_DEPTH {
                    return Err("Structured data exceeds 64 nesting levels".into());
                }
                stack.push(open(&tag)?);
                None
            }
            Event::Empty(tag) => Some(open(&tag)?),
            Event::End(_) => stack.pop(),
            Event::Text(content) => {
                let content = content.unescape().map_err(|e| error(&e))?;
                match stack.last_mut() {
                    Some(element) => element.text.push_str(&content),
                    None if content.trim().is_empty() => (),
                    None => return Err("XML parse error: text outside the root element".into()),
                }
                None
            }
            Event::CData(content) => {
                if let Some(element) = stack.last_mut() {
                    element.text.push_str(&String::from_utf8_lossy(&content));
                }
                None
            }
            Event::Eof => break,
            Event::Comment(_) | Event::Decl(_) | Event::PI(_) | Event::DocType(_) => None,
        };
        if let Some(element) = closed {
            match stack.last_mut() {
                Some(parent) => {
                    let name = element.name.clone();
                    parent.fields.push((name, element.into_value()));
                }
                None if root.is_some() => {
                    return Err("XML parse error: more than one root element".into())
                }
                None => root = Some(element.into_value()),
            }
        }
    }
    if let Some(element) = stack.last() {
        return Err(format!("XML parse error: <{}> is not closed", element.name));
    }
    root.ok_or_else(|| "XML parse error: no root element".into())
}

fn value_to_xml(value: &Value) -> Result<String, String> {
    let mut xml = String::from("<?xml version=\"1.0\" encoding=\"UTF-8\"?>\n");
    push_xml_element("root", value, 0, &mut xml)?;
    Ok(xml)
}

fn push_xml_element(
    tag: &str,
    value: &Value,
    depth: usize,
    xml: &mut String,
) -> Result<(), String> {
    let indent = "  ".repeat(depth);
    xml.push_str(&format!("{indent}<{tag}>"));
    match value {
        Value::Object(map) => {
            xml.push('\n');
            let mut tags = HashSet::new();
            for (key, value) in map {
                let tag = xml_tag(key);
                if !tags.insert(tag.clone()) {
                    return Err(format!(
                        "XML field names are ambiguous after normalization: {tag}"
                    ));
                }
                push_xml_element(&tag, value, depth + 1, xml)?;
            }
            xml.push_str(&indent);
        }
        Value::Array(items) => {
            xml.push('\n');
            for item in items {
                push_xml_element("item", item, depth + 1, xml)?;
            }
            xml.push_str(&indent);
        }
        Value::String(text) => {
            let forbidden = |c: char| {
                (c < ' ' && !matches!(c, '\t' | '\n' | '\r'))
                    || matches!(c, '\u{fffe}' | '\u{ffff}')
            };
            if text.contains(forbidden) {
                return Err("Text contains characters forbidden in XML 1.0".into());
            }
            xml.push_str(&quick_xml::escape::escape(text.as_str()));
        }
        Value::Null => (),
        scalar => xml.push_str(&scalar.to_string()),
    }
    xml.push_str(&format!("</{tag}>\n"));
    Ok(())
}

/// Turn a field name into a valid XML 1.0 element name, keeping non-English letters.
fn xml_tag(name: &str) -> String {
    let is_start = |c: char| {
        matches!(c, 'A'..='Z' | '_' | 'a'..='z'
            | '\u{C0}'..='\u{D6}' | '\u{D8}'..='\u{F6}' | '\u{F8}'..='\u{2FF}'
            | '\u{370}'..='\u{37D}' | '\u{37F}'..='\u{1FFF}' | '\u{200C}'..='\u{200D}'
            | '\u{2070}'..='\u{218F}' | '\u{2C00}'..='\u{2FEF}' | '\u{3001}'..='\u{D7FF}'
            | '\u{F900}'..='\u{FDCF}' | '\u{FDF0}'..='\u{FFFD}' | '\u{10000}'..='\u{EFFFF}')
    };
    let is_name = |c: char| {
        is_start(c)
            || matches!(c, '-' | '.' | '0'..='9' | '\u{B7}' | '\u{300}'..='\u{36F}' | '\u{203F}'..='\u{2040}')
    };
    let tag: String = name.chars().filter(|c| is_name(*c)).collect();
    match tag.chars().next() {
        None => "item".into(),
        Some(first) if is_start(first) => tag,
        Some(_) => format!("item_{tag}"),
    }
}

// --- SQL and SQLite --------------------------------------------------------------------

fn table_to_sql(table: &Table<String>, input: &Path, context: &Context) -> Result<String, String> {
    let identifier = |name: &str| {
        name.chars()
            .map(|c| {
                if c.is_alphanumeric() || c == '_' {
                    c
                } else {
                    '_'
                }
            })
            .collect::<String>()
    };
    let stem = input.file_stem().and_then(|stem| stem.to_str());
    let name = identifier(stem.unwrap_or("imported_table"));
    let mut seen = HashSet::new();
    let mut columns = Vec::new();
    for header in &table.headers {
        let column = identifier(header);
        if !seen.insert(column.to_lowercase()) {
            return Err("CSV column names collide after SQL identifier normalization".into());
        }
        columns.push(format!("  \"{column}\" TEXT"));
    }
    let mut sql = format!(
        "CREATE TABLE IF NOT EXISTS \"{name}\" (\n{}\n);\n\n",
        columns.join(",\n")
    );
    for row in &table.rows {
        context.check()?;
        let values: Vec<String> = row
            .iter()
            .map(|cell| match cell.as_str() {
                "" => "NULL".into(),
                text => format!("'{}'", text.replace('\'', "''")),
            })
            .collect();
        sql.push_str(&format!(
            "INSERT INTO \"{name}\" VALUES ({});\n",
            values.join(", ")
        ));
    }
    Ok(sql)
}

fn read_sqlite(input: &Path, context: &mut Context) -> Result<Value, String> {
    use rusqlite::types::ValueRef;
    let error = |e: rusqlite::Error| format!("SQL error: {e}");
    let connection = Connection::open_with_flags(input, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|e| format!("Failed to open SQLite: {e}"))?;
    connection
        .execute_batch("PRAGMA trusted_schema=OFF; PRAGMA query_only=ON;")
        .map_err(error)?;
    let tables = connection
        .prepare(
            "SELECT name FROM sqlite_master WHERE type='table' AND substr(name, 1, 7) <> 'sqlite_'",
        )
        .and_then(|mut statement| {
            statement
                .query_map([], |row| row.get::<_, String>(0))?
                .collect::<Result<Vec<_>, _>>()
        })
        .map_err(error)?;

    let mut database = Map::new();
    for table in tables {
        let query = format!("SELECT * FROM \"{}\"", table.replace('"', "\"\""));
        let mut statement = connection.prepare(&query).map_err(error)?;
        let columns: Vec<String> = statement
            .column_names()
            .into_iter()
            .map(str::to_owned)
            .collect();
        let mut records = Vec::new();
        let mut rows = statement.query([]).map_err(error)?;
        while let Some(row) = rows.next().map_err(error)? {
            context.check()?;
            let mut record = Map::new();
            for (i, column) in columns.iter().enumerate() {
                let value = match row.get_ref(i).map_err(error)? {
                    ValueRef::Null => Value::Null,
                    ValueRef::Integer(integer) => Value::Number(integer.into()),
                    ValueRef::Real(real) => {
                        Number::from_f64(real).map_or(Value::Null, Value::Number)
                    }
                    ValueRef::Text(text) => Value::String(String::from_utf8_lossy(text).into()),
                    ValueRef::Blob(blob) => Value::String(base64::encode(blob)),
                };
                record.insert(column.clone(), value);
            }
            records.push(Value::Object(record));
        }
        database.insert(table, Value::Array(records));
    }
    Ok(Value::Object(database))
}

// --- Logs ------------------------------------------------------------------------------

fn read_log(text: &str, context: &mut Context) -> Result<Value, String> {
    let regex = |pattern| regex::Regex::new(pattern).map_err(|e| e.to_string());
    let timestamp = regex(
        r"(\d{4}-\d{2}-\d{2}[T ]\d{2}:\d{2}:\d{2}(?:[.,]\d+)?(?:Z|[+-]\d{2}:?\d{2})?)\]?[\s:|-]*(.*)",
    )?;
    let level = regex(
        r"(?i)^[\[<(]?(trace|debug|verbose|info|information|notice|warn|warning|error|err|severe|critical|crit|fatal|alert|emerg|emergency|panic)\b[\]>)]?[\s:|-]*(.*)",
    )?;
    let mut entries = Vec::new();
    for line in text.lines().filter(|line| !line.trim().is_empty()) {
        context.check()?;
        let mut entry = Map::new();
        entry.insert("raw".into(), Value::String(line.into()));
        if let Some(parts) = timestamp.captures(line) {
            entry.insert("timestamp".into(), Value::String(parts[1].into()));
            let mut message = parts[2].to_string();
            if let Some(parts) = level.captures(&parts[2]) {
                entry.insert("level".into(), Value::String(parts[1].into()));
                message = parts[2].to_string();
            }
            entry.insert("message".into(), Value::String(message));
        }
        entries.push(Value::Object(entry));
    }
    Ok(Value::Array(entries))
}

// --- iCalendar -------------------------------------------------------------------------

#[derive(Default)]
struct Component {
    name: String,
    properties: Vec<(String, Value, Map<String, Value>)>,
    children: Vec<(String, Value)>,
}

impl Component {
    fn into_value(self) -> Value {
        let mut parameters: Map<String, Value> = Map::new();
        for (name, _, _) in self.properties.iter().filter(|(_, _, p)| !p.is_empty()) {
            // Repeated properties such as attendees need their parameters in the same order.
            let all = self.properties.iter().filter(|(other, _, _)| other == name);
            let mut all: Vec<Value> = all.map(|(_, _, p)| Value::Object(p.clone())).collect();
            let value = match all.len() {
                1 => all.remove(0),
                _ => Value::Array(all),
            };
            parameters.entry(format!("{name}_params")).or_insert(value);
        }
        let values = self
            .properties
            .into_iter()
            .map(|(name, value, _)| (name, value));
        let mut component = match group_repeated(values) {
            Value::Object(map) => map,
            _ => Map::new(),
        };
        component.extend(parameters);
        for (name, child) in self.children {
            if let Value::Array(children) = component
                .entry(name)
                .or_insert_with(|| Value::Array(Vec::new()))
            {
                children.push(child);
            }
        }
        Value::Object(component)
    }
}

/// Split `DTSTART;TZID="Europe/Istanbul":20250101T090000`, ignoring separators in quotes.
fn split_content_line(line: &str) -> Option<(Vec<&str>, &str)> {
    let (mut quoted, mut start, mut head) = (false, 0, Vec::new());
    for (i, c) in line.char_indices() {
        match c {
            '"' => quoted = !quoted,
            ';' | ':' if !quoted => {
                head.push(&line[start..i]);
                start = i + 1;
                if c == ':' {
                    return Some((head, &line[start..]));
                }
            }
            _ => (),
        }
    }
    None
}

fn unescape_calendar_text(text: &str) -> String {
    let mut result = String::with_capacity(text.len());
    let mut characters = text.chars();
    while let Some(c) = characters.next() {
        match (c, c == '\\') {
            (_, true) => match characters.next() {
                Some('n' | 'N') => result.push('\n'),
                Some(escaped @ (',' | ';' | '\\')) => result.push(escaped),
                Some(other) => result.extend(['\\', other]),
                None => result.push('\\'),
            },
            (c, false) => result.push(c),
        }
    }
    result
}

fn read_ics(text: &str, context: &mut Context) -> Result<Value, String> {
    // Long lines are folded: a line that starts with a blank continues the previous one.
    let mut lines: Vec<String> = Vec::new();
    for line in text.lines() {
        match (line.strip_prefix([' ', '\t']), lines.last_mut()) {
            (Some(rest), Some(previous)) => previous.push_str(rest),
            _ => lines.push(line.to_string()),
        }
    }
    let mut stack: Vec<Component> = Vec::new();
    let mut entries = Vec::new();
    for line in lines.iter().map(|line| line.trim_end()) {
        context.check()?;
        let Some((head, value)) = split_content_line(line) else {
            continue;
        };
        let name = head[0].trim().to_lowercase();
        match name.as_str() {
            "begin" if stack.len() >= MAX_DEPTH => {
                return Err("Structured data exceeds 64 nesting levels".into())
            }
            "begin" => stack.push(Component {
                name: value.trim().to_lowercase(),
                ..Component::default()
            }),
            "end" => {
                let component = stack
                    .pop()
                    .filter(|component| component.name.eq_ignore_ascii_case(value.trim()))
                    .ok_or_else(|| format!("Calendar structure is damaged at \"{line}\""))?;
                let name = component.name.clone();
                match stack.last_mut() {
                    Some(parent) if parent.name != "vcalendar" => {
                        parent.children.push((name, component.into_value()));
                    }
                    // Time zone definitions and the calendar itself are not entries.
                    _ if matches!(name.as_str(), "vcalendar" | "vtimezone") => (),
                    _ => {
                        let mut entry = Map::new();
                        entry.insert("component".into(), Value::String(name));
                        if let Value::Object(fields) = component.into_value() {
                            entry.extend(fields);
                        }
                        entries.push(Value::Object(entry));
                    }
                }
            }
            _ => {
                if let Some(component) = stack.last_mut() {
                    let parameters = head[1..].iter().filter_map(|parameter| {
                        let (name, value) = parameter.split_once('=')?;
                        let value = Value::String(value.trim_matches('"').into());
                        Some((name.to_lowercase(), value))
                    });
                    component.properties.push((
                        name,
                        Value::String(unescape_calendar_text(value)),
                        parameters.collect(),
                    ));
                }
            }
        }
    }
    if let Some(component) = stack.last() {
        return Err(format!(
            "Calendar ends before END:{}",
            component.name.to_uppercase()
        ));
    }
    Ok(Value::Array(entries))
}

// --- BibTeX ----------------------------------------------------------------------------

/// BibTeX values nest braces, so entries need a scanner rather than patterns.
struct BibScanner<'a> {
    text: &'a str,
    position: usize,
    macros: HashMap<String, String>,
}

impl<'a> BibScanner<'a> {
    fn rest(&self) -> &'a str {
        &self.text[self.position..]
    }
    fn peek(&mut self) -> Option<char> {
        self.position = self.text.len() - self.rest().trim_start().len();
        self.rest().chars().next()
    }
    fn accept(&mut self, expected: char) -> bool {
        let found = self.peek() == Some(expected);
        if found {
            self.position += expected.len_utf8();
        }
        found
    }
    fn take_while(&mut self, accept: impl Fn(char) -> bool) -> &'a str {
        self.peek();
        let rest = self.rest();
        let end = rest.find(|c| !accept(c)).unwrap_or(rest.len());
        self.position += end;
        &rest[..end]
    }
    fn identifier(&mut self) -> &'a str {
        self.take_while(|c| {
            !c.is_whitespace() && !matches!(c, '{' | '}' | '(' | ')' | ',' | '=' | '#' | '"' | '@')
        })
    }
    /// Text up to an unnested `end`, which is consumed.
    fn until(&mut self, end: char) -> Result<&'a str, String> {
        let (start, mut depth) = (self.position, 0usize);
        for (i, c) in self.rest().char_indices() {
            if c == end && depth == 0 {
                self.position = start + i + c.len_utf8();
                return Ok(&self.text[start..start + i]);
            }
            match c {
                '{' => depth += 1,
                '}' if depth == 0 => break,
                '}' => depth -= 1,
                _ => (),
            }
        }
        Err("braces are not balanced".into())
    }
    fn value(&mut self) -> Result<String, String> {
        let mut value = String::new();
        loop {
            match self.peek() {
                Some('{') => {
                    self.position += 1;
                    value.push_str(self.until('}')?);
                }
                Some('"') => {
                    self.position += 1;
                    value.push_str(self.until('"')?);
                }
                _ => {
                    let name = self.identifier();
                    if name.is_empty() {
                        return Err("a field has no value".into());
                    }
                    match self.macros.get(&name.to_lowercase()) {
                        Some(text) => value.push_str(text),
                        None => value.push_str(name),
                    }
                }
            }
            if !self.accept('#') {
                break;
            }
        }
        let value = value.split_whitespace().collect::<Vec<_>>().join(" ");
        Ok(strip_protective_braces(&value).to_string())
    }
}

/// `{{The Title}}` only protects capitals; the braces are not part of the title.
fn strip_protective_braces(value: &str) -> &str {
    let Some(inner) = value.strip_prefix('{').and_then(|v| v.strip_suffix('}')) else {
        return value;
    };
    let mut depth = 0usize;
    for c in inner.chars() {
        match c {
            '{' => depth += 1,
            '}' if depth == 0 => return value,
            '}' => depth -= 1,
            _ => (),
        }
    }
    strip_protective_braces(inner)
}

fn read_bibtex(text: &str, context: &mut Context) -> Result<Value, String> {
    let mut scanner = BibScanner {
        text,
        position: 0,
        macros: HashMap::new(),
    };
    let mut entries = Vec::new();
    // Anything outside an entry is a comment by definition.
    while let Some(offset) = scanner.rest().find('@') {
        context.check()?;
        scanner.position += offset + 1;
        let kind = scanner.identifier().to_string();
        let close = match scanner.peek() {
            Some('{') if !kind.is_empty() => '}',
            Some('(') if !kind.is_empty() => ')',
            _ => continue,
        };
        scanner.position += 1;
        if kind.eq_ignore_ascii_case("comment") || kind.eq_ignore_ascii_case("preamble") {
            // Comments are free text, so an unbalanced one is not an error.
            let _ = scanner.until(close);
            continue;
        }
        let is_macro = kind.eq_ignore_ascii_case("string");
        let id = if is_macro {
            String::new()
        } else {
            let id = scanner.take_while(|c| c != ',' && c != close);
            id.trim().to_string()
        };
        let fail = |reason: String| format!("BibTeX parse error in @{kind} {id}: {reason}");
        let mut entry = Map::new();
        entry.insert("type".into(), Value::String(kind.clone()));
        entry.insert("id".into(), Value::String(id.clone()));
        loop {
            while scanner.accept(',') {}
            if scanner.accept(close) {
                break;
            }
            let name = scanner.identifier().to_lowercase();
            if name.is_empty() || !scanner.accept('=') {
                return Err(fail("expected `name = value`".into()));
            }
            let value = scanner.value().map_err(&fail)?;
            if is_macro {
                scanner.macros.insert(name, value);
                continue;
            }
            // `type` and `id` name the entry itself; theses and reports also have a type field.
            let key = match name.as_str() {
                "type" | "id" => format!("{name}_field"),
                _ => name,
            };
            if entry.contains_key(&key) {
                context.warn(format!("Repeated field \"{key}\" in {id} was ignored."));
            } else {
                entry.insert(key, Value::String(value));
            }
        }
        if !is_macro {
            entries.push(Value::Object(entry));
        }
    }
    Ok(Value::Array(entries))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn run_bytes(content: &[u8], from: &str, to: &str) -> Result<(Vec<u8>, Vec<String>), String> {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join(format!("user-table.{from}"));
        let output = dir.path().join(format!("out.{to}"));
        fs::write(&input, content).unwrap();
        let warnings = convert(&input, &output, from, to, None)?;
        Ok((fs::read(output).unwrap(), warnings))
    }
    fn run(content: &str, from: &str, to: &str) -> String {
        String::from_utf8(run_bytes(content.as_bytes(), from, to).unwrap().0).unwrap()
    }
    fn to_json(content: &str, from: &str) -> Value {
        serde_json::from_str(&run(content, from, "json")).unwrap()
    }
    fn fails(content: &str, from: &str, to: &str) -> String {
        run_bytes(content.as_bytes(), from, to).unwrap_err()
    }

    #[test]
    fn csv_values_are_typed_only_when_unmistakable() {
        let csv = "name,age,active,score,phone,code,big,sci,space\n\
                   Alice,30,true,98.5,+905551112233,007,12345678901234567890,1e5, 5\n\
                   Bob,-4,FALSE,,,,,nan,inf\n";
        assert_eq!(
            to_json(csv, "csv"),
            json!([
                {"name": "Alice", "age": 30, "active": true, "score": 98.5,
                 "phone": "+905551112233", "code": "007", "big": "12345678901234567890",
                 "sci": "1e5", "space": " 5"},
                {"name": "Bob", "age": -4, "active": false, "score": null, "phone": null,
                 "code": null, "big": null, "sci": "nan", "space": "inf"}
            ])
        );
    }

    #[test]
    fn column_order_survives_every_writer() {
        let csv = "zeta,alpha,mid\n1,2,3\n";
        assert_eq!(run(csv, "csv", "json").find("zeta"), Some(11));
        assert_eq!(run(csv, "csv", "yaml"), "- zeta: 1\n  alpha: 2\n  mid: 3\n");
        assert_eq!(
            run(r#"[{"z":1,"a":2},{"a":3,"new":4}]"#, "json", "csv"),
            "z,a,new\n1,2,\n,3,4\n"
        );
    }

    #[test]
    fn regional_spreadsheet_exports_are_read() {
        let expected = json!([{"şehir": "İzmir", "fiyat": "1,5"}]);
        assert_eq!(to_json("şehir;fiyat\r\nİzmir;1,5\r\n", "csv"), expected);
        assert_eq!(
            to_json("sep=;\r\nşehir;fiyat\r\nİzmir;1,5\r\n", "csv"),
            expected
        );
        assert_eq!(
            to_json("\u{feff}şehir\tfiyat\nİzmir\t1,5\n", "csv"),
            expected
        );
        assert_eq!(to_json("şehir\tfiyat\nİzmir\t1,5\n", "tsv"), expected);

        let (json, warnings) = run_bytes(b"\xFEehir;fiyat\n\xDDzmir;1,5\n", "csv", "json").unwrap();
        assert_eq!(serde_json::from_slice::<Value>(&json).unwrap(), expected);
        assert!(warnings[0].contains("windows-1254"));

        // A quoted separator is content, and one column is not a reason to guess.
        assert_eq!(
            to_json("a,b\n\"x;y\",1\n", "csv"),
            json!([{"a": "x;y", "b": 1}])
        );
        assert_eq!(to_json("note\nhello\n", "csv"), json!([{"note": "hello"}]));
    }

    #[test]
    fn unused_csv_columns_are_dropped_but_unnamed_data_is_an_error() {
        assert_eq!(to_json("a,b,\n1,2,\n", "csv"), json!([{"a": 1, "b": 2}]));
        assert!(fails("a,b,\n1,2,3\n", "csv", "json").contains("column names"));
        assert!(fails("a,a\n1,2\n", "csv", "json").contains("duplicate"));
    }

    #[test]
    fn formulas_are_neutralized_without_altering_numbers() {
        let json = r#"[{"a":-5,"b":"-5.5","c":"=1+1","d":"-1+2","e":"@x","f":"+90555"}]"#;
        assert_eq!(
            run(json, "json", "csv"),
            "a,b,c,d,e,f\n-5,-5.5,'=1+1,'-1+2,'@x,+90555\n"
        );
    }

    #[test]
    fn records_inside_a_wrapper_become_rows() {
        assert_eq!(
            run("[[items]]\nb = 1\na = \"x\"\n", "toml", "csv"),
            "b,a\n1,x\n"
        );
        let xml =
            "<orders><order id=\"1\"><t>5</t></order><order id=\"2\"><t>6</t></order></orders>";
        assert_eq!(run(xml, "xml", "csv"), "id,t\n1,5\n2,6\n");
        assert_eq!(
            run("<r><order><t>5</t></order></r>", "xml", "csv"),
            "t\n5\n"
        );
        assert_eq!(
            run(r#"{"a":1,"b":[1,2]}"#, "json", "csv"),
            "a,b\n1,\"[1,2]\"\n"
        );

        let wrapped = br#"{"count": 1, "rows": [{"a": 1}]}"#;
        let (csv, warnings) = run_bytes(wrapped, "json", "csv").unwrap();
        assert_eq!(csv, b"a\n1\n");
        assert!(warnings[0].contains("\"rows\""));

        assert!(fails(r#"{"x":[{"a":1}],"y":[{"b":1}]}"#, "json", "csv").contains("several tables"));
        for input in ["\"\"", "[]", "{}", "[1,2]", r#"[{"ok":1},3]"#] {
            assert!(fails(input, "json", "csv").contains("Tabular"), "{input}");
        }
    }

    #[test]
    fn xml_keeps_repeated_elements_attributes_and_mixed_text() {
        let xml = r#"<?xml version="1.0"?><!DOCTYPE library>
            <library open="yes">
              <book id="1"><title>Kürk &amp; Madonna</title><tag>a</tag><tag>b</tag></book>
              <note lang="tr">hello <b>big</b></note><empty/><raw><![CDATA[<x>]]></raw>
            </library>"#;
        assert_eq!(
            to_json(xml, "xml"),
            json!({
                "@open": "yes",
                "book": {"@id": "1", "title": "Kürk & Madonna", "tag": ["a", "b"]},
                "note": {"@lang": "tr", "b": "big", "#text": "hello"},
                "empty": null,
                "raw": "<x>"
            })
        );
        for broken in ["", "<a>", "<a></b>", "<a/><b/>", "x<a/>", "<a>&custom;</a>"] {
            assert!(fails(broken, "xml", "json").contains("XML"), "{broken}");
        }
    }

    #[test]
    fn xml_output_reads_back_and_allows_turkish_names() {
        let source = json!({"şehir adı": "İzmir & <x>", "123": [1, 2], "list": [{"a": " "}]});
        let xml = run(&source.to_string(), "json", "xml");
        assert!(
            xml.contains("<şehiradı>İzmir &amp; &lt;x&gt;</şehiradı>"),
            "{xml}"
        );
        assert!(xml.contains("<item>1</item>"), "{xml}");
        assert_eq!(
            to_json(&xml, "xml"),
            json!({"şehiradı": "İzmir & <x>", "item_123": ["1", "2"], "list": [{"a": null}]})
        );
        assert!(fails(r#"{"a b":1,"ab":2}"#, "json", "xml").contains("ambiguous"));
        assert!(fails("{\"a\":\"\\u0001\"}", "json", "xml").contains("forbidden"));
    }

    #[test]
    fn toml_handles_nulls_dates_and_table_order() {
        let (toml, warnings) = run_bytes(b"b,a\n1,\n", "csv", "toml").unwrap();
        assert_eq!(toml, b"[[items]]\nb = 1\n");
        assert!(warnings[0].contains("TOML has no null"));
        assert_eq!(
            to_json("when = 2024-05-01T10:00:00Z\nday = 2024-05-01\n", "toml"),
            json!({"when": "2024-05-01T10:00:00Z", "day": "2024-05-01"})
        );
        // A plain value after a table must not end up inside that table.
        let toml = run(r#"{"t":{"x":1},"y":2,"l":[{"z":1}],"w":3}"#, "json", "toml");
        assert_eq!(
            to_json(&toml, "toml"),
            json!({"t": {"x": 1}, "y": 2, "l": [{"z": 1}], "w": 3})
        );
    }

    #[test]
    fn yaml_keys_merges_and_documents_are_supported() {
        let yaml = "base: &b {x: 1}\nitem:\n  <<: *b\n  y: 2\n8080: port\ntrue: yes\n";
        assert_eq!(
            to_json(yaml, "yaml"),
            json!({"base": {"x": 1}, "item": {"x": 1, "y": 2}, "8080": "port", "true": "yes"})
        );
        let (json, warnings) = run_bytes(b"a: 1\n---\na: 2\n---\n", "yaml", "json").unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&json).unwrap(),
            json!([{"a": 1}, {"a": 2}])
        );
        assert!(warnings[0].contains("2 YAML documents"));
        assert!(fails("", "yaml", "json").contains("no data"));
    }

    #[test]
    fn xlsx_keeps_dates_integers_order_and_blanks() {
        use rust_xlsxwriter::{ExcelDateTime, Format};
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("in.xlsx"), dir.path().join("out.json"));
        let mut workbook = Workbook::new();
        let sheet = workbook.add_worksheet();
        for (column, name) in ["when", "day", "time", "count", "price", "blank"]
            .iter()
            .enumerate()
        {
            sheet.write_string(0, column as u16, *name).unwrap();
        }
        let day = || ExcelDateTime::from_ymd(2024, 5, 1).unwrap();
        for (column, date, format) in [
            (0, day().and_hms(9, 30, 15).unwrap(), "yyyy-mm-dd hh:mm:ss"),
            (1, day(), "yyyy-mm-dd"),
            (2, ExcelDateTime::from_hms(7, 45, 0).unwrap(), "hh:mm"),
        ] {
            let format = Format::new().set_num_format(format);
            sheet
                .write_datetime_with_format(2, column, &date, &format)
                .unwrap();
        }
        sheet.write_number(2, 3, 42.0).unwrap();
        sheet.write_number(2, 4, 9.99).unwrap();
        workbook.save(&input).unwrap();

        convert(&input, &output, "xlsx", "json", None).unwrap();
        let json = fs::read_to_string(&output).unwrap();
        assert_eq!(
            serde_json::from_str::<Value>(&json).unwrap(),
            json!([{"when": "2024-05-01T09:30:15", "day": "2024-05-01", "time": "07:45:00",
                    "count": 42, "price": 9.99, "blank": null}])
        );

        let (xlsx, _) = run_bytes(br#"[{"z":null,"a":"007","b":-1.5}]"#, "json", "xlsx").unwrap();
        fs::write(&input, xlsx).unwrap();
        convert(&input, &output, "xlsx", "csv", None).unwrap();
        assert_eq!(fs::read_to_string(&output).unwrap(), "z,a,b\n,007,-1.5\n");
    }

    #[test]
    fn sql_identifiers_and_values_are_escaped() {
        let sql = run("id,user name\n1,O'Connor\n2,\n", "csv", "sql");
        assert!(sql.contains("CREATE TABLE IF NOT EXISTS \"user_table\""));
        assert!(sql.contains("  \"id\" TEXT,\n  \"user_name\" TEXT\n);"));
        assert!(sql.contains("VALUES ('1', 'O''Connor');"));
        assert!(sql.contains("VALUES ('2', NULL);"));
        assert!(fails("a b,a_b\n1,2\n", "csv", "sql").contains("collide"));
    }

    #[test]
    fn sqlite_exports_user_tables_only() {
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("in.db"), dir.path().join("out.json"));
        Connection::open(&input)
            .unwrap()
            .execute_batch(
                "CREATE TABLE notes(id INTEGER PRIMARY KEY AUTOINCREMENT, body TEXT, raw BLOB);
                 INSERT INTO notes(body, raw) VALUES ('hi', x'0102'), (NULL, NULL);",
            )
            .unwrap();
        convert(&input, &output, "db", "json", None).unwrap();
        assert_eq!(
            serde_json::from_slice::<Value>(&fs::read(&output).unwrap()).unwrap(),
            json!({"notes": [{"id": 1, "body": "hi", "raw": "AQI="},
                             {"id": 2, "body": null, "raw": null}]})
        );
    }

    #[test]
    fn log_lines_keep_unrecognized_text() {
        let log = "2024-01-02 03:04:05 ERROR disk full\n\
                   [2024-01-02T03:04:05.678Z] [info] ready\n\
                   2024-01-02 03:04:05 Server started\n\
                   \n   at stack.frame\n";
        let entries = to_json(log, "log");
        assert_eq!(entries[0]["level"], "ERROR");
        assert_eq!(entries[0]["message"], "disk full");
        assert_eq!(entries[1]["timestamp"], "2024-01-02T03:04:05.678Z");
        assert_eq!(entries[1]["level"], "info");
        assert_eq!(entries[1]["message"], "ready");
        assert_eq!(entries[2]["message"], "Server started");
        assert!(entries[2].get("level").is_none());
        assert_eq!(entries[3], json!({"raw": "   at stack.frame"}));
    }

    #[test]
    fn calendars_keep_folded_repeated_and_nested_content() {
        let ics = "BEGIN:VCALENDAR\r\nVERSION:2.0\r\n\
            BEGIN:VTIMEZONE\r\nTZID:Europe/Istanbul\r\nEND:VTIMEZONE\r\n\
            BEGIN:VEVENT\r\n\
            DTSTART;TZID=\"Europe/Istanbul\":20250101T090000\r\n\
            SUMMARY:A long\r\n  title\\, with\\nescapes\r\n\
            ATTENDEE;CN=\"Ada: L\":mailto:a@example.com\r\n\
            ATTENDEE:mailto:b@example.com\r\n\
            BEGIN:VALARM\r\nDTSTART:wrong\r\nEND:VALARM\r\n\
            END:VEVENT\r\n\
            BEGIN:VTODO\r\nSUMMARY:Task\r\nEND:VTODO\r\nEND:VCALENDAR\r\n";
        assert_eq!(
            to_json(ics, "ics"),
            json!([
                {
                    "component": "vevent",
                    "dtstart": "20250101T090000",
                    "summary": "A long title, with\nescapes",
                    "attendee": ["mailto:a@example.com", "mailto:b@example.com"],
                    "dtstart_params": {"tzid": "Europe/Istanbul"},
                    "attendee_params": [{"cn": "Ada: L"}, {}],
                    "valarm": [{"dtstart": "wrong"}]
                },
                {"component": "vtodo", "summary": "Task"}
            ])
        );
        assert!(fails("BEGIN:VEVENT\nSUMMARY:x\n", "ics", "json").contains("END:VEVENT"));
        assert!(fails("BEGIN:VEVENT\nEND:VTODO\n", "ics", "json").contains("damaged"));
    }

    #[test]
    fn bibtex_entries_keep_every_field() {
        let bib = r#"Free text with user@example.com is a comment.
            @string{ acm = "ACM Press" }
            @comment{ ignored { nested } }
            @article{knuth84,
              author = {Donald E. Knuth and {\"O}zg{\"u}r},
              title = {{The {TeX}book}},
              year = 1984, month = jan # "~1",
              publisher = acm,
            }
            @phdthesis(doe, type = "Ph.D. thesis", title = "A, b = c")"#;
        assert_eq!(
            to_json(bib, "bib"),
            json!([
                {"type": "article", "id": "knuth84",
                 "author": "Donald E. Knuth and {\\\"O}zg{\\\"u}r",
                 "title": "The {TeX}book", "year": "1984", "month": "jan~1",
                 "publisher": "ACM Press"},
                {"type": "phdthesis", "id": "doe", "type_field": "Ph.D. thesis",
                 "title": "A, b = c"}
            ])
        );
        assert!(fails("@book{x, title = {open}", "bib", "json").contains("@book x"));
    }

    #[test]
    fn cancelled_job_stops_before_writing() {
        let dir = tempfile::tempdir().unwrap();
        let (input, output) = (dir.path().join("in.csv"), dir.path().join("out.json"));
        fs::write(&input, "name\nAlice\n").unwrap();
        let (_sender, receiver) = tokio::sync::watch::channel(true);
        let error = convert(&input, &output, "csv", "json", Some(&receiver)).unwrap_err();
        assert_eq!(error, "Conversion cancelled");
        assert!(!output.exists());
    }

    #[test]
    fn excessive_nesting_is_rejected_in_every_format() {
        let deep = |open: &str, close: &str| open.repeat(100) + &close.repeat(100);
        assert!(fails(&deep("[", "]"), "json", "yaml").contains("64 nesting"));
        assert!(fails(&deep("<a>", "</a>"), "xml", "json").contains("64 nesting"));
        assert!(fails(&deep("[", "]"), "yaml", "json").contains("64 nesting"));
    }
}
