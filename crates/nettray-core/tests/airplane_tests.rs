// SPDX-License-Identifier: MIT
use nettray_core::types::AirplaneModeState;

#[test]
fn test_airplane_mode_state_serialization() {
    let state = AirplaneModeState::Off;
    let json = serde_json::to_string(&state).unwrap();
    let deserialized: AirplaneModeState = serde_json::from_str(&json).unwrap();
    assert!(matches!(deserialized, AirplaneModeState::Off));

    let state = AirplaneModeState::On {
        was_blocked_before: true,
    };
    let json = serde_json::to_string(&state).unwrap();
    let deserialized: AirplaneModeState = serde_json::from_str(&json).unwrap();
    assert!(matches!(
        deserialized,
        AirplaneModeState::On {
            was_blocked_before: true
        }
    ));
}
