//! AUR backend via RPC search and paru/yay/pacman for transactions.
mod review;

use std::collections::HashMap;

use async_trait::async_trait;
use serde::Deserialize;
use tcms_core::process::run;
use tcms_core::{
    urlencoding, Backend, BackendId, Error, InstallState, Package, PackageId, PackageSource,
    Result, SearchQuery, SearchResult,
};

#[derive(Debug, Clone)]
pub struct AurBackend {
    enabled: bool,
    rpc_url: String,
    helper: String,
    extra_args: String,
}

#[derive(Debug, Deserialize)]
struct AurSearchResponse {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    results: Vec<AurPkg>,
}

#[derive(Debug, Deserialize)]
struct AurInfoResponse {
    #[serde(default)]
    error: Option<String>,
    #[serde(default)]
    results: Vec<AurPkg>,
}

#[derive(Debug, Deserialize)]
struct AurPkg {
    #[serde(rename = "Depends", default)]
    depends: Vec<String>,
    #[serde(rename = "MakeDepends", default)]
    make_depends: Vec<String>,
    #[serde(rename = "CheckDepends", default)]
    check_depends: Vec<String>,
    #[serde(rename = "Name")]
    name: String,
    #[serde(rename = "Description")]
    description: Option<String>,
    #[serde(rename = "Version")]
    version: String,
    #[serde(rename = "Maintainer")]
    maintainer: Option<String>,
    #[serde(rename = "URL")]
    url: Option<String>,
    #[serde(rename = "License")]
    license: Option<Vec<String>>,
    #[serde(rename = "NumVotes")]
    num_votes: Option<i64>,
    #[serde(rename = "Popularity")]
    popularity: Option<f64>,
}

fn parse_helper_updates(output: &str) -> HashMap<String, (String, String)> {
    output
        .lines()
        .filter_map(|line| {
            let parts: Vec<&str> = line.split_whitespace().collect();
            if parts.len() >= 4 && parts[2] == "->" {
                Some((
                    parts[0].to_string(),
                    (parts[1].to_string(), parts[3].to_string()),
                ))
            } else {
                None
            }
        })
        .collect()
}

impl AurBackend {
    pub fn new(
        enabled: bool,
        rpc_url: impl Into<String>,
        helper: impl Into<String>,
        extra_args: impl Into<String>,
    ) -> Self {
        Self {
            enabled,
            rpc_url: rpc_url.into(),
            helper: helper.into(),
            extra_args: extra_args.into(),
        }
    }

    pub fn rpc_url(&self) -> &str {
        &self.rpc_url
    }

    pub fn set_rpc_url(&mut self, url: impl Into<String>) {
        self.rpc_url = url.into();
    }

    pub fn helper(&self) -> &str {
        &self.helper
    }

    pub fn set_helper(&mut self, helper: impl Into<String>) {
        self.helper = helper.into();
    }

    pub fn extra_args(&self) -> &str {
        &self.extra_args
    }

    pub fn set_extra_args(&mut self, args: impl Into<String>) {
        self.extra_args = args.into();
    }

    fn ensure_enabled(&self) -> Result<()> {
        if self.enabled {
            Ok(())
        } else {
            Err(Error::BackendDisabled("aur".into()))
        }
    }

    fn extra_arg_list(&self) -> Vec<String> {
        self.extra_args
            .split_whitespace()
            .map(str::to_string)
            .collect()
    }

    async fn resolve_helper(&self) -> Result<String> {
        for candidate in [self.helper.as_str(), "paru", "yay"] {
            if candidate.is_empty() || candidate == "makepkg" {
                continue;
            }
            let path = tcms_core::process::resolve_program(candidate);
            if path.is_file() {
                return Ok(path.to_string_lossy().into_owned());
            }
        }
        Err(Error::Message(
            "No AUR helper found (install paru or yay). makepkg alone is not supported from the store UI."
                .into(),
        ))
    }

    async fn foreign_packages(&self) -> Result<HashMap<String, String>> {
        let out = run("pacman", ["-Qm"]).await?;
        let mut map = HashMap::new();
        if !out.success() && (out.status != 1 || !out.stderr.trim().is_empty()) {
            out.ensure_success("pacman -Qm")?;
        }
        for line in out.stdout.lines() {
            let mut parts = line.split_whitespace();
            if let (Some(name), Some(ver)) = (parts.next(), parts.next()) {
                map.insert(name.to_string(), ver.to_string());
            }
        }
        Ok(map)
    }

    /// Local-only fallback when the complete pacman inventory is disabled or failed.
    pub async fn local_foreign(&self) -> Result<Vec<Package>> {
        self.ensure_enabled()?;
        Ok(self
            .foreign_packages()
            .await?
            .into_iter()
            .map(|(name, version)| {
                let mut p = Package::stub(
                    PackageSource::Pacman,
                    &name,
                    &name,
                    "",
                    &version,
                    InstallState::Installed,
                );
                p.foreign_status = Some(tcms_core::ForeignStatus::Unverified);
                p
            })
            .collect())
    }

    /// Only query names already identified as foreign by the local package database.
    pub async fn classify_names(
        &self,
        names: &[String],
    ) -> Result<std::collections::HashSet<String>> {
        self.ensure_enabled()?;
        Ok(self.rpc_info(names).await?.into_keys().collect())
    }

    pub async fn installed_listing(&self) -> Result<tcms_core::transactions::PackageListing> {
        use tcms_core::{transactions::PackageListing, ForeignStatus};
        self.ensure_enabled()?;
        let foreign = self.foreign_packages().await?;
        let names: Vec<_> = foreign.keys().cloned().collect();
        let (info, errors, known) = match self.rpc_info(&names).await {
            Ok(info) => (info, vec![], true),
            Err(e) => (
                HashMap::new(),
                vec![format!("AUR classification unavailable: {e}")],
                false,
            ),
        };
        let mut packages: Vec<_> = foreign
            .into_iter()
            .map(|(name, version)| {
                if let Some(remote) = info.get(&name) {
                    Self::to_package(remote, InstallState::Installed, Some(version))
                } else {
                    let mut p = Package::stub(
                        PackageSource::Pacman,
                        &name,
                        &name,
                        "",
                        &version,
                        InstallState::Installed,
                    );
                    p.foreign_status = Some(if known {
                        ForeignStatus::Local
                    } else {
                        ForeignStatus::Unverified
                    });
                    p
                }
            })
            .collect();
        packages.sort_by_key(|p| p.name.to_lowercase());
        Ok(PackageListing { packages, errors })
    }
    async fn rpc_search(&self, text: &str) -> Result<Vec<AurPkg>> {
        if text.trim().is_empty() {
            return Ok(Vec::new());
        }
        let base = self.rpc_url.trim_end_matches('/');
        // Support both .../rpc and .../rpc/v5
        let url = if base.ends_with("/v5") {
            format!("{base}/search/{}?by=name-desc", urlencoding(text))
        } else {
            format!("{base}/v5/search/{}?by=name-desc", urlencoding(text))
        };
        let client = reqwest::Client::builder()
            .user_agent("TheCursedMoonStore/0.1")
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| Error::Message(e.to_string()))?;
        let resp = client
            .get(&url)
            .send()
            .await
            .map_err(|e| Error::Message(format!("AUR RPC request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(Error::Message(format!("AUR RPC HTTP {}", resp.status())));
        }
        let body: AurSearchResponse = resp
            .json()
            .await
            .map_err(|e| Error::Message(format!("AUR RPC parse failed: {e}")))?;
        if let Some(e) = body.error {
            return Err(Error::Message(format!("AUR RPC: {e}")));
        }
        Ok(body.results)
    }

    async fn rpc_info(&self, names: &[String]) -> Result<HashMap<String, AurPkg>> {
        if names.is_empty() {
            return Ok(HashMap::new());
        }
        let base = self.rpc_url.trim_end_matches('/');
        let endpoint = if base.ends_with("/v5") {
            format!("{base}/info")
        } else {
            format!("{base}/v5/info")
        };
        let client = reqwest::Client::builder()
            .user_agent("TheCursedMoonStore/0.1")
            .timeout(std::time::Duration::from_secs(20))
            .build()
            .map_err(|e| Error::Message(e.to_string()))?;

        let mut map = HashMap::new();
        // Batch in chunks of 100
        for chunk in names.chunks(100) {
            let mut req = client.get(&endpoint);
            for name in chunk {
                req = req.query(&[("arg[]", name.as_str())]);
            }
            let resp = req
                .send()
                .await
                .map_err(|e| Error::Message(format!("AUR info failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(Error::Message(format!("AUR info HTTP {}", resp.status())));
            }
            let body: AurInfoResponse = resp
                .json()
                .await
                .map_err(|e| Error::Message(format!("AUR info parse failed: {e}")))?;
            if let Some(e) = body.error {
                return Err(Error::Message(format!("AUR RPC: {e}")));
            }
            for pkg in body.results {
                map.insert(pkg.name.clone(), pkg);
            }
        }
        Ok(map)
    }

    async fn vercmp_newer(remote: &str, local: &str) -> Result<bool> {
        let out = run("vercmp", [remote, local]).await?;
        out.ensure_success("vercmp")?;
        let ordering = out
            .stdout
            .trim()
            .parse::<i32>()
            .map_err(|_| Error::Message("invalid vercmp output".into()))?;
        Ok(ordering > 0)
    }

    async fn helper_updates(&self) -> Result<HashMap<String, (String, String)>> {
        let helper = self.resolve_helper().await?;
        let out = run(&helper, ["-Qua", "--color", "never"]).await?;
        if !out.success() && (out.status != 1 || !out.stderr.trim().is_empty()) {
            out.ensure_success("AUR update query")?;
        }
        Ok(parse_helper_updates(&out.stdout))
    }

    fn to_package(pkg: &AurPkg, state: InstallState, local_version: Option<String>) -> Package {
        let summary = pkg.description.clone().unwrap_or_else(|| pkg.name.clone());
        let mut pkg = Package {
            id: PackageId::new(PackageSource::Aur, &pkg.name),
            name: pkg.name.clone(),
            summary: summary.clone(),
            description: summary,
            version: local_version.unwrap_or_else(|| pkg.version.clone()),
            available_version: if state == InstallState::Updatable {
                Some(pkg.version.clone())
            } else {
                None
            },
            icon_name: Some("package-x-generic".into()),
            icon_url: None,
            desktop_id: None,
            publisher: pkg.maintainer.clone(),
            bug_url: Some(format!("https://aur.archlinux.org/packages/{}", pkg.name)),
            donate_url: None,
            permissions: Some(tcms_core::i18n::t("perm.aur_package")),
            is_proprietary: None,
            developer: pkg.maintainer.clone(),
            license: pkg.license.as_ref().map(|l| l.join(", ")),
            homepage: pkg.url.clone(),
            size_bytes: None,
            state,
            installed_elsewhere: false,
            foreign_status: Some(tcms_core::ForeignStatus::InAur),
            explicitly_installed: None,
            screenshots: Vec::new(),
            releases: Vec::new(),
            categories: vec!["AUR".into()],
        };
        pkg.apply_license_heuristics();
        pkg
    }
}

impl Default for AurBackend {
    fn default() -> Self {
        Self::new(true, "https://aur.archlinux.org/rpc", "paru", String::new())
    }
}

#[async_trait]
impl Backend for AurBackend {
    fn id(&self) -> BackendId {
        BackendId::Aur
    }

    fn enabled(&self) -> bool {
        self.enabled
    }

    fn set_enabled(&mut self, enabled: bool) {
        self.enabled = enabled;
    }

    async fn refresh(&self) -> Result<()> {
        self.ensure_enabled()?;
        Ok(())
    }

    async fn search(&self, query: &SearchQuery) -> Result<SearchResult> {
        self.ensure_enabled()?;
        if query.updates_only {
            return Ok(SearchResult {
                packages: self.updates().await?,
                truncated: false,
            });
        }
        if query.installed_only {
            let mut packages = self.installed().await?;
            if !query.text.is_empty() {
                let q = query.text.to_lowercase();
                packages.retain(|p| {
                    p.name.to_lowercase().contains(&q)
                        || p.summary.to_lowercase().contains(&q)
                        || p.id.id.to_lowercase().contains(&q)
                });
            }
            return Ok(SearchResult {
                packages,
                truncated: false,
            });
        }

        let foreign = self.foreign_packages().await?;
        let mut results = self.rpc_search(&query.text).await?;
        // Prefer popular hits so the first page feels useful.
        results.sort_by(|a, b| {
            b.num_votes
                .unwrap_or(0)
                .cmp(&a.num_votes.unwrap_or(0))
                .then_with(|| {
                    b.popularity
                        .unwrap_or(0.0)
                        .partial_cmp(&a.popularity.unwrap_or(0.0))
                        .unwrap_or(std::cmp::Ordering::Equal)
                })
        });
        let mut packages = Vec::new();
        for pkg in results {
            // Skip expensive vercmp during search; Updates tab still does full checks.
            let state = if foreign.contains_key(&pkg.name) {
                InstallState::Installed
            } else {
                InstallState::Available
            };
            let local = foreign.get(&pkg.name).cloned();
            packages.push(Self::to_package(&pkg, state, local));
        }
        Ok(SearchResult {
            truncated: false,
            packages,
        })
    }

    async fn get_package(&self, id: &PackageId) -> Result<Option<Package>> {
        if id.source != PackageSource::Aur {
            return Ok(None);
        }
        let info = self.rpc_info(std::slice::from_ref(&id.id)).await?;
        let Some(pkg) = info.get(&id.id) else {
            return Ok(None);
        };
        let foreign = self.foreign_packages().await?;
        let state = if let Some(local) = foreign.get(&id.id) {
            if Self::vercmp_newer(&pkg.version, local).await? {
                InstallState::Updatable
            } else {
                InstallState::Installed
            }
        } else {
            InstallState::Available
        };
        Ok(Some(Self::to_package(
            pkg,
            state,
            foreign.get(&id.id).cloned(),
        )))
    }

    async fn installed(&self) -> Result<Vec<Package>> {
        Ok(self.installed_listing().await?.packages)
    }
    async fn updates(&self) -> Result<Vec<Package>> {
        self.ensure_enabled()?;
        let updates = match self.helper_updates().await {
            Ok(updates) => updates,
            Err(error) => {
                tracing::warn!(error = %error, "AUR helper update query failed; using RPC fallback");
                let foreign = self.foreign_packages().await?;
                let names: Vec<String> = foreign.keys().cloned().collect();
                let info = self.rpc_info(&names).await?;
                let mut packages = Vec::new();
                for (name, local) in foreign {
                    let Some(remote) = info.get(&name) else {
                        continue;
                    };
                    let comparison = run("vercmp", [&remote.version, &local]).await?;
                    comparison.ensure_success("AUR version comparison")?;
                    if comparison.stdout.trim() == "1" {
                        packages.push(Self::to_package(
                            remote,
                            InstallState::Updatable,
                            Some(local),
                        ));
                    }
                }
                return Ok(packages);
            }
        };
        if updates.is_empty() {
            return Ok(Vec::new());
        }
        let names: Vec<String> = updates.keys().cloned().collect();
        let info = self.rpc_info(&names).await?;
        let mut packages = Vec::with_capacity(updates.len());
        for (name, (local_version, available_version)) in updates {
            if let Some(remote) = info.get(&name) {
                let mut package =
                    Self::to_package(remote, InstallState::Updatable, Some(local_version));
                package.available_version = Some(available_version);
                packages.push(package);
            }
        }
        packages.sort_by_key(|package| package.name.to_lowercase());
        Ok(packages)
    }

    async fn preview(
        &self,
        action: tcms_core::PackageAction,
        id: Option<&PackageId>,
    ) -> Result<tcms_core::TransactionPreview> {
        use tcms_core::{PackageAction, PreviewEntry, TransactionPreview};
        self.ensure_enabled()?;
        if self
            .extra_args
            .split_whitespace()
            .any(|a| !matches!(a, "--noconfirm" | "--needed"))
        {
            return Err(Error::Config("Unsupported preview arguments".into()));
        }
        if action == PackageAction::Remove {
            return tcms_pacman::PacmanBackend::default()
                .transaction_preview(
                    action,
                    &[id.ok_or_else(|| Error::Message("Missing target".into()))?
                        .id
                        .clone()],
                    false,
                )
                .await;
        }
        let local = self.foreign_packages().await?;
        let mut pending = if let Some(id) = id {
            tcms_core::assert_safe_package_id(id)?;
            vec![id.id.clone()]
        } else {
            self.updates().await?.into_iter().map(|p| p.id.id).collect()
        };
        let mut seen = std::collections::HashSet::new();
        let mut repos = std::collections::HashSet::new();
        if self.extra_arg_list().iter().any(|a| a == "--noconfirm") {
            return Err(Error::Config(tcms_core::t("aur.review_unsafe_args")));
        }
        let mut preview = TransactionPreview::default();
        while !pending.is_empty() {
            let batch: Vec<_> = std::mem::take(&mut pending)
                .into_iter()
                .filter(|n| seen.insert(n.clone()))
                .collect();
            if batch.is_empty() {
                break;
            }
            if seen.len() > 5000 {
                return Err(Error::Message("AUR dependency graph is too large".into()));
            }
            let info = self.rpc_info(&batch).await?;
            for name in batch {
                let pkg = info.get(&name).ok_or_else(|| {
                    Error::Message(format!(
                        "Cannot resolve AUR dependency {name}; a helper must choose its provider"
                    ))
                })?;
                preview.entries.push(PreviewEntry {
                    id: PackageId::new(PackageSource::Aur, &name),
                    action: if local.contains_key(&name) {
                        PackageAction::Update
                    } else {
                        PackageAction::Install
                    },
                    old_version: local.get(&name).cloned(),
                    new_version: Some(pkg.version.clone()),
                    download_bytes: None,
                    disk_delta: None,
                });
                for dep in pkg
                    .depends
                    .iter()
                    .chain(&pkg.make_depends)
                    .chain(&pkg.check_depends)
                {
                    let name = dep.split(['<', '>', '=']).next().unwrap_or("");
                    tcms_core::assert_safe_package_id(&PackageId::new(PackageSource::Aur, name))?;
                    let check = run("pacman", ["-T", "--", dep.as_str()]).await?;
                    if check.success() {
                        continue;
                    }
                    if check.status != 127 {
                        check.ensure_success("check AUR dependency")?;
                    }
                    if run("pacman", ["-Si", "--", name]).await?.success() {
                        repos.insert(name.to_string());
                    } else {
                        pending.push(name.to_string());
                    }
                }
            }
        }
        if !repos.is_empty() {
            let mut targets: Vec<_> = repos.into_iter().collect();
            targets.sort();
            preview.extend(
                tcms_pacman::PacmanBackend::default()
                    .transaction_preview(PackageAction::Install, &targets, false)
                    .await?,
            );
        }
        if !preview.entries.is_empty() {
            preview.notes.push(tcms_core::t("preview.aur_estimate"));
            preview.notes.push(tcms_core::t("aur.review_terminal"));
        }
        Ok(preview)
    }
    async fn install(&self, id: &PackageId) -> Result<()> {
        self.ensure_enabled()?;
        if id.source != PackageSource::Aur {
            return Err(Error::Message(format!("AUR backend cannot install {}", id)));
        }
        tcms_core::assert_safe_package_id(id)?;
        let helper = self.resolve_helper().await?;
        let args = review::arguments(&helper, &self.extra_arg_list(), Some(&id.id))?;
        tcms_core::terminal::run_review(&helper, &args).await
    }
    async fn update(&self, id: &PackageId) -> Result<()> {
        self.install(id).await
    }
    async fn update_all(&self) -> Result<()> {
        self.ensure_enabled()?;
        let helper = self.resolve_helper().await?;
        let args = review::arguments(&helper, &self.extra_arg_list(), None)?;
        tcms_core::terminal::run_review(&helper, &args).await
    }

    async fn remove(&self, id: &PackageId) -> Result<()> {
        self.ensure_enabled()?;
        if id.source != PackageSource::Aur {
            return Err(Error::Message(format!("AUR backend cannot remove {}", id)));
        }
        tcms_core::assert_safe_package_id(id)?;
        // Removal is still pacman; do not append AUR-helper-specific extra args.
        let args = ["-Rns".to_string(), "--noconfirm".to_string(), id.id.clone()];
        let str_args: Vec<&str> = args.iter().map(String::as_str).collect();
        tcms_core::process::run_privileged_pacman(&str_args, &format!("remove {}", id.id)).await?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tcms_core::urlencoding;

    #[test]
    fn urlencoding_basic() {
        assert_eq!(urlencoding("firefox"), "firefox");
        assert_eq!(urlencoding("foo bar"), "foo%20bar");
        assert_eq!(urlencoding("a+b"), "a%2Bb");
    }

    #[test]
    fn parse_aur_search_json() {
        let raw = r#"{
          "resultcount": 1,
          "results": [{
            "Name": "spotify",
            "Description": "Music",
            "Version": "1.2.3-1",
            "Maintainer": "someone",
            "URL": "https://spotify.com",
            "License": ["proprietary"],
            "NumVotes": 10,
            "Popularity": 1.5
          }]
        }"#;
        let parsed: AurSearchResponse = serde_json::from_str(raw).unwrap();
        assert_eq!(parsed.results.len(), 1);
        assert_eq!(parsed.results[0].name, "spotify");
        assert_eq!(parsed.results[0].version, "1.2.3-1");
    }

    #[test]
    fn parses_helper_update_lines() {
        let updates = parse_helper_updates(
            "cursor-nightly-bin 3.11.18-1 -> 3.11.19-1\ninvalid status line\n",
        );
        assert_eq!(
            updates.get("cursor-nightly-bin"),
            Some(&("3.11.18-1".into(), "3.11.19-1".into()))
        );
    }
}
