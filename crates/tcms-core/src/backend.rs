use async_trait::async_trait;
use serde::{Deserialize, Serialize};

use crate::error::Result;
use crate::package::{Package, PackageId, PackageSource};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum BackendId {
    Pacman,
    Flatpak,
    Aur,
}

impl BackendId {
    pub fn source(self) -> PackageSource {
        match self {
            Self::Pacman => PackageSource::Pacman,
            Self::Flatpak => PackageSource::Flatpak,
            Self::Aur => PackageSource::Aur,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Pacman => "pacman",
            Self::Flatpak => "flatpak",
            Self::Aur => "aur",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct SearchQuery {
    pub text: String,
    pub category: Option<String>,
    pub installed_only: bool,
    pub updates_only: bool,
}

#[derive(Debug, Clone)]
pub struct SearchResult {
    pub packages: Vec<Package>,
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PackageAction {
    Install,
    Remove,
    Update,
}

/// Common interface implemented by pacman, Flatpak, and AUR backends.
#[async_trait]
pub trait Backend: Send + Sync {
    fn id(&self) -> BackendId;
    fn label(&self) -> String {
        self.id().as_str().into()
    }
    fn enabled(&self) -> bool;
    fn set_enabled(&mut self, enabled: bool);

    async fn refresh(&self) -> Result<()>;
    async fn search(&self, query: &SearchQuery) -> Result<SearchResult>;
    async fn get_package(&self, id: &PackageId) -> Result<Option<Package>>;
    async fn installed(&self) -> Result<Vec<Package>>;
    async fn updates(&self) -> Result<Vec<Package>>;
    async fn install(&self, id: &PackageId) -> Result<()>;
    async fn remove(&self, id: &PackageId) -> Result<()>;
    async fn update(&self, id: &PackageId) -> Result<()>;
    /// Upgrade this source in one transaction (including dependencies/runtimes).
    async fn update_all(&self) -> Result<()>;

    async fn preview(
        &self,
        _action: PackageAction,
        _id: Option<&PackageId>,
    ) -> Result<crate::TransactionPreview> {
        Err(crate::Error::Message("Preview not supported".into()))
    }
    async fn apply(&self, action: PackageAction, id: &PackageId) -> Result<()> {
        match action {
            PackageAction::Install => self.install(id).await,
            PackageAction::Update => self.update(id).await,
            PackageAction::Remove => self.remove(id).await,
        }
    }
}

/// Detect tools in the host session, never in an AppImage's library directory.
/// A binary called pacman alone (for example the game) is not an Arch installation.
#[derive(Debug, Clone, Copy)]
pub struct HostSources {
    pub pacman: bool,
    pub flatpak: bool,
}

impl HostSources {
    pub fn detect() -> Self {
        use std::os::unix::fs::PermissionsExt;
        let path = std::env::var_os("PATH").unwrap_or_default();
        let available = |tool: &str| {
            std::env::split_paths(&path).any(|dir| {
                dir.is_absolute()
                    && dir
                        .join(tool)
                        .metadata()
                        .is_ok_and(|m| m.is_file() && m.permissions().mode() & 0o111 != 0)
            })
        };
        Self::probe(
            available,
            std::path::Path::new("/etc/pacman.conf").is_file(),
        )
    }

    fn probe(available: impl Fn(&str) -> bool, pacman_config: bool) -> Self {
        Self {
            pacman: pacman_config && available("pacman"),
            flatpak: available("flatpak"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn flatpak_only_host_never_enables_arch_tools_by_name_alone() {
        let host = HostSources::probe(|_| true, false);
        assert!(host.flatpak && !host.pacman);
        let host = HostSources::probe(|name| name == "pacman", true);
        assert!(host.pacman && !host.flatpak);
        let host = HostSources::probe(|_| false, true);
        assert!(!host.pacman && !host.flatpak);
    }
}
