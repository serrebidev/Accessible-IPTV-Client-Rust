//! The tree control on Linux and macOS, where screen readers cannot
//! reliably read wxTreeCtrl.
//!
//! wxGTK draws wxTreeCtrl itself, so Orca and Linda see an empty panel and
//! arrowing through it says nothing. This keeps the wxTreeCtrl calls the app
//! makes but sits on wxDataViewTreeCtrl, which is GTK's own tree view on
//! Linux and the native Cocoa data view on macOS, both read by the platform
//! screen reader. Windows keeps the native wxTreeCtrl. The GTK-specific
//! calls below are Linux-only; macOS needs none of them.
//!
//! Differences it papers over:
//! - Every node is a container: one without children reads as a plain item,
//!   and a node can gain children later, which a data view leaf cannot.
//! - The hidden root is the data view's invisible root (`TreeItemId(0)`).
//! - Programmatic `select_item` synchronizes the tree with the current
//!   category. Selection handlers run for user navigation.
//! - Left and Right collapse, expand and move between parent and child, and a
//!   typed letter jumps to the next item starting with it, as in a Windows
//!   tree; GTK's tree view uses Shift+arrows and a search box instead.

#![allow(clippy::trivially_copy_pass_by_ref)] // Match wxTreeCtrl's signatures.

use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::ffi::c_void;
use std::rc::Rc;

use wxdragon::event::{Event, EventType, WindowEvents, WxEvtHandler};
use wxdragon::ffi;
use wxdragon::keycode::{WXK_LEFT, WXK_RIGHT};
use wxdragon::prelude::*;
use wxdragon::widgets::dataview::{
    DataViewEventHandler, DataViewItem, DataViewTreeCtrl, DataViewTreeCtrlStyle,
};

/// An item of the tree; the hidden root is 0.
#[derive(Clone, Debug, Default, PartialEq, Eq, Hash)]
pub struct TreeItemId(usize);

impl From<&TreeItemId> for u64 {
    fn from(item: &TreeItemId) -> Self {
        item.0 as u64
    }
}

/// Where `get_next_child` continues.
pub struct TreeIterationCookie(usize);

type Handler = Rc<dyn Fn()>;

#[derive(Default)]
struct Inner {
    selection_handlers: RefCell<Vec<Handler>>,
    last_selection: Cell<usize>,
    /// Set while `go_to` steps through rows: only the last one is reported.
    moving: Cell<bool>,
}

thread_local! {
    static TREES: RefCell<HashMap<usize, Rc<Inner>>> = RefCell::new(HashMap::new());
}

#[cfg(target_os = "linux")]
const GDK_KEY_UP: u32 = 0xff52;
#[cfg(target_os = "linux")]
const GDK_KEY_DOWN: u32 = 0xff54;

#[cfg(target_os = "linux")]
#[link(name = "gtk-3")]
unsafe extern "C" {
    fn gtk_bin_get_child(bin: *mut c_void) -> *mut c_void;
    fn gtk_bindings_activate(object: *mut c_void, keyval: u32, modifiers: u32) -> i32;
    fn gtk_tree_view_set_enable_search(tree_view: *mut c_void, enable: i32);
}

fn id_of(item: &DataViewItem) -> usize {
    item.get_id::<c_void>().map_or(0, |p| p as usize)
}

fn dv(id: usize) -> DataViewItem {
    if id == 0 {
        DataViewItem::default()
    } else {
        // SAFETY: ids come from items of this control; the data view takes
        // them back as the same item.
        unsafe { DataViewItem::from_id_ptr(id as *const c_void) }
    }
}

pub struct TreeCtrlBuilder<'a> {
    parent: &'a dyn WxWidget,
}

impl TreeCtrlBuilder<'_> {
    /// Every tree in the app hides its root, which is the data view's shape.
    pub fn with_style(self, _style: TreeCtrlStyle) -> Self {
        self
    }

    pub fn build(self) -> TreeCtrl {
        let builder = DataViewTreeCtrl::builder(self.parent).with_style(
            DataViewTreeCtrlStyle::from_bits_retain(ffi::WXD_DV_NO_HEADER),
        );
        let tree = TreeCtrl {
            ctrl: builder.build(),
        };
        // The shim's own type-ahead replaces GTK's search box, which takes
        // focus into a popup the screen reader reads as a stray edit field.
        // Linux-only: macOS VoiceOver reads the native data view as-is.
        #[cfg(target_os = "linux")]
        {
            let view = tree.view();
            if !view.is_null() {
                // SAFETY: a live GtkTreeView.
                unsafe { gtk_tree_view_set_enable_search(view, 0) };
            }
        }
        tree.bind_own_events();
        tree
    }
}

#[derive(Clone, Copy)]
pub struct TreeCtrl {
    ctrl: DataViewTreeCtrl,
}

impl WxWidget for TreeCtrl {
    fn handle_ptr(&self) -> *mut ffi::wxd_Window_t {
        self.ctrl.handle_ptr()
    }

    fn is_valid(&self) -> bool {
        self.ctrl.is_valid()
    }
}

impl WxEvtHandler for TreeCtrl {
    unsafe fn get_event_handler_ptr(&self) -> *mut ffi::wxd_EvtHandler_t {
        // SAFETY: forwarded to the control this wraps.
        unsafe { self.ctrl.get_event_handler_ptr() }
    }
}

impl WindowEvents for TreeCtrl {}

impl TreeCtrl {
    pub fn builder(parent: &dyn WxWidget) -> TreeCtrlBuilder<'_> {
        TreeCtrlBuilder { parent }
    }

    /// The `GtkTreeView`: a wxGTK data view's widget is a scrolled window
    /// holding it. Linux-only; the macOS data view is the native control.
    #[cfg(target_os = "linux")]
    fn view(&self) -> *mut c_void {
        let widget = self.get_handle();
        if widget.is_null() {
            return widget;
        }
        // SAFETY: the data view's live GtkScrolledWindow.
        unsafe { gtk_bin_get_child(widget) }
    }

    fn inner(&self) -> Rc<Inner> {
        let key = self.handle_ptr() as usize;
        TREES.with(|trees| trees.borrow_mut().entry(key).or_default().clone())
    }

    fn bind_own_events(&self) {
        let key = self.handle_ptr() as usize;
        let me = *self;
        self.ctrl.on_selection_changed(move |e| {
            let id = e.get_item().map_or(0, |item| id_of(&item));
            me.report_selection(id);
        });
        self.ctrl
            .bind_internal(EventType::KEY_DOWN, move |e: Event| {
                if !me.navigate(&e) && !me.type_ahead(&e) {
                    e.skip(true);
                }
            });
        self.ctrl
            .bind_internal(EventType::DESTROY, move |e: Event| {
                TREES.with(|trees| trees.borrow_mut().remove(&key));
                e.skip(true);
            });
    }

    // --- items ---

    #[allow(clippy::unused_self, clippy::unnecessary_wraps)] // Match wxTreeCtrl.
    pub fn add_root(
        &self,
        _text: &str,
        _image: Option<i32>,
        _selected: Option<i32>,
    ) -> Option<TreeItemId> {
        Some(TreeItemId(0))
    }

    #[allow(clippy::unused_self, clippy::unnecessary_wraps)] // Match wxTreeCtrl.
    pub fn get_root_item(&self) -> Option<TreeItemId> {
        Some(TreeItemId(0))
    }

    pub fn append_item(
        &self,
        parent: &TreeItemId,
        text: &str,
        _image: Option<i32>,
        _selected: Option<i32>,
    ) -> Option<TreeItemId> {
        let item = self.ctrl.append_container(&dv(parent.0), text, -1, -1);
        let id = id_of(&item);
        (id != 0).then_some(TreeItemId(id))
    }

    pub fn delete_children(&self, item: &TreeItemId) {
        self.inner().last_selection.set(0);
        if item.0 == 0 {
            self.ctrl.delete_all_items();
        } else {
            self.ctrl.delete_children(&dv(item.0));
        }
    }

    pub fn get_item_text(&self, item: &TreeItemId) -> Option<String> {
        (item.0 != 0).then(|| self.ctrl.get_item_text(&dv(item.0)))
    }

    pub fn set_item_text(&self, item: &TreeItemId, text: &str) {
        if item.0 != 0 {
            self.ctrl.set_item_text(&dv(item.0), text);
        }
    }

    // --- structure ---

    fn children(&self, id: usize) -> impl Iterator<Item = usize> {
        let ctrl = self.ctrl;
        let parent = dv(id);
        (0..ctrl.get_child_count(&parent))
            .map(move |pos| id_of(&ctrl.get_nth_child(&parent, pos)))
            .filter(|child| *child != 0)
    }

    pub fn get_item_parent(&self, item: &TreeItemId) -> Option<TreeItemId> {
        (item.0 != 0).then(|| TreeItemId(id_of(&self.ctrl.get_item_parent(&dv(item.0)))))
    }

    pub fn get_first_child(&self, item: &TreeItemId) -> Option<(TreeItemId, TreeIterationCookie)> {
        let first = self.children(item.0).next()?;
        Some((TreeItemId(first), TreeIterationCookie(1)))
    }

    pub fn get_next_child(
        &self,
        item: &TreeItemId,
        cookie: &mut TreeIterationCookie,
    ) -> Option<TreeItemId> {
        let next = self.children(item.0).nth(cookie.0)?;
        cookie.0 += 1;
        Some(TreeItemId(next))
    }

    pub fn item_has_children(&self, item: &TreeItemId) -> bool {
        self.ctrl.get_child_count(&dv(item.0)) != 0
    }

    // --- expansion ---

    pub fn expand(&self, item: &TreeItemId) {
        if item.0 != 0 {
            self.ctrl.expand(&dv(item.0));
        }
    }

    pub fn collapse(&self, item: &TreeItemId) {
        if item.0 != 0 {
            self.ctrl.collapse(&dv(item.0));
        }
    }

    pub fn is_expanded(&self, item: &TreeItemId) -> bool {
        item.0 == 0 || self.ctrl.is_expanded(&dv(item.0))
    }

    // --- selection and focus ---

    pub fn get_selection(&self) -> Option<TreeItemId> {
        let id = id_of(&self.ctrl.get_selection()?);
        (id != 0).then_some(TreeItemId(id))
    }

    pub fn get_focused_item(&self) -> Option<TreeItemId> {
        // SAFETY: the control is a wxDataViewCtrl.
        let raw = unsafe { ffi::wxd_DataViewCtrl_GetCurrentItem(self.handle_ptr()) };
        if raw.is_null() {
            return None;
        }
        // SAFETY: a freshly returned item this call now owns.
        let item = unsafe { DataViewItem::from_raw(raw) };
        let id = id_of(&item);
        (id != 0).then_some(TreeItemId(id))
    }

    pub fn select_item(&self, item: &TreeItemId) {
        if item.0 == 0 {
            return;
        }
        // Category refresh can hold a borrow of the model while selecting.
        self.inner().last_selection.set(item.0);
        self.ctrl.select(&dv(item.0));
    }

    /// Moves the cursor and selection to `id`. On Linux that is done
    /// with GTK's own Up or Down key binding, once per row on the way:
    /// screen readers hear a cursor move only when a key binding makes
    /// it, and the binding starts from the row GTK last moved to
    /// itself, because wx's `SetCurrentItem` is silent and ignored.
    /// Elsewhere (macOS) the native data view takes a plain select.
    fn go_to(&self, id: usize) {
        #[cfg(not(target_os = "linux"))]
        {
            self.ctrl.select(&dv(id));
            self.report_selection(id);
            return;
        }
        #[cfg(target_os = "linux")]
        {
            let mut rows = Vec::new();
            self.visible(0, &mut rows);
            let target = rows.iter().position(|r| *r == id);
            let here = self
                .current()
                .and_then(|c| rows.iter().position(|r| *r == c));
            let (Some(target), Some(here)) = (target, here) else {
                self.ctrl.select(&dv(id));
                self.report_selection(id);
                return;
            };
            let key = if target > here {
                GDK_KEY_DOWN
            } else {
                GDK_KEY_UP
            };
            let view = self.view();
            if view.is_null() {
                return;
            }
            let inner = self.inner();
            inner.moving.set(true);
            for _ in 0..target.abs_diff(here) {
                // SAFETY: a live GtkTreeView.
                unsafe { gtk_bindings_activate(view, key, 0) };
            }
            inner.moving.set(false);
            if let Some(selected) = self.get_selection() {
                self.report_selection(selected.0);
            }
        }
    }

    /// Runs the selection handlers once per change, for both the user's
    /// moves and `select_item`.
    fn report_selection(&self, id: usize) {
        let inner = self.inner();
        if id == 0 || inner.moving.get() || inner.last_selection.replace(id) == id {
            return;
        }
        let handlers = inner.selection_handlers.borrow().clone();
        for handler in handlers {
            handler();
        }
    }

    // --- keyboard ---

    fn current(&self) -> Option<usize> {
        self.get_focused_item()
            .or_else(|| self.get_selection())
            .map(|i| i.0)
    }

    /// Windows tree arrows: Right expands, then enters the branch; Left
    /// collapses, then goes up to the parent.
    fn navigate(&self, e: &Event) -> bool {
        if e.control_down() || e.alt_down() || e.shift_down() {
            return false;
        }
        let Some(code) = e.get_key_code() else {
            return false;
        };
        if code != WXK_RIGHT && code != WXK_LEFT {
            return false;
        }
        let Some(id) = self.current() else {
            return false;
        };
        let item = TreeItemId(id);
        if code == WXK_RIGHT {
            if !self.item_has_children(&item) {
                return true;
            }
            if !self.is_expanded(&item) {
                self.expand(&item);
            } else if let Some(first) = self.children(id).next() {
                self.go_to(first);
            }
        } else if self.item_has_children(&item) && self.is_expanded(&item) {
            self.collapse(&item);
        } else if let Some(parent) = self.get_item_parent(&item).filter(|p| p.0 != 0) {
            self.go_to(parent.0);
        }
        true
    }

    /// The rows a user can arrow to, in order.
    fn visible(&self, id: usize, out: &mut Vec<usize>) {
        for child in self.children(id) {
            out.push(child);
            if self.is_expanded(&TreeItemId(child)) {
                self.visible(child, out);
            }
        }
    }

    /// A typed character jumps to the next row starting with it, wrapping.
    fn type_ahead(&self, e: &Event) -> bool {
        if e.control_down() || e.alt_down() {
            return false;
        }
        let Some(typed) = e
            .get_unicode_key()
            .and_then(|c| u32::try_from(c).ok())
            .and_then(char::from_u32)
            .filter(|c| !c.is_control() && *c != ' ')
        else {
            return false;
        };
        let typed: String = typed.to_lowercase().collect();
        let mut rows = Vec::new();
        self.visible(0, &mut rows);
        let start = self
            .current()
            .and_then(|id| rows.iter().position(|r| *r == id))
            .map_or(0, |at| at + 1);
        let hit = rows[start..]
            .iter()
            .chain(&rows[..start])
            .find(|r| {
                self.ctrl
                    .get_item_text(&dv(**r))
                    .trim_start()
                    .to_lowercase()
                    .starts_with(&typed)
            })
            .copied();
        if let Some(hit) = hit {
            self.go_to(hit);
        }
        true
    }

    // --- events ---

    pub fn on_selection_changed<F: Fn() + 'static>(&self, callback: F) {
        self.inner()
            .selection_handlers
            .borrow_mut()
            .push(Rc::new(callback));
    }
}
