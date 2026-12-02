//! The "Shared folders" group of the connection form: local folders the remote computer sees as
//! drives.

use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::rc::{Rc, Weak};

use adw::prelude::*;
use gtk::{gio, glib};

use super::ConnectWindow;
use crate::session::{SharedFolder, check_shared_path};
use crate::ui::widgets::activatable_row;

/// One row per shared folder, then "Add folder".
pub(super) struct FolderRows {
    pub(super) group: adw::PreferencesGroup,
    add_row: adw::ActionRow,
    pub(super) add_button: gtk::Button,
    rows: RefCell<Vec<(SharedFolder, adw::ActionRow)>>,
    /// Called when the user adds or removes a folder (not when [`Self::show`] fills the rows).
    changed: RefCell<Option<Rc<dyn Fn()>>>,
}

impl FolderRows {
    pub(super) fn new() -> Rc<Self> {
        let group = adw::PreferencesGroup::builder()
            .title("Shared folders")
            .description("The remote computer sees each folder as a drive")
            .build();
        let add_button = icon_button("list-add-symbolic", "Add folder");
        let add_row = activatable_row("Add folder", "", &add_button);
        add_row.add_suffix(&add_button);
        group.add(&add_row);
        Rc::new(Self {
            group,
            add_row,
            add_button,
            rows: RefCell::default(),
            changed: RefCell::default(),
        })
    }

    pub(super) fn set_changed(&self, changed: Rc<dyn Fn()>) {
        *self.changed.borrow_mut() = Some(changed);
    }

    /// Replaces the rows with `folders`.
    pub(super) fn show(self: &Rc<Self>, folders: &[SharedFolder]) {
        for (_, row) in self.rows.take() {
            self.group.remove(&row);
        }
        for folder in folders {
            self.push(folder.clone());
        }
    }

    pub(super) fn read(&self) -> Vec<SharedFolder> {
        self.rows
            .borrow()
            .iter()
            .map(|(folder, _)| folder.clone())
            .collect()
    }

    /// Shares `path` under its own name, made unique, unless it is already shared.
    pub(super) fn add(self: &Rc<Self>, path: PathBuf) {
        let name = {
            let rows = self.rows.borrow();
            if rows.iter().any(|(folder, _)| folder.path == path) {
                return;
            }
            let taken: HashSet<String> = rows
                .iter()
                .map(|(folder, _)| folder.name.to_lowercase())
                .collect();
            unique_name(&base_name(&path), &taken)
        };
        self.push(SharedFolder { name, path });
        self.notify_changed();
    }

    fn remove(&self, row: &adw::ActionRow) {
        self.rows.borrow_mut().retain(|(_, r)| r != row);
        self.group.remove(row);
        self.notify_changed();
    }

    /// Adds the row for `folder` above "Add folder".
    fn push(self: &Rc<Self>, folder: SharedFolder) {
        let row = adw::ActionRow::builder()
            .use_markup(false)
            .title(&folder.name)
            .subtitle(display_path(&folder.path))
            .build();
        let remove = icon_button("list-remove-symbolic", "Stop sharing");
        remove.update_property(&[gtk::accessible::Property::Label(&format!(
            "Stop sharing {}",
            folder.name
        ))]);
        let weak: Weak<Self> = Rc::downgrade(self);
        let weak_row = row.downgrade();
        remove.connect_clicked(move |_| {
            if let (Some(this), Some(row)) = (weak.upgrade(), weak_row.upgrade()) {
                this.remove(&row);
            }
        });
        row.add_suffix(&remove);
        self.group.remove(&self.add_row);
        self.group.add(&row);
        self.group.add(&self.add_row);
        self.rows.borrow_mut().push((folder, row));
    }

    fn notify_changed(&self) {
        let changed = self.changed.borrow().clone();
        if let Some(changed) = changed {
            changed();
        }
    }
}

impl ConnectWindow {
    /// Asks for folders to share and adds them.
    pub(super) fn choose_folders_to_share(self: &Rc<Self>) {
        let dialog = gtk::FileDialog::builder()
            .title("Share Folders")
            .accept_label("Share")
            .modal(true)
            .build();
        let this = Rc::clone(self);
        glib::spawn_future_local(async move {
            // Cancelling is an error too; nothing to report then.
            let Ok(chosen) = dialog
                .select_multiple_folders_future(Some(&this.window))
                .await
            else {
                return;
            };
            for file in chosen.iter::<gio::File>().flatten() {
                let Some(path) = file.path() else {
                    this.toast("Can only share local folders");
                    continue;
                };
                match check_shared_path(&path) {
                    Ok(()) => this.advanced.folders.add(path),
                    Err(message) => this.toast(&message),
                }
            }
        });
    }
}

/// A flat icon button for the end of a row.
fn icon_button(icon: &str, tooltip: &str) -> gtk::Button {
    gtk::Button::builder()
        .icon_name(icon)
        .tooltip_text(tooltip)
        .valign(gtk::Align::Center)
        .css_classes(["flat"])
        .build()
}

/// The folder's own name, or "Folder" for the root.
fn base_name(path: &Path) -> String {
    path.file_name()
        .map(|name| name.to_string_lossy().into_owned())
        .filter(|name| !name.trim().is_empty())
        .unwrap_or_else(|| "Folder".to_owned())
}

/// `name`, or `name 2`, `name 3`… if another folder has it already. `taken` holds the other
/// names in lower case: Windows ignores case.
fn unique_name(name: &str, taken: &HashSet<String>) -> String {
    let is_taken = |candidate: &str| taken.contains(&candidate.to_lowercase());
    if !is_taken(name) {
        return name.to_owned();
    }
    (2..)
        .map(|n| format!("{name} {n}"))
        .find(|candidate| !is_taken(candidate))
        .expect("an unused number")
}

/// `path` with the home folder shown as `~`.
fn display_path(path: &Path) -> String {
    let home = glib::home_dir();
    match path.strip_prefix(&home) {
        Ok(rest) if rest.as_os_str().is_empty() => "~".to_owned(),
        Ok(rest) => format!("~/{}", rest.display()),
        Err(_) => path.display().to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_are_made_unique_ignoring_case() {
        let taken = HashSet::from(["documents".to_owned(), "documents 2".to_owned()]);
        assert_eq!(unique_name("Music", &taken), "Music");
        assert_eq!(unique_name("DOCUMENTS", &taken), "DOCUMENTS 3");
    }

    #[test]
    fn base_name_of_the_root() {
        assert_eq!(base_name(Path::new("/")), "Folder");
        assert_eq!(base_name(Path::new("/home/a/Scans")), "Scans");
    }
}
