// Folia entry point: sets up logging, settings and text, then hands control to the UI.
#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{SystemTime, UNIX_EPOCH};

use folia_i18n::I18n;
use folia_store::{
    AppDirs, AppearanceSettings, DeveloperSettings, GeneralSettings, PlaybackSettings, PlayerSettings, RuntimeLog,
    Store,
};
use folia_ui::{Init, Shell};
use tracing::{Event, Subscriber};
use tracing_subscriber::EnvFilter;
use tracing_subscriber::layer::{Context, Layer, SubscriberExt};
use tracing_subscriber::util::SubscriberInitExt;

// Debug builds keep their data apart from release ones, and both stay apart from the Electron app's "Folia" folder.
const APP_DIR: &str = if cfg!(debug_assertions) { "Folia-rust-dev" } else { "Folia-rust" };
const DEFAULT_LOG: &str =
    if cfg!(debug_assertions) { "debug,wgpu=warn,naga=warn,iced=info,cosmic_text=warn" } else { "info" };

// Keep the event-loop state small on the Windows main-thread stack.
struct Desktop {
    shell: Box<Shell>,
}

fn window_settings() -> anyhow::Result<iced::window::Settings> {
    let image =
        image::load_from_memory_with_format(include_bytes!("../../../assets/icon.png"), image::ImageFormat::Png)?
            .into_rgba8();
    let (width, height) = image.dimensions();
    let icon = iced::window::icon::from_rgba(image.into_raw(), width, height)?;
    #[cfg(windows)]
    folia_render::backend::prepare_taskbar_icon(icon.clone())?;
    Ok(iced::window::Settings {
        icon: Some(icon),
        exit_on_close_request: false,
        ..folia_render::backend::window_settings(folia_ui::INITIAL_WINDOW, folia_ui::MIN_WINDOW_SIZE)
    })
}

/// Feeds every event to the in-memory session log and, when its switch is on, the file.
struct SessionLines {
    log: RuntimeLog,
}

impl<S: Subscriber> Layer<S> for SessionLines {
    fn on_event(&self, event: &Event<'_>, _context: Context<'_, S>) {
        self.log.record_event(event);
    }
}

// Console output, the session log in memory, and a file only while the developer page asks for one.
fn init_logging(dirs: &AppDirs, developer: &DeveloperSettings) -> RuntimeLog {
    let filter = EnvFilter::try_from_env("FOLIA_LOG").unwrap_or_else(|_| EnvFilter::new(DEFAULT_LOG));
    let path = dirs.data.join("logs").join("runtime").join("folia.log");
    let crash_dir = dirs.data.join("logs").join("crash");
    let log = RuntimeLog::new(path.clone());
    log.configure(developer.console_capture_enabled, developer.runtime_log_enabled, developer.runtime_log_mode);
    let session = SessionLines { log: log.clone() };
    tracing_subscriber::registry().with(filter).with(tracing_subscriber::fmt::layer()).with(session).init();
    if developer.runtime_log_enabled {
        tracing::info!(path = %path.display(), mode = ?developer.runtime_log_mode, "runtime log file on");
    }
    install_panic_hook(log.clone(), crash_dir);
    log
}

static PANIC_SHOWN: AtomicBool = AtomicBool::new(false);

fn install_panic_hook(log: RuntimeLog, crash_dir: PathBuf) {
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let backtrace = std::backtrace::Backtrace::force_capture();
        tracing::error!(%info, %backtrace, "panic");
        if log.file_enabled() {
            log.sync();
        }
        let report = format_crash_report(info, &backtrace);
        let saved = write_crash_report(&crash_dir, &report);
        previous(info);
        if !PANIC_SHOWN.swap(true, Ordering::SeqCst) {
            if let Some(path) = saved.as_deref()
                && spawn_crash_dialog(path)
            {
                std::process::exit(101);
            }
            show_crash_dialog(&report, saved.as_deref());
        }
    }));
}

fn crash_dialog_arg() -> Option<PathBuf> {
    let mut args = std::env::args_os().skip(1);
    if args.next().as_deref() == Some(std::ffi::OsStr::new("--crash-dialog")) {
        args.next().map(PathBuf::from)
    } else {
        None
    }
}

fn spawn_crash_dialog(report_path: &Path) -> bool {
    let Ok(exe) = std::env::current_exe() else { return false };
    std::process::Command::new(exe).arg("--crash-dialog").arg(report_path).spawn().is_ok()
}

fn run_crash_dialog(report_path: &Path) {
    let report = std::fs::read_to_string(report_path).unwrap_or_else(|_| "无法读取崩溃日志。".to_owned());
    show_crash_dialog(&report, Some(report_path));
}

fn panic_summary(info: &std::panic::PanicHookInfo<'_>) -> String {
    let payload = info
        .payload()
        .downcast_ref::<&str>()
        .copied()
        .or_else(|| info.payload().downcast_ref::<String>().map(String::as_str))
        .unwrap_or("unknown panic");
    match info.location() {
        Some(loc) => format!("{payload} ({}:{}:{})", loc.file(), loc.line(), loc.column()),
        None => payload.to_owned(),
    }
}

fn format_crash_report(info: &std::panic::PanicHookInfo<'_>, backtrace: &std::backtrace::Backtrace) -> String {
    let summary = panic_summary(info);
    format!("Folia v{}\n{summary}\n\nBacktrace:\n{backtrace}\n", env!("CARGO_PKG_VERSION"))
}

fn write_crash_report(crash_dir: &Path, report: &str) -> Option<PathBuf> {
    std::fs::create_dir_all(crash_dir).ok()?;
    let stamp = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let path = crash_dir.join(format!("crash-{stamp}.log"));
    std::fs::write(&path, report).ok()?;
    Some(path)
}

fn show_crash_dialog(report: &str, saved: Option<&Path>) {
    let mut lines = report.lines();
    let _version = lines.next();
    let summary = lines.next().unwrap_or("unknown panic");
    let bt_lines: Vec<&str> = report.split_once("Backtrace:\n").map_or_else(Vec::new, |(_, bt)| bt.lines().collect());
    let mut preview = bt_lines.iter().take(16).copied().collect::<Vec<_>>().join("\n");
    if bt_lines.len() > 16 {
        preview.push_str("\n...");
    }
    let mut description = format!("不好~因为杂鱼悠悠写得太垃圾了报错了呢\n\n{summary}\n\n错误堆栈:\n{preview}");
    if let Some(path) = saved {
        description.push_str(&format!("\n\n完整崩溃日志已保存至:\n{}", path.display()));
    }
    rfd::MessageDialog::new()
        .set_level(rfd::MessageLevel::Error)
        .set_title("Folia")
        .set_description(description)
        .show();
}

fn main() -> anyhow::Result<()> {
    if let Some(report_path) = crash_dialog_arg() {
        run_crash_dialog(&report_path);
        return Ok(());
    }
    let dirs = AppDirs::new(APP_DIR)?;
    let store = Store::at(&dirs.config);
    let developer: DeveloperSettings = store.load_or_default();
    let log = init_logging(&dirs, &developer);
    let general = GeneralSettings::load(&store).unwrap_or_else(|err| {
        tracing::warn!(error = &err as &dyn std::error::Error, "general settings unreadable, using defaults");
        GeneralSettings::default()
    });
    let system_locale = sys_locale::get_locale();
    let i18n = I18n::new(general.language.resolve(system_locale.as_deref()))?;
    tracing::info!(version = env!("CARGO_PKG_VERSION"), config = %store.dir().display(), language = i18n.language().code(), "starting");
    folia_ui::install_fonts();
    let graphics_failure = i18n.t("status.graphicsInitializationFailed").to_owned();
    let graphics: folia_store::GraphicsSettings = store.load_or_default();
    let system_reduced_motion = graphics.motion.follow_system
        && folia_ui::graphics::system_preference().unwrap_or_else(|error| {
            tracing::warn!(%error, "cannot read initial system animation preference");
            false
        });
    folia_render::backend::configure_power_preference(folia_ui::graphics::power_preference(graphics.gpu_preference));

    let init = Init {
        storage: folia_store::StorageSettings::load_and_resume(&store).unwrap_or_else(|error| {
            tracing::warn!(
                error = &error as &dyn std::error::Error,
                "cache directory settings unreadable, using defaults"
            );
            Default::default()
        }),
        appearance: AppearanceSettings::load(&store).unwrap_or_else(|err| {
            tracing::warn!(error = &err as &dyn std::error::Error, "appearance settings unreadable, using defaults");
            AppearanceSettings::default()
        }),
        graphics,
        scene: store.load_or_default::<folia_store::SceneSettings>(),
        system_reduced_motion,
        analysis_models: std::env::current_exe()?
            .parent()
            .unwrap_or_else(|| std::path::Path::new("."))
            .join("assets")
            .join("models"),
        theme: store.load_or_default::<folia_store::ThemeSettings>(),
        audio: store.load_or_default::<folia_store::AudioSettings>(),
        playback: PlaybackSettings::load(&store).unwrap_or_else(|err| {
            tracing::warn!(error = &err as &dyn std::error::Error, "playback settings unreadable, using defaults");
            Default::default()
        }),
        player: store.load_or_default::<PlayerSettings>(),
        visualizer: store.load_or_default::<folia_store::VisualizerSettings>(),
        developer,
        runtime_log: log.clone(),
        library_db: dirs.data.join("library.db"),
        cache_dir: dirs.cache.clone(),
        data_dir: dirs.data.clone(),
        keyring_service: APP_DIR.to_owned(),
        open_files: std::env::args_os().skip(1).map(std::path::PathBuf::from).collect(),
        store,
        general,
        i18n,
        system_locale,
    };
    let interface_font = folia_ui::interface_font_for(init.i18n.language());
    let settings = window_settings()?;
    let result = iced::daemon(
        move || {
            let (shell, task) = Shell::boot(init.clone(), settings.clone());
            (Desktop { shell: Box::new(shell) }, task)
        },
        |desktop: &mut Desktop, message| {
            #[cfg(target_os = "macos")]
            if matches!(message, folia_ui::Message::WindowReady(Some(_))) {
                release_quit_shortcut();
            }
            desktop.shell.update(message)
        },
        host_view,
    )
    .default_font(interface_font)
    .title(|desktop: &Desktop, id| desktop.shell.title_for(id))
    .theme(|desktop: &Desktop, _| desktop.shell.theme())
    .style(|desktop: &Desktop, theme| iced::theme::Style {
        background_color: iced::Color::TRANSPARENT,
        ..desktop.shell.window_style(theme)
    })
    .subscription(|desktop: &Desktop| desktop.shell.subscription())
    .run();
    if let Err(err) = result {
        tracing::error!(error = &err as &dyn std::error::Error, "application initialization failed");
        log.sync();
        rfd::MessageDialog::new()
            .set_level(rfd::MessageLevel::Error)
            .set_title("Folia")
            .set_description(format!("{graphics_failure}\n\n{err}"))
            .show();
        return Err(err.into());
    }
    log.sync();
    Ok(())
}

// Let iced deliver Command-Q to the shell after winit has installed its native application menu.
#[cfg(target_os = "macos")]
fn release_quit_shortcut() {
    use objc2_app_kit::NSApplication;
    use objc2_foundation::{MainThreadMarker, ns_string};

    let Some(mtm) = MainThreadMarker::new() else {
        tracing::error!("cannot configure the quit shortcut outside the main thread");
        return;
    };
    let app = NSApplication::sharedApplication(mtm);
    let Some(menu) = app.mainMenu().and_then(|bar| bar.itemAtIndex(0)).and_then(|item| item.submenu()) else {
        return;
    };
    for item in (0..menu.numberOfItems()).filter_map(|index| menu.itemAtIndex(index)) {
        if item.action().is_some_and(|action| action.name() == c"terminate:")
            && *item.keyEquivalent() == *ns_string!("q")
        {
            item.setKeyEquivalent(ns_string!(""));
        }
    }
}

fn host_view(
    desktop: &Desktop,
    window: iced::window::Id,
) -> iced::Element<'_, folia_ui::Message, iced::Theme, folia_render::HostRenderer> {
    folia_render::host(desktop.shell.view_window(window))
}
