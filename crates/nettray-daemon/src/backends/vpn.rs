// SPDX-License-Identifier: MIT
use std::io;

use async_trait::async_trait;
use nettray_core::types::{VpnKind, VpnState};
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
    /// The kind of every profile this backend serves.
    fn kind(&self) -> VpnKind;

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
/// A profile is identified by its kind and its name: a WireGuard and an
/// OpenVPN profile may share a name, and both are listed. A request that
/// names only the profile is routed when exactly one backend serves that
/// name; an ambiguous name must carry its kind.
pub struct VpnRegistry {
    backends: Vec<Box<dyn VpnBackend>>,
}

impl VpnRegistry {
    pub fn new(backends: Vec<Box<dyn VpnBackend>>) -> Self {
        Self { backends }
    }

    async fn backend_for(
        &self,
        profile: &str,
        kind: Option<VpnKind>,
    ) -> io::Result<&(dyn VpnBackend + '_)> {
        let mut owners = Vec::new();
        for backend in &self.backends {
            if kind.is_some_and(|kind| kind != backend.kind()) {
                continue;
            }
            if backend.profiles().await?.iter().any(|name| name == profile) {
                owners.push(backend.as_ref());
            }
        }

        match owners.as_slice() {
            [] => Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("unknown VPN profile: {profile}"),
            )),
            [backend] => Ok(*backend),
            _ => {
                let kinds = owners
                    .iter()
                    .map(|backend| backend.kind().label())
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("VPN profile {profile} exists as {kinds}; specify its kind"),
                ))
            }
        }
    }

    /// State for every profile of every backend, sorted by name, then kind.
    pub async fn status(&self) -> io::Result<Vec<VpnState>> {
        let mut states = Vec::new();
        for backend in &self.backends {
            states.extend(backend.status().await?);
        }
        states.sort_by(|left, right| {
            (left.profile(), left.kind()).cmp(&(right.profile(), right.kind()))
        });
        Ok(states)
    }

    pub async fn up(
        &self,
        profile: &str,
        kind: Option<VpnKind>,
        credentials: Option<&VpnCredentials>,
    ) -> io::Result<VpnState> {
        self.backend_for(profile, kind)
            .await?
            .up(profile, credentials)
            .await
    }

    pub async fn down(&self, profile: &str, kind: Option<VpnKind>) -> io::Result<VpnState> {
        self.backend_for(profile, kind).await?.down(profile).await
    }

    pub async fn spawn_state_monitor(&self, events: mpsc::UnboundedSender<()>) -> io::Result<()> {
        for backend in &self.backends {
            backend.spawn_state_monitor(events.clone()).await?;
        }
        Ok(())
    }

    pub async fn adopt_orphans(&self) -> io::Result<()> {
        for backend in &self.backends {
            backend.adopt_orphans().await?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FakeBackend {
        kind: VpnKind,
        profiles: Vec<String>,
    }

    fn backend(kind: VpnKind, profiles: &[&str]) -> Box<dyn VpnBackend> {
        Box::new(FakeBackend {
            kind,
            profiles: profiles.iter().map(|name| name.to_string()).collect(),
        })
    }

    #[async_trait]
    impl VpnBackend for FakeBackend {
        fn kind(&self) -> VpnKind {
            self.kind
        }

        async fn profiles(&self) -> io::Result<Vec<String>> {
            Ok(self.profiles.clone())
        }

        async fn status(&self) -> io::Result<Vec<VpnState>> {
            Ok(self
                .profiles
                .iter()
                .map(|profile| down_state(profile, self.kind))
                .collect())
        }

        async fn up(
            &self,
            profile: &str,
            _credentials: Option<&VpnCredentials>,
        ) -> io::Result<VpnState> {
            Ok(VpnState::Up {
                profile: profile.to_string(),
                kind: self.kind,
            })
        }

        async fn down(&self, profile: &str) -> io::Result<VpnState> {
            Ok(down_state(profile, self.kind))
        }

        async fn spawn_state_monitor(&self, _events: mpsc::UnboundedSender<()>) -> io::Result<()> {
            Ok(())
        }
    }

    fn up_state(profile: &str, kind: VpnKind) -> VpnState {
        VpnState::Up {
            profile: profile.to_string(),
            kind,
        }
    }

    fn down_state(profile: &str, kind: VpnKind) -> VpnState {
        VpnState::Down {
            profile: profile.to_string(),
            kind,
        }
    }

    #[tokio::test]
    async fn registry_routes_profiles_to_the_owning_backend() {
        let registry = VpnRegistry::new(vec![
            backend(VpnKind::OpenVPN, &["office"]),
            backend(VpnKind::WireGuard, &["corp"]),
        ]);

        assert_eq!(
            registry.up("office", None, None).await.expect("routed up"),
            up_state("office", VpnKind::OpenVPN)
        );
        assert_eq!(
            registry.down("corp", None).await.expect("routed down"),
            down_state("corp", VpnKind::WireGuard)
        );
        let error = registry
            .up("unknown", None, None)
            .await
            .expect_err("unknown profile");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }

    #[tokio::test]
    async fn a_shared_name_is_listed_once_per_kind() {
        let registry = VpnRegistry::new(vec![
            backend(VpnKind::OpenVPN, &["office", "home"]),
            backend(VpnKind::WireGuard, &["office"]),
        ]);

        assert_eq!(
            registry.status().await.expect("status"),
            vec![
                down_state("home", VpnKind::OpenVPN),
                down_state("office", VpnKind::WireGuard),
                down_state("office", VpnKind::OpenVPN),
            ],
            "sorted by name, then kind; neither office hides the other"
        );
    }

    #[tokio::test]
    async fn a_shared_name_needs_its_kind() {
        let registry = VpnRegistry::new(vec![
            backend(VpnKind::OpenVPN, &["office"]),
            backend(VpnKind::WireGuard, &["office"]),
        ]);

        let error = registry
            .up("office", None, None)
            .await
            .expect_err("ambiguous without a kind");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);

        assert_eq!(
            registry
                .up("office", Some(VpnKind::WireGuard), None)
                .await
                .expect("wireguard office"),
            up_state("office", VpnKind::WireGuard)
        );
        assert_eq!(
            registry
                .down("office", Some(VpnKind::OpenVPN))
                .await
                .expect("openvpn office"),
            down_state("office", VpnKind::OpenVPN)
        );
    }

    #[tokio::test]
    async fn a_kind_that_does_not_serve_the_profile_is_unknown() {
        let registry = VpnRegistry::new(vec![backend(VpnKind::OpenVPN, &["office"])]);

        let error = registry
            .up("office", Some(VpnKind::WireGuard), None)
            .await
            .expect_err("no WireGuard office");
        assert_eq!(error.kind(), io::ErrorKind::NotFound);
    }
}
