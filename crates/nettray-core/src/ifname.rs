// SPDX-License-Identifier: MIT
//! Kernel network-interface and socket names derived from profile names.

/// Sanitizes `profile` into a name usable as a netlink interface (like
/// wg-quick): only `[a-zA-Z0-9_.-]`, truncated to `IFNAMSIZ - 1`. Returns
/// `fallback` when nothing usable is left.
pub fn interface_name(profile: &str, fallback: &str) -> String {
    let sanitized: String = profile
        .chars()
        .filter(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
        .collect();
    let truncated: String = sanitized.chars().take(15).collect();
    if truncated.is_empty() {
        fallback.to_string()
    } else {
        truncated
    }
}
