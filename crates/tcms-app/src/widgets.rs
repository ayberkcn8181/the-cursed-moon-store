use std::{path::Path, rc::Rc};

use gtk4::prelude::*;
use gtk4::{Box as GtkBox, Label, ListBox, ListBoxRow, Orientation, PolicyType, ScrolledWindow};
use libadwaita::prelude::*;
use tcms_core::i18n::{t, t_args};
use tcms_core::icons::is_remote_icon;
use tcms_core::{InstallState, Package, PackageAction};

use crate::store::UiBridge;

pub fn package_list(packages: &[Package], bridge: &UiBridge) -> ScrolledWindow {
    let scroll = ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vexpand(true)
        .hexpand(true)
        .build();
    if packages.is_empty() {
        scroll.set_child(Some(
            &libadwaita::StatusPage::builder()
                .icon_name("edit-find-symbolic")
                .title(t("package.none_title"))
                .description(t("package.none_desc"))
                .build(),
        ));
        return scroll;
    }
    let model = gio::ListStore::new::<glib::BoxedAnyObject>();
    let items: Vec<_> = packages
        .iter()
        .cloned()
        .map(glib::BoxedAnyObject::new)
        .collect();
    model.splice(0, 0, &items);
    let factory = gtk4::SignalListItemFactory::new();
    let bridge = bridge.clone();
    factory.connect_bind(move |_, item| {
        let item = item.downcast_ref::<gtk4::ListItem>().unwrap();
        let object = item
            .item()
            .unwrap()
            .downcast::<glib::BoxedAnyObject>()
            .unwrap();
        let package = object.borrow::<Package>();
        let host = ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        host.append(&package_row(&package, &bridge));
        item.set_child(Some(&host));
    });
    factory.connect_unbind(|_, item| {
        item.downcast_ref::<gtk4::ListItem>()
            .unwrap()
            .set_child(None::<&gtk4::Widget>)
    });
    let list = gtk4::ListView::new(Some(gtk4::NoSelection::new(Some(model))), Some(factory));
    list.add_css_class("boxed-list");
    scroll.set_child(Some(&list));
    scroll
}

/// ActionRow labels parse markup; package metadata is always literal text.
pub(crate) fn text_row(title: &str, subtitle: &str) -> libadwaita::ActionRow {
    libadwaita::ActionRow::builder()
        .title(glib::markup_escape_text(title))
        .subtitle(glib::markup_escape_text(subtitle))
        .build()
}

fn package_row(pkg: &Package, bridge: &UiBridge) -> ListBoxRow {
    let version_bit = match (&pkg.available_version, pkg.state) {
        (Some(avail), InstallState::Updatable) => format!("{} → {avail}", pkg.version),
        _ => pkg.version.clone(),
    };
    let source = match &pkg.id.flatpak {
        Some(identity) => format!(
            "{} · {} · {}",
            identity.origin,
            identity.branch,
            identity.installation.label()
        ),
        None => t(pkg.source_i18n_key()),
    };
    let summary = if pkg.summary.chars().count() > 90 {
        let s: String = pkg.summary.chars().take(87).collect();
        format!("{s}…")
    } else {
        pkg.summary.clone()
    };
    let row = text_row(&pkg.name, &format!("{summary}\n{source} · {version_bit}"));
    row.set_activatable(true);

    let icon = load_package_icon(pkg, bridge, 42);
    row.add_prefix(&icon);

    let badge = Label::builder()
        .label(state_label(pkg.state))
        .css_classes(["dim-label", "caption"])
        .build();
    row.add_suffix(&badge);

    if let Some(button) = list_action_button(pkg, bridge) {
        row.add_suffix(&button);
    }

    if pkg.state == InstallState::Updatable && !pkg.installed_elsewhere {
        let remove_btn = gtk4::Button::builder()
            .label(t("action.remove"))
            .valign(gtk4::Align::Center)
            .css_classes(["flat"])
            .build();
        let bridge_rm = bridge.clone();
        let pkg_rm = pkg.clone();
        remove_btn.connect_clicked(move |btn| {
            bridge_rm.run_action(PackageAction::Remove, &pkg_rm, btn);
        });
        row.add_suffix(&remove_btn);
    }

    let bridge_open = bridge.clone();
    let pkg_open = pkg.clone();
    row.connect_activated(move |_| {
        bridge_open.open_package(&pkg_open);
    });

    // ActionRow is already a ListBoxRow; nesting it inside another ListBoxRow
    // prevents the activated signal from firing when the list row is clicked.
    row.upcast()
}

/// Full installed inventories can contain thousands of packages. Keep all
/// records in the model, but construct widgets only as GTK binds visible rows.
pub fn paged_package_list(packages: &[Package], bridge: &UiBridge) -> GtkBox {
    use std::{cell::Cell, rc::Rc};
    use tcms_core::{catalog, PackageSource};
    let root = GtkBox::new(Orientation::Vertical, 8);
    let controls = GtkBox::new(Orientation::Horizontal, 8);
    let source = gtk4::DropDown::from_strings(&[
        &t("catalog.all_sources"),
        &t("source.pacman"),
        &t("source.flatpak"),
        &t("source.aur"),
    ]);
    let previous = gtk4::Button::with_label(&t("catalog.previous"));
    let next = gtk4::Button::with_label(&t("catalog.next"));
    let summary = Label::builder().hexpand(true).build();
    controls.append(&source);
    controls.append(&previous);
    controls.append(&summary);
    controls.append(&next);
    let host = GtkBox::new(Orientation::Vertical, 0);
    host.set_vexpand(true);
    root.append(&controls);
    root.append(&host);
    let packages = packages.to_vec();
    let page = Rc::new(Cell::new(0usize));
    let selected = Rc::new(Cell::new(None));
    let render: Rc<dyn Fn()> = {
        let page = page.clone();
        let selected = selected.clone();
        let host = host.downgrade();
        let previous = previous.downgrade();
        let next = next.downgrade();
        let summary = summary.downgrade();
        let bridge = bridge.clone();
        Rc::new(move || {
            let (Some(host), Some(previous), Some(next), Some(summary)) = (
                host.upgrade(),
                previous.upgrade(),
                next.upgrade(),
                summary.upgrade(),
            ) else {
                return;
            };
            let (visible, current, total) = catalog::page(&packages, selected.get(), page.get());
            page.set(current);
            previous.set_sensitive(current > 0);
            next.set_sensitive((current + 1) * catalog::PAGE_SIZE < total);
            summary.set_text(&format!(
                "{}–{} / {}",
                if total == 0 {
                    0
                } else {
                    current * catalog::PAGE_SIZE + 1
                },
                current * catalog::PAGE_SIZE + visible.len(),
                total
            ));
            while let Some(child) = host.first_child() {
                host.remove(&child);
            }
            host.append(&package_list(&visible, &bridge));
        })
    };
    {
        let render = render.clone();
        let page = page.clone();
        previous.connect_clicked(move |_| {
            page.set(page.get().saturating_sub(1));
            render();
        });
    }
    {
        let render = render.clone();
        let page = page.clone();
        next.connect_clicked(move |_| {
            page.set(page.get() + 1);
            render();
        });
    }
    {
        let render = render.clone();
        source.connect_selected_notify(move |d| {
            selected.set(match d.selected() {
                1 => Some(PackageSource::Pacman),
                2 => Some(PackageSource::Flatpak),
                3 => Some(PackageSource::Aur),
                _ => None,
            });
            page.set(0);
            render();
        });
    }
    render();
    root
}

pub fn installed_package_list(
    packages: &[Package],
    bridge: &UiBridge,
    state: Rc<std::cell::RefCell<tcms_core::inventory::Filter>>,
    largest: Rc<std::cell::Cell<bool>>,
) -> (GtkBox, gio::ListStore) {
    let content = GtkBox::new(Orientation::Vertical, 8);
    let search = gtk4::SearchEntry::builder()
        .placeholder_text(t("installed.search"))
        .hexpand(true)
        .build();
    content.append(&search);
    let model = gio::ListStore::new::<glib::BoxedAnyObject>();
    let items: Vec<_> = packages
        .iter()
        .cloned()
        .map(glib::BoxedAnyObject::new)
        .collect();
    model.splice(0, 0, &items);
    search.set_text(&state.borrow().query);
    let filter_state = state.clone();
    let filter = gtk4::CustomFilter::new(move |object| {
        let p = object
            .downcast_ref::<glib::BoxedAnyObject>()
            .unwrap()
            .borrow::<Package>();
        filter_state.borrow().matches(&p)
    });
    let filtered = gtk4::FilterListModel::new(Some(model.clone()), Some(filter.clone()));
    let search_state = state.clone();
    let search_filter = filter.clone();
    search.connect_search_changed(move |s| {
        search_state.borrow_mut().query = s.text().trim().to_lowercase();
        search_filter.changed(gtk4::FilterChange::Different);
    });
    let controls = gtk4::FlowBox::builder()
        .selection_mode(gtk4::SelectionMode::None)
        .homogeneous(true)
        .max_children_per_line(4)
        .min_children_per_line(1)
        .row_spacing(8)
        .column_spacing(8)
        .build();
    for (field, title, keys) in [
        (
            0,
            "inventory.kind",
            vec![
                "inventory.all",
                "inventory.apps",
                "inventory.explicit",
                "inventory.dependencies",
                "inventory.reason_unknown",
            ],
        ),
        (
            1,
            "inventory.source",
            vec![
                "inventory.all_sources",
                "source.pacman",
                "source.aur",
                "source.local",
                "source.unverified",
                "inventory.flatpak_user",
                "inventory.flatpak_system",
            ],
        ),
        (
            2,
            "inventory.size",
            vec![
                "inventory.any_size",
                "inventory.100m",
                "inventory.1g",
                "inventory.size_unknown",
            ],
        ),
    ] {
        let labels: Vec<_> = keys.into_iter().map(t).collect();
        let refs: Vec<_> = labels.iter().map(String::as_str).collect();
        let dropdown = gtk4::DropDown::from_strings(&refs);
        dropdown.set_tooltip_text(Some(&t(title)));
        dropdown.update_property(&[gtk4::accessible::Property::Label(&t(title))]);
        dropdown.set_selected(match field {
            0 => state.borrow().kind,
            1 => state.borrow().source,
            _ => state.borrow().size,
        });
        let state = state.clone();
        let filter = filter.clone();
        dropdown.connect_selected_notify(move |d| {
            let mut state = state.borrow_mut();
            match field {
                0 => state.kind = d.selected(),
                1 => state.source = d.selected(),
                _ => state.size = d.selected(),
            }
            drop(state);
            filter.changed(gtk4::FilterChange::Different);
        });
        controls.insert(&dropdown, -1);
    }
    let sort_state = largest.clone();
    let sorter = gtk4::CustomSorter::new(move |a, b| {
        let a = a
            .downcast_ref::<glib::BoxedAnyObject>()
            .unwrap()
            .borrow::<Package>();
        let b = b
            .downcast_ref::<glib::BoxedAnyObject>()
            .unwrap()
            .borrow::<Package>();
        match tcms_core::inventory::compare(&a, &b, sort_state.get()) {
            std::cmp::Ordering::Less => gtk4::Ordering::Smaller,
            std::cmp::Ordering::Equal => gtk4::Ordering::Equal,
            std::cmp::Ordering::Greater => gtk4::Ordering::Larger,
        }
    });
    let sorted = gtk4::SortListModel::new(Some(filtered.clone()), Some(sorter.clone()));
    let order =
        gtk4::DropDown::from_strings(&[&t("inventory.name_order"), &t("inventory.size_order")]);
    order.set_selected(u32::from(largest.get()));
    order.set_tooltip_text(Some(&t("inventory.order")));
    order.update_property(&[gtk4::accessible::Property::Label(&t("inventory.order"))]);
    order.connect_selected_notify(move |d| {
        largest.set(d.selected() == 1);
        sorter.changed(gtk4::SorterChange::Different);
    });
    controls.insert(&order, -1);
    content.append(&controls);
    let count = Label::builder()
        .xalign(0.0)
        .css_classes(["dim-label"])
        .build();
    let total = packages.len().to_string();
    count.set_label(&t_args(
        "inventory.count",
        &[
            ("shown", &filtered.n_items().to_string()),
            ("total", &total),
        ],
    ));
    let count_weak = count.downgrade();
    filtered.connect_items_changed(move |model, _, _, _| {
        if let Some(count) = count_weak.upgrade() {
            count.set_label(&t_args(
                "inventory.count",
                &[("shown", &model.n_items().to_string()), ("total", &total)],
            ));
        }
    });
    content.append(&count);
    content.append(
        &Label::builder()
            .label(t("inventory.reason_hint"))
            .xalign(0.0)
            .wrap(true)
            .css_classes(["caption", "dim-label"])
            .build(),
    );
    let factory = gtk4::SignalListItemFactory::new();
    let bridge = bridge.clone();
    factory.connect_bind(move |_, object| {
        let item = object.downcast_ref::<gtk4::ListItem>().unwrap();
        let value = item
            .item()
            .unwrap()
            .downcast::<glib::BoxedAnyObject>()
            .unwrap();
        // An ActionRow needs a ListBox parent for its activation and keyboard
        // behavior. This single-row box lives only while the item is bound.
        let row_host = ListBox::builder()
            .selection_mode(gtk4::SelectionMode::None)
            .build();
        row_host.append(&package_row(&value.borrow::<Package>(), &bridge));
        item.set_activatable(false);
        item.set_child(Some(&row_host));
    });
    factory.connect_unbind(|_, object| {
        object
            .downcast_ref::<gtk4::ListItem>()
            .unwrap()
            .set_child(gtk4::Widget::NONE);
    });
    let list = gtk4::ListView::new(Some(gtk4::NoSelection::new(Some(sorted))), Some(factory));
    list.add_css_class("boxed-list");
    content.append(
        &ScrolledWindow::builder()
            .hscrollbar_policy(PolicyType::Never)
            .vexpand(true)
            .hexpand(true)
            .child(&list)
            .build(),
    );
    content.set_vexpand(true);
    (content, model)
}

/// Actions for Explore / Installed / Updates lists.
/// Install is intentionally omitted here — it only appears next to each
/// repository on the detail page.
pub fn list_action_button(pkg: &Package, bridge: &UiBridge) -> Option<gtk4::Button> {
    if pkg.installed_elsewhere {
        return None;
    }
    match pkg.state {
        InstallState::Available => None,
        InstallState::Installed => Some(action_button(
            PackageAction::Remove,
            t("action.remove"),
            true,
            pkg,
            bridge,
        )),
        InstallState::Updatable => Some(action_button(
            PackageAction::Update,
            t("action.update"),
            false,
            pkg,
            bridge,
        )),
        InstallState::Installing | InstallState::Removing => Some(action_button(
            PackageAction::Install,
            "…".to_string(),
            false,
            pkg,
            bridge,
        )),
    }
}

/// Per-repository action used on the detail page source rows.
pub fn package_action_button(pkg: &Package, bridge: &UiBridge) -> gtk4::Button {
    let source_state = if pkg.installed_elsewhere {
        InstallState::Available
    } else {
        pkg.state
    };
    let (action, label, destructive) = match source_state {
        InstallState::Available => (PackageAction::Install, t("action.install"), false),
        InstallState::Installed => (PackageAction::Remove, t("action.remove"), true),
        InstallState::Updatable => (PackageAction::Update, t("action.update"), false),
        InstallState::Installing | InstallState::Removing => {
            (PackageAction::Install, "…".to_string(), false)
        }
    };
    action_button(action, label, destructive, pkg, bridge)
}

fn action_button(
    action: PackageAction,
    label: String,
    destructive: bool,
    pkg: &Package,
    bridge: &UiBridge,
) -> gtk4::Button {
    let button = gtk4::Button::builder()
        .label(&label)
        .valign(gtk4::Align::Center)
        .build();
    if destructive {
        button.add_css_class("destructive-action");
    } else {
        button.add_css_class("suggested-action");
    }
    button.add_css_class("pill");

    if matches!(pkg.state, InstallState::Installing | InstallState::Removing) || label == "…" {
        button.set_sensitive(false);
    }

    let bridge_btn = bridge.clone();
    let pkg_btn = pkg.clone();
    button.connect_clicked(move |btn| {
        btn.set_sensitive(false);
        bridge_btn.run_action(action, &pkg_btn, btn);
    });
    button
}

pub fn load_package_icon(pkg: &Package, bridge: &UiBridge, pixel_size: i32) -> gtk4::Image {
    let image = gtk4::Image::from_icon_name("application-x-executable");
    if let Some(name) = pkg.icon_name.as_deref() {
        if !is_remote_icon(name) && Path::new(name).exists() {
            image.set_from_file(Some(name));
            image.set_pixel_size(pixel_size);
            return image;
        }
    }
    bridge.icons.bind(pkg, &image, pixel_size);
    image
}

fn state_label(state: InstallState) -> String {
    match state {
        InstallState::Available => t("state.available"),
        InstallState::Installed => t("state.installed"),
        InstallState::Updatable => t("state.updatable"),
        InstallState::Installing => t("state.installing"),
        InstallState::Removing => t("state.removing"),
    }
}

pub fn page_shell(title: &str, child: &impl IsA<gtk4::Widget>) -> GtkBox {
    let page = GtkBox::new(Orientation::Vertical, 12);
    page.set_margin_top(18);
    page.set_margin_bottom(18);
    page.set_margin_start(18);
    page.set_margin_end(18);
    page.set_hexpand(true);
    page.set_vexpand(true);

    let heading = Label::builder()
        .label(title)
        .halign(gtk4::Align::Start)
        .css_classes(["title-1"])
        .build();
    page.append(&heading);
    page.append(child);
    page
}

pub fn featured_view(sections: &[tcms_core::FeaturedSection], bridge: &UiBridge) -> ScrolledWindow {
    let content = GtkBox::new(Orientation::Vertical, 18);
    content.set_hexpand(true);

    if sections.is_empty() {
        let empty = libadwaita::StatusPage::builder()
            .icon_name("emblem-favorite-symbolic")
            .title(t("featured.unavailable"))
            .description(t("featured.empty_desc"))
            .vexpand(true)
            .build();
        content.append(&empty);
    } else {
        for section in sections {
            let heading = Label::builder()
                .label(t(&section.title_key))
                .halign(gtk4::Align::Start)
                .css_classes(["title-2"])
                .build();
            content.append(&heading);

            let list = ListBox::builder()
                .selection_mode(gtk4::SelectionMode::None)
                .css_classes(["boxed-list"])
                .build();
            for pkg in section.packages.iter().take(6) {
                list.append(&package_row(pkg, bridge));
            }
            content.append(&list);
        }
    }

    ScrolledWindow::builder()
        .hscrollbar_policy(PolicyType::Never)
        .vexpand(true)
        .hexpand(true)
        .child(&content)
        .build()
}

/// Keep partial results visible while explaining which source was unavailable.
pub fn append_listing_errors(host: &GtkBox, errors: &[String]) {
    if errors.is_empty() {
        return;
    }
    let label = Label::builder()
        .label(format!(
            "{}\n{}",
            tcms_core::i18n::t("catalog.load_failed"),
            errors.join("\n")
        ))
        .wrap(true)
        .xalign(0.0)
        .selectable(true)
        .css_classes(["error"])
        .build();
    host.append(&label);
    let details = gtk4::Button::with_label(&tcms_core::t("diagnostics.title"));
    details.set_halign(gtk4::Align::Start);
    let errors = errors.join("\n\n");
    details.connect_clicked(move |button| {
        if let Some(window) = button
            .root()
            .and_then(|r| r.downcast::<gtk4::Window>().ok())
        {
            crate::diagnostics::present_error(&window, &errors);
        }
    });
    host.append(&details);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::rc::Rc;
    use std::time::{Duration, Instant};

    fn descendants<T: IsA<gtk4::Widget> + glib::types::StaticType>(root: &gtk4::Widget) -> Vec<T> {
        let mut result = Vec::new();
        let mut child = root.first_child();
        while let Some(widget) = child {
            if let Ok(value) = widget.clone().downcast::<T>() {
                result.push(value);
            }
            result.extend(descendants::<T>(&widget));
            child = widget.next_sibling();
        }
        result
    }

    fn spin_until(predicate: impl Fn() -> bool) {
        let context = glib::MainContext::default();
        let deadline = Instant::now() + Duration::from_secs(5);
        while !predicate() {
            assert!(Instant::now() < deadline, "GTK did not settle");
            for _ in 0..100 {
                if !context.pending() {
                    break;
                }
                context.iteration(false);
            }
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    #[ignore = "requires a display; CI runs this under Xvfb"]
    fn installed_inventory_filters_virtualizes_and_opens_correct_package() {
        libadwaita::init().unwrap();
        let store = crate::store::StoreService::from_config(tcms_core::AppConfig::default());
        let window = gtk4::Window::builder()
            .default_width(800)
            .default_height(600)
            .build();
        let opened = Rc::new(std::cell::RefCell::new(None));
        let opened_callback = opened.clone();
        let bridge = UiBridge {
            icons: crate::icon_loader::IconLoader::new(store.runtime()),
            store,
            toast: libadwaita::ToastOverlay::new(),
            reload: Rc::new(|| {}),
            open_detail: Rc::new(move |package| {
                *opened_callback.borrow_mut() = Some(package.id.id)
            }),
            window: window.clone(),
            busy: Default::default(),
            activity: libadwaita::Banner::new(""),
            transaction_log: gtk4::TextBuffer::new(None),
            pending_transactions: Default::default(),
        };
        let packages: Vec<_> = (0..2000)
            .map(|index| {
                let id = format!("package-{index:05}");
                let mut package = Package::stub(
                    tcms_core::PackageSource::Pacman,
                    &id,
                    &id,
                    "",
                    "1",
                    InstallState::Installed,
                );
                package.explicitly_installed = Some(index % 2 == 0);
                package.size_bytes = Some(index * 1024 * 1024);
                package
            })
            .collect();
        let mut sample = packages[0].clone();
        sample.name = "Foo & Bar".into();
        sample.summary = "Speed & safety <beta>".into();
        let row = package_row(&sample, &bridge);
        let labels = descendants::<gtk4::Label>(row.upcast_ref());
        assert!(labels.iter().any(|l| l.text() == "Foo & Bar"));
        assert!(labels.iter().any(|l| l.text().starts_with(&sample.summary)));

        let (content, base_model) =
            installed_package_list(&packages, &bridge, Default::default(), Default::default());
        let search = content
            .first_child()
            .unwrap()
            .downcast::<gtk4::SearchEntry>()
            .unwrap();
        window.set_child(Some(&content));
        window.present();
        spin_until(|| !descendants::<libadwaita::ActionRow>(content.upcast_ref()).is_empty());
        let list = descendants::<gtk4::ListView>(content.upcast_ref())
            .pop()
            .unwrap();
        assert_eq!(list.model().unwrap().n_items(), 2000);
        assert!(
            descendants::<libadwaita::ActionRow>(content.upcast_ref()).len() < 2000,
            "the full inventory must not allocate a widget for every package"
        );

        search.set_text("PACKAGE-01999");
        search.emit_by_name::<()>("search-changed", &[]);
        spin_until(|| list.model().unwrap().n_items() == 1);
        spin_until(|| {
            descendants::<libadwaita::ActionRow>(content.upcast_ref())
                .iter()
                .any(|row| row.title() == "package-01999")
        });
        let row = descendants::<libadwaita::ActionRow>(content.upcast_ref())
            .into_iter()
            .find(|row| row.title() == "package-01999")
            .unwrap();
        row.emit_by_name::<()>("activated", &[]);
        assert_eq!(opened.borrow().as_deref(), Some("package-01999"));
        search.set_text("does-not-exist");
        search.emit_by_name::<()>("search-changed", &[]);
        assert_eq!(list.model().unwrap().n_items(), 0);
        search.set_text("");
        search.emit_by_name::<()>("search-changed", &[]);
        assert_eq!(list.model().unwrap().n_items(), 2000);
        let controls = descendants::<gtk4::DropDown>(content.upcast_ref());
        assert_eq!(controls.len(), 4);
        controls[0].set_selected(3);
        assert_eq!(list.model().unwrap().n_items(), 1000);
        controls[2].set_selected(2);
        assert_eq!(list.model().unwrap().n_items(), 488);
        controls[3].set_selected(1);
        let first = list
            .model()
            .unwrap()
            .item(0)
            .unwrap()
            .downcast::<glib::BoxedAnyObject>()
            .unwrap();
        assert_eq!(first.borrow::<Package>().id.id, "package-01999");
        controls[1].set_selected(2);
        assert_eq!(list.model().unwrap().n_items(), 0);
        crate::pages::installed::apply_classification(
            &base_model,
            vec![(1999, packages[1999].clone()), (4, packages[4].clone())],
            &["package-01999".to_string()].into_iter().collect(),
        );
        assert_eq!(list.model().unwrap().n_items(), 1);
        controls[1].set_selected(0);
        controls[0].set_selected(0);
        controls[2].set_selected(0);
        assert_eq!(list.model().unwrap().n_items(), 2000);
        window.set_default_size(420, 740);
        spin_until(|| content.width() <= 420);
        assert!(content.measure(gtk4::Orientation::Horizontal, -1).0 <= 420);
        let catalog = package_list(&packages, &bridge);
        window.set_child(Some(&catalog));
        spin_until(|| !descendants::<libadwaita::ActionRow>(catalog.upcast_ref()).is_empty());
        let list = descendants::<gtk4::ListView>(catalog.upcast_ref())
            .pop()
            .unwrap();
        assert_eq!(list.model().unwrap().n_items(), 2000);
        assert!(descendants::<libadwaita::ActionRow>(catalog.upcast_ref()).len() < 500);
        let adjustment = catalog.vadjustment();
        spin_until(|| adjustment.page_size() > 0.0 && adjustment.upper() > adjustment.page_size());
        adjustment.set_value(adjustment.upper() - adjustment.page_size());
        spin_until(|| {
            descendants::<libadwaita::ActionRow>(catalog.upcast_ref())
                .iter()
                .any(|r| r.title() == "package-01999")
        });
        window.set_child(gtk4::Widget::NONE);
        window.close();
    }
}
