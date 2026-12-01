pub mod protocol;

slint::include_modules!();

/// Creates the main window and runs the Slint event loop until the window closes.
pub fn run() -> Result<(), slint::PlatformError> {
    let window = AppWindow::new()?;
    window.run()
}

#[cfg(target_os = "android")]
#[unsafe(no_mangle)]
fn android_main(app: slint::android::AndroidApp) {
    android_logger::init_once(
        android_logger::Config::default()
            .with_max_level(log::LevelFilter::Info)
            .with_tag("esp32relay"),
    );
    if let Err(e) = slint::android::init(app) {
        log::error!("failed to initialise the Slint Android backend: {e}");
        return;
    }
    if let Err(e) = run() {
        log::error!("Slint event loop failed: {e}");
    }
}
