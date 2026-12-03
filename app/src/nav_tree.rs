//! Plain item store behind the Connections DataView model (no wx).
#![allow(dead_code)] // removed once the navigator uses NavTree (plan Task 4)

use crate::connections::Node;
use std::collections::HashMap;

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
        let item = Box::new(item);
        self.by_ptr.insert(&*item as *const Item as usize, id);
        self.entries.insert(id, Entry { item, parent: parent.0, children: Vec::new() });
        match self.entries.get_mut(&parent.0) {
            Some(p) => p.children.push(NavItem(id)),
            None => self.root.push(NavItem(id)),
        }
        self.recompute_max(parent.0);
        NavItem(id)
    }

    pub fn get(&self, it: NavItem) -> Option<&Item> {
        self.entries.get(&it.0).map(|e| &*e.item)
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

    /// Remove `it` and its subtree; ids deepest first.
    pub fn delete(&mut self, it: NavItem) -> Vec<NavItem> {
        let Some(parent) = self.entries.get(&it.0).map(|e| e.parent) else { return Vec::new() };
        let mut out = self.delete_children(it);
        if let Some(e) = self.entries.remove(&it.0) {
            self.by_ptr.remove(&(&*e.item as *const Item as usize));
            out.push(it);
        }
        match self.entries.get_mut(&parent) {
            Some(p) => p.children.retain(|&c| c != it),
            None => self.root.retain(|&c| c != it),
        }
        self.recompute_max(parent);
        out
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
                out.push(k);
            }
        }
        if let Some(e) = self.entries.get_mut(&it.0) {
            e.item.child_max = 0;
        }
        out
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.by_ptr.clear();
        self.root.clear();
    }

    /// Set size and recompute the parent's `child_max`; returns the parent
    /// when it is a real item and its `child_max` changed.
    pub fn set_size(&mut self, it: NavItem, size: Option<u64>) -> Option<NavItem> {
        let parent = {
            let e = self.entries.get_mut(&it.0)?;
            e.item.size = size;
            e.parent
        };
        self.recompute_max(parent).then_some(NavItem(parent))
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
        assert_eq!(s.delete(a), vec![a1, a]);
        assert!(s.get(a1).is_none());
        assert!(s.id_of(p).is_none());
        assert_eq!(s.children(NavItem(0)), &[b]);
    }

    #[test]
    fn store_stale_id() {
        let mut s = Store::new();
        assert!(s.get(NavItem(999)).is_none());
        let a = s.add(NavItem(0), item("A", None));
        s.delete(a);
        assert!(s.delete_children(a).is_empty());
        assert!(s.children(a).is_empty());
    }

    #[test]
    fn store_child_max_add_delete() {
        let mut s = Store::new();
        let f = s.add(NavItem(0), item("F", None));
        let a = s.add(f, item("a", Some(10)));
        assert_eq!(s.get(f).unwrap().child_max, 10);
        let b = s.add(f, item("b", Some(50)));
        assert_eq!(s.get(f).unwrap().child_max, 50);
        assert_eq!(s.set_size(a, Some(20)), None); // max unchanged
        s.delete(b);
        assert_eq!(s.get(f).unwrap().child_max, 20);
    }
}
