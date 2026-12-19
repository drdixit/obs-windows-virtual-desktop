# OBS Windows Virtual Desktop

Screen sharing on Windows gets risky the second you switch virtual desktops. A quick `Win + Ctrl + Left` puts private chats, terminals, or email straight onto your OBS recording or stream.

This small Windows 11 tray app watches your active virtual desktop and toggles a blur source or group in OBS Studio over WebSocket v5. Pick one safe desktop, such as Desktop 4. While that desktop is active, the app hides your blur item so your screen shows. Switch anywhere else and the blur comes right back.

## Why it fails closed

Privacy tools should break on the safe side. At startup, before the first desktop switch after signing in, when a desktop read fails, or if you close your target desktop, the app keeps the blur visible. Switching away from your target desktop turns the blur on immediately. Switching into your target desktop waits `50` ms by default so the Windows slide animation settles first.

Target matching uses the desktop's persistent Windows GUID instead of its slot number. If you have five desktops and close Desktop 2, Windows shifts Desktop 5 into slot 4. Matching by GUID stops that shift from exposing the wrong desktop. When you quit from the tray, the app tries for `300` ms to turn the blur back on before closing the socket.

## Setup in OBS Studio

1. Open OBS Studio and enable **Tools > WebSocket Server Settings > Enable WebSocket server** on port `4455`.
2. Add your blur overlay source or group, such as `blur_display`, above your display capture source and leave it visible.
3. If you switch across multiple OBS scenes, put your display capture and blur source in a shared nested scene and pick that scene in the tray.

## First run and tray menu

Download `obs-windows-virtual-desktop.exe` from the GitHub Releases page or build it from source, then run it. It sits in the Windows system tray with no console window.

Click the tray icon to open the menu:

- **Enable Automation** turns automatic visibility updates on or off.
- **Target Desktop** lists active Windows 11 virtual desktops by slot number and custom name.
- **OBS Scene** lists scenes from OBS.
- **OBS Source** lists sources, groups, and nested scenes inside the selected scene.
- **Reconnect OBS**, **Open Config**, and **Reload Config** manage the WebSocket connection and settings file.

The tray icon color shows the current state. Blue means blurred and protected, red means your target desktop is live and unblurred, amber means OBS is disconnected or waiting on authentication, and gray means automation is paused.

## Configuration

Settings live at `%APPDATA%\obs-windows-virtual-desktop\config.toml`, created automatically on first launch:

```toml
[obs]
host = "127.0.0.1"
port = 4455
password = ""
scene = "Main"
source = "blur_display"

[target]
desktop_guid = "{53707B9A-4BD5-4ACC-8EC9-BCF1577211AC}"
desktop_label = "Desktop 4"

[behavior]
automation_enabled = true
unblur_delay_ms = 50
```

Set `password` under `[obs]` if OBS WebSocket authentication is enabled, save the file, and click **Reload Config** in the tray. You can also pass `--config path\to\config.toml` at startup.

## How detection works

Microsoft's public `IVirtualDesktopManager` COM interface only checks individual window handles and cannot list desktops or report the active desktop globally. Undocumented internal COM interfaces change vtable layouts across Windows 11 builds. Instead, this app watches `HKCU\Software\Microsoft\Windows\CurrentVersion\Explorer\VirtualDesktops` with Win32 `RegNotifyChangeKeyValue`, parses the mixed-endian 16-byte GUIDs in `VirtualDesktopIDs` and `CurrentVirtualDesktop`, and reads custom names from `Desktops\{GUID}\Name`.

While the screen is blurred, the watcher thread blocks on a kernel event and uses zero CPU. While your target desktop is unblurred, it also runs a 2-second safety check in case Windows Explorer misses a registry flush.

## Build and test

```powershell
cargo test
cargo clippy --all-targets -- -D warnings
cargo build --release
```

The release build outputs a single standalone binary at `target\release\obs-windows-virtual-desktop.exe` at roughly 800 KB, with no C or C++ code and no OBS plugin required.

## License

MIT. See [LICENSE](LICENSE).
