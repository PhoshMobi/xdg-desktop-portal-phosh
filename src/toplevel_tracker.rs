/*
 * Copyright (C) 2026 The Phosh Developers
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::collections::{HashMap, HashSet};
use std::hash::Hash;
use std::sync::{Arc, RwLock};
use std::thread;

use gtk::glib;
use wayland_client::backend::ObjectId;
use wayland_client::globals::{registry_queue_init, GlobalListContents};
use wayland_client::protocol::wl_registry::WlRegistry;
use wayland_client::{event_created_child, Connection, Dispatch, Proxy, QueueHandle};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_handle_v1::{
    self, ExtForeignToplevelHandleV1,
};
use wayland_protocols::ext::foreign_toplevel_list::v1::client::ext_foreign_toplevel_list_v1::{
    self, ExtForeignToplevelListV1,
};

const LOG_DOMAIN: &str = "xdpp-toplevel-tracker";

/*
 * Tracks the app IDs that have at least one toplevel via ext-foreign-toplevel-list-v1.
 *
 * Runs on its own Wayland connection, separate from GDK so we don't need to worry about
 * queue dispatch, etc.
 */

#[derive(Default)]
struct Entry {
    /// Pending App ID
    pending: Option<String>,
    /// Current App ID.
    app_id: Option<String>,
}

/// Hash map of toplevels from ext-foreign-toplevel-list-v1
/// Generic type for testing (u32 in tests, `ObjectId` in RL)
struct Toplevels<K> {
    entries: HashMap<K, Entry>, // Key: handle, value: toplevel
}

impl<K: Hash + Eq> Toplevels<K> {
    #[must_use]
    fn new() -> Self {
        Self {
            entries: HashMap::new(),
        }
    }

    fn add(&mut self, key: K) {
        self.entries.insert(key, Entry::default());
    }

    fn set_app_id(&mut self, key: &K, app_id: String) {
        if let Some(entry) = self.entries.get_mut(key) {
            entry.pending = Some(app_id);
        }
    }

    /// Set current `app_id` on `done`.
    fn done(&mut self, key: &K) {
        if let Some(entry) = self.entries.get_mut(key) {
            if let Some(app_id) = entry.pending.take() {
                entry.app_id = Some(app_id);
            }
        }
    }

    fn remove(&mut self, key: &K) {
        self.entries.remove(key);
    }

    /// Set of app IDs that have a toplevel.
    fn app_ids(&self) -> HashSet<String> {
        self.entries
            .values()
            .filter_map(|entry| entry.app_id.as_deref())
            .filter(|app_id| !app_id.is_empty())
            .map(String::from)
            .collect()
    }
}

/// Set of `AppIds` shared between Wayland thread and the reader (e.g. our background portal)
type SharedAppIdSet = Arc<RwLock<Option<HashSet<String>>>>;

/// Wayland side state
struct WlState {
    toplevels: Toplevels<ObjectId>,
    shared_app_id_set: SharedAppIdSet,
    on_appids_change: Box<dyn Fn() + Send>, // Closure invoked on appid change
    ready: bool,                            // Whether all toplevels arrived already
    published: Option<HashSet<String>>,
}

impl WlState {
    /// Publish the app IDs and call `on_change` if they changed since the last time.
    fn publish(&mut self) {
        if !self.ready {
            return;
        }

        let app_ids = self.toplevels.app_ids();
        if self.published.as_ref() == Some(&app_ids) {
            return;
        }

        glib::g_debug!(LOG_DOMAIN, "Apps with toplevels: {app_ids:?}");
        self.published = Some(app_ids.clone());
        *self.shared_app_id_set.write().unwrap() = Some(app_ids);
        (self.on_appids_change)();
    }
}

impl Dispatch<WlRegistry, GlobalListContents> for WlState {
    fn event(
        _state: &mut Self,
        _proxy: &WlRegistry,
        _event: <WlRegistry as Proxy>::Event,
        _data: &GlobalListContents,
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
    }
}

impl Dispatch<ExtForeignToplevelListV1, ()> for WlState {
    fn event(
        wl_state: &mut Self,
        proxy: &ExtForeignToplevelListV1,
        event: ext_foreign_toplevel_list_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_list_v1::Event::Toplevel { toplevel } => {
                wl_state.toplevels.add(toplevel.id());
            }
            ext_foreign_toplevel_list_v1::Event::Finished => {
                proxy.destroy();
            }
            _ => {}
        }
    }

    event_created_child!(WlState, ExtForeignToplevelListV1, [
        ext_foreign_toplevel_list_v1::EVT_TOPLEVEL_OPCODE => (ExtForeignToplevelHandleV1, ()),
    ]);
}

impl Dispatch<ExtForeignToplevelHandleV1, ()> for WlState {
    fn event(
        wl_state: &mut Self,
        proxy: &ExtForeignToplevelHandleV1,
        event: ext_foreign_toplevel_handle_v1::Event,
        _data: &(),
        _conn: &Connection,
        _qh: &QueueHandle<Self>,
    ) {
        match event {
            ext_foreign_toplevel_handle_v1::Event::AppId { app_id } => {
                wl_state.toplevels.set_app_id(&proxy.id(), app_id);
            }
            ext_foreign_toplevel_handle_v1::Event::Done => {
                wl_state.toplevels.done(&proxy.id());
                wl_state.publish();
            }
            ext_foreign_toplevel_handle_v1::Event::Closed => {
                wl_state.toplevels.remove(&proxy.id());
                proxy.destroy();
                wl_state.publish();
            }
            _ => {}
        }
    }
}

fn run(
    shared_app_id_set: SharedAppIdSet,
    on_appids_change: Box<dyn Fn() + Send>,
) -> Result<(), String> {
    // We use our own Wayland connection
    let conn =
        Connection::connect_to_env().map_err(|e| format!("Can't connect to Wayland: {e}"))?;
    let (globals, mut queue) =
        registry_queue_init::<WlState>(&conn).map_err(|e| format!("Can't get globals: {e}"))?;
    let qh = queue.handle();

    // Keep the list alive for as long as we dispatch.
    let _list: ExtForeignToplevelListV1 = globals
        .bind(&qh, 1..=1, ())
        .map_err(|e| format!("ext-foreign-toplevel-list-v1 is not available: {e}"))?;

    let mut wl_state = WlState {
        toplevels: Toplevels::new(),
        shared_app_id_set,
        on_appids_change,
        ready: false,
        published: None,
    };

    // Initial roundtrip to get initial toplevels
    queue
        .roundtrip(&mut wl_state)
        .map_err(|e| format!("Initial roundtrip failed: {e}"))?;
    wl_state.ready = true;
    wl_state.publish();

    loop {
        queue
            .blocking_dispatch(&mut wl_state)
            .map_err(|e| format!("Dispatching failed: {e}"))?;
    }
}

#[derive(Clone)]
pub struct ToplevelTracker {
    /// `None` as long as the state isn't known.
    apps: SharedAppIdSet,
}

impl ToplevelTracker {
    /// Start tracking. `on_appids_change` is called from the toplevel
    /// tracker's thread when the set of app IDs changes.
    pub fn spawn(on_appids_change: impl Fn() + Send + 'static) -> Self {
        let apps: SharedAppIdSet = Arc::new(RwLock::new(None));
        let shared = Arc::clone(&apps);
        let on_appids_change: Box<dyn Fn() + Send> = Box::new(on_appids_change);

        let result = thread::Builder::new()
            .name("toplevel-tracker".into())
            .spawn(move || {
                let result = run(Arc::clone(&shared), on_appids_change);
                // Whatever we published is stale from now on.
                *shared.write().unwrap() = None;
                if let Err(error) = result {
                    glib::g_critical!(LOG_DOMAIN, "Toplevel tracking stopped: {error}");
                }
            });
        if let Err(error) = result {
            glib::g_critical!(LOG_DOMAIN, "Failed to start toplevel tracking: {error}");
        }

        Self { apps }
    }

    /// The app IDs that currently have a toplevel or `None` if that isn't known.
    pub fn app_ids(&self) -> Option<HashSet<String>> {
        self.apps.read().unwrap().clone()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ids(toplevels: &Toplevels<u32>) -> Vec<String> {
        let mut ids: Vec<_> = toplevels.app_ids().into_iter().collect();
        ids.sort();
        ids
    }

    #[test]
    fn app_id_visible_after_done() {
        let mut t = Toplevels::new();
        t.add(1);
        t.set_app_id(&1, "org.example.App".into());
        assert!(ids(&t).is_empty());
        t.done(&1);
        assert_eq!(ids(&t), ["org.example.App"]);
    }

    #[test]
    fn app_id_change_needs_done() {
        let mut t = Toplevels::new();
        t.add(1);
        t.set_app_id(&1, "org.example.Old".into());
        t.done(&1);
        t.set_app_id(&1, "org.example.New".into());
        assert_eq!(ids(&t), ["org.example.Old"]);
        t.done(&1);
        assert_eq!(ids(&t), ["org.example.New"]);
    }

    #[test]
    fn app_with_two_toplevels_stays_until_last_closes() {
        let mut t = Toplevels::new();
        for key in [1, 2] {
            t.add(key);
            t.set_app_id(&key, "org.example.App".into());
            t.done(&key);
        }
        assert_eq!(ids(&t), ["org.example.App"]);
        t.remove(&1);
        assert_eq!(ids(&t), ["org.example.App"]);
        t.remove(&2);
        assert!(ids(&t).is_empty());
    }

    #[test]
    fn toplevels_without_app_id_are_skipped() {
        let mut t = Toplevels::new();
        t.add(1);
        t.done(&1);
        t.add(2);
        t.set_app_id(&2, String::new());
        t.done(&2);
        assert!(ids(&t).is_empty());
    }

    #[test]
    fn events_for_unknown_handles_are_ignored() {
        let mut t = Toplevels::new();
        t.set_app_id(&1, "org.example.App".into());
        t.done(&1);
        t.remove(&1);
        assert!(ids(&t).is_empty());
    }
}
