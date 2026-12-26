//! Dynamic loading of a VST3 module, factory access and class listing.

use std::collections::HashMap;
use std::ffi::c_void;
use std::mem::zeroed;
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::{Arc, Mutex, OnceLock, Weak};

use libloading::Library;
use vst3::{ComPtr, Steinberg::*};

use crate::error::{HostError, Result};
use crate::paths::resolve_vst3_binary;

use super::util::{bytes_to_tuid, cid_to_hex, cstr_array_to_string, tuid_to_bytes, wstr_to_string};

/// Description of a class exported by a VST3 factory.
#[derive(Debug, Clone)]
pub struct Vst3ClassInfo {
    pub cid: [u8; 16],
    pub cardinality: i32,
    pub category: String,
    pub name: String,
    pub class_flags: u32,
    pub sub_categories: String,
    pub vendor: String,
    pub version: String,
    pub sdk_version: String,
}

impl Vst3ClassInfo {
    /// Class id formatted as `XXXXXXXX-XXXX-XXXX-XXXX-XXXXXXXXXXXX`.
    pub fn cid_hex(&self) -> String {
        cid_to_hex(&self.cid)
    }

    /// Whether this class is a VST3 audio effect/instrument module (`Audio Module Class`).
    pub fn is_audio_module(&self) -> bool {
        self.category == "Audio Module Class"
    }
}

/// A loaded VST3 DLL (or the inner DLL of a bundle) whose `InitDll` entry point was called.
///
/// Dropping it calls `ExitDll` (when present) and unloads the DLL. All COM objects created from
/// this module must be released before this value is dropped.
pub(crate) struct LoadedLibrary {
    library: Library,
    init_called: bool,
    /// The module was already mapped in this process before `LoadedLibrary::load` first opened
    /// it (e.g. the DAW also has a direct instance of the same plugin on a track).
    preloaded_externally: bool,
    path: PathBuf,
}

/// Returns `true` when `path` is already loaded in the current process (before our own
/// `LoadLibrary`). Used to detect toolkits (JUCE, Qt, ...) whose global GUI message thread belongs
/// to the DAW UI thread rather than to our loader thread.
fn module_already_loaded(path: &Path) -> bool {
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::ffi::OsStrExt;
        use windows::core::PCWSTR;
        use windows::Win32::System::LibraryLoader::GetModuleHandleW;

        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: `wide` is NUL-terminated and GetModuleHandleW only queries the loaded module
        // list without taking a reference.
        unsafe { GetModuleHandleW(PCWSTR(wide.as_ptr())) }.is_ok()
    }
    #[cfg(not(target_os = "windows"))]
    {
        let _ = path;
        false
    }
}

/// Loaded VST3 modules shared by every instance of the same binary.
///
/// `LoadedLibrary::load` returns an `Arc`: `LoadLibrary`/`InitDll` run only once while at least
/// one instance (or editor view) of the module is alive, and `ExitDll`/`FreeLibrary` run once
/// when the last reference is dropped. Calling `ExitDll` while another instance is still loaded
/// breaks plug-ins that keep process-wide state in `InitDll`/`ExitDll` (and can crash their
/// background windows).
fn loaded_libraries() -> &'static Mutex<HashMap<String, Weak<LoadedLibrary>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<String, Weak<LoadedLibrary>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

impl LoadedLibrary {
    /// Loads the VST3 binary at `binary` (or returns the already loaded shared module) and calls
    /// its Windows module entry point if exported.
    pub(crate) fn load(binary: &Path) -> Result<Arc<Self>> {
        let key = std::fs::canonicalize(binary)
            .unwrap_or_else(|_| binary.to_path_buf())
            .to_string_lossy()
            .to_lowercase();
        // Keep the registry lock while loading so two threads cannot race `InitDll` for the
        // same module. This only runs on non-audio threads.
        let mut registry = loaded_libraries()
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if let Some(existing) = registry.get(&key).and_then(Weak::upgrade) {
            return Ok(existing);
        }
        registry.retain(|_, weak| weak.strong_count() > 0);
        let preloaded_externally = module_already_loaded(binary);

        // SAFETY: loading a plugin DLL executes its `DllMain` and `InitDll`. This is the
        // documented way to host a VST3 module and only happens on the non-audio thread for a
        // path chosen by the user.
        let library = unsafe { Library::new(binary) }.map_err(|err| HostError::Library {
            path: binary.to_path_buf(),
            detail: err.to_string(),
        })?;

        let mut init_called = false;
        // SAFETY: `library` is alive; `InitDll` is an optional VST3 Windows entry point with the
        // signature `bool InitDll()`.
        if let Ok(init) =
            unsafe { library.get::<unsafe extern "system" fn() -> bool>("InitDll") }
        {
            // SAFETY: the symbol has the documented signature and the module is loaded.
            let ok = unsafe { init() };
            if !ok {
                return Err(HostError::Library {
                    path: binary.to_path_buf(),
                    detail: "InitDll returned false".into(),
                });
            }
            init_called = true;
        }

        let loaded = Arc::new(Self {
            library,
            init_called,
            preloaded_externally,
            path: binary.to_path_buf(),
        });
        registry.insert(key, Arc::downgrade(&loaded));
        Ok(loaded)
    }

    /// Whether this module was already loaded in the process before host-core opened it.
    pub(crate) fn was_preloaded_externally(&self) -> bool {
        self.preloaded_externally
    }

    /// Calls `GetPluginFactory` and takes ownership of the returned reference.
    pub(crate) fn get_factory(&self) -> Result<ComPtr<IPluginFactory>> {
        // SAFETY: `library` is alive; `GetPluginFactory` is the mandatory VST3 entry point with
        // the signature `IPluginFactory* GetPluginFactory()`.
        let symbol = unsafe {
            self.library
                .get::<unsafe extern "system" fn() -> *mut c_void>("GetPluginFactory")
        }
        .map_err(|err| HostError::Library {
            path: self.path.clone(),
            detail: format!("missing export GetPluginFactory: {err}"),
        })?;
        // SAFETY: the symbol has the documented signature and the module is loaded.
        let raw = unsafe { symbol() };
        if raw.is_null() {
            return Err(HostError::Library {
                path: self.path.clone(),
                detail: "GetPluginFactory returned null".into(),
            });
        }
        // SAFETY: `GetPluginFactory` returns a new owned COM reference (refcount 1); wrapping it
        // in a ComPtr takes ownership and releases it when dropped.
        let factory = unsafe { ComPtr::<IPluginFactory>::from_raw(raw as *mut IPluginFactory) };
        factory.ok_or_else(|| HostError::Library {
            path: self.path.clone(),
            detail: "GetPluginFactory returned a null pointer".into(),
        })
    }
}

impl Drop for LoadedLibrary {
    fn drop(&mut self) {
        if self.init_called {
            // SAFETY: `library` is still loaded here; `ExitDll` is the optional Windows VST3 exit
            // point with the signature `bool ExitDll()`. The symbol handle is dropped before the
            // library field is unloaded.
            if let Ok(exit) =
                unsafe { self.library.get::<unsafe extern "system" fn() -> bool>("ExitDll") }
            {
                // SAFETY: the symbol has the documented signature and the module is loaded.
                let _ = unsafe { exit() };
            }
        }
    }
}

/// Lists all classes exported by the VST3 plugin at `path` (bundle or binary).
pub fn list_vst3_classes(path: &Path) -> Result<Vec<Vst3ClassInfo>> {
    let binary = resolve_vst3_binary(path)?;
    let library = LoadedLibrary::load(&binary)?;
    let factory = library.get_factory()?;
    // `factory` is declared after `library`, so it is released before the DLL is unloaded.
    read_classes(&factory)
}

/// Reads the class list from a factory, preferring the Unicode `IPluginFactory3` interface.
pub(crate) fn read_classes(factory: &ComPtr<IPluginFactory>) -> Result<Vec<Vst3ClassInfo>> {
    let factory3 = factory.cast::<IPluginFactory3>();
    let factory2 = factory.cast::<IPluginFactory2>();
    // Many factories leave the per-class `vendor` field empty (Native Instruments, Arturia,
    // iZotope, MeldaProduction, Kilohearts, ...) and only declare the manufacturer in the factory
    // info. Use that as a fallback so these plugins can be grouped by vendor in the browser.
    // SAFETY: `PFactoryInfo` is a plain C struct valid when zero-initialized.
    let mut factory_info: PFactoryInfo = unsafe { zeroed() };
    // SAFETY: `factory` is a valid COM pointer and `factory_info` is writable for one
    // `PFactoryInfo`; on failure the zero-initialized buffer stays empty.
    let factory_vendor = if unsafe { factory.getFactoryInfo(&mut factory_info) } == kResultOk {
        cstr_array_to_string(&factory_info.vendor).trim().to_string()
    } else {
        String::new()
    };
    // SAFETY: factory is a valid COM pointer obtained from the loaded module.
    let count = unsafe { factory.countClasses() };
    if count < 0 {
        return Err(HostError::Other(format!(
            "IPluginFactory::countClasses returned {count}"
        )));
    }

    let mut classes = Vec::with_capacity(count as usize);
    for index in 0..count {
        if let Some(factory3) = &factory3 {
            // SAFETY: `PClassInfoW` is a plain C struct valid when zero-initialized.
            let mut info: PClassInfoW = unsafe { zeroed() };
            // SAFETY: factory3 is a valid COM pointer; info is writable for one PClassInfoW.
            let res = unsafe { factory3.getClassInfoUnicode(index, &mut info) };
            if res == kResultOk {
                classes.push(Vst3ClassInfo {
                    cid: tuid_to_bytes(&info.cid),
                    cardinality: info.cardinality,
                    category: cstr_array_to_string(&info.category),
                    name: wstr_to_string(&info.name),
                    class_flags: info.classFlags,
                    sub_categories: cstr_array_to_string(&info.subCategories),
                    vendor: vendor_with_fallback(wstr_to_string(&info.vendor), &factory_vendor),
                    version: wstr_to_string(&info.version),
                    sdk_version: wstr_to_string(&info.sdkVersion),
                });
                continue;
            }
        }
        if let Some(factory2) = &factory2 {
            // SAFETY: `PClassInfo2` is a plain C struct valid when zero-initialized.
            let mut info: PClassInfo2 = unsafe { zeroed() };
            // SAFETY: factory2 is a valid COM pointer; info is writable for one PClassInfo2.
            let res = unsafe { factory2.getClassInfo2(index, &mut info) };
            if res == kResultOk {
                classes.push(Vst3ClassInfo {
                    cid: tuid_to_bytes(&info.cid),
                    cardinality: info.cardinality,
                    category: cstr_array_to_string(&info.category),
                    name: cstr_array_to_string(&info.name),
                    class_flags: info.classFlags,
                    sub_categories: cstr_array_to_string(&info.subCategories),
                    vendor: vendor_with_fallback(
                        cstr_array_to_string(&info.vendor),
                        &factory_vendor,
                    ),
                    version: cstr_array_to_string(&info.version),
                    sdk_version: cstr_array_to_string(&info.sdkVersion),
                });
                continue;
            }
        }
        // SAFETY: `PClassInfo` is a plain C struct valid when zero-initialized.
        let mut info: PClassInfo = unsafe { zeroed() };
        // SAFETY: factory is a valid COM pointer; info is writable for one PClassInfo.
        let res = unsafe { factory.getClassInfo(index, &mut info) };
        if res != kResultOk {
            return Err(HostError::vst3("IPluginFactory::getClassInfo", res));
        }
        classes.push(Vst3ClassInfo {
            cid: tuid_to_bytes(&info.cid),
            cardinality: info.cardinality,
            category: cstr_array_to_string(&info.category),
            name: cstr_array_to_string(&info.name),
            class_flags: 0,
            sub_categories: String::new(),
            vendor: factory_vendor.clone(),
            version: String::new(),
            sdk_version: String::new(),
        });
    }
    Ok(classes)
}

/// Keeps the class-level vendor when the plugin declares one, otherwise falls back to the vendor
/// from `IPluginFactory::getFactoryInfo`.
fn vendor_with_fallback(class_vendor: String, factory_vendor: &str) -> String {
    let trimmed = class_vendor.trim();
    if trimmed.is_empty() {
        factory_vendor.to_string()
    } else {
        trimmed.to_string()
    }
}

/// Creates a COM object of class `cid` implementing interface `T` from `factory`.
pub(crate) fn create_object<T: vst3::Interface>(
    factory: &ComPtr<IPluginFactory>,
    cid: &[u8; 16],
    iid: &TUID,
    call: &'static str,
) -> Result<ComPtr<T>> {
    let cid_tuid = bytes_to_tuid(*cid);
    let mut obj: *mut c_void = ptr::null_mut();
    // SAFETY: `cid_tuid` and `iid` are valid 16-byte ids; on kResultOk the factory writes an
    // owned interface pointer into `obj` (addRef'd for the caller).
    let res = unsafe { factory.createInstance(cid_tuid.as_ptr(), iid.as_ptr(), &mut obj) };
    if res != kResultOk {
        return Err(HostError::vst3(call, res));
    }
    // SAFETY: on kResultOk `obj` is a valid owned pointer to the requested interface; wrapping
    // it in a ComPtr takes ownership of that reference.
    let ptr = unsafe { ComPtr::<T>::from_raw(obj as *mut T) };
    ptr.ok_or_else(|| HostError::Other(format!("{call} returned a null interface pointer")))
}

#[cfg(test)]
mod tests {
    use super::vendor_with_fallback;

    #[test]
    fn vendor_falls_back_to_factory_info_when_class_vendor_is_empty() {
        assert_eq!(
            vendor_with_fallback(String::new(), "Native Instruments"),
            "Native Instruments"
        );
        assert_eq!(
            vendor_with_fallback("   ".to_string(), "Arturia"),
            "Arturia"
        );
        assert_eq!(vendor_with_fallback(String::new(), ""), "");
        assert_eq!(
            vendor_with_fallback(" Tracktion ".to_string(), "Fallback"),
            "Tracktion"
        );
    }
}
