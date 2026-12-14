#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod agent;
mod atomic_file;
// ponytail: mic read/write helpers remain in audio/* for shared cross-platform Input; core uses capture_clients() for MicrophoneUse.
#[allow(dead_code)]
mod audio;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod camera;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod desktop;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod home_assistant;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod instance;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod keychain;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod logging;
#[cfg(target_os = "macos")]
mod macos_key_access;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod mqtt_config;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod plugins;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod shortcut_config;
#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
mod uninstall;
#[cfg(windows)]
mod windows_com;
#[cfg(any(windows, target_os = "macos", target_os = "linux", test))]
mod worker_permit;

#[cfg(any(windows, target_os = "macos", target_os = "linux"))]
fn main() -> std::process::ExitCode {
    #[cfg(target_os = "linux")]
    {
        // HexaAgent renders dialogs in software via softbuffer; disabling GTK3
        // GL probing avoids dlopen'ing Mesa/libLLVM (~50 MB RSS) on X11.
        if std::env::var_os("GDK_GL").is_none() {
            // SAFETY: called on the main thread at startup before spawning any threads.
            unsafe { std::env::set_var("GDK_GL", "disable") };
        }
        #[cfg(target_env = "gnu")]
        // SAFETY: `mallopt` is safe to call at startup before spawning threads.
        unsafe {
            libc::mallopt(libc::M_ARENA_MAX, 2);
        }
    }
    if std::env::args_os()
        .skip(1)
        .eq([std::ffi::OsStr::new("--version")])
        || std::env::args_os().skip(1).eq([std::ffi::OsStr::new("-V")])
    {
        println!("{} {}", env!("CARGO_PKG_NAME"), env!("CARGO_PKG_VERSION"));
        return std::process::ExitCode::SUCCESS;
    }
    #[cfg(windows)]
    if std::env::args_os().skip(1).eq([agent::SENSOR_SERVICE_ARG]) {
        return agent::run_sensor_service();
    }
    #[cfg(target_os = "macos")]
    if std::env::args_os().skip(1).eq([macos_key_access::LOCK_ARG]) {
        return macos_key_access::lock_screen();
    }
    #[cfg(target_os = "macos")]
    if std::env::args_os()
        .skip(1)
        .eq([macos_key_access::CHECK_MEDIA_ARG])
    {
        return macos_key_access::check_media_permission();
    }
    #[cfg(target_os = "macos")]
    {
        let mut args = std::env::args().skip(1);
        if args.next().as_deref() == Some(macos_key_access::MEDIA_KEY_ARG)
            && let Some(kind) = args.next()
            && args.next().is_none()
        {
            return macos_key_access::send_media_key(&kind);
        }
    }
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == instance::UPGRADE_STOP_ARG)
    {
        return desktop::run_upgrade_stop();
    }
    if std::env::args_os()
        .skip(1)
        .any(|arg| arg == uninstall::UNINSTALL_CLEANUP_ARG)
    {
        return desktop::run_uninstall_cleanup();
    }
    if let Err(error) = desktop::run() {
        eprintln!("{error:#}");
        return std::process::ExitCode::FAILURE;
    }
    std::process::ExitCode::SUCCESS
}
#[cfg(not(any(windows, target_os = "macos", target_os = "linux")))]
fn main() {
    eprintln!("HexaAgent supports Windows, macOS, and Linux.");
}
