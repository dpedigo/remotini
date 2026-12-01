//! Importing and exporting connections, and the actions on one connection in the list.
//!
//! The menus name no file format: the file dialogs' filters do. Another format would be another
//! filter, with the reader or writer picked from the chosen file.

use std::path::Path;
use std::rc::Rc;

use adw::prelude::*;
use gtk::{gio, glib};

use super::ConnectWindow;
use crate::profiles::Saved;
use crate::profiles::rdpfile::{self, Imported};
use crate::ui::remote;

/// The formats connections can be imported from and exported to.
fn file_filters() -> gio::ListStore {
    let filter = gtk::FileFilter::new();
    filter.set_name(Some("Remote Desktop files (.rdp)"));
    filter.add_suffix("rdp");
    filter.add_mime_type("application/x-rdp");
    let filters = gio::ListStore::new::<gtk::FileFilter>();
    filters.append(&filter);
    filters
}

/// What a list row's action does with its connection.
type ConnectionHandler = fn(&Rc<ConnectWindow>, Saved);

impl ConnectWindow {
    /// `win.import`, and the list rows' `win.edit-connection`, `win.export-connection` and
    /// `win.delete-connection`, which take the connection's id.
    pub(super) fn install_connection_actions(self: &Rc<Self>) {
        let import = gio::SimpleAction::new("import", None);
        import.connect_activate(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_, _| this.choose_file_to_import()
        ));
        self.window.add_action(&import);
        let on_connection: [(&str, ConnectionHandler); 3] = [
            ("edit-connection", |this, saved| {
                this.open_form(Some(&saved));
            }),
            ("export-connection", |this, saved| {
                this.export_connection(saved);
            }),
            ("delete-connection", |this, saved| {
                this.confirm_delete(saved);
            }),
        ];
        for (name, handler) in on_connection {
            let action = gio::SimpleAction::new(name, Some(glib::VariantTy::STRING));
            action.connect_activate(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_, id| {
                    let Some(id) = id.and_then(glib::Variant::get::<String>) else {
                        return;
                    };
                    match this.saved_connection(&id) {
                        Some(saved) => handler(&this, saved),
                        None => this.toast("The connection no longer exists"),
                    }
                }
            ));
            self.window.add_action(&action);
        }
    }

    fn saved_connection(&self, id: &str) -> Option<Saved> {
        self.store.as_ref()?.get(id)
    }

    fn choose_file_to_import(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Import Connection")
            .filters(&file_filters())
            .modal(true)
            .build();
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            // Cancelling is an error too; nothing to report then.
            if let Ok(file) = dialog.open_future(Some(&this.window)).await
                && let Some(path) = file.path()
            {
                this.import_file(&path);
            }
        });
    }

    /// Opens the form with the connection from the file at `path`, not yet saved. False, after
    /// telling the user, when the file can't be imported.
    pub(super) fn import_file(self: &Rc<Self>, path: &Path) -> bool {
        match rdpfile::import_file(path, &local_connectors()) {
            Ok(imported) => {
                self.show_imported(&imported);
                true
            }
            Err(error) => {
                tracing::warn!(path = %path.display(), error = %format!("{error:#}"), "importing failed");
                self.toast(&format!("Could not import the file: {error:#}"));
                false
            }
        }
    }

    pub(super) fn show_imported(self: &Rc<Self>, imported: &Imported) {
        self.open_form(None);
        self.fill_rows(&imported.profile);
        if !imported.not_imported.is_empty() {
            self.import_banner.set_title(&format!(
                "Not imported: {}",
                imported.not_imported.join(", ")
            ));
            self.import_banner.set_revealed(true);
        }
        self.toast(&format!(
            "Imported {}. Review it, then save",
            imported.profile.name
        ));
    }

    fn export_connection(self: &Rc<Self>, saved: Saved) {
        let dialog = gtk::FileDialog::builder()
            .title("Export Connection")
            .filters(&file_filters())
            .initial_name(rdpfile::file_name(&saved.profile))
            .modal(true)
            .build();
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            let Ok(file) = dialog.save_future(Some(&this.window)).await else {
                return;
            };
            let Some(path) = file.path() else {
                this.toast("Can only export to a local file");
                return;
            };
            match std::fs::write(&path, rdpfile::export(&saved.profile, &local_connectors())) {
                Ok(()) => this.toast(&format!(
                    "Exported to {}",
                    path.file_name().unwrap_or_default().to_string_lossy()
                )),
                Err(error) => this.toast(&format!("Could not export: {error}")),
            }
        });
    }
}

/// This computer's monitors by connector name, primary first: how `.rdp` monitor numbers are read.
fn local_connectors() -> Vec<String> {
    remote::local_monitors()
        .into_iter()
        .map(|monitor| monitor.connector)
        .collect()
}
