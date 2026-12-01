//! The root page: the saved connections.

use std::cell::RefCell;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::{ConnectWindow, LIST_TAG};
use crate::profiles::{ProfileStore, Saved};
use crate::ui::widgets::activatable_row;

/// The root page: saved connections, or an empty state.
pub(super) struct ConnectionList {
    /// Shows `"empty"` or `"list"`.
    stack: gtk::Stack,
    group: adw::PreferencesGroup,
    rows: RefCell<Vec<adw::ActionRow>>,
}

/// The connections page, its "new connection" buttons (header and empty state) and its "connect
/// once" buttons (below the list and in the empty state).
pub(super) fn connections_page() -> (
    ConnectionList,
    adw::NavigationPage,
    [gtk::Button; 2],
    [gtk::Button; 2],
) {
    let add = gtk::Button::builder()
        .icon_name("list-add-symbolic")
        .tooltip_text("New connection")
        .build();
    let menu = gio::Menu::new();
    menu.append(Some("Import"), Some("win.import"));
    let menu_button = gtk::MenuButton::builder()
        .icon_name("open-menu-symbolic")
        .tooltip_text("Main menu")
        .menu_model(&menu)
        .primary(true)
        .build();
    let header = adw::HeaderBar::new();
    header.pack_start(&add);
    header.pack_end(&menu_button);

    let once = |css: &[&str]| {
        gtk::Button::builder()
            .label("Connect once")
            .halign(gtk::Align::Center)
            .css_classes(css)
            .build()
    };
    let empty_add = gtk::Button::builder()
        .label("New connection")
        .halign(gtk::Align::Center)
        .css_classes(["suggested-action", "pill"])
        .build();
    let empty_once = once(&["pill"]);
    let empty_buttons = gtk::Box::builder()
        .orientation(gtk::Orientation::Vertical)
        .spacing(12)
        .halign(gtk::Align::Center)
        .build();
    empty_buttons.append(&empty_add);
    empty_buttons.append(&empty_once);
    let empty = adw::StatusPage::builder()
        .icon_name("network-server-symbolic")
        .title("No saved connections")
        .description("Saved connections appear here, ready to connect with one click")
        .child(&empty_buttons)
        .build();

    let group = adw::PreferencesGroup::new();
    let list_once = once(&["pill"]);
    let once_group = adw::PreferencesGroup::new();
    once_group.add(&list_once);
    let list_page = adw::PreferencesPage::new();
    list_page.add(&group);
    list_page.add(&once_group);

    let stack = gtk::Stack::new();
    stack.add_named(&empty, Some("empty"));
    stack.add_named(&list_page, Some("list"));

    let toolbar = adw::ToolbarView::new();
    toolbar.add_top_bar(&header);
    toolbar.set_content(Some(&stack));
    let page = adw::NavigationPage::builder()
        .title("Connections")
        .tag(LIST_TAG)
        .child(&toolbar)
        .build();
    let list = ConnectionList {
        stack,
        group,
        rows: RefCell::new(Vec::new()),
    };
    (list, page, [add, empty_add], [list_once, empty_once])
}

/// The "⋮" menu of a connection's row: Edit, Export and Delete, as window actions that take the
/// connection's id.
fn connection_menu(saved: &Saved) -> gtk::MenuButton {
    let item = |label: &str, action: &str| {
        let item = gio::MenuItem::new(Some(label), None);
        item.set_action_and_target_value(Some(action), Some(&saved.id.to_variant()));
        item
    };
    let menu = gio::Menu::new();
    menu.append_item(&item("Edit", "win.edit-connection"));
    menu.append_item(&item("Export", "win.export-connection"));
    let danger = gio::Menu::new();
    danger.append_item(&item("Delete", "win.delete-connection"));
    menu.append_section(None, &danger);
    let button = gtk::MenuButton::builder()
        .icon_name("view-more-symbolic")
        .tooltip_text("More")
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .menu_model(&menu)
        .build();
    // Every row has one; say which connection it is for.
    button.update_property(&[gtk::accessible::Property::Label(&format!(
        "More for {}",
        saved.profile.name
    ))]);
    button
}

impl ConnectWindow {
    /// Rebuilds the list of saved connections from disk.
    pub(super) fn refresh_list(self: &Rc<Self>) {
        for row in self.list.rows.borrow_mut().drain(..) {
            self.list.group.remove(&row);
        }
        let saved = self
            .store
            .as_ref()
            .map(ProfileStore::list)
            .unwrap_or_default();
        self.list
            .stack
            .set_visible_child_name(if saved.is_empty() { "empty" } else { "list" });
        let mut rows = self.list.rows.borrow_mut();
        for entry in saved {
            // Also what a click anywhere on the row presses, so assistive tools see the action.
            let connect = gtk::Button::builder()
                .label("Connect")
                .valign(gtk::Align::Center)
                .css_classes(["flat"])
                .build();
            let row = activatable_row(&entry.profile.name, &entry.profile.summary(), &connect);
            let more = connection_menu(&entry);
            row.add_suffix(&connect);
            row.add_suffix(&more);
            connect.connect_clicked(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| this.connect_saved(&entry)
            ));
            self.list.group.add(&row);
            rows.push(row);
        }
    }

    /// Connects with a saved connection, straight from the list.
    pub(super) fn connect_saved(self: &Rc<Self>, saved: &Saved) {
        self.load_into_form(Some(saved));
        self.attempt_connect();
    }
}
