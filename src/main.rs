#![windows_subsystem = "windows"]

use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

use tokio::sync::mpsc;
use windows::Win32::Foundation::{CloseHandle, ERROR_ALREADY_EXISTS, GetLastError, HANDLE};
use windows::Win32::System::Threading::CreateMutexW;
use windows::core::w;

use obs_windows_virtual_desktop::config::{self, AppConfig};
use obs_windows_virtual_desktop::controller::{self, UiSnapshot};
use obs_windows_virtual_desktop::desktop;
use obs_windows_virtual_desktop::obs;
use obs_windows_virtual_desktop::tray::TrayHost;

struct SingleInstanceGuard(HANDLE);

impl SingleInstanceGuard {
    fn acquire() -> Option<Self> {
        let handle =
            unsafe { CreateMutexW(None, false, w!("Local\\ObsWindowsVirtualDesktopSingleton")) }
                .ok()?;
        let last_err = unsafe { GetLastError() };
        if last_err == ERROR_ALREADY_EXISTS {
            unsafe {
                let _ = CloseHandle(handle);
            }
            return None;
        }
        Some(Self(handle))
    }
}

impl Drop for SingleInstanceGuard {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

fn resolve_config_path() -> PathBuf {
    let mut args = std::env::args_os().skip(1);
    while let Some(arg) = args.next() {
        if arg == "--config"
            && let Some(path) = args.next()
        {
            return PathBuf::from(path);
        }
    }
    config::default_config_path()
}

fn main() {
    let Some(_instance_guard) = SingleInstanceGuard::acquire() else {
        return;
    };

    let config_path = resolve_config_path();
    let (cfg, initial_config_error) = match config::load_or_create(&config_path) {
        Ok(loaded) => (loaded, None),
        Err(err) => (AppConfig::default(), Some(err)),
    };

    let (desktop_tx, desktop_rx) = mpsc::unbounded_channel();
    let (obs_cmd_tx, obs_cmd_rx) = mpsc::unbounded_channel();
    let (obs_event_tx, obs_event_rx) = mpsc::unbounded_channel();
    let (ui_cmd_tx, ui_cmd_rx) = mpsc::unbounded_channel();

    let ui_snapshot = Arc::new(Mutex::new(UiSnapshot::from_config(
        &cfg,
        initial_config_error.clone(),
    )));
    let safety_poll_unblurred = Arc::new(AtomicBool::new(false));

    let Ok(mut desktop_watcher) =
        desktop::spawn_watcher(desktop_tx, Arc::clone(&safety_poll_unblurred))
    else {
        return;
    };

    let refresh_desktops = desktop_watcher.refresh_notifier();
    let wake_desktops = desktop_watcher.wake_notifier();

    let Ok(tray) = TrayHost::create(
        config_path.clone(),
        Arc::clone(&ui_snapshot),
        ui_cmd_tx.clone(),
        refresh_desktops,
    ) else {
        desktop_watcher.stop();
        return;
    };

    let notify_ui = tray.state_notifier();
    let quit_ui = tray.quit_notifier();

    let tokio_thread = thread::Builder::new()
        .name("obs-controller-rt".to_string())
        .spawn(move || {
            let Ok(rt) = tokio::runtime::Builder::new_current_thread()
                .enable_io()
                .enable_time()
                .build()
            else {
                quit_ui();
                return;
            };

            rt.block_on(async move {
                let obs_handle = tokio::spawn(obs::run_obs_worker(
                    cfg.obs.clone(),
                    obs_cmd_rx,
                    obs_event_tx,
                ));

                controller::run_controller(
                    config_path,
                    cfg,
                    initial_config_error,
                    desktop_rx,
                    obs_event_rx,
                    obs_cmd_tx,
                    ui_cmd_rx,
                    ui_snapshot,
                    safety_poll_unblurred,
                    wake_desktops,
                    notify_ui,
                    quit_ui,
                )
                .await;

                // Allow ShutdownBlur (300ms) + WebSocket close (250ms) to finish cleanly.
                let _ = tokio::time::timeout(Duration::from_millis(750), obs_handle).await;
            });
        });

    tray.run_message_loop();

    desktop_watcher.stop();
    if let Ok(handle) = tokio_thread {
        let _ = handle.join();
    }
}
