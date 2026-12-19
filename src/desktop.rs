use std::ffi::OsStr;
use std::os::windows::ffi::OsStrExt;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::thread::{self, JoinHandle};

use tokio::sync::mpsc;
use windows::Win32::Foundation::{
    CloseHandle, ERROR_FILE_NOT_FOUND, ERROR_KEY_DELETED, ERROR_MORE_DATA, ERROR_SUCCESS,
    HANDLE, WAIT_EVENT, WAIT_OBJECT_0, WAIT_TIMEOUT,
};
use windows::Win32::System::Registry::{
    HKEY, HKEY_CURRENT_USER, KEY_NOTIFY, KEY_READ, REG_BINARY, REG_NOTIFY_CHANGE_LAST_SET,
    REG_NOTIFY_CHANGE_NAME, REG_SZ, REG_VALUE_TYPE, RegCloseKey, RegNotifyChangeKeyValue,
    RegOpenKeyExW, RegQueryValueExW,
};
use windows::Win32::System::Threading::{CreateEventW, INFINITE, SetEvent, WaitForMultipleObjects};
use windows::core::PCWSTR;

const VIRTUAL_DESKTOPS_KEY: &str =
    r"Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops";
const VALUE_VIRTUAL_DESKTOP_IDS: &str = "VirtualDesktopIDs";
const VALUE_CURRENT_VIRTUAL_DESKTOP: &str = "CurrentVirtualDesktop";
const COALESCE_MS: u32 = 15;
const UNBLURRED_SAFETY_POLL_MS: u32 = 2_000;
const REOPEN_BACKOFF_MS: u32 = 500;

/// A single Windows 11 virtual desktop entry in slot order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopEntry {
    /// Canonical `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}` uppercase GUID.
    pub guid: String,
    /// 1-based slot position in `VirtualDesktopIDs`.
    pub index: usize,
    /// Optional custom name from `Desktops\{GUID}\Name`.
    pub name: Option<String>,
}

impl DesktopEntry {
    /// Human-readable label for tray menus and status lines.
    pub fn display_label(&self) -> String {
        match &self.name {
            Some(name) if !name.trim().is_empty() => {
                format!("Desktop {} ({})", self.index, name.trim())
            }
            _ => format!("Desktop {}", self.index),
        }
    }
}

/// Snapshot of Windows 11 virtual desktops and active selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DesktopSnapshot {
    pub desktops: Vec<DesktopEntry>,
    pub current_guid: Option<String>,
    pub error: Option<String>,
}

impl DesktopSnapshot {
    /// Returns the currently active `DesktopEntry`, if known and present in `desktops`.
    pub fn current_desktop(&self) -> Option<&DesktopEntry> {
        let current = self.current_guid.as_deref()?;
        self.desktops.iter().find(|d| d.guid.eq_ignore_ascii_case(current))
    }

    /// Formats the active desktop for tray status display.
    pub fn status_label(&self) -> String {
        if let Some(err) = &self.error {
            return format!("Error ({err})");
        }
        match self.current_desktop() {
            Some(entry) => format!("{} of {}", entry.display_label(), self.desktops.len()),
            None => {
                if self.current_guid.is_some() {
                    "Unknown desktop".to_string()
                } else {
                    "Unknown (switch desktop once)".to_string()
                }
            }
        }
    }
}

/// Normalizes a GUID string to canonical uppercase `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
pub fn normalize_guid(raw: &str) -> Option<String> {
    let trimmed = raw.trim();
    let inner = trimmed
        .strip_prefix('{')
        .and_then(|s| s.strip_suffix('}'))
        .unwrap_or(trimmed);

    let parts: Vec<&str> = inner.split('-').collect();
    if parts.len() != 5 {
        return None;
    }
    let expected_lens = [8, 4, 4, 4, 12];
    for (part, expected_len) in parts.iter().zip(expected_lens) {
        if part.len() != expected_len || !part.chars().all(|c| c.is_ascii_hexdigit()) {
            return None;
        }
    }
    Some(format!("{{{}}}", inner.to_ascii_uppercase()))
}

/// Parses a 16-byte mixed-endian Windows `GUID` into canonical `{XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX}`.
pub fn parse_guid_le(bytes: &[u8]) -> Option<String> {
    if bytes.len() != 16 {
        return None;
    }
    let d1 = u32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]);
    let d2 = u16::from_le_bytes([bytes[4], bytes[5]]);
    let d3 = u16::from_le_bytes([bytes[6], bytes[7]]);
    let d4 = &bytes[8..16];
    Some(format!(
        "{{{d1:08X}-{d2:04X}-{d3:04X}-{:02X}{:02X}-{:02X}{:02X}{:02X}{:02X}{:02X}{:02X}}}",
        d4[0], d4[1], d4[2], d4[3], d4[4], d4[5], d4[6], d4[7]
    ))
}

/// Parses `VirtualDesktopIDs` (`REG_BINARY`) into an ordered list of canonical GUID strings.
pub fn parse_desktop_id_list(bytes: &[u8]) -> Vec<String> {
    let (chunks, _) = bytes.as_chunks::<16>();
    chunks.iter().filter_map(|c| parse_guid_le(c)).collect()
}

/// Builds a `DesktopSnapshot` from raw registry byte blobs and optional desktop names.
pub fn build_snapshot_from_bytes<F>(
    ids_bytes: Option<&[u8]>,
    current_bytes: Option<&[u8]>,
    mut lookup_name: F,
) -> DesktopSnapshot
where
    F: FnMut(&str) -> Option<String>,
{
    let Some(ids_raw) = ids_bytes else {
        return DesktopSnapshot {
            desktops: Vec::new(),
            current_guid: None,
            error: Some("VirtualDesktopIDs missing".to_string()),
        };
    };

    if ids_raw.len() % 16 != 0 {
        return DesktopSnapshot {
            desktops: Vec::new(),
            current_guid: None,
            error: Some("VirtualDesktopIDs malformed".to_string()),
        };
    }

    let guids = parse_desktop_id_list(ids_raw);
    let desktops = guids
        .into_iter()
        .enumerate()
        .map(|(idx, guid)| {
            let name = lookup_name(&guid);
            DesktopEntry {
                guid,
                index: idx + 1,
                name,
            }
        })
        .collect();

    let current_guid = current_bytes.and_then(parse_guid_le);

    DesktopSnapshot {
        desktops,
        current_guid,
        error: None,
    }
}

/// Reads the current virtual desktop state directly from the Windows registry.
pub fn read_snapshot() -> DesktopSnapshot {
    let key = match RegKeyHandle::open(HKEY_CURRENT_USER, VIRTUAL_DESKTOPS_KEY, KEY_READ.0) {
        Ok(k) => k,
        Err(err) => {
            return DesktopSnapshot {
                desktops: Vec::new(),
                current_guid: None,
                error: Some(err),
            };
        }
    };
    read_snapshot_from_key(key.0)
}

fn read_snapshot_from_key(hkey: HKEY) -> DesktopSnapshot {
    let ids_bytes = match query_binary_value(hkey, VALUE_VIRTUAL_DESKTOP_IDS) {
        Ok(v) => v,
        Err(err) => {
            return DesktopSnapshot {
                desktops: Vec::new(),
                current_guid: None,
                error: Some(err),
            };
        }
    };

    let current_bytes = match query_binary_value(hkey, VALUE_CURRENT_VIRTUAL_DESKTOP) {
        Ok(v) => v,
        Err(err) => {
            return DesktopSnapshot {
                desktops: Vec::new(),
                current_guid: None,
                error: Some(err),
            };
        }
    };

    build_snapshot_from_bytes(ids_bytes.as_deref(), current_bytes.as_deref(), |guid| {
        read_desktop_name(hkey, guid)
    })
}

fn read_desktop_name(parent_key: HKEY, guid: &str) -> Option<String> {
    let sub_path = format!(r"Desktops\{guid}");
    let sub_key = RegKeyHandle::open(parent_key, &sub_path, KEY_READ.0).ok()?;
    query_string_value(sub_key.0, "Name").ok().flatten()
}

/// Handle to the background registry watcher thread.
pub struct DesktopWatcherHandle {
    stop_flag: Arc<AtomicBool>,
    refresh_flag: Arc<AtomicBool>,
    control_event: Arc<SyncHandle>,
    join: Option<JoinHandle<()>>,
}

impl DesktopWatcherHandle {
    /// Returns a thread-safe callback that triggers an immediate registry re-read.
    pub fn refresh_notifier(&self) -> Arc<dyn Fn() + Send + Sync> {
        let refresh_flag = Arc::clone(&self.refresh_flag);
        let control_event = Arc::clone(&self.control_event);
        Arc::new(move || {
            refresh_flag.store(true, Ordering::Release);
            unsafe {
                let _ = SetEvent(control_event.0);
            }
        })
    }

    /// Returns a thread-safe callback that wakes the wait loop (e.g. to update poll timeout)
    /// without forcing a duplicate snapshot if nothing changed.
    pub fn wake_notifier(&self) -> Arc<dyn Fn() + Send + Sync> {
        let control_event = Arc::clone(&self.control_event);
        Arc::new(move || unsafe {
            let _ = SetEvent(control_event.0);
        })
    }

    /// Requests an immediate registry re-read (e.g. after TaskbarCreated or power resume).
    pub fn trigger_refresh(&self) {
        self.refresh_flag.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.control_event.0);
        }
    }

    /// Signals the watcher thread to stop and waits for it to exit.
    pub fn stop(&mut self) {
        self.stop_flag.store(true, Ordering::Release);
        unsafe {
            let _ = SetEvent(self.control_event.0);
        }
        if let Some(join) = self.join.take() {
            let _ = join.join();
        }
    }
}

impl Drop for DesktopWatcherHandle {
    fn drop(&mut self) {
        self.stop();
    }
}

struct SyncHandle(HANDLE);
unsafe impl Send for SyncHandle {}
unsafe impl Sync for SyncHandle {}

impl Drop for SyncHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = CloseHandle(self.0);
            }
        }
    }
}

struct RegKeyHandle(HKEY);

impl RegKeyHandle {
    fn open(root: HKEY, subkey: &str, access: u32) -> Result<Self, String> {
        let wide = to_wide_null(subkey);
        let mut hkey = HKEY::default();
        let status = unsafe {
            RegOpenKeyExW(
                root,
                PCWSTR(wide.as_ptr()),
                Some(0),
                windows::Win32::System::Registry::REG_SAM_FLAGS(access),
                &mut hkey,
            )
        };
        if status == ERROR_SUCCESS {
            Ok(Self(hkey))
        } else {
            Err(format!("RegOpenKeyExW failed ({})", status.0))
        }
    }
}

impl Drop for RegKeyHandle {
    fn drop(&mut self) {
        if !self.0.is_invalid() {
            unsafe {
                let _ = RegCloseKey(self.0);
            }
        }
    }
}

/// Spawns a dedicated OS thread that watches Windows 11 virtual desktop registry changes.
pub fn spawn_watcher(
    tx: mpsc::UnboundedSender<DesktopSnapshot>,
    safety_poll_unblurred: Arc<AtomicBool>,
) -> Result<DesktopWatcherHandle, String> {
    let reg_event = unsafe {
        CreateEventW(None, false, false, None)
            .map_err(|e| format!("CreateEventW(reg_event) failed: {e}"))?
    };
    let control_event = unsafe {
        CreateEventW(None, false, false, None).map_err(|e| {
            let _ = CloseHandle(reg_event);
            format!("CreateEventW(control_event) failed: {e}")
        })?
    };

    let reg_event_wrap = SyncHandle(reg_event);
    let control_event_wrap = Arc::new(SyncHandle(control_event));
    let control_for_thread = Arc::clone(&control_event_wrap);

    let stop_flag = Arc::new(AtomicBool::new(false));
    let refresh_flag = Arc::new(AtomicBool::new(false));

    let stop_clone = Arc::clone(&stop_flag);
    let refresh_clone = Arc::clone(&refresh_flag);

    let join = thread::Builder::new()
        .name("desktop-watcher".to_string())
        .spawn(move || {
            let reg_guard = reg_event_wrap;
            let control_handle = control_for_thread.0;
            let mut key: Option<RegKeyHandle> = None;
            let mut watch_armed = false;
            let mut last_sent: Option<DesktopSnapshot> = None;

            while !stop_clone.load(Ordering::Acquire) {
                if key.is_none() {
                    watch_armed = false;
                    match RegKeyHandle::open(
                        HKEY_CURRENT_USER,
                        VIRTUAL_DESKTOPS_KEY,
                        (KEY_READ | KEY_NOTIFY).0,
                    ) {
                        Ok(opened) => key = Some(opened),
                        Err(err) => {
                            let err_snap = DesktopSnapshot {
                                desktops: Vec::new(),
                                current_guid: None,
                                error: Some(err),
                            };
                            if last_sent.as_ref() != Some(&err_snap) {
                                let _ = tx.send(err_snap.clone());
                                last_sent = Some(err_snap);
                            }
                            let handles = [control_handle];
                            unsafe {
                                let _ = WaitForMultipleObjects(&handles, false, REOPEN_BACKOFF_MS);
                            }
                            continue;
                        }
                    }
                }

                let hkey = key.as_ref().unwrap().0;

                // Arm the one-shot watch ONLY when not already armed, and BEFORE reading values.
                let mut notify_err: Option<String> = None;
                if !watch_armed {
                    let notify_status = unsafe {
                        RegNotifyChangeKeyValue(
                            hkey,
                            true,
                            REG_NOTIFY_CHANGE_LAST_SET | REG_NOTIFY_CHANGE_NAME,
                            Some(reg_guard.0),
                            true,
                        )
                    };
                    if notify_status == ERROR_KEY_DELETED {
                        key = None;
                        watch_armed = false;
                        continue;
                    } else if notify_status != ERROR_SUCCESS {
                        key = None;
                        watch_armed = false;
                        notify_err =
                            Some(format!("RegNotifyChangeKeyValue failed ({})", notify_status.0));
                    } else {
                        watch_armed = true;
                    }
                }

                let snap = if let Some(err) = notify_err {
                    DesktopSnapshot {
                        desktops: Vec::new(),
                        current_guid: None,
                        error: Some(err),
                    }
                } else {
                    read_snapshot_from_key(hkey)
                };

                let force_send = refresh_clone.swap(false, Ordering::AcqRel);
                if force_send || last_sent.as_ref() != Some(&snap) {
                    let _ = tx.send(snap.clone());
                    last_sent = Some(snap);
                }

                if key.is_none() {
                    let handles = [control_handle];
                    unsafe {
                        let _ = WaitForMultipleObjects(&handles, false, REOPEN_BACKOFF_MS);
                    }
                    continue;
                }

                let timeout = if safety_poll_unblurred.load(Ordering::Acquire) {
                    UNBLURRED_SAFETY_POLL_MS
                } else {
                    INFINITE
                };

                let handles = [reg_guard.0, control_handle];
                let wait_res: WAIT_EVENT =
                    unsafe { WaitForMultipleObjects(&handles, false, timeout) };

                if wait_res == WAIT_OBJECT_0 {
                    watch_armed = false;
                    // Coalesce burst registry writes while keeping stop/shutdown instantaneous.
                    let ctrl = [control_handle];
                    unsafe {
                        let _ = WaitForMultipleObjects(&ctrl, false, COALESCE_MS);
                    }
                } else if wait_res == WAIT_TIMEOUT {
                    // Safety reconciliation wake while unblurred; keep existing watch armed.
                    continue;
                }
            }
        })
        .map_err(|e| format!("failed to spawn desktop-watcher thread: {e}"))?;

    Ok(DesktopWatcherHandle {
        stop_flag,
        refresh_flag,
        control_event: control_event_wrap,
        join: Some(join),
    })
}

fn query_binary_value(hkey: HKEY, name: &str) -> Result<Option<Vec<u8>>, String> {
    let wide = to_wide_null(name);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut len: u32 = 0;
    let first = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut len),
        )
    };
    if first == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if first != ERROR_SUCCESS && first != ERROR_MORE_DATA {
        return Err(format!("RegQueryValueExW({name}) size failed ({})", first.0));
    }
    if reg_type != REG_BINARY {
        return Err(format!("RegQueryValueExW({name}) unexpected type {}", reg_type.0));
    }

    let mut buf = vec![0u8; len as usize];
    let mut actual_len = len;
    let second = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(buf.as_mut_ptr()),
            Some(&mut actual_len),
        )
    };
    if second == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if second != ERROR_SUCCESS {
        return Err(format!("RegQueryValueExW({name}) read failed ({})", second.0));
    }
    buf.truncate(actual_len as usize);
    Ok(Some(buf))
}

fn query_string_value(hkey: HKEY, name: &str) -> Result<Option<String>, String> {
    let wide = to_wide_null(name);
    let mut reg_type = REG_VALUE_TYPE::default();
    let mut byte_len: u32 = 0;
    let first = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut reg_type),
            None,
            Some(&mut byte_len),
        )
    };
    if first == ERROR_FILE_NOT_FOUND {
        return Ok(None);
    }
    if first != ERROR_SUCCESS && first != ERROR_MORE_DATA {
        return Err(format!("RegQueryValueExW({name}) size failed ({})", first.0));
    }
    if reg_type != REG_SZ {
        return Ok(None);
    }
    if byte_len < 2 {
        return Ok(Some(String::new()));
    }

    let mut words = vec![0u16; (byte_len as usize).div_ceil(2)];
    let mut actual_bytes = (words.len() * 2) as u32;
    let second = unsafe {
        RegQueryValueExW(
            hkey,
            PCWSTR(wide.as_ptr()),
            None,
            Some(&mut reg_type),
            Some(words.as_mut_ptr() as *mut u8),
            Some(&mut actual_bytes),
        )
    };
    if second != ERROR_SUCCESS {
        return Err(format!("RegQueryValueExW({name}) read failed ({})", second.0));
    }

    let word_len = (actual_bytes as usize) / 2;
    let slice = &words[..word_len.min(words.len())];
    let trimmed = match slice.iter().position(|&c| c == 0) {
        Some(pos) => &slice[..pos],
        None => slice,
    };
    Ok(Some(String::from_utf16_lossy(trimmed)))
}

fn to_wide_null(s: &str) -> Vec<u16> {
    OsStr::new(s).encode_wide().chain(std::iter::once(0)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_guid_le_matches_windows_mixed_endian_layout() {
        // Real Windows 11 24H2 CurrentVirtualDesktop bytes for {4A2C2BB1-B83A-4805-8154-92E5821206D8}
        let raw: [u8; 16] = [
            0xB1, 0x2B, 0x2C, 0x4A, // Data1 LE
            0x3A, 0xB8, // Data2 LE
            0x05, 0x48, // Data3 LE
            0x81, 0x54, 0x92, 0xE5, 0x82, 0x12, 0x06, 0xD8, // Data4 BE
        ];
        assert_eq!(
            parse_guid_le(&raw).as_deref(),
            Some("{4A2C2BB1-B83A-4805-8154-92E5821206D8}")
        );
    }

    #[test]
    fn parse_desktop_id_list_slices_16_byte_entries() {
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&[
            0xBB, 0x99, 0x49, 0xC7, 0x7F, 0x8B, 0x47, 0x4C, 0x95, 0xDC, 0x90, 0xC2, 0x50, 0xC4,
            0x8B, 0x74,
        ]);
        bytes.extend_from_slice(&[
            0x9A, 0x7B, 0x70, 0x53, 0xD5, 0x4B, 0xCC, 0x4A, 0x8E, 0xC9, 0xBC, 0xF1, 0x57, 0x72,
            0x11, 0xAC,
        ]);
        let list = parse_desktop_id_list(&bytes);
        assert_eq!(
            list,
            vec![
                "{C74999BB-8B7F-4C47-95DC-90C250C48B74}".to_string(),
                "{53707B9A-4BD5-4ACC-8EC9-BCF1577211AC}".to_string(),
            ]
        );
    }

    #[test]
    fn build_snapshot_handles_missing_current_desktop_safely() {
        let ids: [u8; 32] = [
            0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, //
            0x02, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 2, //
        ];
        let snap = build_snapshot_from_bytes(Some(&ids), None, |guid| {
            if guid.ends_with("0002}") {
                Some("Stream".to_string())
            } else {
                None
            }
        });
        assert!(snap.error.is_none());
        assert_eq!(snap.desktops.len(), 2);
        assert_eq!(snap.desktops[0].display_label(), "Desktop 1");
        assert_eq!(snap.desktops[1].display_label(), "Desktop 2 (Stream)");
        assert!(snap.current_guid.is_none());
        assert!(snap.current_desktop().is_none());
    }

    #[test]
    fn build_snapshot_rejects_malformed_ids_blob() {
        let bad = [1u8, 2, 3];
        let snap = build_snapshot_from_bytes(Some(&bad), None, |_| None);
        assert!(snap.error.is_some());
        assert!(snap.desktops.is_empty());
    }

    #[test]
    fn normalize_guid_accepts_braced_and_unbraced_case_insensitive() {
        assert_eq!(
            normalize_guid("53707b9a-4bd5-4acc-8ec9-bcf1577211ac").as_deref(),
            Some("{53707B9A-4BD5-4ACC-8EC9-BCF1577211AC}")
        );
        assert_eq!(
            normalize_guid("{53707b9a-4bd5-4acc-8ec9-bcf1577211ac}").as_deref(),
            Some("{53707B9A-4BD5-4ACC-8EC9-BCF1577211AC}")
        );
        assert_eq!(normalize_guid("not-a-guid"), None);
    }

    #[test]
    fn status_label_reports_error_unknown_and_active_desktop() {
        let err_snap = DesktopSnapshot {
            desktops: Vec::new(),
            current_guid: None,
            error: Some("denied".to_string()),
        };
        assert_eq!(err_snap.status_label(), "Error (denied)");

        let missing_current = DesktopSnapshot {
            desktops: vec![DesktopEntry {
                guid: "{11111111-1111-1111-1111-111111111111}".to_string(),
                index: 1,
                name: None,
            }],
            current_guid: None,
            error: None,
        };
        assert_eq!(
            missing_current.status_label(),
            "Unknown (switch desktop once)"
        );

        let active = DesktopSnapshot {
            desktops: vec![
                DesktopEntry {
                    guid: "{11111111-1111-1111-1111-111111111111}".to_string(),
                    index: 1,
                    name: None,
                },
                DesktopEntry {
                    guid: "{22222222-2222-2222-2222-222222222222}".to_string(),
                    index: 2,
                    name: Some("Stream".to_string()),
                },
            ],
            current_guid: Some("{22222222-2222-2222-2222-222222222222}".to_string()),
            error: None,
        };
        assert_eq!(active.status_label(), "Desktop 2 (Stream) of 2");
    }
}
