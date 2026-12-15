// SPDX-License-Identifier: MIT
//! Opens a captive portal's sign-in page in the browser.

use std::io;

use tokio::process::Command;

/// Longest URL handed to the browser.
const MAX_URL_LEN: usize = 2048;

/// Whether `url` is fit to open: http or https, short, and without spaces
/// or control characters. The daemon checks the same; the tray does not
/// rely on it.
pub fn openable(url: &str) -> bool {
    let lower = url.to_ascii_lowercase();
    (lower.starts_with("http://") || lower.starts_with("https://"))
        && url.len() <= MAX_URL_LEN
        && !url.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// Opens `url` with `xdg-open`. The URL is one argument, never passed
/// through a shell.
pub async fn open(url: &str) -> io::Result<()> {
    if !openable(url) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "refusing to open a portal URL that is not plain http or https",
        ));
    }
    let status = Command::new("xdg-open")
        .arg(url)
        .kill_on_drop(false)
        .status()
        .await?;
    if status.success() {
        Ok(())
    } else {
        Err(io::Error::other(format!("xdg-open exited with {status}")))
    }
}

#[cfg(test)]
mod tests {
    use super::{MAX_URL_LEN, openable};

    #[test]
    fn only_plain_web_urls_are_opened() {
        assert!(openable("http://portal.test/login?x=1"));
        assert!(openable("HTTPS://portal.test/"));
        for url in [
            "file:///etc/passwd",
            "javascript:alert(1)",
            "--help",
            "http://portal.test/a b",
            "http://portal.test/\n",
            "",
        ] {
            assert!(!openable(url), "{url:?} must not be opened");
        }
        assert!(!openable(&format!(
            "http://portal.test/{}",
            "a".repeat(MAX_URL_LEN)
        )));
    }
}
