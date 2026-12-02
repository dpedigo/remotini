//! The connect window: the list of saved connections, and the connection form.
//!
//! The window is a navigation view. Its root page lists the saved connections (click to connect,
//! pencil to edit, `+` for a new one). The form page edits one connection, saves it, and connects
//! with what it holds, saved or not. Connecting from the list loads the connection into the form
//! without showing it, so both paths build the session the same way.

mod folders;
mod form;
mod import_export;
mod list;
mod signin;

use std::cell::{Cell, RefCell};
use std::rc::Rc;

use adw::prelude::*;
use gtk::glib;

use self::form::{
    AdvancedRows, DisplayRows, FormMode, GeneralRows, advanced_page, display_page, general_page,
};
use self::list::{ConnectionList, connections_page};
use super::{Password, Target};
use crate::profiles::{ProfileStore, Saved, SignIn};

const LIST_TAG: &str = "connections";
const FORM_TAG: &str = "form";

pub fn present(app: &adw::Application, options: &super::LaunchOptions) {
    let window = ConnectWindow::new(app);
    window.graphics_pipeline.set(!options.classic_graphics);
    window.refresh_list();
    // Signal handlers only hold weak references, so the form's state must be owned by something that
    // lives as long as the window. The window keeps it until it is destroyed, which breaks the cycle.
    let owner = RefCell::new(Some(Rc::clone(&window)));
    window.window.connect_destroy(move |_| drop(owner.take()));

    // A saved connection opens for editing, a .rdp file is imported as a new connection, and a
    // host, or any other option, opens the form to connect once. The other options then override
    // what the form shows, and --connect connects with it.
    let from_command_line = options.username.is_some()
        || options.password.is_some()
        || options.login_screen
        || options.monitors.is_some()
        || options.fullscreen.is_some()
        || !options.share.is_empty();
    let loaded = match &options.target {
        Some(Target::Saved(saved)) => {
            window.open_form(Some(saved));
            true
        }
        Some(Target::File(path)) => window.import_file(path),
        Some(Target::Host(host)) => {
            window.open_once();
            window.general.host.set_text(host);
            true
        }
        None if from_command_line => {
            window.open_once();
            true
        }
        None => true,
    };
    if !loaded {
        // The import failed and said why; there is nothing to apply the options to.
        window.window.present();
        return;
    }
    if let Some(username) = &options.username {
        window.general.username.set_text(username);
    }
    if options.login_screen {
        window
            .general
            .sign_in
            .set_selected(form::sign_in_index(SignIn::LoginScreen));
    }
    if let Some(monitors) = &options.monitors {
        window.show_monitors(monitors);
    }
    if let Some(fullscreen) = options.fullscreen {
        window.display.fullscreen.set_active(fullscreen);
    }
    for folder in &options.share {
        window.advanced.folders.add(folder.clone());
    }

    // Used by the first Connect to this connection instead of asking.
    *window.launch_password.borrow_mut() =
        options.password.clone().map(|password| LaunchPassword {
            connection: window
                .editing
                .borrow()
                .as_ref()
                .map(|saved| saved.id.clone()),
            password,
        });
    window.window.present();
    if options.connect {
        window.attempt_connect();
    }
}

/// A password given on the command line, and the connection it is for: the saved connection named
/// there, or `None` for the form opened to connect once.
struct LaunchPassword {
    connection: Option<String>,
    password: Password,
}

struct ConnectWindow {
    app: adw::Application,
    /// Offer the graphics pipeline; `--classic-graphics` turns it off.
    graphics_pipeline: Cell<bool>,
    window: adw::ApplicationWindow,
    overlay: adw::ToastOverlay,
    nav: adw::NavigationView,
    /// Where saved connections live; `None` without a home directory (nothing can be saved).
    store: Option<ProfileStore>,
    list: ConnectionList,
    form_page: adw::NavigationPage,
    /// What the form is for; decides between its Save and Connect buttons.
    mode: Cell<FormMode>,
    save_button: gtk::Button,
    /// Shown only to connect once.
    connect_button: gtk::Button,
    /// After an import: what the file asked for that Remotini can't do.
    import_banner: adw::Banner,
    /// The form's tabs, reset to General whenever the form opens.
    tabs: adw::ViewStack,
    /// The saved connection the form shows; `None` for a new one.
    editing: RefCell<Option<Saved>>,
    /// Set while a password is looked up or asked for, so a second Connect is ignored.
    connecting: Cell<bool>,
    /// The password from the command line, used once instead of asking. Dropped when the form
    /// loads another connection.
    launch_password: RefCell<Option<LaunchPassword>>,
    general: GeneralRows,
    display: DisplayRows,
    advanced: AdvancedRows,
}

impl ConnectWindow {
    fn new(app: &adw::Application) -> Rc<Self> {
        let (general, general_page) = general_page();
        let (display, display_page) = display_page();
        let (advanced, advanced_page) = advanced_page();
        let (list, list_page, add_buttons, once_buttons) = connections_page();

        let connect_button = gtk::Button::builder()
            .label("Connect")
            .halign(gtk::Align::Center)
            .css_classes(["suggested-action", "pill"])
            .build();
        let save_button = gtk::Button::builder()
            .label("Save")
            .tooltip_text("Save this connection (Ctrl+S)")
            .halign(gtk::Align::Center)
            .css_classes(["suggested-action", "pill"])
            .build();
        // Our own Back, so leaving can ask before changes are lost.
        let back_button = gtk::Button::builder()
            .icon_name("go-previous-symbolic")
            .tooltip_text("Back")
            .build();

        let tabs = adw::ViewStack::new();
        tabs.set_vexpand(true);
        for (name, title, icon, content) in [
            (
                "general",
                "General",
                "network-wired-symbolic",
                &general_page,
            ),
            (
                "display",
                "Display",
                "video-display-symbolic",
                &display_page,
            ),
            (
                "advanced",
                "Advanced",
                "applications-engineering-symbolic",
                &advanced_page,
            ),
        ] {
            tabs.add_titled_with_icon(content, Some(name), title, icon);
        }
        // In the content rather than the header bar, which holds Back and the title.
        let switcher = adw::InlineViewSwitcher::builder()
            .stack(&tabs)
            .halign(gtk::Align::Center)
            .margin_top(6)
            .build();

        // The form's one main action, Save or Connect, stays below the tabs, reachable from every one.
        let content = gtk::Box::builder()
            .orientation(gtk::Orientation::Vertical)
            .spacing(12)
            .margin_bottom(24)
            .build();
        content.append(&switcher);
        content.append(&tabs);
        content.append(&save_button);
        content.append(&connect_button);

        let header = adw::HeaderBar::builder().show_back_button(false).build();
        header.pack_start(&back_button);
        let import_banner = adw::Banner::builder().button_label("Dismiss").build();
        import_banner.connect_button_clicked(|banner| banner.set_revealed(false));
        let toolbar = adw::ToolbarView::new();
        toolbar.add_top_bar(&header);
        toolbar.add_top_bar(&import_banner);
        toolbar.set_content(Some(&content));
        // Not poppable by gestures or shortcuts: leaving goes through `leave_form`.
        let form_page = adw::NavigationPage::builder()
            .title("New connection")
            .tag(FORM_TAG)
            .can_pop(false)
            .child(&toolbar)
            .build();

        let nav = adw::NavigationView::new();
        nav.add(&list_page);
        let overlay = adw::ToastOverlay::new();
        overlay.set_child(Some(&nav));

        let window = adw::ApplicationWindow::builder()
            .application(app)
            .title("Remotini")
            .default_width(460)
            .default_height(640)
            .content(&overlay)
            .build();

        let this = Rc::new(Self {
            app: app.clone(),
            graphics_pipeline: Cell::new(true),
            window,
            overlay,
            nav,
            store: ProfileStore::open_default(),
            list,
            form_page,
            mode: Cell::new(FormMode::Edit),
            save_button,
            connect_button,
            import_banner,
            tabs,
            editing: RefCell::new(None),
            connecting: Cell::new(false),
            launch_password: RefCell::new(None),
            general,
            display,
            advanced,
        });
        this.connect_signals();
        this.connect_choice_signals();
        this.connect_profile_signals(&back_button, &add_buttons, &once_buttons);
        this.track_changes();
        this.install_connection_actions();
        this
    }

    /// Save (button and Ctrl+S), Delete, Forget (the saved password) and the "new connection"
    /// buttons.
    fn connect_profile_signals(
        self: &Rc<Self>,
        back: &gtk::Button,
        add_buttons: &[gtk::Button],
        once_buttons: &[gtk::Button],
    ) {
        self.save_button.connect_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.save()
        ));
        back.connect_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.leave_form()
        ));
        let save_shortcut = gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("<Control>s"),
            Some(gtk::CallbackAction::new(glib::clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    this.save_if_possible();
                    glib::Propagation::Stop
                }
            ))),
        );
        // The page can't be popped by NavigationView's own Escape and Alt+Left, so these go
        // through `leave_form` too.
        let back_shortcut = gtk::Shortcut::new(
            gtk::ShortcutTrigger::parse_string("Escape|<Alt>Left"),
            Some(gtk::CallbackAction::new(glib::clone!(
                #[weak(rename_to = this)]
                self,
                #[upgrade_or]
                glib::Propagation::Proceed,
                move |_, _| {
                    this.leave_form();
                    glib::Propagation::Stop
                }
            ))),
        );
        let controller = gtk::ShortcutController::new();
        controller.set_scope(gtk::ShortcutScope::Managed);
        controller.add_shortcut(save_shortcut);
        controller.add_shortcut(back_shortcut);
        self.form_page.add_controller(controller);

        self.general.delete.connect_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| {
                let editing = this.editing.borrow().clone();
                if let Some(saved) = editing {
                    this.confirm_delete(saved);
                }
            }
        ));
        self.general.forget_password.connect_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| {
                glib::spawn_future_local(async move {
                    if this.forget_password().await {
                        this.toast("The saved password was removed");
                    }
                });
            }
        ));
        for button in add_buttons {
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| this.open_form(None)
            ));
        }
        for button in once_buttons {
            button.connect_clicked(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| this.open_once()
            ));
        }
    }

    /// Ctrl+S and Enter while editing: saves when Save is enabled.
    fn save_if_possible(self: &Rc<Self>) {
        if self.mode.get() == FormMode::Edit && self.save_button.is_sensitive() {
            self.save();
        }
    }

    /// Whether the form page is the one shown.
    fn on_form(&self) -> bool {
        self.nav
            .visible_page()
            .and_then(|page| page.tag())
            .is_some_and(|tag| tag == FORM_TAG)
    }

    /// Whether the connection the form edits has a password in the keyring.
    fn password_saved(&self) -> bool {
        self.editing
            .borrow()
            .as_ref()
            .is_some_and(|saved| saved.profile.password_saved)
    }

    fn toast(&self, message: &str) {
        self.overlay.add_toast(adw::Toast::new(message));
    }

    /// Wires Connect, and Enter in the text rows: it connects when connecting once, and saves when
    /// editing. Handlers hold weak references so the window can be freed.
    fn connect_signals(self: &Rc<Self>) {
        self.connect_button.connect_clicked(glib::clone!(
            #[weak(rename_to = this)]
            self,
            move |_| this.attempt_connect()
        ));
        self.advanced
            .folders
            .add_button
            .connect_clicked(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| this.choose_folders_to_share()
            ));
        for row in [
            &self.general.host,
            &self.general.name,
            &self.general.username,
        ] {
            row.connect_entry_activated(glib::clone!(
                #[weak(rename_to = this)]
                self,
                move |_| match this.mode.get() {
                    FormMode::Once => this.attempt_connect(),
                    FormMode::Edit => this.save_if_possible(),
                }
            ));
        }
    }

    /// Shows `message`, over the form. From the list, that is the form editing the connection
    /// being connected, so the problem can be fixed and saved.
    fn ask_in_form(self: &Rc<Self>, message: &str) {
        if !self.on_form() {
            self.show_form(FormMode::Edit);
        }
        self.toast(message);
    }
}
