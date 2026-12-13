//! Running without the Vulkan loader (PLAN step 17).
//!
//! The Vulkan loader (`vulkan-1.dll`) comes with the GPU driver or the Vulkan runtime and is
//! not shipped with WikiHelp. Some PCs have none (a VM, the Microsoft Basic Display Adapter,
//! some old integrated GPUs). If the exe imported it, Windows would refuse to start WikiHelp
//! there ("vulkan-1.dll was not found").
//!
//! ggml-vulkan reaches the loader through exactly three functions: `vkGetInstanceProcAddr`
//! (handed to Vulkan-Hpp's dispatcher, which looks up every other command through it),
//! `vkGetPhysicalDeviceFeatures2` and `vkCmdCopyBuffer` (two direct calls, made only on a
//! device). This module defines those three itself, so no binary that links `voice` imports
//! `vulkan-1.dll`; rustc links `#[no_mangle]` definitions from rlibs ahead of the import
//! library whisper-rs-sys adds. They forward to the loader in System32, loaded on first use.
//!
//! Without a loader, `vkGetInstanceProcAddr` hands out commands that all fail with
//! `VK_ERROR_INITIALIZATION_FAILED`. ggml's Vulkan start-up, which runs whenever its backend
//! registry is first used (even for a CPU-only model load), then throws `vk::SystemError`,
//! `ggml_backend_vk_reg` catches it, and whisper.cpp runs on the CPU.
//!
//! `tests/no_vulkan_loader.rs` checks that its own binary has no `vulkan-1.dll` import (a newer
//! whisper.cpp that calls another Vulkan function directly would bring one back) and that a
//! copy of it that cannot find the loader still transcribes, on the CPU.
//!
//! The same stand-in makes the GPU crash guard possible: after [`disable_vulkan`], it answers
//! even when a loader is installed, so neither the loader nor the graphics driver is ever
//! loaded (`tests/vulkan_disabled.rs`).

/// `true` if the Vulkan loader (`vulkan-1.dll`, Vulkan 1.1 or newer) is installed in the Windows
/// system folder. Without it Whisper runs on the CPU: [`crate::gpus`] is empty and
/// [`crate::offered_models`] offers only `base.en`, as on a PC whose GPU driver has no Vulkan
/// support. Only System32 is searched, never the app folder or PATH, so a stray copy is never
/// loaded.
///
/// The first call loads the loader (a few milliseconds; the loader only, no graphics driver);
/// later calls return at once. After [`disable_vulkan`] nothing is loaded: it only checks that
/// the file is there. Always `true` on other systems.
pub fn vulkan_loader_present() -> bool {
    #[cfg(windows)]
    {
        imp::present()
    }
    #[cfg(not(windows))]
    {
        true
    }
}

/// Turns Vulkan off for the rest of this process, for the GPU crash guard: after a recorded GPU
/// crash, call it at start-up, before anything that can start Vulkan ([`crate::gpus`],
/// [`crate::offered_models`], loading a model, [`crate::prompt_token_count`]). From then on
/// [`crate::gpus`] is empty, [`crate::offered_models`] offers only `base.en`, every model loads
/// on the CPU, and no graphics-driver code runs: not even the Vulkan loader is loaded by
/// Whisper. It lasts until the process ends; trying the GPU again needs a restart.
///
/// Returns `true` if Vulkan is now off (also when it already was). Returns `false`, and changes
/// nothing, if Vulkan has already started in this process: then it is too late. Windows only:
/// elsewhere it does nothing and returns `false`.
pub fn disable_vulkan() -> bool {
    #[cfg(windows)]
    {
        imp::disable()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// `true` after a successful [`disable_vulkan`] (so Settings can say why Whisper is on the
/// CPU). Always `false` on other systems.
pub fn vulkan_disabled() -> bool {
    #[cfg(windows)]
    {
        imp::disabled()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

// The stand-in's `fail` ignores the arguments it is called with, which only the callee can do
// safely when the caller removes them from the stack (x64). 32-bit stdcall callees do it.
#[cfg(all(windows, target_arch = "x86"))]
compile_error!("vulkan_loader stand-in assumes a caller-cleanup ABI");

#[cfg(windows)]
mod imp {
    use std::ffi::{CStr, OsString, c_char, c_void};
    use std::mem::transmute;
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::path::PathBuf;
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU8, Ordering};

    use windows_sys::Win32::System::LibraryLoader::{
        GetProcAddress, LOAD_LIBRARY_SEARCH_SYSTEM32, LoadLibraryExW,
    };
    use windows_sys::Win32::System::SystemInformation::GetSystemDirectoryW;

    /// File name of the Vulkan loader. `tests/no_vulkan_loader.rs` hides the loader from a copy
    /// of its binary by renaming this string in it.
    const LOADER_DLL: &str = "vulkan-1.dll";

    /// `VkResult` `VK_ERROR_INITIALIZATION_FAILED`.
    const VK_ERROR_INITIALIZATION_FAILED: i32 = -3;

    /// `PFN_vkVoidFunction` (nullable).
    type VoidFunction = Option<unsafe extern "system" fn()>;
    type GetInstanceProcAddr =
        unsafe extern "system" fn(*mut c_void, *const c_char) -> VoidFunction;
    type GetPhysicalDeviceFeatures2 = unsafe extern "system" fn(*mut c_void, *mut c_void);
    type CmdCopyBuffer =
        unsafe extern "system" fn(*mut c_void, *mut c_void, *mut c_void, u32, *const c_void);
    /// What `GetProcAddress` returns when it finds the symbol.
    type Export = unsafe extern "system" fn() -> isize;
    /// [`fail`]'s type.
    type Fail = unsafe extern "system" fn() -> i32;

    /// The loader's entry points.
    pub(super) struct Loader {
        get_instance_proc_addr: GetInstanceProcAddr,
        get_physical_device_features2: GetPhysicalDeviceFeatures2,
        cmd_copy_buffer: CmdCopyBuffer,
    }

    /// Vulkan in this process: not touched yet, started (a call reached the loader), or turned
    /// off by [`disable`]. It only moves from `UNTOUCHED` to one of the other two.
    static STATE: AtomicU8 = AtomicU8::new(UNTOUCHED);
    const UNTOUCHED: u8 = 0;
    const STARTED: u8 = 1;
    const DISABLED: u8 = 2;

    pub(super) fn disable() -> bool {
        match STATE.compare_exchange(UNTOUCHED, DISABLED, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) | Err(DISABLED) => true,
            Err(_) => false,
        }
    }

    pub(super) fn disabled() -> bool {
        STATE.load(Ordering::SeqCst) == DISABLED
    }

    /// The loader for a Vulkan call, marking Vulkan as started; `None` when Vulkan is turned off
    /// (the loader is not even loaded then) or there is no loader (which never counts as
    /// started).
    fn start() -> Option<&'static Loader> {
        if disabled() {
            return None;
        }
        let loader = loader()?;
        match STATE.compare_exchange(UNTOUCHED, STARTED, Ordering::SeqCst, Ordering::SeqCst) {
            Ok(_) | Err(STARTED) => Some(loader),
            // Turned off between the check and now.
            Err(_) => None,
        }
    }

    /// System32's loader once [`loader`] has run: `None` if it was missing.
    static LOADER: OnceLock<Option<Loader>> = OnceLock::new();

    /// System32's loader, loaded on first use and kept for the process; `None` if it is missing.
    pub(super) fn loader() -> Option<&'static Loader> {
        LOADER.get_or_init(load).as_ref()
    }

    /// Whether the loader is installed, loading it only while Vulkan is allowed: after
    /// [`disable`] only the file is checked (unless it was loaded before).
    pub(super) fn present() -> bool {
        match LOADER.get() {
            Some(loaded) => loaded.is_some(),
            None if disabled() => loader_path().is_some_and(|path| path.is_file()),
            None => loader().is_some(),
        }
    }

    /// `<System32>\vulkan-1.dll`. Drivers and the Vulkan runtime install the loader there; the
    /// per-user install folder is writable, so the loader is never taken from it or from PATH.
    fn loader_path() -> Option<PathBuf> {
        let mut buffer = vec![0u16; 260];
        loop {
            let size = u32::try_from(buffer.len()).ok()?;
            // SAFETY: a writable buffer of `size` UTF-16 units.
            let len = unsafe { GetSystemDirectoryW(buffer.as_mut_ptr(), size) } as usize;
            if len == 0 {
                return None;
            }
            if len < buffer.len() {
                let folder = PathBuf::from(OsString::from_wide(&buffer[..len]));
                return Some(folder.join(LOADER_DLL));
            }
            // Too small: `len` is the size needed, terminating NUL included.
            buffer.resize(len, 0);
        }
    }

    fn load() -> Option<Loader> {
        let path: Vec<u16> = loader_path()?
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        // SAFETY: a NUL-terminated wide string, no file handle and a documented flag. The full
        // path means a module of the same name loaded from elsewhere is never reused; the flag
        // keeps the loader's own dependencies to System32.
        let module = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_SEARCH_SYSTEM32,
            )
        };
        if module.is_null() {
            return None;
        }
        // SAFETY: a loaded module (never freed) and NUL-terminated names.
        let find = |symbol: &CStr| unsafe { GetProcAddress(module, symbol.as_ptr().cast()) };
        // A Vulkan 1.0 loader has no vkEnumerateInstanceVersion; ggml would call it through a
        // null pointer. ggml needs Vulkan 1.2 anyway, so such a loader counts as missing.
        find(c"vkEnumerateInstanceVersion")?;
        let get_instance_proc_addr = find(c"vkGetInstanceProcAddr")?;
        let get_physical_device_features2 = find(c"vkGetPhysicalDeviceFeatures2")?;
        let cmd_copy_buffer = find(c"vkCmdCopyBuffer")?;
        // SAFETY: the loader exports these commands with exactly these signatures; function
        // pointers have the same size whatever their signature.
        unsafe {
            Some(Loader {
                get_instance_proc_addr: transmute::<Export, GetInstanceProcAddr>(
                    get_instance_proc_addr,
                ),
                get_physical_device_features2: transmute::<Export, GetPhysicalDeviceFeatures2>(
                    get_physical_device_features2,
                ),
                cmd_copy_buffer: transmute::<Export, CmdCopyBuffer>(cmd_copy_buffer),
            })
        }
    }

    /// Every Vulkan command without a loader: fails at once. It ignores its arguments, which is
    /// safe for any signature in the x64 calling convention (the caller owns the stack).
    unsafe extern "system" fn fail() -> i32 {
        VK_ERROR_INITIALIZATION_FAILED
    }

    /// `vkGetInstanceProcAddr` without a loader: every command is [`fail`], so the first one
    /// ggml calls (`vkEnumerateInstanceVersion`) makes its start-up throw; the `*ProcAddr`
    /// queries, which return pointers, find nothing.
    ///
    /// # Safety
    ///
    /// `name` is null or points to a NUL-terminated string.
    unsafe fn stand_in_proc_addr(name: *const c_char) -> VoidFunction {
        if name.is_null() {
            return None;
        }
        // SAFETY: not null, and NUL-terminated by the caller's contract.
        if unsafe { CStr::from_ptr(name) }
            .to_bytes()
            .ends_with(b"ProcAddr")
        {
            return None;
        }
        // SAFETY: only the return type differs; callers cast the pointer to the command's type.
        Some(unsafe { transmute::<Fail, unsafe extern "system" fn()>(fail) })
    }

    /// Ends the process: a device command was called without a loader. Unreachable, since
    /// without a loader no instance, so no device, is ever created.
    fn no_loader(command: &str) -> ! {
        eprintln!("voice: {command} called without a Vulkan loader");
        std::process::abort()
    }

    /// The loader's `vkGetInstanceProcAddr`, or the stand-in when there is no loader or Vulkan is
    /// turned off. Every Vulkan call starts here (ggml looks up all other commands through it,
    /// and the two direct calls need a device), so this is where Vulkan counts as started.
    ///
    /// # Safety
    ///
    /// As for `vkGetInstanceProcAddr`: `name` is null or a NUL-terminated string, and
    /// `instance` is null or a valid `VkInstance`.
    #[allow(non_snake_case)]
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn vkGetInstanceProcAddr(
        instance: *mut c_void,
        name: *const c_char,
    ) -> VoidFunction {
        match start() {
            // SAFETY: the caller's arguments, unchanged.
            Some(loader) => unsafe { (loader.get_instance_proc_addr)(instance, name) },
            // SAFETY: `name` comes from the caller, null or NUL-terminated as Vulkan requires.
            None => unsafe { stand_in_proc_addr(name) },
        }
    }

    /// The loader's `vkGetPhysicalDeviceFeatures2`.
    ///
    /// # Safety
    ///
    /// As for `vkGetPhysicalDeviceFeatures2`.
    #[allow(non_snake_case)]
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn vkGetPhysicalDeviceFeatures2(
        physical_device: *mut c_void,
        features: *mut c_void,
    ) {
        let Some(loader) = loader() else {
            no_loader("vkGetPhysicalDeviceFeatures2")
        };
        // SAFETY: the caller's arguments, unchanged.
        unsafe { (loader.get_physical_device_features2)(physical_device, features) }
    }

    /// The loader's `vkCmdCopyBuffer`.
    ///
    /// # Safety
    ///
    /// As for `vkCmdCopyBuffer`.
    #[allow(non_snake_case)]
    #[unsafe(no_mangle)]
    pub unsafe extern "system" fn vkCmdCopyBuffer(
        command_buffer: *mut c_void,
        src_buffer: *mut c_void,
        dst_buffer: *mut c_void,
        region_count: u32,
        regions: *const c_void,
    ) {
        let Some(loader) = loader() else {
            no_loader("vkCmdCopyBuffer")
        };
        // SAFETY: the caller's arguments, unchanged.
        unsafe {
            (loader.cmd_copy_buffer)(
                command_buffer,
                src_buffer,
                dst_buffer,
                region_count,
                regions,
            )
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn stand_in_fails_every_command_and_finds_no_proc_addr() {
            // SAFETY (every call below): null or a NUL-terminated C string literal.
            let stand_in = |name: &CStr| unsafe { stand_in_proc_addr(name.as_ptr()) };
            let command = stand_in(c"vkEnumerateInstanceVersion").expect("a stand-in command");
            // SAFETY: the stand-in ignores its arguments; called here with none.
            let result = unsafe { transmute::<unsafe extern "system" fn(), Fail>(command)() };
            assert_eq!(result, VK_ERROR_INITIALIZATION_FAILED);
            assert!(stand_in(c"vkCreateInstance").is_some());
            assert!(stand_in(c"vkGetDeviceProcAddr").is_none());
            assert!(stand_in(c"vkGetInstanceProcAddr").is_none());
            assert!(unsafe { stand_in_proc_addr(std::ptr::null()) }.is_none());
        }

        #[test]
        fn the_loader_is_looked_up_in_system32_by_full_path() {
            let path = loader_path().expect("the system folder");
            assert!(path.is_absolute(), "{}", path.display());
            assert!(path.ends_with(LOADER_DLL));
            let folder = path.parent().unwrap().to_string_lossy().to_lowercase();
            assert!(folder.ends_with("system32"), "{folder}");
        }

        #[test]
        fn turning_vulkan_off_after_it_started_changes_nothing() {
            if loader().is_none() {
                eprintln!("skipping: no Vulkan loader on this PC");
                return;
            }
            // ggml's Vulkan start-up (here through gpus()) is a Vulkan call like any other.
            let _ = crate::gpus();
            assert_eq!(STATE.load(Ordering::SeqCst), STARTED);
            assert!(!crate::disable_vulkan());
            assert!(!crate::vulkan_disabled());
            assert_eq!(STATE.load(Ordering::SeqCst), STARTED);
        }

        #[test]
        fn forwards_to_the_installed_loader() {
            let Some(loader) = loader() else {
                eprintln!("skipping: no Vulkan loader on this PC");
                return;
            };
            // Through the definition linked into this binary: the loader answers for a global
            // command and for itself.
            // SAFETY: a valid global-command query (null instance, NUL-terminated name).
            unsafe {
                assert!(
                    vkGetInstanceProcAddr(std::ptr::null_mut(), c"vkCreateInstance".as_ptr())
                        .is_some()
                );
                assert!(
                    (loader.get_instance_proc_addr)(
                        std::ptr::null_mut(),
                        c"vkEnumerateInstanceVersion".as_ptr()
                    )
                    .is_some()
                );
            }
        }
    }
}
