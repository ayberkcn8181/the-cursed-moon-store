//! Disposable catalog metadata. Never a source of installation or update state.
use crate::{AppConfig, InstallState, Package, PackageSource};
use rusqlite::{params, Connection};
use sha2::{Digest, Sha256};
use std::{path::Path, time::Duration};

const RETAIN: i64 = 30 * 24 * 3600;
const FRESH: i64 = 6 * 3600;
const MAX_ROWS: i64 = 10_000;
const MAX_DOCUMENT: usize = 16 * 1024;
pub const SEARCH_LIMIT: usize = 300;

pub struct Catalog {
    db: Connection,
    scope: Vec<u8>,
}

pub struct Collection {
    pub packages: Vec<Package>,
    pub fresh: bool,
}

impl Catalog {
    // Call only on a worker thread. Cache failures must not disable live browsing.
    pub fn open(config: &AppConfig) -> Option<Self> {
        let dir = dirs::cache_dir()?.join("the-cursed-moon-store");
        std::fs::create_dir_all(&dir).ok()?;
        Self::at(&dir.join("catalog-v1.sqlite3"), config)
            .map_err(|e| tracing::warn!(%e, "catalog cache unavailable"))
            .ok()
    }

    fn at(path: &Path, config: &AppConfig) -> rusqlite::Result<Self> {
        let db = Connection::open(path)?;
        db.busy_timeout(Duration::from_millis(200))?;
        db.execute_batch(
            "PRAGMA trusted_schema=OFF;
             PRAGMA max_page_count=16384;
             CREATE TABLE IF NOT EXISTS packages (
                 scope BLOB, source TEXT, identity TEXT, terms TEXT, document BLOB, saved INTEGER,
                 UNIQUE(scope,source,identity));
             CREATE INDEX IF NOT EXISTS by_date ON packages(saved);
             CREATE TABLE IF NOT EXISTS collections (
                 scope BLOB, section TEXT, document BLOB, saved INTEGER,
                 PRIMARY KEY(scope,section));",
        )?;
        // Scope by actual UI language and repository settings, without writing URLs
        // or credentials to SQLite. Visibility and enabled flags are applied on read.
        let a = &config.advanced;
        let settings = serde_json::to_vec(&(
            &a.pacman_conf,
            &a.flatpak_installation,
            &a.flatpak_remotes,
            &a.aur_rpc_url,
            &a.repo_overrides,
            crate::i18n::current().code(),
            std::env::consts::ARCH,
        ))
        .expect("serializable catalog settings");
        Ok(Self {
            db,
            scope: Sha256::digest(settings).to_vec(),
        })
    }

    pub fn remember(&mut self, packages: &[Package], section: Option<&str>) {
        if packages.is_empty() {
            return;
        }
        if let Err(e) = self.write(packages, section) {
            tracing::warn!(%e, "could not cache catalog");
        }
    }

    fn write(&mut self, packages: &[Package], section: Option<&str>) -> rusqlite::Result<()> {
        let tx = self.db.transaction()?;
        let mut insert =
            tx.prepare("INSERT OR REPLACE INTO packages VALUES (?1,?2,?3,?4,?5,unixepoch())")?;
        let mut featured = Vec::new();
        for p in packages.iter().take(1000) {
            let mut p = p.clone();
            if !normalize(&mut p) {
                continue;
            }
            let Ok(data) = serde_json::to_vec(&p) else {
                continue;
            };
            if data.len() > MAX_DOCUMENT {
                continue;
            }
            let terms = format!(
                "{}\n{}\n{}\n{}",
                p.id.id,
                p.name,
                p.summary,
                p.categories.join(" ")
            )
            .to_lowercase();
            insert.execute(params![
                self.scope,
                p.id.source.as_str(),
                serde_json::to_string(&p.id).expect("serializable package ID"),
                terms,
                data
            ])?;
            if section.is_some() && featured.len() < 6 && p.id.source == PackageSource::Flatpak {
                featured.push(p);
            }
        }
        drop(insert);
        if let Some(key) = section.filter(|_| !featured.is_empty()) {
            let data = serde_json::to_vec(&featured).expect("serializable packages");
            tx.execute(
                "INSERT OR REPLACE INTO collections VALUES (?1,?2,?3,unixepoch())",
                params![self.scope, key, data],
            )?;
        }
        tx.execute(
            "DELETE FROM packages WHERE saved < unixepoch()-?1",
            [RETAIN],
        )?;
        tx.execute("DELETE FROM packages WHERE rowid IN (SELECT rowid FROM packages ORDER BY saved DESC,rowid DESC LIMIT -1 OFFSET ?1)", [MAX_ROWS])?;
        tx.execute("DELETE FROM collections WHERE saved < unixepoch()-?1 OR rowid IN
                    (SELECT rowid FROM collections ORDER BY saved DESC,rowid DESC LIMIT -1 OFFSET 60)", [RETAIN])?;
        tx.commit()
    }

    pub fn collection(&self, key: &str) -> Option<Collection> {
        let (data, age): (Vec<u8>, i64) = self
            .db
            .query_row(
                "SELECT document,unixepoch()-saved FROM collections
             WHERE scope=?1 AND section=?2 AND length(document)<=?3",
                params![self.scope, key, 6 * MAX_DOCUMENT + 7],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok()?;
        let mut packages: Vec<Package> = serde_json::from_slice(&data).ok()?;
        if !(0..=RETAIN).contains(&age)
            || packages.is_empty()
            || packages.len() > 6
            || !packages
                .iter_mut()
                .all(|p| p.id.source == PackageSource::Flatpak && normalize(p))
        {
            return None;
        }
        Some(Collection {
            packages,
            fresh: age < FRESH,
        })
    }

    pub fn search(&self, source: PackageSource, text: &str) -> Vec<Package> {
        let query = text.trim().to_lowercase();

        let Ok(mut stmt) = self.db.prepare(
            "SELECT document FROM packages WHERE scope=?1 AND source=?2
             AND saved BETWEEN unixepoch()-?3 AND unixepoch() AND length(document)<=?4
             AND instr(terms,?5)>0 ORDER BY instr(terms,?5), saved DESC, rowid DESC LIMIT ?6",
        ) else {
            return Vec::new();
        };
        let Ok(rows) = stmt.query_map(
            params![
                self.scope,
                source.as_str(),
                RETAIN,
                MAX_DOCUMENT,
                query,
                SEARCH_LIMIT
            ],
            |row| row.get::<_, Vec<u8>>(0),
        ) else {
            return Vec::new();
        };
        rows.flatten()
            .filter_map(|bytes| serde_json::from_slice::<Package>(&bytes).ok())
            .filter_map(|mut p| (p.id.source == source && normalize(&mut p)).then_some(p))
            .collect()
    }
}

fn normalize(p: &mut Package) -> bool {
    if crate::assert_safe_package_id(&p.id).is_err() {
        return false;
    }
    match p.id.source {
        PackageSource::Flatpak if p.id.flatpak_ref().is_err() => return false,
        PackageSource::Aur | PackageSource::Pacman if p.id.flatpak.is_some() => return false,
        _ => {}
    }
    if p.id.source == PackageSource::Aur && p.state != InstallState::Available {
        p.version = p.available_version.take().unwrap_or_default();
    }
    p.state = InstallState::Available;
    p.available_version = None;
    p.installed_elsewhere = false;
    p.explicitly_installed = None;
    p.foreign_status = None;
    p.desktop_id = None;
    true
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{FlatpakInstallation, FlatpakRef};

    fn app() -> Package {
        let mut p = Package::stub(
            PackageSource::Flatpak,
            "org.example.App",
            "Example",
            "50%_off",
            "1",
            InstallState::Updatable,
        );
        p.available_version = Some("2".into());
        p.desktop_id = Some("stale.desktop".into());
        p.id.flatpak = Some(FlatpakRef {
            kind: "app".into(),
            arch: "x86_64".into(),
            branch: "stable".into(),
            origin: "flathub".into(),
            installation: FlatpakInstallation::User,
        });
        p
    }
    fn memory() -> Catalog {
        Catalog::at(Path::new(":memory:"), &AppConfig::default()).unwrap()
    }

    #[test]
    fn reopening_preserves_refs_but_not_installed_state_or_repository_changes() {
        let path = std::env::temp_dir().join(format!(
            "tcms-{}-{}.db",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        let mut cfg = AppConfig::default();
        cfg.advanced.flatpak_installation = "user".into();
        let mut other = app();
        other.id.flatpak.as_mut().unwrap().branch = "beta".into();
        let mut cache = Catalog::at(&path, &cfg).unwrap();
        cache.remember(&[app(), other, app()], None);
        drop(cache);
        let cache = Catalog::at(&path, &cfg).unwrap();
        assert_eq!(cache.search(PackageSource::Flatpak, "EXAMPLE").len(), 2);
        assert!(cache.search(PackageSource::Aur, "").is_empty());
        assert!(cache.search(PackageSource::Flatpak, "50%wild").is_empty());
        let hits = cache.search(PackageSource::Flatpak, "%_");
        assert_eq!(hits.len(), 2);
        assert!(hits.iter().all(|p| p.state == InstallState::Available
            && p.desktop_id.is_none()
            && p.available_version.is_none()));
        drop(cache);
        cfg.advanced.flatpak_installation = "system".into();
        assert!(Catalog::at(&path, &cfg)
            .unwrap()
            .search(PackageSource::Flatpak, "")
            .is_empty());
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn stale_collections_expire_and_broken_rows_are_ignored() {
        let mut db = memory();
        db.remember(&[app()], Some("popular"));
        db.remember(&[], Some("popular"));
        assert!(db.collection("popular").unwrap().fresh);
        db.db
            .execute("UPDATE collections SET saved=unixepoch()-?1", [FRESH + 1])
            .unwrap();
        assert!(!db.collection("popular").unwrap().fresh);
        db.db
            .execute("UPDATE collections SET saved=unixepoch()-?1", [RETAIN + 1])
            .unwrap();
        assert!(db.collection("popular").is_none());
        db.db
            .execute("UPDATE packages SET document=x'FF'", [])
            .unwrap();
        assert!(db.search(PackageSource::Flatpak, "").is_empty());
    }

    #[test]
    fn offline_results_are_bounded_and_invalid_identities_are_not_persisted() {
        let mut db = memory();
        let mut invalid = app();
        invalid.id.flatpak = None;
        db.remember(&[invalid], Some("popular"));
        assert!(db.collection("popular").is_none());
        let packages: Vec<_> = (0..400)
            .map(|i| {
                Package::stub(
                    PackageSource::Pacman,
                    &format!("app-{i}"),
                    "Example",
                    "",
                    "1",
                    InstallState::Available,
                )
            })
            .collect();
        db.remember(&packages, None);
        assert_eq!(db.search(PackageSource::Pacman, "").len(), SEARCH_LIMIT);
        assert_eq!(db.search(PackageSource::Pacman, "app-100").len(), 1);
        db.db.execute("UPDATE packages SET saved=0", []).unwrap();
        assert!(db.search(PackageSource::Pacman, "").is_empty());
    }
}
