//! The ER diagram's data layer: turn a database's table schemas into a node/edge graph.
//!
//! The canvas reuses what the object tree already loads — `list_tables` for the names and
//! `table_schema` per table — so nothing here talks to a driver directly: `load_graph` takes a
//! fetch closure, which keeps the loading policy (how many tables at once, cancellation) and the
//! graph building testable without a live connection.
//!
//! Nodes are `schema.table` keyed: a foreign key that points into a schema the load did not cover
//! still gets a target node, marked as a placeholder so the canvas can draw it dimmed instead of
//! dropping the edge.

use std::cell::Cell;
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::rc::Rc;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use dbglass_core::{ObjectKind, TableSchema, column_type_text};

use futures_util::StreamExt;
use gpui::{PathBuilder, point};

use super::*;

/// Table schemas fetched at once. A big database would otherwise fire one catalog query per table
/// at the same time.
pub(crate) const ER_LOAD_CONCURRENCY: usize = 8;

/// Graphs kept for the session, so switching back to a diagram does not reload it.
const ER_CACHE_CAPACITY: usize = 8;

/// One loaded table: its schema, its name and the catalog definition.
type LoadedTable = (String, String, TableSchema);

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ErColumn {
    pub name: String,
    pub type_text: String,
    pub nullable: bool,
    pub primary_key: bool,
    pub foreign_key: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ErTable {
    pub schema: String,
    pub name: String,
    pub columns: Vec<ErColumn>,
    /// The table is referenced by a key but was not loaded (another schema, or filtered out).
    pub placeholder: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ErEdge {
    pub from_schema: String,
    pub from_table: String,
    pub from_columns: Vec<String>,
    pub to_schema: String,
    pub to_table: String,
    pub to_columns: Vec<String>,
    pub on_delete: String,
    pub on_update: String,
}

impl ErEdge {
    /// The (from, to) column pairs in key order. Composite keys list both sides in matching order;
    /// a malformed key whose sides differ in length pairs what both sides have.
    pub(crate) fn column_pairs(&self) -> Vec<(String, String)> {
        self.from_columns
            .iter()
            .zip(self.to_columns.iter())
            .map(|(from, to)| (from.clone(), to.clone()))
            .collect()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct ErGraph {
    pub tables: Vec<ErTable>,
    pub edges: Vec<ErEdge>,
}

impl ErGraph {
    /// Build the graph from the loaded tables. `current_schema` fills in the empty referenced
    /// schema of an engine that has no schema layer.
    pub(crate) fn build(current_schema: &str, loaded: &[LoadedTable], only_related: bool) -> Self {
        let mut tables: Vec<ErTable> = Vec::with_capacity(loaded.len());
        let mut edges: Vec<ErEdge> = Vec::new();
        for (schema, name, definition) in loaded {
            let schema = if schema.trim().is_empty() {
                current_schema.to_string()
            } else {
                schema.clone()
            };
            let mut columns: Vec<ErColumn> = definition
                .columns
                .iter()
                .map(|column| ErColumn {
                    name: column.name.clone(),
                    type_text: column_type_text(column),
                    nullable: column.nullable,
                    primary_key: column.primary_key,
                    foreign_key: false,
                })
                .collect();
            for key in &definition.foreign_keys {
                for column in &mut columns {
                    if key.columns.contains(&column.name) {
                        column.foreign_key = true;
                    }
                }
                edges.push(ErEdge {
                    from_schema: schema.clone(),
                    from_table: name.clone(),
                    from_columns: key.columns.clone(),
                    to_schema: if key.referenced_schema.trim().is_empty() {
                        schema.clone()
                    } else {
                        key.referenced_schema.clone()
                    },
                    to_table: key.referenced_table.clone(),
                    to_columns: key.referenced_columns.clone(),
                    on_delete: key.on_delete.clone(),
                    on_update: key.on_update.clone(),
                });
            }
            tables.push(ErTable {
                schema,
                name: name.clone(),
                columns,
                placeholder: false,
            });
        }
        for edge in &edges {
            let missing = !tables
                .iter()
                .any(|table| table.schema == edge.to_schema && table.name == edge.to_table);
            if missing {
                tables.push(ErTable {
                    schema: edge.to_schema.clone(),
                    name: edge.to_table.clone(),
                    columns: Vec::new(),
                    placeholder: true,
                });
            }
        }
        if only_related {
            let mut related: Vec<(String, String)> = Vec::new();
            for edge in &edges {
                related.push((edge.from_schema.clone(), edge.from_table.clone()));
                related.push((edge.to_schema.clone(), edge.to_table.clone()));
            }
            tables.retain(|table| {
                related
                    .iter()
                    .any(|(schema, name)| *schema == table.schema && *name == table.name)
            });
            edges.retain(|edge| {
                tables.iter().any(|table| {
                    !table.placeholder
                        && table.schema == edge.from_schema
                        && table.name == edge.from_table
                })
            });
        }
        Self { tables, edges }
    }
}

/// Load the graph for `tables`, at most [`ER_LOAD_CONCURRENCY`] catalog queries in flight. `None`
/// means the user cancelled while tables were still loading.
pub(crate) async fn load_graph<F, Fut>(
    current_schema: &str,
    tables: Vec<String>,
    fetch: F,
    cancel: Arc<AtomicBool>,
    mut on_progress: impl FnMut(usize, usize),
    only_related: bool,
) -> Option<ErGraph>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<TableSchema>>,
{
    let total = tables.len();
    let mut stream = futures_util::stream::iter(tables.into_iter().map(|table| {
        let future = fetch(table.clone());
        async move { (table, future.await) }
    }))
    .buffer_unordered(ER_LOAD_CONCURRENCY);
    let mut loaded: Vec<LoadedTable> = Vec::with_capacity(total);
    let mut done = 0usize;
    while let Some((table, definition)) = stream.next().await {
        if cancel.load(Ordering::Relaxed) {
            return None;
        }
        if let Some(definition) = definition {
            loaded.push((current_schema.to_string(), table, definition));
        }
        done += 1;
        on_progress(done, total);
    }
    Some(ErGraph::build(current_schema, &loaded, only_related))
}

/// Diagrams kept for the session, keyed by `profile|database`.
#[derive(Default)]
pub(crate) struct ErCache {
    graphs: HashMap<String, ErGraph>,
}

impl ErCache {
    fn key(profile: &str, database: &str) -> String {
        format!("{profile}|{database}")
    }

    pub(crate) fn get(&self, profile: &str, database: &str) -> Option<&ErGraph> {
        self.graphs.get(&Self::key(profile, database))
    }

    pub(crate) fn insert(&mut self, profile: &str, database: &str, graph: ErGraph) {
        if self.graphs.len() >= ER_CACHE_CAPACITY
            && let Some(oldest) = self.graphs.keys().next().cloned()
        {
            self.graphs.remove(&oldest);
        }
        self.graphs.insert(Self::key(profile, database), graph);
    }
}

/// Where the diagram is scoped: one connection, one database, and the schema the tree selection
/// sits on (empty for engines without schemas).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct ErScope {
    pub connection_index: usize,
    pub database: String,
    pub schema: String,
}

/// Counters the loading task writes and the page reads on each render.
#[derive(Default)]
pub(crate) struct ErProgress {
    pub done: AtomicUsize,
    pub total: AtomicUsize,
}

/// The ER diagram page's state.
pub(crate) struct ErState {
    pub graph: Option<ErGraph>,
    /// The scope the graph belongs to, so a tree selection change reloads instead of showing a
    /// diagram of the previous database.
    pub scope: Option<ErScope>,
    pub loading: bool,
    pub error: Option<String>,
    pub only_related: bool,
    pub progress: Arc<ErProgress>,
    pub cancel: Arc<AtomicBool>,
    pub generation: u64,
    pub pan: (f32, f32),
    pub zoom: f32,
    /// Pan drag: the pointer at the press and the pan it started from.
    pub drag: Option<(f32, f32, f32, f32)>,
    /// Per-node offsets from a card drag, keyed by the node's index in `graph.tables`.
    pub positions: HashMap<usize, (f32, f32)>,
    /// Card drag: node index, the pointer at the press, and the card's origin then.
    pub drag_node: Option<(usize, f32, f32, f32, f32)>,
    pub hover: Option<usize>,
    /// The card clicked last: 只看邻居 and the double-click jump work off it.
    pub focus: Option<usize>,
    pub neighbors_only: bool,
    /// The canvas origin in window coordinates, written by the painter so a pointer position can be
    /// turned into diagram coordinates without a second hit-test layer.
    pub origin: Rc<Cell<(f32, f32)>>,
    /// What the last export did, shown next to the toolbar's export buttons.
    pub note: Option<String>,
    /// The column a link drag started from: (card index, column row).
    pub link_from: Option<(usize, usize)>,
    /// The pointer during a link drag, in diagram coordinates.
    pub link_pointer: Option<(f32, f32)>,
    /// A finished link drag waiting for confirmation: (from card, from column, to card, to column).
    pub link_offer: Option<(usize, usize, usize, usize)>,
    /// A foreign-key creation is in flight.
    pub linking: bool,
    cache: ErCache,
}

impl Default for ErState {
    fn default() -> Self {
        Self {
            graph: None,
            scope: None,
            loading: false,
            error: None,
            only_related: false,
            progress: Arc::new(ErProgress::default()),
            cancel: Arc::new(AtomicBool::new(false)),
            generation: 0,
            pan: (0.0, 0.0),
            zoom: 1.0,
            drag: None,
            positions: HashMap::new(),
            drag_node: None,
            hover: None,
            focus: None,
            neighbors_only: false,
            origin: Rc::new(Cell::new((0.0, 0.0))),
            note: None,
            link_from: None,
            link_pointer: None,
            link_offer: None,
            linking: false,
            cache: ErCache::default(),
        }
    }
}

/// Node card geometry shared by the layout and the edge painter, in unscaled diagram units.
const ER_NODE_WIDTH: f32 = 216.0;
const ER_NODE_HEADER: f32 = 26.0;
const ER_NODE_ROW: f32 = 18.0;
const ER_NODE_PAD: f32 = 6.0;
const ER_COLUMN_GAP: f32 = 72.0;
const ER_ROW_GAP: f32 = 44.0;
const ER_MIN_ZOOM: f32 = 0.4;
const ER_MAX_ZOOM: f32 = 1.8;

type ErBox = (f32, f32, f32, f32);
type ErLine = (ErBox, ErBox, bool);

/// One card's box `(x, y, width, height)` in diagram units: a grid, wide cards in the leading
/// columns, so a diagram of a few dozen tables still reads at one glance.
fn layout(graph: &ErGraph) -> Vec<(f32, f32, f32, f32)> {
    let count = graph.tables.len();
    if count == 0 {
        return Vec::new();
    }
    let columns = (count as f32).sqrt().ceil().max(1.0) as usize;
    let mut boxes = vec![(0.0, 0.0, 0.0, 0.0); count];
    let mut top = 0.0f32;
    for row_start in (0..count).step_by(columns) {
        let row_end = (row_start + columns).min(count);
        // One height for the whole row keeps the cards on a line, so edges between two rows stay
        // level instead of zig-zagging after a table with many columns.
        let tallest = (row_start..row_end)
            .map(|index| {
                ER_NODE_HEADER
                    + ER_NODE_PAD * 2.0
                    + graph.tables[index].columns.len() as f32 * ER_NODE_ROW
            })
            .fold(0.0f32, f32::max);
        for (column, slot) in boxes[row_start..row_end].iter_mut().enumerate() {
            *slot = (
                column as f32 * (ER_NODE_WIDTH + ER_COLUMN_GAP),
                top,
                ER_NODE_WIDTH,
                tallest,
            );
        }
        top += tallest + ER_ROW_GAP;
    }
    boxes
}

/// `focus` plus every table one foreign key away from it, both directions.
fn neighbor_set(graph: &ErGraph, focus: usize) -> HashSet<usize> {
    let mut set = HashSet::from([focus]);
    let Some(table) = graph.tables.get(focus) else {
        return set;
    };
    for edge in &graph.edges {
        let from = (edge.from_schema.as_str(), edge.from_table.as_str());
        let to = (edge.to_schema.as_str(), edge.to_table.as_str());
        let me = (table.schema.as_str(), table.name.as_str());
        if from == me
            && let Some(index) = graph
                .tables
                .iter()
                .position(|other| other.schema == edge.to_schema && other.name == edge.to_table)
        {
            set.insert(index);
        }
        if to == me
            && let Some(index) = graph
                .tables
                .iter()
                .position(|other| other.schema == edge.from_schema && other.name == edge.from_table)
        {
            set.insert(index);
        }
    }
    set
}

/// Which card and column a diagram-space point falls on, for the link drag's drop test.
fn column_at(
    graph: &ErGraph,
    boxes: &[(f32, f32, f32, f32)],
    point: (f32, f32),
) -> Option<(usize, usize)> {
    boxes
        .iter()
        .enumerate()
        .find(|(_, (x, y, width, height))| {
            point.0 >= *x && point.0 <= *x + width && point.1 >= *y && point.1 <= *y + height
        })
        .and_then(|(index, (_, y, _, _))| {
            let row = ((point.1 - y - ER_NODE_HEADER - ER_NODE_PAD) / ER_NODE_ROW).floor();
            let columns = graph.tables.get(index).map(|table| table.columns.len())?;
            if row < 0.0 || columns == 0 {
                return None;
            }
            Some((index, (row as usize).min(columns - 1)))
        })
}

/// The diagram as a standalone SVG (what 导出 SVG writes): the same boxes the canvas lays out, so the
/// picture matches what the user was looking at.
fn svg_document(graph: &ErGraph) -> String {
    let boxes = layout(graph);
    let width = boxes
        .iter()
        .map(|(x, _, w, _)| x + w)
        .fold(0.0f32, f32::max)
        + 40.0;
    let height = boxes
        .iter()
        .map(|(_, y, _, h)| y + h)
        .fold(0.0f32, f32::max)
        + 40.0;
    let mut svg = format!(
        "<svg xmlns=\"http://www.w3.org/2000/svg\" width=\"{width:.0}\" height=\"{height:.0}\" \
viewBox=\"0 0 {width:.0} {height:.0}\">\n<rect width=\"100%\" height=\"100%\" fill=\"#1e1e1e\"/>\n"
    );
    for edge in &graph.edges {
        let from = graph
            .tables
            .iter()
            .position(|table| table.schema == edge.from_schema && table.name == edge.from_table);
        let to = graph
            .tables
            .iter()
            .position(|table| table.schema == edge.to_schema && table.name == edge.to_table);
        if let (Some(from), Some(to)) = (from, to) {
            let from_box = boxes[from];
            let to_box = boxes[to];
            svg.push_str(&format!(
                "<path d=\"M {:.1} {:.1} C {:.1} {:.1}, {:.1} {:.1}, {:.1} {:.1}\" fill=\"none\" \
stroke=\"#8a8a8a\" stroke-width=\"1.5\"/>\n",
                from_box.0 + from_box.2,
                from_box.1 + from_box.3 / 2.0,
                from_box.0 + from_box.2 + 24.0,
                from_box.1 + from_box.3 / 2.0,
                to_box.0 - 24.0,
                to_box.1 + to_box.3 / 2.0,
                to_box.0,
                to_box.1 + to_box.3 / 2.0,
            ));
        }
    }
    for (index, table) in graph.tables.iter().enumerate() {
        let (x, y, width, height) = boxes[index];
        svg.push_str(&format!(
            "<rect x=\"{x:.1}\" y=\"{y:.1}\" width=\"{width:.1}\" height=\"{height:.1}\" rx=\"6\" \
fill=\"#2b2b2b\" stroke=\"#3c6e9e\"/>\n",
        ));
        let rows: Vec<String> = table
            .columns
            .iter()
            .enumerate()
            .map(|(row, column)| {
                format!(
                    "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"sans-serif\" font-size=\"11\" \
fill=\"#c8c8c8\">{}{}</text>",
                    x + ER_NODE_PAD,
                    y + ER_NODE_HEADER + ER_NODE_PAD + row as f32 * ER_NODE_ROW + 12.0,
                    if column.primary_key { "PK " } else { "" },
                    escape_xml(&column.name),
                )
            })
            .collect();
        svg.push_str(&format!(
            "<text x=\"{:.1}\" y=\"{:.1}\" font-family=\"sans-serif\" font-size=\"12\" \
font-weight=\"bold\" fill=\"#ffffff\">{}</text>\n{}\n",
            x + ER_NODE_PAD,
            y + 17.0,
            escape_xml(&table.name),
            rows.join("\n"),
        ));
    }
    svg.push_str("</svg>\n");
    svg
}

/// The diagram as a Graphviz document, so it can be laid out by `dot`.
fn dot_document(graph: &ErGraph) -> String {
    let mut out = String::from("digraph er {\n  rankdir=LR;\n  node [shape=record];\n");
    for table in &graph.tables {
        let label = if table.placeholder {
            format!("{}\\n(external)", escape_dot(&table.name))
        } else {
            let columns: Vec<String> = table
                .columns
                .iter()
                .map(|column| {
                    format!(
                        "{}{}",
                        if column.primary_key { "PK " } else { "" },
                        column.name
                    )
                })
                .collect();
            format!(
                "{}\\n{}",
                escape_dot(&table.name),
                escape_dot(&columns.join(" | "))
            )
        };
        out.push_str(&format!(
            "  \"{}.{}\" [label=\"{}\"];\n",
            escape_dot(&table.schema),
            escape_dot(&table.name),
            label
        ));
    }
    for edge in &graph.edges {
        let mut attributes = String::new();
        if !edge.on_delete.is_empty() {
            attributes.push_str(&format!(
                " [label=\"on delete {}\"]",
                escape_dot(&edge.on_delete)
            ));
        }
        out.push_str(&format!(
            "  \"{}.{}\" -> \"{}.{}\"{};\n",
            escape_dot(&edge.from_schema),
            escape_dot(&edge.from_table),
            escape_dot(&edge.to_schema),
            escape_dot(&edge.to_table),
            attributes
        ));
    }
    out.push_str("}\n");
    out
}

fn escape_xml(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

fn escape_dot(text: &str) -> String {
    text.replace('"', "\\\"")
        .replace('{', "\\{")
        .replace('}', "\\}")
}

impl AppView {
    /// The scope the diagram reads from: the tree's selected (or 表 category) database.
    pub(super) fn er_scope(&self, cx: &App) -> Option<ErScope> {
        let (connection_index, database_index, schema) = self.backup_scope(cx)?;
        let database = self.database_name(connection_index, database_index)?;
        Some(ErScope {
            connection_index,
            database,
            schema: schema.unwrap_or_default(),
        })
    }

    /// Entering the tab (or a tree selection change while on it): reuse the cached diagram, reload
    /// when the scope moved.
    pub(super) fn open_er_diagram(&mut self, cx: &mut Context<'_, Self>) {
        let Some(scope) = self.er_scope(cx) else {
            self.er.graph = None;
            self.er.scope = None;
            self.er.loading = false;
            self.er.error = None;
            cx.notify();
            return;
        };
        if self.er.scope.as_ref() == Some(&scope) && (self.er.loading || self.er.graph.is_some()) {
            return;
        }
        let profile = self
            .connections
            .get(scope.connection_index)
            .map(|node| node.profile.id.clone())
            .unwrap_or_default();
        if let Some(graph) = self.er.cache.get(&profile, &scope.database).cloned() {
            self.er.graph = Some(graph);
            self.er.scope = Some(scope);
            self.er.error = None;
            self.er.loading = false;
            self.reset_er_layout();
            self.seed_er_positions();
            cx.notify();
            return;
        }
        self.load_er(cx);
    }

    /// Drop the cached diagram for the current scope and load it again.
    pub(super) fn reload_er(&mut self, cx: &mut Context<'_, Self>) {
        self.er.graph = None;
        self.er.scope = None;
        self.load_er(cx);
    }

    fn load_er(&mut self, cx: &mut Context<'_, Self>) {
        let Some(scope) = self.er_scope(cx) else {
            return;
        };
        let Some(connection) = self.connection_arc(scope.connection_index) else {
            return;
        };
        let profile = self
            .connections
            .get(scope.connection_index)
            .map(|node| node.profile.id.clone())
            .unwrap_or_default();
        self.er.cancel.store(true, Ordering::Relaxed);
        let cancel = Arc::new(AtomicBool::new(false));
        let progress = Arc::new(ErProgress::default());
        self.er.cancel = cancel.clone();
        self.er.progress = progress.clone();
        self.er.loading = true;
        self.er.error = None;
        self.er.scope = Some(scope.clone());
        let generation = self.er.generation.wrapping_add(1);
        self.er.generation = generation;
        let runtime = self.runtime.clone();
        let only_related = self.er.only_related;
        cx.notify();

        cx.spawn(async move |this, cx| {
            let database = scope.database.clone();
            let listed = runtime
                .spawn({
                    let connection = connection.clone();
                    let database = database.clone();
                    async move { connection.list_tables(&database).await }
                })
                .await;
            let names: Vec<String> = match listed {
                Ok(Ok(tables)) => tables
                    .into_iter()
                    .filter(|table| table.kind != ObjectKind::View)
                    .map(|table| table.name)
                    .collect(),
                Ok(Err(error)) => {
                    let message = error.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if view.er.generation != generation {
                            return;
                        }
                        view.er.loading = false;
                        view.er.graph = None;
                        view.er.error = Some(message);
                        cx.notify();
                    });
                    return;
                }
                Err(error) => {
                    let message = error.to_string();
                    let _ = this.update(cx, |view, cx| {
                        if view.er.generation != generation {
                            return;
                        }
                        view.er.loading = false;
                        view.er.graph = None;
                        view.er.error = Some(message);
                        cx.notify();
                    });
                    return;
                }
            };
            let total = names.len();
            progress.total.store(total, Ordering::Relaxed);
            let database = scope.database.clone();
            let schema = scope.schema.clone();
            let fetch = {
                let runtime = runtime.clone();
                let connection = connection.clone();
                move |table: String| {
                    let runtime = runtime.clone();
                    let connection = connection.clone();
                    let database = database.clone();
                    async move {
                        match runtime
                            .spawn(async move { connection.table_schema(&database, &table).await })
                            .await
                        {
                            Ok(Ok(schema)) => Some(schema),
                            _ => None,
                        }
                    }
                }
            };
            let counters = progress.clone();
            let graph = load_graph(
                &schema,
                names,
                fetch,
                cancel,
                move |done, total| {
                    counters.done.store(done, Ordering::Relaxed);
                    counters.total.store(total, Ordering::Relaxed);
                },
                only_related,
            )
            .await;
            let progress = progress.clone();
            let _ = this.update(cx, |view, cx| {
                if view.er.generation != generation {
                    return;
                }
                view.er.loading = false;
                match graph {
                    Some(graph) => {
                        view.er.progress = progress.clone();
                        view.er
                            .cache
                            .insert(&profile, &scope.database, graph.clone());
                        view.er.graph = Some(graph);
                        view.er.scope = Some(scope.clone());
                        view.er.error = None;
                        view.reset_er_layout();
                        view.seed_er_positions();
                        view.er_pan_to_fit();
                    }
                    None => {
                        // Cancelled: a newer load owns the page.
                    }
                }
                cx.notify();
            });
        })
        .detach();
    }

    /// Forget hand-placed cards: their positions only make sense for the diagram they were moved in.
    fn reset_er_layout(&mut self) {
        self.er.positions.clear();
        self.er.drag = None;
        self.er.drag_node = None;
        self.er.hover = None;
        self.er.focus = None;
        self.er.link_from = None;
        self.er.link_pointer = None;
        self.er.link_offer = None;
    }

    /// Restore the saved hand placement for the diagram now loaded, so reopening a database shows
    /// the cards where they were left.
    fn seed_er_positions(&mut self) {
        let (Some(scope), Some(graph)) = (self.er.scope.clone(), self.er.graph.clone()) else {
            return;
        };
        let profile = self
            .connections
            .get(scope.connection_index)
            .map(|node| node.profile.id.clone())
            .unwrap_or_default();
        let saved = self.er_layout(&profile, &scope.database);
        for (index, table) in graph.tables.iter().enumerate() {
            if let Some(offset) = saved.get(&format!("{}.{}", table.schema, table.name)) {
                self.er.positions.insert(index, *offset);
            }
        }
    }

    /// The diagram's saved layout and card positions both go: 重置 layout starts from the automatic
    /// grid again, now and on the next visit.
    fn clear_er_layout(&mut self) {
        self.reset_er_layout();
        let Some(scope) = self.er.scope.clone() else {
            return;
        };
        let profile = self
            .connections
            .get(scope.connection_index)
            .map(|node| node.profile.id.clone())
            .unwrap_or_default();
        self.er_layouts
            .remove(&super::er_layout_key(&profile, &scope.database));
        self.persist_settings();
    }

    /// Double-clicking a card opens that table in 表, like picking it in the tree.
    fn jump_from_er(&mut self, index: usize, cx: &mut Context<'_, Self>) {
        let (Some(graph), Some(scope)) = (self.er.graph.as_ref(), self.er.scope.as_ref()) else {
            return;
        };
        let Some(table) = graph.tables.get(index) else {
            return;
        };
        if table.placeholder {
            return;
        }
        let (connection_index, database, name) = (
            scope.connection_index,
            scope.database.clone(),
            table.name.clone(),
        );
        self.select_table(connection_index, database, name, false, cx);
        self.main_tab = MainTab::Tables;
        cx.notify();
    }

    /// 导出 SVG / 导出 .dot: the picture as a file the user can keep or feed to `dot`.
    pub(super) fn er_export(&mut self, dot: bool, cx: &mut Context<'_, Self>) {
        let Some(graph) = self.er.graph.clone() else {
            return;
        };
        let database = self
            .er
            .scope
            .as_ref()
            .map(|scope| scope.database.clone())
            .unwrap_or_default();
        let (body, extension) = if dot {
            (dot_document(&graph), "dot")
        } else {
            (svg_document(&graph), "svg")
        };
        let name = if database.is_empty() {
            format!("er-diagram.{extension}")
        } else {
            format!("{database}-er.{extension}")
        };
        let runtime = self.runtime.clone();
        cx.spawn(async move |this, cx| {
            let Some(handle) = rfd::AsyncFileDialog::new()
                .set_file_name(&name)
                .add_filter(extension.to_uppercase(), &[extension])
                .save_file()
                .await
            else {
                return;
            };
            let path = handle.path().to_path_buf();
            let written = runtime
                .spawn_blocking(move || std::fs::write(&path, body.as_bytes()).map(|()| path))
                .await;
            let _ = this.update(cx, |view, cx| {
                view.er.note = Some(match written {
                    Ok(Ok(path)) => {
                        t!("er.exported", path = path.display().to_string()).to_string()
                    }
                    Ok(Err(error)) => t!("er.export_failed", error = error.to_string()).to_string(),
                    Err(error) => t!("er.export_failed", error = error.to_string()).to_string(),
                });
                cx.notify();
            });
        })
        .detach();
    }

    /// Reset pan and zoom so the whole diagram sits inside the viewport.
    pub(super) fn er_pan_to_fit(&mut self) {
        self.er.pan = (24.0, 24.0);
        self.er.zoom = 1.0;
    }

    pub(super) fn er_zoom(&mut self, delta: f32, cx: &mut Context<'_, Self>) {
        self.er.zoom = (self.er.zoom + delta).clamp(ER_MIN_ZOOM, ER_MAX_ZOOM);
        cx.notify();
    }

    /// The ER diagram page: a toolbar, then either a loading line, an explanation, or the canvas.
    pub(super) fn render_er(&mut self, cx: &mut Context<'_, Self>) -> AnyElement {
        // The tree can move to another database while the tab stays open.
        if !self.er.loading && self.er.scope != self.er_scope(cx) {
            match self.er_scope(cx) {
                Some(_) => self.load_er(cx),
                None => {
                    self.er.graph = None;
                    self.er.scope = None;
                    self.er.error = None;
                }
            }
        }
        let theme = self.theme;
        let weak = cx.weak_entity();
        let scope_label = self
            .er
            .scope
            .as_ref()
            .map(|scope| {
                if scope.schema.is_empty() {
                    scope.database.clone()
                } else {
                    format!("{}.{}", scope.database, scope.schema)
                }
            })
            .unwrap_or_default();
        let tables = self
            .er
            .graph
            .as_ref()
            .map(|graph| graph.tables.len())
            .unwrap_or(0);
        let edges = self
            .er
            .graph
            .as_ref()
            .map(|graph| graph.edges.len())
            .unwrap_or(0);
        let only_related = self.er.only_related;

        let mut toolbar = div()
            .flex()
            .flex_row()
            .items_center()
            .h(px(34.0))
            .flex_none()
            .gap_2()
            .px_2()
            .border_b_1()
            .border_color(rgb(theme.border))
            .child(
                div()
                    .flex_1()
                    .min_w(px(0.0))
                    .truncate()
                    .text_size(px(12.5))
                    .text_color(rgb(theme.text))
                    .child(if scope_label.is_empty() {
                        t!("er.no_scope").to_string()
                    } else {
                        t!(
                            "er.summary",
                            database = scope_label.clone(),
                            tables = tables,
                            edges = edges
                        )
                        .to_string()
                    }),
            )
            .child(ui::button(
                "er-only-related",
                t!("er.only_related").to_string(),
                if only_related {
                    ButtonKind::Default
                } else {
                    ButtonKind::Normal
                },
                theme,
                {
                    let weak = weak.clone();
                    move |_event: &ClickEvent, _window, cx: &mut App| {
                        let _ = weak.update(cx, |app, cx| {
                            app.er.only_related = !app.er.only_related;
                            app.reload_er(cx);
                        });
                    }
                },
            ));
        for (id, label, delta) in [
            ("er-zoom-out", t!("er.zoom_out").to_string(), -0.1),
            ("er-zoom-in", t!("er.zoom_in").to_string(), 0.1),
        ] {
            toolbar = toolbar.child(ui::button(id, label, ButtonKind::Normal, theme, {
                let weak = weak.clone();
                move |_event: &ClickEvent, _window, cx: &mut App| {
                    let _ = weak.update(cx, |app, cx| app.er_zoom(delta, cx));
                }
            }));
        }
        toolbar = toolbar.child(ui::button(
            "er-reset",
            t!("er.reset").to_string(),
            ButtonKind::Normal,
            theme,
            {
                let weak = weak.clone();
                move |_event: &ClickEvent, _window, cx: &mut App| {
                    let _ = weak.update(cx, |app, cx| {
                        app.clear_er_layout();
                        app.er_pan_to_fit();
                        cx.notify();
                    });
                }
            },
        ));
        toolbar = toolbar.child(ui::button(
            "er-reload",
            t!("er.reload").to_string(),
            ButtonKind::Normal,
            theme,
            {
                let weak = weak.clone();
                move |_event: &ClickEvent, _window, cx: &mut App| {
                    let _ = weak.update(cx, |app, cx| app.reload_er(cx));
                }
            },
        ));
        toolbar = toolbar.child(ui::button(
            "er-neighbors",
            t!("er.neighbors").to_string(),
            if self.er.neighbors_only {
                ButtonKind::Default
            } else {
                ButtonKind::Normal
            },
            theme,
            {
                let weak = weak.clone();
                move |_event: &ClickEvent, _window, cx: &mut App| {
                    let _ = weak.update(cx, |app, cx| {
                        app.er.neighbors_only = !app.er.neighbors_only;
                        cx.notify();
                    });
                }
            },
        ));
        for (id, label, dot) in [
            ("er-export-svg", t!("er.export_svg").to_string(), false),
            ("er-export-dot", t!("er.export_dot").to_string(), true),
        ] {
            toolbar = toolbar.child(ui::button(id, label, ButtonKind::Normal, theme, {
                let weak = weak.clone();
                move |_event: &ClickEvent, _window, cx: &mut App| {
                    let _ = weak.update(cx, |app, cx| app.er_export(dot, cx));
                }
            }));
        }
        if let Some(note) = self.er.note.clone() {
            toolbar = toolbar.child(
                div()
                    .flex_none()
                    .max_w(px(240.0))
                    .truncate()
                    .text_size(px(11.5))
                    .text_color(rgb(theme.text_muted))
                    .child(note),
            );
        }

        let body: AnyElement = if self.er.loading {
            let done = self
                .er
                .progress
                .done
                .load(std::sync::atomic::Ordering::Relaxed);
            let total = self
                .er
                .progress
                .total
                .load(std::sync::atomic::Ordering::Relaxed);
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .text_color(rgb(theme.text_muted))
                .child(t!("er.loading", done = done, total = total).to_string())
                .into_any_element()
        } else if let Some(error) = self.er.error.clone() {
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .px_6()
                .text_size(px(12.5))
                .text_color(rgb(theme.text_muted))
                .child(error)
                .into_any_element()
        } else if self.er.graph.is_none() {
            div()
                .flex()
                .flex_1()
                .items_center()
                .justify_center()
                .text_size(px(12.5))
                .text_color(rgb(theme.text_muted))
                .child(t!("er.no_scope").to_string())
                .into_any_element()
        } else {
            let graph = self.er.graph.clone().unwrap_or_default();
            if graph.edges.is_empty() {
                div()
                    .flex()
                    .flex_1()
                    .items_center()
                    .justify_center()
                    .px_6()
                    .text_size(px(12.5))
                    .text_color(rgb(theme.text_muted))
                    .child(t!("er.no_relations").to_string())
                    .into_any_element()
            } else {
                self.render_er_canvas(&graph, cx)
            }
        };

        div()
            .flex()
            .flex_col()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .child(toolbar)
            .child(body)
            .into_any_element()
    }
}

/// The diagram itself: edges painted natively under the cards, cards as ordinary elements so their
/// text wraps and clips the way the rest of the UI does.
impl AppView {
    fn render_er_canvas(&self, graph: &ErGraph, cx: &mut Context<'_, Self>) -> AnyElement {
        let theme = self.theme;
        let base = layout(graph);
        let boxes: Vec<(f32, f32, f32, f32)> = base
            .iter()
            .enumerate()
            .map(|(index, (x, y, width, height))| {
                let (dx, dy) = self.er.positions.get(&index).copied().unwrap_or((0.0, 0.0));
                (x + dx, y + dy, *width, *height)
            })
            .collect();
        let pan = self.er.pan;
        let zoom = self.er.zoom;
        let tables = graph.tables.clone();
        let nearby = self
            .er
            .focus
            .map(|focus| neighbor_set(graph, focus))
            .unwrap_or_default();
        let highlighted = self.er.hover.or(self.er.focus);
        let visible: Vec<usize> = (0..tables.len())
            .filter(|index| !self.er.neighbors_only || nearby.contains(index))
            .collect();

        let mut lines: Vec<ErLine> = Vec::new();
        for edge in &graph.edges {
            let from = tables.iter().position(|table| {
                table.schema == edge.from_schema && table.name == edge.from_table
            });
            let to = tables
                .iter()
                .position(|table| table.schema == edge.to_schema && table.name == edge.to_table);
            let (Some(from), Some(to)) = (from, to) else {
                continue;
            };
            if self.er.neighbors_only && !(nearby.contains(&from) && nearby.contains(&to)) {
                continue;
            }
            // The first column pair anchors the line to its rows, so a composite key still leaves
            // from and enters at a nameable column instead of the card's middle.
            let pair = edge.column_pairs().into_iter().next();
            let row_y = |table: &ErTable, column: &Option<(String, String)>, right: bool| {
                let name = match column {
                    Some((from, to)) => {
                        if right {
                            to
                        } else {
                            from
                        }
                    }
                    None => return 0.5,
                };
                table
                    .columns
                    .iter()
                    .position(|candidate| candidate.name == *name)
                    .map(|index| index as f32 + 1.5)
                    .unwrap_or(table.columns.len() as f32 / 2.0)
            };
            let from_row = row_y(&tables[from], &pair, false);
            let to_row = row_y(&tables[to], &pair, true);
            let lit = highlighted.is_some_and(|index| index == from || index == to);
            lines.push((
                (
                    boxes[from].0,
                    boxes[from].1 + ER_NODE_HEADER + ER_NODE_PAD + from_row * ER_NODE_ROW,
                    boxes[from].2,
                    boxes[from].3,
                ),
                (
                    boxes[to].0,
                    boxes[to].1 + ER_NODE_HEADER + ER_NODE_PAD + to_row * ER_NODE_ROW,
                    boxes[to].2,
                    boxes[to].3,
                ),
                lit,
            ));
        }
        let line_color = theme.grid_line;
        let brand = theme.brand;
        // The line being dragged out of a column, so the link target is visible before the drop.
        let preview = match (self.er.link_from, self.er.link_pointer) {
            (Some((node, row)), Some(pointer)) => Some((
                (
                    boxes[node].0 + boxes[node].2,
                    boxes[node].1 + ER_NODE_HEADER + ER_NODE_PAD + (row as f32 + 0.5) * ER_NODE_ROW,
                ),
                pointer,
            )),
            _ => None,
        };
        let origin = self.er.origin.clone();
        let edge_layer = canvas(
            |_, _, _| (),
            move |bounds, (), window, _cx| {
                origin.set((f32::from(bounds.origin.x), f32::from(bounds.origin.y)));
                for (from, to, lit) in &lines {
                    let start = point(
                        bounds.origin.x + px(pan.0 + (from.0 + from.2) * zoom),
                        bounds.origin.y + px(pan.1 + from.1 * zoom),
                    );
                    let end = point(
                        bounds.origin.x + px(pan.0 + to.0 * zoom),
                        bounds.origin.y + px(pan.1 + to.1 * zoom),
                    );
                    let mut path = PathBuilder::stroke(px(if *lit { 2.0 } else { 1.5 } * zoom));
                    path.move_to(start);
                    let bend = (end.x - start.x).abs() * 0.4 + px(4.0);
                    path.curve_to(point(end.x - bend, end.y), point(start.x + bend, start.y));
                    if let Ok(path) = path.build() {
                        let color = if *lit { brand } else { line_color };
                        window
                            .paint_path(path, rgba((color << 8) | if *lit { 0xdd } else { 0x99 }));
                    }
                }
            },
        )
        .absolute()
        .inset_0();
        let preview_layer = canvas(
            |_, _, _| (),
            move |bounds, (), window, _cx| {
                let Some(((start_x, start_y), (to_x, to_y))) = preview else {
                    return;
                };
                let mut path = PathBuilder::stroke(px(1.5 * zoom));
                path.move_to(point(
                    bounds.origin.x + px(pan.0 + start_x * zoom),
                    bounds.origin.y + px(pan.1 + start_y * zoom),
                ));
                path.line_to(point(
                    bounds.origin.x + px(pan.0 + to_x * zoom),
                    bounds.origin.y + px(pan.1 + to_y * zoom),
                ));
                if let Ok(path) = path.build() {
                    window.paint_path(path, rgba((brand << 8) | 0xcc));
                }
            },
        )
        .absolute()
        .inset_0();
        let mut cards = div().absolute().inset_0().overflow_hidden();
        for index in visible {
            let table = &tables[index];
            let (x, y, width, height) = boxes[index];
            let dimmed = highlighted.is_some_and(|focus| {
                focus != index && !nearby.contains(&index) && !table.placeholder && focus != index
            });
            let focused = self.er.focus == Some(index);
            let mut card = div()
                .id(SharedString::from(format!("er-node-{index}")))
                .absolute()
                .left(px(pan.0 + x * zoom))
                .top(px(pan.1 + y * zoom))
                .w(px(width * zoom))
                .h(px(height * zoom))
                .flex()
                .flex_col()
                .overflow_hidden()
                .cursor_pointer()
                .rounded(px(6.0))
                .bg(rgb(if table.placeholder {
                    theme.dialog_face
                } else {
                    theme.toolbar_bg
                }))
                .border_1()
                .border_color(rgb(if focused {
                    theme.primary
                } else if table.placeholder {
                    theme.border
                } else {
                    theme.brand
                }))
                .on_click(cx.listener(move |this, event: &ClickEvent, _window, cx| {
                    if event.click_count() >= 2 {
                        this.jump_from_er(index, cx);
                        return;
                    }
                    this.er.focus = if this.er.focus == Some(index) {
                        None
                    } else {
                        Some(index)
                    };
                    cx.notify();
                }))
                .child({
                    let mut header = div()
                        .flex()
                        .flex_row()
                        .flex_none()
                        .items_center()
                        .h(px(ER_NODE_HEADER * zoom))
                        .px(px(ER_NODE_PAD * zoom))
                        .gap_1()
                        .cursor_move()
                        .bg(rgb(if table.placeholder {
                            theme.header_bg
                        } else {
                            theme.brand_muted
                        }))
                        .text_size(px(12.0 * zoom))
                        .font_weight(FontWeight::SEMIBOLD)
                        .text_color(rgb(if table.placeholder {
                            theme.text_muted
                        } else {
                            theme.text
                        }));
                    if !table.placeholder {
                        // A card moves by its header, so its rows stay free for starting a link.
                        header = header.on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _window, _cx| {
                                let (offset_x, offset_y) =
                                    this.er.positions.get(&index).copied().unwrap_or((0.0, 0.0));
                                this.er.drag_node = Some((
                                    index,
                                    f32::from(event.position.x),
                                    f32::from(event.position.y),
                                    offset_x,
                                    offset_y,
                                ));
                            }),
                        );
                    }
                    header
                        .child(div().truncate().child(table.name.clone()))
                        .when(table.placeholder, |header| {
                            header.child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.5 * zoom))
                                    .child(t!("er.placeholder").to_string()),
                            )
                        })
                });
            for (row_index, column) in table.columns.iter().enumerate() {
                let mut row = div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .h(px(ER_NODE_ROW * zoom))
                    .px(px(ER_NODE_PAD * zoom))
                    .gap_1()
                    .cursor_pointer()
                    .text_size(px(11.0 * zoom))
                    .text_color(rgb(theme.text));
                if !table.placeholder {
                    row = row.on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _event: &MouseDownEvent, _window, cx| {
                            this.er.link_from = Some((index, row_index));
                            this.er.drag_node = None;
                            cx.notify();
                        }),
                    );
                }
                row = row.child(div().flex_none().w(px(12.0 * zoom)).when(
                    column.primary_key,
                    |slot| {
                        slot.child(
                            tree_icon("icons/primary_key.svg", theme.icon_tables)
                                .w(px(11.0 * zoom)),
                        )
                    },
                ));
                row = row
                    .child(
                        div()
                            .flex_none()
                            .max_w(px(120.0 * zoom))
                            .truncate()
                            .child(column.name.clone()),
                    )
                    .child(
                        div()
                            .flex_1()
                            .min_w(px(0.0))
                            .truncate()
                            .text_color(rgb(theme.text_muted))
                            .child(column.type_text.clone()),
                    )
                    .when(column.foreign_key, |row| {
                        row.child(
                            div()
                                .flex_none()
                                .text_size(px(10.0 * zoom))
                                .text_color(rgb(theme.brand))
                                .child("FK"),
                        )
                    });
                card = card.child(row);
            }
            if dimmed {
                card = card.opacity(0.45);
            }
            cards = cards.child(card);
        }

        let hit_tables = tables.clone();
        let drop_tables = tables.clone();
        let hit_origin = self.er.origin.clone();
        let drop_origin = self.er.origin.clone();
        // A finished link drag asks before it changes the target's schema.
        let offer = self
            .er
            .link_offer
            .and_then(|(from, from_column, to, to_column)| {
                let child = graph.tables.get(from)?;
                let parent = graph.tables.get(to)?;
                Some(format!(
                    "{}.{} → {}.{}",
                    child.name,
                    child.columns.get(from_column)?.name,
                    parent.name,
                    parent.columns.get(to_column)?.name
                ))
            });
        let mut link_bar = div()
            .absolute()
            .left(px(16.0))
            .top(px(16.0))
            .flex()
            .flex_row()
            .items_center()
            .gap_2()
            .px_3()
            .py_2()
            .rounded(px(6.0))
            .bg(rgb(theme.dialog_face))
            .border_1()
            .border_color(rgb(theme.border))
            .text_size(px(12.0))
            .text_color(rgb(theme.text))
            .shadow_md()
            .child(
                div()
                    .max_w(px(320.0))
                    .truncate()
                    .child(offer.clone().unwrap_or_default()),
            )
            .child(ui::button(
                "er-link-create",
                t!("er.create_fk").to_string(),
                ButtonKind::Default,
                theme,
                {
                    let weak = cx.weak_entity();
                    move |_event: &ClickEvent, _window, cx: &mut App| {
                        let _ = weak.update(cx, |app, cx| app.er_create_foreign_key(cx));
                    }
                },
            ))
            .child(ui::button(
                "er-link-cancel",
                t!("form.cancel").to_string(),
                ButtonKind::Normal,
                theme,
                {
                    let weak = cx.weak_entity();
                    move |_event: &ClickEvent, _window, cx: &mut App| {
                        let _ = weak.update(cx, |app, cx| {
                            app.er.link_offer = None;
                            cx.notify();
                        });
                    }
                },
            ));
        if offer.is_none() {
            link_bar = link_bar.hidden();
        }
        // Hovering (or a focused card) names the keys it takes part in, with their referential
        // actions — the detail the canvas cannot draw.
        let mut notes = div()
            .absolute()
            .left(px(16.0))
            .bottom(px(16.0))
            .flex()
            .flex_col()
            .gap_1()
            .px_2()
            .py_1()
            .rounded(px(4.0))
            .bg(rgb(theme.dialog_face))
            .text_size(px(11.0))
            .text_color(rgb(theme.text_muted));
        let mut note_lines = 0usize;
        if let Some(index) = highlighted
            && let Some(table) = graph.tables.get(index)
        {
            for edge in &graph.edges {
                if note_lines >= 3 {
                    break;
                }
                if edge.from_schema == table.schema && edge.from_table == table.name {
                    notes = notes.child(div().child(format!(
                        "{} → {}.{}  ·  ON DELETE {}  ·  ON UPDATE {}",
                        edge.from_columns.join(", "),
                        edge.to_table,
                        edge.to_columns.join(", "),
                        if edge.on_delete.trim().is_empty() {
                            "NO ACTION"
                        } else {
                            edge.on_delete.trim()
                        },
                        if edge.on_update.trim().is_empty() {
                            "NO ACTION"
                        } else {
                            edge.on_update.trim()
                        },
                    )));
                    note_lines += 1;
                } else if edge.to_schema == table.schema && edge.to_table == table.name {
                    notes = notes.child(div().child(format!(
                        "{} . {} ← {}.{}",
                        table.name,
                        edge.to_columns.join(", "),
                        edge.from_table,
                        edge.from_columns.join(", "),
                    )));
                    note_lines += 1;
                }
            }
        }
        if note_lines == 0 {
            notes = notes.hidden();
        }
        let note_strip = notes;
        div()
            .relative()
            .flex_1()
            .min_w(px(0.0))
            .min_h(px(0.0))
            .overflow_hidden()
            .bg(rgb(theme.editor_bg))
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, _window, _cx| {
                    // A card press starts a card drag in its own handler, which runs first; the
                    // canvas only pans when nothing grabbed the press.
                    if this.er.drag_node.is_some() {
                        return;
                    }
                    this.er.drag = Some((
                        f32::from(event.position.x),
                        f32::from(event.position.y),
                        this.er.pan.0,
                        this.er.pan.1,
                    ));
                }),
            )
            .on_mouse_move(
                cx.listener(move |this, event: &MouseMoveEvent, _window, cx| {
                    let pointer = (f32::from(event.position.x), f32::from(event.position.y));
                    let mut changed = false;
                    if let Some((index, start_x, start_y, offset_x, offset_y)) = this.er.drag_node {
                        let zoom = this.er.zoom.max(0.01);
                        this.er.positions.insert(
                            index,
                            (
                                offset_x + (pointer.0 - start_x) / zoom,
                                offset_y + (pointer.1 - start_y) / zoom,
                            ),
                        );
                        changed = true;
                    } else if let Some((start_x, start_y, pan_x, pan_y)) = this.er.drag {
                        this.er.pan = (pan_x + pointer.0 - start_x, pan_y + pointer.1 - start_y);
                        changed = true;
                    }
                    let (origin_x, origin_y) = hit_origin.get();
                    let zoom = this.er.zoom.max(0.01);
                    let local = (
                        (pointer.0 - origin_x - this.er.pan.0) / zoom,
                        (pointer.1 - origin_y - this.er.pan.1) / zoom,
                    );
                    if this.er.link_from.is_some() {
                        this.er.link_pointer = Some(local);
                        cx.notify();
                        return;
                    }
                    let hit = layout(&ErGraph {
                        tables: hit_tables.clone(),
                        edges: Vec::new(),
                    })
                    .iter()
                    .enumerate()
                    .find(|(index, (x, y, width, height))| {
                        let (dx, dy) = this.er.positions.get(index).copied().unwrap_or((0.0, 0.0));
                        local.0 >= *x + dx
                            && local.0 <= *x + dx + width
                            && local.1 >= *y + dy
                            && local.1 <= *y + dy + height
                    })
                    .map(|(index, _)| index);
                    if this.er.hover != hit {
                        this.er.hover = hit;
                        changed = true;
                    }
                    if changed {
                        cx.notify();
                    }
                }),
            )
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseUpEvent, _window, cx| {
                    let dragged = this.er.drag_node.take();
                    this.er.drag = None;
                    if let Some((index, _, _, _, _)) = dragged {
                        // A finished card drag is remembered, so the diagram reopens as it was left.
                        if let (Some((dx, dy)), Some(scope)) = (
                            this.er.positions.get(&index).copied(),
                            this.er.scope.clone(),
                        ) {
                            if let (Some(table), Some(profile)) = (
                                this.er
                                    .graph
                                    .as_ref()
                                    .and_then(|graph| graph.tables.get(index))
                                    .map(|table| format!("{}.{}", table.schema, table.name)),
                                this.connections
                                    .get(scope.connection_index)
                                    .map(|node| node.profile.id.clone()),
                            ) {
                                this.set_er_layout(&profile, &scope.database, &table, (dx, dy));
                            }
                        }
                    }
                    let Some(from) = this.er.link_from.take() else {
                        return;
                    };
                    this.er.link_pointer = None;
                    let (origin_x, origin_y) = drop_origin.get();
                    let zoom = this.er.zoom.max(0.01);
                    let local = (
                        (f32::from(event.position.x) - origin_x - this.er.pan.0) / zoom,
                        (f32::from(event.position.y) - origin_y - this.er.pan.1) / zoom,
                    );
                    let boxes: Vec<(f32, f32, f32, f32)> = layout(&ErGraph {
                        tables: drop_tables.clone(),
                        edges: Vec::new(),
                    })
                    .iter()
                    .enumerate()
                    .map(|(index, (x, y, width, height))| {
                        let (dx, dy) = this.er.positions.get(&index).copied().unwrap_or((0.0, 0.0));
                        (x + dx, y + dy, *width, *height)
                    })
                    .collect();
                    let graph = ErGraph {
                        tables: drop_tables.clone(),
                        edges: Vec::new(),
                    };
                    this.er.link_offer = column_at(&graph, &boxes, local)
                        .filter(|(node, _)| *node != from.0)
                        .map(|(node, column)| (from.0, from.1, node, column));
                    cx.notify();
                }),
            )
            .child(edge_layer)
            .child(preview_layer)
            .child(cards)
            .child(note_strip)
            .child(link_bar)
            .into_any_element()
    }

    /// Turn the pending link into a real foreign key: load the child table as the target has it,
    /// add the key and let the driver's `save_table_schema` apply the `ALTER`.
    fn er_create_foreign_key(&mut self, cx: &mut Context<'_, Self>) {
        let Some((from, from_column, to, to_column)) = self.er.link_offer.take() else {
            return;
        };
        let (Some(graph), Some(scope)) = (self.er.graph.clone(), self.er.scope.clone()) else {
            return;
        };
        let (Some(child), Some(parent)) = (graph.tables.get(from), graph.tables.get(to)) else {
            return;
        };
        let (Some(child_column), Some(parent_column)) = (
            child
                .columns
                .get(from_column)
                .map(|column| column.name.clone()),
            parent
                .columns
                .get(to_column)
                .map(|column| column.name.clone()),
        ) else {
            return;
        };
        if child.placeholder || parent.placeholder {
            return;
        }
        let Some(connection) = self.connection_arc(scope.connection_index) else {
            return;
        };
        let connection_for_save = connection.clone();
        let table = child.name.clone();
        let referred = parent.name.clone();
        let referred_schema = if parent.schema == child.schema {
            String::new()
        } else {
            parent.schema.clone()
        };
        let database = scope.database.clone();
        let runtime = self.runtime.clone();
        let key = dbglass_core::ForeignKeyDef {
            name: format!("fk_{table}_{child_column}"),
            columns: vec![child_column],
            referenced_schema: referred_schema,
            referenced_table: referred,
            referenced_columns: vec![parent_column],
            on_delete: String::new(),
            on_update: String::new(),
        };
        self.er.linking = true;
        self.er.note = None;
        cx.notify();
        cx.spawn(async move |this, cx| {
            let database_for_read = database.clone();
            let table_for_read = table.clone();
            let loaded = runtime
                .spawn(async move {
                    connection
                        .table_schema(&database_for_read, &table_for_read)
                        .await
                })
                .await;
            let outcome = match loaded {
                Ok(Ok(original)) => {
                    let mut modified = original.clone();
                    modified.foreign_keys.push(key);
                    let connection = connection_for_save.clone();
                    let database = database.clone();
                    let table = table.clone();
                    match runtime
                        .spawn(async move {
                            connection
                                .save_table_schema(&database, &table, Some(&original), &modified)
                                .await
                        })
                        .await
                    {
                        Ok(Ok(())) => Ok(()),
                        Ok(Err(error)) => Err(error.to_string()),
                        Err(error) => Err(error.to_string()),
                    }
                }
                Ok(Err(error)) => Err(error.to_string()),
                Err(error) => Err(error.to_string()),
            };
            let _ = this.update(cx, |view, cx| {
                view.er.linking = false;
                match outcome {
                    Ok(()) => {
                        view.er.note = Some(t!("er.fk_created").to_string());
                        view.reload_er(cx);
                    }
                    Err(error) => {
                        view.er.note = Some(t!("er.fk_failed", error = error).to_string());
                        cx.notify();
                    }
                }
            });
        })
        .detach();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use dbglass_core::{ColumnDef, ForeignKeyDef};

    fn column(name: &str, primary_key: bool) -> ColumnDef {
        ColumnDef {
            name: name.to_string(),
            data_type: "integer".to_string(),
            nullable: !primary_key,
            primary_key,
            ..Default::default()
        }
    }

    fn key(from: &str, to_schema: &str, to_table: &str, to_column: &str) -> ForeignKeyDef {
        ForeignKeyDef {
            name: format!("fk_{from}"),
            columns: vec![from.to_string()],
            referenced_schema: to_schema.to_string(),
            referenced_table: to_table.to_string(),
            referenced_columns: vec![to_column.to_string()],
            on_delete: "CASCADE".to_string(),
            ..Default::default()
        }
    }

    fn table(
        name: &str,
        columns: Vec<ColumnDef>,
        keys: Vec<ForeignKeyDef>,
    ) -> (String, String, TableSchema) {
        (
            "public".to_string(),
            name.to_string(),
            TableSchema {
                columns,
                foreign_keys: keys,
                ..Default::default()
            },
        )
    }

    #[test]
    fn edges_pair_columns_in_key_order_and_mark_the_from_side() {
        let loaded = vec![
            table("users", vec![column("id", true)], Vec::new()),
            table(
                "orders",
                vec![column("id", true), column("user_id", false)],
                vec![key("user_id", "", "users", "id")],
            ),
        ];
        let graph = ErGraph::build("public", &loaded, false);
        assert_eq!(graph.tables.len(), 2);
        assert_eq!(graph.edges.len(), 1);
        let edge = &graph.edges[0];
        assert_eq!(edge.to_schema, "public");
        assert_eq!(edge.column_pairs(), vec![("user_id".into(), "id".into())]);
        let orders = graph
            .tables
            .iter()
            .find(|table| table.name == "orders")
            .expect("orders node");
        assert!(
            orders
                .columns
                .iter()
                .any(|column| column.name == "user_id" && column.foreign_key)
        );
        assert!(
            !orders
                .columns
                .iter()
                .any(|column| column.name == "id" && column.foreign_key)
        );
    }

    #[test]
    fn a_reference_into_an_unloaded_schema_becomes_a_placeholder() {
        let loaded = vec![table(
            "orders",
            vec![column("id", true)],
            vec![key("id", "sales", "invoices", "id")],
        )];
        let graph = ErGraph::build("public", &loaded, true);
        let placeholder = graph
            .tables
            .iter()
            .find(|table| table.placeholder)
            .expect("placeholder node");
        assert_eq!(placeholder.schema, "sales");
        assert_eq!(placeholder.name, "invoices");
        assert!(placeholder.columns.is_empty());
        assert_eq!(graph.edges.len(), 1);
    }

    #[test]
    fn only_related_drops_tables_without_keys() {
        let loaded = vec![
            table("users", vec![column("id", true)], Vec::new()),
            table(
                "orders",
                vec![column("id", true)],
                vec![key("id", "", "users", "id")],
            ),
            table("audit", vec![column("id", true)], Vec::new()),
        ];
        let related = ErGraph::build("public", &loaded, true);
        assert_eq!(related.tables.len(), 2);
        assert!(!related.tables.iter().any(|table| table.name == "audit"));
        let all = ErGraph::build("public", &loaded, false);
        assert_eq!(all.tables.len(), 3);
    }

    #[test]
    fn cards_never_overlap_and_rows_clear_the_tallest_card() {
        let loaded = vec![
            table("a", vec![column("id", true); 5], Vec::new()),
            table("b", vec![column("id", true)], Vec::new()),
            table("c", vec![column("id", true); 2], Vec::new()),
            table("d", vec![column("id", true)], Vec::new()),
        ];
        let graph = ErGraph::build("public", &loaded, false);
        let boxes = layout(&graph);
        assert_eq!(boxes.len(), 4);
        // Two columns of two: the second row starts below the first row's tallest card.
        assert!(boxes[2].1 >= boxes[0].1 + boxes[0].3);
        assert_eq!(boxes[2].0, boxes[0].0);
        assert!(
            boxes
                .iter()
                .all(|(_, _, width, height)| *width > 0.0 && *height > 0.0)
        );
    }

    #[test]
    fn a_drop_lands_on_the_column_under_the_pointer() {
        let loaded = vec![
            table(
                "users",
                vec![column("id", true), column("email", false)],
                Vec::new(),
            ),
            table("orders", vec![column("id", true)], Vec::new()),
        ];
        let graph = ErGraph::build("public", &loaded, false);
        let boxes = layout(&graph);
        // Middle of the users card's second row.
        let users = 0usize;
        let hit = column_at(
            &graph,
            &boxes,
            (
                boxes[users].0 + 20.0,
                boxes[users].1 + ER_NODE_HEADER + ER_NODE_PAD + ER_NODE_ROW * 1.5,
            ),
        );
        assert_eq!(hit, Some((users, 1)));
        // Outside every card.
        assert_eq!(column_at(&graph, &boxes, (-100.0, -100.0)), None);
    }

    #[test]
    fn the_cache_keeps_diagrams_apart_per_database() {
        let mut cache = ErCache::default();
        cache.insert("local", "shop", ErGraph::default());
        assert!(cache.get("local", "shop").is_some());
        assert!(cache.get("local", "blog").is_none());
    }

    #[test]
    fn neighbors_reach_along_keys_in_both_directions() {
        let loaded = vec![
            table("users", vec![column("id", true)], Vec::new()),
            table(
                "orders",
                vec![column("id", true), column("user_id", false)],
                vec![key("user_id", "", "users", "id")],
            ),
            table(
                "items",
                vec![column("id", true), column("order_id", false)],
                vec![key("order_id", "", "orders", "id")],
            ),
            table("audit_log", vec![column("id", true)], Vec::new()),
        ];
        let graph = ErGraph::build("public", &loaded, false);
        let index = |name: &str| {
            graph
                .tables
                .iter()
                .position(|table| table.name == name)
                .expect(name)
        };
        let orders = neighbor_set(&graph, index("orders"));
        assert!(orders.contains(&index("users")));
        assert!(orders.contains(&index("items")));
        assert!(!orders.contains(&index("audit_log")));
        assert_eq!(
            neighbor_set(&graph, index("audit_log")),
            HashSet::from([index("audit_log")])
        );
    }

    #[test]
    fn the_svg_and_dot_exports_name_every_table_and_edge() {
        let loaded = vec![
            table("users", vec![column("id", true)], Vec::new()),
            table(
                "orders",
                vec![column("id", true), column("user_id", false)],
                vec![key("user_id", "", "users", "id")],
            ),
        ];
        let graph = ErGraph::build("public", &loaded, false);
        let svg = svg_document(&graph);
        assert!(svg.starts_with("<svg"));
        assert!(svg.ends_with("</svg>\n"));
        assert!(svg.contains(">users<") && svg.contains(">orders<"));
        assert_eq!(svg.matches("<path").count(), 1);
        assert_eq!(svg.matches("<rect").count(), 3);
        let dot = dot_document(&graph);
        assert!(dot.contains("\"public.orders\" -> \"public.users\""));
        assert!(dot.contains("on delete CASCADE"));
        assert!(dot.trim_end().ends_with('}'));
    }
}
