/*
 * Copyright (C) 2026 The Phosh Developers
 *
 * SPDX-License-Identifier: GPL-3.0-or-later
 */

use std::collections::HashMap;
use std::sync::{Arc, OnceLock};

use ashpd::async_trait::async_trait;
use ashpd::backend::background::{
    Activity, AppState, AutoStartFlags, Background as BackgroundResult, BackgroundImpl,
    BackgroundSignalEmitter,
};
use ashpd::backend::request::RequestImpl;
use ashpd::desktop::HandleToken;
use ashpd::{MaybeAppID, PortalError};
use gtk::glib;

use crate::toplevel_tracker::ToplevelTracker;

const LOG_DOMAIN: &str = "xdpp-background";

/*
 * Handler for Background interface requests.
 *
 * xdg-desktop-portal lists the running Flatpak itself and uses our `GetAppState` to figure
 * out if it has a toplevel.
 */

pub struct Background {
    tracker: ToplevelTracker,
    emitter: Arc<OnceLock<Arc<dyn BackgroundSignalEmitter>>>,
}

impl Default for Background {
    fn default() -> Self {
        Self::new()
    }
}

impl Background {
    /// Must be called from within the tokio runtime.
    #[must_use]
    pub fn new() -> Self {
        let emitter: Arc<OnceLock<Arc<dyn BackgroundSignalEmitter>>> = Arc::default();
        let runtime = tokio::runtime::Handle::current();
        let toplevel_tracker = ToplevelTracker::spawn({
            let emitter = emitter.clone();
            move || {
                // FIXME: ashpd never calls `set_signal_emitter()` so this is a no-op for now.
                let Some(emitter) = emitter.get().cloned() else {
                    return;
                };
                runtime.spawn(async move {
                    if let Err(error) = emitter.emit_changed().await {
                        glib::g_critical!(
                            LOG_DOMAIN,
                            "Failed to emit RunningApplicationsChanged: {error}"
                        );
                    }
                });
            }
        });

        Self {
            tracker: toplevel_tracker,
            emitter,
        }
    }
}

#[async_trait]
impl RequestImpl for Background {
    async fn close(&self, _token: HandleToken) {
        // Nothing to do, we don't call send_request either as there's
        // no "glib world" responder
    }
}

#[async_trait]
impl BackgroundImpl for Background {
    async fn get_app_state(&self) -> Result<HashMap<MaybeAppID, AppState>, PortalError> {
        let Some(app_ids) = self.tracker.app_ids() else {
            return Err(PortalError::Failed(String::from("Toplevels are not known")));
        };

        // TODO: we don't cover active state atm but that's not used by the portal anyway atm
        Ok(app_ids
            .into_iter()
            .map(|app_id| (MaybeAppID::from(app_id), AppState::Running))
            .collect())
    }

    async fn notify_background(
        &self,
        _token: HandleToken,
        app_id: MaybeAppID,
        name: &str,
    ) -> Result<BackgroundResult, PortalError> {
        glib::g_debug!(LOG_DOMAIN, "{name} ({app_id}) runs in the background");

        // TODO: We allow all apps, GNOME portal does the same
        Ok(BackgroundResult::new(Activity::AllowInstance))
    }

    async fn enable_autostart(
        &self,
        _app_id: MaybeAppID,
        _enable: bool,
        _commandline: Vec<String>,
        _flags: AutoStartFlags,
    ) -> Result<bool, PortalError> {
        // Deprecated, xdg-desktop-portal doesn't call this anymore.
        Ok(false)
    }

    fn set_signal_emitter(&mut self, signal_emitter: Arc<dyn BackgroundSignalEmitter>) {
        let _ = self.emitter.set(signal_emitter);
    }
}
