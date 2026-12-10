//! Rows of two tables or collections compared by key.
//!
//! Both sides are read in key order a page at a time and walked together, as a merge join
//! walks two sorted inputs: the smaller key is a row the other side lacks, equal keys are
//! the same row on both sides and are compared column by column. Nothing is kept but the
//! page each side is on, so a table of any size compares in the memory of two pages.
//!
//! The walk is right only if both sides come back in the order [`key_cmp`] gives, which
//! is the order databases use for numbers, UUIDs, ObjectIds, bytes and text under a binary
//! collation. Each side's keys are checked as they arrive; a side out of that order, as
//! text keys under a language collation can be, or a key that is not unique, stops the
//! comparison with an error rather than reporting differences that are not there.
//!
//! Columns are matched by name. A column on one side only is listed in the summary and
//! left out of the comparison, except for document databases, where a field a document
//! lacks is simply absent and compares as null.

use std::cmp::Ordering;
use std::collections::{BTreeSet, HashMap};
use std::sync::Arc;

use deltos_data::{
    BrowseRequest, Column, Connection, Error, ObjectRef, Result, Row, Sort, SortDirection, Value,
    ValueKind,
};
use futures::future::BoxFuture;

use crate::values::{common_kind, key_cmp, same_value};

/// Rows of one side, in key order, a page at a time.
pub trait RowSource: Send {
    /// The next page, or `None` after the last.
    fn next_page(&mut self) -> BoxFuture<'_, Result<Option<Page>>>;
}

#[derive(Debug, Clone, PartialEq)]
pub struct Page {
    pub columns: Arc<[Column]>,
    pub rows: Vec<Row>,
}

/// A table or collection read through [`Connection::browse`], ordered by the key and
/// paged by seeking past the last key read.
pub struct BrowseSource {
    conn: Arc<dyn Connection>,
    object: ObjectRef,
    request: BrowseRequest,
    done: bool,
}

impl std::fmt::Debug for BrowseSource {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("BrowseSource")
            .field("object", &self.object)
            .finish_non_exhaustive()
    }
}

impl BrowseSource {
    /// `filter` is a condition in the database's own language, applied as the table
    /// view's raw filter is.
    pub fn new(
        conn: Arc<dyn Connection>,
        object: ObjectRef,
        key: &[String],
        filter: Option<String>,
        page_rows: u32,
    ) -> Self {
        Self {
            conn,
            object,
            request: BrowseRequest {
                limit: page_rows.max(1),
                sort: key
                    .iter()
                    .map(|k| Sort {
                        column: k.clone(),
                        direction: SortDirection::Ascending,
                    })
                    .collect(),
                raw_where: filter.filter(|f| !f.trim().is_empty()),
                ..BrowseRequest::default()
            },
            done: false,
        }
    }
}

impl RowSource for BrowseSource {
    fn next_page(&mut self) -> BoxFuture<'_, Result<Option<Page>>> {
        Box::pin(async move {
            if self.done {
                return Ok(None);
            }
            let page = self.conn.browse(&self.object, &self.request).await?;
            self.request.offset += page.rows.len() as u64;
            self.request.seek_after = page.last_key.clone();
            self.done = !page.more || page.rows.is_empty();
            Ok(Some(Page {
                columns: page.columns,
                rows: page.rows,
            }))
        })
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DataDiffOptions {
    /// The columns that identify a row on both sides, usually the primary key.
    pub key: Vec<String>,
    /// Columns left out of the comparison, such as `updated_at`.
    pub ignore: Vec<String>,
    /// Fields a record lacks compare as null: for document databases.
    pub documents: bool,
}

/// One column that differs in a row both sides have.
#[derive(Debug, Clone, PartialEq)]
pub struct ColumnChange {
    pub column: String,
    /// The target's value.
    pub before: Value,
    /// The source's value.
    pub after: Value,
}

/// A cell of a reported row, with its column's kind, which literals need (an ObjectId
/// and a plain string are both text).
#[derive(Debug, Clone, PartialEq)]
pub struct Field {
    pub name: String,
    pub kind: ValueKind,
    pub value: Value,
}

/// A row that differs. The script that syncs the target inserts `Missing`, deletes
/// `Extra` and updates `Changed`.
#[derive(Debug, Clone, PartialEq)]
pub enum RowChange {
    /// In the source only. `values` is the source's row by column.
    Missing { key: Vec<Field>, values: Vec<Field> },
    /// In the target only.
    Extra { key: Vec<Field> },
    /// On both sides with different values. `values` is the source's whole row.
    Changed {
        key: Vec<Field>,
        changes: Vec<ColumnChange>,
        values: Vec<Field>,
    },
}

impl RowChange {
    pub fn key(&self) -> &[Field] {
        match self {
            RowChange::Missing { key, .. }
            | RowChange::Extra { key }
            | RowChange::Changed { key, .. } => key,
        }
    }
}

/// Counts so far, and which columns were compared.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct DataSummary {
    pub source_rows: u64,
    pub target_rows: u64,
    pub same: u64,
    pub changed: u64,
    /// Rows in the source only.
    pub missing: u64,
    /// Rows in the target only.
    pub extra: u64,
    /// Rows left out because a key column was null.
    pub null_keys: u64,
    pub compared: BTreeSet<String>,
    pub only_source: BTreeSet<String>,
    pub only_target: BTreeSet<String>,
}

impl DataSummary {
    pub fn differences(&self) -> u64 {
        self.changed + self.missing + self.extra
    }
}

/// How often `progress` hears from a comparison, in rows.
const PROGRESS_EVERY: u64 = 2048;

/// Compares `source`, the rows wanted, with `target`, the rows to change. Every
/// difference goes to `on_change` as it is found; `progress` hears the counts now and
/// then and stops the comparison by returning false, which ends it with
/// [`Error::Cancelled`].
pub async fn compare(
    source: &mut dyn RowSource,
    target: &mut dyn RowSource,
    options: &DataDiffOptions,
    on_change: &mut (dyn FnMut(RowChange) -> Result<()> + Send),
    progress: &mut (dyn FnMut(&DataSummary) -> bool + Send),
) -> Result<DataSummary> {
    if options.key.is_empty() {
        return Err(Error::Other(
            "Choose the key columns that identify a row on both sides.".into(),
        ));
    }
    let mut a = Cursor::new(source, "source", &options.key);
    let mut b = Cursor::new(target, "target", &options.key);
    let mut summary = DataSummary::default();
    let mut kinds: Option<Vec<ValueKind>> = None;
    let mut since_progress = 0u64;
    loop {
        let (ra, rb) = futures::join!(a.fill(), b.fill());
        summary.null_keys += ra? + rb?;
        let kinds = match &kinds {
            Some(k) => k.clone(),
            None if a.ready() && b.ready() => {
                let k: Vec<ValueKind> = options
                    .key
                    .iter()
                    .map(|name| common_kind(a.kind_of(name), b.kind_of(name)))
                    .collect();
                kinds = Some(k.clone());
                k
            }
            None => Vec::new(),
        };
        let order = match (a.head(), b.head()) {
            (None, None) => break,
            (Some(_), None) => Ordering::Less,
            (None, Some(_)) => Ordering::Greater,
            (Some(ka), Some(kb)) => cmp_keys(&ka, &kb, &kinds),
        };
        match order {
            Ordering::Less => {
                let values = a.current();
                let key = a.advance(&kinds)?;
                summary.missing += 1;
                summary.source_rows += 1;
                on_change(RowChange::Missing {
                    key: named(&options.key, &kinds, key),
                    values,
                })?;
            }
            Ordering::Greater => {
                let key = b.advance(&kinds)?;
                summary.extra += 1;
                summary.target_rows += 1;
                on_change(RowChange::Extra {
                    key: named(&options.key, &kinds, key),
                })?;
            }
            Ordering::Equal => {
                let changes = row_changes(&a, &b, options, &mut summary);
                let values = if changes.is_empty() {
                    Vec::new()
                } else {
                    a.current()
                };
                let key = a.advance(&kinds)?;
                b.advance(&kinds)?;
                summary.source_rows += 1;
                summary.target_rows += 1;
                if changes.is_empty() {
                    summary.same += 1;
                } else {
                    summary.changed += 1;
                    on_change(RowChange::Changed {
                        key: named(&options.key, &kinds, key),
                        changes,
                        values,
                    })?;
                }
            }
        }
        since_progress += 1;
        if since_progress >= PROGRESS_EVERY {
            since_progress = 0;
            if !progress(&summary) {
                return Err(Error::Cancelled);
            }
        }
    }
    progress(&summary);
    Ok(summary)
}

fn named(key: &[String], kinds: &[ValueKind], values: Vec<Value>) -> Vec<Field> {
    key.iter()
        .zip(values)
        .enumerate()
        .map(|(i, (name, value))| Field {
            name: name.clone(),
            kind: kinds.get(i).copied().unwrap_or_default(),
            value,
        })
        .collect()
}

fn cmp_keys(a: &[&Value], b: &[&Value], kinds: &[ValueKind]) -> Ordering {
    for (i, (x, y)) in a.iter().zip(b).enumerate() {
        let kind = kinds.get(i).copied().unwrap_or_default();
        match key_cmp(x, y, kind) {
            Ordering::Equal => continue,
            other => return other,
        }
    }
    Ordering::Equal
}

/// The columns of the rows at both heads that differ.
fn row_changes(
    a: &Cursor,
    b: &Cursor,
    options: &DataDiffOptions,
    summary: &mut DataSummary,
) -> Vec<ColumnChange> {
    let (Some(ra), Some(rb)) = (a.row(), b.row()) else {
        return Vec::new();
    };
    let skip = |name: &str| {
        options.key.iter().any(|k| k == name) || options.ignore.iter().any(|i| i == name)
    };
    let mut out = Vec::new();
    for (i, column) in a.columns.iter().enumerate() {
        if skip(&column.name) {
            continue;
        }
        let after = ra.get(i).unwrap_or(&Value::Null);
        let (before, kind) = match b.index.get(column.name.as_str()) {
            Some(&j) => (
                rb.get(j).unwrap_or(&Value::Null),
                common_kind(column.kind, b.columns[j].kind),
            ),
            None if options.documents => (&Value::Null, column.kind),
            None => {
                if !summary.only_source.contains(&column.name) {
                    summary.only_source.insert(column.name.clone());
                }
                continue;
            }
        };
        if !summary.compared.contains(&column.name) {
            summary.compared.insert(column.name.clone());
        }
        if !same_value(before, after, kind) {
            out.push(ColumnChange {
                column: column.name.clone(),
                before: before.clone(),
                after: after.clone(),
            });
        }
    }
    for (j, column) in b.columns.iter().enumerate() {
        if skip(&column.name) || a.index.contains_key(column.name.as_str()) {
            continue;
        }
        if options.documents {
            let before = rb.get(j).unwrap_or(&Value::Null);
            if !summary.compared.contains(&column.name) {
                summary.compared.insert(column.name.clone());
            }
            if !before.is_null() {
                out.push(ColumnChange {
                    column: column.name.clone(),
                    before: before.clone(),
                    after: Value::Null,
                });
            }
        } else if !summary.only_target.contains(&column.name) {
            summary.only_target.insert(column.name.clone());
        }
    }
    out
}

/// One side, at a row of its current page.
struct Cursor<'a> {
    source: &'a mut dyn RowSource,
    side: &'static str,
    key: &'a [String],
    columns: Arc<[Column]>,
    index: HashMap<String, usize>,
    key_index: Vec<usize>,
    rows: Vec<Row>,
    pos: usize,
    /// Set once a page has been read.
    started: bool,
    done: bool,
    last_key: Option<Vec<Value>>,
}

impl<'a> Cursor<'a> {
    fn new(source: &'a mut dyn RowSource, side: &'static str, key: &'a [String]) -> Self {
        Self {
            source,
            side,
            key,
            columns: Arc::from(Vec::new()),
            index: HashMap::new(),
            key_index: Vec::new(),
            rows: Vec::new(),
            pos: 0,
            started: false,
            done: false,
            last_key: None,
        }
    }

    /// Reads pages until a row with a key is at the head, or the side is done. Returns
    /// how many rows it stepped past for a null key.
    async fn fill(&mut self) -> Result<u64> {
        let mut skipped = 0;
        loop {
            while self.pos < self.rows.len() {
                let row = &self.rows[self.pos];
                if self
                    .key_index
                    .iter()
                    .any(|&i| row.get(i).is_none_or(Value::is_null))
                {
                    skipped += 1;
                    self.pos += 1;
                } else {
                    return Ok(skipped);
                }
            }
            if self.done {
                return Ok(skipped);
            }
            match self.source.next_page().await? {
                None => self.done = true,
                Some(page) => self.take(page)?,
            }
        }
    }

    fn take(&mut self, page: Page) -> Result<()> {
        self.started = true;
        let known = Arc::ptr_eq(&self.columns, &page.columns) || *self.columns == *page.columns;
        if !known || self.key_index.len() != self.key.len() {
            self.index = page
                .columns
                .iter()
                .enumerate()
                .map(|(i, c)| (c.name.clone(), i))
                .collect();
            let mut key_index = Vec::with_capacity(self.key.len());
            for name in self.key {
                match self.index.get(name) {
                    Some(&i) => key_index.push(i),
                    None if page.rows.is_empty() => {}
                    None => {
                        return Err(Error::Other(format!(
                            "The {} has no column {name} to use as a key.",
                            self.side
                        )));
                    }
                }
            }
            self.key_index = key_index;
            self.columns = page.columns;
        }
        self.rows = page.rows;
        self.pos = 0;
        Ok(())
    }

    /// Whether this side's columns are known, or it has none to know.
    fn ready(&self) -> bool {
        self.done || (self.started && self.key_index.len() == self.key.len())
    }

    fn kind_of(&self, name: &str) -> ValueKind {
        self.index
            .get(name)
            .and_then(|&i| self.columns.get(i))
            .map_or(ValueKind::Text, |c| c.kind)
    }

    fn row(&self) -> Option<&Row> {
        self.rows.get(self.pos)
    }

    fn head(&self) -> Option<Vec<&Value>> {
        let row = self.row()?;
        Some(
            self.key_index
                .iter()
                .map(|&i| row.get(i).unwrap_or(&Value::Null))
                .collect(),
        )
    }

    /// Steps past the head row, checking that its key comes after the one before it.
    /// Returns the key.
    fn advance(&mut self, kinds: &[ValueKind]) -> Result<Vec<Value>> {
        let Some(row) = self.rows.get(self.pos) else {
            return Err(Error::Other("the comparison lost its place".into()));
        };
        let key: Vec<Value> = self
            .key_index
            .iter()
            .map(|&i| row.get(i).cloned().unwrap_or_default())
            .collect();
        if let Some(last) = &self.last_key {
            let refs_last: Vec<&Value> = last.iter().collect();
            let refs: Vec<&Value> = key.iter().collect();
            match cmp_keys(&refs_last, &refs, kinds) {
                Ordering::Less => {}
                Ordering::Equal => {
                    return Err(Error::Other(format!(
                        "The key is not unique in the {}: {} appears more than once. Choose key columns that identify one row.",
                        self.side,
                        show_key(&key)
                    )));
                }
                Ordering::Greater => {
                    return Err(Error::Other(format!(
                        "The {} returned {} after {}, an order Deltos cannot follow. Text keys sorted by a language collation do this; compare on a numeric, UUID or binary key instead.",
                        self.side,
                        show_key(&key),
                        show_key(last)
                    )));
                }
            }
        }
        self.last_key = Some(key.clone());
        self.pos += 1;
        Ok(key)
    }

    /// The head row, by column name.
    fn current(&self) -> Vec<Field> {
        let Some(row) = self.row() else {
            return Vec::new();
        };
        self.columns
            .iter()
            .zip(row.iter())
            .map(|(c, v)| Field {
                name: c.name.clone(),
                kind: c.kind,
                value: v.clone(),
            })
            .collect()
    }
}

fn show_key(key: &[Value]) -> String {
    let parts: Vec<String> = key.iter().map(|v| v.preview(40)).collect();
    if parts.len() == 1 {
        parts.into_iter().next().unwrap_or_default()
    } else {
        format!("({})", parts.join(", "))
    }
}

#[cfg(test)]
mod tests;
