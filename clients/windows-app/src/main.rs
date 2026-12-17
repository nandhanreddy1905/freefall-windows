// A windowed app: no console window opens behind the tray icon.
#![cfg_attr(windows, windows_subsystem = "windows")]

#[cfg(windows)]
fn main() {
    if let Err(e) = freefall_windows_app::win::run() {
        freefall_windows_app::win::fatal(&e);
        std::process::exit(1);
    }
}

#[cfg(not(windows))]
fn main() {
    eprintln!("freefall-tray is a Windows app; it runs on Windows only");
    std::process::exit(2);
}
