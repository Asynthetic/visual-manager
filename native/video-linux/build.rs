//! Compiles `src/shim.c` against the installed headers of FFmpeg. Nothing is
//! linked: the shim opens the libraries when the first video is read.

fn main() {
    println!("cargo:rerun-if-changed=build.rs");
    println!("cargo:rerun-if-changed=src/shim.c");
    // Whether FFmpeg tells what a container crops. Only tests ask for it.
    println!("cargo:rustc-check-cfg=cfg(container_crop)");
    if std::env::var("CARGO_CFG_TARGET_OS").as_deref() != Ok("linux") {
        return;
    }
    let mut build = cc::Build::new();
    // Those of FFmpeg 6.1.
    for (library, version) in [
        ("libavformat", "60.16"),
        ("libavcodec", "60.31"),
        ("libavutil", "58.29"),
        ("libswscale", "7.5"),
    ] {
        let found = pkg_config::Config::new()
            .atleast_version(version)
            .cargo_metadata(false)
            .probe(library);
        match found {
            Ok(found) => {
                if library == "libavcodec" && is_from(&found.version, (61, 10)) {
                    println!("cargo:rustc-cfg=container_crop");
                }
                // Another major version has other libraries, and maybe other structs.
                if let Ok(folder) = pkg_config::get_variable(library, "includedir") {
                    println!("cargo:rerun-if-changed={folder}/{library}/version.h");
                }
                build.includes(found.include_paths)
            }
            Err(error) => panic!(
                "The headers of FFmpeg 6.1 or later are needed to build for Linux. Debian and \
                 Ubuntu have them in libavformat-dev, libavcodec-dev, libavutil-dev and \
                 libswscale-dev, Arch Linux in ffmpeg.\n{error}"
            ),
        };
    }
    build
        .file("src/shim.c")
        .std("c11")
        .extra_warnings(true)
        .warnings_into_errors(false)
        .compile("visual_manager_video_shim");
}

fn is_from(version: &str, least: (u32, u32)) -> bool {
    let mut parts = version.split('.').map_while(|part| part.parse().ok());
    parts.next().zip(parts.next()) >= Some(least)
}
