//! Weekly by Surface: each surface's share of the weekly limit, from the
//! breakdown the usage response already carries (no extra request - it is
//! a hub view over the shared cache). Keypad only, no settings; a press
//! refreshes.

use std::sync::Arc;

use async_trait::async_trait;
use chrono::{DateTime, Utc};
use openaction::{Action, Instance, OpenActionResult};
use serde::{Deserialize, Serialize};

use crate::breakdown::build_breakdown;
use crate::breakdown_icon::build_breakdown_icon;
use crate::history::Reading;
use crate::hub::{HubView, UsageHub, View};
use crate::hub_action::{HubActionCore, HubSettings};
use crate::source::UsageSnapshot;
use crate::surface::Output;

/// No settings: there is nothing to pick. Any stored value (unknown
/// fields included) loads as this.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct WeeklyBySurfaceSettings {}

/// What a Weekly by Surface key shows (always the same).
#[derive(Debug, Clone, PartialEq)]
pub struct BreakdownView;

impl HubView for BreakdownView {
    /// Always the key image: the action has no `Encoder` controller.
    fn output(
        &self,
        snapshot: Option<&UsageSnapshot>,
        _history: &[Reading],
        _keypad: bool,
        _now: DateTime<Utc>,
    ) -> Output {
        Output::Image(build_breakdown_icon(&build_breakdown(snapshot)))
    }
}

impl HubSettings for WeeklyBySurfaceSettings {
    fn view(&self) -> View {
        Arc::new(BreakdownView)
    }

    // Nothing to switch: a press only refreshes.
    const SWITCHED: &'static str = "weekly by surface settings";
}

#[derive(Clone)]
pub struct WeeklyBySurfaceAction {
    core: Arc<HubActionCore<WeeklyBySurfaceSettings>>,
}

impl WeeklyBySurfaceAction {
    pub fn new(hub: Arc<UsageHub>) -> Self {
        Self {
            core: Arc::new(HubActionCore::new(hub)),
        }
    }
}

#[async_trait]
impl Action for WeeklyBySurfaceAction {
    const UUID: &'static str = "com.jfms7s.claudeusage.weeklybysurface";
    type Settings = WeeklyBySurfaceSettings;

    async fn will_appear(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.core.appear(instance, settings).await
    }

    async fn did_receive_settings(
        &self,
        instance: &Instance,
        settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.core.settings_changed(instance, settings).await
    }

    async fn will_disappear(
        &self,
        instance: &Instance,
        _settings: &Self::Settings,
    ) -> OpenActionResult<()> {
        self.core.disappear(&instance.instance_id);
        Ok(())
    }

    /// A tap forces an immediate refresh of just that key.
    async fn key_up(&self, instance: &Instance, settings: &Self::Settings) -> OpenActionResult<()> {
        self.core.refresh(instance, settings).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::breakdown::tests::{four, snapshot};
    use crate::test_support::manifest_entry;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 9, 13, 20, 30, 0).unwrap()
    }

    #[test]
    fn the_manifest_entry_is_keypad_only_without_a_settings_page() {
        let entry = manifest_entry(<WeeklyBySurfaceAction as Action>::UUID);
        assert_eq!(entry["Name"], "Weekly by Surface");
        assert_eq!(entry["Controllers"], serde_json::json!(["Keypad"]));
        assert!(entry.get("Encoder").is_none());
        assert!(entry.get("PropertyInspectorPath").is_none());
    }

    #[test]
    fn a_key_with_a_breakdown_is_an_image() {
        let out = BreakdownView.output(Some(&snapshot(four())), &[], true, now());
        assert!(matches!(out, Output::Image(ref s) if s.starts_with("data:image/svg+xml;base64,")));
    }

    #[test]
    fn no_snapshot_and_no_breakdown_draw_different_keys() {
        let none = BreakdownView.output(None, &[], true, now());
        let empty = BreakdownView.output(Some(&snapshot(Vec::new())), &[], true, now());
        assert_ne!(none, empty);
    }

    #[test]
    fn a_press_has_nothing_to_switch_to() {
        assert!(WeeklyBySurfaceSettings::default().next().is_none());
    }
}
