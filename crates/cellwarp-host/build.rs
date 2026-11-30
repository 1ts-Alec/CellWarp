//! Generates Rust FFI bindings to Linux `libva`, `libva-drm`, `libdrm`, and `gbm`.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=shaders/thumb_luma.comp");
    println!("cargo:rerun-if-changed=shaders/flow_3x3.comp");
    println!("cargo:rerun-if-changed=shaders/hud_detect.comp");

    #[cfg(target_os = "linux")]
    {
        use std::env;
        use std::path::PathBuf;

        let va = pkg_config::Config::new()
            .probe("libva")
            .expect("libva development files are required on Linux");
        let va_drm = pkg_config::Config::new()
            .probe("libva-drm")
            .expect("libva-drm development files are required on Linux");
        let drm = pkg_config::Config::new()
            .probe("libdrm")
            .expect("libdrm development files are required on Linux");
        let gbm = pkg_config::Config::new()
            .probe("gbm")
            .expect("gbm (Mesa) development files are required on Linux");

        let mut builder = bindgen::Builder::default()
            .header_contents(
                "va_wrapper.h",
                r#"
                #include <va/va.h>
                #include <va/va_drm.h>
                #include <va/va_drmcommon.h>
                #include <va/va_vpp.h>
                #include <va/va_enc_hevc.h>
                #include <drm_fourcc.h>
                #include <gbm.h>
                "#,
            )
            .derive_default(true)
            .allowlist_function("va.*")
            .allowlist_function("gbm_.*")
            .allowlist_type("VA.*")
            .allowlist_type("va.*")
            .allowlist_type("gbm_.*")
            .allowlist_var("VA.*")
            .allowlist_var("HEVC_.*")
            .allowlist_var("DRM_FORMAT_.*")
            .allowlist_var("GBM_.*")
            .clang_args(["-D__user="]);

        for path in va
            .include_paths
            .iter()
            .chain(va_drm.include_paths.iter())
            .chain(drm.include_paths.iter())
            .chain(gbm.include_paths.iter())
        {
            builder = builder.clang_arg(format!("-I{}", path.display()));
        }

        let bindings = builder
            .generate()
            .expect("failed to generate libva/gbm bindings");

        let out_path = PathBuf::from(env::var("OUT_DIR").unwrap());
        bindings
            .write_to_file(out_path.join("va_bindings.rs"))
            .expect("failed writing va_bindings.rs");

        let opus = pkg_config::Config::new()
            .probe("opus")
            .expect("libopus development files are required on Linux");
        let mut opus_builder = bindgen::Builder::default()
            .header_contents(
                "opus_wrapper.h",
                r#"
                #include <opus/opus.h>
                "#,
            )
            .allowlist_function("opus_encoder_.*")
            .allowlist_function("opus_encode.*")
            .allowlist_function("opus_strerror")
            .allowlist_type("OpusEncoder")
            .allowlist_var("OPUS_.*");

        for path in &opus.include_paths {
            opus_builder = opus_builder.clang_arg(format!("-I{}", path.display()));
        }
        let opus_bindings = opus_builder
            .generate()
            .expect("failed to generate libopus encoder bindings");
        opus_bindings
            .write_to_file(out_path.join("opus_bindings.rs"))
            .expect("failed writing opus_bindings.rs");

        for (src, dst) in [
            ("shaders/thumb_luma.comp", out_path.join("thumb_luma.comp.spv")),
            ("shaders/flow_3x3.comp", out_path.join("flow_3x3.comp.spv")),
            ("shaders/hud_detect.comp", out_path.join("hud_detect.comp.spv")),
        ] {
            let status = std::process::Command::new("glslc")
                .args([src, "-o", dst.to_str().unwrap()])
                .status()
                .expect("glslc must be installed to compile host compute SPIR-V shaders");
            assert!(status.success(), "glslc failed compiling {src}");
        }
    }
}
