//! Windows: embeds a version resource in `d1vd.exe` (Explorer's Details tab, installers,
//! `(Get-Item d1vd.exe).VersionInfo`). Everywhere else this does nothing.
//!
//! Build scripts run on the host, so the `winresource` build-dependency exists only on a
//! Windows host (`[target.'cfg(windows)'.build-dependencies]`); the resource is compiled
//! only when the target is Windows too, with the Windows SDK's `rc.exe` (`RC_PATH`
//! overrides the search). Cross builds from macOS or Linux get no resource.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    #[cfg(windows)]
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("windows") {
        windows::embed_version_resource();
    }
}

#[cfg(windows)]
mod windows {
    pub fn embed_version_resource() {
        println!("cargo:rerun-if-env-changed=RC_PATH");
        // FileVersion / ProductVersion (string and numeric) come from CARGO_PKG_VERSION.
        let mut res = winresource::WindowsResource::new();
        res.set("ProductName", "D1V")
            .set("FileDescription", "D1V local daemon")
            .set("InternalName", "d1vd")
            .set("OriginalFilename", "d1vd.exe");
        res.compile_for("d1vd")
            .expect("compiling the version resource for d1vd.exe (needs rc.exe from the Windows SDK; set RC_PATH to point at it)");
    }
}
