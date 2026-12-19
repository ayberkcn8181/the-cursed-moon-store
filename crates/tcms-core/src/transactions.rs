//! Transaction coordination shared by all windows of the application.

use std::sync::Mutex;

use crate::{Backend, BackendId, Package};

/// Pacman and AUR share a database. Keep the lock for the entire operation,
/// including a batch upgrade, rather than only while starting a child process.
pub static PACKAGE_TRANSACTIONS: Mutex<()> = Mutex::new(());

#[derive(Debug, Default, Clone)]
pub struct PackageListing {
    pub packages: Vec<Package>,
    pub errors: Vec<String>,
}

#[derive(Debug, Default)]
pub struct UpdateReport {
    pub completed: Vec<String>,
    pub errors: Vec<String>,
}

/// Keep the exact backend instances reviewed by the user, including each
/// Flatpak installation. Neither skipped nor empty sources may run later.
#[derive(Default)]
pub struct UpdatePlan {
    approved: Vec<std::sync::Arc<dyn Backend>>,
    pub skipped: Vec<String>,
}

impl UpdatePlan {
    pub async fn prepare(
        sources: Vec<std::sync::Arc<dyn Backend>>,
    ) -> (crate::TransactionPreview, Self) {
        let mut preview = crate::TransactionPreview::default();
        let mut plan = Self::default();
        let mut system_failed = false;
        for id in [BackendId::Pacman, BackendId::Flatpak, BackendId::Aur] {
            for source in sources.iter().filter(|s| s.enabled() && s.id() == id) {
                if id == BackendId::Aur && system_failed {
                    plan.skipped.push(crate::t("preview.aur_blocked"));
                    continue;
                }
                let result = tokio::time::timeout(
                    std::time::Duration::from_secs(90),
                    source.preview(crate::PackageAction::Update, None),
                )
                .await
                .unwrap_or_else(|_| Err(crate::Error::Message("timeout".into())));
                match result {
                    Ok(p) if !p.entries.is_empty() => {
                        plan.approved.push(source.clone());
                        preview.extend(p);
                    }
                    Ok(_) => {}
                    Err(error) => {
                        system_failed |= id == BackendId::Pacman;
                        plan.skipped.push(format!("{}: {error}", source.label()));
                    }
                }
            }
        }
        (preview, plan)
    }

    pub async fn execute(self) -> UpdateReport {
        let sources: Vec<&dyn Backend> = self.approved.iter().map(|s| s.as_ref()).collect();
        let mut report = update_backends(&sources).await;
        report.errors.extend(self.skipped);
        report
    }
}

/// System packages precede AUR builds. A failed system upgrade must not be
/// followed by AUR builds against a potentially inconsistent system.
pub async fn update_backends(backends: &[&dyn Backend]) -> UpdateReport {
    let mut report = UpdateReport::default();
    let mut system_failed = false;
    for id in [BackendId::Pacman, BackendId::Flatpak, BackendId::Aur] {
        for backend in backends.iter().filter(|b| b.id() == id && b.enabled()) {
            if id == BackendId::Aur && system_failed {
                report
                    .errors
                    .push("aur: skipped because the system upgrade failed".into());
                continue;
            }
            crate::process::report_progress(&format!("\n=== {} ===\n", backend.label()));
            match backend.update_all().await {
                Ok(()) => report.completed.push(backend.label()),
                Err(error) => {
                    system_failed |= id == BackendId::Pacman;
                    report.errors.push(format!("{}: {error}", backend.label()));
                }
            }
        }
    }
    report
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{Error, PackageAction, PackageId, Result, SearchQuery, SearchResult};
    use std::sync::{Arc, Mutex};

    struct FakeBackend {
        id: BackendId,
        fail: bool,
        calls: Arc<Mutex<Vec<String>>>,
    }

    #[async_trait::async_trait]
    impl Backend for FakeBackend {
        fn id(&self) -> BackendId {
            self.id
        }
        fn enabled(&self) -> bool {
            true
        }
        fn set_enabled(&mut self, _: bool) {}
        async fn refresh(&self) -> Result<()> {
            Ok(())
        }
        async fn search(&self, _: &SearchQuery) -> Result<SearchResult> {
            Ok(SearchResult {
                packages: vec![],
                truncated: false,
            })
        }
        async fn get_package(&self, _: &PackageId) -> Result<Option<Package>> {
            Ok(None)
        }
        async fn installed(&self) -> Result<Vec<Package>> {
            Ok(vec![])
        }
        async fn updates(&self) -> Result<Vec<Package>> {
            Ok(vec![])
        }
        async fn install(&self, _: &PackageId) -> Result<()> {
            self.calls.lock().unwrap().push("install".into());
            Ok(())
        }
        async fn remove(&self, _: &PackageId) -> Result<()> {
            Ok(())
        }
        async fn update(&self, _: &PackageId) -> Result<()> {
            self.calls.lock().unwrap().push("update".into());
            Ok(())
        }
        async fn preview(
            &self,
            action: PackageAction,
            _: Option<&PackageId>,
        ) -> Result<crate::TransactionPreview> {
            if self.fail {
                return Err(Error::Message("offline".into()));
            }
            Ok(crate::TransactionPreview {
                entries: vec![crate::PreviewEntry {
                    id: PackageId::new(self.id.source(), "sample"),
                    action,
                    old_version: Some("1".into()),
                    new_version: Some("2".into()),
                    download_bytes: None,
                    disk_delta: None,
                }],
                notes: Vec::new(),
            })
        }
        async fn update_all(&self) -> Result<()> {
            self.calls.lock().unwrap().push(self.id.as_str().into());
            if self.fail {
                Err(Error::Message("failed".into()))
            } else {
                Ok(())
            }
        }
    }

    #[tokio::test]
    async fn failed_previews_cannot_run_or_block_independent_installations() {
        let calls = Arc::new(Mutex::new(vec![]));
        let backend = |id, fail| {
            Arc::new(FakeBackend {
                id,
                fail,
                calls: calls.clone(),
            }) as Arc<dyn Backend>
        };
        let (preview, plan) = UpdatePlan::prepare(vec![
            backend(BackendId::Aur, false),
            backend(BackendId::Flatpak, true),
            backend(BackendId::Flatpak, false),
            backend(BackendId::Pacman, true),
        ])
        .await;
        assert_eq!(preview.entries.len(), 1);
        assert_eq!(preview.entries[0].id.source, crate::PackageSource::Flatpak);
        assert!(calls.lock().unwrap().is_empty());
        let report = plan.execute().await;
        assert_eq!(*calls.lock().unwrap(), ["flatpak"]);
        assert_eq!(report.errors.len(), 3);
        assert_eq!(report.completed, ["flatpak"]);
    }

    #[tokio::test]
    async fn aur_outage_keeps_the_reviewed_system_update() {
        let calls = Arc::new(Mutex::new(vec![]));
        let (_, plan) = UpdatePlan::prepare(vec![
            Arc::new(FakeBackend {
                id: BackendId::Pacman,
                fail: false,
                calls: calls.clone(),
            }),
            Arc::new(FakeBackend {
                id: BackendId::Aur,
                fail: true,
                calls: calls.clone(),
            }),
        ])
        .await;
        let report = plan.execute().await;
        assert_eq!(*calls.lock().unwrap(), ["pacman"]);
        assert_eq!(report.errors.len(), 1);
    }

    #[tokio::test]
    async fn both_flatpak_scopes_run_even_if_one_fails() {
        let calls = Arc::new(Mutex::new(vec![]));
        let user = FakeBackend {
            id: BackendId::Flatpak,
            fail: true,
            calls: calls.clone(),
        };
        let system = FakeBackend {
            id: BackendId::Flatpak,
            fail: false,
            calls: calls.clone(),
        };
        let report = update_backends(&[&user, &system]).await;
        assert_eq!(calls.lock().unwrap().len(), 2);
        assert_eq!(report.completed.len(), 1);
        assert_eq!(report.errors.len(), 1);
    }
    #[tokio::test]
    async fn update_does_not_dispatch_to_install() {
        let calls = Arc::new(Mutex::new(vec![]));
        let backend = FakeBackend {
            id: BackendId::Flatpak,
            fail: false,
            calls: calls.clone(),
        };
        backend
            .apply(
                PackageAction::Update,
                &PackageId::new(crate::PackageSource::Flatpak, "org.example.App"),
            )
            .await
            .unwrap();
        assert_eq!(*calls.lock().unwrap(), vec!["update"]);
    }

    #[tokio::test]
    async fn failed_system_upgrade_preserves_errors_and_skips_aur() {
        let calls = Arc::new(Mutex::new(vec![]));
        let pacman = FakeBackend {
            id: BackendId::Pacman,
            fail: true,
            calls: calls.clone(),
        };
        let flatpak = FakeBackend {
            id: BackendId::Flatpak,
            fail: false,
            calls: calls.clone(),
        };
        let aur = FakeBackend {
            id: BackendId::Aur,
            fail: false,
            calls: calls.clone(),
        };
        let report = update_backends(&[&aur, &flatpak, &pacman]).await;
        assert_eq!(*calls.lock().unwrap(), vec!["pacman", "flatpak"]);
        assert_eq!(report.completed, vec!["flatpak".to_string()]);
        assert_eq!(report.errors.len(), 2);
    }

    #[tokio::test]
    async fn upgrades_each_source_once_in_dependency_order() {
        let calls = Arc::new(Mutex::new(vec![]));
        let pacman = FakeBackend {
            id: BackendId::Pacman,
            fail: false,
            calls: calls.clone(),
        };
        let flatpak = FakeBackend {
            id: BackendId::Flatpak,
            fail: false,
            calls: calls.clone(),
        };
        let aur = FakeBackend {
            id: BackendId::Aur,
            fail: false,
            calls: calls.clone(),
        };
        let report = update_backends(&[&aur, &flatpak, &pacman]).await;
        assert_eq!(*calls.lock().unwrap(), vec!["pacman", "flatpak", "aur"]);
        assert!(report.errors.is_empty());
    }
}
