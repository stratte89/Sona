fn main() {
    // Android: link the native library with 16 KB segment alignment, whatever NDK is
    // doing the linking.
    //
    // Devices on Android 15+ may run with 16 KB memory pages, and a library whose LOAD
    // segments are aligned to 4 KB cannot be mapped there — the app dies at startup with
    // a dlopen failure. NDK r28 and later align to 16 KB by default; r27 and earlier
    // align to 4 KB unless told otherwise. That made the alignment of a release depend
    // on which machine built it: the same source gave a 16 KB library on one box and a
    // 4 KB one on another, and nothing in the build said so. A 16 KB-aligned library
    // loads on 4 KB devices too, so there is no case for leaving it to the toolchain.
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() == Ok("android") {
        println!("cargo:rustc-link-arg=-Wl,-z,max-page-size=16384");
    }

    // Built on Windows itself: the application manifest goes into *every* executable this
    // crate links, its test binary included, not only into the app.
    //
    // The dialog plugin calls `TaskDialogIndirect`, which only version 6 of the common
    // controls exports, and an executable gets version 6 only by asking for it in its
    // manifest. `tauri_build` puts that manifest into the app's resources, which are
    // linked into binaries alone — so `cargo test --lib` produced an executable importing
    // a function its comctl32 does not have, and Windows refused to start it
    // (STATUS_ENTRYPOINT_NOT_FOUND) before a single test ran. Here the linker embeds the
    // same manifest everywhere instead, and `tauri_build` is told not to add a second one.
    //
    // Only on a Windows host, where the linker is MSVC's. Releases are cross-built on
    // Linux with lld-link, which may need tools that toolchain lacks to merge a manifest
    // input; they keep getting theirs from `tauri_build`, exactly as before.
    let windows_host_msvc =
        cfg!(windows) && std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc");
    if windows_host_msvc {
        let out = std::path::PathBuf::from(std::env::var("OUT_DIR").expect("OUT_DIR"));
        let manifest = out.join("sona.manifest");
        std::fs::write(&manifest, COMMON_CONTROLS_V6).expect("write the application manifest");
        println!("cargo:rustc-link-arg=/MANIFEST:EMBED");
        println!("cargo:rustc-link-arg=/MANIFESTINPUT:{}", manifest.display());
        let windows = tauri_build::WindowsAttributes::new_without_app_manifest();
        tauri_build::try_build(tauri_build::Attributes::new().windows_attributes(windows))
            .expect("tauri_build");
    } else {
        tauri_build::build();
    }
}

/// What `tauri_build` embeds by default: a dependency on the version 6 common controls.
const COMMON_CONTROLS_V6: &str = r#"<assembly xmlns="urn:schemas-microsoft-com:asm.v1" manifestVersion="1.0">
  <dependency>
    <dependentAssembly>
      <assemblyIdentity
        type="win32"
        name="Microsoft.Windows.Common-Controls"
        version="6.0.0.0"
        processorArchitecture="*"
        publicKeyToken="6595b64144ccf1df"
        language="*"
      />
    </dependentAssembly>
  </dependency>
</assembly>
"#;
