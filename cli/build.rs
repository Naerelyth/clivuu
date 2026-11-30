use std::{env, ffi::OsStr, fs, path::PathBuf};

fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if env::var_os("CARGO_CFG_TARGET_OS").as_deref() == Some(OsStr::new("linux"))
        && env::var_os("CARGO_CFG_TARGET_ENV").as_deref() == Some(OsStr::new("gnu"))
    {
        let out = PathBuf::from(env::var_os("OUT_DIR").expect("OUT_DIR"));
        let script = out.join("weak-glibc-compat.ld");
        // Rust std probes pidfd_spawnp/pidfd_getpid via extern_weak and falls back to
        // posix_spawnp and /proc/self/fdinfo when null. Resolving them as hidden zeros
        // prevents GNU ld (PR 24718) from recording a hard GLIBC_2.39 VERNEED entry on
        // glibc >= 2.39 build hosts without exporting symbols to shared libraries.
        fs::write(
            &script,
            "PROVIDE_HIDDEN(pidfd_spawnp = 0);\nPROVIDE_HIDDEN(pidfd_getpid = 0);\n",
        )
        .expect("write weak-glibc-compat.ld");
        println!("cargo::rustc-link-arg-bins={}", script.display());
    }
}
