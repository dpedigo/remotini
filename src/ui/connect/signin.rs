//! Connecting, and the password: asked for when connecting, and saved in the keyring if the user
//! asks for that. The form has no password field; it only shows whether one is saved.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::ConnectWindow;
use crate::profiles::{Saved, SignIn, parse_endpoint, secrets};
use crate::session::Password;
use crate::ui::keyboard;
use crate::ui::remote::{self, Closed, SessionPlan};

const CANCEL: &str = "cancel";
const CONNECT: &str = "connect";

/// The password prompt's answer.
struct Answer {
    password: Password,
    remember: bool,
}

/// Asks for `username`'s password to sign in to `connection`. `notice` says why it is asked
/// (again). `remember` offers "Remember password", checked or not; `None` leaves it out, for a
/// connection that isn't saved. `None` when cancelled.
async fn ask_password(
    parent: &adw::ApplicationWindow,
    connection: &str,
    username: &str,
    notice: Option<&str>,
    remember: Option<bool>,
) -> Option<Answer> {
    let prompt = format!("Enter the password for {username}.");
    let dialog = adw::AlertDialog::builder()
        .heading(format!("Sign in to {connection}"))
        .body(notice.map_or_else(|| prompt.clone(), |notice| format!("{notice}\n{prompt}")))
        .close_response(CANCEL)
        .default_response(CONNECT)
        .build();
    dialog.add_responses(&[(CANCEL, "Cancel"), (CONNECT, "Connect")]);
    dialog.set_response_appearance(CONNECT, adw::ResponseAppearance::Suggested);
    dialog.set_response_enabled(CONNECT, false);

    // Enter in the entry activates the default response, Connect.
    let entry = adw::PasswordEntryRow::builder()
        .title("Password")
        .activates_default(true)
        .build();
    entry.connect_changed(glib::clone!(
        #[weak]
        dialog,
        move |entry| dialog.set_response_enabled(CONNECT, !entry.text().is_empty())
    ));
    let list = gtk::ListBox::builder()
        .selection_mode(gtk::SelectionMode::None)
        .css_classes(["boxed-list"])
        .build();
    list.append(&entry);
    // A switch row, not a check button: GTK gives check buttons no action assistive tools can use.
    let remember = remember.map(|active| {
        let row = adw::SwitchRow::builder()
            .title("Remember password")
            .active(active)
            .build();
        list.append(&row);
        row
    });
    dialog.set_extra_child(Some(&list));
    dialog.set_focus(Some(&entry));

    let response = dialog.clone().choose_future(Some(parent)).await;
    (response == CONNECT).then(|| Answer {
        password: Password(entry.text().to_string()),
        remember: remember.is_some_and(|row| row.is_active()),
    })
}

/// Marks the window as connecting until dropped, so a second Connect is ignored meanwhile.
struct Connecting(Rc<ConnectWindow>);

impl Drop for Connecting {
    fn drop(&mut self) {
        self.0.connecting.set(false);
    }
}

impl ConnectWindow {
    /// The saved connection the form shows, if the form still signs in to its account. Launch
    /// options can change the host or user name, and the saved password belongs to the saved
    /// account only.
    fn saved_account(&self) -> Option<Saved> {
        let profile = self.read_profile();
        self.editing
            .borrow()
            .as_ref()
            .filter(|saved| saved.profile.same_account(&profile))
            .cloned()
    }

    /// `None` while already connecting.
    fn begin_connecting(self: &Rc<Self>) -> Option<Connecting> {
        (!self.connecting.replace(true)).then(|| Connecting(Rc::clone(self)))
    }

    /// Connects with what the form holds. The password comes from the command line, the keyring,
    /// or the prompt, in that order; signing in on the remote login screen needs none.
    pub(super) fn attempt_connect(self: &Rc<Self>) {
        if self.connecting.get() {
            return;
        }
        if !keyboard::is_ready() {
            // The connection names the keyboard layout, which GDK knows only once the
            // compositor's keymap arrives, just after launch.
            let Some(busy) = self.begin_connecting() else {
                return;
            };
            let this = Rc::clone(self);
            glib::spawn_future_local(async move {
                keyboard::ready().await;
                drop(busy);
                this.attempt_connect();
            });
            return;
        }
        if let Err(message) = parse_endpoint(&self.general.host.text()) {
            self.ask_in_form(message);
            return;
        }
        if self.general.sign_in.get() == SignIn::LoginScreen {
            self.start_session(Password::default());
            return;
        }
        if self.general.username.text().trim().is_empty() {
            self.ask_in_form("Enter a user name to sign in with");
            self.general.username.grab_focus();
            return;
        }
        if let Some(launch) = self.launch_password.take() {
            self.start_session(launch.password);
            return;
        }
        let saved_id = self
            .saved_account()
            .filter(|saved| saved.profile.password_saved)
            .map(|saved| saved.id);
        let Some(busy) = self.begin_connecting() else {
            return;
        };
        glib::spawn_future_local(async move {
            let this = &busy.0;
            let notice = match saved_id {
                None => None,
                Some(id) => match secrets::load(&id).await {
                    Ok(Some(password)) => {
                        this.start_session(Password(password));
                        return;
                    }
                    Ok(None) => Some("No saved password was found.".to_owned()),
                    Err(error) => {
                        tracing::warn!(%error, "reading the saved password failed");
                        Some(format!("Could not read the saved password: {error}."))
                    }
                },
            };
            this.ask_and_connect(notice.as_deref()).await;
        });
    }

    /// Asks for the password and connects with it, saving or forgetting it as the user chose.
    async fn ask_and_connect(self: &Rc<Self>, notice: Option<&str>) {
        let profile = self.read_profile();
        let account = self.saved_account();
        let remember = account
            .as_ref()
            .filter(|_| self.store.is_some())
            .map(|saved| saved.profile.password_saved);
        let Some(answer) = ask_password(
            &self.window,
            &profile.name,
            &profile.username,
            notice,
            remember,
        )
        .await
        else {
            return;
        };
        let mut remember = None;
        if let Some(saved) = account {
            if answer.remember {
                remember = Some(saved);
            } else if saved.profile.password_saved {
                self.forget_password().await;
            }
        }
        self.start_session_remembering(answer.password, remember);
    }

    async fn remember_password(self: &Rc<Self>, saved: &Saved, password: &Password) {
        match secrets::store(&saved.id, &saved.profile.name, &password.0).await {
            Ok(()) => self.set_password_saved(true),
            Err(error) => {
                tracing::warn!(%error, "saving the password failed");
                self.toast(&format!("The password was not saved: {error}"));
            }
        }
    }

    /// Removes the saved password of the connection the form shows. False, after telling the user,
    /// when it could not be removed.
    pub(super) async fn forget_password(self: &Rc<Self>) -> bool {
        let Some(id) = self.editing.borrow().as_ref().map(|saved| saved.id.clone()) else {
            return false;
        };
        match secrets::forget(&id).await {
            Ok(()) => {
                self.set_password_saved(false);
                true
            }
            Err(error) => {
                tracing::warn!(%error, "removing the saved password failed");
                self.toast(&format!("Could not remove the saved password: {error}"));
                false
            }
        }
    }

    /// Records whether a password is saved in the connection's file. Only that changes: edits in
    /// the form that weren't saved stay unsaved.
    fn set_password_saved(self: &Rc<Self>, password_saved: bool) {
        let Some(store) = &self.store else {
            return;
        };
        let written = {
            let mut editing = self.editing.borrow_mut();
            let Some(saved) = editing.as_mut() else {
                return;
            };
            saved.profile.password_saved = password_saved;
            store.save(Some(&saved.id), &saved.profile)
        };
        if let Err(error) = written {
            tracing::error!(error = %format!("{error:#}"), "updating a connection failed");
            self.toast(&format!("Could not update the connection: {error}"));
        }
        self.update_sign_in_rows();
        self.refresh_list();
    }

    fn start_session(self: &Rc<Self>, password: Password) {
        self.start_session_remembering(password, None);
    }

    /// Starts the session, and saves `password` for `remember` once the server has accepted it, so a
    /// mistyped password is never kept: reusing it on every connect would add failed logons
    /// toward an account lockout.
    fn start_session_remembering(self: &Rc<Self>, password: Password, remember: Option<Saved>) {
        let pending = remember.map(|saved| (saved, password.clone()));
        let this = Rc::clone(self);
        let on_connected = move || {
            if let Some((saved, password)) = pending {
                glib::spawn_future_local(async move {
                    this.remember_password(&saved, &password).await;
                });
            }
        };
        let profile = self.read_profile();
        let plan = SessionPlan::new(&profile.monitors, profile.fullscreen);
        let params = match profile.connect_params(
            password,
            &plan.display,
            self.graphics_pipeline.get(),
            keyboard::layout_name(),
        ) {
            Ok(params) => params,
            Err(message) => {
                self.ask_in_form(message);
                return;
            }
        };

        let this = Rc::clone(self);
        let on_closed = move |closed| this.show_again(closed);
        match remote::open(
            &self.app,
            params,
            &plan,
            profile.shortcuts,
            on_connected,
            on_closed,
        ) {
            Ok(()) => self.window.set_visible(false),
            Err(error) => {
                tracing::error!(%error, "failed to start the session");
                self.toast(&format!("Could not start the session: {error}"));
            }
        }
    }

    /// Returns to the window after a session. A rejected password is asked for again.
    fn show_again(self: &Rc<Self>, closed: Closed) {
        self.window.present();
        if closed == Closed::CredentialsRejected
            && let Some(busy) = self.begin_connecting()
        {
            glib::spawn_future_local(async move {
                busy.0
                    .ask_and_connect(Some("The user name or password was not accepted."))
                    .await;
            });
        }
    }
}
