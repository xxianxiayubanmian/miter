mod cli;
mod dialogs;
mod file_backend;
mod files;
mod model;
mod monitors;
#[cfg_attr(windows, path = "path_command_windows.rs")]
mod path_command;
mod profile;
mod protocol;
mod proxy;
mod settings_view;
#[cfg_attr(windows, path = "terminal_windows.rs")]
mod terminal;
#[cfg_attr(windows, path = "transport_windows.rs")]
mod transport;
mod ui;
mod wallpaper;
#[cfg(windows)]
mod windows_frame;
#[cfg(windows)]
mod windows_typography;
mod workspace;

use gtk::{gio, prelude::*};
use std::{cell::RefCell, rc::Rc};

fn main() -> gtk::glib::ExitCode {
    let args = std::env::args_os().skip(1).collect::<Vec<_>>();
    let helper = match args.first().and_then(|a| a.to_str()) {
        #[cfg(unix)]
        Some("--ssh-askpass") => Some(transport::askpass()),
        Some("--serial") => Some(protocol::serial(&args[1..])),
        #[cfg(unix)]
        Some("--proxy-connect") => Some(proxy::helper(&args[1..])),
        Some("--install-path-command") if args.len() == 1 => Some(path_command::install()),
        Some("--remove-path-command") if args.len() == 1 => Some(path_command::uninstall()),
        _ => None,
    };
    if let Some(result) = helper {
        return match result {
            Ok(()) => gtk::glib::ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("{error:#}");
                gtk::glib::ExitCode::FAILURE
            }
        };
    }
    if !args.is_empty() {
        let cli_args: Vec<String> = args
            .iter()
            .map(|value| value.to_string_lossy().into_owned())
            .collect();
        return match cli::run(&cli_args) {
            Ok(code) => gtk::glib::ExitCode::from(code),
            Err(error) => {
                eprintln!("{error:#}");
                gtk::glib::ExitCode::FAILURE
            }
        };
    }
    #[cfg(windows)]
    {
        windows_frame::configure_gtk();
        windows_typography::configure_gtk();
    }
    let owner = Rc::new(RefCell::new(None::<Rc<workspace::Workspace>>));
    let application =
        gtk::Application::new(Some("org.miter.Miter"), gio::ApplicationFlags::FLAGS_NONE);
    let active = owner.clone();
    application.connect_activate(move |app| {
        if let Some(workspace) = active.borrow().as_ref() {
            workspace.present();
            return;
        }
        match workspace::Workspace::new(app) {
            Ok(workspace) => {
                active.replace(Some(workspace));
            }
            Err(error) => {
                eprintln!("Miter: {error:#}");
                let dialog = gtk::MessageDialog::new(
                    None::<&gtk::Window>,
                    gtk::DialogFlags::MODAL,
                    gtk::MessageType::Error,
                    gtk::ButtonsType::Close,
                    "无法打开 Miter 配置",
                );
                dialog.set_secondary_text(Some(&format!("{error:#}")));
                dialog.run();
                ui::dismiss(&dialog);
                app.quit();
            }
        }
    });
    application.connect_shutdown(move |_| {
        owner.take();
    });
    application.run()
}
