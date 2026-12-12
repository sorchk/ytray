//! The icon of the system tray and its menu.
//!
//! The wording and the order of the entries come from
//! `ytray_core::shell::build_tray_menu`; the core is the only place that
//! knows what the menu says, this file only builds the menu and answers the
//! clicks on it.

use std::sync::Arc;
use std::time::Duration;
use tauri::image::Image;
use tauri::menu::{IsMenuItem, Menu, MenuItem, PredefinedMenuItem};
use tauri::tray::TrayIconBuilder;
use tauri::{AppHandle, Emitter, Manager, Runtime};
use ytray_core::manager::OpenRequest;
use ytray_core::shell::{self, AppState, TrayAction};
use ytray_core::update::UpdateAsset;

/// The event that tells the front end that something happened.
///
/// The front end of this task does not listen to it yet; it is the way the
/// shell talks to the window when there is something to say.
const NOTICE_EVENT: &str = "ytray://notice";

/// The name of the tray window in the configuration.
const MAIN_WINDOW: &str = "main";

/// How long the update check may take before it is given up.
const UPDATE_TIMEOUT: Duration = Duration::from_secs(15);

/// The release that the tray could offer to install.
///
/// The Linux shell does not install a release from the tray: the check of
/// the update tells the user where to download it, and the wording of the
/// core that offers the installation of a known release is not used here.
/// The constant keeps that decision where the menu is built, instead of
/// leaving a parameter behind that is always empty.
const NO_RELEASE_TO_INSTALL: Option<&str> = None;

/// The URL of the manifest that the check of the update reads.
///
/// The published manifest is the default; the state lets a test put a
/// manifest of its own in place of it, so that the check can be exercised
/// without the network and without the published release.
#[derive(Debug, Clone)]
pub(crate) struct ManifestUrl(pub(crate) String);

/// One entry of the tray menu, as the shell builds it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MenuEntry {
    /// The id of the entry, the name of the action of the core.
    pub id: &'static str,
    /// The text of the entry, taken from the core.
    pub label: String,
    /// Whether the entry can be picked.
    pub enabled: bool,
    /// Whether the entry is a separator.
    pub separator: bool,
}

/// The entries of the tray menu, in the order the menu shows them.
///
/// The wording, the order and the state of the entries come from
/// `ytray_core::shell::build_tray_menu`; this function only turns the
/// actions of the core into the ids of the menu items, so that the menu and
/// the handler cannot drift apart.
pub fn menu_entries(launching: bool) -> Vec<MenuEntry> {
    shell::build_tray_menu(launching, NO_RELEASE_TO_INSTALL)
        .into_iter()
        .map(|entry| MenuEntry {
            id: action_id(&entry.action),
            label: entry.label,
            enabled: entry.enabled,
            separator: matches!(entry.action, TrayAction::Separator),
        })
        .collect()
}

/// Build the tray icon and its menu.
///
/// The icon is managed by the application: a tray icon that is dropped takes
/// its place in the system tray with it.
pub fn build_tray<R: Runtime>(app: &AppHandle<R>, launching: bool) -> tauri::Result<()> {
    let entries = menu_entries(launching);
    let mut items: Vec<Box<dyn IsMenuItem<R>>> = Vec::with_capacity(entries.len());
    for entry in entries {
        let item: Box<dyn IsMenuItem<R>> = if entry.separator {
            Box::new(PredefinedMenuItem::separator(app)?)
        } else {
            Box::new(MenuItem::with_id(
                app,
                entry.id,
                entry.label.as_str(),
                entry.enabled,
                None::<&str>,
            )?)
        };
        items.push(item);
    }
    let references: Vec<&dyn IsMenuItem<R>> = items.iter().map(|item| item.as_ref()).collect();
    let menu = Menu::with_items(app, &references)?;
    let icon = TrayIconBuilder::new()
        .icon(tray_icon(app)?)
        .menu(&menu)
        .tooltip(tooltip_text(app))
        .on_menu_event(move |app, event| on_menu_event(app, event.id.as_ref()))
        .build(app)?;
    app.manage(icon);
    Ok(())
}

/// The text the tray shows when the pointer rests on it.
///
/// The name of the product is taken from the configuration of the
/// application, so that the shell does not carry a second copy of it. The
/// name of the package is the fallback for a build without a product name.
pub(crate) fn tooltip_text<R: Runtime>(app: &AppHandle<R>) -> String {
    let name = app
        .config()
        .product_name
        .as_deref()
        .unwrap_or_default()
        .trim();
    if name.is_empty() {
        app.package_info().name.clone()
    } else {
        name.to_string()
    }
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

/// The actions of the tray, in the order of the menu.
///
/// The list holds every action the core knows, so that the reading of an id
/// cannot answer `None` for an entry of the menu.
const ALL_ACTIONS: [TrayAction; 7] = [
    TrayAction::LaunchWithoutProxy,
    TrayAction::LaunchWithProxy,
    TrayAction::ShowManager,
    TrayAction::OpenDiagnostics,
    TrayAction::CheckUpdate,
    TrayAction::Quit,
    TrayAction::Separator,
];

/// The action of a tray entry, read from its id.
///
/// The function is the only place that reads an id, and it reads it out of
/// the table of the core: there is one table of ids, so that the menu and
/// the handler cannot drift apart.
pub(crate) fn action_for_id(id: &str) -> Option<TrayAction> {
    ALL_ACTIONS
        .iter()
        .find(|action| action_id(action) == id)
        .cloned()
}

/// Tell the front end that something happened.
///
/// The name of the event is the one the front end listens to; the message
/// is what it shows. Nothing else happens here: the text of the message is
/// decided by the caller, and a failure to deliver it is written into the
/// log.
pub(crate) fn emit_notice<R: Runtime>(handle: &AppHandle<R>, message: String) {
    if let Err(error) = handle.emit(NOTICE_EVENT, message) {
        if let Some(state) = handle.try_state::<Arc<AppState>>() {
            state.diagnostics.error("tray.update", error.to_string());
        }
    }
}

/// Answer a click on a tray entry.
///
/// The id of the entry is read into an action first; the arms of the
/// dispatch work on the action, so that the spelling of an id is written
/// down in one place only.
pub(crate) fn on_menu_event<R: Runtime>(app: &AppHandle<R>, id: &str) {
    let Some(action) = action_for_id(id) else {
        return;
    };
    match action {
        TrayAction::LaunchWithoutProxy => launch(app, false),
        TrayAction::LaunchWithProxy => launch(app, true),
        TrayAction::ShowManager => show_manager(app),
        TrayAction::OpenDiagnostics => open_diagnostics(app),
        TrayAction::CheckUpdate => check_update(app),
        TrayAction::Quit => app.exit(0),
        TrayAction::Separator => {}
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
/// The check runs in the background, so that the tray stays responsive, and
/// its answer is told to the front end through the notice channel. Nothing is
/// downloaded here: the check only says whether a newer release exists.
fn check_update<R: Runtime>(app: &AppHandle<R>) {
    let Some(state) = app.try_state::<Arc<AppState>>() else {
        return;
    };
    let state = Arc::clone(state.inner());
    let handle = app.clone();
    let url = manifest_url(app);
    tauri::async_runtime::spawn(async move {
        let outcome = match update_client() {
            Ok(client) => ytray_core::update::check_for_update_from(&client, &url, crate::VERSION)
                .await
                .map_err(|error| error.to_string()),
            Err(error) => Err(error.to_string()),
        };
        let message = update_notice_text(outcome, crate::VERSION);
        state.diagnostics.info("tray.update", message.clone());
        emit_notice(&handle, message);
    });
}

/// The URL of the manifest that the check reads.
///
/// The published manifest is the default; the state of the application may
/// hold another one.
fn manifest_url<R: Runtime>(app: &AppHandle<R>) -> String {
    app.try_state::<ManifestUrl>()
        .map(|url| url.0.clone())
        .unwrap_or_else(|| ytray_core::update::MANIFEST_URL.to_string())
}

/// The client of the update check.
///
/// The client gives up after [`UPDATE_TIMEOUT`], so that a host without a
/// network does not wait forever.
fn update_client() -> reqwest::Result<reqwest::Client> {
    reqwest::Client::builder().timeout(UPDATE_TIMEOUT).build()
}

/// The Chinese text the tray tells the front end after an update check.
///
/// * a newer release → the version that was found and the version that runs,
/// * no newer release → the application is up to date,
/// * a failed check → the reason, so that the user knows it was not a
///   statement about the version.
pub fn update_notice_text(
    outcome: Result<Option<UpdateAsset>, String>,
    current_version: &str,
) -> String {
    match outcome {
        Ok(Some(asset)) => match release_version(&asset.filename) {
            Some(version) => {
                format!("发现新版本 {version}（当前 {current_version}），请到发布页下载")
            }
            None => format!("发现新版本（当前 {current_version}），请到发布页下载"),
        },
        Ok(None) => "当前已是最新版本".to_string(),
        Err(reason) => format!("检查更新失败：{reason}"),
    }
}

/// The version of a release, read from the name of its asset.
///
/// The name of the asset is `YTray-<version>-linux-<architecture>.AppImage`;
/// a name of another shape has no version.
fn release_version(filename: &str) -> Option<&str> {
    let rest = filename.strip_prefix("YTray-")?;
    let rest = rest.strip_suffix(".AppImage")?;
    let (version, _architecture) = rest.split_once("-linux-")?;
    Some(version)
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

    /// The version of a release is read from the name of its asset.
    ///
    /// A name of another shape has no version; reading it answers that,
    /// without stopping the application.
    #[test]
    fn the_version_of_a_release_is_read_from_the_name_of_its_asset() {
        assert_eq!(
            release_version("YTray-1.2.3-linux-amd64.AppImage"),
            Some("1.2.3")
        );
        assert_eq!(release_version("YTray-linux-amd64.AppImage"), None);
        assert_eq!(release_version("YTray-1.2.3-linux.AppImage"), None);
        assert_eq!(release_version("not-a-release"), None);
        assert_eq!(release_version(""), None);
    }
}
