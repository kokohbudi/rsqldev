//! Connections navigator (tree) and the New / Edit Database Connection dialog.

use crate::conn::{Conn, ConnRef};
use crate::nav_tree::{Item, NavItem, NavTree};
use rsqldev_core::config::{self, ConnConfig};
use rsqldev_core::dialect;
use rsqldev_core::registry::{self, Kind};
use std::collections::BTreeMap;
use wxdragon::prelude::*;

#[derive(Clone, Debug)]
pub enum Node {
    Folder,
    Conn(String),
    Schemas { conn: String },
    Schema { conn: String, owner: String },
    Kind { conn: String, owner: String, kind: &'static str },
    Obj { conn: String, owner: String, kind: &'static str, name: String },
    Leaf,
    Loading,
}

#[derive(Clone, Copy)]
pub struct Navigator {
    pub panel: Panel,
    pub tree: NavTree,
}

/// 0xRRGGBB → (r, g, b).
fn rgb(c: u32) -> (u8, u8, u8) {
    ((c >> 16) as u8, (c >> 8) as u8, c as u8)
}

thread_local! {
    /// Oracle size query per connection name: false once dba_segments failed (absent = try it).
    static DBA: std::cell::RefCell<std::collections::HashMap<String, bool>> = Default::default();
    /// (connection, owner, Tables folder) with a size query queued: repeated Refresh must not
    /// pile more onto the serial metadata lane. Per folder: the same schema can be listed twice
    /// (own schema and under Other Users).
    static SIZING: std::cell::RefCell<std::collections::HashSet<(String, String, u64)>> = Default::default();
}

/// A `SIZING` entry, removed when dropped: after the reply, or with a callback that never
/// runs (connection closed meanwhile).
struct Sizing((String, String, u64));

impl Sizing {
    /// None when a size query for `key` is already queued.
    fn start(key: (String, String, u64)) -> Option<Sizing> {
        SIZING.with(|s| s.borrow_mut().insert(key.clone())).then_some(Sizing(key))
    }
}

impl Drop for Sizing {
    fn drop(&mut self) {
        let _ = SIZING.try_with(|s| s.borrow_mut().remove(&self.0));
    }
}

/// Run `f` on the next UI tick: tree rebuilds must not run inside the view's own expand
/// handling (they delete the item being expanded).
fn later(f: impl FnOnce() + 'static) {
    let mut f = Some(f);
    crate::hub::every_tick(move || {
        if let Some(f) = f.take() {
            f();
        }
        false
    });
}

/// Rows of a load, handed over once all of them are in (see `Navigator::load`).
type Done = Box<dyn FnOnce(Vec<Item>)>;

/// Map (name, bytes) rows onto a folder's children by object name (not label); children
/// without a row, non-objects and unparsable byte counts get None.
fn sizes_by_name(children: &[(NavItem, Node)], rows: &[Vec<rsqldev_core::Cell>]) -> Vec<(NavItem, Option<u64>)> {
    // Drivers may hand NUMBER back as "123" or "123.0".
    let bytes = |s: &str| s.parse::<u64>().ok().or_else(|| s.parse::<f64>().ok().filter(|f| f.is_finite() && *f >= 0.0).map(|f| f as u64));
    let by_name: std::collections::HashMap<&str, u64> = rows.iter().filter_map(|r| Some((r.first()?.as_deref()?, bytes(r.get(1)?.as_deref()?.trim())?))).collect();
    children.iter().map(|(it, n)| (*it, if let Node::Obj { name, .. } = n { by_name.get(name.as_str()).copied() } else { None })).collect()
}

const M_CONNECT: i32 = 7101;
const M_DISCONNECT: i32 = 7102;
const M_WORKSHEET: i32 = 7103;
const M_PROPS: i32 = 7104;
const M_DELETE: i32 = 7105;
const M_REFRESH: i32 = 7106;
const M_OPEN: i32 = 7107;
const M_DROP: i32 = 7109;
const M_DDL: i32 = 7111;
const M_COMPILE: i32 = 7112;
const M_NEW_TABLE: i32 = 7114;
const M_EDIT_TABLE: i32 = 7115;
const M_NEW_INDEX: i32 = 7116;
const M_REBUILD: i32 = 7117;
const M_FILTER: i32 = 7118;
const M_CLEAR_FILTER: i32 = 7119;
const M_DDL_CLIP: i32 = 7120;
const M_DDL_FILE: i32 = 7121;
const M_RENAME_CONN: i32 = 7122;
const M_DUP_CONN: i32 = 7123;
const M_RECONNECT: i32 = 7124;
const M_EDIT_SOURCE: i32 = 7125;
const M_RENAME_OBJ: i32 = 7126;
const M_TRIG_ON: i32 = 7127;
const M_TRIG_OFF: i32 = 7128;
const M_RUN: i32 = 7129;
const M_NEW_OBJ: i32 = 7130;
const M_EDIT_SEQ: i32 = 7131;
const M_COMPILE_INVALID: i32 = 7132;
const M_MV_REFRESH: i32 = 7133;
const M_LINK_TEST: i32 = 7134;
const M_FLASHBACK: i32 = 7135;
const M_PURGE: i32 = 7136;
const M_PURGE_ALL: i32 = 7137;
const M_JOB_RUN: i32 = 7138;
const M_JOB_STOP: i32 = 7139;
const M_JOB_ON: i32 = 7140;
const M_JOB_OFF: i32 = 7141;
const M_NEW_USER: i32 = 7142;
const M_EDIT_USER: i32 = 7143;
const M_GRANT: i32 = 7144;
const M_REVOKE: i32 = 7145;
const M_DROP_USER: i32 = 7146;

/// New / Edit User, Grant, Revoke, Drop User (Oracle). Passwords stay out of the shown
/// statements and error messages; `done` refreshes the tree.
fn user_action(id: i32, c: ConnRef, user: String, done: std::rc::Rc<dyn Fn()>) {
    use crate::table_menu::{F, form};
    use rsqldev_core::table_actions as ta;
    let p = crate::app().frame;
    let (stmts, pw) = match id {
        M_NEW_USER => {
            let Some(v) = form(&p, "New User", vec![F::Text("User name:", String::new()), F::Password("Password:"), F::Password("Confirm password:"), F::Text("Default tablespace:", "USERS".into()), F::Text("Temporary tablespace:", "TEMP".into()), F::Check("Unlimited quota on the default tablespace", true), F::Text("Grant (comma separated):", "CREATE SESSION".into())]) else { return };
            if v[1] != v[2] {
                return crate::ui::error(&p, "The passwords differ.");
            }
            let u = ta::UserSpec { name: v[0].clone(), password: v[1].clone(), default_ts: v[3].clone(), temp_ts: v[4].clone(), quota_unlimited: v[5] == "1", grants: v[6].split(',').map(str::trim).filter(|s| !s.is_empty()).map(String::from).collect(), ..Default::default() };
            (ta::create_user(&u), u.password)
        }
        M_EDIT_USER => {
            let Some(v) = form(&p, &format!("Edit User {user}"), vec![F::Password("New password (empty = unchanged):"), F::Password("Confirm password:"), F::Text("Default tablespace (empty = unchanged):", String::new()), F::Text("Temporary tablespace (empty = unchanged):", String::new()), F::Check("Unlimited quota on the default tablespace", false), F::Choice("Account:", vec!["unchanged".into(), "Lock".into(), "Unlock".into()]), F::Check("Expire the password (change at next login)", false)]) else { return };
            if v[0] != v[1] {
                return crate::ui::error(&p, "The passwords differ.");
            }
            let lock = match v[5].as_str() {
                "Lock" => Some(true),
                "Unlock" => Some(false),
                _ => None,
            };
            let u = ta::UserSpec { name: user.clone(), password: v[0].clone(), default_ts: v[2].clone(), temp_ts: v[3].clone(), quota_unlimited: v[4] == "1", lock, expire: v[6] == "1", ..Default::default() };
            (ta::alter_user(&u), u.password)
        }
        M_GRANT | M_REVOKE => {
            let revoke = id == M_REVOKE;
            let mut f = vec![F::Text("Privileges / roles (comma separated):", String::new())];
            if !revoke {
                f.push(F::Check("With admin option", false));
            }
            let Some(v) = form(&p, &format!("{} {user}", if revoke { "Revoke from" } else { "Grant to" }), f) else { return };
            (ta::grant(&v[0], &user, v.get(1).is_some_and(|a| a == "1"), revoke).map(|s| vec![s]), String::new())
        }
        _ => {
            let Some(v) = form(&p, &format!("Drop User {user}"), vec![F::Check("Cascade (also drop the user's objects)", false)]) else { return };
            (Ok(vec![ta::drop_user(&user, v[0] == "1")]), String::new())
        }
    };
    let stmts = match stmts {
        Ok(s) => s,
        Err(e) => return crate::ui::error(&p, &e),
    };
    let shown = ta::masked(&stmts, &pw);
    let text = shown.iter().map(|s| format!("{s};")).collect::<Vec<_>>().join("\n");
    if crate::ui::confirm_sql(&p, &format!("Run on {}?", c.borrow().cfg.name), &text) {
        crate::table_editor::run_shown(c, stmts, shown, 0, done);
    }
}

/// "MATERIALIZED VIEW" → "Materialized View".
fn title(kind: &str) -> String {
    kind.split(' ').map(|w| w[..1].to_string() + &w[1..].to_lowercase()).collect::<Vec<_>>().join(" ")
}

/// A worksheet on `conn` holding `text` (templates, generated statements).
fn sheet_with(conn: &str, text: String) {
    crate::app().connect(conn, move |c| {
        let app = crate::app();
        app.open_worksheet(c);
        if let Some(ws) = app.current_sheet() {
            ws.editor.set_text(&text);
        }
    });
}

/// Saved name filter of a tree folder (Apply Filter…).
fn filter_of(conn: &str, owner: &str, kind: &str) -> Option<String> {
    crate::app().conns.borrow().iter().find(|c| c.name == conn)?.filters.get(&config::filter_key(owner, kind)).cloned()
}

impl Navigator {
    pub fn new(parent: &dyn WxWidget) -> Navigator {
        let panel = Panel::builder(parent).build();
        let bar = BoxSizer::builder(Orientation::Horizontal).build();
        let add = crate::icons::tool(&panel, "new", "New Connection…");
        let refresh = crate::icons::tool(&panel, "refresh", "Refresh");
        let filter = crate::icons::tool(&panel, "filter", "Apply Filter… (on Tables, Views, …)");
        let collapse = crate::icons::tool(&panel, "collapse", "Collapse All");
        bar.add(&add, 0, SizerFlag::All, 3);
        bar.add(&refresh, 0, SizerFlag::All, 3);
        bar.add(&filter, 0, SizerFlag::All, 3);
        bar.add(&collapse, 0, SizerFlag::All, 3);
        let tree = NavTree::builder(&panel);
        let s = BoxSizer::builder(Orientation::Vertical).build();
        s.add_sizer(&bar, 0, SizerFlag::Expand, 0);
        s.add(&tree.widget(), 1, SizerFlag::Expand, 0);
        panel.set_sizer(s, true);
        let nav = Navigator { panel, tree };
        add.on_click(move |_| crate::app().new_connection());
        collapse.on_click(move |_| {
            // The selection moves to its top-level row, the one still visible, as in TreeCtrl.
            let top = tree.selection().map(|mut s| {
                while let Some(p) = tree.parent(s).filter(|&p| p != tree.root()) {
                    s = p;
                }
                s
            });
            crate::copy::quietly(|| {
                tree.collapse_all();
                if let Some(t) = top {
                    tree.select(t);
                }
            });
        });
        filter.on_click(move |_| match tree.selection().map(|i| (tree.node(i), i)) {
            Some((Node::Kind { conn, owner, kind }, i)) => nav.set_filter(i, &conn, &owner, kind, true),
            _ => crate::ui::info(&panel, "Select a folder (Tables, Views, …) under a connection to filter it."),
        });
        refresh.on_click(move |_| {
            if let Some(i) = tree.selection() {
                nav.refresh(i);
            }
        });
        // Ctrl+C / Cmd+C copies the selected node's name (connection, table, column, ...), not
        // the drawn label. Registered on focus, selecting, activating and the context menu
        // (Windows: focus events may not arrive); rebuilds from code run quietly.
        let copy_target = move || {
            crate::copy::set(move || {
                if !tree.is_valid() {
                    return false;
                }
                let name = tree.selection().and_then(|i| match tree.node(i) {
                    Node::Conn(name) | Node::Obj { name, .. } | Node::Schema { owner: name, .. } => Some(name),
                    _ => tree.text(i),
                });
                if let Some(t) = name.filter(|t| !t.is_empty()) {
                    Clipboard::get().set_text(&t);
                }
                true
            })
        };
        tree.on_set_focus(copy_target);
        tree.on_expanding(move |i| nav.expanding(i));
        tree.on_activated(move |i| {
            copy_target();
            nav.activated(i)
        });
        tree.on_context_menu(move |i| {
            // Right-click does not select the row on macOS.
            crate::copy::quietly(|| tree.select(i));
            copy_target();
            nav.context_menu(i);
        });
        tree.on_selection_changed(move || {
            copy_target();
            // Single click (or arrow keys) shows the object in the reusable preview tab; a
            // right-click selecting the row (Windows) opens the context menu only.
            let right = tree.take_right_click();
            if crate::copy::is_quiet() || right {
                return;
            }
            if let Some(Node::Obj { conn, owner, kind, name }) = tree.selection().map(|i| tree.node(i)) {
                crate::app().open_object_as(&conn, &owner, kind, &name, true);
            }
        });
        nav
    }

    /// Expand the first connection and its Tables folder (self-test screenshots).
    pub fn expand_first(&self) {
        if let Some(&c) = self.tree.children(self.tree.root()).first() {
            self.tree.expand(c);
            crate::copy::quietly(|| self.tree.select(c));
        }
    }

    /// Select `owner.name` in the tree, expanding (and loading) the path to it: the object
    /// viewer's "select in navigator", like IntelliJ's select-in-project. Gives up quietly
    /// after 15 s or when a step is missing.
    pub fn reveal(&self, conn: &str, schema: &str, owner: &str, kind: &'static str, name: &str) {
        let nav = *self;
        let (conn, owner, name) = (conn.to_string(), owner.to_string(), name.to_string());
        // Own schema: folders right under the connection; other schemas under Schemas ▸ owner.
        let own = owner.eq_ignore_ascii_case(schema);
        let steps: Vec<Box<dyn Fn(&Node) -> bool>> = {
            let (c1, c2, o1, o2, n1) = (conn.clone(), conn.clone(), owner.clone(), owner.clone(), name.clone());
            let mut v: Vec<Box<dyn Fn(&Node) -> bool>> = vec![Box::new(move |n| matches!(n, Node::Conn(c) if *c == c1))];
            if !own {
                v.push(Box::new(move |n| matches!(n, Node::Schemas { conn } if *conn == c2)));
                v.push(Box::new(move |n| matches!(n, Node::Schema { owner, .. } if owner.eq_ignore_ascii_case(&o1))));
            }
            v.push(Box::new(move |n| matches!(n, Node::Kind { kind: k, owner, .. } if *k == kind && owner.eq_ignore_ascii_case(&o2))));
            v.push(Box::new(move |n| matches!(n, Node::Obj { name: x, .. } if *x == n1)));
            v
        };
        let (mut at, mut step) = (self.tree.root(), 0usize);
        // Expanded once per row: a cancelled or failed connect collapses it again, and asking
        // for the password over and over would be worse than giving up.
        let mut asked: Option<NavItem> = None;
        let start = std::time::Instant::now();
        crate::hub::every_tick(move || {
            if !nav.tree.is_valid() || start.elapsed().as_secs() > 15 {
                return false;
            }
            // Wait while a load replaces the Loading placeholder; a not yet loaded row has no
            // children until it is expanded.
            // Gone meanwhile (Disconnect, Refresh, reload).
            if at != nav.tree.root() && nav.tree.parent(at).is_none() {
                return false;
            }
            if nav.first_child_is_loading(at) || (nav.tree.is_expandable(at) && nav.tree.children(at).is_empty() && !nav.tree.is_expanded(at)) {
                if !nav.tree.is_expanded(at) {
                    if asked == Some(at) {
                        return false;
                    }
                    asked = Some(at);
                    nav.tree.expand(at);
                }
                return true;
            }
            // Connections can sit in folders: look one folder level deep at the top.
            let found = nav.child_where(at, &steps[step]).or_else(|| {
                (step == 0).then(|| nav.tree.children(at).into_iter().filter(|&c| matches!(nav.tree.node(c), Node::Folder)).find_map(|f| nav.child_where(f, &steps[0]))).flatten()
            });
            let Some(next) = found else { return false };
            step += 1;
            if step == steps.len() {
                crate::copy::quietly(|| nav.tree.select(next));
                nav.tree.ensure_visible(next);
                return false;
            }
            nav.tree.expand(next);
            at = next;
            true
        });
    }

    /// Expand and select connection `name`'s node (connections can sit one folder deep).
    pub fn expand_conn(&self, name: &str) {
        let root = self.tree.root();
        let is = |n: &Node| matches!(n, Node::Conn(c) if c == name);
        let found = self.child_where(root, &is).or_else(|| self.tree.children(root).into_iter().filter(|&c| matches!(self.tree.node(c), Node::Folder)).find_map(|f| self.child_where(f, &is)));
        if let Some(i) = found {
            self.tree.expand(i);
            crate::copy::quietly(|| self.tree.select(i));
        }
    }

    fn child_where(&self, i: NavItem, f: &dyn Fn(&Node) -> bool) -> Option<NavItem> {
        self.tree.children(i).into_iter().find(|&c| f(&self.tree.node(c)))
    }

    /// Tree icon of connection `name`: its engine's icon, with the "open" badge when `up`.
    fn conn_icon(name: &str, up: bool) -> String {
        let driver = crate::app().conns.borrow().iter().find(|c| c.name == name).map(|c| c.driver.clone()).unwrap_or_default();
        crate::icons::conn_icon(&driver, up)
    }

    fn set_conn_icon(&self, i: NavItem, name: &str, up: bool) {
        self.tree.set_icon(i, Self::conn_icon(name, up));
    }

    /// A row for node `n`. `expandable` rows show an expander and load their children
    /// (behind a Loading placeholder) when first expanded.
    fn item(text: &str, n: Node, expandable: bool) -> Item {
        let icon = match &n {
            Node::Conn(name) => Self::conn_icon(name, crate::app().open_conn(name).is_some()),
            Node::Folder => "folder".into(),
            Node::Schemas { .. } | Node::Schema { .. } => "user".into(),
            Node::Kind { kind, .. } | Node::Obj { kind, .. } => crate::icons::for_kind(kind).into(),
            Node::Leaf => "column".into(),
            Node::Loading => String::new(),
        };
        Item { node: n, text: text.into(), detail: String::new(), icon, colour: None, bold: false, size: None, child_max: 0, expandable }
    }

    fn add(&self, parent: NavItem, text: &str, n: Node, expandable: bool) -> Option<NavItem> {
        self.tree.append(parent, Self::item(text, n, expandable))
    }

    fn add_loading(&self, i: NavItem) {
        self.add(i, "Loading…", Node::Loading, false);
    }

    /// Rebuild the top level from saved connections, grouped by folder.
    pub fn reload(&self, conns: &[ConnConfig]) {
        crate::copy::quietly(|| self.rebuild(conns));
    }

    fn rebuild(&self, conns: &[ConnConfig]) {
        let t = self.tree;
        t.delete_all();
        let root = t.root();
        let mut folders: BTreeMap<&str, NavItem> = BTreeMap::new();
        let mut sorted: Vec<&ConnConfig> = conns.iter().collect();
        sorted.sort_by_key(|c| (c.folder.to_lowercase(), c.name.to_lowercase()));
        for c in sorted {
            let parent = if c.folder.is_empty() {
                root
            } else if let Some(&f) = folders.get(c.folder.as_str()) {
                f
            } else {
                let Some(f) = self.add(root, &c.folder, Node::Folder, false) else { continue };
                folders.insert(&c.folder, f);
                f
            };
            let mut it = Self::item(&c.name, Node::Conn(c.name.clone()), true);
            it.detail = details(c);
            if let Some(c) = config::conn_colour(&c.color) {
                it.colour = Some(rgb(c));
                it.bold = true;
            }
            t.append(parent, it);
        }
    }

    fn first_child_is_loading(&self, i: NavItem) -> bool {
        self.tree.children(i).first().is_some_and(|&c| matches!(self.tree.node(c), Node::Loading))
    }

    /// `collapse` is emulated (delete + re-add) and drops a selection inside `i`: move it
    /// to `i`, as TreeCtrl does.
    fn collapse(&self, i: NavItem) {
        self.keeping_selection(i, || self.tree.collapse(i));
    }

    /// Run `f`, which re-adds `i` to the view (collapse, expander change); a selection on or
    /// inside `i` ends up on `i`.
    fn keeping_selection(&self, i: NavItem, f: impl FnOnce()) {
        let t = self.tree;
        let inside = t.selection().is_some_and(|mut s| loop {
            if s == i {
                break true;
            }
            match t.parent(s) {
                Some(p) if p != t.root() => s = p,
                _ => break false,
            }
        });
        crate::copy::quietly(|| {
            f();
            if inside {
                t.select(i);
            }
        });
    }

    /// A load came back: with no children the expander goes, like TreeCtrl (Refresh brings
    /// it back), instead of re-querying on every expand.
    fn settle(&self, i: NavItem) {
        if self.tree.children(i).is_empty() {
            self.keeping_selection(i, || self.tree.set_expandable(i, false));
        }
    }

    fn expanding(&self, i: NavItem) {
        // A schema's folders need no query: added at once, while the view is about to open it.
        if let Node::Schema { conn, owner } = self.tree.node(i) {
            if let (true, Some(c)) = (self.tree.children(i).is_empty(), crate::app().open_conn(&conn)) {
                let kind = c.borrow().kind;
                self.tree.append_many(i, Self::folder_items(&conn, &owner, kind));
            }
            return;
        }
        // Not loaded yet: no children (rows added in bulk) or the Loading placeholder.
        if self.tree.children(i).is_empty() {
            if matches!(self.tree.node(i), Node::Folder | Node::Leaf | Node::Loading) {
                return;
            }
            self.add_loading(i);
        } else if !self.first_child_is_loading(i) {
            return;
        }
        let nav = *self;
        match self.tree.node(i) {
            // An open connection answers at once, inside this expand handler: rebuild later.
            Node::Conn(name) => crate::app().try_connect(&name.clone(), move |c| {
                later(move || {
                    if nav.tree.parent(i).is_none() {
                        return;
                    }
                    let Some(c) = c else {
                        // Cancelled or failed: closed again, Loading kept, so the next expand
                        // connects again.
                        return nav.collapse(i);
                    };
                    let (owner, kind) = (c.borrow().schema.clone(), c.borrow().kind);
                    let mut items = Self::folder_items(&name, &owner, kind);
                    items.push(Self::item(dialect::schemas_label(kind), Node::Schemas { conn: name.clone() }, true));
                    nav.set_conn_icon(i, &name, true);
                    nav.fill(i, items);
                    nav.tree.expand(i);
                });
            }),
            Node::Schemas { conn } => self.load(i, &conn.clone(), None, move |_, rows, done| {
                done(rows.into_iter().filter_map(|r| r.into_iter().next().flatten()).map(|o| Self::item(&o, Node::Schema { conn: conn.clone(), owner: o.clone() }, true)).collect())
            }),
            Node::Kind { conn, owner, kind } => {
                let c = crate::app().open_conn(&conn);
                let db = c.map(|c| c.borrow().kind).unwrap_or(Kind::Sqlite);
                let sql = dialect::list_sql(db, kind, &owner);
                let pat = filter_of(&conn, &owner, kind);
                self.load(i, &conn.clone(), sql, move |db, rows, done| {
                    let expandable = dialect::children_sql(db, kind).is_some() || dialect::extra_children_sql(db, kind).is_some();
                    let red = rgb(crate::theme::p().invalid);
                    let mut items = Vec::with_capacity(rows.len());
                    for r in rows {
                        let Some(name) = r.first().cloned().flatten() else { continue };
                        // ponytail: filtered client side (the full list is fetched, only matches go
                        // into the tree); push the pattern into list_sql if huge schemas need it.
                        if pat.as_deref().is_some_and(|p| !config::name_matches(p, &name)) {
                            continue;
                        }
                        let n = Node::Obj { conn: conn.clone(), owner: owner.clone(), kind, name: name.clone() };
                        // A third column, when listed, is the label (Recycle Bin: original name).
                        let label = r.get(2).cloned().flatten().unwrap_or_else(|| name.clone());
                        let mut it = Self::item(&label, n, expandable);
                        if r.get(1).and_then(|s| s.as_deref()) == Some("INVALID") {
                            it.colour = Some(red);
                        }
                        items.push(it);
                    }
                    done(items);
                    if kind == dialect::TABLE && crate::app().prefs().nav_sizes {
                        nav.load_sizes(i, &conn, &owner);
                    }
                });
            }
            Node::Obj { conn, owner, kind, name } => {
                let c = crate::app().open_conn(&conn);
                let db = c.map(|c| c.borrow().kind).unwrap_or(Kind::Sqlite);
                let extra = dialect::extra_children_sql(db, kind).map(|s| dialect::fill(db, s, &owner, &name));
                let leaves = |rows: Vec<Vec<rsqldev_core::Cell>>| -> Vec<Item> {
                    rows.into_iter()
                        .map(|r| {
                            let name = r.first().cloned().flatten().unwrap_or_default();
                            let detail = r.get(1).cloned().flatten().unwrap_or_default();
                            let text = if detail.trim().is_empty() { name } else { format!("{name} ({})", detail.trim().to_uppercase()) };
                            Self::item(&text, Node::Leaf, false)
                        })
                        .collect()
                };
                // Columns first (if any), then members / arguments / partitions: one fill
                // once both are in.
                match dialect::children_sql(db, kind).map(|s| dialect::fill(db, &s, &owner, &name)) {
                    Some(cols) => self.load(i, &conn.clone(), Some(cols), move |_, rows, done| {
                        let mut items = leaves(rows);
                        let (Some(extra), Some(c)) = (extra, crate::app().open_conn(&conn)) else { return done(items) };
                        Conn::meta_query(&c, &extra, move |r| {
                            if let Ok(r) = r {
                                items.extend(leaves(r.rows));
                            }
                            done(items);
                        });
                    }),
                    None => self.load(i, &conn, extra, move |_, rows, done| done(leaves(rows))),
                }
            }
            _ => {}
        }
    }

    /// The object folders (Tables, Views, …) of `owner`.
    fn folder_items(conn: &str, owner: &str, kind: Kind) -> Vec<Item> {
        dialect::folders(kind)
            .iter()
            .map(|&(label, k)| {
                let text = if filter_of(conn, owner, k).is_some() { format!("{label} (Filtered)") } else { label.to_string() };
                Self::item(&text, Node::Kind { conn: conn.into(), owner: owner.into(), kind: k }, true)
            })
            .collect()
    }

    /// Replace `i`'s children (the Loading placeholder) with `items` in one bulk update,
    /// keeping a selection inside `i`; no children drop the expander.
    fn fill(&self, i: NavItem, items: Vec<Item>) {
        self.keeping_selection(i, || {
            self.tree.replace_children(i, items);
        });
        self.settle(i);
    }

    /// Run a metadata query; `fill` turns its rows into `i`'s children and hands them to
    /// `done`, at once or after a further query.
    fn load(&self, i: NavItem, conn: &str, sql: Option<String>, fill: impl FnOnce(Kind, Vec<Vec<rsqldev_core::Cell>>, Done) + 'static) {
        let Some(c) = crate::app().open_conn(conn) else { return };
        let kind = c.borrow().kind;
        let sql = sql.unwrap_or_else(|| dialect::schemas_sql(kind).to_string());
        let nav = *self;
        Conn::meta_query(&c, &sql, move |r| {
            let done: Done = Box::new(move |items| nav.fill(i, items));
            match r {
                Ok(r) => fill(kind, r.rows, done),
                Err(e) => done(vec![Self::item(&format!("Error: {e}"), Node::Leaf, false)]),
            }
        });
    }

    /// Tables folder `i` is filled: one size query for the schema, then the bars. Errors show
    /// nothing. Oracle tries dba_segments once per connection, else user_segments (login
    /// user's tables only: the query returns nothing for other schemas). Skipped while one
    /// for the same schema is queued.
    fn load_sizes(&self, i: NavItem, conn: &str, owner: &str) {
        if self.tree.children(i).is_empty() {
            return;
        }
        let Some(c) = crate::app().open_conn(conn) else { return };
        let db = c.borrow().kind;
        let dba = db == Kind::Oracle && DBA.with(|d| d.borrow().get(conn).copied().unwrap_or(true));
        let Some(tpl) = dialect::sizes_sql(db, dba) else { return };
        let Some(guard) = Sizing::start((conn.to_string(), owner.to_string(), i.0)) else { return };
        let sql = dialect::fill(db, tpl, owner, "");
        let nav = *self;
        let (conn, owner) = (conn.to_string(), owner.to_string());
        Conn::meta_query(&c, &sql, move |r| {
            drop(guard);
            match r {
                Ok(r) => {
                    if nav.tree.parent(i).is_none() {
                        return;
                    }
                    let kids: Vec<(NavItem, Node)> = nav.tree.children(i).into_iter().map(|k| (k, nav.tree.node(k))).collect();
                    nav.tree.set_sizes(&sizes_by_name(&kids, &r.rows));
                }
                // ponytail: any error (not only ORA-00942 / ORA-01031) turns dba_segments off for
                // the session; upgrade = flip only on those two codes.
                Err(_) if dba => {
                    DBA.with(|d| d.borrow_mut().insert(conn.clone(), false));
                    if nav.tree.parent(i).is_some() {
                        nav.load_sizes(i, &conn, &owner);
                    }
                }
                Err(_) => {}
            }
        });
    }

    pub fn refresh(&self, i: NavItem) {
        match self.tree.node(i) {
            n @ (Node::Conn(_) | Node::Schemas { .. } | Node::Schema { .. } | Node::Kind { .. } | Node::Obj { .. }) => {
                self.collapse(i);
                // An empty load dropped the expander: back for the reload.
                self.keeping_selection(i, || self.tree.set_expandable(i, true));
                self.tree.delete_children(i);
                // A schema's folders come without a query (see `expanding`).
                if !matches!(n, Node::Schema { .. }) {
                    self.add_loading(i);
                }
                self.tree.expand(i);
            }
            _ => {}
        }
    }

    /// Apply Filter… (`ask`) or Clear Filter on a folder: saved with the connection, the folder
    /// reloads with only the matching names and is labelled "(Filtered)".
    fn set_filter(&self, i: NavItem, conn: &str, owner: &str, kind: &'static str, ask: bool) {
        let pat = if ask {
            let cur = filter_of(conn, owner, kind).unwrap_or_default();
            match crate::ui::ask(&self.panel, "Name filter (% or * = any characters, _ = one character, plain text = contains):", "Apply Filter", &cur) {
                Some(p) => p.trim().to_string(),
                None => return,
            }
        } else {
            String::new()
        };
        let app = crate::app();
        {
            let mut cs = app.conns.borrow_mut();
            let Some(c) = cs.iter_mut().find(|c| c.name == conn) else { return };
            let key = config::filter_key(owner, kind);
            if pat.is_empty() {
                c.filters.remove(&key);
            } else {
                c.filters.insert(key, pat.clone());
            }
        }
        // Saved directly: App::save_conns would rebuild (and collapse) the whole tree.
        if let Err(e) = config::save_connections(&app.conns.borrow()) {
            crate::ui::error(&self.panel, &format!("Saving the filter failed: {e}"));
        }
        let base = self.tree.text(i).unwrap_or_default().trim_end_matches(" (Filtered)").to_string();
        self.tree.set_text(i, &if pat.is_empty() { base } else { format!("{base} (Filtered)") });
        self.refresh(i);
    }

    fn activated(&self, i: NavItem) {
        match self.tree.node(i) {
            Node::Conn(name) => crate::app().connect(&name, move |c| crate::app().open_worksheet(c)),
            Node::Obj { conn, owner, kind, name } => crate::app().open_object(&conn, &owner, kind, &name),
            _ => {}
        }
    }

    fn context_menu(&self, i: NavItem) {
        let node = self.tree.node(i);
        let mut b = Menu::builder();
        match &node {
            Node::Conn(name) => {
                let up = crate::app().open_conn(name).is_some();
                b = if up { b.append_item(M_DISCONNECT, "Disconnect", "").append_item(M_RECONNECT, "Reconnect", "") } else { b.append_item(M_CONNECT, "Connect", "") };
                b = b
                    .append_item(M_WORKSHEET, "Open SQL Worksheet", "")
                    .append_separator()
                    .append_item(M_PROPS, "Properties…", "")
                    .append_item(M_RENAME_CONN, "Rename…", "")
                    .append_item(M_DUP_CONN, "Duplicate", "Same settings and saved password under a new name")
                    .append_item(M_DELETE, "Delete Connection", "")
                    .append_item(M_REFRESH, "Refresh", "");
            }
            Node::Obj { kind, conn, .. } => {
                b = b.append_item(M_OPEN, "Open", "").append_item(M_REFRESH, "Refresh", "");
                // Directories, public synonyms and the recycle bin have no owner DDL here.
                let special = matches!(*kind, dialect::DIRECTORY | dialect::PUBLIC_SYNONYM | dialect::RECYCLE | dialect::JOB);
                if !special {
                    b = b.append_item(M_DDL, "Quick DDL ▸ Worksheet", "").append_item(M_DDL_CLIP, "Quick DDL ▸ Clipboard", "").append_item(M_DDL_FILE, "Quick DDL ▸ Save to File…", "");
                }
                b = b.append_separator();
                let db = crate::app().open_conn(conn).map(|c| c.borrow().kind);
                if *kind == dialect::JOB {
                    b = b
                        .append_item(M_JOB_RUN, "Run", "Run the job now, in the background")
                        .append_item(M_JOB_STOP, "Stop", "")
                        .append_item(M_JOB_ON, "Enable", "")
                        .append_item(M_JOB_OFF, "Disable", "");
                }
                if *kind == dialect::RECYCLE {
                    b = b.append_item(M_FLASHBACK, "Flashback (Restore)", "FLASHBACK TABLE ... TO BEFORE DROP").append_item(M_PURGE, "Purge…", "");
                }
                if *kind == dialect::MVIEW && matches!(db, Some(Kind::Oracle | Kind::Postgres)) {
                    b = b.append_item(M_MV_REFRESH, "Refresh Data", "Complete refresh of the materialized view");
                }
                if *kind == dialect::DBLINK && db == Some(Kind::Oracle) {
                    b = b.append_item(M_LINK_TEST, "Test", "SELECT * FROM dual over the link");
                }
                if *kind == dialect::SEQUENCE && db.is_some_and(|db| dialect::sequence_sql(db, "o", "n").is_some()) {
                    b = b.append_item(M_EDIT_SEQ, "Edit…", "ALTER SEQUENCE with the current settings, in a worksheet");
                }
                if matches!(*kind, dialect::PACKAGE | dialect::PROCEDURE | dialect::FUNCTION | dialect::TRIGGER | dialect::TYPE | dialect::VIEW) {
                    b = b.append_item(M_EDIT_SOURCE, "Edit…", "The source as CREATE OR REPLACE in a worksheet: Run Script (F5) compiles it, errors are marked");
                }
                if *kind == dialect::TABLE {
                    b = b
                        .append_item(M_EDIT_TABLE, "Edit…", "Columns, keys, constraints, indexes and storage, with the DDL shown first")
                        .append_item(M_NEW_INDEX, "New Index…", "");
                }
                // Rebuild needs only the index name on these engines.
                if *kind == dialect::INDEX && matches!(db, Some(Kind::Oracle | Kind::Postgres | Kind::Sqlite)) {
                    b = b.append_item(M_REBUILD, "Rebuild", "");
                }
                let oracle = db == Some(Kind::Oracle);
                if oracle && matches!(*kind, dialect::PROCEDURE | dialect::FUNCTION) {
                    b = b.append_item(M_RUN, "Run…", "A worksheet with a block calling it, one variable per argument");
                }
                if oracle && matches!(*kind, dialect::PACKAGE | dialect::PROCEDURE | dialect::FUNCTION | dialect::TRIGGER | dialect::VIEW | dialect::TYPE) {
                    b = b.append_item(M_COMPILE, "Compile", "");
                }
                if oracle && *kind == dialect::TRIGGER {
                    b = b.append_item(M_TRIG_ON, "Enable", "").append_item(M_TRIG_OFF, "Disable", "");
                }
                if db.is_some_and(|db| rsqldev_core::table_actions::rename_object(db, kind, "o", "n", "x", "o").is_ok()) {
                    b = b.append_item(M_RENAME_OBJ, "Rename…", "");
                }
                if *kind != dialect::TABLE && *kind != dialect::RECYCLE {
                    b = b.append_item(M_DROP, "Drop…", "");
                }
            }
            Node::Kind { conn, owner, kind } => {
                if *kind == dialect::TABLE {
                    b = b.append_item(M_NEW_TABLE, "New Table…", "").append_separator();
                } else if crate::app().open_conn(conn).is_some_and(|c| dialect::create_template(c.borrow().kind, kind, owner).is_some()) {
                    b = b.append_item(M_NEW_OBJ, &format!("New {}…", title(kind)), "A CREATE template in a worksheet").append_separator();
                }
                let oracle = crate::app().open_conn(conn).is_some_and(|c| c.borrow().kind == Kind::Oracle);
                if oracle && matches!(*kind, dialect::PACKAGE | dialect::PROCEDURE | dialect::FUNCTION | dialect::TRIGGER | dialect::TYPE | dialect::VIEW | dialect::MVIEW) {
                    b = b.append_item(M_COMPILE_INVALID, "Compile Invalid", "Recompile the schema's invalid objects (DBMS_UTILITY.COMPILE_SCHEMA)").append_separator();
                }
                if *kind == dialect::RECYCLE {
                    b = b.append_item(M_PURGE_ALL, "Purge Recycle Bin…", "PURGE RECYCLEBIN").append_separator();
                }
                b = b.append_item(M_FILTER, "Apply Filter…", "Show only the names matching a pattern");
                if filter_of(conn, owner, kind).is_some() {
                    b = b.append_item(M_CLEAR_FILTER, "Clear Filter", "");
                }
                b = b.append_separator().append_item(M_REFRESH, "Refresh", "");
            }
            Node::Schemas { conn } | Node::Schema { conn, .. } => {
                if crate::app().open_conn(conn).is_some_and(|c| c.borrow().kind == Kind::Oracle) {
                    b = match &node {
                        Node::Schemas { .. } => b.append_item(M_NEW_USER, "New User…", ""),
                        _ => b
                            .append_item(M_EDIT_USER, "Edit User…", "Password, tablespaces, quota, lock / unlock, expire")
                            .append_item(M_GRANT, "Grant…", "System privileges or roles")
                            .append_item(M_REVOKE, "Revoke…", "")
                            .append_item(M_DROP_USER, "Drop User…", ""),
                    };
                    b = b.append_separator();
                }
                b = b.append_item(M_REFRESH, "Refresh", "");
            }
            _ => return,
        }
        let mut m = b.build();
        if let Node::Obj { kind: dialect::TABLE, conn, .. } = &node {
            if let Some(c) = crate::app().open_conn(conn) {
                crate::table_menu::append(&m, c.borrow().kind);
            }
        }
        let nav = *self;
        m.on_selected(move |e| nav.menu(e.get_id(), i, node.clone()));
        self.tree.widget().popup_menu(&mut m, None);
        m.destroy_menu();
    }

    fn menu(&self, id: i32, i: NavItem, node: Node) {
        let app = crate::app();
        let node_copy = node.clone();
        match (id, node) {
            (M_REFRESH, _) => self.refresh(i),
            (M_FILTER | M_CLEAR_FILTER, Node::Kind { conn, owner, kind }) => self.set_filter(i, &conn, &owner, kind, id == M_FILTER),
            (M_CONNECT, Node::Conn(_)) => self.tree.expand(i),
            (M_DISCONNECT, Node::Conn(name)) => {
                let nav = *self;
                app.end_work(Some(&name.clone()), move || {
                    crate::app().disconnect(&name);
                    nav.set_conn_icon(i, &name, false);
                    nav.collapse(i);
                    nav.tree.delete_children(i);
                    nav.add_loading(i);
                });
            }
            (M_RENAME_CONN, Node::Conn(name)) => app.rename_connection(&name),
            (M_DUP_CONN, Node::Conn(name)) => app.duplicate_connection(&name),
            (M_RECONNECT, Node::Conn(name)) => {
                let nav = *self;
                app.end_work(Some(&name.clone()), move || {
                    crate::app().disconnect(&name);
                    // Expanding the Loading placeholder connects again.
                    nav.refresh(i);
                });
            }
            (M_WORKSHEET, Node::Conn(name)) => app.connect(&name, move |c| crate::app().open_worksheet(c)),
            (M_PROPS, Node::Conn(name)) => app.edit_connection(&name),
            (M_DELETE, Node::Conn(name)) => {
                if crate::ui::confirm(&self.panel, &format!("Delete connection \"{name}\"?")) {
                    app.delete_connection(&name);
                }
            }
            (id, Node::Obj { conn, owner, name, .. }) if crate::table_menu::handles(id) => {
                let Some(c) = app.open_conn(&conn) else { return };
                // Refresh the table list (renames, drops, copies) once the statements ran.
                let nav = *self;
                let done: std::rc::Rc<dyn Fn()> = std::rc::Rc::new(move || {
                    if let Some(p) = nav.tree.parent(i) {
                        nav.refresh(p);
                    }
                });
                crate::table_menu::run(id, c, owner, name, done);
            }
            (M_OPEN, Node::Obj { conn, owner, kind, name }) => app.open_object(&conn, &owner, kind, &name),
            (M_NEW_USER | M_EDIT_USER | M_GRANT | M_REVOKE | M_DROP_USER, Node::Schemas { conn } | Node::Schema { conn, .. }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                let user = if let Node::Schema { owner, .. } = &node_copy { owner.clone() } else { String::new() };
                let nav = *self;
                // Refresh the user list (the Other Users folder) afterwards.
                let target = if id == M_NEW_USER { i } else { nav.tree.parent(i).unwrap_or(i) };
                user_action(id, c, user, std::rc::Rc::new(move || nav.refresh(target)));
            }
            (M_COMPILE_INVALID | M_PURGE_ALL, Node::Kind { conn, owner, .. }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                let (sql, what) = if id == M_PURGE_ALL { ("PURGE RECYCLEBIN".to_string(), "Purge the recycle bin? Dropped tables can no longer be restored.") } else { (rsqldev_core::table_actions::compile_invalid(&owner), "Recompile the invalid objects of the schema?") };
                if crate::ui::confirm_sql(&self.panel, what, &sql) {
                    let nav = *self;
                    Conn::work_query(&c, &sql, move |r| match r {
                        Ok(_) => nav.refresh(i),
                        Err(e) => crate::ui::error(&nav.panel, &e),
                    });
                }
            }
            (M_LINK_TEST, Node::Obj { conn, name, .. }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                if !name.chars().all(|ch| ch.is_ascii_alphanumeric() || "_$#.@".contains(ch)) {
                    return crate::ui::info(&self.panel, "This database link name needs to be tested by hand.");
                }
                let panel = self.panel;
                Conn::meta_query(&c, &format!("SELECT * FROM dual@{name}"), move |r| match r {
                    Ok(_) => crate::ui::info(&panel, &format!("Database link {name}: OK")),
                    Err(e) => crate::ui::error(&panel, &format!("Database link {name} failed:\n{e}")),
                });
            }
            (M_NEW_OBJ, Node::Kind { conn, owner, kind }) => {
                if let Some(t) = app.open_conn(&conn).and_then(|c| dialect::create_template(c.borrow().kind, kind, &owner)) {
                    sheet_with(&conn, t);
                }
            }
            (M_EDIT_SEQ, Node::Obj { conn, owner, name, .. }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                let db = c.borrow().kind;
                let Some(sql) = dialect::sequence_sql(db, &owner, &name) else { return };
                Conn::meta_query(&c, &sql, move |r| match r.map(|r| r.rows.into_iter().next()) {
                    Ok(Some(row)) => sheet_with(&conn, dialect::alter_sequence(db, &owner, &name, &row)),
                    Ok(None) => crate::ui::info(&crate::app().frame, &format!("Sequence {name} not found.")),
                    Err(e) => crate::ui::error(&crate::app().frame, &e),
                });
            }
            (M_RUN, Node::Obj { conn, owner, name, .. }) => {
                if let Some(c) = app.open_conn(&conn) {
                    crate::worksheet::run_plsql_on(c, &format!("{owner}.{name}"));
                }
            }
            (M_EDIT_SOURCE, Node::Obj { conn, owner, kind, name }) => app.quick_ddl(&conn, &owner, kind, &name, crate::QuickDdl::Worksheet),
            (M_DDL | M_DDL_CLIP | M_DDL_FILE, Node::Obj { conn, owner, kind, name }) => {
                let to = match id {
                    M_DDL_CLIP => crate::QuickDdl::Clipboard,
                    M_DDL_FILE => crate::QuickDdl::File,
                    _ => crate::QuickDdl::Worksheet,
                };
                app.quick_ddl(&conn, &owner, kind, &name, to);
            }
            (M_NEW_TABLE, Node::Kind { conn, owner, .. }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                let nav = *self;
                crate::table_editor::create(c, owner, move || nav.refresh(i));
            }
            (M_EDIT_TABLE | M_NEW_INDEX, Node::Obj { conn, owner, name, .. }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                let nav = *self;
                let start = if id == M_NEW_INDEX { crate::table_editor::Start::Indexes } else { crate::table_editor::Start::Columns };
                crate::table_editor::edit(c, owner, name, start, move || nav.refresh(i));
            }
            (_, Node::Obj { conn, owner, kind, name }) => {
                let Some(c) = app.open_conn(&conn) else { return };
                let db = c.borrow().kind;
                let q = dialect::qualified(db, &owner, &name);
                let sql = match id {
                    M_DROP => {
                        let stmt = match (db, kind) {
                            (Kind::Postgres, dialect::FUNCTION | dialect::PROCEDURE) => format!("DROP {kind} {}.{name}", dialect::quote(db, &owner)),
                            (Kind::Postgres, dialect::TRIGGER) => return crate::ui::info(&self.panel, "Drop the trigger from its table's Triggers tab (needs ON table)."),
                            // Index nodes are `table.index` here.
                            (Kind::Mysql | Kind::Mssql, dialect::INDEX) => match name.split_once('.') {
                                Some((t, i)) => format!("DROP INDEX {} ON {}", dialect::quote(db, i), dialect::qualified(db, &owner, t)),
                                None => return,
                            },
                            // Oracle names a database link bare (dots belong to the name) and
                            // only its owner can drop it.
                            (Kind::Oracle, dialect::DBLINK) if !owner.eq_ignore_ascii_case(&c.borrow().schema) => {
                                return crate::ui::info(&self.panel, &format!("Only its owner can drop a database link: connect as {owner}."));
                            }
                            (Kind::Oracle, dialect::DBLINK) if name.chars().all(|ch| ch.is_ascii_alphanumeric() || "_$#.@".contains(ch)) => format!("DROP DATABASE LINK {name}"),
                            (Kind::Oracle, dialect::DBLINK) => return crate::ui::info(&self.panel, "This database link name needs to be dropped by hand."),
                            (Kind::Oracle, dialect::DIRECTORY) => format!("DROP DIRECTORY {}", dialect::quote(db, &name)),
                            (Kind::Oracle, dialect::JOB) => rsqldev_core::table_actions::job_action(&owner, &name, "DROP"),
                            (Kind::Oracle, dialect::PUBLIC_SYNONYM) => format!("DROP PUBLIC SYNONYM {}", dialect::quote(db, &name)),
                            _ => format!("DROP {kind} {q}"),
                        };
                        if !crate::ui::confirm_sql(&self.panel, &format!("Drop {kind} {q}?"), &stmt) {
                            return;
                        }
                        stmt
                    }
                    M_COMPILE => format!("ALTER {} {q} COMPILE", if kind == dialect::PACKAGE { "PACKAGE" } else { kind }),
                    M_MV_REFRESH => match rsqldev_core::table_actions::refresh_mview(db, &owner, &name) {
                        Ok(s) => s,
                        Err(e) => return crate::ui::info(&self.panel, &e),
                    },
                    M_JOB_RUN | M_JOB_STOP | M_JOB_ON | M_JOB_OFF => {
                        let action = match id {
                            M_JOB_RUN => "RUN",
                            M_JOB_STOP => "STOP",
                            M_JOB_ON => "ENABLE",
                            _ => "DISABLE",
                        };
                        let s = rsqldev_core::table_actions::job_action(&owner, &name, action);
                        if id == M_JOB_STOP && !crate::ui::confirm_sql(&self.panel, &format!("Stop job {q}?"), &s) {
                            return;
                        }
                        s
                    }
                    M_FLASHBACK | M_PURGE => {
                        let s = rsqldev_core::table_actions::recycle(&name, id == M_FLASHBACK);
                        if id == M_PURGE && !crate::ui::confirm_sql(&self.panel, "Purge it from the recycle bin? It can no longer be restored.", &s) {
                            return;
                        }
                        s
                    }
                    M_TRIG_ON | M_TRIG_OFF => match rsqldev_core::table_actions::trigger_state(db, &owner, &name, id == M_TRIG_ON) {
                        Ok(s) => s,
                        Err(e) => return crate::ui::info(&self.panel, &e),
                    },
                    M_RENAME_OBJ => {
                        let Some(new) = crate::ui::ask(&self.panel, "New name:", &format!("Rename {}", kind.to_lowercase()), &rsqldev_core::ddl::shown(db, &name)) else { return };
                        match rsqldev_core::table_actions::rename_object(db, kind, &owner, &name, &new, &c.borrow().schema) {
                            Ok(s) if crate::ui::confirm_sql(&self.panel, &format!("Rename {kind} {q}?"), &s) => s,
                            Ok(_) => return,
                            Err(e) => return crate::ui::info(&self.panel, &e),
                        }
                    }
                    M_REBUILD => match rsqldev_core::ddl::rebuild_index(db, &owner, "", &name) {
                        Some(s) if crate::ui::confirm_sql(&self.panel, &format!("Rebuild index {q}?"), &s) => s,
                        _ => return,
                    },
                    _ => return,
                };
                let nav = *self;
                Conn::work_query(&c, &sql, move |r| match r {
                    Ok(_) => {
                        if let Some(p) = nav.tree.parent(i) {
                            nav.refresh(p);
                        }
                    }
                    Err(e) => crate::ui::error(&nav.panel, &e),
                });
            }
            _ => {}
        }
    }
}

fn details(c: &ConnConfig) -> String {
    let d = registry::find(&c.driver);
    let port = c.port.or(d.and_then(|d| d.port)).map(|p| p.to_string()).unwrap_or_default();
    match d.map(|d| d.backend) {
        Some(k) if k.is_file() => c.database.clone(),
        Some(Kind::Oracle) if c.conn_type == "tns" || c.conn_type == "custom" => format!("{}@{}", c.user, c.tns),
        Some(Kind::Oracle) if c.sid => format!("{}@{}:{port}:{}", c.user, c.host, c.database),
        Some(Kind::Oracle) => format!("{}@//{}:{port}/{}", c.user, c.host, c.database),
        _ => format!("{}@{}:{port}/{}", c.user, c.host, c.database),
    }
}

/// Result of the connection dialog: (original name if editing, config, password, connect now).
pub type DialogResult = (Option<String>, ConnConfig, String, bool);

/// New / Select Database Connection dialog, laid out like SQL Developer's: saved connections on
/// the left, the form on the right, Save / Clear / Test / Connect / Cancel at the bottom.
pub fn edit_dialog(parent: &Frame, existing: Option<&ConnConfig>, saved: &[ConnConfig]) -> Option<DialogResult> {
    let blank = || ConnConfig { driver: "oracle".into(), conn_type: "basic".into(), save_password: true, host: "localhost".into(), ..Default::default() };
    let dlg = Dialog::builder(parent, "New / Select Database Connection").with_style(DialogStyle::DefaultDialogStyle | DialogStyle::ResizeBorder).with_size(900, 600).build();

    let list = ListCtrl::builder(&dlg).with_style(ListCtrlStyle::Report | ListCtrlStyle::SingleSel).build();
    list.set_image_list(crate::icons::tree_images(list.from_dip_int(16)), 1 /* image_list_type::SMALL */);
    list.insert_column(0, "Connection Name", ListColumnFormat::Left, 150);
    list.insert_column(1, "Connection Details", ListColumnFormat::Left, 200);
    for (i, c) in saved.iter().enumerate() {
        list.insert_item(i as i64, &c.name, Some(crate::icons::tree_index(&crate::icons::conn_icon(&c.driver, false))));
        list.set_item_text_by_column(i as i64, 1, &details(c));
    }

    let text = || TextCtrl::builder(&dlg).build();
    let name = text();
    let drivers = ordered_drivers();
    // Native popup, no engine icons: BitmapComboBox's own popup on macOS has no hover highlight
    // and stays on screen over other apps after Cmd+Tab.
    let dbtype = Choice::builder(&dlg)
        .with_choices(drivers.iter().map(|d| if POPULAR.contains(&d.id.as_str()) { d.label.clone() } else { format!("{}  ({}-compatible)", d.label, d.category) }).collect())
        .build();
    let folder = text();
    let user = text();
    let pw = TextCtrl::builder(&dlg).with_style(TextCtrlStyle::Password).build();
    let save_pw = CheckBox::builder(&dlg).with_label("Save Password").build();
    const ROLES: [&str; 7] = ["", "SYSDBA", "SYSOPER", "SYSASM", "SYSBACKUP", "SYSDG", "SYSKM"];
    let role = Choice::builder(&dlg).with_choices(ROLES.iter().map(|r| if r.is_empty() { "default".to_string() } else { r.to_string() }).collect()).build();
    let ctype = Choice::builder(&dlg).with_choices(vec!["Basic".into(), "TNS".into(), "Custom JDBC / Easy Connect".into()]).build();
    let host = text();
    let port = text();
    let r_sid = RadioButton::builder(&dlg).with_label("SID").first_in_group().build();
    let sid = text();
    let r_svc = RadioButton::builder(&dlg).with_label("Service name").build();
    let svc = text();
    // Editable: typed by hand, or picked from the server's list once Test succeeds.
    let db = ComboBox::builder(&dlg).build();
    let file = text();
    let browse = Button::builder(&dlg).with_label("Browse…").build();
    // TNS: aliases from tnsnames.ora to pick, or a typed alias / full descriptor.
    let tns_admin = existing.and_then(|c| c.options.get("tns_admin").cloned());
    let tns = ComboBox::builder(&dlg).with_choices(rsqldev_core::backend::tns_aliases(tns_admin.as_deref(), &crate::app().prefs())).build();
    let opts = text();
    let startup = text();
    let colour = Choice::builder(&dlg).with_choices(std::iter::once("None".to_string()).chain(config::CONN_COLOURS.iter().map(|c| c.0.to_string())).collect()).build();
    colour.set_tooltip("Marks this connection's worksheets and tree node (e.g. red for production)");
    startup.set_tooltip("Run on every new session, ; separated, e.g. ALTER SESSION SET CURRENT_SCHEMA = HR");
    opts.set_tooltip("Driver options, e.g. ssh=user@bastion[:22]; ssh_key=~/.ssh/id_ed25519 (SSH tunnel); sslmode=verify-full; trust_cert=true (SQL Server self-signed); ssl=true; verify=false (MySQL); https=true; allow_http=true (ClickHouse); tns_admin=/path; auth=external (Oracle OS / Kerberos / wallet login, no password)");
    let status = StaticText::builder(&dlg).with_label("Status :").build();

    let top = FlexGridSizer::builder(0, 2).with_vgap(6).with_hgap(8).build();
    top.add_growable_col(1, 1);
    let r_name = put(&top, &dlg, "Name", name);
    let _ = put(&top, &dlg, "Database Type", dbtype);
    let _ = put(&top, &dlg, "Folder", folder);
    let _ = put(&top, &dlg, "Color", colour);
    let ub = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &dlg, "User Info").build();
    let ug = FlexGridSizer::builder(0, 2).with_vgap(6).with_hgap(8).build();
    ug.add_growable_col(1, 1);
    let rows_user = vec![put(&ug, &dlg, "Username", user), put(&ug, &dlg, "Password", pw), put(&ug, &dlg, "", save_pw), put(&ug, &dlg, "Role", role)];
    ub.add_sizer(&ug, 1, SizerFlag::Expand | SizerFlag::All, 6);
    let dbx = StaticBoxSizerBuilder::new_with_label(Orientation::Vertical, &dlg, "Details").build();
    let dg = FlexGridSizer::builder(0, 2).with_vgap(6).with_hgap(8).build();
    dg.add_growable_col(1, 1);
    let rows_det = vec![
        put(&dg, &dlg, "Connection Type", ctype),
        put(&dg, &dlg, "Hostname", host),
        put(&dg, &dlg, "Port", port),
        put_l(&dg, r_sid, sid),
        put_l(&dg, r_svc, svc),
        put(&dg, &dlg, "Database", db),
        put(&dg, &dlg, "Database file", file),
        put(&dg, &dlg, "", browse),
        put(&dg, &dlg, "TNS alias / Descriptor", tns),
        put(&dg, &dlg, "Options", opts),
        put(&dg, &dlg, "Startup SQL", startup),
    ];
    dbx.add_sizer(&dg, 1, SizerFlag::Expand | SizerFlag::All, 6);
    let _ = r_name;

    let load = move |c: &ConnConfig| {
        name.set_value(&c.name);
        dbtype.set_selection(ordered_drivers().iter().position(|d| d.id == c.driver).unwrap_or(0) as u32);
        folder.set_value(&c.folder);
        user.set_value(&c.user);
        pw.set_value(&if c.name.is_empty() { String::new() } else { config::get_password(&c.name).unwrap_or_default() });
        save_pw.set_value(c.save_password);
        role.set_selection(ROLES.iter().position(|r| *r == c.role).unwrap_or(0) as u32);
        ctype.set_selection(match c.conn_type.as_str() {
            "tns" => 1,
            "custom" => 2,
            _ => 0,
        });
        host.set_value(&c.host);
        port.set_value(&c.port.map(|p| p.to_string()).unwrap_or_default());
        r_sid.set_value(c.sid);
        r_svc.set_value(!c.sid);
        sid.set_value(if c.sid { &c.database } else { "" });
        svc.set_value(if c.sid { "" } else { &c.database });
        db.set_value(&c.database);
        file.set_value(&c.database);
        tns.set_value(&c.tns);
        opts.set_value(&c.options.iter().map(|(k, v)| format!("{k}={v}")).collect::<Vec<_>>().join("; "));
        startup.set_value(&c.startup_sql);
        colour.set_selection(config::CONN_COLOURS.iter().position(|x| x.0 == c.color).map_or(0, |i| i + 1) as u32);
    };
    let rows_user = std::rc::Rc::new(rows_user);
    let rows_det = std::rc::Rc::new(rows_det);
    let sync = {
        let (ru, rd) = (rows_user.clone(), rows_det.clone());
        move || {
            let d = ordered_drivers()[dbtype.get_selection().unwrap_or(0) as usize];
            let ora = d.backend == Kind::Oracle;
            let file_db = d.backend.is_file();
            let ct = ctype.get_selection().unwrap_or(0);
            let basic = !ora || ct == 0;
            for ((l, c), show) in ru.iter().zip([!file_db, !file_db, !file_db, ora]) {
                l.show(show);
                c.show(show);
            }
            let det = [ora, !file_db && basic, !file_db && basic, ora && ct == 0, ora && ct == 0, !ora && !file_db, file_db, file_db, ora && ct > 0, !file_db, true];
            for ((l, c), show) in rd.iter().zip(det) {
                l.show(show);
                c.show(show);
            }
            if port.get_value().is_empty() {
                if let Some(p) = d.port {
                    port.set_value(&p.to_string());
                }
            }
            dlg.layout();
            // Grow (never shrink) to fit the visible rows: Oracle shows four more than the rest.
            let (best, now) = (dlg.get_best_size(), dlg.get_size());
            if best.height > now.height {
                dlg.set_size(Size::new(now.width, best.height));
                dlg.layout();
            }
        }
    };
    let init = existing.cloned().unwrap_or_else(blank);
    load(&init);
    let orig: std::rc::Rc<std::cell::RefCell<Option<String>>> = std::rc::Rc::new(std::cell::RefCell::new(existing.map(|c| c.name.clone())));
    if let Some(i) = existing.and_then(|e| saved.iter().position(|c| c.name == e.name)) {
        list.set_item_state(i as i64, ListItemState::Selected, ListItemState::Selected);
    }
    let s2 = sync.clone();
    dbtype.on_selection_changed(move |_| {
        port.set_value("");
        s2()
    });
    let s3 = sync.clone();
    ctype.on_selection_changed(move |_| s3());
    let saved_v: Vec<ConnConfig> = saved.to_vec();
    let (o2, s4) = (orig.clone(), sync.clone());
    list.on_item_selected(move |e| {
        if let Some(c) = saved_v.get(e.get_item_index() as usize) {
            load(c);
            *o2.borrow_mut() = Some(c.name.clone());
            s4();
            status.set_label("Status :");
        }
    });
    browse.on_click(move |_| {
        let fd = FileDialog::builder(&dlg).with_message("Database file").with_style(FileDialogStyle::Open).build();
        if fd.show_modal() == ID_OK {
            if let Some(p) = fd.get_path() {
                file.set_value(&p);
            }
        }
    });

    let read = move || {
        let d = ordered_drivers()[dbtype.get_selection().unwrap_or(0) as usize];
        let mut c = ConnConfig {
            name: name.get_value().trim().to_string(),
            driver: d.id.clone(),
            folder: folder.get_value().trim().to_string(),
            user: user.get_value().trim().to_string(),
            save_password: save_pw.get_value(),
            role: ROLES[role.get_selection().unwrap_or(0) as usize].into(),
            conn_type: ["basic", "tns", "custom"][ctype.get_selection().unwrap_or(0) as usize].into(),
            host: host.get_value().trim().to_string(),
            port: port.get_value().trim().parse().ok(),
            sid: d.backend == Kind::Oracle && r_sid.get_value(),
            tns: tns.get_value().trim().to_string(),
            options: opts.get_value().split(';').filter_map(|kv| kv.split_once('=')).map(|(k, v)| (k.trim().to_string(), v.trim().to_string())).collect(),
            startup_sql: startup.get_value().trim().to_string(),
            color: colour.get_string_selection().filter(|c| c != "None").unwrap_or_default(),
            ..Default::default()
        };
        c.database = match d.backend {
            Kind::Oracle if c.sid => sid.get_value(),
            Kind::Oracle => svc.get_value(),
            k if k.is_file() => file.get_value(),
            _ => db.get_value(),
        }
        .trim()
        .to_string();
        if c.name.is_empty() {
            c.name = if d.backend.is_file() { c.database.rsplit(['/', '\\']).next().unwrap_or("db").to_string() } else { format!("{}@{}", c.user, c.host) };
        }
        c
    };

    let buttons = BoxSizer::builder(Orientation::Horizontal).build();
    let b_save = Button::builder(&dlg).with_label("Save").with_id(ID_SAVE).build();
    let b_clear = Button::builder(&dlg).with_label("Clear").build();
    let b_test = Button::builder(&dlg).with_label("Test").build();
    let b_connect = Button::builder(&dlg).with_label("Connect").with_id(ID_OK).build();
    let b_cancel = Button::builder(&dlg).with_label("Cancel").with_id(ID_CANCEL).build();
    buttons.add(&status, 1, SizerFlag::AlignCenterVertical | SizerFlag::Left, 8);
    for b in [&b_save, &b_clear, &b_test, &b_connect, &b_cancel] {
        buttons.add(b, 0, SizerFlag::All, 4);
    }
    let (o3, s5) = (orig.clone(), sync.clone());
    b_clear.on_click(move |_| {
        load(&blank());
        *o3.borrow_mut() = None;
        s5();
    });
    let test_conn: std::rc::Rc<std::cell::RefCell<Option<ConnRef>>> = Default::default();
    let tc = test_conn.clone();
    b_test.on_click(move |_| {
        status.set_label("Status : Testing…");
        let conn = Conn::open(read(), pw.get_value(), crate::app().prefs());
        *tc.borrow_mut() = Some(conn.clone());
        let (tc2, c2) = (tc.clone(), conn.clone());
        Conn::when_ready(&conn, move |r| {
            let conn = c2;
            match r {
                Ok(()) => {
                    status.set_label("Status : Success");
                    // Fill the Database dropdown (HeidiSQL style); the test session lives until it answers.
                    let Some(sql) = dialect::databases_sql(conn.borrow().kind) else { return drop(tc2.borrow_mut().take()) };
                    let tc3 = tc2.clone();
                    Conn::meta_query(&conn, sql, move |r| {
                        if let Ok(r) = r {
                            if dlg.is_valid() {
                                let typed = db.get_value();
                                db.clear();
                                for name in r.rows.iter().filter_map(|row| row.first().cloned().flatten()) {
                                    db.append(&name);
                                }
                                db.set_value(&typed);
                                status.set_label(&format!("Status : Success - {} databases", r.rows.len()));
                            }
                        }
                        tc3.borrow_mut().take();
                    });
                    return;
                }
                Err(f) => {
                    status.set_label(&format!("Status : Failure - {}", f.error.lines().next().unwrap_or("")));
                    if let Some(d) = f.missing_driver.as_deref().and_then(registry::find) {
                        crate::driver_manager::download_with_progress(&dlg, d, move |ok| {
                            if ok {
                                status.set_label("Status : Driver installed, press Test again");
                            }
                        });
                    }
                }
            }
            tc2.borrow_mut().take();
        });
    });
    let taken: Vec<String> = saved.iter().map(|c| c.name.clone()).collect();
    let o4 = orig.clone();
    let validate = move |code: i32| {
        let c = read();
        if Some(&c.name) != o4.borrow().as_ref() && taken.contains(&c.name) {
            crate::ui::error(&dlg, &format!("A connection named \"{}\" already exists.", c.name));
            return;
        }
        dlg.end_modal(code);
    };
    let v2 = validate.clone();
    b_save.on_click(move |_| v2(ID_SAVE));
    b_connect.on_click(move |_| validate(ID_OK));

    let right = BoxSizer::builder(Orientation::Vertical).build();
    right.add_sizer(&top, 0, SizerFlag::Expand | SizerFlag::Left | SizerFlag::Right | SizerFlag::Top, 18);
    right.add_sizer(&ub, 0, SizerFlag::Expand | SizerFlag::All, 6);
    right.add_sizer(&dbx, 1, SizerFlag::Expand | SizerFlag::All, 6);
    let body = BoxSizer::builder(Orientation::Horizontal).build();
    body.add(&list, 2, SizerFlag::Expand | SizerFlag::All, 8);
    body.add_sizer(&right, 3, SizerFlag::Expand, 0);
    let s = BoxSizer::builder(Orientation::Vertical).build();
    s.add_sizer(&body, 1, SizerFlag::Expand, 0);
    s.add_sizer(&buttons, 0, SizerFlag::Expand | SizerFlag::All, 8);
    dlg.set_sizer(s, true);
    sync();
    let code = dlg.show_modal();
    let (cfg, password) = (read(), pw.get_value());
    let old = orig.borrow().clone();
    dlg.destroy();
    (code == ID_OK || code == ID_SAVE).then_some((old, cfg, password, code == ID_OK))
}

fn put_l<L: WxWidget + 'static, W: WxWidget + 'static>(g: &FlexGridSizer, l: L, c: W) -> (Box<dyn WxWidget>, Box<dyn WxWidget>) {
    l.set_min_size(Size::new(LABEL_W, -1));
    g.add(&l, 0, SizerFlag::AlignCenterVertical, 0);
    g.add(&c, 1, SizerFlag::Expand, 0);
    (Box::new(l), Box::new(c))
}

/// Common databases first, then compatible engines grouped by family.
const POPULAR: [&str; 8] = ["oracle", "postgres", "mysql", "mariadb", "sqlserver", "sqlite", "duckdb", "clickhouse"];

fn ordered_drivers() -> Vec<&'static registry::Driver> {
    let all = registry::drivers();
    let mut v: Vec<&registry::Driver> = POPULAR.iter().filter_map(|id| registry::find(id)).collect();
    let mut rest: Vec<&registry::Driver> = all.iter().filter(|d| !POPULAR.contains(&d.id.as_str())).collect();
    rest.sort_by(|a, b| (&a.category, &a.label).cmp(&(&b.category, &b.label)));
    v.extend(rest);
    v
}

/// Same label column width in every section so fields line up across User Info / Details.
const LABEL_W: i32 = 150;

fn put<W: WxWidget + 'static>(g: &FlexGridSizer, dlg: &Dialog, label: &str, c: W) -> (Box<dyn WxWidget>, Box<dyn WxWidget>) {
    let l = StaticText::builder(dlg).with_label(label).build();
    l.set_min_size(Size::new(LABEL_W, -1));
    g.add(&l, 0, SizerFlag::AlignCenterVertical, 0);
    g.add(&c, 1, SizerFlag::Expand, 0);
    (Box::new(l), Box::new(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn obj(name: &str) -> Node {
        Node::Obj { conn: "c".into(), owner: "S".into(), kind: dialect::TABLE, name: name.into() }
    }

    #[test]
    fn sizes_map_by_name_not_label() {
        // Recycle-bin style: the item shows "ORDERS" but its name is "BIN$x".
        let children = [(NavItem(1), obj("BIN$x")), (NavItem(2), obj("T1")), (NavItem(3), obj("NO_SEG")), (NavItem(4), Node::Leaf)];
        let row = |n: &str, b: &str| vec![Some(n.to_string()), Some(b.to_string())];
        let rows = [row("BIN$x", "100"), row("T1", "2048.0"), row("GONE", "5"), vec![Some("NO_SEG".into()), None]];
        let got = sizes_by_name(&children, &rows);
        assert_eq!(got, vec![(NavItem(1), Some(100)), (NavItem(2), Some(2048)), (NavItem(3), None), (NavItem(4), None)]);
        assert_eq!(sizes_by_name(&children[..1], &[row("BIN$x", "x")]), vec![(NavItem(1), None)]);
    }
}
