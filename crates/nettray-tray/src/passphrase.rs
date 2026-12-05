// SPDX-License-Identifier: MIT
use std::io;

use tokio::process::Command;

/// Collects a Wi-Fi passphrase through a desktop dialog, GTK-first.
///
/// `zenity` is tried before `kdialog`; the passphrase only travels through
/// the helper's stdout and is never logged or passed through argv again.
pub async fn prompt_passphrase(ssid: &str) -> io::Result<String> {
    let title = format!("Passphrase for {ssid}");

    let helpers: [(&str, Vec<String>); 2] = [
        (
            "zenity",
            vec!["--password".to_string(), format!("--title={title}")],
        ),
        ("kdialog", vec!["--password".to_string(), title.clone()]),
    ];

    for (program, args) in &helpers {
        match run_helper(program, args).await {
            Ok(passphrase) => return Ok(passphrase),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                log::debug!("passphrase helper {program} is not installed");
            }
            Err(error) => return Err(error),
        }
    }

    Err(io::Error::new(
        io::ErrorKind::NotFound,
        "no passphrase dialog available (install zenity or kdialog, or use nettray CLI)",
    ))
}

async fn run_helper(program: &str, args: &[String]) -> io::Result<String> {
    let output = Command::new(program).args(args).output().await?;

    if !output.status.success() {
        // A non-zero exit is the user dismissing the dialog; the passphrase
        // must not be sent to the daemon in that case.
        return Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "passphrase prompt was cancelled",
        ));
    }

    let passphrase = String::from_utf8_lossy(&output.stdout)
        .trim_end_matches(['\r', '\n'])
        .to_string();

    if passphrase.is_empty() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "passphrase must not be empty",
        ));
    }

    Ok(passphrase)
}
