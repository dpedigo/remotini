//! Connecting, and the password: asked for when connecting, and saved in the keyring if the user
//! asks for that. The form has no password field; it only shows whether one is saved. Signing in
//! with Microsoft Entra ID needs no password: the session window asks for the browser sign-in.

use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use super::ConnectWindow;
use crate::profiles::secrets::{self, Secret};
use crate::profiles::{Profile, Saved, SignIn, parse_endpoint};
use crate::session::{Authentication, Password};
use crate::ui::keyboard;
use crate::ui::remote::{self, Closed, SessionPlan};
use crate::ui::widgets;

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
    let entry = adw::PasswordEntryRow::builder().title("Password").build();
    let (dialog, list) = widgets::entry_alert(
        &format!("Sign in to {connection}"),
        &notice.map_or_else(|| prompt.clone(), |notice| format!("{notice}\n{prompt}")),
        (CONNECT, "Connect"),
        &entry,
        |text| !text.is_empty(),
    );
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

/// What a session keeps for the saved connection.
enum Keep {
    Nothing,
    /// The password, once the server has accepted it.
    Password(Saved),
    /// Every Entra refresh token, starting from `refresh_token`.
    EntraSignIn {
        saved: Saved,
        refresh_token: Option<Password>,
    },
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
    /// or the prompt, in that order; signing in on the remote login screen or with Entra needs none.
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
        match self.general.sign_in.get() {
            SignIn::Password => {}
            SignIn::LoginScreen => {
                self.start_session(Password::default());
                return;
            }
            SignIn::Entra => {
                self.connect_with_entra();
                return;
            }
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
                Some(id) => match secrets::load(Secret::Password, &id).await {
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
        let mut keep = Keep::Nothing;
        if let Some(saved) = account {
            if answer.remember {
                keep = Keep::Password(saved);
            } else if saved.profile.password_saved {
                self.forget_secret(Secret::Password).await;
            }
        }
        self.start_session_keeping(answer.password, keep);
    }

    async fn remember_password(self: &Rc<Self>, saved: &Saved, password: &Password) {
        match secrets::store(
            Secret::Password,
            &saved.id,
            &saved.profile.name,
            &password.0,
        )
        .await
        {
            Ok(()) => self.set_secret_saved(Secret::Password, true),
            Err(error) => {
                tracing::warn!(%error, "saving the password failed");
                self.toast(&format!("The password was not saved: {error}"));
            }
        }
    }

    /// Removes `secret` of the connection the form shows. False, after telling the user, when it
    /// could not be removed.
    pub(super) async fn forget_secret(self: &Rc<Self>, secret: Secret) -> bool {
        let Some(id) = self.editing.borrow().as_ref().map(|saved| saved.id.clone()) else {
            return false;
        };
        match secrets::forget(secret, &id).await {
            Ok(()) => {
                self.set_secret_saved(secret, false);
                true
            }
            Err(error) => {
                tracing::warn!(%error, ?secret, "removing a saved secret failed");
                self.toast(&format!(
                    "Could not remove the saved {}: {error}",
                    secret.noun()
                ));
                false
            }
        }
    }

    /// Connects with Microsoft Entra ID. With "Stay signed in" on in the form, a saved connection
    /// starts from its saved sign-in, and keeps every new one.
    fn connect_with_entra(self: &Rc<Self>) {
        let Some(saved) = self
            .saved_account()
            .filter(|_| self.read_profile().keeps_sign_in())
        else {
            self.start_session(Password::default());
            return;
        };
        let Some(busy) = self.begin_connecting() else {
            return;
        };
        glib::spawn_future_local(async move {
            let refresh_token = if saved.profile.sign_in_saved {
                match secrets::load(Secret::EntraSignIn, &saved.id).await {
                    Ok(token) => token.map(Password),
                    Err(error) => {
                        tracing::warn!(%error, "reading the saved sign-in failed; signing in in the browser");
                        None
                    }
                }
            } else {
                None
            };
            let keep = Keep::EntraSignIn {
                saved,
                refresh_token,
            };
            busy.0.start_session_keeping(Password::default(), keep);
        });
    }

    /// Saves `refresh_token` as the sign-in of connection `id`, named `name`. The connection's file
    /// then records the sign-in, and "Stay signed in" on even if it was turned on in the form
    /// without saving: a sign-in in the keyring is never left to a connection that doesn't keep it.
    async fn keep_sign_in(self: &Rc<Self>, id: &str, name: &str, refresh_token: &Password) {
        let stored = secrets::store(Secret::EntraSignIn, id, name, &refresh_token.0).await;
        let recorded = self
            .editing
            .borrow()
            .as_ref()
            .is_some_and(|saved| saved.profile.sign_in_saved && saved.profile.stay_signed_in);
        match stored {
            Ok(()) if !recorded => self.update_saved_profile(|profile| {
                profile.set_secret_saved(Secret::EntraSignIn, true);
                profile.stay_signed_in = true;
            }),
            Ok(()) => {}
            Err(error) => {
                tracing::warn!(%error, "saving the sign-in failed");
                self.toast(&format!("The sign-in was not saved: {error}"));
            }
        }
    }

    /// Records whether `secret` is saved in the connection's file.
    fn set_secret_saved(self: &Rc<Self>, secret: Secret, saved_now: bool) {
        self.update_saved_profile(|profile| profile.set_secret_saved(secret, saved_now));
    }

    /// Applies `change` to the saved connection the form edits, and writes its file. Only that
    /// changes: edits in the form that weren't saved stay unsaved.
    fn update_saved_profile(self: &Rc<Self>, change: impl FnOnce(&mut Profile)) {
        let Some(store) = &self.store else {
            return;
        };
        let written = {
            let mut editing = self.editing.borrow_mut();
            let Some(saved) = editing.as_mut() else {
                return;
            };
            change(&mut saved.profile);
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
        self.start_session_keeping(password, Keep::Nothing);
    }

    /// Starts the session, keeping what `keep` says. A password is saved once the server has
    /// accepted it, so a mistyped password is never kept: reusing it on every connect would add
    /// failed logons toward an account lockout. An Entra sign-in starts from the saved refresh
    /// token, if any, and every new one is saved.
    fn start_session_keeping(self: &Rc<Self>, password: Password, keep: Keep) {
        let (pending, keep_sign_in) = match keep {
            Keep::Nothing => (None, None),
            Keep::Password(saved) => (Some((saved, password.clone())), None),
            Keep::EntraSignIn {
                saved,
                refresh_token,
            } => (None, Some((saved, refresh_token))),
        };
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
        let mut params = match profile.connect_params(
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

        // Only Entra keeps a sign-in. Set even if the form changed to another way of signing in
        // while the keyring was read: the session signs in as chosen when Connect was clicked,
        // never with the empty password the other ways would get here.
        let on_sign_in_kept = keep_sign_in.map(|(saved, refresh_token)| {
            params.authentication = Authentication::Entra {
                refresh_token,
                keep: true,
            };
            let this = Rc::clone(self);
            let (id, name) = (saved.id, saved.profile.name);
            Box::new(move |refresh_token: Password| {
                let (this, id, name) = (Rc::clone(&this), id.clone(), name.clone());
                glib::spawn_future_local(async move {
                    this.keep_sign_in(&id, &name, &refresh_token).await;
                });
            }) as Box<dyn Fn(Password)>
        });

        let this = Rc::clone(self);
        let on_closed = move |closed| this.show_again(closed);
        match remote::open(
            &self.app,
            params,
            &plan,
            profile.shortcuts,
            on_connected,
            on_sign_in_kept,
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
