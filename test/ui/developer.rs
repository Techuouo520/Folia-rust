// The developer page lays every stored session-log line out as text; one runaway line must not take the page down.

use super::player_fixture::{complete, init};
use folia_ui::{Message, SettingsMessage, SettingsSection, Shell};
use iced::advanced::renderer::Headless;
use iced::{Color, Event, Size};
use iced_runtime::user_interface::{Cache, UserInterface};
use std::time::Duration;
use tracing::Level;

const WINDOW: Size = Size::new(1200.0, 800.0);

fn rss_kb() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .ok()
        .and_then(|status| {
            status.lines().find_map(|line| line.strip_prefix("VmRSS:")?.split_whitespace().next()?.parse().ok())
        })
        .unwrap_or(0)
}

#[test]
#[ignore = "GPU check for the developer page memory report"]
fn one_runaway_log_line_does_not_blow_up_the_developer_page() {
    folia_ui::install_fonts();
    let temp = tempfile::tempdir().unwrap();
    let setup = init(temp.path());
    let log = setup.runtime_log.clone();
    for index in 0..40 {
        log.push(Level::INFO, "folia_player", &format!("sample log line {index}"));
    }
    // The shape `iced_winit` reports a window icon in: one event, hundreds of thousands of pretty-printed numbers.
    log.push(Level::INFO, "iced_winit", &"0,\n".repeat(131_072));
    let (mut shell, initial) = Shell::new(setup);
    complete(&mut shell, initial);
    drop(shell.update(Message::SplashFrame));
    std::thread::sleep(Duration::from_millis(350));
    drop(shell.update(Message::SplashFrame));
    drop(shell.update(Message::OpenSettings));
    drop(shell.update(Message::Settings(SettingsMessage::Section(SettingsSection::Developer))));
    std::thread::sleep(Duration::from_millis(350));
    let mut renderer =
        pollster::block_on(<iced::Renderer as Headless>::new(folia_ui::INTERFACE_FONT, iced::Pixels(16.0), None))
            .unwrap();
    let mut cache = Cache::default();
    let dispatch = |shell: &mut Shell, messages: Vec<Message>| {
        for message in messages {
            drop(shell.update(message));
        }
    };
    let baseline = rss_kb();
    let mut peak = baseline;
    for frame in 0..6 {
        let mut ui = UserInterface::build(shell.view(), WINDOW, std::mem::take(&mut cache), &mut renderer);
        let mut messages = Vec::new();
        ui.update(
            &[Event::Window(iced::window::Event::RedrawRequested(std::time::Instant::now()))],
            iced::mouse::Cursor::Unavailable,
            &mut renderer,
            &mut iced::advanced::clipboard::Null,
            &mut messages,
        );
        ui.draw(
            &mut renderer,
            &shell.theme(),
            &iced::advanced::renderer::Style { text_color: Color::BLACK },
            iced::mouse::Cursor::Unavailable,
        );
        let _ = renderer.screenshot(
            &iced::advanced::graphics::Viewport::with_physical_size(Size::new(1200, 800), 1.0),
            Color::WHITE,
        );
        cache = ui.into_cache();
        let rss = rss_kb();
        eprintln!("frame {frame}: rss {rss} kB (baseline {baseline}, peak {peak})");
        peak = peak.max(rss);
        if frame == 2 {
            dispatch(&mut shell, vec![Message::Settings(SettingsMessage::Frame)]);
        }
        std::thread::sleep(Duration::from_millis(16));
    }
    peak = peak.max(rss_kb());
    assert!(peak - baseline < 96 * 1024, "one log line grew the page by {} kB", peak - baseline);
}
