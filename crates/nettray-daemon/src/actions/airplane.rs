// SPDX-License-Identifier: MIT
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{self, Write};
use std::path::PathBuf;

use nettray_core::rfkill::{RfkillClient, RfkillOps};
use nettray_core::types::AirplaneModeState;
use serde::{Deserialize, Serialize};

const STATE_FILE: &str = "/var/lib/nettray/state.json";

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedRadio {
    index: u32,
    was_blocked_before: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
struct PersistedState {
    airplane_enabled: bool,
    radios: Vec<PersistedRadio>,
}

#[derive(Debug, Clone, Deserialize, PartialEq, Eq)]
struct LegacyPersistedState {
    wlan_soft_blocked: bool,
    was_blocked_before: bool,
}

pub struct AirplaneMode {
    rfkill: Box<dyn RfkillOps>,
    state_path: PathBuf,
}

/// Airplane-mode control surface, so the daemon can be built with fake
/// implementations in tests (see `integration_tests`).
pub trait AirplaneControl: Send + Sync {
    fn status(&self) -> Result<AirplaneModeState, io::Error>;
    fn on(&self) -> Result<(), io::Error>;
    fn off(&self) -> Result<(), io::Error>;
    fn toggle(&self) -> Result<(), io::Error>;
}

impl AirplaneControl for AirplaneMode {
    fn status(&self) -> Result<AirplaneModeState, io::Error> {
        AirplaneMode::status(self)
    }

    fn on(&self) -> Result<(), io::Error> {
        AirplaneMode::on(self)
    }

    fn off(&self) -> Result<(), io::Error> {
        AirplaneMode::off(self)
    }

    fn toggle(&self) -> Result<(), io::Error> {
        AirplaneMode::toggle(self)
    }
}

impl AirplaneMode {
    pub fn new() -> Result<Self, io::Error> {
        let rfkill = RfkillClient::new()?;
        let airplane = Self::with_parts(Box::new(rfkill), PathBuf::from(STATE_FILE));
        airplane.migrate_legacy_state()?;
        Ok(airplane)
    }

    pub(crate) fn with_parts(rfkill: Box<dyn RfkillOps>, state_path: PathBuf) -> Self {
        Self { rfkill, state_path }
    }

    /// Converts the original prototype state schema into the current
    /// per-device schema. Hardware state is never touched during migration.
    pub(crate) fn migrate_legacy_state(&self) -> Result<(), io::Error> {
        let Ok(content) = fs::read_to_string(&self.state_path) else {
            return Ok(());
        };

        if serde_json::from_str::<PersistedState>(&content).is_ok() {
            return Ok(());
        }

        let legacy: LegacyPersistedState = serde_json::from_str(&content).map_err(|error| {
            io::Error::new(
                io::ErrorKind::InvalidData,
                format!("invalid airplane state file: {error}"),
            )
        })?;
        let radios = self
            .rfkill
            .list()?
            .into_iter()
            .map(|device| PersistedRadio {
                index: device.index,
                was_blocked_before: legacy.was_blocked_before,
            })
            .collect();

        self.save_state(&PersistedState {
            airplane_enabled: legacy.wlan_soft_blocked,
            radios,
        })
    }

    /// Reports nettray's requested airplane mode, not whether some external
    /// tool happened to soft-block a WLAN radio.
    pub fn status(&self) -> Result<AirplaneModeState, io::Error> {
        match self.load_state()? {
            Some(state) if state.airplane_enabled => Ok(AirplaneModeState::On {
                was_blocked_before: state.radios.iter().any(|radio| radio.was_blocked_before),
            }),
            _ => Ok(AirplaneModeState::Off),
        }
    }

    pub fn on(&self) -> Result<(), io::Error> {
        let old_state = self.load_state()?;
        if old_state
            .as_ref()
            .is_some_and(|state| state.airplane_enabled)
        {
            return Ok(());
        }

        let devices = self.rfkill.list()?;
        if devices.is_empty() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                "no WLAN rfkill devices found",
            ));
        }

        let previous: Vec<PersistedRadio> = devices
            .iter()
            .map(|device| PersistedRadio {
                index: device.index,
                was_blocked_before: device.soft,
            })
            .collect();
        self.save_state(&PersistedState {
            airplane_enabled: true,
            radios: previous.clone(),
        })?;

        let mut applied = Vec::new();
        for device in devices {
            match self.rfkill.set_soft_block(device.index, true) {
                Ok(_) => applied.push(device.index),
                Err(error) => {
                    for index in applied {
                        let was_blocked = previous
                            .iter()
                            .find(|radio| radio.index == index)
                            .is_some_and(|radio| radio.was_blocked_before);
                        if let Err(rollback) = self.rfkill.set_soft_block(index, was_blocked) {
                            log::error!("failed to roll back rfkill device {index}: {rollback}");
                        }
                    }

                    match old_state {
                        Some(state) => {
                            if let Err(save) = self.save_state(&state) {
                                log::error!("failed to roll back airplane state: {save}");
                            }
                        }
                        None => {
                            if self.state_path.exists()
                                && let Err(remove) = fs::remove_file(&self.state_path)
                            {
                                log::error!("failed to remove airplane state: {remove}");
                            }
                        }
                    }

                    return Err(error);
                }
            }
        }

        Ok(())
    }

    pub fn off(&self) -> Result<(), io::Error> {
        let Some(state) = self.load_state()? else {
            return Ok(());
        };
        if !state.airplane_enabled {
            return Ok(());
        }

        let snapshots: BTreeMap<u32, bool> = state
            .radios
            .iter()
            .map(|radio| (radio.index, radio.was_blocked_before))
            .collect();
        let devices = self.rfkill.list()?;

        let mut first_error = None;
        for device in devices {
            let Some(was_blocked) = snapshots.get(&device.index) else {
                continue;
            };
            if device.soft == *was_blocked {
                continue;
            }

            if let Err(error) = self.rfkill.set_soft_block(device.index, *was_blocked) {
                first_error.get_or_insert(error);
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }

        self.save_state(&PersistedState {
            airplane_enabled: false,
            radios: Vec::new(),
        })
    }

    pub fn toggle(&self) -> Result<(), io::Error> {
        match self.status()? {
            AirplaneModeState::Off => self.on(),
            AirplaneModeState::On { .. } => self.off(),
        }
    }

    /// Reapplies the persisted requested mode. If airplane mode is off, it
    /// deliberately leaves externally managed rfkill state untouched.
    pub fn restore(&self) -> Result<(), io::Error> {
        let Some(state) = self.load_state()? else {
            return Ok(());
        };
        if !state.airplane_enabled {
            return Ok(());
        }

        let snapshots: BTreeMap<u32, bool> = state
            .radios
            .iter()
            .map(|radio| (radio.index, radio.was_blocked_before))
            .collect();
        for device in self.rfkill.list()? {
            if snapshots.contains_key(&device.index) {
                self.rfkill.set_soft_block(device.index, true)?;
            }
        }

        Ok(())
    }

    fn load_state(&self) -> Result<Option<PersistedState>, io::Error> {
        match fs::read_to_string(&self.state_path) {
            Ok(content) => serde_json::from_str(&content).map(Some).map_err(|error| {
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    format!("invalid airplane state file: {error}"),
                )
            }),
            Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }

    fn save_state(&self, state: &PersistedState) -> Result<(), io::Error> {
        let path = self.state_path.as_path();
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)?;
        }

        let file_name = path
            .file_name()
            .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "invalid state path"))?
            .to_string_lossy()
            .into_owned();
        let temporary = path.with_file_name(format!("{file_name}.tmp"));

        let json = serde_json::to_vec(state)?;
        let mut file = File::create(&temporary)?;
        file.write_all(&json)?;
        file.sync_all()?;
        drop(file);

        if let Err(error) = fs::rename(&temporary, path) {
            let _ = fs::remove_file(&temporary);
            return Err(error);
        }

        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::Path;
    use std::sync::Mutex;
    use std::sync::atomic::{AtomicU64, Ordering};

    use nettray_core::rfkill::{RfkillDevice, RfkillType};

    struct TempStateDir(PathBuf);

    impl TempStateDir {
        fn new(tag: &str) -> Self {
            static NEXT: AtomicU64 = AtomicU64::new(0);
            let unique = NEXT.fetch_add(1, Ordering::Relaxed);
            let directory = std::env::temp_dir().join(format!(
                "nettray-airplane-tests-{}-{tag}-{unique}",
                std::process::id()
            ));
            fs::create_dir_all(&directory).expect("create temporary state directory");
            Self(directory)
        }

        fn state_path(&self) -> PathBuf {
            self.0.join("state.json")
        }
    }

    impl Drop for TempStateDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[derive(Debug, Clone, Copy)]
    struct FakeDevice {
        soft: bool,
        hard: bool,
    }

    #[derive(Clone)]
    struct FakeRfkill {
        devices: std::sync::Arc<Mutex<BTreeMap<u32, FakeDevice>>>,
        failing_change: std::sync::Arc<Mutex<Option<(u32, bool)>>>,
    }

    impl FakeRfkill {
        fn new(devices: &[(u32, bool)]) -> Self {
            Self {
                devices: std::sync::Arc::new(Mutex::new(
                    devices
                        .iter()
                        .map(|&(index, soft)| (index, FakeDevice { soft, hard: false }))
                        .collect(),
                )),
                failing_change: std::sync::Arc::new(Mutex::new(None)),
            }
        }

        fn set_soft(&self, index: u32, soft: bool) {
            self.devices
                .lock()
                .unwrap()
                .insert(index, FakeDevice { soft, hard: false });
        }

        fn soft(&self, index: u32) -> bool {
            self.devices
                .lock()
                .unwrap()
                .get(&index)
                .copied()
                .map(|device| device.soft)
                .unwrap_or(false)
        }

        fn set_failing_change(&self, index: u32, blocked: bool) {
            *self.failing_change.lock().unwrap() = Some((index, blocked));
        }

        fn write_corrupt_state(&self, path: &Path) {
            fs::write(path, "{not-json").unwrap();
        }
    }

    impl RfkillOps for FakeRfkill {
        fn list(&self) -> io::Result<Vec<RfkillDevice>> {
            Ok(self
                .devices
                .lock()
                .unwrap()
                .iter()
                .map(|(&index, &device)| RfkillDevice {
                    index,
                    kind: RfkillType::Wlan,
                    soft: device.soft,
                    hard: device.hard,
                })
                .collect())
        }

        fn set_soft_block(&self, index: u32, blocked: bool) -> io::Result<()> {
            let failing = *self.failing_change.lock().unwrap();
            if failing == Some((index, blocked)) {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "fake failure",
                ));
            }

            self.set_soft(index, blocked);
            Ok(())
        }
    }

    fn airplane_with_state(rfkill: &FakeRfkill, state: &TempStateDir) -> AirplaneMode {
        AirplaneMode::with_parts(Box::new(rfkill.clone()), state.state_path())
    }

    fn persisted_radios(path: &Path) -> Vec<PersistedRadio> {
        let content = fs::read_to_string(path).expect("read persisted state");
        let state: PersistedState = serde_json::from_str(&content).expect("parse persisted state");
        state.radios
    }

    #[test]
    fn on_blocks_all_devices_and_persists_each_previous_state() {
        let temporary = TempStateDir::new("on-persists");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");

        assert!(rfkill.soft(0));
        assert!(rfkill.soft(1));
        assert_eq!(
            persisted_radios(&temporary.state_path()),
            vec![
                PersistedRadio {
                    index: 0,
                    was_blocked_before: false,
                },
                PersistedRadio {
                    index: 1,
                    was_blocked_before: true,
                },
            ]
        );
        assert_eq!(
            airplane.status().unwrap(),
            AirplaneModeState::On {
                was_blocked_before: true
            }
        );
    }

    #[test]
    fn off_restores_each_devices_previous_state() {
        let temporary = TempStateDir::new("off-restores");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");
        airplane.off().expect("turn airplane mode off");

        assert!(!rfkill.soft(0));
        assert!(rfkill.soft(1));
        assert_eq!(airplane.status().unwrap(), AirplaneModeState::Off);
    }

    #[test]
    fn off_without_a_nettray_request_leaves_external_blocks_alone() {
        let temporary = TempStateDir::new("external-block");
        let rfkill = FakeRfkill::new(&[(0, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        assert_eq!(airplane.status().unwrap(), AirplaneModeState::Off);
        airplane
            .off()
            .expect("off is a no-op without nettray state");

        assert!(rfkill.soft(0));
    }

    #[test]
    fn toggle_uses_nettray_mode_rather_than_external_rfkill_state() {
        let temporary = TempStateDir::new("toggle-requested");
        let rfkill = FakeRfkill::new(&[(0, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.toggle().expect("turn requested airplane mode on");
        assert_eq!(
            airplane.status().unwrap(),
            AirplaneModeState::On {
                was_blocked_before: true
            }
        );

        airplane.toggle().expect("turn requested airplane mode off");
        assert_eq!(airplane.status().unwrap(), AirplaneModeState::Off);
        assert!(rfkill.soft(0));
    }

    #[test]
    fn repeated_on_does_not_replace_the_original_snapshot() {
        let temporary = TempStateDir::new("on-idempotent");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");
        rfkill.set_soft(0, false);
        airplane.on().expect("repeated on is a no-op");

        assert!(!rfkill.soft(0));
        assert!(rfkill.soft(1));
        assert!(!persisted_radios(&temporary.state_path())[0].was_blocked_before);
    }

    #[test]
    fn on_rolls_back_devices_already_blocked_when_a_change_fails() {
        let temporary = TempStateDir::new("on-rollback");
        let rfkill = FakeRfkill::new(&[(0, false), (1, false)]);
        rfkill.set_failing_change(1, true);
        let airplane = airplane_with_state(&rfkill, &temporary);

        let error = airplane.on().expect_err("second device change fails");
        assert_eq!(error.kind(), io::ErrorKind::PermissionDenied);
        assert!(!rfkill.soft(0));
        assert!(!rfkill.soft(1));
        assert_eq!(airplane.status().unwrap(), AirplaneModeState::Off);
    }

    #[test]
    fn on_requires_at_least_one_wlan_device() {
        let temporary = TempStateDir::new("no-devices");
        let rfkill = FakeRfkill::new(&[]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        let error = airplane.on().expect_err("no WLAN devices are available");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
        assert!(!temporary.state_path().exists());
    }

    #[test]
    fn off_ignores_devices_absent_from_the_persisted_snapshot() {
        let temporary = TempStateDir::new("off-new-device");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");
        rfkill.set_soft(2, true);
        rfkill.set_soft(0, false);

        airplane.off().expect("turn airplane mode off");

        assert!(!rfkill.soft(0));
        assert!(rfkill.soft(1));
        assert!(rfkill.soft(2));
    }

    #[test]
    fn restore_reapplies_airplane_mode_for_persisted_devices() {
        let temporary = TempStateDir::new("restore-on");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");
        rfkill.set_soft(0, false);
        rfkill.set_soft(1, false);

        let restored = airplane_with_state(&rfkill, &temporary);
        restored.restore().expect("restore persisted airplane mode");

        assert!(rfkill.soft(0));
        assert!(rfkill.soft(1));
    }

    #[test]
    fn restore_ignores_devices_absent_from_the_persisted_snapshot() {
        let temporary = TempStateDir::new("restore-new-device");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");
        rfkill.set_soft(0, false);
        rfkill.set_soft(1, false);
        rfkill.set_soft(2, false);

        let restored = airplane_with_state(&rfkill, &temporary);
        restored.restore().expect("restore persisted airplane mode");

        assert!(rfkill.soft(0));
        assert!(rfkill.soft(1));
        assert!(!rfkill.soft(2));
    }

    #[test]
    fn restore_leaves_rfkill_state_alone_when_airplane_is_off() {
        let temporary = TempStateDir::new("restore-off");
        let rfkill = FakeRfkill::new(&[(0, true)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane
            .off()
            .expect("off is a no-op without persisted state");
        airplane.restore().expect("restore disabled airplane mode");

        assert!(rfkill.soft(0));
    }

    #[test]
    fn corrupt_persistence_fails_instead_of_silently_resetting() {
        let temporary = TempStateDir::new("corrupt-state");
        let rfkill = FakeRfkill::new(&[(0, false)]);
        rfkill.write_corrupt_state(&temporary.state_path());
        let airplane = airplane_with_state(&rfkill, &temporary);

        let error = airplane.status().expect_err("corrupt state is an error");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
    }

    #[test]
    fn migrate_converts_legacy_disabled_state_without_touching_rfkill() {
        let temporary = TempStateDir::new("migrate-disabled");
        let rfkill = FakeRfkill::new(&[(0, true)]);
        fs::write(
            temporary.state_path(),
            r#"{"wlan_soft_blocked":false,"was_blocked_before":true}"#,
        )
        .expect("write legacy state");
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane
            .migrate_legacy_state()
            .expect("migrate legacy state");

        assert_eq!(airplane.status().unwrap(), AirplaneModeState::Off);
        assert!(rfkill.soft(0));
    }

    #[test]
    fn migrate_converts_legacy_enabled_state_to_per_device_entries() {
        let temporary = TempStateDir::new("migrate-enabled");
        let rfkill = FakeRfkill::new(&[(0, false), (1, true)]);
        fs::write(
            temporary.state_path(),
            r#"{"wlan_soft_blocked":true,"was_blocked_before":true}"#,
        )
        .expect("write legacy state");
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane
            .migrate_legacy_state()
            .expect("migrate legacy state");

        assert!(!rfkill.soft(0));
        assert!(rfkill.soft(1));
        assert_eq!(
            airplane.status().unwrap(),
            AirplaneModeState::On {
                was_blocked_before: true
            }
        );

        let restored = airplane_with_state(&rfkill, &temporary);
        restored.restore().expect("restore migrated airplane mode");
        assert!(rfkill.soft(0));
        assert!(rfkill.soft(1));
    }

    #[test]
    fn migrate_rejects_unknown_state_shapes() {
        let temporary = TempStateDir::new("migrate-invalid");
        let rfkill = FakeRfkill::new(&[(0, false)]);
        rfkill.write_corrupt_state(&temporary.state_path());
        let airplane = airplane_with_state(&rfkill, &temporary);

        let error = airplane
            .migrate_legacy_state()
            .expect_err("unknown state shape is invalid");
        assert_eq!(error.kind(), io::ErrorKind::InvalidData);
        assert!(!rfkill.soft(0));
    }

    #[test]
    fn atomic_save_does_not_leave_a_temporary_file() {
        let temporary = TempStateDir::new("atomic-save");
        let rfkill = FakeRfkill::new(&[(0, false)]);
        let airplane = airplane_with_state(&rfkill, &temporary);

        airplane.on().expect("turn airplane mode on");

        let files: Vec<_> = fs::read_dir(&temporary.0)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .collect();
        assert_eq!(files, vec!["state.json".to_string()]);
    }
}
