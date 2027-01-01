//! Standalone executable wrapping the AllTogetherPlugin host (`AllTogetherPlugin.exe` on Windows,
//! `AllTogetherPlugin` on Linux).
//!
//! Uses nih-plug's standalone wrapper (vendored with a runtime-reconfigurable audio/MIDI backend)
//! for the GUI, audio output (WASAPI or ASIO on Windows, ALSA on Linux, via CPAL) and MIDI
//! (midir). Output engine, device, sample rate, bit depth, buffer size and MIDI input/output are
//! selected from the Settings tab and persisted in
//! `%APPDATA%\AllTogetherPlugin\standalone-audio-settings.json` (Linux:
//! `~/.config/AllTogetherPlugin/standalone-audio-settings.json`). The session (graph, modules,
//! macros and hosted plugin states) is automatically saved to `standalone-autosave.json` on exit
//! and restored on the next launch. Run `AllTogetherPlugin.exe --help` for the command line
//! options (used as first-launch defaults and for the JACK/dummy backends).

use nih_plug::prelude::*;
use together_plugin::AllTogetherPluginStandalone;

fn main() {
    install_window_icon();
    // `args_os` never panics on non-Unicode arguments; nih-plug's standalone parser expects
    // UTF-8 strings, so invalid sequences are lossily converted for option parsing.
    let args: Vec<String> = std::env::args_os()
        .map(|arg| arg.to_string_lossy().into_owned())
        .collect();
    if !nih_export_standalone_with_args::<AllTogetherPluginStandalone, _>(args) {
        std::process::exit(1);
    }
}

/// Applies the icon embedded in the executable to the top-level standalone window. baseview
/// registers its window class without an icon, so the window would otherwise keep the generic
/// system icon; a small helper thread waits for the window to appear and sends `WM_SETICON`
/// with the big and small icons (the audio thread is never involved).
#[cfg(target_os = "windows")]
fn install_window_icon() {
    let _ = std::thread::Builder::new()
        .name("alltogether-window-icon".to_string())
        .spawn(|| {
            use windows::core::PCWSTR;
            use windows::Win32::Foundation::{BOOL, HWND, LPARAM, WPARAM};
            use windows::Win32::System::LibraryLoader::GetModuleHandleW;
            use windows::Win32::System::Threading::GetCurrentProcessId;
            use windows::Win32::UI::WindowsAndMessaging::{
                EnumWindows, GetSystemMetrics, GetWindowTextLengthW, GetWindowTextW,
                GetWindowThreadProcessId, IsWindowVisible, LoadImageW, SendMessageW, ICON_BIG,
                ICON_SMALL, IMAGE_FLAGS, IMAGE_ICON, SM_CXICON, SM_CXSMICON, SM_CYICON,
                SM_CYSMICON, WM_SETICON,
            };

            struct WindowSearch {
                process_id: u32,
                hwnd: Option<HWND>,
            }

            unsafe extern "system" fn find_main_window(hwnd: HWND, lparam: LPARAM) -> BOOL {
                // SAFETY: `lparam` points to the `WindowSearch` owned by `EnumWindows` caller and
                // remains valid for the whole enumeration.
                let search = unsafe { &mut *(lparam.0 as *mut WindowSearch) };
                if search.hwnd.is_some() {
                    return BOOL(0);
                }
                let mut process_id = 0u32;
                // SAFETY: `hwnd` comes from EnumWindows and `process_id` is a valid out pointer.
                unsafe {
                    GetWindowThreadProcessId(hwnd, Some(&mut process_id));
                }
                // SAFETY: visibility and window text queries only inspect an existing window.
                if process_id != search.process_id || !unsafe { IsWindowVisible(hwnd) }.as_bool() {
                    return BOOL(1);
                }
                // SAFETY: querying the title length of a window handle from EnumWindows.
                let length = unsafe { GetWindowTextLengthW(hwnd) };
                if length <= 0 {
                    return BOOL(1);
                }
                let mut buffer = vec![0u16; length as usize + 1];
                // SAFETY: `buffer` is sized for the title plus a NUL terminator.
                let copied = unsafe { GetWindowTextW(hwnd, &mut buffer) };
                if copied > 0
                    && String::from_utf16_lossy(&buffer[..copied as usize]) == "AllTogetherPlugin"
                {
                    search.hwnd = Some(hwnd);
                    return BOOL(0);
                }
                BOOL(1)
            }

            for _ in 0..600 {
                let mut search = WindowSearch {
                    process_id: 0,
                    hwnd: None,
                };
                // SAFETY: `GetCurrentProcessId` takes no arguments.
                search.process_id = unsafe { GetCurrentProcessId() };
                let search_ptr = &mut search as *mut WindowSearch as isize;
                // SAFETY: `search_ptr` stays valid until EnumWindows returns; the callback only
                // mutates that `WindowSearch` and reads window metadata.
                unsafe {
                    let _ = EnumWindows(Some(find_main_window), LPARAM(search_ptr));
                }
                if let Some(hwnd) = search.hwnd {
                    // SAFETY: returns the executable module handle; the icon resource with ID 1
                    // is embedded by `standalone/build.rs`.
                    if let Ok(module) = unsafe { GetModuleHandleW(None) } {
                        // SAFETY: system metric queries take no pointers.
                        let (big_width, big_height, small_width, small_height) = unsafe {
                            (
                                GetSystemMetrics(SM_CXICON),
                                GetSystemMetrics(SM_CYICON),
                                GetSystemMetrics(SM_CXSMICON),
                                GetSystemMetrics(SM_CYSMICON),
                            )
                        };
                        // MAKEINTRESOURCE(1): the integer resource ID 1 encoded as a PCWSTR.
                        let resource = PCWSTR(std::ptr::without_provenance::<u16>(1));
                        // SAFETY: `module` is the executable instance and ID 1 is its icon resource.
                        let big = unsafe {
                            LoadImageW(
                                module,
                                resource,
                                IMAGE_ICON,
                                big_width,
                                big_height,
                                IMAGE_FLAGS(0),
                            )
                        };
                        // SAFETY: same icon resource, loaded at the small icon size.
                        let small = unsafe {
                            LoadImageW(
                                module,
                                resource,
                                IMAGE_ICON,
                                small_width,
                                small_height,
                                IMAGE_FLAGS(0),
                            )
                        };
                        if let Ok(icon) = big {
                            // SAFETY: `hwnd` is the live top-level window; `icon` is a valid HICON.
                            unsafe {
                                SendMessageW(
                                    hwnd,
                                    WM_SETICON,
                                    WPARAM(ICON_BIG as usize),
                                    LPARAM(icon.0),
                                );
                            }
                        }
                        if let Ok(icon) = small {
                            // SAFETY: same window, valid HICON for the small icon slot.
                            unsafe {
                                SendMessageW(
                                    hwnd,
                                    WM_SETICON,
                                    WPARAM(ICON_SMALL as usize),
                                    LPARAM(icon.0),
                                );
                            }
                        }
                    }
                    return;
                }
                std::thread::sleep(std::time::Duration::from_millis(25));
            }
        });
}

#[cfg(not(target_os = "windows"))]
fn install_window_icon() {}
