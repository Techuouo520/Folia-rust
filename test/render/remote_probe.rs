// Runs the real daemon on a private Windows desktop with isolated settings and silent playback.

#[cfg(windows)]
fn main() {
    windows::run();
}

#[cfg(not(windows))]
fn main() {
    eprintln!("This probe requires a private Windows desktop.");
    std::process::exit(1);
}

#[cfg(windows)]
mod windows {
    use std::sync::{Arc, Mutex};
    use std::time::{Duration, Instant};

    use folia_core::{QueueSnapshot, Repeat, Track};
    use folia_render::{backend, desktop_window};
    use folia_store::{MemoryMonitor, PlaybackSession, PlaybackSettings, Store};
    use folia_ui::{Init, Message as App, PlaybackMessage, Shell, remote::Message as Remote};
    use iced::{Subscription, Task, window};
    use serde_json::{Value, json};
    use windows_sys::Win32::System::StationsAndDesktops::{
        CloseDesktop, CreateDesktopW, DESKTOP_CREATEMENU, DESKTOP_CREATEWINDOW, DESKTOP_READOBJECTS,
        DESKTOP_WRITEOBJECTS, SetThreadDesktop,
    };

    #[derive(Debug, Clone)]
    enum Message {
        App(App),
        Tick,
        DragFinished(Result<DragResult, String>),
        Latest(Option<window::Id>),
        Oldest(Option<window::Id>),
        Raw(window::Id, u64),
        Shot(window::Screenshot),
    }

    struct Probe {
        shell: Box<Shell>,
        tick: u32,
        main: window::Id,
        main_raw: Option<u64>,
        window_only: bool,
        drag_only: bool,
        drag_main_visible: bool,
        drag_display: bool,
        drag_paused: bool,
        drag_target_main: bool,
        drag_native_loop: bool,
        drag: Option<Drag>,
        remote: Option<(window::Id, u64)>,
        closed_raw: Option<u64>,
        monitor: MemoryMonitor,
        started: Instant,
        last_frame: Option<Instant>,
        intervals: Vec<f64>,
        reports: Arc<Mutex<Vec<Value>>>,
        shots: Arc<Mutex<Vec<window::Screenshot>>>,
        card_y: f32,
    }

    struct Drag {
        move_events: usize,
        result: Option<DragResult>,
    }

    #[derive(Debug, Clone)]
    struct DragResult {
        position: [i32; 2],
        commands: usize,
        response_ms: Vec<f64>,
        schedule_ms: Vec<f64>,
        elapsed: Duration,
    }

    fn timings(values: &[f64]) -> Value {
        let mut values = values.to_vec();
        values.sort_by(f64::total_cmp);
        json!({"samples":values.len(),"median_ms":values.get(values.len()/2),
            "p95_ms":values.get(values.len()*95/100),"max_ms":values.last()})
    }

    fn native_move_state(native: &winit::window::Window, entering: bool) {
        use windows_sys::Win32::UI::WindowsAndMessaging::{SendMessageW, WM_ENTERSIZEMOVE, WM_EXITSIZEMOVE};
        use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
        let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else { panic!("expected Win32") };
        // SAFETY: The owner thread toggles only this private window's move marker; no input or modal loop is injected.
        unsafe {
            SendMessageW(handle.hwnd.get() as _, if entering { WM_ENTERSIZEMOVE } else { WM_EXITSIZEMOVE }, 0, 0)
        };
    }

    // Moves only the private window, without winit's extra InvalidateRgn or an iced message for each step.
    fn drag_window(native: Arc<winit::window::Window>, hwnd: isize) -> Result<DragResult, String> {
        use windows_sys::Win32::UI::WindowsAndMessaging::{
            SWP_ASYNCWINDOWPOS, SWP_NOACTIVATE, SWP_NOSIZE, SWP_NOZORDER, SetWindowPos,
        };
        let origin = native.outer_position().unwrap();
        let started = Instant::now();
        let mut result = DragResult {
            position: [origin.x, origin.y],
            commands: 0,
            response_ms: Vec::with_capacity(1500),
            schedule_ms: Vec::with_capacity(1500),
            elapsed: Duration::ZERO,
        };
        while started.elapsed() < Duration::from_secs(6) {
            let due = started + Duration::from_millis(result.commands as u64 * 4);
            if let Some(wait) = due.checked_duration_since(Instant::now()) {
                std::thread::sleep(wait);
            }
            let angle = result.commands as f64 * 0.07;
            result.position = [origin.x + (angle.cos() * 96.0) as i32, origin.y + (angle.sin() * 42.0) as i32];
            result.commands += 1;
            let requested = Instant::now();
            result.schedule_ms.push(requested.saturating_duration_since(due).as_secs_f64() * 1000.0);
            // SAFETY: The owner thread supplied this private HWND; the Arc keeps it alive until readback completes.
            if unsafe {
                SetWindowPos(
                    hwnd as _,
                    std::ptr::null_mut(),
                    result.position[0],
                    result.position[1],
                    0,
                    0,
                    SWP_ASYNCWINDOWPOS | SWP_NOZORDER | SWP_NOSIZE | SWP_NOACTIVATE,
                )
            } == 0
            {
                return Err(std::io::Error::last_os_error().to_string());
            }
            loop {
                let actual = native.outer_position().unwrap();
                if [actual.x, actual.y] == result.position {
                    break;
                }
                if requested.elapsed() > Duration::from_secs(1) {
                    return Err(format!("native move timed out: expected {:?}, got {actual:?}", result.position));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            result.response_ms.push(requested.elapsed().as_secs_f64() * 1000.0);
        }
        result.elapsed = started.elapsed();
        Ok(result)
    }

    impl Probe {
        fn drag_native(&self) -> Arc<winit::window::Window> {
            backend::native_window(if self.drag_target_main { self.main_raw.unwrap() } else { self.remote.unwrap().1 })
                .unwrap()
        }
        fn action(&mut self, message: App) -> Task<Message> {
            self.shell.update(message).map(Message::App)
        }

        fn remote(&mut self, message: Remote) -> Task<Message> {
            self.action(App::Remote(message))
        }

        fn update(&mut self, message: Message) -> Task<Message> {
            match message {
                Message::App(message) => {
                    if let App::WindowReady(Some(id)) = &message {
                        let id = *id;
                        self.main = id;
                        return Task::batch([
                            self.action(message),
                            window::raw_id::<Message>(id).map(move |raw| Message::Raw(id, raw)),
                        ]);
                    }
                    if matches!(message, App::VisualFrame | App::UiFrame)
                        && (!self.drag_only || self.drag.as_ref().is_some_and(|drag| drag.result.is_none()))
                    {
                        let now = Instant::now();
                        if let Some(previous) = self.last_frame {
                            self.intervals.push(now.duration_since(previous).as_secs_f64() * 1000.0);
                        }
                        self.last_frame = Some(now);
                    }
                    if let App::Remote(Remote::Event(id, iced::Event::Window(window::Event::Moved(_)), _)) = &message
                        && self.remote.is_some_and(|(remote, _)| remote == *id)
                        && let Some(drag) = &mut self.drag
                        && drag.result.is_none()
                    {
                        drag.move_events += 1;
                    }
                    self.action(message)
                }
                Message::Latest(Some(id)) => {
                    if self.drag_only && id == self.main {
                        return Task::none();
                    }
                    assert_ne!(id, self.main, "remote window was never created");
                    window::raw_id::<Message>(id).map(move |raw| Message::Raw(id, raw))
                }
                Message::Latest(None) if self.drag_only && self.tick <= 2 => Task::none(),
                Message::Latest(None) => panic!("daemon lost all windows"),
                Message::Oldest(Some(id)) => {
                    self.main = id;
                    window::raw_id::<Message>(id).map(move |raw| Message::Raw(id, raw))
                }
                Message::Oldest(None) => Task::none(),
                Message::Raw(id, raw) => {
                    if id == self.main {
                        self.main_raw = Some(raw);
                    } else {
                        self.remote = Some((id, raw));
                    }
                    Task::none()
                }
                Message::Shot(shot) => {
                    self.shots.lock().unwrap().push(shot);
                    Task::none()
                }
                Message::Tick => {
                    if self.drag_only
                        && self.tick == 2
                        && (!self
                            .remote
                            .is_some_and(|(id, raw)| id != self.main && backend::native_window(raw).is_some())
                            || self.drag_target_main
                                && !self.main_raw.is_some_and(|raw| backend::native_window(raw).is_some()))
                    {
                        assert!(
                            self.started.elapsed() < Duration::from_secs(10),
                            "required native windows were not ready within 10 seconds"
                        );
                        return Task::batch([
                            window::latest().map(Message::Latest),
                            window::oldest().map(Message::Oldest),
                        ]);
                    }
                    self.tick += 1;
                    if self.drag_only { self.drag_tick() } else { self.step() }
                }
                Message::DragFinished(result) => {
                    if self.drag_native_loop {
                        native_move_state(&self.drag_native(), false);
                    }
                    self.monitor.stop();
                    self.drag.as_mut().unwrap().result = Some(result.expect("native drag worker failed"));
                    Task::none()
                }
            }
        }

        fn drag_tick(&mut self) -> Task<Message> {
            match self.tick {
                1 | 2 => self.step(),
                3 => {
                    let id = self.remote.unwrap().0;
                    Task::batch([
                        if self.drag_main_visible { Task::none() } else { window::minimize(self.main, true) },
                        if self.drag_paused {
                            Task::none()
                        } else {
                            self.action(App::Playback(PlaybackMessage::Toggle))
                        },
                        if self.drag_display && !self.drag_paused {
                            self.action(App::Navigate(folia_ui::Page::NowPlaying))
                        } else {
                            Task::none()
                        },
                        self.remote(Remote::Event(
                            id,
                            iced::Event::Mouse(iced::mouse::Event::CursorMoved {
                                position: iced::Point::new(300.0, 60.0),
                            }),
                            iced::event::Status::Ignored,
                        )),
                    ])
                }
                4 => {
                    let native = self.drag_native();
                    use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
                    let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
                        panic!("expected Win32")
                    };
                    let hwnd = handle.hwnd.get();
                    if self.drag_native_loop {
                        native_move_state(&native, true);
                    }
                    self.drag = Some(Drag { move_events: 0, result: None });
                    self.reset_measurement("remote-programmatic-drag");
                    let (send, receive) = iced::futures::channel::oneshot::channel();
                    std::thread::Builder::new()
                        .name("remote-drag-probe".into())
                        .spawn(move || {
                            let _ = send.send(drag_window(native, hwnd));
                        })
                        .unwrap();
                    Task::perform(async move { receive.await.expect("drag worker stopped") }, Message::DragFinished)
                }
                11..=14 if self.drag.as_ref().is_some_and(|drag| drag.result.is_some()) => {
                    self.measure_drag();
                    self.drag = None;
                    self.action(App::WindowClosing)
                }
                15.. => panic!("drag probe did not exit after flushing the last position"),
                _ => Task::none(),
            }
        }

        fn measure_drag(&mut self) {
            let drag = self.drag.as_ref().unwrap();
            let result = drag.result.as_ref().unwrap();
            let history = self.monitor.history();
            let points: Vec<_> = history.points.iter().skip(1).collect();
            assert!(!points.is_empty(), "drag phase produced no resource samples");
            assert!(result.commands > 0, "native moves were never requested");
            assert!(self.drag_paused || !self.intervals.is_empty(), "remote stopped advancing while moving");
            let latest = points.last().unwrap();
            let native = self.drag_native();
            let position = native.outer_position().unwrap();
            assert_eq!([position.x, position.y], result.position);
            let report = json!({
                "phase":"remote-programmatic-drag", "native_mouse_move_loop":false,
                "drag_target":if self.drag_target_main { "main" } else { "remote" },
                "native_move_marker":self.drag_native_loop,
                "main_window_visible":self.drag_main_visible,
                "display_monet_scene":self.drag_display,
                "playing":!self.drag_paused, "page":if self.drag_display && !self.drag_paused { "now_playing" } else { "library" },
                "duration_seconds":result.elapsed.as_secs_f64(), "move_commands":result.commands,
                "requested_interval_ms":4, "readback_poll_interval_ms":1, "app_move_messages":drag.move_events,
                "cpu_percent_all_cores":points.iter().map(|point|point.cpu_percent).sum::<f32>()/points.len() as f32,
                "working_set_mb":latest.working_set_mb,"private_mb":latest.private_mb,
                "frame_updates_per_second":self.intervals.len() as f64/result.elapsed.as_secs_f64(),
                "frame_intervals":timings(&self.intervals),"worker_schedule_delay":timings(&result.schedule_ms),
                "cross_thread_move_and_readback":timings(&result.response_ms), "final_position":result.position,
            });
            eprintln!("{report}");
            self.reports.lock().unwrap().push(report);
        }

        fn measure(&mut self, name: &str) {
            let history = self.monitor.history();
            let points: Vec<_> = history.points.iter().skip(1).collect();
            assert!(!points.is_empty());
            self.intervals.sort_by(f64::total_cmp);
            let latest = points.last().unwrap();
            let rate = self.intervals.len() as f64 / self.started.elapsed().as_secs_f64();
            if name == "main-minimized-playing" {
                assert!(rate < 2.0, "hidden windows retained a fast frame clock: {rate}");
            } else {
                assert!((45.0..=65.0).contains(&rate), "visible remote lost the shared 60fps clock: {rate}");
            }
            let report = json!({"phase":name,"cpu_percent_all_cores":points.iter().map(|p|p.cpu_percent).sum::<f32>()/points.len() as f32,
                "working_set_mb":latest.working_set_mb,"private_mb":latest.private_mb,"frame_updates_per_second":self.intervals.len() as f64/self.started.elapsed().as_secs_f64(),
                "median_interval_ms":self.intervals.get(self.intervals.len()/2),"p95_interval_ms":self.intervals.get(self.intervals.len()*95/100)});
            eprintln!("{report}");
            self.reports.lock().unwrap().push(report);
        }

        fn reset_measurement(&mut self, name: &str) {
            self.monitor.start(1000);
            self.started = Instant::now();
            self.last_frame = None;
            self.intervals.clear();
            eprintln!("MEASURE {name} pid={}", std::process::id());
        }

        fn step(&mut self) -> Task<Message> {
            match self.tick {
                1 => {
                    assert!(self.shell.title().contains("Remote probe"));
                    let main = self.main;
                    Task::batch([
                        self.remote(Remote::Open),
                        window::raw_id::<Message>(main).map(move |raw| Message::Raw(main, raw)),
                    ])
                }
                2 | 27 | 34 => window::latest().map(Message::Latest),
                3 => {
                    if self.window_only {
                        self.tick = 26;
                    }
                    Task::batch([
                        window::minimize(self.main, true),
                        self.action(App::Playback(PlaybackMessage::Toggle)),
                    ])
                }
                4 => {
                    self.reset_measurement("remote-playing");
                    Task::none()
                }
                15 => {
                    self.measure("remote-playing");
                    self.closed_raw = self.remote.map(|(_, raw)| raw);
                    self.remote(Remote::Close)
                }
                16 => {
                    assert!(backend::native_window(self.closed_raw.unwrap()).is_none(), "remote surface leaked");
                    self.reset_measurement("main-minimized-playing");
                    Task::none()
                }
                26 => {
                    self.measure("main-minimized-playing");
                    self.remote(Remote::Open)
                }
                28 => Task::batch([self.remote(Remote::ClickThrough(true)), self.remote(Remote::Taskbar(true))]),
                29 => {
                    self.assert_through(true);
                    Task::batch([self.remote(Remote::Unlock), self.remote(Remote::Taskbar(false))])
                }
                30 => {
                    self.assert_through(false);
                    let (_, raw) = self.remote.unwrap();
                    let native = backend::native_window(raw).unwrap();
                    let geometry = desktop_window::geometry(&native);
                    let area = geometry.current_work_area.unwrap();
                    self.card_y = area.y + area.height - geometry.size.height * geometry.scale - 8.0;
                    desktop_window::place(&native, Some(iced::Point::new(area.x + 20.0, self.card_y)), geometry.size);
                    self.remote(Remote::Queue)
                }
                31 => {
                    let native = backend::native_window(self.remote.unwrap().1).unwrap();
                    let geometry = desktop_window::geometry(&native);
                    assert!(geometry.size.height > 184.0);
                    assert!(geometry.position.unwrap().y < self.card_y, "queue failed to expand upwards");
                    self.remote(Remote::Queue)
                }
                32 => {
                    self.closed_raw = self.remote.map(|(_, raw)| raw);
                    self.remote(Remote::Close)
                }
                33 => {
                    assert!(backend::native_window(self.closed_raw.unwrap()).is_none());
                    self.remote(Remote::Open)
                }
                35 => Task::batch([window::minimize(self.main, false), self.action(App::ToggleFullscreen)]),
                36 => self.remote(Remote::MainPin(true)),
                37 => self.action(App::ToggleFullscreen),
                38 => {
                    let main = backend::native_window(self.main_raw.unwrap()).unwrap();
                    assert!(main.fullscreen().is_none());
                    assert!(main.is_resizable(), "remote settings changed fullscreen restoration");
                    window::minimize(self.main, true)
                }
                39 => {
                    let (id, _) = self.remote.unwrap();
                    self.remote(Remote::Event(
                        id,
                        iced::Event::Mouse(iced::mouse::Event::CursorMoved { position: iced::Point::new(300.0, 60.0) }),
                        iced::event::Status::Ignored,
                    ))
                }
                40 => {
                    self.assert_compact_region();
                    window::screenshot(self.remote.unwrap().0).map(Message::Shot)
                }
                41 => self.remote(Remote::Background),
                42 => window::screenshot(self.remote.unwrap().0).map(Message::Shot),
                43 => self.remote(Remote::Background),
                44 => window::screenshot(self.remote.unwrap().0).map(Message::Shot),
                45 => {
                    let id = self.remote.unwrap().0;
                    let volume =
                        self.action(App::RemoteInput(id, Box::new(App::Playback(PlaybackMessage::Volume(0.0)))));
                    Task::batch([volume, self.action(App::WindowClosing)])
                }
                50.. => panic!("daemon did not exit after flushing settings and playback"),
                _ => Task::none(),
            }
        }

        fn assert_through(&self, enabled: bool) {
            use windows_sys::Win32::UI::WindowsAndMessaging::{GWL_EXSTYLE, GetWindowLongPtrW, WS_EX_TRANSPARENT};
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let native = backend::native_window(self.remote.unwrap().1).unwrap();
            let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
                panic!("expected Win32")
            };
            // SAFETY: Reads one style word from the live private-desktop companion window.
            let style = unsafe { GetWindowLongPtrW(handle.hwnd.get() as _, GWL_EXSTYLE) } as u32;
            assert_eq!(style & WS_EX_TRANSPARENT != 0, enabled);
        }

        fn assert_compact_region(&self) {
            use windows_sys::Win32::Graphics::Dwm::{DWMWA_WINDOW_CORNER_PREFERENCE, DwmGetWindowAttribute};
            use windows_sys::Win32::Graphics::Gdi::{CreateRectRgn, DeleteObject, GetWindowRgn, PtInRegion};
            use winit::raw_window_handle::{HasWindowHandle, RawWindowHandle};
            let native = backend::native_window(self.remote.unwrap().1).unwrap();
            let RawWindowHandle::Win32(handle) = native.window_handle().unwrap().as_raw() else {
                panic!("expected Win32")
            };
            let scale = native.scale_factor();
            // SAFETY: The companion is live on this private desktop; the temporary region is owned here.
            unsafe {
                let mut corner = 0u32;
                assert_eq!(
                    DwmGetWindowAttribute(
                        handle.hwnd.get() as _,
                        DWMWA_WINDOW_CORNER_PREFERENCE as _,
                        (&mut corner as *mut u32).cast(),
                        4
                    ),
                    0
                );
                assert_eq!(corner, 1, "DWM must not round the rectangular transparent host");
                let region = CreateRectRgn(0, 0, 0, 0);
                assert!(!region.is_null());
                let kind = GetWindowRgn(handle.hwnd.get() as _, region);
                let empty = PtInRegion(region, (20.0 * scale) as i32, (90.0 * scale) as i32);
                let card = PtInRegion(region, (300.0 * scale) as i32, (90.0 * scale) as i32);
                DeleteObject(region);
                assert_ne!(kind, 0, "the real companion never received its native shape");
                assert_eq!(empty, 0, "collapsed sleeve retained its native backing");
                assert_ne!(card, 0, "native shape clipped the card");
            }
        }

        fn subscription(&self) -> Subscription<Message> {
            Subscription::batch([
                self.shell.subscription().map(Message::App),
                iced::time::every(Duration::from_secs(1)).map(|_| Message::Tick),
            ])
        }
    }

    fn view(probe: &Probe, id: window::Id) -> iced::Element<'_, Message, iced::Theme, folia_render::HostRenderer> {
        folia_render::host(probe.shell.view_window(id).map(Message::App))
    }

    pub fn run() {
        let name: Vec<u16> = format!("folia-remote-probe-{}\0", std::process::id()).encode_utf16().collect();
        // SAFETY: This process has not created any windows; its desktop is never switched to the user's display.
        let desktop = unsafe {
            CreateDesktopW(
                name.as_ptr(),
                std::ptr::null(),
                std::ptr::null(),
                0,
                DESKTOP_CREATEWINDOW | DESKTOP_CREATEMENU | DESKTOP_READOBJECTS | DESKTOP_WRITEOBJECTS,
                std::ptr::null(),
            )
        };
        assert!(!desktop.is_null());
        // SAFETY: The main thread has no GUI objects and owns the live private desktop handle.
        assert_ne!(unsafe { SetThreadDesktop(desktop) }, 0);
        let temp = tempfile::tempdir().unwrap();
        let path = temp.path();
        let store = Store::at(path.join("config"));
        let audio = path.join("probe.flac");
        std::fs::write(&audio, include_bytes!("../player/fixtures/seek.flac")).unwrap();
        std::fs::write(path.join("cover.jpg"), include_bytes!("../../assets/preview/placeholder_cover.jpg")).unwrap();
        std::fs::write(
            audio.with_extension("lrc"),
            "[00:00.00]<00:00.00>我<00:00.12>的<00:00.24>爱<00:00.36>守<00:00.48>护<00:00.60>你<00:00.72>不<00:00.84>放<00:00.96>开 <00:01.08>（<00:01.20>Cry<00:01.40>~<00:01.50>Cry<00:01.80>~）<00:02.00>\n",
        )
        .unwrap();
        store
            .save(&PlaybackSession {
                queue: QueueSnapshot {
                    items: (1..=12)
                        .map(|id| Track {
                            id,
                            title: format!("Remote probe {id}"),
                            artist: Some("Folia".into()),
                            path: audio.clone(),
                            duration: 2.0,
                            ..Default::default()
                        })
                        .collect(),
                    current: Some(0),
                    ..Default::default()
                },
                ..Default::default()
            })
            .unwrap();
        let drag_only = std::env::var_os("FOLIA_REMOTE_DRAG_ONLY").is_some();
        let drag_display = drag_only && std::env::var_os("FOLIA_REMOTE_DRAG_DISPLAY").is_some();
        let drag_paused = drag_only && std::env::var_os("FOLIA_REMOTE_DRAG_PAUSED").is_some();
        let mut appearance =
            folia_store::AppearanceSettings { theme: folia_store::ThemeMode::Light, ..Default::default() };
        if drag_display {
            appearance.frame_rate = folia_store::FrameRate::Display;
            appearance.visualizer = "monet".into();
            appearance.visualizer_background_mode = Some("monet".into());
        }
        let init = Init {
            storage: Default::default(),
            store: store.clone(),
            general: Default::default(),
            graphics: folia_store::GraphicsSettings {
                background_throttling: !drag_display,
                ..Default::default()
            },
            scene: Default::default(),
            system_reduced_motion: false,
            analysis_models: path.join("models"),
            appearance,
            theme: Default::default(),
            audio: Default::default(),
            playback: PlaybackSettings { volume: 0.0, repeat: Repeat::One, ..Default::default() },
            player: Default::default(),
            visualizer: Default::default(),
            developer: Default::default(),
            runtime_log: folia_store::RuntimeLog::new(path.join("runtime.log")),
            i18n: folia_i18n::I18n::new(folia_core::Language::ZhCn).unwrap(),
            system_locale: None,
            library_db: path.join("library.db"),
            cache_dir: path.join("cache"),
            data_dir: path.join("data"),
            keyring_service: format!("folia-private-remote-probe-{}", std::process::id()),
            open_files: vec![],
        };
        folia_ui::install_fonts();
        let reports = Arc::new(Mutex::new(Vec::new()));
        let collected = reports.clone();
        let shots = Arc::new(Mutex::new(Vec::new()));
        let images = shots.clone();
        let monitor_path = path.join("memory.log");
        let window_only = std::env::var_os("FOLIA_REMOTE_WINDOW_ONLY").is_some();
        let drag_main_visible = std::env::var_os("FOLIA_REMOTE_DRAG_MAIN_VISIBLE").is_some();
        let drag_target_main = std::env::var_os("FOLIA_REMOTE_DRAG_TARGET_MAIN").is_some();
        let drag_native_loop = std::env::var_os("FOLIA_REMOTE_DRAG_NATIVE_LOOP").is_some();
        iced::daemon(
            move || {
                let mut settings = backend::window_settings(iced::Size::new(1200.0, 800.0), folia_ui::MIN_WINDOW_SIZE);
                settings.exit_on_close_request = false;
                let (shell, initial) = Shell::boot(init.clone(), settings);
                let main = window::Id::unique();
                (
                    Probe {
                        shell: Box::new(shell),
                        tick: 0,
                        main,
                        main_raw: None,
                        window_only,
                        drag_only,
                        drag_main_visible,
                        drag_display,
                        drag_paused,
                        drag_target_main,
                        drag_native_loop,
                        drag: None,
                        remote: None,
                        closed_raw: None,
                        monitor: MemoryMonitor::new(monitor_path.clone()),
                        started: Instant::now(),
                        last_frame: None,
                        intervals: Vec::new(),
                        reports: collected.clone(),
                        shots: images.clone(),
                        card_y: 0.0,
                    },
                    initial.map(Message::App),
                )
            },
            Probe::update,
            view,
        )
        .title(|probe: &Probe, id| probe.shell.title_for(id))
        .theme(|probe: &Probe, _| probe.shell.theme())
        .style(|probe: &Probe, theme| iced::theme::Style {
            background_color: iced::Color::TRANSPARENT,
            ..probe.shell.window_style(theme)
        })
        .subscription(Probe::subscription)
        .run()
        .unwrap();
        assert_eq!(
            reports.lock().unwrap().len(),
            if drag_only {
                1
            } else if window_only {
                0
            } else {
                2
            }
        );
        let screenshots = shots.lock().unwrap();
        assert_eq!(screenshots.len(), if drag_only { 0 } else { 3 });
        if !drag_only {
            assert_eq!(screenshots[0].rgba[(100 * 602 + 300) * 4 + 3], 255);
            assert!(
                (180..230).contains(&screenshots[2].rgba[(100 * 602 + 300) * 4 + 3]),
                "transparent companion lost intermediate alpha"
            );
        }
        if let Some(directory) = std::env::args_os().nth(1) {
            let directory = std::path::PathBuf::from(directory);
            std::fs::create_dir_all(&directory).unwrap();
            std::fs::write(
                directory.join("metrics.json"),
                serde_json::to_vec_pretty(&*reports.lock().unwrap()).unwrap(),
            )
            .unwrap();
            for (index, shot) in screenshots.iter().enumerate() {
                image::save_buffer(
                    directory.join(format!("remote-{index}.png")),
                    &shot.rgba,
                    shot.size.width,
                    shot.size.height,
                    image::ColorType::Rgba8,
                )
                .unwrap();
            }
        }
        let remote = store.load::<folia_store::RemoteSettings>().unwrap();
        if drag_only {
            let expected: [i32; 2] =
                serde_json::from_value(reports.lock().unwrap()[0]["final_position"].clone()).unwrap();
            if !drag_target_main {
                assert_eq!(remote.position, Some(expected), "close lost the final moved position");
            }
        } else {
            assert_eq!(remote.appearance.background, folia_store::RemoteBackground::Transparent);
        }
        if !drag_only {
            assert_eq!(
                store.load::<PlaybackSettings>().unwrap().volume,
                0.0,
                "close lost the last remote volume change"
            );
        }
        // SAFETY: The event loop has ended. Windows releases any remaining helper-thread references at process exit.
        if unsafe { CloseDesktop(desktop) } == 0 {
            eprintln!("desktop cleanup deferred to process exit");
        }
        eprintln!("REMOTE_PROBE_OK");
    }
}
