fn main() {
    // Media Foundation 延迟加载：Windows N/KN 版（未装媒体功能包）没有 mfplat.dll，
    // 延迟加载后程序仍能启动，并自动回退到软件编码。
    let target = std::env::var("TARGET").unwrap_or_default();
    if target.contains("windows-msvc") {
        println!("cargo:rustc-link-arg=/DELAYLOAD:mfplat.dll");
        println!("cargo:rustc-link-lib=delayimp");
    }
    let mic = "src/host/mic";
    match std::env::var("CARGO_CFG_TARGET_OS").as_deref() {
        Ok("macos") => {
            let mute = "src/host/audio/mute";
            let hal = "macos/AirhandAudio";
            println!("cargo:rerun-if-changed={mic}/pcm.h");
            println!("cargo:rerun-if-changed={mic}/tap.m");
            println!("cargo:rerun-if-changed={mute}/tap_mute.m");
            println!("cargo:rerun-if-changed={hal}/AirhandAudioCore.h");
            println!("cargo:rerun-if-changed={hal}/AirhandAudioCore.c");
            println!("cargo:rerun-if-changed={hal}/AirhandAudioAuth.h");
            println!("cargo:rerun-if-changed={hal}/AirhandAudioAuth.c");
            cc::Build::new()
                .std("gnu11")
                .flag("-fobjc-arc")
                .flag("-fblocks")
                .file(format!("{mic}/tap.m"))
                .file(format!("{mute}/tap_mute.m"))
                .compile("airhand_mic");
            cc::Build::new()
                .std("gnu11")
                .file(format!("{hal}/AirhandAudioCore.c"))
                .file(format!("{hal}/AirhandAudioAuth.c"))
                .compile("airhand_audio_core");
            for framework in ["AVFAudio", "CoreAudio", "Foundation", "Security"] {
                println!("cargo:rustc-link-lib=framework={framework}");
            }
        }
        Ok("linux") => {
            println!("cargo:rerun-if-changed={mic}/pcm.h");
            println!("cargo:rerun-if-changed={mic}/pipewire.c");
            let pw = pkg_config::Config::new()
                .cargo_metadata(false)
                .atleast_version("0.3.49")
                .probe("libpipewire-0.3")
                .expect("install libpipewire-0.3-dev to build the virtual microphone");
            cc::Build::new()
                .std("gnu11")
                .includes(pw.include_paths)
                .file(format!("{mic}/pipewire.c"))
                .compile("airhand_mic");
            // The archive that references PipeWire must precede it in the ELF linker's input.
            for path in pw.link_paths {
                println!("cargo:rustc-link-search=native={}", path.display());
            }
            for lib in pw.libs {
                println!("cargo:rustc-link-lib={lib}");
            }
        }
        _ => {}
    }
    tauri_build::build()
}
