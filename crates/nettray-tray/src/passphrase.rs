// SPDX-License-Identifier: MIT
use std::io;

use tokio::process::Command;

/// Dialog helper argv for a visible text or hidden password prompt.
fn helper_argv(entry: bool, title: &str) -> [(&'static str, Vec<String>); 2] {
    if entry {
        [
            (
                "zenity",
                vec!["--entry".to_string(), format!("--text={title}")],
            ),
            ("kdialog", vec!["--inputbox".to_string(), title.to_string()]),
        ]
    } else {
        [
            (
                "zenity",
                vec!["--password".to_string(), format!("--title={title}")],
            ),
            ("kdialog", vec!["--password".to_string(), title.to_string()]),
        ]
    }
}

async fn prompt_via(entry: bool, title: &str) -> io::Result<String> {
    for (program, args) in &helper_argv(entry, title) {
        match run_helper(program, args).await {
            Ok(value) => return Ok(value),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                log::debug!("dialog helper {program} is not installed");
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no dialog available (install zenity or kdialog, or use nettray CLI)",
    ))
}

async fn run_helper(program: &str, args: &[String]) -> io::Result<String> {
    let output = Command::new(program).args(args).output().await?;

    if !output.status.success() {
        // A non-zero exit is the user dismissing the dialog; the secret must
        // not be sent to the daemon in that case.
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "prompt was cancelled",
        ));
    }

    let value = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();

    if value.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "input must not be empty",
        ));
    }

    Ok(value)
}

/// Prompts for a hidden secret (Wi-Fi passphrase).
pub async fn prompt_passphrase(ssid: &str) -> io::Result<String> {
    prompt_via(false, &format!("Passphrase for {ssid}")).await
}

/// Prompts for visible text (VPN username).
pub async fn prompt_text(title: &str) -> io::Result<String> {
    prompt_via(true, title).await
}

/// Prompts for VPN credentials: a visible username, then a hidden password.
///
/// They only travel through the helper's stdout and the single `vpn.up`
/// frame — never argv, never logs, never persisted.
pub async fn prompt_credentials(profile: &str) -> io::Result<(String, String)> {
    let username = prompt_text(&format!("Username for {profile}")).await?;
    let password = prompt_via(false, &format!("Password for {profile}")).await?;
    Ok((username, password))
}
