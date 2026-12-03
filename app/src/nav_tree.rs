//! Connections navigator tree: item store (`Store`, no wx) and the `NavTree` DataView widget.

use crate::connections::Node;
use crate::theme::{c, p};
use std::cell::{Cell, RefCell};
use std::collections::{HashMap, HashSet};
use std::rc::Rc;
use std::time::{Duration, Instant};
use wxdragon::prelude::*;
use wxdragon::RenderContext;

/// Item id; 0 = implicit root.
#[derive(Clone, Copy, PartialEq, Eq, Hash, Debug)]
pub struct NavItem(pub u64);

pub struct Item {
    pub node: Node,
    pub text: String,
    pub detail: String,
    /// Name for `crate::icons::bitmap`.
    pub icon: String,
    pub colour: Option<(u8, u8, u8)>,
    pub bold: bool,
    pub size: Option<u64>,
    /// Largest `size` among children, kept by the store.
    pub child_max: u64,
    pub expandable: bool,
}

struct Entry {
    item: Box<Item>, // heap address = model item pointer, stable while the entry lives
    parent: u64,
    children: Vec<NavItem>,
}

#[derive(Default)]
pub struct Store {
    entries: HashMap<u64, Entry>,
    by_ptr: HashMap<usize, u64>,
    root: Vec<NavItem>,
    next: u64,
    /// Removed items, kept alive until the view has been told (`purge`).
    #[allow(clippy::vec_box)] // the Box address is the model's item id; it must not move
    graveyard: Vec<Box<Item>>,
}

impl Store {
    pub fn new() -> Self {
        Store { next: 1, ..Default::default() }
    }

    pub fn add(&mut self, parent: NavItem, item: Item) -> NavItem {
        if self.next == 0 {
            self.next = 1;
        }
        let id = self.next;
        self.next += 1;
        let size = item.size.unwrap_or(0);
        let item = Box::new(item);
        self.by_ptr.insert(&*item as *const Item as usize, id);
        self.entries.insert(id, Entry { item, parent: parent.0, children: Vec::new() });
        match self.entries.get_mut(&parent.0) {
            Some(p) => {
                p.children.push(NavItem(id));
                // Adding only raises the max: O(1), so bulk adds stay linear.
                p.item.child_max = p.item.child_max.max(size);
            }
            None => self.root.push(NavItem(id)),
        }
        NavItem(id)
    }

    pub fn get(&self, it: NavItem) -> Option<&Item> {
        self.entries.get(&it.0).map(|e| &*e.item)
    }

    /// Set `expandable`; true when it changed (gone items: false).
    pub fn set_expandable(&mut self, it: NavItem, expandable: bool) -> bool {
        match self.get_mut(it) {
            Some(i) if i.expandable != expandable => {
                i.expandable = expandable;
                true
            }
            _ => false,
        }
    }

    pub fn get_mut(&mut self, it: NavItem) -> Option<&mut Item> {
        self.entries.get_mut(&it.0).map(|e| &mut *e.item)
    }

    pub fn parent(&self, it: NavItem) -> Option<NavItem> {
        self.entries.get(&it.0).map(|e| NavItem(e.parent))
    }

    pub fn children(&self, it: NavItem) -> &[NavItem] {
        if it.0 == 0 {
            &self.root
        } else {
            self.entries.get(&it.0).map_or(&[], |e| &e.children)
        }
    }

    pub fn ptr(&self, it: NavItem) -> Option<*mut Item> {
        self.entries.get(&it.0).map(|e| &*e.item as *const Item as *mut Item)
    }

    pub fn id_of(&self, p: *const Item) -> Option<NavItem> {
        self.by_ptr.get(&(p as usize)).map(|&i| NavItem(i))
    }

    /// Remove all descendants of `it` (kept itself); ids deepest first.
    pub fn delete_children(&mut self, it: NavItem) -> Vec<NavItem> {
        let kids = match self.entries.get_mut(&it.0) {
            Some(e) => std::mem::take(&mut e.children),
            None => return Vec::new(),
        };
        let mut out = Vec::new();
        for k in kids {
            out.extend(self.delete_children(k));
            if let Some(e) = self.entries.remove(&k.0) {
                self.by_ptr.remove(&(&*e.item as *const Item as usize));
                self.graveyard.push(e.item);
                out.push(k);
            }
        }
        if let Some(e) = self.entries.get_mut(&it.0) {
            e.item.child_max = 0;
        }
        out
    }

    /// Replace all descendants of `it` with `items`: (new child ids, removed ids).
    pub fn replace_children(&mut self, it: NavItem, items: Vec<Item>) -> (Vec<NavItem>, Vec<NavItem>) {
        let gone = self.delete_children(it);
        (items.into_iter().map(|i| self.add(it, i)).collect(), gone)
    }

    pub fn clear(&mut self) {
        self.graveyard.extend(self.entries.drain().map(|(_, e)| e.item));
        self.by_ptr.clear();
        self.root.clear();
    }

    /// Free removed items; call once the view has been notified of their removal.
    pub fn purge(&mut self) {
        self.graveyard.clear();
    }

    /// Set size and recompute the parent's `child_max`; returns the parent
    /// when it is a real item and its `child_max` changed.
    #[cfg(test)]
    pub fn set_size(&mut self, it: NavItem, size: Option<u64>) -> Option<NavItem> {
        self.set_sizes(&[(it, size)]).pop()
    }

    /// Batch `set_size` (gone items skipped): one `child_max` recompute per parent;
    /// returns the real parents whose `child_max` changed.
    pub fn set_sizes(&mut self, sizes: &[(NavItem, Option<u64>)]) -> Vec<NavItem> {
        let mut parents = HashSet::new();
        for &(it, size) in sizes {
            if let Some(e) = self.entries.get_mut(&it.0) {
                e.item.size = size;
                parents.insert(e.parent);
            }
        }
        parents.into_iter().filter(|&p| self.recompute_max(p)).map(NavItem).collect()
    }

    /// Recompute `child_max` of a real parent; true when it changed.
    fn recompute_max(&mut self, parent: u64) -> bool {
        let Some(p) = self.entries.get(&parent) else { return false };
        let max = p.children.iter().map(|c| self.entries[&c.0].item.size.unwrap_or(0)).max().unwrap_or(0);
        let p = self.entries.get_mut(&parent).unwrap();
        let changed = p.item.child_max != max;
        p.item.child_max = max;
        changed
    }
}

// ---------------------------------------------------------------------------
// NavTree: the store shown in a wxDataViewCtrl through a custom tree model.
//
// One view column: wxDragon has no column SetWidth, and every platform stretches
// only the last column, so the size bar is drawn at the right edge of column 0
// instead of in a second column.

/// Model userdata. The model's callbacks borrow `store` immutably; never hold a
/// `borrow_mut` while notifying the model (wx calls back synchronously).
struct Data {
    store: RefCell<Store>,
    /// `readd`: item the view must not see between its delete and re-add (0 = none).
    hidden: Cell<u64>,
    /// Nesting of mutating calls (`mutating`): only the outermost purges the graveyard.
    depth: Cell<u32>,
}

struct Shared {
    data: Rc<Data>,
    model: CustomDataViewTreeModel,
    /// Tracked from expanded / collapsed events (wxDragon has no IsExpanded).
    expanded: RefCell<HashSet<NavItem>>,
    /// Generic port (Windows): a right button press is selecting the row.
    right_click: Cell<bool>,
    /// Type-to-find prefix and when its last key came.
    find: RefCell<(String, Instant)>,
    /// `on_selection_changed` handler, also run by type-to-find.
    on_sel: RefCell<Option<Rc<dyn Fn()>>>,
}

/// Run `f`, which notifies the view; removed items are freed only after the outermost
/// such call, so a handler that mutates the tree from inside a notification cannot free
/// items an outer notification still uses.
fn mutating<R>(sh: &Shared, f: impl FnOnce() -> R) -> R {
    /// Leaves the depth even when `f` unwinds.
    struct Depth<'a>(&'a std::cell::Cell<u32>);
    impl Drop for Depth<'_> {
        fn drop(&mut self) {
            self.0.set(self.0.get() - 1);
        }
    }
    let d = &sh.data.depth;
    d.set(d.get() + 1);
    let r = {
        let _depth = Depth(d);
        f()
    };
    if d.get() == 0 {
        sh.data.store.borrow_mut().purge();
    }
    r
}

/// Index of the first of `names` from `start` on (wrapping) that starts with `prefix`,
/// ignoring case.
fn find_prefix(names: &[String], start: usize, prefix: &str) -> Option<usize> {
    let p = prefix.to_lowercase();
    let n = names.len();
    (0..n).map(|k| (start + k) % n).find(|&i| names[i].to_lowercase().starts_with(&p))
}

/// Name of the generic DataView's inner window (Windows): it gets the mouse and focus
/// events, which do not reach the control.
const GENERIC_MAIN: &str = "wxdataviewctrlmainwindow";

thread_local! {
    static TREES: RefCell<HashMap<u32, Rc<Shared>>> = RefCell::new(HashMap::new());
    static NEXT_TREE: Cell<u32> = const { Cell::new(1) };
}

/// Live model pointers of `ids` (gone ids skipped).
fn ptrs(s: &Store, ids: &[NavItem]) -> Vec<*const Item> {
    ids.iter().filter_map(|&c| s.ptr(c)).map(|p| p as *const Item).collect()
}

/// Rows to redraw after `Store::set_sizes`: every child of a parent whose
/// `child_max` changed, plus the other changed items that still exist.
fn size_rows(s: &Store, sizes: &[(NavItem, Option<u64>)], parents: Vec<NavItem>) -> Vec<NavItem> {
    let mut rows: Vec<NavItem> = parents.iter().flat_map(|&p| s.children(p).iter().copied()).collect();
    let redrawn: HashSet<NavItem> = parents.into_iter().collect();
    rows.extend(sizes.iter().map(|&(it, _)| it).filter(|&it| s.parent(it).is_some_and(|p| !redrawn.contains(&p))));
    rows
}

/// Field separator inside the column 0 value.
const SEP: char = '\u{1f}';
/// `wxDATAVIEW_CELL_SELECTED`.
const CELL_SELECTED: i32 = 1;

/// Column 0 value: icon, text, detail, rrggbb (or empty), bold 0|1, size (or empty), parent's child_max.
fn cell_value(it: &Item, max: u64) -> String {
    let rgb = it.colour.map(|(r, g, b)| format!("{r:02x}{g:02x}{b:02x}")).unwrap_or_default();
    let size = it.size.map(|s| s.to_string()).unwrap_or_default();
    let clean = |t: &str| t.replace(SEP, " ");
    format!("{}{SEP}{}{SEP}{}{SEP}{rgb}{SEP}{}{SEP}{size}{SEP}{max}", it.icon, clean(&it.text), clean(&it.detail), it.bold as u8)
}

struct Row<'a> {
    icon: &'a str,
    text: &'a str,
    detail: &'a str,
    colour: Option<(u8, u8, u8)>,
    bold: bool,
    size: u64,
    max: u64,
}

fn parse_cell(v: &str) -> Option<Row<'_>> {
    let f: Vec<&str> = v.split(SEP).collect();
    let [icon, text, detail, rgb, bold, size, max] = f[..] else { return None };
    let colour = u32::from_str_radix(rgb, 16).ok().filter(|_| rgb.len() == 6).map(|c| ((c >> 16) as u8, (c >> 8) as u8, c as u8));
    Some(Row { icon, text, detail, colour, bold: bold == "1", size: size.parse().unwrap_or(0), max: max.parse().unwrap_or(0) })
}

/// Filled width of a size bar `w` wide: at least 1 px for any non-empty size.
fn bar_fill(w: i32, size: u64, max: u64) -> i32 {
    if max == 0 || w <= 0 {
        return 0;
    }
    ((w as u128 * size.min(max) as u128 / max as u128) as i32).max(1)
}

/// `s` cut with "…" to fit `w` (binary search on the char count).
fn fit(dc: &RenderContext, s: &str, w: i32) -> String {
    if dc.get_text_extent(s).0 <= w {
        return s.to_string();
    }
    let cs: Vec<char> = s.chars().collect();
    let cut = |n: usize| cs[..n].iter().collect::<String>() + "…";
    let (mut lo, mut hi) = (0, cs.len());
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        if dc.get_text_extent(&cut(mid)).0 <= w { lo = mid } else { hi = mid - 1 }
    }
    if lo == 0 { String::new() } else { cut(lo) }
}

fn renderer(ctrl: DataViewCtrl) -> DataViewCustomRenderer {
    let font = ctrl.get_font();
    let bold = font.as_ref().map(|f| {
        let mut b = f.to_owned();
        b.make_bold();
        b
    });
    let small = font.as_ref().map(|f| {
        let mut s = f.to_owned();
        s.set_point_size((f.get_point_size() - 2).max(7));
        s
    });
    let d = |v: i32| ctrl.from_dip_int(v);
    // ponytail: icons at from_dip_int(16) like the old TreeCtrl image list (soft on Retina);
    // upgrade = BitmapBundle::get_bitmap_for(ctrl) cached per icon name.
    let (px, pad, gap, area, bar_w, row_h) = (d(16), d(4), d(8), d(60), d(50), d(20));
    DataViewCustomRenderer::builder()
        .variant_type(VariantType::String)
        .align(DataViewAlign::Left | DataViewAlign::CenterVertical)
        // Width -1: wx then hands Render the whole cell (no shrink-to-size), GTK asks for no extra width.
        .with_get_size(move |_, _| Size::new(-1, row_h))
        .with_render(move |r, dc, state, v| {
            let Some(v) = v.get_string() else { return false };
            let Some(row) = parse_cell(&v) else { return false };
            let sel = state & CELL_SELECTED != 0;
            let hl = SystemSettings::get_colour(SystemColour::HighlightText);
            let fg = if sel { hl } else { row.colour.map_or(c(p().text), |(r, g, b)| Colour::rgb(r, g, b)) };
            let right = r.x + r.width;
            let has_bar = row.size > 0 && row.max > 0;
            let text_right = right - if has_bar { area } else { pad };
            let mut x = r.x + pad / 2;
            // No icon (Loading row): no bitmap, not the "unknown" fallback.
            if let Some(b) = Some(row.icon).filter(|i| !i.is_empty()).and_then(|i| crate::icons::bitmap(i, px)) {
                dc.draw_bitmap(&b, x, r.y + (r.height - px) / 2, true);
            }
            x += px + pad;
            if let Some(f) = if row.bold { bold.as_ref() } else { font.as_ref() } {
                dc.set_font(f);
            }
            let name = fit(dc, row.text, text_right - x);
            let (tw, th) = dc.get_text_extent(&name);
            dc.set_text_foreground(fg);
            dc.draw_text(&name, x, r.y + (r.height - th) / 2);
            x += tw + gap;
            if !row.detail.is_empty() && x < text_right {
                if let Some(f) = font.as_ref() {
                    dc.set_font(f);
                }
                let detail = fit(dc, row.detail, text_right - x);
                let th = dc.get_text_extent(&detail).1;
                dc.set_text_foreground(if sel { hl } else { c(p().muted) });
                dc.draw_text(&detail, x, r.y + (r.height - th) / 2);
            }
            if has_bar {
                let (bx, by, bh) = (right - area + (area - bar_w) / 2, r.y + 2, r.height - 4);
                dc.set_pen(c(p().select_bg), 1, PenStyle::Transparent);
                dc.set_brush(c(p().select_bg), BrushStyle::Solid);
                dc.draw_rectangle(bx + 1, by + 1, bar_fill(bar_w - 2, row.size, row.max), bh - 2);
                dc.set_pen(c(p().grid_line), 1, PenStyle::Solid);
                dc.set_brush(c(p().bg), BrushStyle::Transparent);
                dc.draw_rectangle(bx, by, bar_w, bh);
                if let Some(f) = small.as_ref() {
                    dc.set_font(f);
                }
                let s = rsqldev_core::dialect::fmt_size(row.size);
                let (sw, sh) = dc.get_text_extent(&s);
                dc.set_text_foreground(if sel { hl } else { c(p().text) });
                dc.draw_text(&s, bx + bar_w - pad / 2 - 2 - sw, by + (bh - sh) / 2);
            }
            true
        })
        .build()
}

/// Connections navigator tree: `TreeCtrl`-like API over a DataViewCtrl so rows can
/// draw grey details and size bars. `Copy`; state lives in a thread-local registry.
///
/// One view column: the size bar is drawn at the right edge of column 0, not in a
/// column of its own. wxDragon 0.9.23 has no column-width API, and every port
/// stretches only the last column, so a separate size column would leave the names
/// clipped at a fixed width.
#[derive(Clone, Copy)]
pub struct NavTree {
    ctrl: DataViewCtrl,
    id: u32,
}

impl NavTree {
    pub fn builder(parent: &dyn WxWidget) -> NavTree {
        let ctrl = DataViewCtrl::builder(parent).with_style(DataViewStyle::Single | DataViewStyle::NoHeader).build();
        let data = Rc::new(Data { store: RefCell::new(Store::new()), hidden: Cell::new(0), depth: Cell::new(0) });
        // Callbacks resolve the item pointer through the store first, so a pointer wx
        // still holds after a delete is never read.
        type NoSet = fn(&Rc<Data>, Option<&Item>, u32, &Variant) -> bool;
        type NoEnabled = fn(&Rc<Data>, Option<&Item>, u32) -> bool;
        type NoCmp = fn(&Rc<Data>, &Item, &Item, u32, bool) -> i32;
        let model = CustomDataViewTreeModel::new(
            data.clone(),
            |d: &Rc<Data>, it: Option<&Item>| -> Option<*mut Item> {
                let s = d.store.borrow();
                let p = s.parent(s.id_of(it?)?)?;
                s.ptr(p)
            },
            |d: &Rc<Data>, it: Option<&Item>| {
                let Some(it) = it else { return true };
                let s = d.store.borrow();
                s.id_of(it).and_then(|i| s.get(i).map(|x| x.expandable || !s.children(i).is_empty())).unwrap_or(false)
            },
            |d: &Rc<Data>, it: Option<&Item>| -> Vec<*mut Item> {
                let s = d.store.borrow();
                let Some(id) = it.map_or(Some(NavItem(0)), |it| s.id_of(it)) else { return Vec::new() };
                let hidden = d.hidden.get();
                s.children(id).iter().filter(|c| c.0 != hidden).filter_map(|&c| s.ptr(c)).collect()
            },
            |d: &Rc<Data>, it: Option<&Item>, _col: u32| {
                let s = d.store.borrow();
                let v = it.and_then(|it| s.id_of(it)).and_then(|i| {
                    let max = s.parent(i).and_then(|p| s.get(p)).map_or(0, |p| p.child_max);
                    s.get(i).map(|x| cell_value(x, max))
                });
                Variant::from_string(v.unwrap_or_default())
            },
            None::<NoSet>,
            None::<NoEnabled>,
            None::<NoCmp>,
        );
        ctrl.append_column(DataViewColumn::new("", renderer(ctrl), 0, ctrl.from_dip_int(200), DataViewAlign::Left, DataViewColumnFlags::Resizable));
        ctrl.associate_model(&model);
        ctrl.set_row_height(ctrl.from_dip_int(20));
        let id = NEXT_TREE.with(|n| n.replace(n.get() + 1));
        let sh = Shared { data, model, expanded: RefCell::default(), right_click: Cell::new(false), find: RefCell::new((String::new(), Instant::now())), on_sel: RefCell::default() };
        TREES.with(|t| t.borrow_mut().insert(id, Rc::new(sh)));
        let t = NavTree { ctrl, id };
        // Type-to-find. All ports deliver CHAR to the control (generic forwards it from its
        // inner window); handled keys never reach NSOutlineView's / GtkTreeView's own type
        // select, which would match the packed cell value.
        ctrl.on_char(move |e| {
            let WindowEventData::Keyboard(k) = &e else { return e.skip(true) };
            let c = k.get_unicode_key().and_then(|c| char::from_u32(c as u32)).filter(|c| !c.is_control() && !matches!(c, ' ' | '+' | '-' | '*' | '/'));
            match c {
                Some(c) if !k.control_down() && !k.cmd_down() && !k.alt_down() => t.type_find(c),
                _ => e.skip(true),
            }
        });
        if let Some(w) = ctrl.find_window_by_name(GENERIC_MAIN) {
            // The generic port selects on right-down, before the context menu event (on up).
            w.bind_internal(EventType::RIGHT_DOWN, move |e| {
                if let Some(sh) = t.shared() {
                    sh.right_click.set(true);
                }
                e.skip(true);
            });
            // A right press released outside the window sends no context menu event:
            // the next left press or key starts clean.
            for ev in [EventType::LEFT_DOWN, EventType::KEY_DOWN] {
                w.bind_internal(ev, move |e| {
                    t.take_right_click();
                    e.skip(true);
                });
            }
        }
        ctrl.on_item_expanded(move |e| {
            if let (Some(i), Some(sh)) = (t.event_item(&e), t.shared()) {
                sh.expanded.borrow_mut().insert(i);
            }
            e.skip(true);
        });
        ctrl.on_item_collapsed(move |e| {
            if let (Some(i), Some(sh)) = (t.event_item(&e), t.shared()) {
                sh.expanded.borrow_mut().remove(&i);
            }
            e.skip(true);
        });
        ctrl.on_destroy(move |e| {
            let _ = TREES.try_with(|t| t.borrow_mut().remove(&id));
            e.skip(true);
        });
        t
    }

    fn shared(&self) -> Option<Rc<Shared>> {
        TREES.with(|t| t.borrow().get(&self.id).cloned())
    }

    fn event_item(&self, e: &DataViewEvent) -> Option<NavItem> {
        let p = e.get_item()?.get_id::<Item>()?;
        self.shared()?.data.store.borrow().id_of(p)
    }

    fn dv_item(&self, it: NavItem) -> Option<DataViewItem> {
        let p = self.shared()?.data.store.borrow().ptr(it)?;
        Some(DataViewItem::from_id_ptr(p as *const Item))
    }

    pub fn widget(&self) -> DataViewCtrl {
        self.ctrl
    }

    pub fn is_valid(&self) -> bool {
        self.ctrl.is_valid()
    }

    pub fn root(&self) -> NavItem {
        NavItem(0)
    }

    /// Add `item` as the last child of `parent`; None when `parent` is gone.
    pub fn append(&self, parent: NavItem, item: Item) -> Option<NavItem> {
        self.append_many(parent, vec![item]).pop()
    }

    /// Add `items` as the last children of `parent` with one view notification;
    /// empty when `parent` is gone.
    pub fn append_many(&self, parent: NavItem, items: Vec<Item>) -> Vec<NavItem> {
        let Some(sh) = self.shared() else { return Vec::new() };
        let (ids, pp, added, siblings) = {
            let mut s = sh.data.store.borrow_mut();
            if parent.0 != 0 && s.get(parent).is_none() {
                return Vec::new();
            }
            let max = |s: &Store| s.get(parent).map_or(0, |p| p.child_max);
            let (before, old) = (max(&s), s.children(parent).len());
            let ids: Vec<NavItem> = items.into_iter().map(|i| s.add(parent, i)).collect();
            // A new largest size rescales the existing siblings' bars.
            let siblings = if max(&s) != before { ptrs(&s, &s.children(parent)[..old]) } else { Vec::new() };
            let added = ptrs(&s, &ids);
            (ids, s.ptr(parent).map(|p| p as *const Item), added, siblings)
        };
        if !added.is_empty() {
            sh.model.items_added(pp, &added);
        }
        if !siblings.is_empty() {
            sh.model.items_changed(&siblings);
        }
        ids
    }

    pub fn delete_all(&self) {
        let Some(sh) = self.shared() else { return };
        mutating(&sh, || {
            sh.data.store.borrow_mut().clear();
            sh.data.hidden.set(0);
            sh.expanded.borrow_mut().clear();
            sh.model.cleared();
        });
    }

    pub fn delete_children(&self, it: NavItem) {
        if it.0 == 0 {
            return self.delete_all();
        }
        let Some(sh) = self.shared() else { return };
        mutating(&sh, || {
            let (pp, kids, gone) = {
                let mut s = sh.data.store.borrow_mut();
                let kids: Vec<*const Item> = s.children(it).iter().filter_map(|&c| s.ptr(c)).map(|p| p as *const Item).collect();
                let gone: HashSet<NavItem> = s.delete_children(it).into_iter().collect();
                (s.ptr(it).map(|p| p as *const Item), kids, gone)
            };
            if !kids.is_empty() {
                sh.model.items_deleted(pp, &kids);
            }
            sh.expanded.borrow_mut().retain(|i| !gone.contains(i));
        });
    }

    /// Replace `parent`'s children with `items` in one go: the store changes without
    /// per-row notifications, then the view drops and re-adds `parent` (as `collapse`),
    /// which is linear on every port. Deleting the last child of an open item one by one
    /// would close it on generic / GTK and then ignore the added rows. An expanded
    /// `parent` is expanded again when it has children. Selection inside `parent` is
    /// dropped: callers keep it (`Navigator::keeping_selection`). Empty when `parent` is gone.
    pub fn replace_children(&self, parent: NavItem, items: Vec<Item>) -> Vec<NavItem> {
        let Some(sh) = self.shared() else { return Vec::new() };
        if parent.0 == 0 || sh.data.store.borrow().get(parent).is_none() {
            return Vec::new();
        }
        let ids = mutating(&sh, || {
            let (ids, gone) = sh.data.store.borrow_mut().replace_children(parent, items);
            let gone: HashSet<NavItem> = gone.into_iter().collect();
            sh.expanded.borrow_mut().retain(|i| !gone.contains(i));
            self.readd(&sh, parent);
            ids
        });
        // Re-added collapsed; its ItemExpanded event puts it back into `expanded`.
        // An ancestor collapsed while this loaded stays collapsed (Expand would open it).
        let open = sh.expanded.borrow_mut().remove(&parent) && self.ancestors_open(&sh, parent);
        if open && !ids.is_empty() {
            self.expand(parent);
        }
        ids
    }

    /// Every ancestor of `it` (root excluded) is expanded.
    fn ancestors_open(&self, sh: &Shared, it: NavItem) -> bool {
        let mut p = self.parent(it);
        while let Some(a) = p.filter(|a| a.0 != 0) {
            if !sh.expanded.borrow().contains(&a) {
                return false;
            }
            p = self.parent(a);
        }
        true
    }

    /// Tell the view `it` left (hidden from the model meanwhile) and came back: it is
    /// rebuilt collapsed, with its current children.
    fn readd(&self, sh: &Shared, it: NavItem) {
        let (pp, cp, parent, only) = {
            let s = sh.data.store.borrow();
            let Some(cp) = s.ptr(it) else { return };
            let parent = s.parent(it).unwrap_or(NavItem(0));
            (s.ptr(parent).map(|p| p as *const Item), cp as *const Item, parent, s.children(parent).len() == 1)
        };
        sh.data.hidden.set(it.0);
        sh.model.item_deleted(pp, cp);
        sh.data.hidden.set(0);
        sh.model.item_added(pp, cp);
        // Generic / GTK close a parent whose only child was deleted: open it again.
        let reopen = only && parent.0 != 0 && sh.expanded.borrow().contains(&parent);
        if reopen {
            self.expand(parent);
        }
    }

    pub fn children(&self, it: NavItem) -> Vec<NavItem> {
        self.shared().map(|sh| sh.data.store.borrow().children(it).to_vec()).unwrap_or_default()
    }

    /// Parent (`root()` for top-level items); None when `it` is gone.
    pub fn parent(&self, it: NavItem) -> Option<NavItem> {
        self.shared()?.data.store.borrow().parent(it)
    }

    /// `Node::Leaf` when `it` is gone.
    pub fn node(&self, it: NavItem) -> Node {
        self.shared().and_then(|sh| sh.data.store.borrow().get(it).map(|i| i.node.clone())).unwrap_or(Node::Leaf)
    }

    pub fn text(&self, it: NavItem) -> Option<String> {
        self.shared()?.data.store.borrow().get(it).map(|i| i.text.clone())
    }

    /// Mutate `it` in the store, then tell the view to redraw it.
    fn change(&self, it: NavItem, f: impl FnOnce(&mut Item)) {
        let Some(sh) = self.shared() else { return };
        let p = {
            let mut s = sh.data.store.borrow_mut();
            let Some(i) = s.get_mut(it) else { return };
            f(i);
            s.ptr(it)
        };
        if let Some(p) = p {
            sh.model.item_changed(p as *const Item);
        }
    }

    pub fn set_text(&self, it: NavItem, text: &str) {
        self.change(it, |i| i.text = text.to_string());
    }

    pub fn set_icon(&self, it: NavItem, icon: String) {
        self.change(it, |i| i.icon = icon);
    }

    /// Set size bars. macOS: one notification for all children of parents whose largest
    /// size changed, else just the changed items. Generic / GTK look each changed item up
    /// among its siblings (quadratic for a big folder): one repaint instead, unless only a
    /// few rows changed.
    pub fn set_sizes(&self, sizes: &[(NavItem, Option<u64>)]) {
        let Some(sh) = self.shared() else { return };
        let (rows, rescaled) = {
            let mut s = sh.data.store.borrow_mut();
            let parents = s.set_sizes(sizes);
            let rescaled = !parents.is_empty();
            (ptrs(&s, &size_rows(&s, sizes, parents)), rescaled)
        };
        if rows.is_empty() {
            return;
        }
        if !cfg!(target_os = "macos") && (rescaled || rows.len() > 32) {
            self.ctrl.refresh(false, None);
        } else {
            sh.model.items_changed(&rows);
        }
    }

    /// The expanded set follows from the ItemExpanded event.
    pub fn expand(&self, it: NavItem) {
        if let Some(i) = self.dv_item(it) {
            self.ctrl.expand(&i);
        }
    }

    /// Show or drop `it`'s expander (an item with children always has one). The view only
    /// re-asks IsContainer when the item is re-added, so a change also collapses `it`.
    pub fn set_expandable(&self, it: NavItem, expandable: bool) {
        let changed = self.shared().is_some_and(|sh| sh.data.store.borrow_mut().set_expandable(it, expandable));
        if changed {
            self.collapse(it);
        }
    }

    pub fn is_expandable(&self, it: NavItem) -> bool {
        self.shared().is_some_and(|sh| sh.data.store.borrow().get(it).is_some_and(|i| i.expandable))
    }

    /// wxDragon has no Collapse: the view is told the item left (hidden from the
    /// model meanwhile) and came back, which rebuilds it collapsed. Children stay.
    pub fn collapse(&self, it: NavItem) {
        let Some(sh) = self.shared() else { return };
        mutating(&sh, || self.readd(&sh, it));
        let s = sh.data.store.borrow();
        let under = |mut i: NavItem| loop {
            if i == it {
                return true;
            }
            match s.parent(i) {
                Some(p) if p.0 != 0 => i = p,
                _ => return false,
            }
        };
        sh.expanded.borrow_mut().retain(|&i| !under(i));
    }

    pub fn collapse_all(&self) {
        let Some(sh) = self.shared() else { return };
        sh.expanded.borrow_mut().clear();
        sh.model.cleared();
    }

    pub fn is_expanded(&self, it: NavItem) -> bool {
        self.shared().is_some_and(|sh| sh.expanded.borrow().contains(&it))
    }

    pub fn ensure_visible(&self, it: NavItem) {
        if let Some(i) = self.dv_item(it) {
            self.ctrl.ensure_visible(&i);
        }
    }

    pub fn select(&self, it: NavItem) {
        if let Some(i) = self.dv_item(it) {
            self.ctrl.select(&i);
        }
    }

    pub fn selection(&self) -> Option<NavItem> {
        let p = self.ctrl.get_selection()?.get_id::<Item>()?;
        self.shared()?.data.store.borrow().id_of(p)
    }

    pub fn on_expanding(&self, f: impl Fn(NavItem) + 'static) {
        let t = *self;
        self.ctrl.on_item_expanding(move |e| {
            if let Some(i) = t.event_item(&e) {
                f(i);
            }
        });
    }

    pub fn on_activated(&self, f: impl Fn(NavItem) + 'static) {
        let t = *self;
        self.ctrl.on_item_activated(move |e| {
            if let Some(i) = t.event_item(&e) {
                f(i);
            }
        });
    }

    pub fn on_context_menu(&self, f: impl Fn(NavItem) + 'static) {
        let t = *self;
        self.ctrl.on_item_context_menu(move |e| {
            t.take_right_click();
            if let Some(i) = t.event_item(&e) {
                f(i);
            }
        });
    }

    /// Also run for a type-to-find match.
    pub fn on_selection_changed(&self, f: impl Fn() + 'static) {
        let f: Rc<dyn Fn()> = Rc::new(f);
        if let Some(sh) = self.shared() {
            *sh.on_sel.borrow_mut() = Some(f.clone());
        }
        self.ctrl.on_selection_changed(move |_| f());
    }

    /// True (once) when the last selection change came from a right button press
    /// (generic port only; the other ports do not select on right-click).
    pub fn take_right_click(&self) -> bool {
        self.shared().is_some_and(|sh| sh.right_click.replace(false))
    }

    /// Focus on the control, or on the generic port's inner window, which is the one
    /// that really takes it.
    pub fn on_set_focus(&self, f: impl Fn() + 'static) {
        let f: Rc<dyn Fn()> = Rc::new(f);
        if let Some(w) = self.ctrl.find_window_by_name(GENERIC_MAIN) {
            let f = f.clone();
            w.bind_internal(EventType::SET_FOCUS, move |e| {
                f();
                e.skip(true);
            });
        }
        self.ctrl.on_set_focus(move |e| {
            f();
            e.skip(true);
        });
    }

    /// Type-to-find key `c`: extend the prefix (a new one after 1 s without keys) and
    /// select the next sibling of the selected row whose text starts with it, as a click
    /// would (preview, copy target).
    fn type_find(&self, c: char) {
        let Some(sh) = self.shared() else { return };
        let prefix = {
            let mut f = sh.find.borrow_mut();
            if f.1.elapsed() > Duration::from_secs(1) {
                f.0.clear();
            }
            f.0.push(c);
            f.1 = Instant::now();
            f.0.clone()
        };
        let cur = self.selection();
        let sibs = self.children(cur.and_then(|c| self.parent(c)).unwrap_or(self.root()));
        let names: Vec<String> = sibs.iter().map(|&s| self.text(s).unwrap_or_default()).collect();
        let at = cur.and_then(|c| sibs.iter().position(|&s| s == c));
        // A new prefix moves on from the selected row (typing one letter cycles); a longer
        // one may still match it.
        let start = match at {
            Some(a) if prefix.chars().count() == 1 => a + 1,
            Some(a) => a,
            None => 0,
        };
        let Some(m) = find_prefix(&names, start, &prefix).map(|k| sibs[k]) else { return };
        // Programmatic selection fires the event on some ports only: quiet it, then run the
        // handler once here.
        crate::copy::quietly(|| self.select(m));
        self.ensure_visible(m);
        let f = sh.on_sel.borrow().clone();
        if let Some(f) = f {
            f();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn item(text: &str, size: Option<u64>) -> Item {
        Item {
            node: Node::Leaf,
            text: text.into(),
            detail: String::new(),
            icon: String::new(),
            colour: None,
            bold: false,
            size,
            child_max: 0,
            expandable: false,
        }
    }

    #[test]
    fn store_child_max() {
        let mut s = Store::new();
        let f = s.add(NavItem(0), item("F", None));
        let a = s.add(f, item("a", None));
        let b = s.add(f, item("b", None));
        s.set_size(a, Some(64 << 10));
        assert_eq!(s.set_size(b, Some(4 << 20)), Some(f));
        assert_eq!(s.get(f).unwrap().child_max, 4 << 20);
        assert_eq!(s.set_size(b, None), Some(f));
        assert_eq!(s.get(f).unwrap().child_max, 64 << 10);
    }

    #[test]
    fn store_tree_ops() {
        let mut s = Store::new();
        let a = s.add(NavItem(0), item("A", None));
        let b = s.add(NavItem(0), item("B", None));
        let a1 = s.add(a, item("A1", None));
        assert_eq!(s.children(NavItem(0)), &[a, b]);
        assert_eq!(s.parent(a1), Some(a));
        assert_eq!(s.parent(a), Some(NavItem(0)));
        let p = s.ptr(a1).unwrap();
        assert_eq!(s.id_of(p), Some(a1));
        let a2 = s.add(a1, item("A2", None));
        assert_eq!(s.delete_children(a), vec![a2, a1]); // deepest first
        assert!(s.get(a1).is_none());
        assert!(s.id_of(p).is_none());
        assert!(s.children(a).is_empty());
        assert_eq!(s.children(NavItem(0)), &[a, b]);
    }

    #[test]
    fn store_set_expandable() {
        let mut s = Store::new();
        let a = s.add(NavItem(0), item("A", None));
        assert!(s.set_expandable(a, true));
        assert!(s.get(a).unwrap().expandable);
        assert!(!s.set_expandable(a, true)); // unchanged: no view refresh needed
        assert!(s.set_expandable(a, false));
        assert!(!s.get(a).unwrap().expandable);
        s.clear();
        assert!(!s.set_expandable(a, true)); // gone
    }

    #[test]
    fn store_stale_id() {
        let mut s = Store::new();
        assert!(s.get(NavItem(999)).is_none());
        let a = s.add(NavItem(0), item("A", None));
        s.clear();
        assert!(s.delete_children(a).is_empty());
        assert!(s.children(a).is_empty());
    }

    #[test]
    fn cell_value_round_trip() {
        let mut it = item("EMP", Some(4 << 20));
        it.icon = "table".into();
        it.detail = "scott@db".into();
        it.colour = Some((0xc8, 0x28, 0x0a));
        it.bold = true;
        let v = cell_value(&it, 264 << 20);
        let r = parse_cell(&v).unwrap();
        assert_eq!((r.icon, r.text, r.detail), ("table", "EMP", "scott@db"));
        assert_eq!(r.colour, Some((0xc8, 0x28, 0x0a)));
        assert!(r.bold);
        assert_eq!((r.size, r.max), (4 << 20, 264 << 20));
        let v = cell_value(&item("x", None), 0);
        let r = parse_cell(&v).unwrap();
        assert_eq!((r.colour, r.bold, r.size, r.max, r.detail), (None, false, 0, 0, ""));
        assert!(parse_cell("").is_none());
        let mut it = item("a\u{1f}b", None);
        it.detail = "c\u{1f}d".into();
        let v = cell_value(&it, 0);
        let r = parse_cell(&v).unwrap();
        assert_eq!((r.text, r.detail), ("a b", "c d"));
    }

    #[test]
    fn store_set_sizes_batch() {
        let mut s = Store::new();
        let f = s.add(NavItem(0), item("F", None));
        let g = s.add(NavItem(0), item("G", None));
        let a = s.add(f, item("a", Some(10)));
        let b = s.add(f, item("b", Some(20)));
        let c = s.add(g, item("c", Some(5)));
        let h = s.add(NavItem(0), item("H", None));
        let gone = s.add(h, item("gone", None));
        s.delete_children(h);
        // f's max rises, g's max stays 5 (c unchanged, d below it), gone id skipped.
        let d = s.add(g, item("d", Some(1)));
        let sizes = [(a, Some(30)), (d, Some(2)), (gone, Some(99))];
        let parents = s.set_sizes(&sizes);
        assert_eq!(parents, vec![f]);
        assert_eq!(s.get(f).unwrap().child_max, 30);
        assert_eq!(s.get(g).unwrap().child_max, 5);
        // Redraw all of f's children, only d under g, nothing for the gone id.
        assert_eq!(size_rows(&s, &sizes, parents), vec![a, b, d]);
        assert!(s.set_sizes(&[(c, Some(5))]).is_empty()); // max unchanged
    }

    #[test]
    fn store_replace_children() {
        let mut s = Store::new();
        let f = s.add(NavItem(0), item("F", None));
        let loading = s.add(f, item("Loading…", None));
        let a = s.add(loading, item("deep", None));
        let p = s.ptr(loading).unwrap();
        let (ids, gone) = s.replace_children(f, vec![item("x", Some(7)), item("y", Some(3))]);
        assert_eq!(gone, vec![a, loading]);
        assert_eq!(s.children(f), &ids[..]);
        assert_eq!(ids.len(), 2);
        assert!(ids.iter().all(|i| i.0 > a.0)); // ids never reused
        assert!(s.id_of(p).is_none());
        assert_eq!(s.graveyard.len(), 2); // freed only on purge, after the view was told
        assert_eq!(s.get(f).unwrap().child_max, 7);
        let (ids, gone) = s.replace_children(f, Vec::new());
        assert!(ids.is_empty() && gone.len() == 2);
        assert_eq!(s.get(f).unwrap().child_max, 0);
    }

    #[test]
    fn type_find_prefix() {
        let names: Vec<String> = ["DEPT", "EMP", "emp_hist", "Salgrade"].iter().map(|s| s.to_string()).collect();
        assert_eq!(find_prefix(&names, 0, "e"), Some(1));
        assert_eq!(find_prefix(&names, 2, "E"), Some(2)); // from the start row on
        assert_eq!(find_prefix(&names, 3, "e"), Some(1)); // wraps
        assert_eq!(find_prefix(&names, 1, "emp_"), Some(2));
        assert_eq!(find_prefix(&names, 0, "sal"), Some(3));
        assert_eq!(find_prefix(&names, 0, "x"), None);
        assert_eq!(find_prefix(&[], 0, "x"), None);
    }

    #[test]
    fn bar_fill_scales() {
        assert_eq!(bar_fill(48, 264 << 20, 264 << 20), 48);
        assert_eq!(bar_fill(48, 64 << 10, 264 << 20), 1); // tiny but visible
        assert_eq!(bar_fill(48, 132 << 20, 264 << 20), 24);
        assert_eq!(bar_fill(48, 5, 0), 0);
        assert_eq!(bar_fill(48, u64::MAX, u64::MAX), 48); // no overflow
    }

    #[test]
    fn store_delete_parks_until_purge() {
        let mut s = Store::new();
        let a = s.add(NavItem(0), item("A", None));
        let a1 = s.add(a, item("A1", None));
        let p = s.ptr(a1).unwrap();
        s.add(a1, item("A2", None));
        s.delete_children(a);
        assert!(s.id_of(p).is_none()); // gone for lookups at once ...
        assert_eq!(s.graveyard.len(), 2); // ... but its memory outlives the view's notification
        s.purge();
        assert!(s.graveyard.is_empty());
        s.add(NavItem(0), item("B", None));
        s.clear();
        assert_eq!(s.graveyard.len(), 2); // A and B
    }

    #[test]
    fn store_child_max_add_delete() {
        let mut s = Store::new();
        let f = s.add(NavItem(0), item("F", None));
        let a = s.add(f, item("a", Some(10)));
        assert_eq!(s.get(f).unwrap().child_max, 10);
        s.add(f, item("b", Some(50)));
        assert_eq!(s.get(f).unwrap().child_max, 50);
        assert_eq!(s.set_size(a, Some(20)), None); // max unchanged
        s.delete_children(f);
        assert_eq!(s.get(f).unwrap().child_max, 0);
    }
}
