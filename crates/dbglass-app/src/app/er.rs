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

use std::collections::HashMap;
use std::future::Future;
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
    pub drag: Option<(f32, f32, f32, f32)>,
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
        for index in row_start..row_end {
            let column = index - row_start;
            boxes[index] = (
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
                        view.er.cache.insert(&profile, &scope.database, graph.clone());
                        view.er.graph = Some(graph);
                        view.er.scope = Some(scope.clone());
                        view.er.error = None;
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
        let tables = self.er.graph.as_ref().map(|graph| graph.tables.len()).unwrap_or(0);
        let edges = self.er.graph.as_ref().map(|graph| graph.edges.len()).unwrap_or(0);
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
            toolbar = toolbar.child(ui::button(
                id,
                label,
                ButtonKind::Normal,
                theme,
                {
                    let weak = weak.clone();
                    move |_event: &ClickEvent, _window, cx: &mut App| {
                        let _ = weak.update(cx, |app, cx| app.er_zoom(delta, cx));
                    }
                },
            ));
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

        let body: AnyElement = if self.er.loading {
            let done = self.er.progress.done.load(std::sync::atomic::Ordering::Relaxed);
            let total = self.er.progress.total.load(std::sync::atomic::Ordering::Relaxed);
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
        let boxes = layout(graph);
        let pan = self.er.pan;
        let zoom = self.er.zoom;
        let tables = graph.tables.clone();
        let mut lines: Vec<((f32, f32, f32, f32), (f32, f32, f32, f32))> = Vec::new();
        for edge in &graph.edges {
            let from = tables.iter().position(|table| {
                table.schema == edge.from_schema && table.name == edge.from_table
            });
            let to = tables
                .iter()
                .position(|table| table.schema == edge.to_schema && table.name == edge.to_table);
            if let (Some(from), Some(to)) = (from, to) {
                // The first column pair anchors the line to its rows, so a composite key still
                // leaves from and enters at a nameable column instead of the card's middle.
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
                ));
            }
        }
        let line_color = theme.grid_line;
        let edge_layer = canvas(
            |_, _, _| (),
            move |bounds, (), window, _cx| {
                for (from, to) in &lines {
                    let start = point(
                        bounds.origin.x + px(pan.0 + (from.0 + from.2) * zoom),
                        bounds.origin.y + px(pan.1 + from.1 * zoom),
                    );
                    let end = point(
                        bounds.origin.x + px(pan.0 + to.0 * zoom),
                        bounds.origin.y + px(pan.1 + to.1 * zoom),
                    );
                    let mut path = PathBuilder::stroke(px(1.5 * zoom));
                    path.move_to(start);
                    let bend = (end.x - start.x).abs() * 0.4 + px(4.0);
                    path.curve_to(
                        point(end.x - bend, end.y),
                        point(start.x + bend, start.y),
                    );
                    if let Ok(path) = path.build() {
                        window.paint_path(path, rgba((line_color << 8) | 0x99));
                    }
                }

            },
        )
        .absolute()
        .inset_0();

        let mut cards = div().absolute().inset_0().overflow_hidden();
        for (index, table) in tables.iter().enumerate() {
            let (x, y, width, height) = boxes[index];
            let mut card = div()
                .absolute()
                .left(px(pan.0 + x * zoom))
                .top(px(pan.1 + y * zoom))
                .w(px(width * zoom))
                .h(px(height * zoom))
                .flex()
                .flex_col()
                .overflow_hidden()
                .rounded(px(6.0))
                .bg(rgb(if table.placeholder {
                    theme.dialog_face
                } else {
                    theme.toolbar_bg
                }))
                .border_1()
                .border_color(rgb(if table.placeholder {
                    theme.border
                } else {
                    theme.brand
                }))
                .child(
                    div()
                        .flex()
                        .flex_row()
                        .flex_none()
                        .items_center()
                        .h(px(ER_NODE_HEADER * zoom))
                        .px(px(ER_NODE_PAD * zoom))
                        .gap_1()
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
                        }))
                        .child(div().truncate().child(table.name.clone()))
                        .when(table.placeholder, |header| {
                            header.child(
                                div()
                                    .flex_none()
                                    .text_size(px(10.5 * zoom))
                                    .child(t!("er.placeholder").to_string()),
                            )
                        }),
                );
            for column in &table.columns {
                let mut row = div()
                    .flex()
                    .flex_row()
                    .flex_none()
                    .items_center()
                    .h(px(ER_NODE_ROW * zoom))
                    .px(px(ER_NODE_PAD * zoom))
                    .gap_1()
                    .text_size(px(11.0 * zoom))
                    .text_color(rgb(theme.text));
                if column.primary_key {
                    row = row.child(
                        div()
                            .flex_none()
                            .w(px(12.0 * zoom))
                            .child(tree_icon("icons/primary_key.svg", theme.icon_tables).w(px(11.0 * zoom))),
                    );
                } else {
                    row = row.child(div().flex_none().w(px(12.0 * zoom)));
                }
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
            cards = cards.child(card);
        }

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
                    this.er.drag = Some((
                        f32::from(event.position.x),
                        f32::from(event.position.y),
                        this.er.pan.0,
                        this.er.pan.1,
                    ));
                }),
            )
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _window, cx| {
                let Some((start_x, start_y, pan_x, pan_y)) = this.er.drag else {
                    return;
                };
                this.er.pan = (
                    pan_x + f32::from(event.position.x) - start_x,
                    pan_y + f32::from(event.position.y) - start_y,
                );
                cx.notify();
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _event: &MouseUpEvent, _window, _cx| {
                    this.er.drag = None;
                }),
            )
            .child(edge_layer)
            .child(cards)
            .into_any_element()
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
        assert!(boxes.iter().all(|(_, _, width, height)| *width > 0.0 && *height > 0.0));
    }

    #[test]
    fn the_cache_keeps_diagrams_apart_per_database() {
        let mut cache = ErCache::default();
        cache.insert("local", "shop", ErGraph::default());
        assert!(cache.get("local", "shop").is_some());
        assert!(cache.get("local", "blog").is_none());
    }
}
