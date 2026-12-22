//! Builders that carry a rule which is easy to forget.

use std::cell::RefCell;
use std::rc::Rc;
use std::time::Duration;

use adw::prelude::*;
use gtk::glib;

/// An alert that asks for one entry: Cancel, and `confirm` (its response id and label), which is
/// the default and is enabled only while `valid` accepts the entry's text. Enter in `entry`
/// confirms. `entry` is in the returned boxed list; the caller adds the list to the dialog (as its
/// extra child, or inside it) and focuses `entry`. Cancel's response id is `"cancel"`.
pub fn entry_alert(
    heading: &str,
    body: &str,
    (confirm, label): (&'static str, &str),
    entry: &impl IsA<adw::EntryRow>,
    valid: impl Fn(&str) -> bool + 'static,
) -> (adw::AlertDialog, gtk::ListBox) {
    const CANCEL: &str = "cancel";
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .close_response(CANCEL)
        .default_response(confirm)
        .build();
    dialog.add_responses(&[(CANCEL, "Cancel"), (confirm, label)]);
    dialog.set_response_appearance(confirm, adw::ResponseAppearance::Suggested);
    dialog.set_response_enabled(confirm, false);

    let entry = entry.upcast_ref::<adw::EntryRow>();
    entry.set_activates_default(true);
    entry.connect_changed(glib::clone!(
        #[weak]
        dialog,
        move |entry| dialog.set_response_enabled(confirm, valid(&entry.text()))
    ));
    let list = boxed_list();
    list.append(entry);
    (dialog, list)
}

/// An empty list in the style of a preferences group.
pub fn boxed_list() -> gtk::ListBox {
    gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build()
}

/// A row that `button` activates: clicking anywhere on the row presses it. The caller adds
/// `button` to the row (as a suffix).
///
/// `AdwActionRow` has no AT-SPI action of its own, so assistive tools and UI tests can only
/// activate a row through a real button. `title` and `subtitle` are plain text.
pub fn activatable_row(title: &str, subtitle: &str, button: &gtk::Button) -> adw::ActionRow {
    adw::ActionRow::builder()
        .use_markup(false)
        .title(title)
        .subtitle(subtitle)
        .activatable_widget(button)
        .build()
}

/// Asks `heading` with `body`: Escape and the default answer `keep`, the other answer `destroy`,
/// styled as destructive. True when `destroy` was chosen.
pub async fn confirm_destructive(
    parent: &impl IsA<gtk::Widget>,
    heading: &str,
    body: &str,
    keep: &str,
    destroy: &str,
) -> bool {
    const KEEP: &str = "keep";
    const DESTROY: &str = "destroy";
    let dialog = adw::AlertDialog::builder()
        .heading(heading)
        .body(body)
        .close_response(KEEP)
        .default_response(KEEP)
        .build();
    dialog.add_responses(&[(KEEP, keep), (DESTROY, destroy)]);
    dialog.set_response_appearance(DESTROY, adw::ResponseAppearance::Destructive);
    dialog.choose_future(Some(parent)).await == DESTROY
}

/// A GLib timer that can be cancelled and restarted. It forgets its source as soon as the source
/// ends, so cancelling never removes a source GLib has already freed (which panics).
#[derive(Debug, Default, Clone)]
pub struct Timer(Rc<RefCell<Option<glib::SourceId>>>);

impl Timer {
    /// Runs `f` once after `delay`, replacing any pending run.
    pub fn start_once(&self, delay: Duration, f: impl FnOnce() + 'static) {
        self.cancel();
        let slot = Rc::clone(&self.0);
        let id = glib::timeout_add_local_once(delay, move || {
            slot.take();
            f();
        });
        *self.0.borrow_mut() = Some(id);
    }

    /// Runs `f` every `interval` until it returns [`glib::ControlFlow::Break`], replacing any
    /// pending run.
    pub fn start_every(
        &self,
        interval: Duration,
        mut f: impl FnMut() -> glib::ControlFlow + 'static,
    ) {
        self.cancel();
        let slot = Rc::clone(&self.0);
        let id = glib::timeout_add_local(interval, move || {
            let flow = f();
            if flow.is_break() {
                slot.take();
            }
            flow
        });
        *self.0.borrow_mut() = Some(id);
    }

    pub fn cancel(&self) {
        if let Some(id) = self.0.take() {
            id.remove();
        }
    }

    pub fn is_pending(&self) -> bool {
        self.0.borrow().is_some()
    }
}
