mod adblock;
mod extensions;
pub mod nav;
mod oneko;
mod privacy;
pub mod storage;
mod tabs;
mod tunnel;
mod update_apply;
mod updater;

use serde::Serialize;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc,
};
use tauri::{Manager, WebviewUrl, WindowEvent};
use url::Url;

async fn run_exit_cleanup_with_timeout<T>(
    duration: std::time::Duration,
    cleanup: impl std::future::Future<Output = T>,
) -> Result<T, tokio::time::error::Elapsed> {
    tokio::time::timeout(duration, cleanup).await
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct PageStatus {
    adblock: adblock::AdblockStatus,
    oneko: oneko::OnekoSettings,
    bookmarked: bool,
}

#[tauri::command]
async fn page_status(
    url: String,
    adblock: tauri::State<'_, adblock::AdblockService>,
    storage: tauri::State<'_, storage::StorageService>,
) -> Result<PageStatus, String> {
    let parsed_url = Url::parse(&url).ok();
    let host = parsed_url
        .as_ref()
        .and_then(Url::host_str)
        .unwrap_or_default()
        .to_string();
    let adblock_status = adblock.status(&host)?;
    let oneko_host = if host.is_empty() { None } else { Some(host) };
    let oneko_settings = oneko::settings_for_host(oneko_host, storage.inner()).await?;
    let bookmarked = if parsed_url
        .as_ref()
        .map_or(false, |url| matches!(url.scheme(), "http" | "https"))
    {
        let bookmark_url = url;
        storage
            .with_connection(move |connection| storage::is_bookmarked(connection, &bookmark_url))
            .await?
    } else {
        false
    };

    Ok(PageStatus {
        adblock: adblock_status,
        oneko: oneko_settings,
        bookmarked,
    })
}

pub fn run() {
    let app = tauri::Builder::default()
        .manage(tabs::BrowserState::default())
        .manage(tabs::BrowserWindowStates::default())
        .manage(privacy::PrivacyService::default())
        .plugin(tauri_plugin_dialog::init())
        .plugin(tauri_plugin_opener::init())
        .on_window_event(|window, event| {
            if matches!(event, WindowEvent::Destroyed) && window.label() != "main" {
                window
                    .app_handle()
                    .state::<tabs::BrowserWindowStates>()
                    .remove(window.label());
            }
        })
        .setup(|app| {
            let tunnel_runtime = tauri::async_runtime::block_on(tunnel::TunnelRuntime::start())?;
            app.manage(tunnel_runtime);
            let proxy_url = app
                .state::<tunnel::TunnelRuntime>()
                .proxy_url()
                .map_err(std::io::Error::other)?;
            let window =
                WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
                    .title("Eefi Browser")
                    .inner_size(1180.0, 780.0)
                    .min_inner_size(760.0, 540.0)
                    .proxy_url(proxy_url)
                    .build()?;
            let adblock_service = adblock::AdblockService::new();
            let adblock_directory = app.path().app_data_dir()?.join("adblock");
            app.manage(adblock_service.clone());
            let database_path = app.path().app_data_dir()?.join("eefi-browser.sqlite3");
            let storage_service = storage::StorageService::new(database_path);
            app.manage(storage_service.clone());
            let privacy = app.state::<privacy::PrivacyService>().inner().clone();
            tauri::async_runtime::block_on(privacy::ensure_preferences_loaded(
                &storage_service,
                &privacy,
            ))
            .map_err(std::io::Error::other)?;
            adblock::start_filter_updates(adblock_service, adblock_directory, storage_service);
            let download_directory = app.path().download_dir()?;
            std::fs::create_dir_all(&download_directory)?;
            app.manage(storage::DownloadLocation::new(download_directory));
            app.manage(storage::DownloadRuntime::default());
            let main_webview = app
                .get_webview("main")
                .ok_or("main browser webview is missing")?;
            tabs::attach_tunnel_proxy_auth(app.handle(), &main_webview)
                .map_err(std::io::Error::other)?;
            main_webview.eval(&format!(
                "window.__eefiOnekoBrowserUi=true;{}",
                oneko::initialization_script()
            ))?;
            let state = app.state::<tabs::BrowserState>().inner().clone();
            let app_handle = app.handle().clone();
            let storage = app.state::<storage::StorageService>().inner().clone();
            let download_location = app.state::<storage::DownloadLocation>().inner().clone();
            let adblock = app.state::<adblock::AdblockService>().inner().clone();
            let tab_sleep_policy = tabs::TabSleepPolicy::default();
            app.manage(tab_sleep_policy.clone());
            tabs::start_tab_sleep_monitor(
                app.handle().clone(),
                state.clone(),
                app.state::<tabs::BrowserWindowStates>().inner().clone(),
                storage.clone(),
                adblock.clone(),
                tab_sleep_policy,
            );
            let initial_tab = tabs::TabInfo {
                id: "1".to_string(),
                title: "New tab".to_string(),
                url: "about:blank".to_string(),
                group_id: None,
                sleeping: false,
            };
            state
                .initialize(initial_tab, Vec::new())
                .map_err(std::io::Error::other)?;
            let initial_url = "about:blank"
                .parse()
                .map_err(|error| format!("invalid initial webview URL: {error}"))?;
            let builder = tabs::page_builder(
                app_handle.clone(),
                state.clone(),
                storage,
                download_location,
                "1".to_string(),
                WebviewUrl::External(initial_url),
            )
            .map_err(std::io::Error::other)?;
            window.as_ref().window().add_child(
                builder,
                tauri::LogicalPosition::new(0.0, 128.0),
                tauri::LogicalSize::new(1180.0, 652.0),
            )?;
            let initial_page = app
                .get_webview("page-1")
                .ok_or("initial page webview was not registered")?;
            tabs::attach_tunnel_proxy_auth(app.handle(), &initial_page)
                .map_err(std::io::Error::other)?;
            adblock::attach_to_webview(&initial_page, adblock, privacy)
                .map_err(std::io::Error::other)?;
            tabs::attach_url_history_tracking(app_handle, &initial_page, state)
                .map_err(std::io::Error::other)?;
            tabs::attach_download_tracking(app.handle(), &initial_page)
                .map_err(std::io::Error::other)?;
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            tabs::list_tabs,
            tabs::active_tab_id,
            tunnel::tunnel_status,
            tunnel::tunnel_wireguard_config_validate,
            tunnel::tunnel_wireguard_connect,
            tunnel::tunnel_disconnect,
            tabs::toggle_page_devtools,
            tabs::open_page_print_dialog,
            tabs::toggle_reader_mode,
            tabs::open_find_bar,
            tabs::find_in_page,
            tabs::open_reopen_closed_tab,
            tabs::resolve_download_save_path,
            tabs::toggle_devtools,
            tabs::print_page,
            tabs::save_page_as_pdf,
            tabs::browser_window_mode,
            tabs::open_browser_window,
            tabs::open_private_window,
            tabs::detach_tab_to_new_window,
            tabs::restore_session,
            tabs::set_page_content_visible,
            tabs::create_tab,
            tabs::close_tab,
            tabs::reopen_closed_tab,
            tabs::activate_tab,
            tabs::reorder_tabs,
            tabs::tab_groups_list,
            tabs::tab_group_create,
            tabs::tab_group_update,
            tabs::tab_group_assign,
            tabs::tab_group_delete,
            tabs::navigate,
            tabs::go_back,
            tabs::go_forward,
            tabs::reload,
            tabs::hard_reload,
            tabs::stop,
            tabs::go_home,
            tabs::resize_active_view,
            tabs::tab_sleep_timeout_get,
            tabs::tab_sleep_timeout_set,
            page_status,
            adblock::adblock_status,
            adblock::adblock_set_enabled,
            adblock::adblock_set_site_allowed,
            adblock::adblock_get_custom_filters,
            adblock::adblock_set_custom_filters,
            privacy::privacy_status,
            privacy::privacy_site_permissions,
            privacy::privacy_set_site_permission,
            privacy::privacy_set_https_only,
            privacy::privacy_set_block_third_party_cookies,
            privacy::privacy_set_clear_cookies_on_exit,
            privacy::privacy_clear_cookies_and_cache,
            storage::bookmarks_list,
            storage::bookmark_folders,
            storage::bookmark_create,
            storage::bookmark_update,
            storage::bookmark_delete,
            storage::bookmark_folder_create,
            storage::bookmark_folder_delete,
            storage::bookmark_is_saved,
            storage::bookmark_import,
            storage::history_list,
            storage::omnibox_suggestions,
            storage::history_clear_before,
            storage::history_delete_site,
            storage::history_clear,
            storage::downloads_list,
            storage::downloads_progress,
            storage::downloads_clear,
            storage::downloads_recover,
            storage::download_control,
            storage::download_open,
            storage::download_reveal,
            storage::download_directory,
            storage::set_download_directory,
            storage::download_ask_where_to_save,
            storage::set_download_ask_where_to_save,
            extensions::user_scripts_list,
            extensions::user_scripts_save,
            extensions::user_scripts_set_enabled,
            extensions::user_scripts_delete,
            updater::updater_settings_get,
            updater::updater_settings_set,
            updater::updater_current_version,
            updater::updater_check,
            updater::updater_install,
            oneko::oneko_settings_get,
            oneko::oneko_settings_set,
            oneko::oneko_toggle,
            oneko::oneko_site_visibility_set
        ])
        .build(tauri::generate_context!())
        .expect("error while building Eefi Browser");
    let exit_cleanup_started = Arc::new(AtomicBool::new(false));
    let exit_cleanup_finished = Arc::new(AtomicBool::new(false));
    app.run(move |app_handle, event| {
        if let tauri::RunEvent::ExitRequested { api, .. } = event {
            if exit_cleanup_finished.load(Ordering::Acquire) {
                return;
            }
            let privacy = app_handle
                .state::<privacy::PrivacyService>()
                .inner()
                .clone();
            api.prevent_exit();
            if exit_cleanup_started.swap(true, Ordering::AcqRel) {
                return;
            }
            let app_handle = app_handle.clone();
            let storage = app_handle
                .state::<storage::StorageService>()
                .inner()
                .clone();
            let cleanup_finished = exit_cleanup_finished.clone();
            tauri::async_runtime::spawn(async move {
                if let Err(error) = app_handle.state::<tunnel::TunnelRuntime>().shutdown().await {
                    eprintln!("could not stop browser tunnel proxy: {error}");
                }
                match run_exit_cleanup_with_timeout(std::time::Duration::from_secs(5), async {
                    match tabs::flush_session_on_exit(&app_handle).await {
                        Ok(()) => {}
                        Err(error) => {
                            eprintln!("could not flush browser session on exit: {error}")
                        }
                    }
                    match privacy::ensure_preferences_loaded(&storage, &privacy).await {
                        Ok(()) if privacy.clear_cookies_on_exit() => {
                            match app_handle.get_webview("main") {
                                Some(webview) => {
                                    if let Err(error) =
                                        privacy::clear_profile_data(webview, true, true).await
                                    {
                                        eprintln!("could not clear browsing data on exit: {error}");
                                    }
                                }
                                None => eprintln!(
                                    "could not clear browsing data on exit: main webview missing"
                                ),
                            }
                        }
                        Ok(()) => {}
                        Err(error) => {
                            eprintln!("could not load exit privacy settings: {error}")
                        }
                    }
                })
                .await
                {
                    Ok(()) => {}
                    Err(_) => eprintln!("timed out browser exit cleanup"),
                }
                cleanup_finished.store(true, Ordering::Release);
                app_handle.exit(0);
            });
        }
    });
}

pub fn run_update_helper() -> bool {
    update_apply::run_if_requested()
}

#[cfg(test)]
mod tests {
    use super::run_exit_cleanup_with_timeout;
    use std::time::Duration;

    #[test]
    fn exit_cleanup_timeout_bounds_the_whole_cleanup() {
        let completed = tauri::async_runtime::block_on(run_exit_cleanup_with_timeout(
            Duration::from_millis(10),
            async {
                futures_util::future::pending::<()>().await;
            },
        ));
        assert!(completed.is_err());

        let completed = tauri::async_runtime::block_on(run_exit_cleanup_with_timeout(
            Duration::from_secs(1),
            async { 42 },
        ));
        assert_eq!(completed.expect("cleanup completed"), 42);
    }
}
