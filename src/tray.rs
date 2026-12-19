use std::cell::Cell;
use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use tokio::sync::mpsc;
use windows::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows::Win32::Graphics::Gdi::{CreateBitmap, DeleteObject};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::UI::Shell::{
    NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY, NOTIFYICONDATAW,
    Shell_NotifyIconW, ShellExecuteW,
};
use windows::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreateIconIndirect, CreatePopupMenu, CreateWindowExW, DefWindowProcW,
    DestroyIcon, DestroyMenu, DestroyWindow, DispatchMessageW, GWLP_USERDATA, GetCursorPos,
    GetMessageW, GetWindowLongPtrW, HICON, HMENU, ICONINFO, IDC_ARROW, LoadCursorW, MF_CHECKED,
    MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, PBT_APMRESUMEAUTOMATIC,
    PBT_APMRESUMESUSPEND, PostMessageW, PostQuitMessage, RegisterClassW, RegisterWindowMessageW,
    SW_SHOWNORMAL, SetForegroundWindow, SetWindowLongPtrW, TPM_BOTTOMALIGN, TPM_LEFTALIGN,
    TPM_NONOTIFY, TPM_RETURNCMD, TPM_RIGHTBUTTON, TrackPopupMenuEx, TranslateMessage, WM_APP,
    WM_CONTEXTMENU, WM_DESTROY, WM_ENDSESSION, WM_LBUTTONUP, WM_NULL, WM_POWERBROADCAST,
    WM_RBUTTONUP, WM_USER, WNDCLASSW, WS_OVERLAPPED,
};
use windows::core::{PCWSTR, w};

use crate::controller::{BlurState, UiCommand, UiSnapshot};
use crate::obs::ObsStatus;

pub const WM_APP_TRAY_CALLBACK: u32 = WM_USER + 1;
pub const WM_APP_STATE_UPDATED: u32 = WM_APP + 1;
pub const WM_APP_QUIT_COMPLETE: u32 = WM_APP + 2;

const TRAY_ICON_ID: u32 = 1;
const CMD_ID_BASE: usize = 1000;
const MAX_TOOLTIP_CHARS: usize = 127;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum IconKind {
    Protected,
    Exposed,
    Paused,
    Disconnected,
}

struct OwnedIcon(HICON);

impl Drop for OwnedIcon {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = DestroyIcon(self.0);
            }
        }
    }
}

struct TrayIcons {
    protected: OwnedIcon,
    exposed: OwnedIcon,
    paused: OwnedIcon,
    disconnected: OwnedIcon,
}

impl TrayIcons {
    fn create() -> Result<Self, String> {
        Ok(Self {
            protected: OwnedIcon(create_badge_icon([0x25, 0x63, 0xEB], [0x93, 0xC5, 0xFD])?),
            exposed: OwnedIcon(create_badge_icon([0xDC, 0x26, 0x26], [0xFC, 0xA5, 0xA5])?),
            paused: OwnedIcon(create_badge_icon([0x64, 0x74, 0x8B], [0xCB, 0xD5, 0xE1])?),
            disconnected: OwnedIcon(create_badge_icon([0xD9, 0x77, 0x06], [0xFD, 0xE6, 0x8A])?),
        })
    }

    fn get(&self, kind: IconKind) -> HICON {
        match kind {
            IconKind::Protected => self.protected.0,
            IconKind::Exposed => self.exposed.0,
            IconKind::Paused => self.paused.0,
            IconKind::Disconnected => self.disconnected.0,
        }
    }
}

#[derive(Clone)]
enum MenuAction {
    ToggleAutomation,
    SelectDesktop { guid: String, label: String },
    SelectScene(String),
    SelectSource(String),
    Reconnect,
    OpenConfig,
    ReloadConfig,
    Quit,
}

struct TrayContext {
    hwnd: HWND,
    config_path: PathBuf,
    snapshot: Arc<Mutex<UiSnapshot>>,
    ui_cmd_tx: mpsc::UnboundedSender<UiCommand>,
    on_refresh_desktops: Arc<dyn Fn() + Send + Sync>,
    icons: TrayIcons,
    taskbar_created_msg: u32,
    menu_open: Cell<bool>,
    quitting: Cell<bool>,
}

/// Owns the hidden Win32 window handle and executes the tray message loop on the main thread.
pub struct TrayHost {
    hwnd: HWND,
    ctx: Box<TrayContext>,
    cleaned_up: bool,
}

impl TrayHost {
    /// Creates the hidden top-level Win32 window and registers the system tray icon.
    pub fn create(
        config_path: PathBuf,
        snapshot: Arc<Mutex<UiSnapshot>>,
        ui_cmd_tx: mpsc::UnboundedSender<UiCommand>,
        on_refresh_desktops: Arc<dyn Fn() + Send + Sync>,
    ) -> Result<Self, String> {
        let icons = TrayIcons::create()?;
        let hinstance = unsafe { GetModuleHandleW(None) }
            .map_err(|e| format!("GetModuleHandleW failed: {e}"))?;

        let class_name = w!("ObsWindowsVirtualDesktopTrayClass");
        let wc = WNDCLASSW {
            lpfnWndProc: Some(tray_wnd_proc),
            hInstance: hinstance.into(),
            hCursor: unsafe { LoadCursorW(None, IDC_ARROW).unwrap_or_default() },
            lpszClassName: class_name,
            ..Default::default()
        };

        let atom = unsafe { RegisterClassW(&wc) };
        if atom == 0 {
            return Err("RegisterClassW failed".to_string());
        }

        let hwnd = unsafe {
            CreateWindowExW(
                Default::default(),
                class_name,
                w!("OBS Windows Virtual Desktop"),
                WS_OVERLAPPED,
                0,
                0,
                0,
                0,
                None,
                None,
                Some(hinstance.into()),
                None,
            )
        }
        .map_err(|e| format!("CreateWindowExW failed: {e}"))?;

        let taskbar_created_msg = unsafe { RegisterWindowMessageW(w!("TaskbarCreated")) };

        let ctx = Box::new(TrayContext {
            hwnd,
            config_path,
            snapshot,
            ui_cmd_tx,
            on_refresh_desktops,
            icons,
            taskbar_created_msg,
            menu_open: Cell::new(false),
            quitting: Cell::new(false),
        });

        unsafe {
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, (&*ctx as *const TrayContext) as isize);
        }

        add_or_update_tray_icon(&ctx, true);

        Ok(Self {
            hwnd,
            ctx,
            cleaned_up: false,
        })
    }

    /// Returns a thread-safe notifier closure that posts `WM_APP_STATE_UPDATED` to the tray window.
    pub fn state_notifier(&self) -> Arc<dyn Fn() + Send + Sync> {
        let hwnd_raw = self.hwnd.0 as usize;
        Arc::new(move || {
            let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_STATE_UPDATED, WPARAM(0), LPARAM(0));
            }
        })
    }

    /// Returns a thread-safe notifier closure that posts `WM_APP_QUIT_COMPLETE` to the tray window.
    pub fn quit_notifier(&self) -> Arc<dyn Fn() + Send + Sync> {
        let hwnd_raw = self.hwnd.0 as usize;
        Arc::new(move || {
            let hwnd = HWND(hwnd_raw as *mut std::ffi::c_void);
            unsafe {
                let _ = PostMessageW(Some(hwnd), WM_APP_QUIT_COMPLETE, WPARAM(0), LPARAM(0));
            }
        })
    }

    /// Runs the synchronous Win32 message loop until quit or error.
    pub fn run_message_loop(mut self) {
        let mut msg = MSG::default();
        unsafe {
            while GetMessageW(&mut msg, None, 0, 0).0 > 0 {
                let _ = TranslateMessage(&msg);
                DispatchMessageW(&msg);
            }
        }
        self.cleanup_window();
    }

    fn cleanup_window(&mut self) {
        if self.cleaned_up {
            return;
        }
        self.cleaned_up = true;
        unsafe {
            remove_tray_icon(self.hwnd);
            SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
            let _ = DestroyWindow(self.hwnd);
        }
        let _ = &self.ctx;
    }
}

impl Drop for TrayHost {
    fn drop(&mut self) {
        self.cleanup_window();
    }
}

unsafe extern "system" fn tray_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    let ptr = unsafe { GetWindowLongPtrW(hwnd, GWLP_USERDATA) } as *const TrayContext;
    if ptr.is_null() {
        return unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) };
    }
    // Shared reference only: TrackPopupMenuEx runs a modal message loop that can re-enter tray_wnd_proc.
    let ctx = unsafe { &*ptr };

    if msg == ctx.taskbar_created_msg && ctx.taskbar_created_msg != 0 {
        add_or_update_tray_icon(ctx, true);
        (ctx.on_refresh_desktops)();
        return LRESULT(0);
    }

    match msg {
        WM_APP_STATE_UPDATED => {
            add_or_update_tray_icon(ctx, false);
            LRESULT(0)
        }
        WM_APP_QUIT_COMPLETE => {
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        WM_APP_TRAY_CALLBACK => {
            let event = (lparam.0 as u32) & 0xFFFF;
            if matches!(event, WM_RBUTTONUP | WM_LBUTTONUP | WM_CONTEXTMENU) {
                show_context_menu(ctx);
            }
            LRESULT(0)
        }
        WM_POWERBROADCAST => {
            let pbt = wparam.0 as u32;
            if pbt == PBT_APMRESUMEAUTOMATIC || pbt == PBT_APMRESUMESUSPEND {
                (ctx.on_refresh_desktops)();
                let _ = ctx.ui_cmd_tx.send(UiCommand::Reconnect);
            }
            LRESULT(1)
        }
        WM_ENDSESSION => {
            if wparam.0 != 0 && !ctx.quitting.replace(true) {
                let _ = ctx.ui_cmd_tx.send(UiCommand::Quit);
                std::thread::sleep(std::time::Duration::from_millis(350));
            }
            LRESULT(0)
        }
        WM_DESTROY => {
            if !ctx.quitting.replace(true) {
                let _ = ctx.ui_cmd_tx.send(UiCommand::Quit);
            }
            unsafe {
                PostQuitMessage(0);
            }
            LRESULT(0)
        }
        _ => unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) },
    }
}

fn select_icon_and_tip(snap: &UiSnapshot) -> (IconKind, String) {
    let icon = if !snap.automation_enabled {
        IconKind::Paused
    } else if !snap.obs_status.is_connected() {
        IconKind::Disconnected
    } else {
        match snap.blur_state {
            BlurState::Exposed => IconKind::Exposed,
            BlurState::Paused => IconKind::Paused,
            BlurState::Blurred | BlurState::UnknownBlurred => IconKind::Protected,
        }
    };

    let state_word = match snap.blur_state {
        BlurState::Blurred | BlurState::UnknownBlurred => "Protected",
        BlurState::Exposed => "Live",
        BlurState::Paused => "Paused",
    };
    let raw_tip = format!(
        "OBS VD: {} | {} | OBS: {}",
        state_word,
        snap.current_desktop_label,
        snap.obs_status.label()
    );
    let tip: String = raw_tip.chars().take(MAX_TOOLTIP_CHARS).collect();
    (icon, tip)
}

fn add_or_update_tray_icon(ctx: &TrayContext, add: bool) {
    let snap = ctx
        .snapshot
        .lock()
        .map(|g| g.clone())
        .unwrap_or_else(|_| UiSnapshot {
            automation_enabled: true,
            obs_status: ObsStatus::Disconnected,
            blur_state: BlurState::UnknownBlurred,
            desktops: Vec::new(),
            current_desktop_guid: None,
            current_desktop_label: "Unknown".to_string(),
            target_desktop_guid: None,
            target_desktop_label: None,
            target_missing: false,
            scenes: Vec::new(),
            selected_scene: String::new(),
            sources: Vec::new(),
            selected_source: String::new(),
            last_error: None,
        });

    let (kind, tip) = select_icon_and_tip(&snap);

    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: ctx.hwnd,
        uID: TRAY_ICON_ID,
        uFlags: NIF_MESSAGE | NIF_ICON | NIF_TIP,
        uCallbackMessage: WM_APP_TRAY_CALLBACK,
        hIcon: ctx.icons.get(kind),
        ..Default::default()
    };

    let tip_wide: Vec<u16> = tip.encode_utf16().take(MAX_TOOLTIP_CHARS).collect();
    let copy_len = tip_wide.len().min(nid.szTip.len() - 1);
    nid.szTip[..copy_len].copy_from_slice(&tip_wide[..copy_len]);
    nid.szTip[copy_len] = 0;

    unsafe {
        if add || !Shell_NotifyIconW(NIM_MODIFY, &nid).as_bool() {
            let _ = Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }
}

fn remove_tray_icon(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: TRAY_ICON_ID,
        ..Default::default()
    };
    unsafe {
        let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
    }
}

fn show_context_menu(ctx: &TrayContext) {
    if ctx.quitting.get() || ctx.menu_open.replace(true) {
        return;
    }

    (ctx.on_refresh_desktops)();
    let _ = ctx.ui_cmd_tx.send(UiCommand::RefreshMenuLists);

    let snap = ctx.snapshot.lock().map(|g| g.clone()).ok();

    if let Some(snap) = snap {
        let mut actions: Vec<MenuAction> = Vec::new();
        if let Ok(root_menu) = unsafe { CreatePopupMenu() } {
            build_tray_menu(root_menu, &snap, &mut actions);

            let mut pt = POINT::default();
            unsafe {
                let _ = GetCursorPos(&mut pt);
                let _ = SetForegroundWindow(ctx.hwnd);
                let cmd_id = TrackPopupMenuEx(
                    root_menu,
                    (TPM_RETURNCMD
                        | TPM_NONOTIFY
                        | TPM_RIGHTBUTTON
                        | TPM_BOTTOMALIGN
                        | TPM_LEFTALIGN)
                        .0,
                    pt.x,
                    pt.y,
                    ctx.hwnd,
                    None,
                );
                let _ = PostMessageW(Some(ctx.hwnd), WM_NULL, WPARAM(0), LPARAM(0));
                let _ = DestroyMenu(root_menu);

                if cmd_id.0 > 0 {
                    let idx = (cmd_id.0 as usize).saturating_sub(CMD_ID_BASE);
                    if let Some(action) = actions.get(idx) {
                        handle_menu_action(ctx, action);
                    }
                }
            }
        }
    }

    ctx.menu_open.set(false);
}

fn build_tray_menu(root: HMENU, snap: &UiSnapshot, actions: &mut Vec<MenuAction>) {
    append_grayed(root, &format!("OBS: {}", snap.obs_status.label()));
    append_grayed(root, &format!("Desktop: {}", snap.current_desktop_label));
    append_grayed(root, &format!("State: {}", snap.blur_state.label()));
    if let Some(err) = &snap.last_error {
        let short: String = err.chars().take(64).collect();
        append_grayed(root, &format!("Last Error: {short}"));
    }

    append_separator(root);

    append_action(
        root,
        "Enable Automation",
        snap.automation_enabled,
        MenuAction::ToggleAutomation,
        actions,
    );

    // Target Virtual Desktop submenu
    if let Ok(desktop_menu) = unsafe { CreatePopupMenu() } {
        if snap.desktops.is_empty() {
            append_grayed(desktop_menu, "(No desktops detected)");
        } else {
            for entry in &snap.desktops {
                let is_target = snap
                    .target_desktop_guid
                    .as_deref()
                    .is_some_and(|tg| tg.eq_ignore_ascii_case(&entry.guid));
                let is_active = snap
                    .current_desktop_guid
                    .as_deref()
                    .is_some_and(|cg| cg.eq_ignore_ascii_case(&entry.guid));

                let mut label = entry.display_label();
                if is_active {
                    label.push_str(" [Active]");
                }
                append_action(
                    desktop_menu,
                    &label,
                    is_target,
                    MenuAction::SelectDesktop {
                        guid: entry.guid.clone(),
                        label: entry.display_label(),
                    },
                    actions,
                );
            }
        }
        if snap.target_missing {
            append_separator(desktop_menu);
            let missing_label = snap
                .target_desktop_label
                .as_deref()
                .unwrap_or("Previous target");
            append_grayed(desktop_menu, &format!("Missing target: {missing_label}"));
        }
        let target_caption = match &snap.target_desktop_label {
            Some(lbl) if snap.target_missing => format!("Target Desktop ({lbl} - missing)"),
            Some(lbl) => format!("Target Desktop ({lbl})"),
            None => "Target Desktop (None)".to_string(),
        };
        append_submenu(root, &target_caption, desktop_menu);
    }

    // OBS Scene submenu
    if let Ok(scene_menu) = unsafe { CreatePopupMenu() } {
        if snap.scenes.is_empty() {
            if snap.selected_scene.trim().is_empty() {
                append_grayed(scene_menu, "(Connect to OBS to list scenes)");
            } else {
                append_checked_grayed(
                    scene_menu,
                    &format!("{} (offline)", snap.selected_scene),
                );
            }
        } else {
            for scene in &snap.scenes {
                let checked = *scene == snap.selected_scene;
                append_action(
                    scene_menu,
                    scene,
                    checked,
                    MenuAction::SelectScene(scene.clone()),
                    actions,
                );
            }
        }
        let scene_caption = if snap.selected_scene.trim().is_empty() {
            "OBS Scene (None)".to_string()
        } else {
            format!("OBS Scene ({})", snap.selected_scene)
        };
        append_submenu(root, &scene_caption, scene_menu);
    }

    // OBS Source submenu
    if let Ok(source_menu) = unsafe { CreatePopupMenu() } {
        if snap.sources.is_empty() {
            if snap.selected_source.trim().is_empty() {
                append_grayed(source_menu, "(Select an OBS scene first)");
            } else {
                append_checked_grayed(
                    source_menu,
                    &format!("{} (not loaded)", snap.selected_source),
                );
            }
        } else {
            for source in &snap.sources {
                let checked = *source == snap.selected_source;
                append_action(
                    source_menu,
                    source,
                    checked,
                    MenuAction::SelectSource(source.clone()),
                    actions,
                );
            }
        }
        let source_caption = if snap.selected_source.trim().is_empty() {
            "OBS Source (None)".to_string()
        } else {
            format!("OBS Source ({})", snap.selected_source)
        };
        append_submenu(root, &source_caption, source_menu);
    }

    append_separator(root);

    append_action(root, "Reconnect OBS", false, MenuAction::Reconnect, actions);
    append_action(
        root,
        "Open Config (config.toml)",
        false,
        MenuAction::OpenConfig,
        actions,
    );
    append_action(root, "Reload Config", false, MenuAction::ReloadConfig, actions);

    append_separator(root);

    append_action(root, "Quit", false, MenuAction::Quit, actions);
}

fn handle_menu_action(ctx: &TrayContext, action: &MenuAction) {
    match action {
        MenuAction::ToggleAutomation => {
            let _ = ctx.ui_cmd_tx.send(UiCommand::ToggleAutomation);
        }
        MenuAction::SelectDesktop { guid, label } => {
            let _ = ctx.ui_cmd_tx.send(UiCommand::SelectDesktop {
                guid: guid.clone(),
                label: label.clone(),
            });
        }
        MenuAction::SelectScene(scene) => {
            let _ = ctx.ui_cmd_tx.send(UiCommand::SelectScene(scene.clone()));
        }
        MenuAction::SelectSource(source) => {
            let _ = ctx.ui_cmd_tx.send(UiCommand::SelectSource(source.clone()));
        }
        MenuAction::Reconnect => {
            let _ = ctx.ui_cmd_tx.send(UiCommand::Reconnect);
        }
        MenuAction::OpenConfig => {
            let path_wide = to_wide_null(ctx.config_path.to_string_lossy().as_ref());
            unsafe {
                let _ = ShellExecuteW(
                    Some(ctx.hwnd),
                    w!("open"),
                    PCWSTR(path_wide.as_ptr()),
                    None,
                    None,
                    SW_SHOWNORMAL,
                );
            }
        }
        MenuAction::ReloadConfig => {
            let _ = ctx.ui_cmd_tx.send(UiCommand::ReloadConfig);
        }
        MenuAction::Quit => {
            if !ctx.quitting.replace(true) {
                let _ = ctx.ui_cmd_tx.send(UiCommand::Quit);
            }
        }
    }
}

fn append_action(
    menu: HMENU,
    text: &str,
    checked: bool,
    action: MenuAction,
    actions: &mut Vec<MenuAction>,
) {
    let id = CMD_ID_BASE + actions.len();
    actions.push(action);
    let flags = if checked {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    let wide = to_wide_null(text);
    unsafe {
        let _ = AppendMenuW(menu, flags, id, PCWSTR(wide.as_ptr()));
    }
}

fn append_grayed(menu: HMENU, text: &str) {
    let wide = to_wide_null(text);
    unsafe {
        let _ = AppendMenuW(menu, MF_STRING | MF_GRAYED, 0, PCWSTR(wide.as_ptr()));
    }
}

fn append_checked_grayed(menu: HMENU, text: &str) {
    let wide = to_wide_null(text);
    unsafe {
        let _ = AppendMenuW(
            menu,
            MF_STRING | MF_CHECKED | MF_GRAYED,
            0,
            PCWSTR(wide.as_ptr()),
        );
    }
}

fn append_separator(menu: HMENU) {
    unsafe {
        let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    }
}

fn append_submenu(parent: HMENU, text: &str, submenu: HMENU) {
    let wide = to_wide_null(text);
    unsafe {
        let _ = AppendMenuW(
            parent,
            MF_POPUP | MF_STRING,
            submenu.0 as usize,
            PCWSTR(wide.as_ptr()),
        );
    }
}

/// Renders a crisp 32x32 ARGB badge icon directly in memory with zero external image dependencies.
fn create_badge_icon(fill_rgb: [u8; 3], ring_rgb: [u8; 3]) -> Result<HICON, String> {
    const SIZE: i32 = 32;
    let mut pixels = vec![0u8; (SIZE * SIZE * 4) as usize];
    let center = 15.5f32;

    for y in 0..SIZE {
        for x in 0..SIZE {
            let dx = x as f32 - center;
            let dy = y as f32 - center;
            let dist = (dx * dx + dy * dy).sqrt();
            let idx = ((y * SIZE + x) * 4) as usize;

            if dist <= 13.5 {
                let (rgb, alpha) = if dist >= 10.8 {
                    (ring_rgb, 255u8)
                } else {
                    (fill_rgb, 255u8)
                };
                // 32bpp Windows bitmap byte order is BGRA.
                pixels[idx] = rgb[2];
                pixels[idx + 1] = rgb[1];
                pixels[idx + 2] = rgb[0];
                pixels[idx + 3] = alpha;
            }
        }
    }

    let mask_bytes = vec![0u8; (SIZE * SIZE / 8) as usize];
    unsafe {
        let hbm_color = CreateBitmap(SIZE, SIZE, 1, 32, Some(pixels.as_ptr().cast()));
        if hbm_color.is_invalid() {
            return Err("CreateBitmap(color) failed".to_string());
        }
        let hbm_mask = CreateBitmap(SIZE, SIZE, 1, 1, Some(mask_bytes.as_ptr().cast()));
        if hbm_mask.is_invalid() {
            let _ = DeleteObject(hbm_color.into());
            return Err("CreateBitmap(mask) failed".to_string());
        }

        let info = ICONINFO {
            fIcon: true.into(),
            xHotspot: 0,
            yHotspot: 0,
            hbmMask: hbm_mask,
            hbmColor: hbm_color,
        };
        let icon = CreateIconIndirect(&info).map_err(|e| format!("CreateIconIndirect failed: {e}"));
        let _ = DeleteObject(hbm_mask.into());
        let _ = DeleteObject(hbm_color.into());
        icon
    }
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::AppConfig;

    #[test]
    fn select_icon_and_tip_maps_states_and_truncates_tooltip() {
        let mut snap = UiSnapshot::from_config(&AppConfig::default(), None);

        snap.obs_status = ObsStatus::Disconnected;
        assert_eq!(select_icon_and_tip(&snap).0, IconKind::Disconnected);

        snap.obs_status = ObsStatus::Connected;
        snap.blur_state = BlurState::Exposed;
        assert_eq!(select_icon_and_tip(&snap).0, IconKind::Exposed);

        snap.blur_state = BlurState::Blurred;
        assert_eq!(select_icon_and_tip(&snap).0, IconKind::Protected);

        snap.automation_enabled = false;
        snap.blur_state = BlurState::Paused;
        assert_eq!(select_icon_and_tip(&snap).0, IconKind::Paused);

        snap.current_desktop_label = "A".repeat(200);
        let (_, tip) = select_icon_and_tip(&snap);
        assert!(tip.chars().count() <= MAX_TOOLTIP_CHARS);
    }
}
