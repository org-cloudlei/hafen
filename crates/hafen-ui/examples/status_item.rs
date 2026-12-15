//! Run the native menu check in its own process. `AppKit` requires the main thread.

#[cfg(all(target_os = "macos", target_arch = "aarch64"))]
fn main() -> Result<(), hafen_ui::status_item::Error> {
    hafen_ui::status_item::check_native_menu()
}

#[cfg(not(all(target_os = "macos", target_arch = "aarch64")))]
fn main() {
    eprintln!("This check requires an Apple Silicon Mac.");
    std::process::exit(1);
}
