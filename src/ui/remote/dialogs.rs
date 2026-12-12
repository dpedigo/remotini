//! The session's dialogs: certificate trust, Microsoft Entra ID sign-in and "Connection ended".
//! Each returns a typed answer, so response ids never leave this file.

use adw::prelude::*;
use gtk::{gio, glib};

use crate::session::{CertificateDecision, CertificateInfo, CertificateTrust, is_entra_redirect};
use crate::ui::widgets;

const CANCEL: &str = "cancel";
const CONTINUE: &str = "continue";
const ONCE: &str = "once";
const TRUST: &str = "trust";
const CLOSE: &str = "close";

/// The trust question for an unverified or changed certificate. Cloning is cheap (a GObject
/// reference), so a clone can close the dialog while [`Self::choose`] waits.
#[derive(Clone)]
pub struct CertificateDialog(adw::AlertDialog);

impl CertificateDialog {
    pub fn new(info: &CertificateInfo) -> Self {
        Self(build_certificate_dialog(info))
    }

    /// Shows the dialog and waits for the answer. Closing it, or [`Self::force_close`], rejects.
    pub async fn choose(&self, parent: Option<&impl IsA<gtk::Widget>>) -> CertificateDecision {
        decision_for(&self.0.clone().choose_future(parent).await)
    }

    pub fn force_close(&self) {
        self.0.force_close();
    }
}

fn decision_for(response: &str) -> CertificateDecision {
    match response {
        ONCE => CertificateDecision::AcceptOnce,
        TRUST => CertificateDecision::AcceptAndRemember,
        _ => CertificateDecision::Reject,
    }
}

/// The Microsoft Entra ID sign-in: opens the sign-in page in the browser and waits. The browser
/// hands the address it ends at to Remotini, and the controller closes the dialog; where it can't,
/// the user pastes that address here. Cloning is cheap, as for [`CertificateDialog`].
#[derive(Clone)]
pub struct EntraSignInDialog {
    dialog: adw::AlertDialog,
    address: adw::EntryRow,
    url: String,
}

impl EntraSignInDialog {
    /// `problem` says why the sign-in is asked again.
    pub fn new(url: String, problem: Option<&str>) -> Self {
        let explanation = "Sign in on the page that opens in your browser. When the browser asks \
             whether to open the link with Remotini, allow it, and this dialog closes by itself.\n\n\
             If nothing happens at the end, copy the address that starts with ms-appx-web:// \
             from the browser's developer tools (Network) and paste it here.";
        let address = adw::EntryRow::builder()
            .title("Address from the browser")
            .build();
        let (dialog, list) = widgets::entry_alert(
            "Sign in with Microsoft Entra ID",
            &problem.map_or_else(
                || explanation.to_owned(),
                |problem| format!("{problem}\n\n{explanation}"),
            ),
            (CONTINUE, "Continue"),
            &address,
            is_entra_redirect,
        );
        let reopen = gtk::Button::builder()
            .label("Open Sign-in Page Again")
            .halign(gtk::Align::Center)
            .css_classes(["pill"])
            .build();
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .build();
        content.append(&list);
        content.append(&reopen);
        dialog.set_extra_child(Some(&content));
        dialog.set_focus(Some(&address));

        // The dialog owns the button: capturing it strongly would keep both alive forever.
        reopen.connect_clicked(glib::clone!(
            #[weak]
            dialog,
            #[strong]
            url,
            move |_| open_page(&url, dialog.root())
        ));
        Self {
            dialog,
            address,
            url,
        }
    }

    /// Opens the page, shows the dialog and waits for the address. `None` when cancelled or
    /// [`Self::force_close`]d.
    pub async fn ask(&self, parent: Option<&impl IsA<gtk::Widget>>) -> Option<String> {
        open_page(&self.url, parent.and_then(WidgetExt::root));
        let response = self.dialog.clone().choose_future(parent);
        (response.await == CONTINUE).then(|| self.address.text().trim().to_owned())
    }

    pub fn force_close(&self) {
        self.dialog.force_close();
    }

    /// Whether `other` is a clone of this dialog.
    pub fn is(&self, other: &Self) -> bool {
        self.dialog == other.dialog
    }
}

/// Opens the Entra sign-in page in the browser, on behalf of `root`'s window.
fn open_page(url: &str, root: Option<gtk::Root>) {
    let window = root.and_then(|root| root.downcast::<gtk::Window>().ok());
    gtk::UriLauncher::new(url).launch(window.as_ref(), None::<&gio::Cancellable>, |result| {
        if let Err(error) = result {
            tracing::warn!(%error, "opening the Entra sign-in page failed");
        }
    });
}

/// Shows why the session ended and waits for the user to dismiss it.
pub async fn session_ended(reason: &str, parent: Option<&impl IsA<gtk::Widget>>) {
    let dialog = adw::AlertDialog::new(Some("Connection ended"), Some(reason));
    dialog.add_response(CLOSE, "Back to Connection");
    dialog.set_default_response(Some(CLOSE));
    dialog.set_close_response(CLOSE);
    dialog.choose_future(parent).await;
}

/// Splits a colon-separated fingerprint into lines of 8 bytes, so it wraps only between bytes and the
/// lines line up for comparison.
fn fingerprint_lines(fingerprint: &str) -> String {
    let bytes: Vec<&str> = fingerprint.split(':').collect();
    bytes
        .chunks(8)
        .map(|line| line.join(":"))
        .collect::<Vec<_>>()
        .join("\n")
}

fn build_certificate_dialog(info: &CertificateInfo) -> adw::AlertDialog {
    let details = format!(
        "Server: {}:{}\nSubject: {}\nIssuer: {}\nValid from: {}\nValid until: {}",
        info.host, info.port, info.subject, info.issuer, info.valid_from, info.valid_until
    );
    let fingerprints = gtk::Label::builder().selectable(true).xalign(0.0).build();
    let mono = |title: &str, value: &str| {
        format!(
            "{title}\n<tt>{}</tt>",
            glib::markup_escape_text(&fingerprint_lines(value))
        )
    };

    let dialog = adw::AlertDialog::builder().build();
    dialog.add_response(CANCEL, "Cancel");
    dialog.add_response(ONCE, "Connect Once");
    match &info.trust {
        CertificateTrust::Unknown => {
            dialog.set_heading(Some("Unverified certificate"));
            dialog.set_body(&format!(
                "The certificate of this server could not be verified. Only continue if you trust the \
                 server and the fingerprint matches.\n\n{details}"
            ));
            fingerprints.set_markup(&mono("SHA-256 fingerprint", &info.sha256));
            dialog.add_response(TRUST, "Trust and Connect");
            dialog.set_response_appearance(TRUST, adw::ResponseAppearance::Suggested);
        }
        CertificateTrust::Changed { previous_sha256 } => {
            dialog.set_heading(Some("Certificate changed"));
            dialog.set_body(&format!(
                "The certificate of this server is different from the one you trusted before. \
                 This can mean the server was reinstalled, but it can also mean someone is \
                 intercepting the connection.\n\n{details}"
            ));
            fingerprints.set_markup(&format!(
                "{}\n\n{}",
                mono("Previous SHA-256 fingerprint", previous_sha256),
                mono("New SHA-256 fingerprint", &info.sha256)
            ));
            dialog.set_response_appearance(ONCE, adw::ResponseAppearance::Destructive);
            dialog.add_response(TRUST, "Trust New Certificate");
            dialog.set_response_appearance(TRUST, adw::ResponseAppearance::Destructive);
        }
    }
    dialog.set_extra_child(Some(&fingerprints));
    dialog.set_default_response(Some(CANCEL));
    dialog.set_close_response(CANCEL);
    dialog
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn responses_map_to_decisions() {
        assert_eq!(decision_for(ONCE), CertificateDecision::AcceptOnce);
        assert_eq!(decision_for(TRUST), CertificateDecision::AcceptAndRemember);
        assert_eq!(decision_for(CANCEL), CertificateDecision::Reject);
        // A dialog closed by force_close answers with an empty id.
        assert_eq!(decision_for(""), CertificateDecision::Reject);
    }
}
