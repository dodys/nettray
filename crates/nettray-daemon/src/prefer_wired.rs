// SPDX-License-Identifier: MIT
use std::time::{Duration, Instant};

use nettray_core::types::WiredState;

/// What the prefer-wired policy wants done right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Action {
    None,
    /// A tracked wired link has been routable for the whole debounce window
    /// while Wi-Fi was connected: disconnect the Wi-Fi.
    DisconnectWifi,
    /// The wired link that caused a prefer-wired disconnect went away:
    /// reconnect Wi-Fi via autoconnect.
    ReconnectWifi,
}

/// The prefer-wired policy state machine.
///
/// Rules:
/// - A wired link must stay routable for the whole debounce window before
///   Wi-Fi is disconnected, so a flapping link cannot bounce the radio.
/// - Wi-Fi is disconnected **once per wired session**: if the user manually
///   reconnects Wi-Fi while wired is still up, the policy does not fight
///   them. The session resets when the wired link stops being routable.
/// - When that wired link goes away and Wi-Fi is still disconnected by the
///   policy, Wi-Fi is reconnected via autoconnect (wireless falls back).
pub(crate) struct PreferWired {
    enabled: bool,
    debounce: Duration,
    session_active: bool,
    candidate_since: Option<Instant>,
    disconnected_this_session: bool,
}

impl PreferWired {
    pub(crate) fn new(enabled: bool) -> Self {
        Self {
            enabled,
            debounce: DEBOUNCE,
            session_active: false,
            candidate_since: None,
            disconnected_this_session: false,
        }
    }

    /// Same policy with a custom debounce window (integration tests).
    #[cfg(test)]
    pub(crate) fn with_debounce(enabled: bool, debounce: Duration) -> Self {
        Self {
            enabled,
            debounce,
            session_active: false,
            candidate_since: None,
            disconnected_this_session: false,
        }
    }

    /// Feeds one wired + Wi-Fi observation into the policy.
    pub(crate) fn evaluate(
        &mut self,
        wired_routable: bool,
        wifi_connected: bool,
        now: Instant,
    ) -> Action {
        if !self.enabled {
            self.reset();
            return Action::None;
        }

        if wired_routable {
            if !self.session_active {
                // A fresh wired session: start a new disconnect budget.
                self.session_active = true;
                self.candidate_since = None;
                self.disconnected_this_session = false;
            }

            if wifi_connected && !self.disconnected_this_session {
                let since = *self.candidate_since.get_or_insert(now);
                if now.duration_since(since) >= self.debounce {
                    self.disconnected_this_session = true;
                    self.candidate_since = None;
                    return Action::DisconnectWifi;
                }
            } else {
                // Not connected, already disconnected, or reconnected by the
                // user: no disconnect candidate.
                self.candidate_since = None;
            }
        } else {
            self.candidate_since = None;
            if self.session_active {
                self.session_active = false;
                if self.disconnected_this_session {
                    self.disconnected_this_session = false;
                    if !wifi_connected {
                        return Action::ReconnectWifi;
                    }
                }
            }
        }

        Action::None
    }

    /// When the pending disconnect candidate's debounce runs out, if a
    /// candidate is pending. The daemon re-evaluates at that moment.
    pub(crate) fn deadline(&self) -> Option<Instant> {
        self.candidate_since.map(|since| since + self.debounce)
    }

    fn reset(&mut self) {
        self.session_active = false;
        self.candidate_since = None;
        self.disconnected_this_session = false;
    }
}

/// A tracked wired interface is routable, per networkd's operational state.
pub(crate) fn wired_routable(wired: &WiredState) -> bool {
    wired
        .interfaces
        .iter()
        .any(|interface| interface.operational_state == "routable")
}

/// How long the wired link must stay routable before Wi-Fi is disconnected.
pub(crate) const DEBOUNCE: Duration = Duration::from_secs(2);

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::types::WiredInterface;

    fn t(secs: u64) -> Instant {
        Instant::now() + Duration::from_secs(secs)
    }

    fn wired(routable: bool) -> WiredState {
        WiredState {
            interfaces: vec![WiredInterface {
                index: 2,
                name: "eth0".to_string(),
                operational_state: if routable { "routable" } else { "off" }.to_string(),
                carrier_state: "carrier".to_string(),
                online_state: if routable { "online" } else { "" }.to_string(),
                administrative_state: "configured".to_string(),
                online: routable,
            }],
        }
    }

    #[test]
    fn disabled_policy_never_acts() {
        let mut policy = PreferWired::new(false);
        for at in 0..5 {
            assert_eq!(
                policy.evaluate(true, true, t(at)),
                Action::None,
                "disabled policy must stay idle"
            );
        }
        assert!(wired_routable(&wired(true)));
    }

    #[test]
    fn a_pending_candidate_has_a_deadline_one_debounce_later() {
        let mut policy = PreferWired::new(true);
        assert_eq!(policy.deadline(), None);

        let start = Instant::now();
        policy.evaluate(true, true, start);
        assert_eq!(policy.deadline(), Some(start + DEBOUNCE));

        // Wi-Fi went away on its own: nothing left to wait for.
        policy.evaluate(true, false, start + Duration::from_secs(1));
        assert_eq!(policy.deadline(), None);
    }

    #[test]
    fn wifi_disconnects_after_the_debounce_window() {
        let mut policy = PreferWired::new(true);

        // Wired becomes routable at t=0: no action yet (debounce running).
        assert_eq!(policy.evaluate(true, true, t(0)), Action::None);
        // Still inside the window.
        assert_eq!(
            policy.evaluate(true, true, t(1)),
            Action::None,
            "debounce must not have elapsed"
        );
        // Window elapsed: disconnect.
        assert_eq!(policy.evaluate(true, true, t(2)), Action::DisconnectWifi);
        // No repeat while wired stays up.
        assert_eq!(policy.evaluate(true, true, t(3)), Action::None);
        assert_eq!(policy.evaluate(true, false, t(4)), Action::None);
    }

    #[test]
    fn a_flapping_link_never_reaches_the_debounce_window() {
        let mut policy = PreferWired::new(true);

        assert_eq!(policy.evaluate(true, true, t(0)), Action::None);
        // Link drops mid-window and comes back: the countdown restarts.
        assert_eq!(policy.evaluate(false, true, t(1)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(2)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(3)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(4)), Action::DisconnectWifi);
    }

    #[test]
    fn wired_going_away_reconnects_wifi_once() {
        let mut policy = PreferWired::new(true);

        assert_eq!(policy.evaluate(true, true, t(0)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(2)), Action::DisconnectWifi);
        assert_eq!(policy.evaluate(true, false, t(3)), Action::None);

        // Wired drops: reconnect exactly once.
        assert_eq!(policy.evaluate(false, false, t(5)), Action::ReconnectWifi);
        assert_eq!(policy.evaluate(false, false, t(6)), Action::None);
        // Wifi reconnected on its own before the wired drop: no reconnect.
    }

    #[test]
    fn the_policy_does_not_fight_a_manual_wifi_reconnect() {
        let mut policy = PreferWired::new(true);

        assert_eq!(policy.evaluate(true, true, t(0)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(2)), Action::DisconnectWifi);
        assert_eq!(policy.evaluate(true, false, t(3)), Action::None);

        // The user reconnects while wired is still up.
        assert_eq!(policy.evaluate(true, true, t(4)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(6)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(10)), Action::None);

        // Later the wired link drops while the user is on Wi-Fi: nothing to
        // reconnect, and the next wired session disconnects again.
        assert_eq!(policy.evaluate(false, true, t(11)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(12)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(14)), Action::DisconnectWifi);
    }

    #[test]
    fn wifi_that_was_never_disconnected_by_the_policy_is_left_alone() {
        let mut policy = PreferWired::new(true);

        // Wi-Fi already down (user action), wired becomes routable: nothing
        // to disconnect, and no reconnect when wired drops.
        assert_eq!(policy.evaluate(true, false, t(0)), Action::None);
        assert_eq!(policy.evaluate(true, false, t(5)), Action::None);
        assert_eq!(policy.evaluate(false, false, t(6)), Action::None);
        assert_eq!(policy.evaluate(false, false, t(7)), Action::None);
    }

    #[test]
    fn a_new_wired_session_budgets_a_new_disconnect() {
        let mut policy = PreferWired::new(true);

        assert_eq!(policy.evaluate(true, true, t(0)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(2)), Action::DisconnectWifi);
        // Wired flaps: new session, full debounce again.
        assert_eq!(policy.evaluate(false, false, t(3)), Action::ReconnectWifi);
        assert_eq!(policy.evaluate(true, false, t(4)), Action::None);
        // Autoconnect brought Wi-Fi back while wired is up? The reconnect in
        // the previous step happens *after* the drop, so this state belongs
        // to a fresh session once wired returns with Wi-Fi connected.
        assert_eq!(policy.evaluate(true, true, t(5)), Action::None);
        assert_eq!(policy.evaluate(true, true, t(7)), Action::DisconnectWifi);
    }
}
