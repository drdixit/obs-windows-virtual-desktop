use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::time::{Instant, sleep_until};

use crate::config::{self, AppConfig};
use crate::desktop::{DesktopEntry, DesktopSnapshot, normalize_guid};
use crate::obs::{ObsCommand, ObsEvent, ObsStatus};

/// Effective privacy / blur state shown in the tray UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BlurState {
    Blurred,
    Exposed,
    UnknownBlurred,
    Paused,
}

impl BlurState {
    pub fn label(self) -> &'static str {
        match self {
            BlurState::Blurred => "Protected (Blur Visible)",
            BlurState::Exposed => "Live (Target Desktop Active)",
            BlurState::UnknownBlurred => "Protected (Desktop Unknown)",
            BlurState::Paused => "Paused (Automation Disabled)",
        }
    }
}

/// Thread-safe read-only snapshot rendered by the Win32 tray menu and icon.
#[derive(Debug, Clone)]
pub struct UiSnapshot {
    pub automation_enabled: bool,
    pub obs_status: ObsStatus,
    pub blur_state: BlurState,
    pub desktops: Vec<DesktopEntry>,
    pub current_desktop_guid: Option<String>,
    pub current_desktop_label: String,
    pub target_desktop_guid: Option<String>,
    pub target_desktop_label: Option<String>,
    pub target_missing: bool,
    pub scenes: Vec<String>,
    pub selected_scene: String,
    pub sources: Vec<String>,
    pub selected_source: String,
    pub last_error: Option<String>,
}

impl UiSnapshot {
    pub fn from_config(cfg: &AppConfig, initial_error: Option<String>) -> Self {
        Self {
            automation_enabled: cfg.behavior.automation_enabled,
            obs_status: ObsStatus::Disconnected,
            blur_state: if cfg.behavior.automation_enabled {
                BlurState::UnknownBlurred
            } else {
                BlurState::Paused
            },
            desktops: Vec::new(),
            current_desktop_guid: None,
            current_desktop_label: "Detecting...".to_string(),
            target_desktop_guid: cfg.target.desktop_guid.clone(),
            target_desktop_label: cfg.target.desktop_label.clone(),
            target_missing: false,
            scenes: Vec::new(),
            selected_scene: cfg.obs.scene.clone(),
            sources: Vec::new(),
            selected_source: cfg.obs.source.clone(),
            last_error: initial_error,
        }
    }
}

/// User commands originating from the system tray menu.
#[derive(Debug, Clone)]
pub enum UiCommand {
    ToggleAutomation,
    SelectDesktop { guid: String, label: String },
    SelectScene(String),
    SelectSource(String),
    Reconnect,
    RefreshMenuLists,
    ReloadConfig,
    Quit,
}

/// Pure fail-closed truth table deciding whether the blur source should be visible.
/// Returns `(Some(visible), BlurState)` when automation is active, or `(None, BlurState::Paused)` when disabled.
pub fn evaluate_desired_blur(
    automation_enabled: bool,
    target_guid: Option<&str>,
    desktop: &DesktopSnapshot,
) -> (Option<bool>, BlurState) {
    if !automation_enabled {
        return (None, BlurState::Paused);
    }

    if desktop.error.is_some() {
        return (Some(true), BlurState::UnknownBlurred);
    }

    let Some(current_raw) = desktop.current_guid.as_deref() else {
        return (Some(true), BlurState::UnknownBlurred);
    };

    let Some(target_raw) = target_guid else {
        return (Some(true), BlurState::Blurred);
    };

    let target_norm = normalize_guid(target_raw).unwrap_or_else(|| target_raw.to_string());
    let current_norm = normalize_guid(current_raw).unwrap_or_else(|| current_raw.to_string());

    let target_present = desktop
        .desktops
        .iter()
        .any(|d| d.guid.eq_ignore_ascii_case(&target_norm));
    if !target_present {
        return (Some(true), BlurState::Blurred);
    }

    if current_norm.eq_ignore_ascii_case(&target_norm) {
        (Some(false), BlurState::Exposed)
    } else {
        (Some(true), BlurState::Blurred)
    }
}

/// Tracks deduplication for OBS source updates.
#[derive(Debug, Default)]
pub struct ReconcileTracker {
    last_applied: Option<(String, String, bool)>,
}

impl ReconcileTracker {
    pub fn invalidate(&mut self) {
        self.last_applied = None;
    }

    /// Returns `Some(visible)` if an OBS update should be sent, or `None` if already pushed.
    pub fn plan_push(&mut self, scene: &str, source: &str, desired_visible: bool) -> Option<bool> {
        if scene.trim().is_empty() || source.trim().is_empty() {
            return None;
        }
        if let Some((last_scene, last_source, last_vis)) = &self.last_applied
            && last_scene == scene
            && last_source == source
            && *last_vis == desired_visible
        {
            return None;
        }
        self.last_applied = Some((scene.to_string(), source.to_string(), desired_visible));
        Some(desired_visible)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum ReconcileTrigger {
    DesktopChange,
    TimerFired,
    Other,
}

/// Runs the central controller loop inside the Tokio `current_thread` runtime.
#[allow(clippy::too_many_arguments)]
pub async fn run_controller(
    config_path: PathBuf,
    mut cfg: AppConfig,
    initial_config_error: Option<String>,
    mut desktop_rx: mpsc::UnboundedReceiver<DesktopSnapshot>,
    mut obs_event_rx: mpsc::UnboundedReceiver<ObsEvent>,
    obs_cmd_tx: mpsc::UnboundedSender<ObsCommand>,
    mut ui_cmd_rx: mpsc::UnboundedReceiver<UiCommand>,
    ui_snapshot: Arc<Mutex<UiSnapshot>>,
    safety_poll_unblurred: Arc<AtomicBool>,
    wake_desktop_watcher: Arc<dyn Fn() + Send + Sync>,
    notify_ui: Arc<dyn Fn() + Send + Sync>,
    on_quit_ready: Arc<dyn Fn() + Send + Sync>,
) {
    let mut desktop_snap = DesktopSnapshot::default();
    let mut obs_status = ObsStatus::Disconnected;
    let mut scenes: Vec<String> = Vec::new();
    let mut sources: Vec<String> = Vec::new();
    let mut config_write_blocked = initial_config_error.is_some();
    let mut last_error: Option<String> = initial_config_error;
    let mut tracker = ReconcileTracker::default();
    let mut unblur_deadline: Option<Instant> = None;

    let update_ui_and_reconcile = |cfg: &AppConfig,
                                 desktop_snap: &DesktopSnapshot,
                                 obs_status: &ObsStatus,
                                 scenes: &[String],
                                 sources: &[String],
                                 last_error: &Option<String>,
                                 tracker: &mut ReconcileTracker,
                                 unblur_deadline: &mut Option<Instant>,
                                 trigger: ReconcileTrigger| {
        let (desired, blur_state) = evaluate_desired_blur(
            cfg.behavior.automation_enabled,
            cfg.target.desktop_guid.as_deref(),
            desktop_snap,
        );

        let is_unblurred = matches!(desired, Some(false));
        let was_unblurred = safety_poll_unblurred.swap(is_unblurred, Ordering::AcqRel);
        if !was_unblurred && is_unblurred {
            wake_desktop_watcher();
        }

        let target_norm = cfg
            .target
            .desktop_guid
            .as_deref()
            .and_then(normalize_guid)
            .or_else(|| cfg.target.desktop_guid.clone());

        let live_target = target_norm.as_deref().and_then(|tg| {
            desktop_snap
                .desktops
                .iter()
                .find(|d| d.guid.eq_ignore_ascii_case(tg))
        });

        let target_missing = target_norm.is_some()
            && !desktop_snap.desktops.is_empty()
            && live_target.is_none();

        let target_label = live_target
            .map(|d| d.display_label())
            .or_else(|| cfg.target.desktop_label.clone());

        // Asymmetric timing: blur immediately on leave/unknown/pause, optional settle delay when entering target.
        let effective_blur_state = match desired {
            None => {
                *unblur_deadline = None;
                BlurState::Paused
            }
            Some(true) => {
                *unblur_deadline = None;
                if obs_status.is_connected()
                    && let Some(vis) = tracker.plan_push(&cfg.obs.scene, &cfg.obs.source, true)
                {
                    let _ = obs_cmd_tx.send(ObsCommand::SetTargetVisibility {
                        scene: cfg.obs.scene.clone(),
                        source: cfg.obs.source.clone(),
                        visible: vis,
                    });
                }
                blur_state
            }
            Some(false) => {
                let already_unblurred = tracker
                    .last_applied
                    .as_ref()
                    .is_some_and(|(sc, src, vis)| {
                        sc == &cfg.obs.scene && src == &cfg.obs.source && !*vis
                    });

                let should_wait_timer = match trigger {
                    ReconcileTrigger::DesktopChange => {
                        cfg.behavior.unblur_delay_ms > 0 && !already_unblurred
                    }
                    ReconcileTrigger::Other => unblur_deadline.is_some(),
                    ReconcileTrigger::TimerFired => false,
                };

                if should_wait_timer {
                    if unblur_deadline.is_none() {
                        *unblur_deadline =
                            Some(Instant::now() + Duration::from_millis(cfg.behavior.unblur_delay_ms));
                    }
                    BlurState::Blurred
                } else {
                    *unblur_deadline = None;
                    if obs_status.is_connected()
                        && let Some(vis) = tracker.plan_push(&cfg.obs.scene, &cfg.obs.source, false)
                    {
                        let _ = obs_cmd_tx.send(ObsCommand::SetTargetVisibility {
                            scene: cfg.obs.scene.clone(),
                            source: cfg.obs.source.clone(),
                            visible: vis,
                        });
                    }
                    BlurState::Exposed
                }
            }
        };

        if let Ok(mut guard) = ui_snapshot.lock() {
            *guard = UiSnapshot {
                automation_enabled: cfg.behavior.automation_enabled,
                obs_status: obs_status.clone(),
                blur_state: effective_blur_state,
                desktops: desktop_snap.desktops.clone(),
                current_desktop_guid: desktop_snap.current_guid.clone(),
                current_desktop_label: desktop_snap.status_label(),
                target_desktop_guid: target_norm,
                target_desktop_label: target_label,
                target_missing,
                scenes: scenes.to_vec(),
                selected_scene: cfg.obs.scene.clone(),
                sources: sources.to_vec(),
                selected_source: cfg.obs.source.clone(),
                last_error: last_error.clone(),
            };
        }
        notify_ui();
    };

    loop {
        let sleep_future = async {
            match unblur_deadline {
                Some(deadline) => sleep_until(deadline).await,
                None => std::future::pending::<()>().await,
            }
        };

        tokio::select! {
            _ = sleep_future => {
                unblur_deadline = None;
                update_ui_and_reconcile(
                    &cfg,
                    &desktop_snap,
                    &obs_status,
                    &scenes,
                    &sources,
                    &last_error,
                    &mut tracker,
                    &mut unblur_deadline,
                    ReconcileTrigger::TimerFired,
                );
            }
            maybe_desk = desktop_rx.recv() => {
                let Some(snap) = maybe_desk else { break; };
                desktop_snap = snap;
                update_ui_and_reconcile(
                    &cfg,
                    &desktop_snap,
                    &obs_status,
                    &scenes,
                    &sources,
                    &last_error,
                    &mut tracker,
                    &mut unblur_deadline,
                    ReconcileTrigger::DesktopChange,
                );
            }
            maybe_obs = obs_event_rx.recv() => {
                let Some(ev) = maybe_obs else { break; };
                match ev {
                    ObsEvent::StatusChanged(st) => {
                        if !st.is_connected() || st == ObsStatus::Connected {
                            tracker.invalidate();
                        }
                        if st == ObsStatus::Connected && !config_write_blocked {
                            last_error = None;
                        }
                        obs_status = st;
                    }
                    ObsEvent::ScenesUpdated(list) => {
                        scenes = list;
                        if !config_write_blocked
                            && cfg.obs.scene.trim().is_empty()
                            && let Some(first) = scenes.first()
                        {
                            cfg.obs.scene = first.clone();
                            let _ = config::save_atomic(&config_path, &cfg);
                            let _ = obs_cmd_tx.send(ObsCommand::RefreshLists {
                                scene: Some(cfg.obs.scene.clone()),
                            });
                        }
                    }
                    ObsEvent::ItemsUpdated { scene, items } => {
                        if scene == cfg.obs.scene {
                            sources = items;
                            tracker.invalidate();
                        }
                    }
                    ObsEvent::VisibilityApplied { .. } => {
                        if !config_write_blocked {
                            last_error = None;
                        }
                    }
                    ObsEvent::VisibilityFailed { reason, .. } => {
                        // Do NOT invalidate tracker here: re-trying the identical failed (scene, source, visible)
                        // on the next line would spin in an unbounded RPC loop. Retries resume on NeedsResync,
                        // ItemsUpdated, Reconnect, config reload, or desktop/selection changes.
                        last_error = Some(reason);
                    }
                    ObsEvent::NeedsResync => {
                        tracker.invalidate();
                    }
                }
                update_ui_and_reconcile(
                    &cfg,
                    &desktop_snap,
                    &obs_status,
                    &scenes,
                    &sources,
                    &last_error,
                    &mut tracker,
                    &mut unblur_deadline,
                    ReconcileTrigger::Other,
                );
            }
            maybe_cmd = ui_cmd_rx.recv() => {
                match maybe_cmd {
                    None => {
                        let shutdown_cmd = if cfg.behavior.automation_enabled {
                            ObsCommand::ShutdownBlur {
                                scene: Some(cfg.obs.scene.clone()),
                                source: Some(cfg.obs.source.clone()),
                            }
                        } else {
                            ObsCommand::ShutdownBlur {
                                scene: None,
                                source: None,
                            }
                        };
                        let _ = obs_cmd_tx.send(shutdown_cmd);
                        break;
                    }
                    Some(UiCommand::ToggleAutomation) => {
                        cfg.behavior.automation_enabled = !cfg.behavior.automation_enabled;
                        tracker.invalidate();
                        if !config_write_blocked
                            && let Err(e) = config::save_atomic(&config_path, &cfg)
                        {
                            last_error = Some(e);
                        }
                    }
                    Some(UiCommand::SelectDesktop { guid, label }) => {
                        cfg.target.desktop_guid = normalize_guid(&guid).or(Some(guid));
                        cfg.target.desktop_label = Some(label);
                        tracker.invalidate();
                        if !config_write_blocked
                            && let Err(e) = config::save_atomic(&config_path, &cfg)
                        {
                            last_error = Some(e);
                        }
                    }
                    Some(UiCommand::SelectScene(scene)) => {
                        cfg.obs.scene = scene.clone();
                        sources.clear();
                        tracker.invalidate();
                        if !config_write_blocked
                            && let Err(e) = config::save_atomic(&config_path, &cfg)
                        {
                            last_error = Some(e);
                        }
                        let _ = obs_cmd_tx.send(ObsCommand::RefreshLists { scene: Some(scene) });
                    }
                    Some(UiCommand::SelectSource(source)) => {
                        cfg.obs.source = source;
                        tracker.invalidate();
                        if !config_write_blocked
                            && let Err(e) = config::save_atomic(&config_path, &cfg)
                        {
                            last_error = Some(e);
                        }
                    }
                    Some(UiCommand::Reconnect) => {
                        if !config_write_blocked {
                            last_error = None;
                        }
                        obs_status = ObsStatus::Connecting;
                        tracker.invalidate();
                        let _ = obs_cmd_tx.send(ObsCommand::Reconnect);
                    }
                    Some(UiCommand::RefreshMenuLists) => {
                        let scene = if cfg.obs.scene.trim().is_empty() {
                            None
                        } else {
                            Some(cfg.obs.scene.clone())
                        };
                        let _ = obs_cmd_tx.send(ObsCommand::RefreshLists { scene });
                    }
                    Some(UiCommand::ReloadConfig) => {
                        match config::load_or_create(&config_path) {
                            Ok(new_cfg) => {
                                cfg = new_cfg;
                                config_write_blocked = false;
                                last_error = None;
                                obs_status = ObsStatus::Connecting;
                                sources.clear();
                                tracker.invalidate();
                                let _ = obs_cmd_tx.send(ObsCommand::ReloadConfig(cfg.obs.clone()));
                            }
                            Err(e) => {
                                config_write_blocked = true;
                                last_error = Some(e);
                            }
                        }
                    }
                    Some(UiCommand::Quit) => {
                        let shutdown_cmd = if cfg.behavior.automation_enabled {
                            ObsCommand::ShutdownBlur {
                                scene: Some(cfg.obs.scene.clone()),
                                source: Some(cfg.obs.source.clone()),
                            }
                        } else {
                            ObsCommand::ShutdownBlur {
                                scene: None,
                                source: None,
                            }
                        };
                        let _ = obs_cmd_tx.send(shutdown_cmd);
                        break;
                    }
                }
                update_ui_and_reconcile(
                    &cfg,
                    &desktop_snap,
                    &obs_status,
                    &scenes,
                    &sources,
                    &last_error,
                    &mut tracker,
                    &mut unblur_deadline,
                    ReconcileTrigger::Other,
                );
            }
        }
    }

    on_quit_ready();
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn temp_cfg_path(tag: &str) -> PathBuf {
        let nanos = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        std::env::temp_dir()
            .join(format!("obs_wvd_ctrl_{tag}_{nanos}"))
            .join("config.toml")
    }

    fn sample_desktops() -> DesktopSnapshot {
        DesktopSnapshot {
            desktops: vec![
                DesktopEntry {
                    guid: "{11111111-1111-1111-1111-111111111111}".to_string(),
                    index: 1,
                    name: None,
                },
                DesktopEntry {
                    guid: "{44444444-4444-4444-4444-444444444444}".to_string(),
                    index: 2,
                    name: Some("Stream".to_string()),
                },
            ],
            current_guid: Some("{11111111-1111-1111-1111-111111111111}".to_string()),
            error: None,
        }
    }

    #[test]
    fn startup_unknown_current_desktop_fails_closed() {
        let mut snap = sample_desktops();
        snap.current_guid = None;
        let (desired, state) = evaluate_desired_blur(
            true,
            Some("{44444444-4444-4444-4444-444444444444}"),
            &snap,
        );
        assert_eq!(desired, Some(true));
        assert_eq!(state, BlurState::UnknownBlurred);
    }

    #[test]
    fn desktop_error_fails_closed() {
        let mut snap = sample_desktops();
        snap.current_guid = Some("{44444444-4444-4444-4444-444444444444}".to_string());
        snap.error = Some("registry read error".to_string());
        let (desired, state) = evaluate_desired_blur(
            true,
            Some("{44444444-4444-4444-4444-444444444444}"),
            &snap,
        );
        assert_eq!(desired, Some(true));
        assert_eq!(state, BlurState::UnknownBlurred);
    }

    #[test]
    fn target_desktop_active_hides_blur_and_other_desktop_shows_blur() {
        let mut snap = sample_desktops();
        let target = Some("{44444444-4444-4444-4444-444444444444}");

        assert_eq!(
            evaluate_desired_blur(true, target, &snap),
            (Some(true), BlurState::Blurred)
        );

        snap.current_guid = Some("44444444-4444-4444-4444-444444444444".to_string());
        assert_eq!(
            evaluate_desired_blur(true, target, &snap),
            (Some(false), BlurState::Exposed)
        );
    }

    #[test]
    fn deleted_target_desktop_fails_closed() {
        let mut snap = sample_desktops();
        snap.desktops.pop();
        snap.current_guid = Some("{44444444-4444-4444-4444-444444444444}".to_string());
        let (desired, state) = evaluate_desired_blur(
            true,
            Some("{44444444-4444-4444-4444-444444444444}"),
            &snap,
        );
        assert_eq!(desired, Some(true));
        assert_eq!(state, BlurState::Blurred);
    }

    #[test]
    fn automation_disabled_pauses_writes() {
        let snap = sample_desktops();
        let (desired, state) = evaluate_desired_blur(
            false,
            Some("{44444444-4444-4444-4444-444444444444}"),
            &snap,
        );
        assert_eq!(desired, None);
        assert_eq!(state, BlurState::Paused);
    }

    #[test]
    fn reconcile_tracker_deduplicates_until_invalidated() {
        let mut tracker = ReconcileTracker::default();
        assert_eq!(tracker.plan_push("Scene", "blur_display", true), Some(true));
        assert_eq!(tracker.plan_push("Scene", "blur_display", true), None);
        assert_eq!(tracker.plan_push("Scene", "blur_display", false), Some(false));
        assert_eq!(tracker.plan_push("Scene", "blur_display", false), None);

        tracker.invalidate();
        assert_eq!(tracker.plan_push("Scene", "blur_display", false), Some(false));
    }

    #[test]
    fn run_controller_delays_unblur_preserves_deadline_and_cancels_on_quick_leave() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        rt.block_on(async {
            let mut cfg = AppConfig::default();
            cfg.obs.scene = "Main".to_string();
            cfg.obs.source = "blur_display".to_string();
            cfg.target.desktop_guid = Some("{44444444-4444-4444-4444-444444444444}".to_string());
            cfg.behavior.unblur_delay_ms = 60;

            let tmp_cfg = temp_cfg_path("delay");
            let (desktop_tx, desktop_rx) = mpsc::unbounded_channel();
            let (obs_event_tx, obs_event_rx) = mpsc::unbounded_channel();
            let (obs_cmd_tx, mut obs_cmd_rx) = mpsc::unbounded_channel();
            let (ui_cmd_tx, ui_cmd_rx) = mpsc::unbounded_channel();
            let ui_snapshot = Arc::new(Mutex::new(UiSnapshot::from_config(&cfg, None)));
            let safety_poll = Arc::new(AtomicBool::new(false));
            let woke_watcher = Arc::new(AtomicBool::new(false));
            let woke_watcher_cb = Arc::clone(&woke_watcher);

            let handle = tokio::spawn(run_controller(
                tmp_cfg.clone(),
                cfg,
                None,
                desktop_rx,
                obs_event_rx,
                obs_cmd_tx,
                ui_cmd_rx,
                Arc::clone(&ui_snapshot),
                Arc::clone(&safety_poll),
                Arc::new(move || woke_watcher_cb.store(true, Ordering::Release)),
                Arc::new(|| {}),
                Arc::new(|| {}),
            ));

            obs_event_tx
                .send(ObsEvent::StatusChanged(ObsStatus::Connected))
                .unwrap();

            // 1. Non-target desktop -> immediately pushes blur=true.
            let mut snap = sample_desktops();
            desktop_tx.send(snap.clone()).unwrap();
            let cmd = tokio::time::timeout(Duration::from_secs(1), obs_cmd_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                cmd,
                ObsCommand::SetTargetVisibility { visible: true, .. }
            ));

            // 2. Switch to target desktop, send unrelated RefreshMenuLists, then switch away before 60ms expires.
            snap.current_guid = Some("{44444444-4444-4444-4444-444444444444}".to_string());
            desktop_tx.send(snap.clone()).unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            ui_cmd_tx.send(UiCommand::RefreshMenuLists).unwrap();
            tokio::time::sleep(Duration::from_millis(10)).await;
            snap.current_guid = Some("{11111111-1111-1111-1111-111111111111}".to_string());
            desktop_tx.send(snap.clone()).unwrap();
            tokio::time::sleep(Duration::from_millis(90)).await;

            while let Ok(c) = obs_cmd_rx.try_recv() {
                assert!(
                    !matches!(c, ObsCommand::SetTargetVisibility { visible: false, .. }),
                    "unrelated command or quick switch away must not bypass unblur delay"
                );
            }

            // 3. Stay on target desktop past settle delay -> pushes visible: false and wakes watcher.
            snap.current_guid = Some("{44444444-4444-4444-4444-444444444444}".to_string());
            desktop_tx.send(snap).unwrap();
            let cmd = tokio::time::timeout(Duration::from_secs(1), obs_cmd_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                cmd,
                ObsCommand::SetTargetVisibility { visible: false, .. }
            ));
            assert!(safety_poll.load(Ordering::Acquire));
            assert!(woke_watcher.load(Ordering::Acquire));

            // 4. Quit emits ShutdownBlur { visible: true }.
            ui_cmd_tx.send(UiCommand::Quit).unwrap();
            let quit_cmd = tokio::time::timeout(Duration::from_secs(1), obs_cmd_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                quit_cmd,
                ObsCommand::ShutdownBlur {
                    scene: Some(_),
                    source: Some(_),
                }
            ));

            tokio::time::timeout(Duration::from_secs(1), handle)
                .await
                .unwrap()
                .unwrap();
            let _ = std::fs::remove_dir_all(tmp_cfg.parent().unwrap());
        });
    }

    #[test]
    fn visibility_failed_does_not_spin_and_malformed_config_is_not_overwritten() {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .build()
            .unwrap();

        rt.block_on(async {
            let tmp_cfg = temp_cfg_path("visfail");
            std::fs::create_dir_all(tmp_cfg.parent().unwrap()).unwrap();
            std::fs::write(&tmp_cfg, "not valid toml = = =").unwrap();

            let cfg = AppConfig::default();
            let (desktop_tx, desktop_rx) = mpsc::unbounded_channel();
            let (obs_event_tx, obs_event_rx) = mpsc::unbounded_channel();
            let (obs_cmd_tx, mut obs_cmd_rx) = mpsc::unbounded_channel();
            let (ui_cmd_tx, ui_cmd_rx) = mpsc::unbounded_channel();
            let ui_snapshot = Arc::new(Mutex::new(UiSnapshot::from_config(
                &cfg,
                Some("parse error".to_string()),
            )));

            let handle = tokio::spawn(run_controller(
                tmp_cfg.clone(),
                cfg,
                Some("parse error".to_string()),
                desktop_rx,
                obs_event_rx,
                obs_cmd_tx,
                ui_cmd_rx,
                Arc::clone(&ui_snapshot),
                Arc::new(AtomicBool::new(false)),
                Arc::new(|| {}),
                Arc::new(|| {}),
                Arc::new(|| {}),
            ));

            obs_event_tx
                .send(ObsEvent::StatusChanged(ObsStatus::Connected))
                .unwrap();
            obs_event_tx
                .send(ObsEvent::ScenesUpdated(vec!["SceneA".to_string()]))
                .unwrap();
            desktop_tx.send(sample_desktops()).unwrap();
            tokio::time::sleep(Duration::from_millis(30)).await;

            // Malformed config must NOT be overwritten by auto-selecting SceneA.
            assert_eq!(std::fs::read_to_string(&tmp_cfg).unwrap(), "not valid toml = = =");

            // Fix config on disk and reload.
            std::fs::write(
                &tmp_cfg,
                "[obs]\nscene = \"SceneA\"\nsource = \"blur_display\"\n",
            )
            .unwrap();
            ui_cmd_tx.send(UiCommand::ReloadConfig).unwrap();

            let mut saw_reload = false;
            while let Ok(cmd) = tokio::time::timeout(Duration::from_millis(200), obs_cmd_rx.recv()).await {
                if matches!(cmd, Some(ObsCommand::ReloadConfig(_))) {
                    saw_reload = true;
                    break;
                }
            }
            assert!(saw_reload);

            obs_event_tx
                .send(ObsEvent::StatusChanged(ObsStatus::Connected))
                .unwrap();
            let push_cmd = tokio::time::timeout(Duration::from_secs(1), obs_cmd_rx.recv())
                .await
                .unwrap()
                .unwrap();
            assert!(matches!(
                push_cmd,
                ObsCommand::SetTargetVisibility { visible: true, .. }
            ));
            tokio::time::sleep(Duration::from_millis(20)).await;
            while obs_cmd_rx.try_recv().is_ok() {}

            // Simulate VisibilityFailed -> must NOT immediately re-send SetTargetVisibility.
            obs_event_tx
                .send(ObsEvent::VisibilityFailed {
                    scene: "SceneA".to_string(),
                    source: "blur_display".to_string(),
                    reason: "missing".to_string(),
                })
                .unwrap();
            tokio::time::sleep(Duration::from_millis(40)).await;
            while let Ok(c) = obs_cmd_rx.try_recv() {
                assert!(
                    !matches!(c, ObsCommand::SetTargetVisibility { .. }),
                    "VisibilityFailed must not immediately spin"
                );
            }
            assert_eq!(
                ui_snapshot.lock().unwrap().last_error.as_deref(),
                Some("missing")
            );

            ui_cmd_tx.send(UiCommand::Quit).unwrap();
            tokio::time::timeout(Duration::from_secs(1), handle)
                .await
                .unwrap()
                .unwrap();
            let _ = std::fs::remove_dir_all(tmp_cfg.parent().unwrap());
        });
    }
}
