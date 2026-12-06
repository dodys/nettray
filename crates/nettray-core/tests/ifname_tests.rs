// SPDX-License-Identifier: MIT
use nettray_core::ifname::interface_name;

#[test]
fn interface_names_are_sanitized_and_fit_ifnamsiz() {
    assert_eq!(interface_name("office", "fallback"), "office");
    assert_eq!(
        interface_name("Very Long Profile Name", "fallback"),
        "VeryLongProfile"
    );
    assert_eq!(interface_name("bad/name!", "fallback"), "badname");
    assert_eq!(interface_name("!!!", "fallback"), "fallback");
}
