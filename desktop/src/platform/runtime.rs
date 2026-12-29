//! Process-lived native API bindings. Each adapter loads only its own library.
use clivuu_core::i18n::t;
use std::ffi::{CStr, c_void};

pub(in crate::platform) struct Library(*mut c_void);

impl Library {
    pub(in crate::platform) fn open(name: &CStr) -> Result<Self, String> {
        // Layer-shell registers GTypes and process-long monitor callbacks even
        // when is_supported returns false, and graphics/WSI libraries carry
        // static TLS and global destructors that must not be unloaded in-process.
        // Linux RTLD_NODELETE keeps loaded libraries resident after dlclose.
        // SAFETY: static NUL-terminated soname with RTLD_NOW | RTLD_LOCAL | RTLD_NODELETE.
        let handle = unsafe {
            libc::dlopen(
                name.as_ptr(),
                libc::RTLD_NOW | libc::RTLD_LOCAL | libc::RTLD_NODELETE,
            )
        };
        if handle.is_null() {
            Err(t("The desktop service is unavailable"))
        } else {
            Ok(Self(handle))
        }
    }

    /// SAFETY: caller supplies the exact C ABI function signature for the symbol.
    pub(in crate::platform) unsafe fn symbol<T: Copy>(&self, name: &CStr) -> Result<T, String> {
        let p = unsafe { libc::dlsym(self.0, name.as_ptr()) };
        if p.is_null() || std::mem::size_of::<T>() != std::mem::size_of_val(&p) {
            return Err(t("The desktop service is unavailable"));
        }
        Ok(unsafe { std::mem::transmute_copy(&p) })
    }
}

impl Drop for Library {
    fn drop(&mut self) {
        unsafe {
            libc::dlclose(self.0);
        }
    }
}
