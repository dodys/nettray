// SPDX-License-Identifier: MIT
//! `nettray --daemon` and `nettray --tray`: replace this process with the
//! daemon or tray binary.

use std::os::unix::process::CommandExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

/// Where the package installs the daemon and tray binaries. Set at build
/// time through `NETTRAY_LIBEXEC_DIR` (Fedora: `/usr/libexec/nettray`) and
/// never read at run time, so the environment cannot point
/// `nettray --daemon` run as root at another binary.
pub const LIBEXEC_DIR: &str = match option_env!("NETTRAY_LIBEXEC_DIR") {
    Some(dir) => dir,
    None => "/usr/lib/nettray",
};

/// Where to look for `binary`, in order: next to the running `nettray`
/// (so a development build runs its own daemon and tray), then
/// `libexec_dir`.
fn candidates(binary: &str, exe_dir: Option<&Path>, libexec_dir: &Path) -> Vec<PathBuf> {
    let mut paths: Vec<PathBuf> = exe_dir.map(|dir| dir.join(binary)).into_iter().collect();
    let installed = libexec_dir.join(binary);
    if !paths.contains(&installed) {
        paths.push(installed);
    }
    paths
}

/// The first candidate that exists, or an error naming every place tried.
fn find(binary: &str, exe_dir: Option<&Path>, libexec_dir: &Path) -> Result<PathBuf, String> {
    let paths = candidates(binary, exe_dir, libexec_dir);
    if let Some(path) = paths.iter().find(|path| path.is_file()) {
        return Ok(path.clone());
    }
    let tried: Vec<String> = paths
        .iter()
        .map(|path| path.display().to_string())
        .collect();
    Err(format!("{binary} not found in {}", tried.join(" or ")))
}

/// Runs `binary` in place of this process, keeping the environment and the
/// PID. Returns only on failure, with the message to print.
pub fn exec(binary: &str) -> String {
    let exe = std::env::current_exe().ok();
    let exe_dir = exe.as_deref().and_then(Path::parent);
    let path = match find(binary, exe_dir, Path::new(LIBEXEC_DIR)) {
        Ok(path) => path,
        Err(message) => return message,
    };
    let error = Command::new(&path).exec();
    format!("cannot run {}: {error}", path.display())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// A fresh temporary directory, removed again when the test ends.
    struct ScratchDir(PathBuf);

    impl std::ops::Deref for ScratchDir {
        type Target = Path;

        fn deref(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for ScratchDir {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    fn scratch_dir(name: &str) -> ScratchDir {
        let dir =
            std::env::temp_dir().join(format!("nettray-launch-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        ScratchDir(dir)
    }

    #[test]
    fn a_binary_next_to_nettray_wins_over_the_installed_one() {
        let dev = scratch_dir("dev");
        let installed = scratch_dir("installed");
        std::fs::write(dev.join("nettray-tray"), "").unwrap();
        std::fs::write(installed.join("nettray-tray"), "").unwrap();

        assert_eq!(
            find("nettray-tray", Some(&*dev), &installed),
            Ok(dev.join("nettray-tray"))
        );
    }

    #[test]
    fn the_installed_binary_is_used_when_none_is_next_to_nettray() {
        let bin = scratch_dir("bin");
        let installed = scratch_dir("libexec");
        std::fs::write(installed.join("nettray-daemon"), "").unwrap();

        assert_eq!(
            find("nettray-daemon", Some(&*bin), &installed),
            Ok(installed.join("nettray-daemon"))
        );
    }

    #[test]
    fn a_missing_binary_names_both_places_it_looked() {
        let bin = scratch_dir("missing-bin");
        let installed = scratch_dir("missing-libexec");

        assert_eq!(
            find("nettray-daemon", Some(&*bin), &installed),
            Err(format!(
                "nettray-daemon not found in {} or {}",
                bin.join("nettray-daemon").display(),
                installed.join("nettray-daemon").display()
            ))
        );
    }

    #[test]
    fn the_installed_directory_is_looked_at_once() {
        let installed = Path::new("/usr/lib/nettray");

        assert_eq!(
            candidates("nettray-tray", Some(installed), installed),
            vec![installed.join("nettray-tray")]
        );
    }
}
