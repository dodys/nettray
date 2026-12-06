// SPDX-License-Identifier: MIT
use nettray_core::state::{StateHub, StateSnapshot};
use nettray_core::types::{AirplaneModeState, NettrayState, WifiState, WiredInterface, WiredState};

fn state_with_wired(wired: WiredState) -> NettrayState {
    NettrayState {
        wifi: WifiState::Disconnected,
        wifi_networks: Vec::new(),
        wifi_powered: true,
        wired,
        vpns: Vec::new(),
        airplane: AirplaneModeState::Off,
    }
}

fn interface(index: u32, name: &str, online: bool) -> WiredInterface {
    WiredInterface {
        index,
        name: name.to_string(),
        operational_state: if online { "routable" } else { "off" }.to_string(),
        carrier_state: if online { "carrier" } else { "none" }.to_string(),
        online_state: if online { "online" } else { "" }.to_string(),
        administrative_state: "configured".to_string(),
        online,
    }
}

#[test]
fn first_snapshot_has_revision_one() {
    let hub = StateHub::new(state_with_wired(WiredState::default()));
    assert_eq!(hub.current().revision, 1);
}

#[test]
fn publishing_the_same_state_does_not_bump_the_revision() {
    let state = state_with_wired(WiredState::default());
    let hub = StateHub::new(state.clone());

    assert_eq!(hub.publish(state.clone()), hub.current());
    assert_eq!(hub.current().revision, 1);
}

#[test]
fn changed_states_receive_monotonic_revisions() {
    let hub = StateHub::new(state_with_wired(WiredState::default()));

    let first = hub.publish(state_with_wired(WiredState {
        interfaces: vec![interface(17, "eth0", true)],
    }));
    assert_eq!(first.revision, 2);

    let second = hub.publish(state_with_wired(WiredState::default()));
    assert_eq!(second.revision, 3);
}

#[tokio::test]
async fn subscribers_receive_the_current_and_next_snapshots() {
    let initial = state_with_wired(WiredState::default());
    let changed = state_with_wired(WiredState {
        interfaces: vec![interface(17, "eth0", true)],
    });

    let hub = StateHub::new(initial.clone());
    let mut receiver = hub.subscribe();

    assert_eq!(receiver.borrow_and_update().clone().state, initial);

    let snapshot = hub.publish(changed.clone());
    receiver
        .changed()
        .await
        .expect("state publisher remains alive");

    assert_eq!(
        receiver.borrow_and_update().clone(),
        StateSnapshot {
            revision: 2,
            state: changed,
        }
    );
    assert_eq!(snapshot.revision, 2);
}
