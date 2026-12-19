mod compatibility;
mod detail;
mod explore;
pub(crate) mod installed;
mod settings;
mod updates;

pub use compatibility::CompatibilityPage;
pub use detail::push_detail_page;
pub use explore::ExplorePage;
pub use installed::InstalledPage;
pub use settings::SettingsPage;
pub use updates::UpdatesPage;
