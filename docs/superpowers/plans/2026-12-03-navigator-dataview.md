# Navigator on DataViewCtrl (DBeaver-style details + table sizes) Implementation Plan

> **For agentic workers:** REQUIRED SUB-SKILL: Use superpowers:subagent-driven-development (recommended) or superpowers:executing-plans to implement this plan task-by-task. Steps use checkbox (`- [ ]`) syntax for tracking.

**Goal:** The Connections tree shows each connection's details (`user@host:port/db`) in grey after its name, and each table's storage size right-aligned with a bar relative to the largest table in its folder, like DBeaver.

**Architecture:** `wx TreeCtrl` cannot custom-draw, so the navigator moves to `DataViewCtrl` + `CustomDataViewTreeModel` + two `DataViewCustomRenderer`s (name column, size column; header hidden). A new `app/src/nav_tree.rs` wraps them behind the subset of the `TreeCtrl` API that `connections.rs` already uses, so `connections.rs` changes mostly by type names. Sizes come from one bulk query per schema on the metadata lane, run after the Tables list is shown, cached in the items until Refresh (DBeaver's model, see "Research").

**Tech Stack:** Rust, wxDragon 0.9.23 (`widgets/dataview/{ctrl,model,renderer,events}.rs`), rsqldev-core `dialect`.

**Spec:** decisions from the 2026-12-03 session (tester feedback items 4 and 5; user chose "full DBeaver" over text labels). Research: DBeaver 26.1.5 `StatisticsNavigatorNodeRenderer` + `DBPObjectStatisticsCollector` (lazy, background, one query per schema, cached per session, bar relative to largest in folder, nothing drawn on error/0).

## Global Constraints

- No new crates. wxDragon stays 0.9.23; its `DataViewCtrl` has **no** `collapse` / `is_expanded` (no FFI): track expansion from `ItemExpanded` / `ItemCollapsed` events; collapse = delete + re-add the item (`item_deleted` / `item_added`), collapse all = `cleared()` + rebuild.
- Check before every commit: `cargo check --workspace --message-format short`. Core tests: `cargo test -p rsqldev-core`. Never release builds / bundle / Docker suite locally.
- UI never blocks: metadata via `Conn::meta_query`; callbacks hold `Weak` or Copy handles; no `Rc` cycles.
- Names into SQL only via `dialect::fill` (`{o}`) — never format raw.
- Code changes the copy target only on user selection: programmatic selection stays inside `crate::copy::quietly`; single-click preview (`open_object_as(.., true)`) keeps its `copy::is_quiet()` guard.
- Code, comments, commits in English; deliberate shortcuts marked `// ponytail: <ceiling + upgrade path>`.
- Commit per task, stage by path, push a few commits at once.

## Review Focus

1. **Item deleted while its query runs** (Refresh, Disconnect, rebuild during "Loading…") → the late result is dropped, no crash. Ids are `u64` looked up in the store, never raw pointers held across async (test in Task 2).
2. **Oracle without DBA_SEGMENTS, browsing another schema** → no size boxes, no error row, tree unaffected (Task 5 test + manual).
3. **Labels that differ from names** (Recycle Bin original name, `(Filtered)` folders) → sizes map by `Node::Obj.name`, not by label (Task 5 test).
4. **Selected row / dark theme** → name, grey details and size text stay readable (renderer uses the selected state flag; manual check both themes, Task 3).
5. **10k-table schema** → list appears first, sizes fill in later; expanding another node meanwhile still works (sizes run after the list on the meta lane; manual).

---

### Task 1: Size SQL and size formatting (core)

**Files:**
- Modify: `core/src/dialect.rs` (next to `databases_sql`; tests in its `mod tests`)

**Interfaces:**
- Produces: `pub fn sizes_sql(db: Db, dba: bool) -> Option<&'static str>` — template with `{o}`, columns `(name, bytes)`; `pub fn fmt_size(bytes: u64) -> String`.

- [ ] **Step 1: Write failing tests**

```rust
#[test]
fn table_sizes_sql_per_engine() {
    for db in [Db::Oracle, Db::Postgres, Db::Mysql, Db::Mssql, Db::Clickhouse] {
        assert!(sizes_sql(db, true).unwrap().contains("{o}"), "{db:?}");
    }
    assert!(sizes_sql(Db::Oracle, true).unwrap().contains("TABLE PARTITION"));
    assert!(sizes_sql(Db::Oracle, false).unwrap().contains("user_segments"));
    assert!(sizes_sql(Db::Sqlite, true).is_none() && sizes_sql(Db::Duckdb, true).is_none());
}

#[test]
fn size_labels_binary_whole_units() {
    assert_eq!(fmt_size(0), "0");
    assert_eq!(fmt_size(512), "512");
    assert_eq!(fmt_size(1024), "1K");
    assert_eq!(fmt_size(65_536), "64K");
    assert_eq!(fmt_size(4 * 1024 * 1024 + 1), "4M");
    assert_eq!(fmt_size(264 * 1024 * 1024), "264M");
    assert_eq!(fmt_size(3 << 30), "3G");
}
```

- [ ] **Step 2:** `cargo test -p rsqldev-core table_sizes size_labels` → FAIL (not defined).
- [ ] **Step 3: Implement.** `fmt_size`: largest of B/K/M/G/T where value ≥ 1, integer division (no decimals). `sizes_sql` (`dba` only matters for Oracle):
  - Oracle dba: `SELECT segment_name, SUM(bytes) FROM dba_segments WHERE owner = '{o}' AND segment_type IN ('TABLE', 'TABLE PARTITION', 'TABLE SUBPARTITION') GROUP BY segment_name`
  - Oracle !dba: same over `user_segments` without the owner filter (caller uses it only for the own schema).
  - Postgres: `SELECT c.relname, pg_total_relation_size(c.oid) FROM pg_class c JOIN pg_namespace n ON n.oid = c.relnamespace WHERE n.nspname = '{o}' AND c.relkind IN ('r', 'p', 'm')`
  - Mysql: `SELECT table_name, data_length + index_length FROM information_schema.tables WHERE table_schema = '{o}'`
  - Mssql: `SELECT t.name, SUM(a.total_pages) * 8192 FROM sys.tables t JOIN sys.schemas s ON s.schema_id = t.schema_id JOIN sys.partitions p ON p.object_id = t.object_id JOIN sys.allocation_units a ON a.container_id = p.partition_id WHERE s.name = '{o}' GROUP BY t.name`
  - Clickhouse: `SELECT table, sum(bytes_on_disk) FROM system.parts WHERE database = '{o}' AND active GROUP BY table`
  - Sqlite / Duckdb: `None`. `// ponytail: LOB segments not counted (DBeaver neither); add dba_lobs join if users ask.`
- [ ] **Step 4:** tests PASS.
- [ ] **Step 5:** commit `Dialect: per-engine table size query and size labels`.

### Task 2: Item store (pure data, no UI)

**Files:**
- Create: `app/src/nav_tree.rs` (store part + `#[cfg(test)] mod tests`); add `mod nav_tree;` in `app/src/main.rs`.

**Interfaces:**
- Produces:
  - `#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)] pub struct NavItem(u64);` (0 = root)
  - `pub struct Item { pub node: Node, pub text: String, pub detail: String, pub icon: String, pub colour: Option<(u8,u8,u8)>, pub bold: bool, pub size: Option<u64>, pub child_max: u64, pub expandable: bool }` (`icon` = name for `crate::icons::bitmap`, e.g. `icons::for_kind(k).to_string()` or `icons::conn_icon(..)`; `child_max` = largest `size` among this item's children, kept by the store so painting never scans siblings)
  - `Store::set_size(&mut self, it: NavItem, size: Option<u64>) -> Option<NavItem>`: sets the size and recomputes the parent's `child_max`; returns the parent when its `child_max` changed (caller then refreshes that folder's rows).
  - `pub struct Store` with: `add(&mut self, parent: NavItem, item: Item) -> NavItem`, `delete(&mut self, it: NavItem) -> Vec<NavItem>` (subtree ids removed, deepest first), `delete_children(&mut self, it) -> Vec<NavItem>`, `get(&self, it) -> Option<&Item>`, `get_mut`, `parent(&self, it) -> Option<NavItem>`, `children(&self, it) -> &[NavItem]`, `clear(&mut self)`.
  - Storage: `HashMap<u64, Entry>` where `Entry { item: Box<Item>, parent: u64, children: Vec<u64> }`; the `Box` address is the model's item pointer (stable while the entry lives); `fn ptr(&self, it) -> Option<*mut Item>` and `fn id_of(&self, p: *const Item) -> Option<NavItem>` (reverse map `HashMap<usize, u64>`).

- [ ] **Step 1: Failing tests** `store_child_max`: folder F with children 64K, 4M → `get(F).child_max == 4M`; `set_size(4M child, None)` → `child_max == 64K` and returns `Some(F)`. `store_tree_ops`: add root children A, B; add A1 under A; `children(root) == [A, B]`, `parent(A1) == Some(A)`; `delete(A)` returns `[A1, A]`; then `get(A1).is_none()`, `id_of(old A1 ptr).is_none()`, `children(root) == [B]`. `store_stale_id`: `get(NavItem(999)).is_none()`, `delete_children` of a deleted id returns empty.
- [ ] **Step 2:** `cargo test -p rsqldev nav_tree` → FAIL.
- [ ] **Step 3:** implement `Store` (ids from a counter, never reused).
- [ ] **Step 4:** PASS.
- [ ] **Step 5:** commit `Navigator: item store for the DataView tree`.

### Task 3: `NavTree` widget (DataViewCtrl + model + renderers)

**Files:**
- Modify: `app/src/nav_tree.rs`

**Interfaces:**
- Consumes: `Store`, `NavItem`, `Item` (Task 2); `rsqldev_core::dialect::fmt_size` (Task 1); `crate::icons::bitmap(name, px)`; `crate::theme::{c, p}` (`p().muted` for details).
- Produces `#[derive(Clone, Copy)] pub struct NavTree` (holds `DataViewCtrl` + a `'static` handle to `Rc<RefCell<Store>>` and the model, e.g. thread_local slot keyed by ctrl, so it stays `Copy` like `TreeCtrl`). Methods mirroring the `TreeCtrl` calls in `connections.rs` / `main.rs`:
  `builder(parent: &dyn WxWidget) -> NavTree`, `is_valid`, `root() -> NavItem`, `append(parent, item: Item) -> Option<NavItem>`, `delete_all`, `delete_children(it)`, `children(it) -> Vec<NavItem>`, `parent(it) -> Option<NavItem>`, `node(it) -> Node` (`Node::Leaf` if gone), `text(it) -> Option<String>`, `set_text(it, &str)`, `set_detail(it, &str)`, `set_colour(it, Option<(u8,u8,u8)>, bold: bool)`, `set_icon(it, String)`, `set_size(it, Option<u64>)`, `expand(it)`, `collapse(it)` (delete+re-add, children kept in store), `collapse_all()` (`cleared()`), `is_expanded(it)` (set tracked from events), `ensure_visible(it)`, `select(it)`, `selection() -> Option<NavItem>`; events `on_expanding(Fn(NavItem))`, `on_activated(Fn(NavItem))`, `on_context_menu(Fn(NavItem))`, `on_selection_changed(Fn())`, `on_set_focus(Fn())`; `widget()` for sizers / `popup_menu` / `ui::info`.
- Model: `get_children` = store children as `*mut Item`; `is_container` = `expandable || has children`; `get_value(col 0)` = `Variant` string `"{icon}\u{1f}{text}\u{1f}{detail}\u{1f}{rrggbb or empty}\u{1f}{0|1 bold}"`; `get_value(col 1)` = `"{size}\u{1f}{parent.child_max}"` or empty. Each `set_*` calls `model.item_changed(ptr)`; `append` → `item_added`; deletes → `item_deleted` **before** freeing the `Box`.
- Renderers: col 0 draws 16-DIP bitmap (cache `HashMap<&'static str, Bitmap>` in a thread_local — no SVG rasterising per paint), name (bold / colour), then 8 px gap and detail in `p().muted`; when the selected-state bit is set, draw both texts in the system highlighted-text colour. Col 1 (width 60, right edge): nothing when size is `None` or 0; else 50×(row-4) frame, filled bar `max(1, w*size/max)`, `fmt_size` right-aligned. Style `DataViewStyle::Single | NoHeader`; col 0 is the expander column and takes the rest of the width (`set_column_width` on resize).

- [ ] **Step 1: Spike gate (macOS).** Temporarily construct a `NavTree` in `Navigator::new` beside the old tree under env `RSQLDEV_NAVTREE=1`, fill 3 fake connections with details and a fake Tables folder with sizes 64K / 4M / 264M. Run `RSQLDEV_CONFIG_DIR=/tmp/cfg RSQLDEV_NAVTREE=1 cargo run -p rsqldev`. Pass = icons, grey details, bars visible; expand arrow works; double-click / right-click / selection events print; light + dark theme readable. **Fail → stop, report to user, fall back to text labels in `TreeCtrl`.**
- [ ] **Step 2:** remove the spike scaffold, keep `NavTree`.
- [ ] **Step 3:** `cargo check --workspace --message-format short` clean; `cargo test -p rsqldev nav_tree` PASS.
- [ ] **Step 4:** commit `Navigator: DataView tree widget with details and size columns`.

### Task 4: Switch the Connections navigator to `NavTree`

**Files:**
- Modify: `app/src/connections.rs` (`Navigator { panel, tree: NavTree }`, `TreeItemId` → `NavItem`, `add()` builds an `Item`; drop `set_image_list` / `tree_images`), `app/src/main.rs` (only if it touches `nav.tree`; today it uses `nav.panel`, `reload`, `reveal`, `expand_conn`, `expand_first`).

**Interfaces:**
- Consumes: `NavTree` API (Task 3).
- Produces: unchanged `Navigator` public API (`new`, `reload`, `reveal`, `expand_conn`, `expand_first`, `refresh`).

- [ ] **Step 1:** port every `tree.*` call 1:1 (list: `add_root`, `append_item_with_data`, `delete_all_items`, `delete_children`, `get_first_child`/`get_next_sibling` → `children`, `get_item_parent`, `get_root_item`, `get_custom_data` → `node`, `get_item_text`/`set_item_text`, `set_item_text_colour`+`set_item_bold` → `set_colour`, `set_item_image` → `set_icon`, `expand`, `collapse`, `collapse_all`, `is_expanded`, `ensure_visible`, `select_item`, `get_selection`, events). Connection rows get `detail = details(c)` (existing fn, `connections.rs:872`). Copy (Cmd+C) copies `Node`'s name (`Conn(name)` / `Obj.name`), not the drawn label.
- [ ] **Step 2:** `cargo check --workspace --message-format short` clean.
- [ ] **Step 3: Self-test.** `RSQLDEV_CONFIG_DIR=/tmp/cfg RSQLDEV_SELFTEST="<sqlite conn>" cargo run -p rsqldev` → `SELFTEST connected …` lines, exit 0 (uses `expand_first`).
- [ ] **Step 4: Manual checklist (macOS):** connect via expand; Schemas ▸ other schema; Tables list; columns under a table; Refresh on folder; Apply/Clear Filter label; Disconnect collapses + icon badge; Collapse All; single-click preview + double-click pin; right-click menus (Drop, Quick DDL, Rename); `reveal` from Find DB Object selects the node; Cmd+C copies the name; INVALID objects red; colour-tagged connection bold/colour.
- [ ] **Step 5:** commit `Navigator: Connections tree on DataViewCtrl, connection details in grey`.

### Task 5: Table sizes in the Tables folder

**Files:**
- Modify: `app/src/connections.rs` (after the `Node::Kind` fill for `dialect::TABLE`), `core/src/config.rs` (`Prefs.nav_sizes: bool`, serde default `true`), `app/src/prefs.rs` (checkbox "Show table sizes in the Connections tree").

**Interfaces:**
- Consumes: `dialect::sizes_sql`, `dialect::fill`, `NavTree::set_size`, `Conn::meta_query`.
- Produces: `fn sizes_by_name(children: &[(NavItem, Node)], rows: &[Vec<Cell>]) -> Vec<(NavItem, Option<u64>)>` (pure: map name → bytes onto children whose `Node::Obj.name` matches; others `None`), applied via `NavTree::set_size` and an Oracle `dba` probe cached per connection name in a `thread_local! HashMap<String, bool>`.

- [ ] **Step 1: Failing test** `sizes_map_by_name_not_label`: folder with children `Obj{name:"BIN$x"}` labelled `"ORDERS"` and `Obj{name:"T1"}`; rows `[("BIN$x","100"),("T1","2048"),("GONE","5")]` → sizes `Some(100)`, `Some(2048)`; unknown row ignored; a child missing from rows gets `None`.
- [ ] **Step 2:** FAIL → implement `sizes_by_name` → PASS.
- [ ] **Step 3: Wire.** When `prefs.nav_sizes` and the folder kind is `TABLE` and `sizes_sql(db, dba)` is `Some`: after the list fill, `meta_query(fill(db, sql, owner, ""))`; on `Ok` → `sizes_by_name` + `set_size` each (skip if the folder id is gone); on `Err` for Oracle with `dba=true` → mark probe false and, only if `owner` equals the connection's own schema, retry with `sizes_sql(Oracle, false)`; other errors → nothing shown. Refresh on the folder re-runs it (it reloads the list).
- [ ] **Step 4:** `cargo check` clean, `cargo test -p rsqldev nav_tree sizes` PASS, `cargo test -p rsqldev-core` PASS.
- [ ] **Step 5: Manual:** Postgres + Oracle (DBA and non-DBA user, own and other schema) + SQLite (no boxes); toggle the preference off → no size query (check status / logs).
- [ ] **Step 6:** commit `Connections tree: table sizes with a bar, one query per schema`.

### Task 6: Release notes and CI

- [ ] **Step 1:** push `develop`; watch `gh run list` — Windows and Linux legs build the DataView code (native `wxDataViewCtrl` on Windows is generic, GTK native); fix compile issues only.
- [ ] **Step 2:** add the features to the next `CHANGELOG.md` entry when the user asks for a release.
