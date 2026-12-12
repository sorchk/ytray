//! The icon of the system tray and its menu.
//!
//! The wording and the order of the entries come from
//! `ytray_core::shell::build_tray_menu`; the core is the only place that
//! knows what the menu says, this file only builds the menu and answers the
//! clicks on it.

use std::sync::Arc;
use tauri::image::Image;
use tauri::menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::{TrayIcon, TrayIconBuilder};
use tauri::{AppHandle, Emitter, Manager, Runtime};
use ytray_core::manager::OpenRequest;
use ytray_core::shell::{self, AppState, TrayAction};

/// The event that tells the front end that something happened.
///
/// The front end of this task does not listen to it yet; it is the way the
/// shell talks to the window when there is something to say.
const NOTICE_EVENT: &str = "ytray://notice";

/// The name of the tray window in the configuration.
const MAIN_WINDOW: &str = "main";

/// Build the tray icon and its menu.
///
/// The icon is managed by the application: a tray icon that is dropped takes
/// its place in the system tray with it.
pub fn build_tray<R: Runtime>(
    app: &AppHandle<R>,
    launching: bool,
    update_available: Option<&str>,
) -> tauri::Result<()> {
    let entries = shell::build_tray_menu(launching, update_available);
    let mut items: Vec<Box<dyn IsMenuItem<R>>> = Vec::with_capacity(entries.len());
    for entry in entries {
        let item: Box<dyn IsMenuItem<R>> = match entry.action {
            TrayAction::Separator => Box::new(PredefinedMenuItem::separator(app)?),
            action => Box::new(MenuItem::with_id(
                app,
                action_id(&action),
                entry.label.as_str(),
                entry.enabled,
                None::<&str>,
            )?),
        };
        items.push(item);
    }
    let references: Vec<&dyn IsMenuItem<R>> = items.iter().map(|item| item.as_ref()).collect();
    let menu = Menu::with_items(app, &references)?;
    let icon = TrayIconBuilder::new()
        .icon(tray_icon(app)?)
        .menu(&menu)
        .tooltip("YTray")
        .on_menu_event(move |app, event| on_menu_event(app, event.id.as_ref()))
        .build(app)?;
    app.manage(icon);
    Ok(())
}

/// The icon of the tray.
///
/// The icon of the application is read from the file that the bundle uses;
/// when that file cannot be read, the icon of the window is the fallback.
fn tray_icon<'a, R: Runtime>(app: &'a AppHandle<R>) -> tauri::Result<Image<'a>> {
    match Image::from_bytes(include_bytes!("../icons/icon.png")) {
        Ok(icon) => Ok(icon),
        Err(_) => app
            .default_window_icon()
            .cloned()
            .ok_or_else(|| tauri::Error::AssetNotFound("the icon of the application".to_string())),
    }
}

/// The id of a tray entry.
///
/// The id is the name of the variant of `shell::TrayAction`, so that the
/// menu and the handler cannot drift apart.
fn action_id(action: &TrayAction) -> &'static str {
    match action {
        TrayAction::LaunchWithoutProxy => "LaunchWithoutProxy",
        TrayAction::LaunchWithProxy => "LaunchWithProxy",
        TrayAction::ShowManager => "ShowManager",
        TrayAction::OpenDiagnostics => "OpenDiagnostics",
        TrayAction::CheckUpdate => "CheckUpdate",
        TrayAction::Quit => "Quit",
        TrayAction::Separator => "Separator",
    }
}

/// Answer a click on a tray entry.
fn on_menu_event<R: Runtime>(app: &AppHandle<R>, id: &str) {
    match id {
        "LaunchWithoutProxy" => launch(app, false),
        "LaunchWithProxy" => launch(app, true),
        "ShowManager" => show_manager(app),
        "OpenDiagnostics" => open_diagnostics(app),
        "CheckUpdate" => check_update(app),
        "Quit" => app.exit(0),
        _ => {}
    }
}

/// Start a browser, with or without the configured proxy.
fn launch<R: Runtime>(app: &AppHandle<R>, use_proxy: bool) {
    let state = app.state::<Arc<AppState>>();
    let state = Arc::clone(state.inner());
    tauri::async_runtime::spawn(async move {
        let request = OpenRequest {
            use_proxy,
            ..OpenRequest::default()
        };
        match shell::open_instance(&state, request).await {
            Ok(outcome) => state.diagnostics.info(
                "tray.launch",
                format!(
                    "the instance {} is {}",
                    outcome.instance.id, outcome.launch_status
                ),
            ),
            Err(error) => state.diagnostics.error("tray.launch", error.to_string()),
        }
    });
}

/// Show the window that holds the instances.
fn show_manager<R: Runtime>(app: &AppHandle<R>) {
    let Some(window) = app.get_webview_window(MAIN_WINDOW) else {
        return;
    };
    if let Err(error) = window.unminimize() {
        app.state::<Arc<AppState>>()
            .diagnostics
            .error("tray.window", error.to_string());
    }
    if let Err(error) = window.show() {
        app.state::<Arc<AppState>>()
            .diagnostics
            .error("tray.window", error.to_string());
    }
    if let Err(error) = window.set_focus() {
        app.state::<Arc<AppState>>()
            .diagnostics
            .error("tray.window", error.to_string());
    }
}

/// Open the directory that holds the diagnostic logs.
fn open_diagnostics<R: Runtime>(app: &AppHandle<R>) {
    let state = app.state::<Arc<AppState>>();
    let directory = state.paths.logs_dir.clone();
    match std::process::Command::new("xdg-open")
        .arg(&directory)
        .spawn()
    {
        Ok(_) => {}
        Err(error) => state
            .diagnostics
            .error("tray.diagnostics", error.to_string()),
    }
}

/// Look for an update of the application.
///
/// The updater is a task of its own; until it is there the entry only says
/// that it is not there yet.
fn check_update<R: Runtime>(app: &AppHandle<R>) {
    let message = "the update check is not implemented yet";
    let state = app.state::<Arc<AppState>>();
    state.diagnostics.info("tray.update", message);
    if let Err(error) = app.emit(NOTICE_EVENT, message) {
        state.diagnostics.error("tray.update", error.to_string());
    }
    if let Some(icon) = app.try_state::<TrayIcon<R>>() {
        if let Err(error) = icon.set_tooltip(Some("YTray（更新检查尚未实现）")) {
            state.diagnostics.error("tray.update", error.to_string());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every entry of the menu has its own id, and the id is the name of the
    /// variant of the action, so that the handler and the menu agree.
    #[test]
    fn the_menu_entries_have_the_names_of_their_actions() {
        let entries = shell::build_tray_menu(false, None);
        let mut ids: Vec<&str> = Vec::new();
        for entry in entries {
            let id = action_id(&entry.action);
            assert!(!id.is_empty());
            assert!(!ids.contains(&id), "the id {id} is used twice");
            ids.push(id);
        }
        assert_eq!(ids.len(), 7);
    }
}
