use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Orientation, Spinner};

use tcms_core::i18n::t;
use tcms_core::{ForeignStatus, Package, PackageSource};

use crate::store::{ListKind, UiBridge};
use crate::widgets::{installed_package_list, page_shell};

pub struct InstalledPage {
    pub root: GtkBox,
    list_host: GtkBox,
    bridge: UiBridge,
    filter: std::rc::Rc<std::cell::RefCell<tcms_core::inventory::Filter>>,
    largest_first: std::rc::Rc<std::cell::Cell<bool>>,
    request_id: std::rc::Rc<std::cell::Cell<u64>>,
}

impl InstalledPage {
    pub fn new(bridge: UiBridge) -> Self {
        let list_host = GtkBox::new(Orientation::Vertical, 0);
        list_host.set_hexpand(true);
        list_host.set_vexpand(true);
        let root = page_shell(&t("installed.title"), &list_host);
        let page = Self {
            root,
            list_host,
            bridge,
            filter: Default::default(),
            largest_first: Default::default(),
            request_id: Default::default(),
        };
        page.reload();
        page
    }

    pub fn focus_search(&self) {
        fn focus(widget: &gtk4::Widget) -> bool {
            if let Some(search) = widget.downcast_ref::<gtk4::SearchEntry>() {
                search.grab_focus();
                return true;
            }
            let mut child = widget.first_child();
            while let Some(widget) = child {
                if focus(&widget) {
                    return true;
                }
                child = widget.next_sibling();
            }
            false
        }
        focus(self.list_host.upcast_ref());
    }
    pub fn reload(&self) {
        // Leave the last snapshot visible while reading the local databases.
        if self.list_host.first_child().is_none() {
            let spinner = Spinner::new();
            spinner.set_spinning(true);
            spinner.set_halign(gtk4::Align::Center);
            spinner.set_valign(gtk4::Align::Center);
            spinner.set_vexpand(true);
            self.list_host.append(&spinner);
        }

        let list_host = self.list_host.clone();
        let bridge = self.bridge.clone();
        let filter = self.filter.clone();
        let largest = self.largest_first.clone();
        let request_id = self.request_id.clone();
        let id = request_id.get() + 1;
        request_id.set(id);
        self.bridge
            .store
            .fetch_async(ListKind::Installed, String::new(), move |listing| {
                if request_id.get() != id {
                    return;
                }
                while let Some(child) = list_host.first_child() {
                    list_host.remove(&child);
                }
                crate::widgets::append_listing_errors(&list_host, &listing.errors);
                let packages = listing.packages;
                if packages.is_empty() && !listing.errors.is_empty() {
                    return;
                }
                if packages.is_empty() {
                    let empty = libadwaita::StatusPage::builder()
                        .icon_name("view-grid-symbolic")
                        .title(t("installed.empty_title"))
                        .description(t("installed.empty_desc"))
                        .vexpand(true)
                        .build();
                    list_host.append(&empty);
                } else {
                    let (content, model) =
                        installed_package_list(&packages, &bridge, filter, largest);
                    list_host.append(&content);
                    if !bridge.store.active_config().enable_aur {
                        return;
                    }
                    let foreign: Vec<_> = packages
                        .into_iter()
                        .enumerate()
                        .filter(|(_, p)| p.foreign_status == Some(ForeignStatus::Unverified))
                        .collect();
                    if foreign.is_empty() {
                        return;
                    }
                    let names = foreign.iter().map(|(_, p)| p.id.id.clone()).collect();
                    bridge.store.classify_foreign_async(names, move |result| {
                        if request_id.get() != id {
                            return;
                        }
                        match result {
                            Ok(known) => apply_classification(&model, foreign, &known),
                            Err(error) => {
                                tracing::warn!(%error, "AUR classification unavailable");
                                let hint = gtk4::Label::builder()
                                    .label(t("inventory.aur_offline"))
                                    .xalign(0.0)
                                    .wrap(true)
                                    .css_classes(["dim-label"])
                                    .build();
                                list_host.prepend(&hint);
                            }
                        }
                    });
                }
            });
    }
}

/// Positions refer to the unsorted base model, not the user's filtered view.
pub(crate) fn apply_classification(
    model: &gio::ListStore,
    foreign: Vec<(usize, Package)>,
    known: &std::collections::HashSet<String>,
) {
    for (position, mut package) in foreign {
        if known.contains(&package.id.id) {
            package.id.source = PackageSource::Aur;
            package.foreign_status = Some(ForeignStatus::InAur);
        } else {
            package.foreign_status = Some(ForeignStatus::Local);
        }
        model.splice(position as u32, 1, &[glib::BoxedAnyObject::new(package)]);
    }
}
