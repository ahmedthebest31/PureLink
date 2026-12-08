//! Build script: embeds the PureLink icon and version resource in the Windows
//! executable.
//!
//! The whole body is behind `#[cfg(windows)]`, and `winres` is only a
//! `[target.'cfg(target_os = "windows")'.build-dependencies]`, so Linux, macOS
//! and wasm32 builds never compile or run any of it.

#[cfg(windows)]
fn main() {
    println!("cargo:rerun-if-changed=icon.ico");

    let mut resource = winres::WindowsResource::new();
    resource.set_icon("icon.ico");
    resource.set("FileDescription", "PureLink");
    resource.set("ProductName", "PureLink");
    resource.set("LegalCopyright", "MIT License");
    resource.set(
        "Comments",
        "Privacy guard and clipboard cleaner for developers",
    );

    // A missing resource compiler must never break the build: the binary works
    // without an icon, it just looks generic in Explorer.
    if let Err(error) = resource.compile() {
        println!("cargo:warning=could not embed the Windows icon resource: {error}");
    }
}

#[cfg(not(windows))]
fn main() {}
