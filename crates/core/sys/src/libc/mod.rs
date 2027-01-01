#![allow(
    non_camel_case_types,
    non_snake_case,
    non_upper_case_globals,
    dead_code,
    unused_imports,
    unused_macros,
    unused_unsafe,
    clippy::all,
    clippy::missing_const_for_fn,
    clippy::use_self,
    clippy::missing_safety_doc
)]

use core::{mem, ptr};

macro_rules! opaque_debug {
    ($($name:ident),+ $(,)?) => {
        $(
            impl ::core::fmt::Debug for $name {
                fn fmt(&self, f: &mut ::core::fmt::Formatter<'_>) -> ::core::fmt::Result {
                    f.debug_struct(stringify!($name)).finish_non_exhaustive()
                }
            }
        )+
    };
}

macro_rules! platform_mod {
    ($(#[$meta:meta])* $name:ident) => {
        $(#[$meta])*
        mod $name;
        $(#[$meta])*
        pub use $name::*;
    };
}

platform_mod!(
    #[cfg(any(unix, windows))]
    common
);
platform_mod!(
    #[cfg(unix)]
    unix
);
platform_mod!(
    #[cfg(any(target_os = "linux", target_os = "android"))]
    linux_like
);
platform_mod!(
    #[cfg(target_os = "linux")]
    linux
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "gnu"))]
    linux_gnu
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    linux_x86_64
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_arch = "aarch64"))]
    linux_aarch64
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "x86_64"))]
    linux_gnu_x86_64
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "aarch64"))]
    linux_gnu_aarch64
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "gnu", target_arch = "riscv64"))]
    linux_gnu_riscv64
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "musl"))]
    linux_musl
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "musl", target_arch = "x86_64"))]
    linux_musl_x86_64
);
platform_mod!(
    #[cfg(all(target_os = "linux", target_env = "musl", target_arch = "aarch64"))]
    linux_musl_aarch64
);
platform_mod!(
    #[cfg(all(target_os = "android", target_arch = "aarch64"))]
    android_aarch64
);
platform_mod!(
    #[cfg(target_vendor = "apple")]
    apple
);
platform_mod!(
    #[cfg(target_os = "macos")]
    macos
);
platform_mod!(
    #[cfg(all(target_os = "macos", target_arch = "x86_64"))]
    macos_x86_64
);
platform_mod!(
    #[cfg(all(target_vendor = "apple", target_arch = "aarch64"))]
    apple_aarch64
);
platform_mod!(
    #[cfg(windows)]
    windows
);
platform_mod!(
    #[cfg(all(target_os = "windows", target_env = "gnu", target_arch = "x86_64"))]
    windows_gnu_x86_64
);
platform_mod!(
    #[cfg(all(target_family = "wasm", target_os = "unknown"))]
    wasm32
);
