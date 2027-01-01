//! Workspace xtask wrapper around nih-plug's bundler.
//!
//! `cargo xtask bundle together-plugin ...` builds and bundles:
//! - the standard instrument variant as VST3 (`target\bundled\AllTogetherPlugin.vst3`) and CLAP
//!   (`target\bundled\AllTogetherPlugin.clap`);
//! - the dedicated FX variant as VST3 (`target\bundled\AllTogetherPluginFX.vst3`) and CLAP
//!   (`target\bundled\AllTogetherPluginFX.clap`), compiled with
//!   `--no-default-features --features fx-plugin`;
//! - the standalone executable (`target\bundled\AllTogetherPlugin.exe`, built from the
//!   `together-standalone` package with nih-plug's standalone wrapper).
//!
//! It also builds the out-of-process plugin scanner helper (`together-plugin-scan.exe`) and
//! copies it inside both VST3 bundles and next to the CLAP files / standalone executable, so the
//! host can always locate it at runtime.

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;

use anyhow::{anyhow, bail, Context, Result};

/// Workspace target directory resolved once through `cargo metadata` (honours `.cargo/config.toml`
/// `build.target-dir` and the user's cargo config, not only `CARGO_TARGET_DIR`).
static RESOLVED_TARGET_DIR: OnceLock<PathBuf> = OnceLock::new();

const PLUGIN_PACKAGE: &str = "together-plugin";
const STANDALONE_PACKAGE: &str = "together-standalone";
const STANDALONE_BIN_NAME: &str = "AllTogetherPlugin";
const SCANNER_PACKAGE: &str = "plugin-scan";
#[cfg(target_os = "windows")]
const SCANNER_EXE_NAME: &str = "together-plugin-scan.exe";
#[cfg(not(target_os = "windows"))]
const SCANNER_EXE_NAME: &str = "together-plugin-scan";
const PLUGIN_LIB_NAME: &str = "together_plugin";
/// Feature of the `together-plugin` package that exports the `AllTogetherPlugin FX` VST3/CLAP class.
const FX_FEATURE: &str = "fx-plugin";
/// File/folder stem of the dedicated FX VST3 bundle and CLAP file.
const FX_BUNDLE_NAME: &str = "AllTogetherPluginFX";

fn main() -> Result<()> {
    // Always resolve bundler.toml, target/ and the copied artifacts from the workspace root,
    // even when `cargo xtask` is invoked from a subdirectory.
    if let Some(root) = Path::new(env!("CARGO_MANIFEST_DIR")).parent() {
        std::env::set_current_dir(root).context("Could not enter the workspace root directory")?;
    }
    if let Ok(metadata) = cargo_metadata::MetadataCommand::new()
        .manifest_path(
            Path::new(env!("CARGO_MANIFEST_DIR"))
                .parent()
                .context("xtask has no parent workspace directory")?
                .join("Cargo.toml"),
        )
        .no_deps()
        .exec()
    {
        let _ = RESOLVED_TARGET_DIR.set(metadata.target_directory.into_std_path_buf());
    }
    // Convert OsString arguments explicitly: `std::env::args()` panics on non-Unicode input.
    let args: Vec<String> = std::env::args_os()
        .skip(1)
        .map(|arg| {
            arg.into_string()
                .map_err(|_| anyhow!("non-Unicode command-line argument is not supported"))
        })
        .collect::<Result<_>>()?;
    let bundles_plugin = bundles_plugin(&args, PLUGIN_PACKAGE);
    // Build the FX variant first. The standard build below then leaves the standard DLL in
    // `target/<profile>/together_plugin.dll`, while the FX DLL lives in its own bundle.
    if bundles_plugin {
        build_and_copy_fx_bundle(&args)?;
    }
    nih_plug_xtask::main_with_args("cargo xtask", args.clone())?;
    if bundles_plugin {
        build_and_copy_standalone(&args)?;
        build_and_copy_scanner(&args)?;
        copy_branding_assets()?;
        copy_wavetable_assets()?;
    }
    Ok(())
}

fn copy_dir_recursive(source: &Path, destination: &Path) -> Result<()> {
    fs::create_dir_all(destination).with_context(|| {
        format!(
            "Could not create directory '{}'",
            destination.display()
        )
    })?;
    for entry in fs::read_dir(source)
        .with_context(|| format!("Could not read directory '{}'", source.display()))?
    {
        let entry = entry.context("Could not read a directory entry")?;
        let path = entry.path();
        let target = destination.join(entry.file_name());
        if path.is_dir() {
            copy_dir_recursive(&path, &target)?;
        } else if path.is_file() {
            fs::copy(&path, &target).with_context(|| {
                format!(
                    "Could not copy '{}' to '{}'",
                    path.display(),
                    target.display()
                )
            })?;
        }
    }
    Ok(())
}

/// Copies the bundled wavetable presets into `target/bundled/assets/wavetables` and into each
/// VST3 bundle so the Wavetable generator finds them when installed in a DAW.
fn copy_wavetable_assets() -> Result<()> {
    let workspace_root = std::env::current_dir().context("Could not read current directory")?;
    let source = workspace_root.join("assets").join("wavetables");
    if !source.is_dir() {
        return Ok(());
    }
    let bundled_dir = cargo_target_dir(&workspace_root).join("bundled");
    let destinations = vec![
        bundled_dir.join("assets").join("wavetables"),
        bundled_dir
            .join(format!("{}.vst3", bundle_name(PLUGIN_PACKAGE)))
            .join("Contents")
            .join(vst3_arch_dir())
            .join("assets")
            .join("wavetables"),
        fx_bundle_home(&workspace_root)
            .join("Contents")
            .join(vst3_arch_dir())
            .join("assets")
            .join("wavetables"),
    ];
    for destination in destinations {
        copy_dir_recursive(&source, &destination)?;
        eprintln!(
            "Copied wavetable presets to '{}'",
            display_relative(&destination, &workspace_root)
        );
    }
    Ok(())
}

/// Copies the AllTogetherPlugin branding assets (Linux desktop entry and PNG icons, Windows ICO)
/// into `target/bundled/` so release archives and Linux installations ship the application icon.
fn copy_branding_assets() -> Result<()> {
    let workspace_root = std::env::current_dir().context("Could not read current directory")?;
    let bundled_dir = cargo_target_dir(&workspace_root).join("bundled");
    fs::create_dir_all(&bundled_dir).context("Could not create the bundled directory")?;
    let assets_dir = workspace_root.join("assets");

    let desktop_source = assets_dir.join("AllTogetherPlugin.desktop");
    if desktop_source.is_file() {
        let destination = bundled_dir.join("AllTogetherPlugin.desktop");
        fs::copy(&desktop_source, &destination).with_context(|| {
            format!(
                "Could not copy desktop entry from '{}' to '{}'",
                desktop_source.display(),
                destination.display()
            )
        })?;
        eprintln!(
            "Copied Linux desktop entry to '{}'",
            display_relative(&destination, &workspace_root)
        );
    }

    let icons_source = assets_dir.join("icons");
    if icons_source.is_dir() {
        let icons_destination = bundled_dir.join("icons");
        fs::create_dir_all(&icons_destination).with_context(|| {
            format!(
                "Could not create icons directory '{}'",
                icons_destination.display()
            )
        })?;
        for entry in fs::read_dir(&icons_source).with_context(|| {
            format!(
                "Could not read icons directory '{}'",
                icons_source.display()
            )
        })? {
            let entry = entry.context("Could not read an icons directory entry")?;
            let path = entry.path();
            if path.extension().and_then(|extension| extension.to_str()) != Some("png") {
                continue;
            }
            let Some(file_name) = path.file_name() else {
                continue;
            };
            let destination = icons_destination.join(file_name);
            fs::copy(&path, &destination).with_context(|| {
                format!(
                    "Could not copy icon from '{}' to '{}'",
                    path.display(),
                    destination.display()
                )
            })?;
        }
        eprintln!(
            "Copied application icons to '{}'",
            display_relative(&icons_destination, &workspace_root)
        );
    }

    let ico_source = assets_dir.join("AllTogetherPlugin.ico");
    if ico_source.is_file() {
        let destination = bundled_dir.join("AllTogetherPlugin.ico");
        fs::copy(&ico_source, &destination).with_context(|| {
            format!(
                "Could not copy Windows icon from '{}' to '{}'",
                ico_source.display(),
                destination.display()
            )
        })?;
        eprintln!(
            "Copied Windows icon to '{}'",
            display_relative(&destination, &workspace_root)
        );
    }
    Ok(())
}

/// Detects `bundle <package>` / `bundle -p <package>` invocations for the host plugin.
fn bundles_plugin(args: &[String], package: &str) -> bool {
    if !matches!(
        args.first().map(String::as_str),
        Some("bundle") | Some("bundle-universal")
    ) {
        return false;
    }
    let mut iter = args.iter().skip(1);
    while let Some(arg) = iter.next() {
        if arg == "-p" {
            if iter.next().map(String::as_str) == Some(package) {
                return true;
            }
        } else if arg == package {
            return true;
        } else if arg == "--profile" || arg == "--target" {
            let _ = iter.next();
        }
    }
    false
}

/// Reads the human-readable plugin name from `bundler.toml` (`[package] name = "..."`).
fn bundle_name(package: &str) -> String {
    let Ok(text) = fs::read_to_string("bundler.toml") else {
        return package.to_string();
    };
    let mut in_section = false;
    for line in text.lines() {
        let line = line.trim();
        if line.starts_with('[') && line.ends_with(']') {
            in_section = &line[1..line.len() - 1] == package;
            continue;
        }
        if !in_section {
            continue;
        }
        if let Some(rest) = line.strip_prefix("name") {
            if let Some(value) = rest.trim_start().strip_prefix('=') {
                let value = value.trim().trim_matches('"').trim_matches('\'');
                if !value.is_empty() {
                    return value.to_string();
                }
            }
        }
    }
    package.to_string()
}

/// Build-related flags extracted from the xtask arguments (`--release`, `--profile`, `--target`).
struct BuildOptions {
    /// Flags forwarded verbatim to `cargo build`.
    cargo_flags: Vec<String>,
    /// Directory inside `target[/<target>]` holding the built artifacts (`debug`, `release`, custom).
    profile_dir: String,
    /// Optional cross-compilation target triple.
    target: Option<String>,
}

fn profile_dir_for(name: &str) -> Result<String> {
    match name {
        "release" => Ok("release".to_string()),
        // Built-in Cargo profiles that are not named after their output directory are not
        // understood by the upstream nih-plug bundler lookup either: reject them clearly.
        "dev" | "debug" | "test" | "bench" => bail!(
            "profile '{name}' is not supported by the bundler; use --release or a custom --profile <name>"
        ),
        "" => bail!("--profile requires a non-empty profile name"),
        other => Ok(other.to_string()),
    }
}

fn build_options(args: &[String]) -> Result<BuildOptions> {
    let mut cargo_flags = Vec::new();
    let mut profile_dir = "debug".to_string();
    let mut explicit_profile: Option<String> = None;
    let mut release = false;
    let mut target: Option<String> = None;
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        match arg {
            "--release" => {
                cargo_flags.push(arg.to_string());
                release = true;
                profile_dir = "release".to_string();
            }
            "--profile" => {
                let value = args
                    .get(index + 1)
                    .context("--profile requires a profile name")?;
                cargo_flags.push(arg.to_string());
                cargo_flags.push(value.clone());
                explicit_profile = Some(value.clone());
                index += 1;
            }
            "--target" => {
                let value = args
                    .get(index + 1)
                    .context("--target requires a target triple")?;
                cargo_flags.push(arg.to_string());
                cargo_flags.push(value.clone());
                target = Some(value.clone());
                index += 1;
            }
            value if value.starts_with("--profile=") => {
                cargo_flags.push(value.to_string());
                explicit_profile = Some(value["--profile=".len()..].to_string());
            }
            value if value.starts_with("--target=") => {
                cargo_flags.push(value.to_string());
                target = Some(value["--target=".len()..].to_string());
            }
            _ => {}
        }
        index += 1;
    }
    if release && explicit_profile.is_some() {
        bail!("--release and --profile cannot be used together");
    }
    if let Some(profile) = explicit_profile {
        profile_dir = profile_dir_for(&profile)?;
    }
    if let Some(triple) = target.as_deref() {
        // The FX/standalone/scanner copy steps use fixed x86_64 bundle layouts.
        if !(triple.starts_with("x86_64-pc-windows") || triple.starts_with("x86_64-unknown-linux")) {
            bail!("unsupported cross-compilation target '{triple}' (x86_64 Windows/Linux only)");
        }
    }
    Ok(BuildOptions {
        cargo_flags,
        profile_dir,
        target,
    })
}

fn cargo_target_dir(workspace_root: &Path) -> PathBuf {
    if let Some(dir) = RESOLVED_TARGET_DIR.get() {
        return dir.clone();
    }
    match std::env::var_os("CARGO_TARGET_DIR") {
        Some(dir) => {
            let path = PathBuf::from(dir);
            if path.is_absolute() {
                path
            } else {
                workspace_root.join(path)
            }
        }
        None => workspace_root.join("target"),
    }
}

fn target_base(workspace_root: &Path, target: Option<&str>) -> PathBuf {
    let mut base = cargo_target_dir(workspace_root);
    if let Some(target) = target {
        base = base.join(target);
    }
    base
}

fn plugin_library_file_name() -> String {
    #[cfg(target_os = "windows")]
    {
        format!("{PLUGIN_LIB_NAME}.dll")
    }
    #[cfg(target_os = "macos")]
    {
        format!("lib{PLUGIN_LIB_NAME}.dylib")
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        format!("lib{PLUGIN_LIB_NAME}.so")
    }
}

fn fx_bundle_home(workspace_root: &Path) -> PathBuf {
    cargo_target_dir(workspace_root)
        .join("bundled")
        .join(format!("{FX_BUNDLE_NAME}.vst3"))
}

/// Architecture directory used by VST3 bundles on the target platform.
fn vst3_arch_dir() -> &'static str {
    #[cfg(target_os = "windows")]
    {
        "x86_64-win"
    }
    #[cfg(target_os = "macos")]
    {
        "MacOS"
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    {
        "x86_64-linux"
    }
}

/// File name of the VST3 binary inside a bundle on the target platform.
fn vst3_binary_file_name(stem: &str) -> String {
    #[cfg(target_os = "windows")]
    {
        format!("{stem}.vst3")
    }
    #[cfg(not(target_os = "windows"))]
    {
        format!("{stem}.so")
    }
}

fn fx_bundle_library_path(workspace_root: &Path) -> PathBuf {
    fx_bundle_home(workspace_root)
        .join("Contents")
        .join(vst3_arch_dir())
        .join(vst3_binary_file_name(FX_BUNDLE_NAME))
}

fn fx_clap_path(workspace_root: &Path) -> PathBuf {
    cargo_target_dir(workspace_root)
        .join("bundled")
        .join(format!("{FX_BUNDLE_NAME}.clap"))
}

/// Builds `together-plugin` with only the `fx-plugin` feature and creates the dedicated
/// `AllTogetherPluginFX.vst3` bundle and `AllTogetherPluginFX.clap` file (single FX class, distinct
/// name, VST3 class ID and CLAP ID).
fn build_and_copy_fx_bundle(args: &[String]) -> Result<()> {
    let options = build_options(args)?;
    let workspace_root = std::env::current_dir().context("Could not read current directory")?;

    let mut cargo = Command::new("cargo");
    cargo.args([
        "build",
        "-p",
        PLUGIN_PACKAGE,
        "--lib",
        "--no-default-features",
        "--features",
        FX_FEATURE,
    ]);
    cargo.args(&options.cargo_flags);
    let status = cargo
        .status()
        .context("Could not call cargo to build the FX plugin variant")?;
    if !status.success() {
        bail!("Could not build the FX plugin variant ({PLUGIN_PACKAGE} --features {FX_FEATURE})");
    }

    let built = target_base(&workspace_root, options.target.as_deref())
        .join(&options.profile_dir)
        .join(plugin_library_file_name());
    if !built.is_file() {
        bail!(
            "Built FX plugin library not found at '{}'",
            built.display()
        );
    }
    let destination = fx_bundle_library_path(&workspace_root);
    if let Some(parent) = destination.parent() {
        fs::create_dir_all(parent).with_context(|| {
            format!(
                "Could not create FX VST3 bundle directory '{}'",
                parent.display()
            )
        })?;
    }
    fs::copy(&built, &destination).with_context(|| {
        format!(
            "Could not copy FX plugin library from '{}' to '{}'",
            built.display(),
            destination.display()
        )
    })?;
    let clap_destination = fx_clap_path(&workspace_root);
    fs::copy(&built, &clap_destination).with_context(|| {
        format!(
            "Could not copy FX CLAP plugin from '{}' to '{}'",
            built.display(),
            clap_destination.display()
        )
    })?;
    eprintln!(
        "Created FX VST3 bundle at '{}' and CLAP plugin at '{}'",
        display_relative(&fx_bundle_home(&workspace_root), &workspace_root),
        display_relative(&clap_destination, &workspace_root)
    );
    Ok(())
}

fn standalone_exe_file_name() -> String {
    #[cfg(target_os = "windows")]
    {
        format!("{STANDALONE_BIN_NAME}.exe")
    }
    #[cfg(not(target_os = "windows"))]
    {
        STANDALONE_BIN_NAME.to_string()
    }
}

/// Builds the `together-standalone` binary and copies it to `target/bundled/AllTogetherPlugin.exe`.
fn build_and_copy_standalone(args: &[String]) -> Result<()> {
    let options = build_options(args)?;
    let workspace_root = std::env::current_dir().context("Could not read current directory")?;

    let mut cargo = Command::new("cargo");
    cargo.args(["build", "-p", STANDALONE_PACKAGE, "--bin", STANDALONE_BIN_NAME]);
    cargo.args(&options.cargo_flags);
    let status = cargo
        .status()
        .context("Could not call cargo to build the standalone executable")?;
    if !status.success() {
        bail!("Could not build the standalone executable ({STANDALONE_PACKAGE})");
    }

    let built = target_base(&workspace_root, options.target.as_deref())
        .join(&options.profile_dir)
        .join(standalone_exe_file_name());
    if !built.is_file() {
        bail!(
            "Built standalone executable not found at '{}'",
            built.display()
        );
    }
    let bundled_dir = cargo_target_dir(&workspace_root).join("bundled");
    fs::create_dir_all(&bundled_dir).context("Could not create the bundled directory")?;
    #[cfg(target_os = "windows")]
    let standalone_destination_name = format!("{}.exe", bundle_name(PLUGIN_PACKAGE));
    #[cfg(not(target_os = "windows"))]
    let standalone_destination_name = bundle_name(PLUGIN_PACKAGE);
    let destination = bundled_dir.join(standalone_destination_name);
    fs::copy(&built, &destination).with_context(|| {
        format!(
            "Could not copy standalone executable from '{}' to '{}'",
            built.display(),
            destination.display()
        )
    })?;
    eprintln!(
        "Created standalone executable at '{}'",
        display_relative(&destination, &workspace_root)
    );
    Ok(())
}

fn build_and_copy_scanner(args: &[String]) -> Result<()> {
    let options = build_options(args)?;
    let mut cargo = Command::new("cargo");
    cargo.args(["build", "-p", SCANNER_PACKAGE, "--bin", "together-plugin-scan"]);
    cargo.args(&options.cargo_flags);
    let status = cargo
        .status()
        .context("Could not call cargo to build the plugin scanner helper")?;
    if !status.success() {
        bail!("Could not build the plugin scanner helper ({SCANNER_PACKAGE})");
    }

    let workspace_root = std::env::current_dir().context("Could not read current directory")?;
    let scanner_path = target_base(&workspace_root, options.target.as_deref())
        .join(&options.profile_dir)
        .join(SCANNER_EXE_NAME);
    if !scanner_path.is_file() {
        bail!(
            "Built scanner binary not found at '{}'",
            scanner_path.display()
        );
    }

    let name = bundle_name(PLUGIN_PACKAGE);
    let main_bundle_dir = cargo_target_dir(&workspace_root)
        .join("bundled")
        .join(format!("{name}.vst3"))
        .join("Contents")
        .join(vst3_arch_dir());
    let fx_bundle_dir = fx_bundle_library_path(&workspace_root)
        .parent()
        .context("FX bundle path has no parent directory")?
        .to_path_buf();
    // The bundled directory also holds the `.clap` files and the standalone executable, which all
    // look for the scanner next to themselves when installed from this folder.
    let bundled_dir = cargo_target_dir(&workspace_root).join("bundled");
    let destinations = vec![main_bundle_dir, fx_bundle_dir, bundled_dir];

    for destination_dir in destinations {
        if !destination_dir.is_dir() {
            bail!(
                "Bundle directory not found at '{}'",
                destination_dir.display()
            );
        }
        let destination = destination_dir.join(SCANNER_EXE_NAME);
        fs::copy(&scanner_path, &destination).with_context(|| {
            format!(
                "Could not copy scanner helper from '{}' to '{}'",
                scanner_path.display(),
                destination.display()
            )
        })?;
        eprintln!(
            "Copied plugin scanner helper to '{}'",
            display_relative(&destination, &workspace_root)
        );
    }
    Ok(())
}

fn display_relative(path: &Path, root: &Path) -> String {
    path.strip_prefix(root)
        .map(Path::to_path_buf)
        .unwrap_or_else(|_| path.to_path_buf())
        .display()
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundles_plugin_recognizes_bundle_forms() {
        let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert!(bundles_plugin(&args(&["bundle", "together-plugin"]), PLUGIN_PACKAGE));
        assert!(bundles_plugin(
            &args(&["bundle", "-p", "together-plugin", "--release"]),
            PLUGIN_PACKAGE
        ));
        assert!(bundles_plugin(
            &args(&["bundle-universal", "together-plugin"]),
            PLUGIN_PACKAGE
        ));
        assert!(!bundles_plugin(&args(&["bundle", "other"]), PLUGIN_PACKAGE));
        assert!(!bundles_plugin(
            &args(&["bundle", "--profile", "together-plugin"]),
            PLUGIN_PACKAGE
        ));
        assert!(!bundles_plugin(&args(&["build", "together-plugin"]), PLUGIN_PACKAGE));
    }

    #[test]
    fn build_options_validates_profiles_and_targets() {
        let args = |items: &[&str]| items.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        let default = build_options(&args(&[])).expect("default options");
        assert_eq!(default.profile_dir, "debug");
        assert!(default.target.is_none());
        let release = build_options(&args(&["--release"])).expect("release options");
        assert_eq!(release.profile_dir, "release");
        let custom =
            build_options(&args(&["--profile", "profiling"])).expect("custom profile");
        assert_eq!(custom.profile_dir, "profiling");
        let custom_eq =
            build_options(&args(&["--profile=profiling"])).expect("custom profile =");
        assert_eq!(custom_eq.profile_dir, "profiling");
        assert!(build_options(&args(&["--profile", "dev"])).is_err());
        assert!(build_options(&args(&["--profile", "test"])).is_err());
        assert!(build_options(&args(&["--profile"])).is_err());
        assert!(build_options(&args(&["--target"])).is_err());
        assert!(build_options(&args(&["--release", "--profile", "profiling"])).is_err());
        let target = build_options(&args(&["--target", "x86_64-pc-windows-msvc"]))
            .expect("supported target");
        assert_eq!(target.target.as_deref(), Some("x86_64-pc-windows-msvc"));
        assert!(build_options(&args(&["--target", "aarch64-apple-darwin"])).is_err());
    }
}

