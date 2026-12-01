//! Normal preferences windows have their own GTK display connection. In a
//! Wayland session they never inherit the pin service's XWayland backend.
//! The same executable/UI/configuration is reused; D-Bus coordinates capture.
use crate::{
    infrastructure::{configuration::Configuration, tasks::TaskPool},
    ui::preferences::Preferences,
};
use clivuu_core::{config, i18n::t};
use gtk::{gio, glib, prelude::*};
use std::{cell::RefCell, rc::Rc};

const BUS: &str = "io.github.naerelyth.clivuu.Preferences";
const PATH: &str = "/io/github/naerelyth/clivuu/Preferences";
const INTERFACE: &str = "io.github.naerelyth.clivuu.Preferences1";

pub struct Client(crate::platform::native_ui::WindowClient);
impl Client {
    pub fn new(connection: &gio::DBusConnection) -> Self {
        Self(crate::platform::native_ui::WindowClient::new(
            connection,
            BUS,
            PATH,
            INTERFACE,
            "--preferences",
        ))
    }
    pub async fn command(&self, command: &str) -> Result<(), String> {
        self.0.command(command).await
    }
    pub async fn open(&self) -> Result<(), String> {
        self.0.open("present").await
    }
    pub async fn open_page(&self, page: &str) -> Result<(), String> {
        self.0.open(&format!("present:{page}")).await
    }
}

struct State {
    app: glib::WeakRef<gtk::Application>,
    config: Rc<Configuration>,
    window: RefCell<Option<Rc<Preferences>>>,
}
impl State {
    fn new(app: &gtk::Application) -> Result<Rc<Self>, String> {
        let pool = Rc::new(TaskPool::new(1, 4).map_err(|e| e.to_string())?);
        let values = config::read().map_err(|e| e.to_string())?;
        let config = Configuration::new(values, pool, |e| eprintln!("{e}"))?;
        Ok(Rc::new(Self {
            app: app.downgrade(),
            config,
            window: RefCell::new(None),
        }))
    }
    fn register(
        self: &Rc<Self>,
        connection: &gio::DBusConnection,
    ) -> Result<gio::RegistrationId, String> {
        let info = gio::DBusNodeInfo::for_xml(&format!(
            "<node><interface name='{INTERFACE}'><method name='Command'><arg type='s' direction='in'/></method></interface></node>"
        ))
        .map_err(|e| e.to_string())?
        .lookup_interface(INTERFACE)
        .ok_or_else(|| t("Invalid desktop response"))?;
        let weak = Rc::downgrade(self);
        connection
            .register_object(PATH, &info)
            .method_call(move |_, _, _, _, _, parameters, invocation| {
                let Some(this) = weak.upgrade() else { return };
                let Some(app) = this.app.upgrade() else {
                    return;
                };
                let hold = app.hold();
                let Some((command,)) = parameters.get::<(String,)>() else {
                    invocation.return_dbus_error(
                        &format!("{INTERFACE}.Error"),
                        &t("Invalid desktop response"),
                    );
                    drop(hold);
                    return;
                };
                glib::MainContext::default().spawn_local(async move {
                    match this.command(&command).await {
                        Ok(()) => invocation.return_value(None),
                        Err(e) => invocation.return_dbus_error(&format!("{INTERFACE}.Error"), &e),
                    }
                    drop(hold);
                });
            })
            .build()
            .map_err(|e| e.to_string())
    }
    fn present(self: &Rc<Self>) {
        if self.window.borrow().is_none() {
            let Some(app) = self.app.upgrade() else {
                return;
            };
            let preferences = Preferences::new(
                &app,
                self.config.clone(),
                super::editor_services::color_services(),
            );
            let weak = Rc::downgrade(self);
            preferences.window.connect_close_request(move |_| {
                if let Some(this) = weak.upgrade() {
                    this.window.take();
                    // A close may precede the coalesced write timer. Keep the
                    // process alive until edits are committed to the shared file.
                    if let Some(app) = this.app.upgrade() {
                        let hold = app.hold();
                        glib::MainContext::default().spawn_local(async move {
                            if let Err(e) = this.config.flush().await {
                                eprintln!("{e}");
                            }
                            drop(hold);
                        });
                    }
                }
                glib::Propagation::Proceed
            });
            self.window.replace(Some(preferences));
        }
        if let Some(window) = self.window.borrow().as_ref() {
            window.present();
        }
    }
    async fn command(self: &Rc<Self>, command: &str) -> Result<(), String> {
        if let Some(page) = command.strip_prefix("present:") {
            self.present();
            if let Some(window) = self.window.borrow().as_ref() {
                window.select_page(page);
            }
            return Ok(());
        }
        match command {
            "present" => self.present(),
            "prepare-capture" => {
                if let Some(window) = self.window.borrow().as_ref() {
                    window.dismiss_popovers();
                }
                self.config.flush().await?;
                // Complete popup unmapping before the other process acquires
                // screenshot input. GDK supplies the native display roundtrip.
                if let Some(display) = gtk::gdk::Display::default() {
                    display.sync();
                }
            }
            "close" => {
                let window = self.window.borrow().clone();
                if let Some(window) = window {
                    window.window.close();
                }
                self.config.flush().await?;
            }
            _ => return Err(t("Invalid desktop response")),
        }
        Ok(())
    }
}

pub fn run() -> glib::ExitCode {
    if let Err(e) = crate::platform::native_ui::initialize() {
        eprintln!("{e}");
        return glib::ExitCode::FAILURE;
    }
    let app = gtk::Application::builder().application_id(BUS).build();
    let state: Rc<RefCell<Option<Rc<State>>>> = Rc::new(RefCell::new(None));
    let registration = Rc::new(RefCell::new(None));
    let slot = state.clone();
    let exported = registration.clone();
    app.connect_startup(move |app| {
        let Some(connection) = app.dbus_connection() else {
            app.quit();
            return;
        };
        let setup = State::new(app).and_then(|this| {
            let registration = this.register(&connection)?;
            exported.replace(Some(registration));
            Ok(this)
        });
        match setup {
            Ok(this) => {
                slot.replace(Some(this));
            }
            Err(e) => {
                eprintln!("{e}");
                app.quit();
            }
        }
    });
    let slot = state.clone();
    app.connect_activate(move |_| {
        if let Some(this) = slot.borrow().as_ref() {
            this.present();
        }
    });
    app.connect_shutdown(move |app| {
        if let Some(id) = registration.take()
            && let Some(conn) = app.dbus_connection()
        {
            let _ = conn.unregister_object(id);
        }
        state.take();
    });
    // Role arguments are internal, not GTK command-line options.
    app.run_with_args(&["clivuu-preferences"])
}
