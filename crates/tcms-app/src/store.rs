use std::rc::Rc;
use std::sync::{mpsc, Arc};
use std::time::Duration;

use gtk4::prelude::*;
use tcms_aur::AurBackend;
use tcms_core::offline::Catalog;
use tcms_core::transactions::{PackageListing, UpdatePlan, UpdateReport, PACKAGE_TRANSACTIONS};
use tcms_core::{
    fetch_flathub_collection, packages_match, search_text_for, AppConfig, Backend, FeaturedSection,
    InstallState, Package, PackageAction, PackageId, PackageKind, PackageSource, SearchQuery,
};
use tcms_flatpak::FlatpakBackend;
use tcms_pacman::PacmanBackend;

pub enum ReviewedAction {
    Single,
    Batch(UpdatePlan),
}

#[derive(Clone, Copy)]
pub enum ListKind {
    Explore,
    Saved,
    Installed,
}

#[derive(Clone)]
pub struct StoreService {
    pub history: Arc<tcms_core::history::TransactionQueue>,
    startup_error: Arc<std::sync::Mutex<Option<String>>>,
    download_active: Arc<std::sync::atomic::AtomicBool>,
    downloaded: Arc<std::sync::Mutex<Option<String>>>,
    pub host: tcms_core::backend::HostSources,
    inner: Arc<std::sync::Mutex<StoreInner>>,
    search_cancel: Arc<std::sync::Mutex<tcms_core::cancel::Cancellation>>,
    updates_cache: Arc<tcms_core::cache::SnapshotCache<PackageListing>>,
    runtime: Arc<tokio::runtime::Runtime>,
    installed_cache: Arc<tcms_core::cache::SnapshotCache<Arc<PackageListing>>>,
}

struct StoreInner {
    config: AppConfig,
    pacman: PacmanBackend,
    flatpak: FlatpakBackend,
    aur: AurBackend,
}

impl StoreService {
    fn management_read<T: Send + 'static>(
        &self,
        task: impl FnOnce(Self) -> tcms_core::Result<T> + Send + 'static,
        done: impl FnOnce(tcms_core::Result<T>) + 'static,
    ) {
        let (tx, rx) = mpsc::channel();
        let store = self.clone();
        if !spawn_named("tcms-management-read", move || {
            let _ = tx.send(task(store));
        }) {
            done(Err(tcms_core::Error::Message(
                "Could not start management worker".into(),
            )));
            return;
        }
        poll_local(
            rx,
            Err(tcms_core::Error::Message(
                "Management worker stopped".into(),
            )),
            done,
        );
    }
    pub fn permissions_async(
        &self,
        id: PackageId,
        done: impl FnOnce(tcms_core::Result<tcms_flatpak::permissions::Snapshot>) + 'static,
    ) {
        self.management_read(
            move |store| {
                let (_, flatpak, _) = store.backends();
                store.runtime.block_on(flatpak.permissions(&id))
            },
            done,
        );
    }
    pub fn cleanup_preview_async(
        &self,
        kind: crate::management::CleanupKind,
        done: impl FnOnce(tcms_core::Result<crate::management::Operation>) + 'static,
    ) {
        self.management_read(
            move |store| {
                use crate::management::{CleanupKind, Operation};
                let (pacman, flatpak, _) = store.backends();
                store.runtime.block_on(async {
                    match kind {
                        CleanupKind::Orphans => Ok(Operation::Orphans(pacman.orphans().await?)),
                        CleanupKind::Cache => Ok(Operation::Cache(pacman.cache_plan().await?)),
                        CleanupKind::Flatpak(scope) => Ok(Operation::Flatpak(
                            scope.clone(),
                            flatpak.unused(scope).await?,
                        )),
                    }
                })
            },
            done,
        );
    }
    pub fn management_apply_async(
        &self,
        title: String,
        operation: crate::management::Operation,
        on_progress: impl Fn(String) + 'static,
        done: impl FnOnce(tcms_core::Result<()>) + 'static,
    ) {
        let store = self.clone();
        let job = self.history.enqueue(title);
        let (tx, rx) = mpsc::channel();
        let (progress, progress_rx) = mpsc::sync_channel(64);
        poll_progress(progress_rx, on_progress);
        if !spawn_named("tcms-management", move || {
            let Some(running) = store.history.acquire(job) else {
                let _ = tx.send(Err(tcms_core::Error::Cancelled));
                return;
            };
            let _transaction = PACKAGE_TRANSACTIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (pacman, flatpak, _) = store.backends();
            let result = store
                .runtime
                .block_on(tcms_core::process::with_progress_log(
                    progress,
                    running.log.clone(),
                    async {
                        use crate::management::Operation;
                        match operation {
                            Operation::Permissions(change) => {
                                flatpak.change_permissions(&change).await
                            }
                            Operation::Orphans(items) => pacman.remove_orphans(&items).await,
                            Operation::Cache(plan) => pacman.clean_cache(&plan).await,
                            Operation::Flatpak(scope, refs) => {
                                flatpak.remove_unused(scope, &refs).await
                            }
                        }
                    },
                ));
            store.history.finish(
                job,
                result.as_ref().err().map(ToString::to_string).as_deref(),
            );
            store.installed_cache.invalidate();
            store.updates_cache.invalidate();
            let _ = tx.send(result);
        }) {
            self.history
                .finish(job, Some("Could not start management worker"));
            done(Err(tcms_core::Error::Message(
                "Could not start management worker".into(),
            )));
            return;
        }
        poll_local(
            rx,
            Err(tcms_core::Error::Message(
                "Management worker stopped".into(),
            )),
            done,
        );
    }

    pub fn new() -> Self {
        match AppConfig::load() {
            Ok(config) => Self::from_config(config),
            Err(e) => {
                let store = Self::from_config(AppConfig::default());
                *store.startup_error.lock().unwrap() = Some(e.to_string());
                store
            }
        }
    }

    pub(crate) fn from_config(config: AppConfig) -> Self {
        let host = tcms_core::backend::HostSources::detect();
        let pacman = PacmanBackend::new(
            host.pacman && config.enable_pacman,
            config.advanced.pacman_conf.clone(),
            config.advanced.pacman_extra_args.clone(),
        );
        let flatpak = FlatpakBackend::new(
            host.flatpak && config.enable_flatpak,
            config.advanced.flatpak_installation.clone(),
            &config.advanced.flatpak_remotes,
        );
        let aur = AurBackend::new(
            host.pacman && config.enable_aur,
            config.advanced.aur_rpc_url.clone(),
            config.advanced.aur_helper.clone(),
            config.advanced.aur_extra_args.clone(),
        );
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .thread_name("tcms-worker")
            .build()
            .expect("tokio runtime");
        Self {
            host,
            history: tcms_core::history::TransactionQueue::application(),
            startup_error: Arc::new(std::sync::Mutex::new(None)),
            download_active: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            downloaded: Arc::new(std::sync::Mutex::new(None)),
            search_cancel: Arc::new(std::sync::Mutex::new(Default::default())),
            updates_cache: Arc::new(tcms_core::cache::SnapshotCache::new(Duration::from_secs(
                30,
            ))),
            inner: Arc::new(std::sync::Mutex::new(StoreInner {
                config,
                pacman,
                flatpak,
                aur,
            })),
            runtime: Arc::new(runtime),
            installed_cache: Arc::new(tcms_core::cache::SnapshotCache::new(Duration::from_secs(
                30,
            ))),
        }
    }

    pub fn runtime(&self) -> Arc<tokio::runtime::Runtime> {
        self.runtime.clone()
    }

    pub fn diagnostics_async(&self, done: impl FnOnce(String) + 'static) {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        if !spawn_named("tcms-diagnostics", move || {
            let config = store.active_config();
            let mut report = store.runtime.block_on(tcms_core::diagnostics::collect(
                env!("CARGO_PKG_VERSION"),
                &config,
            ));
            for record in store
                .history
                .snapshot()
                .into_iter()
                .filter(|r| r.status == tcms_core::history::Status::Failed)
                .take(3)
            {
                report.push_str(&format!("\n{}\n{}\n", record.title, record.output));
            }
            let _ = tx.send(tcms_core::diagnostics::redact_local(&report));
        }) {
            done(tcms_core::t("diagnostics.failed"));
            return;
        }
        poll_local(rx, tcms_core::t("diagnostics.failed"), done);
    }

    fn with_inner<R>(&self, f: impl FnOnce(&StoreInner) -> R) -> R {
        let guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&guard)
    }

    fn with_inner_mut<R>(&self, f: impl FnOnce(&mut StoreInner) -> R) -> R {
        let mut guard = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        f(&mut guard)
    }

    fn backends(&self) -> (PacmanBackend, FlatpakBackend, AurBackend) {
        self.with_inner(|inner| {
            (
                inner.pacman.clone(),
                inner.flatpak.clone(),
                inner.aur.clone(),
            )
        })
    }

    pub fn config(&self) -> AppConfig {
        self.with_inner(|inner| inner.config.clone())
    }

    /// The user's preferences survive temporarily missing host tools.
    pub fn active_config(&self) -> AppConfig {
        self.with_inner(|inner| {
            let mut config = inner.config.clone();
            config.enable_pacman = inner.pacman.enabled();
            config.enable_flatpak = inner.flatpak.enabled();
            config.enable_aur = inner.aur.enabled();
            config
        })
    }

    pub fn startup_error(&self) -> Option<String> {
        self.startup_error
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }
    pub fn save_config(&self, config: AppConfig) -> tcms_core::Result<()> {
        if self.history.active() {
            return Err(tcms_core::Error::Config(tcms_core::t(
                "settings.wait_transaction",
            )));
        }
        let config = config.resolved()?;
        if self.startup_error().is_some() {
            let path = AppConfig::config_path()?;
            if path.exists() {
                let backup = path.with_file_name(format!(
                    "config.invalid-{}.toml",
                    std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .unwrap_or_default()
                        .as_nanos()
                ));
                tcms_core::atomic_file::write(&backup, &std::fs::read(&path)?)?;
            }
        }

        self.with_inner_mut(|inner| {
            config.save()?;
            *self.startup_error.lock().unwrap_or_else(|e| e.into_inner()) = None;
            inner
                .pacman
                .set_enabled(self.host.pacman && config.enable_pacman);
            inner
                .pacman
                .set_pacman_conf(config.advanced.pacman_conf.clone());
            inner
                .pacman
                .set_extra_args(config.advanced.pacman_extra_args.clone());
            inner
                .flatpak
                .set_enabled(self.host.flatpak && config.enable_flatpak);
            inner
                .flatpak
                .set_installation(config.advanced.flatpak_installation.clone());
            inner
                .flatpak
                .set_remotes_from_text(&config.advanced.flatpak_remotes);
            inner.aur.set_enabled(self.host.pacman && config.enable_aur);
            inner.aur.set_rpc_url(config.advanced.aur_rpc_url.clone());
            inner.aur.set_helper(config.advanced.aur_helper.clone());
            inner
                .aur
                .set_extra_args(config.advanced.aur_extra_args.clone());
            inner.config = config;
            self.installed_cache.invalidate();
            self.updates_cache.invalidate();
            Ok(())
        })
    }

    fn filter_catalog(&self, mut packages: Vec<Package>) -> Vec<Package> {
        let config = self.config();
        packages.retain(|p| config.allows_package(p));
        packages
    }

    pub fn cancel_search(&self) {
        self.search_cancel
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .cancel();
    }
    fn explore(
        &self,
        text: &str,
        saved: bool,
        cancel: &tcms_core::cancel::Cancellation,
    ) -> PackageListing {
        let mut listing = self.search(text, saved, cancel);
        if cancel.is_cancelled() {
            return PackageListing::default();
        }
        listing.packages = self.filter_catalog(listing.packages);
        listing
            .errors
            .extend(self.annotate_install_states(&mut listing.packages));
        let priority = self.config().advanced.clone();
        listing
            .packages
            .sort_by_key(|p| (priority.priority_rank(p.id.source), p.name.to_lowercase()));
        listing
    }

    /// Rich package details for the detail page, plus alternate sources.
    pub fn package_details(&self, pkg: &Package) -> (Package, Vec<Package>) {
        let mut detailed = self.enrich_one(pkg);
        let mut alts = self.resolve_install_candidates_light(pkg);
        alts.retain(|p| p.id != detailed.id);
        alts = alts.iter().map(|alt| self.enrich_one(alt)).collect();
        self.annotate_install_states(std::slice::from_mut(&mut detailed));
        self.annotate_install_states(&mut alts);
        (detailed, alts)
    }

    fn enrich_one(&self, pkg: &Package) -> Package {
        let (pacman, flatpak, aur) = self.backends();
        let id = pkg.id.clone();
        let mut detailed = self
            .runtime
            .block_on(async {
                match id.source {
                    PackageSource::Pacman if pacman.enabled() => {
                        pacman.get_package(&id).await.ok().flatten()
                    }
                    PackageSource::Flatpak if flatpak.enabled() => {
                        flatpak.get_package(&id).await.ok().flatten()
                    }
                    PackageSource::Aur if aur.enabled() => {
                        aur.get_package(&id).await.ok().flatten()
                    }
                    _ => None,
                }
            })
            .unwrap_or_else(|| pkg.clone());

        detailed.foreign_status = pkg.foreign_status;
        detailed.explicitly_installed = detailed.explicitly_installed.or(pkg.explicitly_installed);
        // Keep the list entry's nicer display name / icon when backends return stubs.
        if !pkg.name.is_empty()
            && pkg.name != detailed.id.id
            && (detailed.name.is_empty()
                || detailed.name == detailed.id.id
                || pkg.name.chars().any(|c| c.is_uppercase()))
        {
            detailed.name = pkg.name.clone();
        }
        if let Some(icon) = pkg.icon_name.as_ref() {
            let generic = matches!(
                detailed.icon_name.as_deref(),
                None | Some("package-x-generic") | Some("application-x-executable")
            );
            if generic {
                detailed.icon_name = Some(icon.clone());
            }
        }
        if detailed.icon_url.is_none() {
            detailed.icon_url = pkg.icon_url.clone();
        }
        if detailed.summary.is_empty() {
            detailed.summary = pkg.summary.clone();
        }
        if detailed.description.is_empty() {
            detailed.description = pkg.description.clone();
        }
        // Prefer richer metadata from either side.
        if detailed.publisher.is_none() {
            detailed.publisher = pkg.publisher.clone();
        }
        if detailed.developer.is_none() {
            detailed.developer = pkg.developer.clone();
        }
        if detailed.license.is_none() {
            detailed.license = pkg.license.clone();
        }
        if detailed.homepage.is_none() {
            detailed.homepage = pkg.homepage.clone();
        }
        if detailed.bug_url.is_none() {
            detailed.bug_url = pkg.bug_url.clone();
        }
        if detailed.donate_url.is_none() {
            detailed.donate_url = pkg.donate_url.clone();
        }
        if detailed.size_bytes.is_none() {
            detailed.size_bytes = pkg.size_bytes;
        }
        if detailed.is_proprietary.is_none() {
            detailed.is_proprietary = pkg.is_proprietary;
        }
        if matches!(pkg.state, InstallState::Installed | InstallState::Updatable) {
            detailed.state = pkg.state;
            if detailed.available_version.is_none() {
                detailed.available_version = pkg.available_version.clone();
            }
        }
        detailed.apply_license_heuristics();
        detailed
    }

    pub fn package_details_async<F>(&self, pkg: Package, on_done: F)
    where
        F: FnOnce(Package, Vec<Package>) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        let pkg_fallback = pkg.clone();
        if !spawn_named("tcms-details", move || {
            let (detailed, alts) = store.package_details(&pkg);
            let _ = tx.send((detailed, alts));
        }) {
            on_done(pkg_fallback, Vec::new());
            return;
        }
        poll_local(rx, (pkg_fallback, Vec::new()), move |(detailed, alts)| {
            on_done(detailed, alts)
        });
    }

    /// Fast cross-source lookup used for install priority (no Flathub enrich / permissions).
    pub fn resolve_install_candidates_light(&self, pkg: &Package) -> Vec<Package> {
        let (pacman, flatpak, aur) = self.backends();
        let priority = self.config().advanced.clone();

        self.runtime.block_on(async {
            let search = SearchQuery {
                text: search_text_for(pkg),
                ..Default::default()
            };

            let pacman_f = async {
                if pacman.enabled() {
                    pacman.search(&search).await.ok().map(|r| r.packages)
                } else {
                    None
                }
            };
            let flatpak_f = async {
                if flatpak.enabled() {
                    flatpak.search(&search).await.ok().map(|r| r.packages)
                } else {
                    None
                }
            };
            let aur_f = async {
                if aur.enabled() {
                    aur.search(&search).await.ok().map(|r| r.packages)
                } else {
                    None
                }
            };
            let (p, f, a) = tokio::join!(pacman_f, flatpak_f, aur_f);

            let mut candidates = Vec::new();
            // Always keep the clicked package as a candidate.
            candidates.push(pkg.clone());

            for list in [p, f, a] {
                let Some(list) = list else { continue };
                for candidate in list {
                    if (packages_match(pkg, &candidate)
                        || (pkg.id.source == PackageSource::Flatpak
                            && candidate.id.source == PackageSource::Flatpak
                            && pkg.id.id == candidate.id.id))
                        && !candidates.iter().any(|c| c.id == candidate.id)
                    {
                        candidates.push(candidate);
                    }
                }
            }

            candidates.sort_by(|a, b| {
                priority
                    .priority_rank(a.id.source)
                    .cmp(&priority.priority_rank(b.id.source))
                    .then_with(|| a.name.to_lowercase().cmp(&b.name.to_lowercase()))
            });
            candidates
        })
    }

    pub fn install_candidates_async<F>(&self, pkg: Package, on_done: F)
    where
        F: FnOnce(Vec<Package>) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        let pkg_fallback = pkg.clone();
        if !spawn_named("tcms-install-resolve", move || {
            let _ = tx.send(store.resolve_install_candidates_light(&pkg));
        }) {
            on_done(vec![pkg_fallback]);
            return;
        }
        poll_local(rx, vec![pkg_fallback], on_done);
    }

    pub fn installed(&self) -> PackageListing {
        // Installed is the full inventory of enabled sources. Explore filters
        // must never hide installed libraries, drivers or command-line tools.
        self.collect_installed().as_ref().clone()
    }

    pub fn updates(&self) -> PackageListing {
        // Updates should list everything pacman/Flatpak/AUR report — do not hide
        // system/codec/driver packages behind Explore visibility toggles.
        self.updates_cache
            .get_or_load(|| self.collect_updates(), |l| l.errors.is_empty())
    }

    /// Use recent collections immediately. A manual reload bypasses freshness.
    fn featured(&self, refresh: bool) -> (Vec<FeaturedSection>, bool) {
        let (config, flatpak) =
            self.with_inner(|inner| (inner.config.clone(), inner.flatpak.clone()));
        let mut sections = Vec::new();
        let mut stale = false;
        if flatpak.enabled() {
            let mut cache = Catalog::open(&config);
            let keys = [
                ("trending", "featured.trending"),
                ("popular", "featured.popular"),
                ("recently-updated", "featured.updated"),
            ];
            let saved = keys.map(|(key, _)| cache.as_ref().and_then(|db| db.collection(key)));
            let load = |i: usize| {
                let key = keys[i].0;
                let needed = refresh || saved[i].as_ref().is_none_or(|c| !c.fresh);
                async move {
                    if needed {
                        Some(fetch_flathub_collection(key, 6).await)
                    } else {
                        None
                    }
                }
            };
            let (one, two, three) = self
                .runtime
                .block_on(async { tokio::join!(load(0), load(1), load(2)) });
            for (((key, title), saved), result) in
                keys.into_iter().zip(saved).zip([one, two, three])
            {
                let attempted = result.is_some();
                let mut packages = match result {
                    Some(Ok(items)) => items,
                    Some(Err(e)) => {
                        tracing::warn!(section=key, error=%e, "featured section unavailable");
                        Vec::new()
                    }
                    None => Vec::new(),
                };
                packages.retain(|p| p.kind() == PackageKind::App);
                if packages.is_empty() {
                    let Some(collection) = saved else { continue };
                    stale |= attempted;
                    packages = collection.packages;
                } else {
                    for pkg in &mut packages {
                        if let Ok(id) = self.runtime.block_on(flatpak.catalog_id(&pkg.id.id)) {
                            pkg.id = id;
                        }
                    }
                    if let Some(db) = &mut cache {
                        db.remember(&packages, Some(key));
                    }
                }
                sections.push(FeaturedSection {
                    id: key.into(),
                    title_key: title.into(),
                    packages,
                });
            }
        }
        if sections.is_empty() {
            let packages: Vec<_> = self
                .collect_installed()
                .packages
                .iter()
                .filter(|p| p.kind() == PackageKind::App)
                .take(6)
                .cloned()
                .collect();
            if !packages.is_empty() {
                sections.push(FeaturedSection {
                    id: "installed-spotlight".into(),
                    title_key: "featured.installed_spotlight".into(),
                    packages,
                });
            }
        } else {
            self.annotate_rows(sections.iter_mut().flat_map(|s| s.packages.iter_mut()));
        }
        (sections, stale)
    }

    /// Mark packages that are already installed, including cross-source matches
    /// (e.g. pacman Firefox makes Flathub Firefox show as installed in lists).
    fn annotate_install_states(&self, packages: &mut [Package]) -> Vec<String> {
        if packages.is_empty() {
            return Vec::new();
        }
        self.annotate_rows(packages.iter_mut())
    }

    fn annotate_rows<'a>(&self, packages: impl Iterator<Item = &'a mut Package>) -> Vec<String> {
        let listing = self.collect_installed();
        let installed = &listing.packages;
        let exact: std::collections::HashMap<_, _> = installed.iter().map(|p| (&p.id, p)).collect();
        let index = tcms_core::matching::AppIndex::new(installed);
        for pkg in packages {
            // AUR packages are stored by pacman. Even before AUR responds,
            // their precise local identity takes priority over display aliases.
            if let Some(exact) = exact.get(&pkg.id).or_else(|| {
                if pkg.id.source != PackageSource::Aur {
                    return None;
                }
                exact
                    .get(&PackageId::new(PackageSource::Pacman, &pkg.id.id))
                    .filter(|p| p.foreign_status.is_some())
            }) {
                pkg.desktop_id = exact.desktop_id.clone();
                if pkg.state != InstallState::Updatable {
                    pkg.state = exact.state;
                }
                pkg.installed_elsewhere = false;
                if pkg.available_version.is_none() {
                    pkg.available_version = exact.available_version.clone();
                }
                if pkg.version.is_empty() || pkg.version == "installed" {
                    pkg.version = exact.version.clone();
                }
                continue;
            }

            if pkg.state != InstallState::Available {
                pkg.installed_elsewhere = false;
                continue;
            }

            if index.installed_elsewhere(pkg) {
                pkg.state = InstallState::Installed;
                pkg.installed_elsewhere = true;
            }
        }
        listing.errors.clone()
    }

    pub fn refresh_sources(&self) -> Vec<String> {
        let _transaction = PACKAGE_TRANSACTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (pacman, flatpak, aur) = self.backends();
        let errors = self.runtime.block_on(async {
            let mut errors = Vec::new();
            if pacman.enabled() {
                if let Err(e) = pacman.refresh().await {
                    errors.push(format!("pacman: {e}"));
                }
            }
            if flatpak.enabled() {
                if let Err(e) = flatpak.refresh().await {
                    errors.push(format!("flatpak: {e}"));
                }
            }
            if aur.enabled() {
                if let Err(e) = aur.refresh().await {
                    errors.push(format!("aur: {e}"));
                }
            }
            errors
        });
        self.installed_cache.invalidate();
        self.updates_cache.invalidate();
        errors
    }

    pub fn refresh_async<F>(&self, on_done: F)
    where
        F: FnOnce(Vec<String>) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        std::thread::spawn(move || {
            let _ = tx.send(store.refresh_sources());
        });
        poll_local(
            rx,
            vec!["refresh worker stopped unexpectedly".into()],
            on_done,
        );
    }

    pub fn preview_async(
        &self,
        action: PackageAction,
        id: Option<PackageId>,
        done: impl FnOnce(tcms_core::Result<(tcms_core::TransactionPreview, ReviewedAction)>) + 'static,
    ) {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        if !spawn_named("tcms-preview", move || {
            let (pacman, flatpak, aur) = store.backends();
            let result = store.runtime.block_on(async {
                if let Some(id) = id {
                    let b: &dyn Backend = match id.source {
                        PackageSource::Pacman => &pacman,
                        PackageSource::Flatpak => &flatpak,
                        PackageSource::Aur => &aur,
                    };
                    b.preview(action, Some(&id))
                        .await
                        .map(|p| (p, ReviewedAction::Single))
                } else {
                    let [user, system] = flatpak.installations();
                    let (preview, plan) = UpdatePlan::prepare(vec![
                        Arc::new(pacman),
                        Arc::new(user),
                        Arc::new(system),
                        Arc::new(aur),
                    ])
                    .await;
                    Ok((preview, ReviewedAction::Batch(plan)))
                }
            });
            let _ = tx.send(result);
        }) {
            done(Err(tcms_core::Error::Message(
                "Could not start preview worker".into(),
            )));
            return;
        }
        poll_local(
            rx,
            Err(tcms_core::Error::Message("Preview worker stopped".into())),
            done,
        );
    }
    pub fn apply_action(
        &self,
        action: PackageAction,
        id: &PackageId,
        progress: mpsc::SyncSender<String>,
        log: tcms_core::history::Transcript,
    ) -> tcms_core::Result<()> {
        let _ = progress.try_send(tcms_core::i18n::t("transaction.queued"));
        let _transaction = PACKAGE_TRANSACTIONS
            .lock()
            .unwrap_or_else(|e| e.into_inner());
        let (pacman, flatpak, aur) = self.backends();
        let result = self.runtime.block_on(tcms_core::process::with_progress_log(
            progress,
            log,
            async {
                tcms_core::process::report_progress(&format!(
                    "\n=== {:?}: {} ===\n",
                    action,
                    id.display_ref()
                ));
                match id.source {
                    PackageSource::Pacman => {
                        if !pacman.enabled() {
                            return Err(tcms_core::Error::BackendDisabled("pacman".into()));
                        }
                        pacman.apply(action, id).await
                    }
                    PackageSource::Flatpak => {
                        if !flatpak.enabled() {
                            return Err(tcms_core::Error::BackendDisabled("flatpak".into()));
                        }
                        flatpak.apply(action, id).await
                    }
                    PackageSource::Aur => {
                        if !aur.enabled() {
                            return Err(tcms_core::Error::BackendDisabled("aur".into()));
                        }
                        aur.apply(action, id).await
                    }
                }
            },
        ));
        self.installed_cache.invalidate();
        self.updates_cache.invalidate();
        result
    }

    pub fn apply_action_async<F>(
        &self,
        action: PackageAction,
        id: PackageId,
        on_progress: impl Fn(String) + 'static,
        on_done: F,
    ) where
        F: FnOnce(tcms_core::Result<()>) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        let (progress, progress_rx) = mpsc::sync_channel(64);
        poll_progress(progress_rx, on_progress);
        let job = self
            .history
            .enqueue(format!("{:?}: {}", action, id.display_ref()));
        if !spawn_named("tcms-pkg-op", move || {
            let Some(running) = store.history.acquire(job) else {
                let _ = tx.send(Err(tcms_core::Error::Cancelled));
                return;
            };
            let result = store.apply_action(action, &id, progress, running.log.clone());
            store.history.finish(
                job,
                result.as_ref().err().map(ToString::to_string).as_deref(),
            );
            let _ = tx.send(result);
        }) {
            self.history
                .finish(job, Some("failed to start package operation thread"));
            on_done(Err(tcms_core::Error::Message(
                "failed to start package operation thread".into(),
            )));
            return;
        }
        poll_local(
            rx,
            Err(tcms_core::Error::Message(
                "package worker stopped unexpectedly".into(),
            )),
            on_done,
        );
    }

    pub fn update_all_async<F>(
        &self,
        plan: UpdatePlan,
        on_progress: impl Fn(String) + 'static,
        on_done: F,
    ) where
        F: FnOnce(UpdateReport) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        let (progress, progress_rx) = mpsc::sync_channel(64);
        poll_progress(progress_rx, on_progress);
        let job = self.history.enqueue(tcms_core::t("updates.update_all"));
        if !spawn_named("tcms-update-all", move || {
            let Some(running) = store.history.acquire(job) else {
                let _ = tx.send(UpdateReport {
                    completed: vec![],
                    errors: vec![tcms_core::t("history.cancelled")],
                });
                return;
            };
            let _ = progress.try_send(tcms_core::i18n::t("transaction.queued"));
            let _transaction = PACKAGE_TRANSACTIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let report = store
                .runtime
                .block_on(tcms_core::process::with_progress_log(
                    progress,
                    running.log.clone(),
                    plan.execute(),
                ));
            store.installed_cache.invalidate();
            store.updates_cache.invalidate();
            store.history.finish(
                job,
                (!report.errors.is_empty())
                    .then(|| report.errors.join("; "))
                    .as_deref(),
            );
            let _ = tx.send(report);
        }) {
            self.history
                .finish(job, Some("failed to start update worker"));
            on_done(UpdateReport {
                completed: vec![],
                errors: vec!["failed to start update worker".into()],
            });
            return;
        }
        poll_local(
            rx,
            UpdateReport {
                completed: vec![],
                errors: vec!["update worker stopped unexpectedly".into()],
            },
            on_done,
        );
    }

    pub fn download_updates_async(
        &self,
        packages: &[Package],
        on_progress: impl Fn(String) + 'static,
        on_done: impl FnOnce(UpdateReport) + 'static,
    ) -> bool {
        use std::sync::atomic::Ordering;
        if !self.config().download_updates_in_background {
            return false;
        }
        let eligible: Vec<_> = packages
            .iter()
            .filter(|p| p.id.source != PackageSource::Aur)
            .collect();
        if eligible.is_empty() {
            return false;
        }
        let mut versions: Vec<_> = eligible
            .iter()
            .map(|p| {
                format!(
                    "{:?}:{}",
                    p.id,
                    p.available_version.as_deref().unwrap_or("")
                )
            })
            .collect();
        versions.sort();
        let fingerprint = versions.join("\n");
        if self
            .downloaded
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .as_ref()
            == Some(&fingerprint)
            || self.download_active.swap(true, Ordering::SeqCst)
        {
            return false;
        }
        let pacman_wanted = eligible
            .iter()
            .any(|p| p.id.source == PackageSource::Pacman);
        let user_wanted = eligible.iter().any(|p| {
            p.id.flatpak
                .as_ref()
                .is_some_and(|r| r.installation == tcms_core::FlatpakInstallation::User)
        });
        let system_wanted = eligible.iter().any(|p| {
            p.id.flatpak
                .as_ref()
                .is_some_and(|r| r.installation == tcms_core::FlatpakInstallation::System)
        });
        let store = self.clone();
        let job = self.history.enqueue(tcms_core::t("downloads.title"));
        let (tx, rx) = mpsc::channel();
        let (progress, progress_rx) = mpsc::sync_channel(64);
        poll_progress(progress_rx, on_progress);
        if !spawn_named("tcms-download-updates", move || {
            struct Reset(Arc<std::sync::atomic::AtomicBool>);
            impl Drop for Reset {
                fn drop(&mut self) {
                    self.0.store(false, Ordering::SeqCst);
                }
            }
            let _reset = Reset(store.download_active.clone());
            let cancelled = || UpdateReport {
                completed: vec![],
                errors: vec![tcms_core::t("history.cancelled")],
            };
            let Some(running) = store.history.acquire(job) else {
                let _ = tx.send(cancelled());
                return;
            };
            if !store.config().download_updates_in_background {
                store
                    .history
                    .finish(job, Some(&tcms_core::t("history.cancelled")));
                let _ = tx.send(cancelled());
                return;
            }
            let _transaction = PACKAGE_TRANSACTIONS
                .lock()
                .unwrap_or_else(|e| e.into_inner());
            let (pacman, flatpak, _) = store.backends();
            let [user, system] = flatpak.installations();
            let report = store
                .runtime
                .block_on(tcms_core::process::with_progress_log(
                    progress,
                    running.log.clone(),
                    async {
                        let mut report = UpdateReport::default();
                        if pacman_wanted && pacman.enabled() {
                            match pacman.download_updates().await {
                                Ok(()) => report.completed.push(pacman.label()),
                                Err(e) => report.errors.push(format!("pacman: {e}")),
                            }
                        }
                        for (wanted, backend) in [(user_wanted, &user), (system_wanted, &system)] {
                            if wanted && backend.enabled() {
                                match backend.download_updates().await {
                                    Ok(()) => report.completed.push(backend.label()),
                                    Err(e) => {
                                        report.errors.push(format!("{}: {e}", backend.label()))
                                    }
                                }
                            }
                        }
                        report
                    },
                ));
            store.history.finish(
                job,
                (!report.errors.is_empty())
                    .then(|| report.errors.join("; "))
                    .as_deref(),
            );
            if report.errors.is_empty() {
                *store.downloaded.lock().unwrap_or_else(|e| e.into_inner()) = Some(fingerprint);
            }
            let _ = tx.send(report);
        }) {
            self.download_active.store(false, Ordering::SeqCst);
            self.history
                .finish(job, Some("failed to start download worker"));
            on_done(UpdateReport {
                completed: vec![],
                errors: vec!["failed to start download worker".into()],
            });
            return false;
        }
        poll_local(
            rx,
            UpdateReport {
                completed: vec![],
                errors: vec!["download worker stopped unexpectedly".into()],
            },
            on_done,
        );
        true
    }

    pub fn fetch_updates_async<F>(&self, on_done: F)
    where
        F: FnOnce(PackageListing) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        if !spawn_named("tcms-check-updates", move || {
            let _ = tx.send(store.updates());
        }) {
            on_done(PackageListing {
                packages: vec![],
                errors: vec!["failed to start update check".into()],
            });
            return;
        }
        poll_local(
            rx,
            PackageListing {
                packages: vec![],
                errors: vec!["update check stopped unexpectedly".into()],
            },
            on_done,
        );
    }

    pub fn fetch_async<F>(&self, kind: ListKind, query: String, on_done: F)
    where
        F: FnOnce(PackageListing) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        let cancel = if matches!(kind, ListKind::Explore | ListKind::Saved) {
            let mut c = self.search_cancel.lock().unwrap_or_else(|e| e.into_inner());
            c.cancel();
            *c = Default::default();
            c.clone()
        } else {
            Default::default()
        };
        if !spawn_named("tcms-fetch", move || {
            let packages = match kind {
                ListKind::Explore | ListKind::Saved => {
                    store.explore(&query, matches!(kind, ListKind::Saved), &cancel)
                }
                ListKind::Installed => store.installed(),
            };
            let _ = tx.send(packages);
        }) {
            on_done(PackageListing {
                packages: vec![],
                errors: vec!["could not start catalog worker".into()],
            });
            return;
        }
        poll_local(
            rx,
            PackageListing {
                packages: vec![],
                errors: vec!["catalog worker stopped unexpectedly".into()],
            },
            on_done,
        );
    }

    pub fn fetch_featured_async<F>(&self, refresh: bool, on_done: F)
    where
        F: FnOnce((Vec<FeaturedSection>, bool)) + 'static,
    {
        let store = self.clone();
        let (tx, rx) = mpsc::channel();
        if !spawn_named("tcms-featured", move || {
            let _ = tx.send(store.featured(refresh));
        }) {
            on_done((Vec::new(), false));
            return;
        }
        poll_local(rx, (Vec::new(), false), on_done);
    }

    fn search(
        &self,
        text: &str,
        saved: bool,
        cancel: &tcms_core::cancel::Cancellation,
    ) -> PackageListing {
        let (config, pacman, flatpak, aur) = self.with_inner(|inner| {
            (
                inner.config.clone(),
                inner.pacman.clone(),
                inner.flatpak.clone(),
                inner.aur.clone(),
            )
        });
        let mut cache = Catalog::open(&config);
        let query = SearchQuery {
            text: text.trim().to_owned(),
            ..Default::default()
        };
        let backends: [&dyn Backend; 3] = [&pacman, &flatpak, &aur];
        let results = self.runtime.block_on(async {
            tokio::select! {
                _ = cancel.cancelled() => [None,None,None],
                results = async {
                    let (p,f,a) = tokio::join!(
                        search_source(backends[0],&query,saved),
                        search_source(backends[1],&query,saved),
                        search_source(backends[2],&query,saved)
                    );
                    [p,f,a]
                } => results
            }
        });
        let mut listing = PackageListing::default();
        for (backend, result) in backends.into_iter().zip(results) {
            if cancel.is_cancelled() {
                return PackageListing::default();
            }
            if !backend.enabled() {
                continue;
            }
            let source = backend.id().source();
            if let Some(Ok(packages)) = result {
                if let Some(db) = &mut cache {
                    db.remember(&packages, None);
                }
                listing.packages.extend(packages);
                continue;
            }
            let mut cached = cache
                .as_ref()
                .map(|db| db.search(source, text))
                .unwrap_or_default();
            if let Some(Err(error)) = result {
                let note = if cached.is_empty() {
                    String::new()
                } else {
                    tcms_core::t("catalog.cached")
                };
                listing
                    .errors
                    .push(format!("{}: {error} {note}", source.as_str()));
            }
            // The saved catalog must not start network requests as rows scroll into view.
            for p in &mut cached {
                let remote = p.icon_url.take().or_else(|| {
                    p.icon_name
                        .as_ref()
                        .filter(|name| tcms_core::icons::is_remote_icon(name))
                        .cloned()
                });
                if let Some(url) = remote {
                    p.icon_name = tcms_core::icons::cached_icon_path_if_exists(&url)
                        .map(|path| path.to_string_lossy().into_owned());
                }
            }
            listing.packages.extend(cached);
        }
        if !backends.iter().any(|b| b.enabled()) {
            listing.errors.push(tcms_core::t("catalog.no_sources"));
        } else if saved && cache.is_none() {
            listing.errors.push(tcms_core::t("catalog.cache_failed"));
        }
        listing
    }

    fn collect_installed(&self) -> Arc<PackageListing> {
        self.installed_cache.get_or_load(
            || Arc::new(self.load_installed()),
            |listing| listing.errors.is_empty(),
        )
    }

    fn load_installed(&self) -> PackageListing {
        let (pacman, flatpak, aur) = self.backends();
        let mut flatpak_user = flatpak.clone();
        flatpak_user.set_installation("user");
        let mut flatpak_system = flatpak;
        flatpak_system.set_installation("system");
        self.runtime.block_on(async {
            let (p, fu, fs) = tokio::join!(
                async {
                    if pacman.enabled() {
                        Some(inventory_read(pacman.installed()).await)
                    } else {
                        None
                    }
                },
                async {
                    if flatpak_user.enabled() {
                        Some(inventory_read(flatpak_user.installed()).await)
                    } else {
                        None
                    }
                },
                async {
                    if flatpak_system.enabled() {
                        Some(inventory_read(flatpak_system.installed()).await)
                    } else {
                        None
                    }
                },
            );
            // pacman -Q already contains foreign packages. The network never
            // belongs on the critical path of Installed, launch or search.
            let a = if aur.enabled() && !matches!(&p, Some(Ok(_))) {
                Some(inventory_read(aur.local_foreign()).await)
            } else {
                None
            };
            let mut listing = collect_results([
                ("pacman", p),
                ("flatpak(user)", fu),
                ("flatpak(system)", fs),
                ("aur", a),
            ]);
            if !pacman.enabled() && !flatpak_user.enabled() && !aur.enabled() {
                listing.errors.push(tcms_core::t("catalog.no_sources"));
            }
            let mut seen = std::collections::HashSet::new();
            listing.packages.retain(|p| seen.insert(p.id.clone()));
            listing.packages.sort_by_key(|p| p.name.to_lowercase());
            listing
        })
    }

    pub fn classify_foreign_async(
        &self,
        names: Vec<String>,
        done: impl FnOnce(tcms_core::Result<std::collections::HashSet<String>>) + 'static,
    ) {
        self.management_read(
            move |store| {
                let (_, _, aur) = store.backends();
                store.runtime.block_on(async {
                    tokio::time::timeout(Duration::from_secs(20), aur.classify_names(&names))
                        .await
                        .map_err(|_| tcms_core::Error::Message("AUR: timeout".into()))?
                })
            },
            done,
        );
    }

    fn collect_updates(&self) -> PackageListing {
        let (pacman, flatpak, aur) = self.backends();
        let [user, system] = flatpak.installations();
        self.runtime.block_on(async {
            let (p, u, s, a) = tokio::join!(
                async {
                    if pacman.enabled() {
                        Some(pacman.updates().await)
                    } else {
                        None
                    }
                },
                async {
                    if user.enabled() {
                        Some(user.updates().await)
                    } else {
                        None
                    }
                },
                async {
                    if system.enabled() {
                        Some(system.updates().await)
                    } else {
                        None
                    }
                },
                async {
                    if aur.enabled() {
                        Some(aur.updates().await)
                    } else {
                        None
                    }
                }
            );
            let mut l = collect_results([
                ("pacman", p),
                ("flatpak(user)", u),
                ("flatpak(system)", s),
                ("aur", a),
            ]);
            if !pacman.enabled() && !user.enabled() && !aur.enabled() {
                l.errors.push(tcms_core::t("catalog.no_sources"));
            }
            l.packages.sort_by_key(|p| p.name.to_lowercase());
            l
        })
    }
}

type BackendListing = Option<tcms_core::Result<Vec<Package>>>;

async fn search_source(backend: &dyn Backend, query: &SearchQuery, saved: bool) -> BackendListing {
    if saved || !backend.enabled() {
        return None;
    }
    Some(
        tokio::time::timeout(Duration::from_secs(15), backend.search(query))
            .await
            .map_err(|_| tcms_core::Error::Message("Search timed out".into()))
            .and_then(|r| r.map(|results| results.packages)),
    )
}

/// Bound reads only. Never interrupt a package transaction or a Polkit prompt.
async fn inventory_read(
    operation: impl std::future::Future<Output = tcms_core::Result<Vec<Package>>>,
) -> tcms_core::Result<Vec<Package>> {
    tokio::time::timeout(Duration::from_secs(30), operation)
        .await
        .map_err(|_| tcms_core::Error::Message("Inventory query timed out".into()))?
}

fn collect_results<const N: usize>(results: [(&str, BackendListing); N]) -> PackageListing {
    let mut listing = PackageListing::default();
    for (source, result) in results {
        match result {
            Some(Ok(packages)) => listing.packages.extend(packages),
            Some(Err(error)) => listing.errors.push(format!("{source}: {error}")),
            None => {}
        }
    }
    listing
}

impl Default for StoreService {
    fn default() -> Self {
        Self::new()
    }
}

fn poll_progress(rx: mpsc::Receiver<String>, on_progress: impl Fn(String) + 'static) {
    glib::timeout_add_local(Duration::from_millis(100), move || {
        // A bounded amount of work per GTK tick, even for verbose builds.
        for _ in 0..16 {
            match rx.try_recv() {
                Ok(text) => on_progress(text),
                Err(mpsc::TryRecvError::Empty) => break,
                Err(mpsc::TryRecvError::Disconnected) => return glib::ControlFlow::Break,
            }
        }
        glib::ControlFlow::Continue
    });
}

fn poll_local<T, F>(rx: mpsc::Receiver<T>, fallback: T, on_done: F)
where
    T: 'static,
    F: FnOnce(T) + 'static,
{
    let mut on_done = Some(on_done);
    let mut fallback = Some(fallback);
    glib::timeout_add_local(Duration::from_millis(50), move || match rx.try_recv() {
        Ok(value) => {
            if let Some(cb) = on_done.take() {
                cb(value);
            }
            glib::ControlFlow::Break
        }
        Err(mpsc::TryRecvError::Empty) => glib::ControlFlow::Continue,
        Err(mpsc::TryRecvError::Disconnected) => {
            if let (Some(cb), Some(value)) = (on_done.take(), fallback.take()) {
                cb(value);
            }
            glib::ControlFlow::Break
        }
    });
}

fn spawn_named<F>(name: &str, f: F) -> bool
where
    F: FnOnce() + Send + 'static,
{
    match std::thread::Builder::new().name(name.into()).spawn(f) {
        Ok(_) => true,
        Err(err) => {
            tracing::error!(thread = name, error = %err, "failed to spawn worker thread");
            false
        }
    }
}

#[derive(Clone)]
pub struct UiBridge {
    pub store: StoreService,
    pub toast: libadwaita::ToastOverlay,
    pub reload: Rc<dyn Fn()>,
    pub open_detail: Rc<dyn Fn(Package)>,
    pub window: gtk4::Window,
    pub icons: crate::icon_loader::IconLoader,
    pub busy: Rc<std::cell::RefCell<std::collections::HashSet<PackageId>>>,
    /// Shown while a package transaction is running.
    pub activity: libadwaita::Banner,
    pub transaction_log: gtk4::TextBuffer,
    pub pending_transactions: Rc<std::cell::Cell<usize>>,
}

impl UiBridge {
    pub fn toast_msg(&self, message: &str) {
        self.toast.add_toast(libadwaita::Toast::new(message));
    }

    pub fn set_activity(&self, message: Option<&str>) {
        match message {
            Some(msg) => {
                self.activity.set_title(msg);
                self.activity.set_revealed(true);
            }
            None if self.pending_transactions.get() > 0 => {
                self.activity.set_title(&tcms_core::i18n::t_args(
                    "transaction.pending",
                    &[("n", &self.pending_transactions.get().to_string())],
                ));
                self.activity.set_revealed(true);
            }
            None => self.activity.set_revealed(false),
        }
    }

    pub fn append_progress(&self, text: String) {
        let buffer = &self.transaction_log;
        buffer.insert(&mut buffer.end_iter(), &text);
        let excess = buffer.char_count() - 64_000;
        if excess > 0 {
            buffer.delete(&mut buffer.start_iter(), &mut buffer.iter_at_offset(excess));
        }
    }

    pub fn package_started(&self, message: &str) {
        self.pending_transactions
            .set(self.pending_transactions.get() + 1);
        if self.pending_transactions.get() == 1 {
            self.set_activity(Some(message));
        } else {
            self.set_activity(None);
        }
    }

    pub fn package_finished(&self) {
        self.pending_transactions
            .set(self.pending_transactions.get().saturating_sub(1));
        self.set_activity(None);
    }

    fn launch_resolved(&self, pkg: &Package) {
        let bridge = self.clone();
        let result = launch_package(pkg, move |result| {
            if let Err(error) = result {
                bridge.toast_msg(&format!("{}: {error}", tcms_core::i18n::t("launch.failed")));
            }
        });
        if let Err(error) = result {
            self.toast_msg(&format!("{}: {error}", tcms_core::i18n::t("launch.failed")));
        }
    }

    pub fn launch_installed(&self, pkg: &Package) {
        // A fully resolved Flatpak keeps its original scope even after Settings
        // changes. The subprocess reports a missing/uninstalled ref itself.
        if pkg.id.flatpak.is_some() && !pkg.installed_elsewhere {
            self.launch_resolved(pkg);
            return;
        }
        let wanted = pkg.clone();
        let bridge = self.clone();
        self.store
            .fetch_async(ListKind::Installed, String::new(), move |listing| {
                let target = listing
                    .packages
                    .iter()
                    .find(|p| {
                        p.id == wanted.id
                            || (wanted.id.source == PackageSource::Aur
                                && p.id.source == PackageSource::Pacman
                                && p.foreign_status.is_some()
                                && p.id.id == wanted.id.id)
                    })
                    .or_else(|| listing.packages.iter().find(|p| packages_match(&wanted, p)));
                if let Some(target) = target {
                    bridge.launch_resolved(target);
                } else {
                    bridge.toast_msg(&tcms_core::i18n::t("launch.failed"));
                }
            });
    }

    pub fn open_package(&self, pkg: &Package) {
        (self.open_detail)(pkg.clone());
    }

    pub fn run_action(&self, action: PackageAction, pkg: &Package, button: &gtk4::Button) {
        use gtk4::prelude::WidgetExt;
        button.set_sensitive(false);
        let button = button.clone();
        let done: Rc<dyn Fn()> = Rc::new(move || button.set_sensitive(true));
        if action == PackageAction::Remove {
            self.confirm_remove(pkg, done);
            return;
        }

        if action == PackageAction::Install {
            let ask = self.store.config().advanced.ask_repo_on_install;
            let bridge = self.clone();
            let store = self.store.clone();
            let pkg = pkg.clone();
            if ask {
                bridge.toast_msg(&tcms_core::i18n::t("install.resolving"));
                store.install_candidates_async(pkg, move |candidates| {
                    bridge.prompt_install_source_with(candidates, done.clone());
                });
                return;
            }
            // Install exactly the package the user clicked (source preserved).
            // Source priority only reorders the chooser when "ask repo" is enabled,
            // and ranks search results — it must not silently redirect installs.
            bridge.confirm_system_action(PackageAction::Install, &pkg, done);
            return;
        }

        self.confirm_system_action(action, pkg, done);
    }

    fn confirm_remove(&self, pkg: &Package, done: Rc<dyn Fn()>) {
        self.confirm_system_action(PackageAction::Remove, pkg, done);
    }
    fn confirm_system_action(&self, action: PackageAction, pkg: &Package, done: Rc<dyn Fn()>) {
        let bridge = self.clone();
        let pkg = pkg.clone();
        self.confirm_preview(action, Some(pkg.id.clone()), move |yes| {
            if let Some(ReviewedAction::Single) = yes {
                bridge.execute_action(action, &pkg, done);
            } else {
                done();
            }
        });
    }
    pub fn confirm_preview(
        &self,
        action: PackageAction,
        id: Option<PackageId>,
        done: impl FnOnce(Option<ReviewedAction>) + 'static,
    ) {
        use libadwaita::prelude::*;
        use tcms_core::t;
        let dialog = libadwaita::AlertDialog::builder()
            .heading(t("preview.title"))
            .body(t("preview.loading"))
            .build();
        dialog.add_response("cancel", &t("action.cancel"));
        dialog.add_response(
            "continue",
            &t(match action {
                PackageAction::Install => "action.install",
                PackageAction::Remove => "action.remove",
                PackageAction::Update => "action.update",
            }),
        );
        dialog.set_response_enabled("continue", false);
        dialog.set_default_response(Some("cancel"));
        dialog.set_close_response("cancel");
        dialog.set_response_appearance(
            "continue",
            if action == PackageAction::Remove {
                libadwaita::ResponseAppearance::Destructive
            } else {
                libadwaita::ResponseAppearance::Suggested
            },
        );
        let done = Rc::new(std::cell::RefCell::new(Some(done)));
        let closed = Rc::new(std::cell::Cell::new(false));
        let reviewed = Rc::new(std::cell::RefCell::new(None));
        let accepted = reviewed.clone();
        let close = closed.clone();
        dialog.connect_response(None, move |_, r| {
            close.set(true);
            if let Some(done) = done.borrow_mut().take() {
                done(if r == "continue" {
                    accepted.borrow_mut().take()
                } else {
                    None
                });
            }
        });
        dialog.present(Some(&self.window));
        self.store.preview_async(action, id, move |result| {
            if closed.get() {
                return;
            }
            match result {
                Err(e) => dialog.set_body(&format!(
                    "{}\n\n{}\n\n{e}",
                    t("preview.failed"),
                    tcms_core::diagnostics::explanation(&e.to_string())
                )),
                Ok((p, action)) => {
                    let size = p
                        .download_bytes()
                        .map(|v| format!("{:.2} MiB", v as f64 / 1048576.0))
                        .unwrap_or_else(|| t("preview.unknown"));
                    let disk = p
                        .disk_delta()
                        .map(|v| format!("{:+.2} MiB", v as f64 / 1048576.0))
                        .unwrap_or_else(|| t("preview.unknown"));
                    let mut summary = format!(
                        "{}: {}\n{}: {size}\n{}: {disk}\n\n{}",
                        t("preview.packages"),
                        p.entries.len(),
                        t("preview.download"),
                        t("preview.disk"),
                        t("preview.estimate")
                    );
                    let mut lines = Vec::new();
                    if let ReviewedAction::Batch(plan) = &action {
                        if !plan.skipped.is_empty() {
                            summary = format!("{}\n\n{summary}", t("preview.skipped"));
                            lines.extend(plan.skipped.iter().cloned());
                        }
                    }
                    dialog.set_body(&summary);
                    *reviewed.borrow_mut() = Some(action);
                    for e in &p.entries {
                        let action = t(match e.action {
                            PackageAction::Install => "action.install",
                            PackageAction::Remove => "action.remove",
                            PackageAction::Update => "action.update",
                        });
                        lines.push(format!(
                            "{action}: {}\n  {} → {}",
                            e.id.display_ref(),
                            e.old_version.as_deref().unwrap_or("—"),
                            e.new_version.as_deref().unwrap_or("—")
                        ));
                    }
                    lines.extend(p.notes);
                    let buffer = gtk4::TextBuffer::new(None);
                    buffer.set_text(&lines.join("\n\n"));
                    let view = gtk4::TextView::builder()
                        .buffer(&buffer)
                        .editable(false)
                        .cursor_visible(false)
                        .wrap_mode(gtk4::WrapMode::WordChar)
                        .build();
                    let scroll = gtk4::ScrolledWindow::builder()
                        .child(&view)
                        .min_content_height(240)
                        .max_content_height(400)
                        .propagate_natural_height(true)
                        .build();
                    dialog.set_extra_child(Some(&scroll));
                    dialog.set_response_enabled("continue", !p.entries.is_empty());
                }
            }
        });
    }

    fn execute_action(&self, action: PackageAction, pkg: &Package, done: Rc<dyn Fn()>) {
        use tcms_core::i18n::t_args;

        if !self.busy.borrow_mut().insert(pkg.id.clone()) {
            self.toast_msg(&t_args("toast.busy", &[("name", &pkg.name)]));
            done();
            return;
        }

        let name = pkg.name.clone();
        let start_key = match action {
            PackageAction::Install => "toast.installing",
            PackageAction::Remove => "toast.removing",
            PackageAction::Update => "toast.updating",
        };
        let activity_msg = t_args(start_key, &[("name", &name)]);
        self.package_started(&activity_msg);
        self.toast_msg(&activity_msg);

        let bridge = self.clone();
        let pkg_id = pkg.id.clone();
        let pkg_for_open = pkg.clone();
        self.store.apply_action_async(
            action,
            pkg.id.clone(),
            {
                let bridge = self.clone();
                move |text| bridge.append_progress(text)
            },
            move |result| {
                bridge.busy.borrow_mut().remove(&pkg_id);
                bridge.package_finished();
                done();
                match result {
                    Ok(()) => {
                        if action == PackageAction::Install {
                            bridge.toast_installed_with_open(&pkg_for_open);
                        } else {
                            bridge.toast_msg(&t_args("toast.done", &[("name", &name)]));
                        }
                        (bridge.reload)();
                    }
                    Err(tcms_core::Error::Cancelled) => {
                        bridge.toast_msg(&tcms_core::t("history.cancelled"))
                    }
                    Err(err) => {
                        (bridge.reload)();
                        crate::diagnostics::present_error(&bridge.window, &err.to_string());
                        bridge.toast_msg(&t_args(
                            "toast.failed",
                            &[("name", &name), ("error", &err.to_string())],
                        ));
                    }
                }
            },
        );
    }

    fn toast_installed_with_open(&self, pkg: &Package) {
        use tcms_core::i18n::t_args;
        let toast = libadwaita::Toast::new(&t_args("toast.done", &[("name", &pkg.name)]));
        toast.set_button_label(Some(&tcms_core::i18n::t("action.open")));
        let pkg = pkg.clone();
        let bridge = self.clone();
        toast.connect_button_clicked(move |_| {
            bridge.launch_installed(&pkg);
        });
        self.toast.add_toast(toast);
    }

    fn prompt_install_source_with(&self, candidates: Vec<Package>, done: Rc<dyn Fn()>) {
        use libadwaita::prelude::*;
        use tcms_core::i18n::t;

        if candidates.is_empty() {
            done();
            return;
        }
        if candidates.len() == 1 {
            self.confirm_system_action(PackageAction::Install, &candidates[0], done);
            return;
        }

        let name = candidates[0].name.clone();
        let dialog = libadwaita::AlertDialog::builder()
            .heading(t("install.choose_source"))
            .body(t_args_simple("install.choose_source_body", &name))
            .build();
        for (idx, candidate) in candidates.iter().enumerate() {
            let label = format!(
                "{} — {}",
                t(candidate.source_i18n_key()),
                candidate.id.display_ref()
            );
            dialog.add_response(&idx.to_string(), &label);
        }
        dialog.add_response("cancel", &t("action.cancel"));
        dialog.set_default_response(Some("0"));
        dialog.set_close_response("cancel");

        let bridge = self.clone();
        let candidates = candidates.clone();
        dialog.connect_response(None, move |_, response| {
            if response == "cancel" {
                done();
                return;
            }
            if let Ok(idx) = response.parse::<usize>() {
                if let Some(pkg) = candidates.get(idx) {
                    bridge.confirm_system_action(PackageAction::Install, pkg, done.clone());
                    return;
                }
            }
            done();
        });
        dialog.present(Some(&self.window));
    }
}

fn t_args_simple(key: &str, name: &str) -> String {
    tcms_core::i18n::t_args(key, &[("name", name)])
}

/// Launch an actual desktop entry; never treat spawning gtk-launch as success.
fn launch_package(
    pkg: &Package,
    on_exit: impl FnOnce(Result<(), glib::Error>) + 'static,
) -> Result<(), String> {
    match pkg.id.source {
        PackageSource::Flatpak => {
            let reference = pkg.id.flatpak_ref().map_err(|e| e.to_string())?;
            let scope = &pkg.id.flatpak.as_ref().unwrap().installation;
            let args = ["flatpak", "run", scope.flag(), reference.as_str()];
            let args: Vec<_> = args.iter().map(std::ffi::OsStr::new).collect();
            let process = crate::host_launch::subprocess_launcher()
                .spawn(&args)
                .map_err(|e| e.to_string())?;
            process.wait_check_async(gio::Cancellable::NONE, on_exit);
            Ok(())
        }
        PackageSource::Pacman | PackageSource::Aur => {
            let id = pkg
                .desktop_id
                .as_deref()
                .ok_or_else(|| "desktop entry unavailable".to_string())?;
            let info = gio::DesktopAppInfo::new(id)
                .ok_or_else(|| format!("desktop entry not found: {id}"))?;
            let context = crate::host_launch::context(gtk4::gdk::Display::default().as_ref());
            info.launch(&[], Some(&context)).map_err(|e| e.to_string())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::cell::RefCell;

    #[test]
    fn partial_catalog_failure_retains_successful_sources() {
        let pkg = Package::stub(
            PackageSource::Pacman,
            "example",
            "Example",
            "",
            "1",
            InstallState::Installed,
        );
        let result = collect_results([
            ("pacman", Some(Ok(vec![pkg]))),
            (
                "flatpak",
                Some(Err(tcms_core::Error::Message("offline".into()))),
            ),
            ("aur", None),
        ]);
        assert_eq!(result.packages.len(), 1);
        assert_eq!(result.errors.len(), 1);
        assert!(result.errors[0].contains("flatpak"));
    }

    #[test]
    fn worker_disconnect_completes_callback_instead_of_leaving_ui_busy() {
        let context = glib::MainContext::default();
        let _guard = context.acquire().unwrap();
        let (tx, rx) = mpsc::channel::<Result<(), String>>();
        drop(tx);
        let completed = Rc::new(RefCell::new(None));
        let result = completed.clone();
        poll_local(rx, Err("worker stopped".into()), move |value| {
            *result.borrow_mut() = Some(value);
        });
        let deadline = std::time::Instant::now() + Duration::from_secs(2);
        while completed.borrow().is_none() && std::time::Instant::now() < deadline {
            context.iteration(false);
            std::thread::sleep(Duration::from_millis(5));
        }
        assert_eq!(*completed.borrow(), Some(Err("worker stopped".into())));
    }
}
