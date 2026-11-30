//! Generates FFmpeg libavcodec/libavutil/libswscale bindings and compiles
//! Vulkan SPIR-V shaders for the Linux Phase 2 viewer & decoder.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=shaders/quad.vert");
    println!("cargo:rerun-if-changed=shaders/quad.frag");

    #[cfg(target_os = "linux")]
    {
        use std::env;
        use std::path::PathBuf;
        use std::process::Command;

        let out_dir = PathBuf::from(env::var("OUT_DIR").unwrap());

        let avcodec = pkg_config::Config::new()
            .probe("libavcodec")
            .expect("libavcodec development files required on Linux");
        let avutil = pkg_config::Config::new()
            .probe("libavutil")
            .expect("libavutil development files required on Linux");
        let swscale = pkg_config::Config::new()
            .probe("libswscale")
            .expect("libswscale development files required on Linux");

        let mut builder = bindgen::Builder::default()
            .header_contents(
                "ffmpeg_wrapper.h",
                r#"
                #include <libavcodec/avcodec.h>
                #include <libavutil/frame.h>
                #include <libavutil/hwcontext.h>
                #include <libavutil/pixfmt.h>
                #include <libavutil/imgutils.h>
                #include <libswscale/swscale.h>
                "#,
            )
            .derive_default(true)
            .allowlist_function("avcodec_.*")
            .allowlist_function("av_packet_.*")
            .allowlist_function("av_new_packet")
            .allowlist_function("av_frame_.*")
            .allowlist_function("av_hwdevice_.*")
            .allowlist_function("av_hwframe_.*")
            .allowlist_function("av_buffer_.*")
            .allowlist_function("av_strerror")
            .allowlist_function("sws_.*")
            .allowlist_type("AVCodec.*")
            .allowlist_type("AVPacket")
            .allowlist_type("AVFrame")
            .allowlist_type("AVHWDeviceType")
            .allowlist_type("AVPixelFormat")
            .allowlist_type("AVBufferRef")
            .allowlist_type("SwsContext")
            .allowlist_type("SwsFlags")
            .allowlist_var("AV_CODEC_.*")
            .allowlist_var("AV_NOPTS_VALUE")
            .allowlist_var("SWS_.*");

        for path in avcodec
            .include_paths
            .iter()
            .chain(avutil.include_paths.iter())
            .chain(swscale.include_paths.iter())
        {
            builder = builder.clang_arg(format!("-I{}", path.display()));
        }

        let bindings = builder
            .generate()
            .expect("failed generating FFmpeg bindings");
        bindings
            .write_to_file(out_dir.join("ffmpeg_bindings.rs"))
            .expect("failed writing ffmpeg_bindings.rs");

        for (src, dst) in [
            ("shaders/quad.vert", out_dir.join("quad.vert.spv")),
            ("shaders/quad.frag", out_dir.join("quad.frag.spv")),
        ] {
            let status = Command::new("glslc")
                .args([src, "-o", dst.to_str().unwrap()])
                .status()
                .expect("glslc must be installed to compile Vulkan SPIR-V shaders");
            assert!(status.success(), "glslc failed compiling {src}");
        }

        let opus = pkg_config::Config::new()
            .probe("opus")
            .expect("libopus development files required on Linux");
        let mut opus_builder = bindgen::Builder::default()
            .header_contents(
                "opus_dec_wrapper.h",
                r#"
                #include <opus/opus.h>
                "#,
            )
            .allowlist_function("opus_decoder_.*")
            .allowlist_function("opus_decode.*")
            .allowlist_function("opus_strerror")
            .allowlist_type("OpusDecoder")
            .allowlist_var("OPUS_.*");
        for path in &opus.include_paths {
            opus_builder = opus_builder.clang_arg(format!("-I{}", path.display()));
        }
        let opus_bindings = opus_builder
            .generate()
            .expect("failed generating libopus decoder bindings");
        opus_bindings
            .write_to_file(out_dir.join("opus_dec_bindings.rs"))
            .expect("failed writing opus_dec_bindings.rs");
    }
}
