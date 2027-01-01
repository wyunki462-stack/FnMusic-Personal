mod app;
mod artwork;
mod daily;
mod desktop;
mod experience;
mod icons;
mod media;
mod mini_player;
mod motion;
mod notifications;
mod oauth;
mod spectrum;
mod track_table;
mod updater;
mod vault;
mod wallpaper;
mod widgets;

use eframe::egui::{self, FontData, FontDefinitions, FontFamily, ViewportBuilder};

pub fn log_line(file: &str, text: &str) {
    use std::io::Write;
    let dir = std::env::var_os("FNMUSIC_DATA_DIR")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("LOCALAPPDATA").map(|root| std::path::PathBuf::from(root).join("FnMusic"))
        });
    let Some(dir) = dir else { return };
    let _ = std::fs::create_dir_all(&dir);
    if let Ok(mut handle) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join(file))
    {
        let _ = writeln!(handle, "{text}");
    }
}

fn install_panic_logger() {
    std::panic::set_hook(Box::new(|info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_owned();
        let location = info
            .location()
            .map(|location| format!("{}:{}:{}", location.file(), location.line(), location.column()))
            .unwrap_or_else(|| "unknown".into());
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|message| (*message).to_owned())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "non-string panic payload".into());
        let timestamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_secs())
            .unwrap_or(0);
        let backtrace = std::backtrace::Backtrace::force_capture();
        let line = format!(
            "[{timestamp}] PANIC thread={name} at {location}: {message}\n{backtrace}\n"
        );
        log_line("panic.log", &line);
    }));
}

pub fn run() -> eframe::Result {
    install_panic_logger();
    log_line(
        "lifecycle.log",
        &format!(
            "[{}] start pid={} version={}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
            std::process::id(),
            env!("CARGO_PKG_VERSION")
        ),
    );
    if updater::handle_command()
        .map_err(|error| eframe::Error::AppCreation(Box::new(std::io::Error::other(error))))?
    {
        return Ok(());
    }
    let Some(vault) = vault::Vault::open_or_activate()
        .map_err(|err| eframe::Error::AppCreation(Box::new(err)))?
    else {
        return Ok(());
    };
    let _apartment =
        media::Apartment::new().map_err(|err| eframe::Error::AppCreation(Box::new(err)))?;
    if let Err(err) = desktop::register_shell_identity() {
        eprintln!("Windows 应用标识注册失败：{err}");
    }
    let mut viewport = ViewportBuilder::default()
        .with_inner_size([1200.0, 800.0])
        .with_min_inner_size([760.0, 560.0])
        .with_decorations(false);
    if let Some(icon) = icons::window_icon() {
        viewport = viewport.with_icon(icon);
    }
    let options = eframe::NativeOptions {
        viewport,
        ..Default::default()
    };
    let result = eframe::run_native(
        "飞牛音乐 · FnMusic",
        options,
        Box::new(move |context| {
            install_chinese_fonts(&context.egui_ctx);
            let mut app = app::MusicApp::with_vault(context.egui_ctx.clone(), vault)?;
            use raw_window_handle::HasWindowHandle;
            if let Ok(handle) = context.window_handle()
                && let raw_window_handle::RawWindowHandle::Win32(handle) = handle.as_raw()
            {
                app.install_desktop(windows::Win32::Foundation::HWND(handle.hwnd.get() as *mut _));
            }
            Ok(Box::new(app))
        }),
    );
    log_line(
        "lifecycle.log",
        &format!(
            "[{}] exit pid={} result={}",
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_secs())
                .unwrap_or(0),
            std::process::id(),
            match &result {
                Ok(()) => "ok".to_owned(),
                Err(error) => format!("err: {error}"),
            }
        ),
    );
    result
}

fn install_chinese_fonts(ctx: &egui::Context) {
    let Some(windows) = std::env::var_os("WINDIR").map(std::path::PathBuf::from) else {
        return;
    };
    let mut fonts = FontDefinitions::default();
    let mut primary = None;
    for name in ["msyh.ttc", "msyh.ttf", "simsun.ttc", "seguisym.ttf"] {
        if let Ok(bytes) = std::fs::read(windows.join("Fonts").join(name)) {
            if primary.is_none() && name.starts_with("msyh") {
                primary = Some(name.to_owned());
            }
            fonts
                .font_data
                .insert(name.into(), FontData::from_owned(bytes).into());
            for family in [FontFamily::Proportional, FontFamily::Monospace] {
                fonts.families.entry(family).or_default().push(name.into());
            }
        }
    }
    if let Some(primary) = primary {
        let family = fonts.families.entry(FontFamily::Proportional).or_default();
        family.retain(|name| name != &primary);
        family.insert(0, primary);
    }
    ctx.set_fonts(fonts);
}
