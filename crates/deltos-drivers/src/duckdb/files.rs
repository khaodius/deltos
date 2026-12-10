//! Data files opened through DuckDB: a CSV, TSV, Parquet or JSON file, a glob over such
//! files, or a folder of them. Each becomes a view in an in-memory database, so DuckDB
//! reads the file afresh on every query and never loads it whole.

use std::path::Path;

/// What a path given as the database names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Source {
    /// A private in-memory database.
    Memory,
    /// A DuckDB database file.
    Database(String),
    /// Data files, each a view named after it.
    Files(Vec<DataFile>),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct DataFile {
    pub view: String,
    pub path: String,
    pub format: Format,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Format {
    Csv,
    Parquet,
    Json,
}

impl Format {
    /// The format of a file, from its extension; a `.gz` or `.zst` ending is looked past.
    pub(super) fn of(path: &str) -> Option<Format> {
        let lower = path.to_ascii_lowercase();
        let lower = lower
            .strip_suffix(".gz")
            .or_else(|| lower.strip_suffix(".zst"))
            .unwrap_or(&lower);
        let ext = lower.rsplit_once('.').map(|(_, ext)| ext)?;
        match ext {
            "csv" | "tsv" | "tab" | "psv" => Some(Format::Csv),
            "parquet" | "pq" => Some(Format::Parquet),
            "json" | "jsonl" | "ndjson" | "geojson" => Some(Format::Json),
            _ => None,
        }
    }

    fn reader(self) -> &'static str {
        match self {
            Format::Csv => "read_csv",
            Format::Parquet => "read_parquet",
            Format::Json => "read_json",
        }
    }
}

/// The most files a folder opens as views. A folder holding more is better queried with
/// a glob.
pub(super) const MAX_FILES: usize = 500;

/// Reads what `path` names. Errors are messages for the person.
pub(super) fn source(path: &str) -> Result<Source, String> {
    let path = path.trim();
    if path.is_empty() || path == ":memory:" {
        return Ok(Source::Memory);
    }
    // A folder first: Spark and others write `events.parquet/` as a folder of parts.
    let as_path = Path::new(path);
    if as_path.is_dir() {
        let entries =
            std::fs::read_dir(as_path).map_err(|e| format!("Could not read {path}: {e}"))?;
        let mut files: Vec<(String, Format)> = entries
            .flatten()
            .filter(|e| e.file_type().is_ok_and(|t| t.is_file()))
            .filter_map(|e| {
                let full = e.path().to_string_lossy().into_owned();
                Format::of(&full).map(|format| (full, format))
            })
            .collect();
        if files.is_empty() {
            return Err(format!(
                "{path} holds no CSV, TSV, Parquet or JSON files to open."
            ));
        }
        if files.len() > MAX_FILES {
            return Err(format!(
                "{path} holds {} data files, more than the {MAX_FILES} Deltos opens from one folder. Open a glob such as {}/*.parquet instead.",
                files.len(),
                path.trim_end_matches(['/', '\\'])
            ));
        }
        files.sort_by(|a, b| a.0.cmp(&b.0));
        // Side files some systems leave next to data, such as macOS's `._name.csv`.
        files.retain(|(full, _)| {
            let name = full.rsplit(['/', '\\']).next().unwrap_or(full);
            !name.starts_with("._") && !name.starts_with('.')
        });
        let mut out: Vec<DataFile> = Vec::with_capacity(files.len());
        for (full, format) in files {
            let mut view = view_name(&full);
            let base = view.clone();
            let mut n = 2;
            while out.iter().any(|f| f.view.eq_ignore_ascii_case(&view)) {
                view = format!("{base}_{n}");
                n += 1;
            }
            out.push(DataFile {
                view,
                path: full,
                format,
            });
        }
        return Ok(Source::Files(out));
    }
    if let Some(format) = Format::of(path) {
        let is_glob = path.contains(['*', '?', '[']);
        if !is_glob && !Path::new(path).is_file() && !is_remote(path) {
            return Err(format!("There is no file at {path}."));
        }
        return Ok(Source::Files(vec![DataFile {
            view: view_name(path),
            path: path.to_string(),
            format,
        }]));
    }
    Ok(Source::Database(path.to_string()))
}

fn is_remote(path: &str) -> bool {
    let lower = path.to_ascii_lowercase();
    ["http://", "https://", "s3://", "gs://", "az://"]
        .iter()
        .any(|p| lower.starts_with(p))
}

/// The view name for a file: its name without the data extensions, so `sales.csv.gz`
/// becomes `sales`. A glob is named after what comes before its first wildcard.
pub(super) fn view_name(path: &str) -> String {
    let name = path.rsplit(['/', '\\']).next().unwrap_or(path);
    let mut name = name.to_string();
    if let Some(i) = name.find(['*', '?', '[']) {
        name.truncate(i);
    }
    loop {
        let lower = name.to_ascii_lowercase();
        let Some((stem, ext)) = lower.rsplit_once('.') else {
            break;
        };
        if matches!(
            ext,
            "gz" | "zst"
                | "csv"
                | "tsv"
                | "tab"
                | "psv"
                | "parquet"
                | "pq"
                | "json"
                | "jsonl"
                | "ndjson"
                | "geojson"
        ) {
            name.truncate(stem.len());
        } else {
            break;
        }
    }
    let name = name.trim_matches(|c: char| c == '_' || c == '-' || c == '.' || c.is_whitespace());
    if name.is_empty() {
        "data".to_string()
    } else {
        name.to_string()
    }
}

/// `CREATE VIEW` for a data file.
pub(super) fn view_sql(file: &DataFile) -> String {
    let mut sql = String::from("CREATE VIEW ");
    crate::sql::Dialect::Postgres.push_ident(&mut sql, &file.view);
    sql.push_str(" AS SELECT * FROM ");
    sql.push_str(file.format.reader());
    sql.push('(');
    crate::sql::Dialect::Postgres.push_string_literal(&mut sql, &file.path);
    sql.push(')');
    sql
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn knows_formats() {
        assert_eq!(Format::of("a.CSV"), Some(Format::Csv));
        assert_eq!(Format::of("a.tsv.gz"), Some(Format::Csv));
        assert_eq!(Format::of("/x/y.parquet"), Some(Format::Parquet));
        assert_eq!(Format::of("logs.ndjson"), Some(Format::Json));
        assert_eq!(Format::of("db.duckdb"), None);
        assert_eq!(Format::of("noext"), None);
    }

    #[test]
    fn names_views() {
        assert_eq!(view_name("/data/sales.csv.gz"), "sales");
        assert_eq!(view_name("C:\\data\\Orders 2024.parquet"), "Orders 2024");
        assert_eq!(view_name("/data/events_*.parquet"), "events");
        assert_eq!(view_name("/data/*.parquet"), "data");
    }

    #[test]
    fn quotes_paths_in_views() {
        let file = DataFile {
            view: "it's".into(),
            path: "/tmp/o'neil.csv".into(),
            format: Format::Csv,
        };
        assert_eq!(
            view_sql(&file),
            "CREATE VIEW \"it's\" AS SELECT * FROM read_csv('/tmp/o''neil.csv')"
        );
    }

    #[test]
    fn reads_sources() {
        assert_eq!(source(""), Ok(Source::Memory));
        assert_eq!(source(":memory:"), Ok(Source::Memory));
        assert_eq!(
            source("/no/such/app.duckdb"),
            Ok(Source::Database("/no/such/app.duckdb".into()))
        );
        assert!(source("/no/such/file.csv").is_err());
        assert!(matches!(source("/no/such/*.csv"), Ok(Source::Files(f)) if f.len() == 1));
        let dir =
            std::env::temp_dir().join(format!("deltos-duck-{}-parts.parquet", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        std::fs::write(dir.join("part-0.parquet"), "x").expect("write");
        assert!(matches!(source(&dir.to_string_lossy()), Ok(Source::Files(f)) if f.len() == 1));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn opens_folders() {
        let dir = std::env::temp_dir().join(format!("deltos-duck-folder-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("dir");
        for name in ["a.csv", "a.parquet", "b.json", "notes.txt", "._b.csv"] {
            std::fs::write(dir.join(name), "x").expect("write");
        }
        let Ok(Source::Files(files)) = source(&dir.to_string_lossy()) else {
            panic!("expected files");
        };
        let views: Vec<&str> = files.iter().map(|f| f.view.as_str()).collect();
        assert_eq!(views, ["a", "a_2", "b"]);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
