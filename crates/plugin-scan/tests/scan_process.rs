//! Integration tests for out-of-process scanning with the real locally built nih-plug examples.
//! No system plugin is ever loaded: only `target/bundled` test plugins and tiny fixture DLLs
//! compiled by the test into a temp directory are used.

use std::fs;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use host_core::PluginFormat;
use plugin_scan::{
    discover_plugins, scan_plugins, CacheEntry, DiscoveredPlugin, PluginCategory, ScanStatus,
    DEFAULT_SCAN_TIMEOUT,
};

static FIXTURE_COUNTER: AtomicU64 = AtomicU64::new(0);

fn workspace_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .expect("crates dir")
        .parent()
        .expect("workspace root")
        .to_path_buf()
}

fn bundled_dir() -> PathBuf {
    workspace_root().join("target").join("bundled")
}

fn scanner_exe() -> PathBuf {
    PathBuf::from(env!("CARGO_BIN_EXE_together-plugin-scan"))
}

fn discovered_in_bundled(name: &str) -> DiscoveredPlugin {
    let path = bundled_dir().join(name);
    let format = if name.ends_with(".clap") {
        PluginFormat::Clap
    } else {
        PluginFormat::Vst3
    };
    assert!(path.exists(), "missing test plugin '{}'", path.display());
    DiscoveredPlugin { path, format }
}

fn no_cancel() -> bool {
    false
}

fn scan_list(list: &[DiscoveredPlugin], timeout: Duration) -> (Vec<CacheEntry>, Duration) {
    let start = Instant::now();
    let entries = scan_plugins(
        &scanner_exe(),
        list,
        timeout,
        &no_cancel,
        &mut |_, _, _| {},
        &mut |_| {},
    );
    (entries, start.elapsed())
}

fn temp_dir(tag: &str) -> PathBuf {
    let counter = FIXTURE_COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = std::env::temp_dir()
        .join("TogetherPluginTests")
        .join(format!(
            "plugin-scan-it-{tag}-{}-{counter}",
            std::process::id()
        ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).expect("create temp fixture dir");
    dir
}

/// Compiles a minimal VST3-shaped DLL exporting `GetPluginFactory`. The body decides whether the
/// scan crashes (`abort()`) or hangs (`loop { sleep }`). `rustc` is used so the fixture is real
/// native code loaded by the scanner child process without adding a fixture crate to the workspace.
fn compile_fixture_dll(tag: &str, factory_body: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let source_path = dir.join("fixture.rs");
    let source = format!(
        "#![allow(non_snake_case)]\n\
         use std::ffi::c_void;\n\
         #[no_mangle]\n\
         pub extern \"system\" fn GetPluginFactory() -> *mut c_void {{\n\
         {factory_body}\n\
         }}\n"
    );
    fs::write(&source_path, source).expect("write fixture source");
    let dll_path = dir.join("fixture.dll");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .args(["--crate-type", "cdylib", "--edition=2021", "-O"])
        .arg(&source_path)
        .arg("-o")
        .arg(&dll_path)
        .output()
        .expect("run rustc for fixture");
    assert!(
        output.status.success(),
        "rustc fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    let plugin_path = dir.join(format!("{tag}.vst3"));
    fs::rename(&dll_path, &plugin_path).expect("rename fixture dll to .vst3");
    plugin_path
}

/// Compiles a tiny fake scanner executable that always writes an empty plugin list (`[]`).
fn compile_empty_scanner_exe(tag: &str) -> PathBuf {
    let dir = temp_dir(tag);
    let source_path = dir.join("empty_scanner.rs");
    let source = r#"
fn main() {
    let args: Vec<String> = std::env::args().collect();
    let mut output = None;
    let mut index = 1;
    while index < args.len() {
        if args[index] == "--output" && index + 1 < args.len() {
            output = Some(args[index + 1].clone());
            index += 2;
        } else {
            index += 1;
        }
    }
    let path = output.expect("--output argument");
    std::fs::write(path, "[]").expect("write empty scan result");
}
"#;
    fs::write(&source_path, source).expect("write empty scanner source");
    let exe_path = dir.join("empty_scanner.exe");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .args(["--crate-type", "bin", "--edition=2021", "-O"])
        .arg(&source_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("run rustc for empty scanner fixture");
    assert!(
        output.status.success(),
        "rustc empty scanner fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    exe_path
}

/// Compiles a fake scanner executable that writes an empty plugin list (`[]`). It counts its
/// invocations in `attempts.txt` and sleeps for `first_delay` only on the first run, so a retry
/// after a timeout succeeds immediately.
fn compile_retry_scanner_exe(tag: &str, first_delay: Duration) -> (PathBuf, PathBuf) {
    let dir = temp_dir(tag);
    let counter_path = dir.join("attempts.txt");
    let counter_literal = format!("{:?}", counter_path.to_string_lossy());
    let source_path = dir.join("retry_scanner.rs");
    let source = format!(
        r#"
fn main() {{
    let args: Vec<String> = std::env::args().collect();
    let mut output = None;
    let mut index = 1;
    while index < args.len() {{
        if args[index] == "--output" && index + 1 < args.len() {{
            output = Some(args[index + 1].clone());
            index += 2;
        }} else {{
            index += 1;
        }}
    }}
    let path = output.expect("--output argument");
    let counter_path = std::path::Path::new({counter_literal});
    let count: u32 = std::fs::read_to_string(counter_path)
        .ok()
        .and_then(|text| text.trim().parse().ok())
        .unwrap_or(0);
    let count = count + 1;
    std::fs::write(counter_path, count.to_string()).expect("write attempt counter");
    if count == 1 {{
        std::thread::sleep(std::time::Duration::from_millis({first_delay_ms}));
    }}
    std::fs::write(path, "[]").expect("write empty scan result");
}}
"#,
        counter_literal = counter_literal,
        first_delay_ms = first_delay.as_millis()
    );
    fs::write(&source_path, source).expect("write retry scanner source");
    let exe_path = dir.join("retry_scanner.exe");
    let rustc = std::env::var_os("RUSTC").unwrap_or_else(|| "rustc".into());
    let output = Command::new(rustc)
        .args(["--crate-type", "bin", "--edition=2021", "-O"])
        .arg(&source_path)
        .arg("-o")
        .arg(&exe_path)
        .output()
        .expect("run rustc for retry scanner fixture");
    assert!(
        output.status.success(),
        "rustc retry scanner fixture failed: {}",
        String::from_utf8_lossy(&output.stderr)
    );
    (exe_path, counter_path)
}

#[test]
fn timed_out_scan_is_retried_with_a_longer_timeout() {
    let (scanner, counter_path) =
        compile_retry_scanner_exe("retry_scanner", Duration::from_millis(1200));
    let dir = temp_dir("retry_plugin");
    let plugin_path = dir.join("Slow.vst3");
    fs::write(&plugin_path, b"slow fixture").expect("write slow fixture");
    let plugin = DiscoveredPlugin {
        path: plugin_path,
        format: PluginFormat::Vst3,
    };
    let timeout = Duration::from_millis(500);
    let start = Instant::now();
    let entries = scan_plugins(
        &scanner,
        std::slice::from_ref(&plugin),
        timeout,
        &no_cancel,
        &mut |_, _, _| {},
        &mut |_| {},
    );
    let elapsed = start.elapsed();
    assert!(
        entries.is_empty(),
        "the retry must succeed instead of recording a timeout: {entries:#?}"
    );
    let attempts = fs::read_to_string(&counter_path).expect("attempt counter");
    assert_eq!(attempts.trim(), "2", "the plugin must be attempted twice");
    assert!(
        elapsed < Duration::from_secs(10),
        "timeout + retry should stay prompt, took {elapsed:?}"
    );
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn empty_plugin_shell_is_skipped_without_failed_entry() {
    let scanner = compile_empty_scanner_exe("empty_shell_scanner");
    let dir = temp_dir("empty_shell_plugin");
    let module_path = dir.join("WaveShell1-VST3 14.21_x64.vst3");
    fs::write(&module_path, b"empty shell").expect("write empty shell");
    let plugin = DiscoveredPlugin {
        path: module_path,
        format: PluginFormat::Vst3,
    };
    let mut batches = 0usize;
    let entries = scan_plugins(
        &scanner,
        std::slice::from_ref(&plugin),
        Duration::from_secs(5),
        &no_cancel,
        &mut |_, _, _| {},
        &mut |entries: &[CacheEntry]| {
            if !entries.is_empty() {
                batches += 1;
            }
        },
    );
    assert!(entries.is_empty(), "{entries:#?}");
    assert_eq!(batches, 0, "an empty shell must not emit a cache entry");
}

#[test]
fn scan_process_extracts_metadata_for_vst3_and_clap() {
    let list = vec![
        discovered_in_bundled("gain.vst3"),
        discovered_in_bundled("gain.clap"),
        discovered_in_bundled("sine.vst3"),
    ];
    let (entries, elapsed) = scan_list(&list, DEFAULT_SCAN_TIMEOUT);
    assert_eq!(entries.len(), 3, "{entries:#?}");
    assert_eq!(entries.len(), list.len(), "{entries:#?}");

    let vst3 = entries
        .iter()
        .find(|entry| entry.path.ends_with("gain.vst3"))
        .expect("gain.vst3 entry");
    assert_eq!(vst3.status, ScanStatus::Ok, "{vst3:?}");
    assert_eq!(vst3.format, "VST3");
    assert_eq!(vst3.name, "Gain");
    assert!(!vst3.vendor.trim().is_empty(), "{vst3:?}");
    let vst3_id: String = vst3
        .plugin_id
        .chars()
        .filter(|c| *c != '-')
        .collect();
    assert_eq!(vst3_id.len(), 32, "{vst3:?}");
    assert!(vst3_id.chars().all(|c| c.is_ascii_hexdigit()));
    assert_eq!(vst3.category, PluginCategory::Effect);

    let clap = entries
        .iter()
        .find(|entry| entry.path.ends_with("gain.clap"))
        .expect("gain.clap entry");
    assert_eq!(clap.status, ScanStatus::Ok, "{clap:?}");
    assert_eq!(clap.format, "CLAP");
    assert_eq!(clap.name, "Gain");
    assert!(!clap.vendor.trim().is_empty(), "{clap:?}");
    assert!(!clap.plugin_id.trim().is_empty(), "{clap:?}");
    assert_eq!(clap.category, PluginCategory::Effect);

    let sine = entries
        .iter()
        .find(|entry| entry.path.ends_with("sine.vst3"))
        .expect("sine.vst3 entry");
    assert_eq!(sine.status, ScanStatus::Ok, "{sine:?}");
    assert_eq!(sine.name, "Sine Test Tone");
    assert_eq!(sine.category, PluginCategory::Instrument, "{sine:?}");

    assert!(
        elapsed < Duration::from_secs(30),
        "scanning 3 local plugins took {elapsed:?}"
    );
}

#[test]
fn crashing_plugin_is_marked_failed_and_scan_continues() {
    let crash_plugin = compile_fixture_dll(
        "crash_plugin",
        "    std::process::abort();\n    std::ptr::null_mut()",
    );
    let crash_entry = DiscoveredPlugin {
        path: crash_plugin,
        format: PluginFormat::Vst3,
    };
    let gain_entry = discovered_in_bundled("gain.vst3");
    let list = vec![crash_entry, gain_entry.clone()];
    let (entries, _) = scan_list(&list, Duration::from_secs(5));
    assert_eq!(entries.len(), 2, "{entries:#?}");

    let failed = entries
        .iter()
        .find(|entry| entry.path.ends_with("crash_plugin.vst3"))
        .expect("failed crash entry");
    assert_eq!(failed.status, ScanStatus::Failed, "{failed:?}");
    assert!(failed.is_failed());
    assert!(
        failed.error.as_deref().is_some_and(|error| !error.is_empty()),
        "{failed:?}"
    );
    assert_eq!(failed.format, "VST3");

    let gain = entries
        .iter()
        .find(|entry| entry.path.ends_with("gain.vst3"))
        .expect("gain entry after crash");
    assert_eq!(gain.status, ScanStatus::Ok, "{gain:?}");
    assert_eq!(gain.name, "Gain");
}

#[test]
fn hanging_plugin_times_out_and_scan_continues() {
    let hang_plugin = compile_fixture_dll(
        "hang_plugin",
        "    loop { std::thread::sleep(std::time::Duration::from_secs(60)); }",
    );
    let hang_entry = DiscoveredPlugin {
        path: hang_plugin,
        format: PluginFormat::Vst3,
    };
    let gain_entry = discovered_in_bundled("gain.clap");
    let list = vec![hang_entry, gain_entry];
    let timeout = Duration::from_millis(800);
    let (entries, elapsed) = scan_list(&list, timeout);
    assert_eq!(entries.len(), 2, "{entries:#?}");

    let failed = entries
        .iter()
        .find(|entry| entry.path.ends_with("hang_plugin.vst3"))
        .expect("timed out entry");
    assert_eq!(failed.status, ScanStatus::Failed, "{failed:?}");
    assert!(
        failed
            .error
            .as_deref()
            .is_some_and(|error| error.contains("timeout exceeded")),
        "{failed:?}"
    );

    let gain = entries
        .iter()
        .find(|entry| entry.path.ends_with("gain.clap"))
        .expect("gain entry after timeout");
    assert_eq!(gain.status, ScanStatus::Ok, "{gain:?}");
    assert_eq!(gain.name, "Gain");
    assert!(
        elapsed < Duration::from_secs(10),
        "timeout should kill the hanging child promptly, took {elapsed:?}"
    );
}

#[test]
fn discovery_of_bundled_directory_finds_both_formats() {
    let discovered = discover_plugins(&[bundled_dir()]);
    assert!(discovered
        .iter()
        .any(|plugin| plugin.path.ends_with("gain.vst3") && plugin.format == PluginFormat::Vst3));
    assert!(discovered
        .iter()
        .any(|plugin| plugin.path.ends_with("gain.clap") && plugin.format == PluginFormat::Clap));
    // VST3 bundle internals must not be discovered as separate plugins.
    assert!(!discovered
        .iter()
        .any(|plugin| plugin.path.components().any(|part| {
            let dir = part.as_os_str();
            dir == "x86_64-win" || dir == "x86_64-linux"
        })));
}
