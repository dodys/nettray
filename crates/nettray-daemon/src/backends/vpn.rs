// SPDX-License-Identifier: MIT
use std::io;

use async_trait::async_trait;
use nettray_core::types::VpnState;
use tokio::sync::mpsc;

/// Username/password credentials for a VPN profile.
///
/// They live only in memory for the lifetime of the connection attempt and
/// are never logged or persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VpnCredentials {
    pub username: String,
    pub password: String,
}

/// VPN operations for one backend kind (WireGuard, OpenVPN, ...).
#[async_trait]
pub trait VpnBackend: Send + Sync {
    /// Profile names served by this backend.
    async fn profiles(&self) -> io::Result<Vec<String>>;

    /// State for every profile this backend serves.
    async fn status(&self) -> io::Result<Vec<VpnState>>;

    /// Brings a profile up. `credentials` are optional auth data for
    /// backends that need them (OpenVPN); WireGuard ignores them.
    async fn up(&self, profile: &str, credentials: Option<&VpnCredentials>)
    -> io::Result<VpnState>;

    async fn down(&self, profile: &str) -> io::Result<VpnState>;

    /// Notifies `events` whenever this backend's state changes on its own
    /// (e.g. an OpenVPN process reaching CONNECTED).
    async fn spawn_state_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()>;

    /// Re-attaches to tunnels still running from a previous daemon lifetime
    /// (a daemon restart does not kill them). Default: nothing to adopt.
    async fn adopt_orphans(&self) -> io::Result<()> {
        Ok(())
    }
}

/// Routes VPN profiles to the backend that owns them.
///
/// Backends are keyed by their own config directory, so the same profile
/// name cannot collide across kinds; `status` merges everything, preferring
/// an `Up` entry if two backends ever report the same profile.
pub struct VpnRegistry {
    backends: Vec<Box<dyn VpnBackend>>,
}

impl VpnRegistry {
    pub fn new(backends: Vec<Box<dyn VpnBackend>>) -> Self {
        Self { backends }
    }

    async fn backend_for(&self, profile: &str) -> io::Result<Option<&(dyn VpnBackend + '_)>> {
        for backend in &self.backends {
            if backend.profiles().await?.iter().any(|name| name == profile) {
                return Ok(Some(backend.as_ref()));
            }
        }
        Ok(None)
    }
}

#[async_trait]
impl VpnBackend for VpnRegistry {
    async fn profiles(&self) -> io::Result<Vec<String>> {
        let mut profiles = Vec::new();
        for backend in &self.backends {
            profiles.extend(backend.profiles().await?);
        }
        profiles.sort();
        profiles.dedup();
        Ok(profiles)
    }

    async fn status(&self) -> io::Result<Vec<VpnState>> {
        let mut by_profile: std::collections::HashMap<String, VpnState> =
            std::collections::HashMap::new();
        for backend in &self.backends {
            for state in backend.status().await? {
                let profile = match &state {
                    VpnState::Up { profile, .. } | VpnState::Down { profile } => profile.clone(),
                };
                by_profile
                    .entry(profile)
                    .and_modify(|existing| {
                        // Prefer an Up report over a Down one.
                        if matches!(state, VpnState::Up { .. })
                            && matches!(*existing, VpnState::Down { .. })
                        {
                            *existing = state.clone();
                        }
                    })
                    .or_insert(state);
            }
        }

        let mut states: Vec<VpnState> = by_profile.into_values().collect();
        states.sort_by_key(|state| match state {
            VpnState::Up { profile, .. } | VpnState::Down { profile } => profile.clone(),
        });
        Ok(states)
    }

    async fn up(
        &self,
        profile: &str,
        credentials: Option<&VpnCredentials>,
    ) -> io::Result<VpnState> {
        match self.backend_for(profile).await? {
            Some(backend) => backend.up(profile, credentials).await,
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown VPN profile: {profile}"),
            )),
        }
    }

    async fn down(&self, profile: &str) -> io::Result<VpnState> {
        match self.backend_for(profile).await? {
            Some(backend) => backend.down(profile).await,
            None => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown VPN profile: {profile}"),
            )),
        }
    }

    async fn spawn_state_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        for backend in &self.backends {
            backend.spawn_state_monitor(events.clone()).await?;
        }
        Ok(())
    }

    async fn adopt_orphans(&self) -> io::Result<()> {
        for backend in &self.backends {
            backend.adopt_orphans().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use nettray_core::types::VpnKind;

    struct FakeBackend {
        profiles: Vec<String>,
        up_result: Option<VpnState>,
    }

    #[async_trait]
    impl VpnBackend for FakeBackend {
        async fn profiles(&self) -> io::Result<Vec<String>> {
            Ok(self.profiles.clone())
        }

        async fn status(&self) -> io::Result<Vec<VpnState>> {
            Ok(self
                .profiles
                .iter()
                .map(|profile| {
                    if self
                        .up_result
                        .as_ref()
                        .is_some_and(|state| matches!(state, VpnState::Up { .. }))
                    {
                        VpnState::Up {
                            profile: profile.clone(),
                            kind: VpnKind::WireGuard,
                        }
                    } else {
                        VpnState::Down {
                            profile: profile.clone(),
                        }
                    }
                })
                .collect())
        }

        async fn up(
            &self,
            _profile: &str,
            _credentials: Option<&VpnCredentials>,
        ) -> io::Result<VpnState> {
            self.up_result
                .clone()
                .ok_or_else(|| io::Error::other("not configured"))
        }

        async fn down(&self, _profile: &str) -> io::Result<VpnState> {
            Ok(VpnState::Down {
                profile: _profile.to_string(),
            })
        }

        async fn spawn_state_monitor(&self, _events: mpsc::UnboundedSender<()>) -> io::Result<()> {
            Ok(())
        }
    }

    fn up_state(profile: &str) -> VpnState {
        VpnState::Up {
            profile: profile.to_string(),
            kind: VpnKind::WireGuard,
        }
    }

    fn down_state(profile: &str) -> VpnState {
        VpnState::Down {
            profile: profile.to_string(),
        }
    }

    #[tokio::test]
    async fn registry_routes_profiles_to_the_owning_backend() {
        let registry = VpnRegistry::new(vec![
            Box::new(FakeBackend {
                profiles: vec!["office".to_string()],
                up_result: Some(up_state("office")),
            }),
            Box::new(FakeBackend {
                profiles: vec!["corp".to_string()],
                up_result: Some(up_state("corp")),
            }),
        ]);

        assert_eq!(
            registry.up("office", None).await.expect("routed up"),
            up_state("office")
        );
        let error = registry
            .up("unknown", None)
            .await
            .expect_err("unknown profile");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn registry_merges_status_and_prefers_up() {
        let registry = VpnRegistry::new(vec![
            Box::new(FakeBackend {
                profiles: vec!["shared".to_string()],
                up_result: Some(up_state("shared")),
            }),
            Box::new(FakeBackend {
                profiles: vec!["other".to_string()],
                up_result: Some(down_state("other")),
            }),
        ]);

        let states = registry.status().await.expect("merged status");
        assert_eq!(
            states,
            vec![down_state("other"), up_state("shared")],
            "sorted by profile name, Up preferred on duplicates"
        );
    }

    #[tokio::test]
    async fn down_routes_to_the_owning_backend() {
        let registry = VpnRegistry::new(vec![Box::new(FakeBackend {
            profiles: vec!["office".to_string()],
            up_result: None,
        })]);

        assert_eq!(
            registry.down("office").await.expect("routed down"),
            down_state("office")
        );
    }
}
