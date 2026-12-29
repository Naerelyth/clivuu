//! Proprietary NVIDIA X11/EGL/Vulkan capability probe.
//!
//! Runs strictly pre-GTK inside `display::bootstrap` before `exec()` replaces
//! the address space, and opens libraries with `RTLD_NODELETE` so graphics
//! driver stacks are never unloaded in-process.
use super::runtime::Library;
use std::{
    ffi::{CStr, c_char, c_int, c_uint, c_ulong, c_void},
    path::Path,
    ptr,
};

const NVIDIA_VULKAN_VENDOR_ID: u32 = 0x10DE;
const VK_API_VERSION_1_0: u32 = 1 << 22;
const VK_SUCCESS: i32 = 0;
const VK_INCOMPLETE: i32 = 5;
const VK_PHYSICAL_DEVICE_TYPE_CPU: u32 = 4;
const VK_QUEUE_GRAPHICS_BIT: u32 = 0x1;
const EGL_PLATFORM_X11_EXT: c_uint = 0x31D5;
const EGL_VENDOR: c_int = 0x3053;

type XErrorHandler = unsafe extern "C" fn(*mut c_void, *const c_void) -> c_int;
type XOpenDisplay = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type XCloseDisplay = unsafe extern "C" fn(*mut c_void) -> c_int;
type XSetErrorHandler = unsafe extern "C" fn(Option<XErrorHandler>) -> Option<XErrorHandler>;
type XSync = unsafe extern "C" fn(*mut c_void, c_int) -> c_int;
type XDefaultScreen = unsafe extern "C" fn(*mut c_void) -> c_int;
type XDefaultVisual = unsafe extern "C" fn(*mut c_void, c_int) -> *mut c_void;
type XVisualIDFromVisual = unsafe extern "C" fn(*mut c_void) -> c_ulong;

type EglGetProcAddress = unsafe extern "C" fn(*const c_char) -> *mut c_void;
type EglGetPlatformDisplay = unsafe extern "C" fn(c_uint, *mut c_void, *const isize) -> *mut c_void;
type EglGetPlatformDisplayExt =
    unsafe extern "C" fn(c_uint, *mut c_void, *const c_int) -> *mut c_void;
type EglInitialize = unsafe extern "C" fn(*mut c_void, *mut c_int, *mut c_int) -> c_uint;
type EglQueryString = unsafe extern "C" fn(*mut c_void, c_int) -> *const c_char;
type EglTerminate = unsafe extern "C" fn(*mut c_void) -> c_uint;

unsafe extern "C" fn ignore_x_error(_display: *mut c_void, _event: *const c_void) -> c_int {
    0
}

pub(super) fn has_proprietary_nvidia_at(nvidiactl: &Path, nvidia_module: &Path) -> bool {
    nvidiactl.exists() || nvidia_module.exists()
}

/// Fast presence check for the proprietary NVIDIA kernel stack.
/// Excludes Nouveau and non-PCI ARM/platform DRM devices without touching sysfs PCI trees.
pub(super) fn has_proprietary_nvidia() -> bool {
    has_proprietary_nvidia_at(Path::new("/dev/nvidiactl"), Path::new("/sys/module/nvidia"))
}

pub(super) fn is_nvidia_vendor(vendor: &str) -> bool {
    vendor.to_ascii_lowercase().contains("nvidia")
}

fn gtk_supports_vulkan() -> bool {
    let Ok(gtk) = Library::open(c"libgtk-4.so.1") else {
        return false;
    };
    // SAFETY: public GTK4 GType getter exported only when built with Vulkan enabled.
    unsafe {
        gtk.symbol::<unsafe extern "C" fn() -> usize>(c"gsk_vulkan_renderer_get_type")
            .is_ok()
    }
}

/// Probe whether the active X11 display uses NVIDIA's EGL implementation and
/// exposes a hardware NVIDIA Vulkan device capable of Xlib presentation with
/// `VK_KHR_swapchain` on the display's default visual.
pub(super) fn probe_vulkan_override() -> bool {
    if !gtk_supports_vulkan() {
        return false;
    }
    let (Ok(x11), Ok(egl)) = (Library::open(c"libX11.so.6"), Library::open(c"libEGL.so.1")) else {
        return false;
    };

    // SAFETY: standard libX11 and libEGL C ABI entry points.
    unsafe {
        let (
            Ok(x_open),
            Ok(x_close),
            Ok(x_set_error_handler),
            Ok(x_sync),
            Ok(x_default_screen),
            Ok(x_default_visual),
            Ok(x_visual_id_from_visual),
        ) = (
            x11.symbol::<XOpenDisplay>(c"XOpenDisplay"),
            x11.symbol::<XCloseDisplay>(c"XCloseDisplay"),
            x11.symbol::<XSetErrorHandler>(c"XSetErrorHandler"),
            x11.symbol::<XSync>(c"XSync"),
            x11.symbol::<XDefaultScreen>(c"XDefaultScreen"),
            x11.symbol::<XDefaultVisual>(c"XDefaultVisual"),
            x11.symbol::<XVisualIDFromVisual>(c"XVisualIDFromVisual"),
        )
        else {
            return false;
        };

        let (Ok(egl_init), Ok(egl_query), Ok(egl_term)) = (
            egl.symbol::<EglInitialize>(c"eglInitialize"),
            egl.symbol::<EglQueryString>(c"eglQueryString"),
            egl.symbol::<EglTerminate>(c"eglTerminate"),
        ) else {
            return false;
        };

        let dpy = x_open(ptr::null());
        if dpy.is_null() {
            return false;
        }

        struct XDisplayGuard(*mut c_void, XCloseDisplay);
        impl Drop for XDisplayGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.1)(self.0);
                }
            }
        }
        let _x_guard = XDisplayGuard(dpy, x_close);

        // Trap X11 protocol errors for the duration of EGL and Vulkan probing;
        // dropped before XCloseDisplay so XSync flushes errors before restoring.
        struct XErrorGuard {
            dpy: *mut c_void,
            sync: XSync,
            set_handler: XSetErrorHandler,
            previous: Option<XErrorHandler>,
        }
        impl Drop for XErrorGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.sync)(self.dpy, 0);
                    (self.set_handler)(self.previous);
                }
            }
        }
        let previous = x_set_error_handler(Some(ignore_x_error));
        let _err_guard = XErrorGuard {
            dpy,
            sync: x_sync,
            set_handler: x_set_error_handler,
            previous,
        };

        let uses_nvidia_egl = {
            let mut edpy = ptr::null_mut();
            if let Ok(get_plat) = egl.symbol::<EglGetPlatformDisplay>(c"eglGetPlatformDisplay") {
                edpy = get_plat(EGL_PLATFORM_X11_EXT, dpy, ptr::null());
            }
            if edpy.is_null()
                && let Ok(get_proc) = egl.symbol::<EglGetProcAddress>(c"eglGetProcAddress")
            {
                let p = get_proc(c"eglGetPlatformDisplayEXT".as_ptr());
                if !p.is_null() {
                    let get_plat_ext =
                        std::mem::transmute::<*mut c_void, EglGetPlatformDisplayExt>(p);
                    edpy = get_plat_ext(EGL_PLATFORM_X11_EXT, dpy, ptr::null());
                }
            }
            if edpy.is_null() {
                false
            } else {
                let (mut maj, mut min) = (0, 0);
                if egl_init(edpy, &mut maj, &mut min) == 0 {
                    false
                } else {
                    struct EglGuard(*mut c_void, EglTerminate);
                    impl Drop for EglGuard {
                        fn drop(&mut self) {
                            unsafe {
                                (self.1)(self.0);
                            }
                        }
                    }
                    let _egl_guard = EglGuard(edpy, egl_term);
                    let vendor = egl_query(edpy, EGL_VENDOR);
                    !vendor.is_null() && is_nvidia_vendor(&CStr::from_ptr(vendor).to_string_lossy())
                }
            }
        };
        if !uses_nvidia_egl {
            return false;
        }

        let screen = x_default_screen(dpy);
        let visual = x_default_visual(dpy, screen);
        if visual.is_null() {
            return false;
        }
        let visual_id = x_visual_id_from_visual(visual);
        if visual_id == 0 {
            return false;
        }
        has_nvidia_xlib_vulkan(dpy, visual_id)
    }
}

#[repr(C)]
struct VkApplicationInfo {
    s_type: u32,
    p_next: *const c_void,
    p_application_name: *const c_char,
    application_version: u32,
    p_engine_name: *const c_char,
    engine_version: u32,
    api_version: u32,
}

#[repr(C)]
struct VkInstanceCreateInfo {
    s_type: u32,
    p_next: *const c_void,
    flags: u32,
    p_application_info: *const VkApplicationInfo,
    enabled_layer_count: u32,
    pp_enabled_layer_names: *const *const c_char,
    enabled_extension_count: u32,
    pp_enabled_extension_names: *const *const c_char,
}

#[repr(C, align(8))]
struct VkPhysicalDevicePropertiesBuf {
    api_version: u32,
    driver_version: u32,
    vendor_id: u32,
    device_id: u32,
    device_type: u32,
    _rest: [u8; 1004],
}

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct VkQueueFamilyProperties {
    queue_flags: u32,
    queue_count: u32,
    timestamp_valid_bits: u32,
    min_image_transfer_granularity: [u32; 3],
}

#[repr(C)]
#[derive(Clone, Copy)]
struct VkExtensionProperties {
    extension_name: [c_char; 256],
    spec_version: u32,
}

fn extension_name_matches(raw: &[c_char; 256], expected: &CStr) -> bool {
    let bytes: [u8; 256] = raw.map(|c| c as u8);
    CStr::from_bytes_until_nul(&bytes).ok() == Some(expected)
}

unsafe fn has_nvidia_xlib_vulkan(dpy: *mut c_void, visual_id: c_ulong) -> bool {
    let Ok(vk) = Library::open(c"libvulkan.so.1") else {
        return false;
    };

    type VkCreateInstance =
        unsafe extern "C" fn(*const VkInstanceCreateInfo, *const c_void, *mut *mut c_void) -> i32;
    type VkDestroyInstance = unsafe extern "C" fn(*mut c_void, *const c_void);
    type VkGetInstanceProcAddr = unsafe extern "C" fn(*mut c_void, *const c_char) -> *mut c_void;
    type VkEnumeratePhysicalDevices =
        unsafe extern "C" fn(*mut c_void, *mut u32, *mut *mut c_void) -> i32;
    type VkGetPhysicalDeviceProperties =
        unsafe extern "C" fn(*mut c_void, *mut VkPhysicalDevicePropertiesBuf);
    type VkGetPhysicalDeviceQueueFamilyProperties =
        unsafe extern "C" fn(*mut c_void, *mut u32, *mut VkQueueFamilyProperties);
    type VkEnumerateDeviceExtensionProperties = unsafe extern "C" fn(
        *mut c_void,
        *const c_char,
        *mut u32,
        *mut VkExtensionProperties,
    ) -> i32;
    type VkGetPhysicalDeviceXlibPresentationSupportKHR =
        unsafe extern "C" fn(*mut c_void, u32, *mut c_void, c_ulong) -> u32;

    // SAFETY: standard Vulkan 1.0 C ABI entry points and struct layouts.
    unsafe {
        let (
            Ok(create),
            Ok(destroy),
            Ok(get_proc_addr),
            Ok(enumerate),
            Ok(get_props),
            Ok(get_queue_props),
            Ok(enumerate_dev_exts),
        ) = (
            vk.symbol::<VkCreateInstance>(c"vkCreateInstance"),
            vk.symbol::<VkDestroyInstance>(c"vkDestroyInstance"),
            vk.symbol::<VkGetInstanceProcAddr>(c"vkGetInstanceProcAddr"),
            vk.symbol::<VkEnumeratePhysicalDevices>(c"vkEnumeratePhysicalDevices"),
            vk.symbol::<VkGetPhysicalDeviceProperties>(c"vkGetPhysicalDeviceProperties"),
            vk.symbol::<VkGetPhysicalDeviceQueueFamilyProperties>(
                c"vkGetPhysicalDeviceQueueFamilyProperties",
            ),
            vk.symbol::<VkEnumerateDeviceExtensionProperties>(
                c"vkEnumerateDeviceExtensionProperties",
            ),
        )
        else {
            return false;
        };

        let app = VkApplicationInfo {
            s_type: 0,
            p_next: ptr::null(),
            p_application_name: c"clivuu".as_ptr(),
            application_version: 1,
            p_engine_name: c"clivuu".as_ptr(),
            engine_version: 1,
            api_version: VK_API_VERSION_1_0,
        };
        let exts = [c"VK_KHR_surface".as_ptr(), c"VK_KHR_xlib_surface".as_ptr()];
        let info = VkInstanceCreateInfo {
            s_type: 1,
            p_next: ptr::null(),
            flags: 0,
            p_application_info: &app,
            enabled_layer_count: 0,
            pp_enabled_layer_names: ptr::null(),
            enabled_extension_count: exts.len() as u32,
            pp_enabled_extension_names: exts.as_ptr(),
        };
        let mut instance = ptr::null_mut();
        if create(&info, ptr::null(), &mut instance) != VK_SUCCESS || instance.is_null() {
            return false;
        }
        struct InstanceGuard(*mut c_void, VkDestroyInstance);
        impl Drop for InstanceGuard {
            fn drop(&mut self) {
                unsafe {
                    (self.1)(self.0, ptr::null());
                }
            }
        }
        let _guard = InstanceGuard(instance, destroy);

        let present_ptr = get_proc_addr(
            instance,
            c"vkGetPhysicalDeviceXlibPresentationSupportKHR".as_ptr(),
        );
        if present_ptr.is_null() {
            return false;
        }
        let xlib_present = std::mem::transmute::<
            *mut c_void,
            VkGetPhysicalDeviceXlibPresentationSupportKHR,
        >(present_ptr);

        let mut count = 0u32;
        if enumerate(instance, &mut count, ptr::null_mut()) != VK_SUCCESS || count == 0 {
            return false;
        }
        let mut devices = vec![ptr::null_mut(); (count as usize).min(16)];
        let mut actual = devices.len() as u32;
        let res = enumerate(instance, &mut actual, devices.as_mut_ptr());
        if res != VK_SUCCESS && res != VK_INCOMPLETE {
            return false;
        }
        devices.truncate(actual as usize);

        devices.into_iter().any(|dev| {
            let mut props = VkPhysicalDevicePropertiesBuf {
                api_version: 0,
                driver_version: 0,
                vendor_id: 0,
                device_id: 0,
                device_type: 0,
                _rest: [0; 1004],
            };
            get_props(dev, &mut props);
            if props.vendor_id != NVIDIA_VULKAN_VENDOR_ID
                || props.device_type == VK_PHYSICAL_DEVICE_TYPE_CPU
                || props.api_version < VK_API_VERSION_1_0
            {
                return false;
            }

            let mut ext_count = 0u32;
            if enumerate_dev_exts(dev, ptr::null(), &mut ext_count, ptr::null_mut()) != VK_SUCCESS
                || ext_count == 0
            {
                return false;
            }
            let mut dev_exts = vec![
                VkExtensionProperties {
                    extension_name: [0; 256],
                    spec_version: 0,
                };
                (ext_count as usize).min(4096)
            ];
            let mut actual_exts = dev_exts.len() as u32;
            let ext_res =
                enumerate_dev_exts(dev, ptr::null(), &mut actual_exts, dev_exts.as_mut_ptr());
            if ext_res != VK_SUCCESS && ext_res != VK_INCOMPLETE {
                return false;
            }
            dev_exts.truncate(actual_exts as usize);
            let has_swapchain = dev_exts
                .iter()
                .any(|e| extension_name_matches(&e.extension_name, c"VK_KHR_swapchain"));
            if !has_swapchain {
                return false;
            }

            let mut queue_count = 0u32;
            get_queue_props(dev, &mut queue_count, ptr::null_mut());
            if queue_count == 0 {
                return false;
            }
            let mut queues =
                vec![VkQueueFamilyProperties::default(); (queue_count as usize).min(64)];
            let mut actual_queues = queues.len() as u32;
            get_queue_props(dev, &mut actual_queues, queues.as_mut_ptr());
            (0..actual_queues).any(|q| {
                let qprops = queues[q as usize];
                qprops.queue_count > 0
                    && (qprops.queue_flags & VK_QUEUE_GRAPHICS_BIT) != 0
                    && xlib_present(dev, q, dpy, visual_id) != 0
            })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn proprietary_nvidia_precheck_matches_nvidiactl_or_module_only() {
        let root = std::env::temp_dir().join(format!(
            "clivuu-nvidia-precheck-{}",
            gtk::glib::uuid_string_random()
        ));
        std::fs::create_dir_all(&root).unwrap();
        let ctl = root.join("nvidiactl");
        let module = root.join("nvidia");

        assert!(!has_proprietary_nvidia_at(&ctl, &module));

        std::fs::write(&ctl, b"").unwrap();
        assert!(has_proprietary_nvidia_at(&ctl, &module));
        std::fs::remove_file(&ctl).unwrap();

        std::fs::create_dir_all(&module).unwrap();
        assert!(has_proprietary_nvidia_at(&ctl, &module));

        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn nvidia_vendor_and_swapchain_extension_matching() {
        assert!(is_nvidia_vendor("NVIDIA"));
        assert!(is_nvidia_vendor("NVIDIA Corporation"));
        assert!(!is_nvidia_vendor("Mesa Project"));

        let mut raw = [0 as c_char; 256];
        for (dst, &src) in raw.iter_mut().zip(b"VK_KHR_swapchain") {
            *dst = src as c_char;
        }
        assert!(extension_name_matches(&raw, c"VK_KHR_swapchain"));
        assert!(!extension_name_matches(&raw, c"VK_KHR_surface"));

        // Non-NUL-terminated buffer must fail safely without UB.
        let unterminated = [b'A' as c_char; 256];
        assert!(!extension_name_matches(&unterminated, c"VK_KHR_swapchain"));
    }
}
