// Each platform has its own crates for photos and videos with the same functions
// and types. The other modules know both under these names.
#[cfg(target_os = "linux")]
extern crate visual_manager_media_linux as visual_manager_media;
#[cfg(target_os = "linux")]
extern crate visual_manager_video_linux as visual_manager_video;

#[cfg(all(any(target_os = "macos", target_os = "linux"), feature = "workloads"))]
mod browse;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod canvas;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod compare;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod desktop;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod events;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod files;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod find;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod inspect;
#[cfg(all(
    test,
    any(target_os = "macos", target_os = "linux"),
    feature = "workloads"
))]
mod journey;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod launch;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod live;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod loader;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod pictures;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod platform;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod playback;
#[cfg(all(target_os = "linux", feature = "workloads"))]
mod present;
#[cfg(target_os = "linux")]
mod prompt;
#[cfg(all(any(target_os = "macos", target_os = "linux"), feature = "workloads"))]
mod reopen;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod surface;
#[cfg(all(
    any(target_os = "macos", target_os = "linux"),
    any(test, feature = "workloads")
))]
#[cfg_attr(not(feature = "workloads"), allow(dead_code))]
mod tally;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod theme;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod trace;
#[cfg(any(target_os = "macos", target_os = "linux"))]
mod view;
#[cfg(all(any(target_os = "macos", target_os = "linux"), feature = "workloads"))]
mod watch;
#[cfg(all(any(target_os = "macos", target_os = "linux"), feature = "workloads"))]
mod workload;

#[cfg(any(target_os = "macos", target_os = "linux"))]
fn main() -> std::process::ExitCode {
    if std::env::args_os()
        .nth(1)
        .is_some_and(|arg| arg == "--version")
    {
        println!("Visual Manager Native {}", env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    desktop::run()
}

#[cfg(not(any(target_os = "macos", target_os = "linux")))]
fn main() -> std::process::ExitCode {
    eprintln!("The Visual Manager native prototype requires macOS or Linux.");
    std::process::ExitCode::FAILURE
}
