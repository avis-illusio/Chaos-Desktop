//! Spike：验证「slint 的软件渲染能不能画进 SCTK 的 layer-shell surface」。
//!
//! 判定标准（对应任务 6.1）：
//! - Dock 尺寸（贴底、整宽、48px 高）静态 CPU 低
//! - 交互帧率 ≥ 30fps
//! - 无撕裂、点击命中准确
//!
//! 运行：`cargo run -p layer-spike -- --seconds 10`
//! 它直接连当前 Wayland 会话（KWin 提供了 zwlr_layer_shell_v1），不需要自己的合成器。

use std::num::NonZeroU32;
use std::rc::Rc;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use slint::platform::PointerEventButton;
use slint::platform::WindowEvent;
use slint::platform::software_renderer::{MinimalSoftwareWindow, RepaintBufferType};
use slint::{LogicalPosition, PhysicalSize};
use smithay_client_toolkit::compositor::{CompositorHandler, CompositorState, FrameCallbackData};
use smithay_client_toolkit::delegate_registry;
use smithay_client_toolkit::output::{OutputHandler, OutputState};
use smithay_client_toolkit::registry::{ProvidesRegistryState, RegistryState};
use smithay_client_toolkit::registry_handlers;
use smithay_client_toolkit::seat::pointer::{PointerEvent, PointerEventKind, PointerHandler};
use smithay_client_toolkit::seat::{Capability, SeatHandler, SeatState};
use smithay_client_toolkit::shell::WaylandSurface;
use smithay_client_toolkit::shell::wlr_layer::{
    Anchor, KeyboardInteractivity, Layer, LayerShell, LayerShellHandler, LayerSurface,
    LayerSurfaceConfigure,
};
use smithay_client_toolkit::shm::slot::SlotPool;
use smithay_client_toolkit::shm::{Shm, ShmHandler};
use wayland_client::globals::registry_queue_init;
use wayland_client::protocol::{wl_output, wl_pointer, wl_seat, wl_shm, wl_surface};
use wayland_client::{Connection, QueueHandle};

slint::slint! {
    #[edition = "1.19"]
    export component Dock inherits Window {
        in-out property <int> clicks: 0;

        Rectangle {
            background: #181825;
            border-radius: 10px;

            Rectangle {
                x: 10px;
                y: 10px;
                width: 28px;
                height: 28px;
                border-radius: 8px;
                background: #89b4fa;
            }

            Text {
                x: 50px;
                y: 15px;
                text: "slint x layer-shell";
                color: #cdd6f4;
                font-size: 14px;
            }

            Rectangle {
                x: 180px;
                y: 16px;
                width: 16px + root.clicks * 4px;
                height: 16px;
                border-radius: 8px;
                background: #f9e2af;
            }

            TouchArea {
                clicked => { root.clicks += 1; }
            }
        }
    }
}

static START: OnceLock<Instant> = OnceLock::new();

struct SlintPlatform {
    window: Rc<MinimalSoftwareWindow>,
}

impl slint::platform::Platform for SlintPlatform {
    fn create_window_adapter(
        &self,
    ) -> Result<Rc<dyn slint::platform::WindowAdapter>, slint::PlatformError> {
        Ok(self.window.clone())
    }

    fn duration_since_start(&self) -> Duration {
        START.get().map(|s| s.elapsed()).unwrap_or_default()
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let seconds = args
        .iter()
        .position(|a| a == "--seconds")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok())
        .unwrap_or(10);
    let png_path = args
        .iter()
        .position(|a| a == "--png")
        .and_then(|i| args.get(i + 1))
        .cloned();
    let animated = !args.iter().any(|a| a == "--static");

    START.set(Instant::now()).ok();

    let window = MinimalSoftwareWindow::new(RepaintBufferType::NewBuffer);
    slint::platform::set_platform(Box::new(SlintPlatform {
        window: window.clone(),
    }))
    .expect("set_platform");

    let ui = Dock::new().expect("ui");
    ui.show().expect("ui.show");

    let conn = Connection::connect_to_env().expect("连接 Wayland 失败");
    let (globals, mut event_queue) = registry_queue_init(&conn).expect("registry");
    let qh = event_queue.handle();

    let compositor = CompositorState::bind(&globals, &qh).expect("wl_compositor 不可用");
    let layer_shell =
        LayerShell::bind(&globals, &qh).expect("layer shell 不可用（需要 zwlr_layer_shell_v1）");
    let shm = Shm::bind(&globals, &qh).expect("wl_shm 不可用");

    let surface = compositor.create_surface(&qh);
    let layer =
        layer_shell.create_layer_surface(&qh, surface, Layer::Top, Some("chaos-dock-spike"), None);
    // 贴底、左右拉满。高度 48 由 configure 回报。
    layer.set_anchor(Anchor::BOTTOM | Anchor::LEFT | Anchor::RIGHT);
    layer.set_keyboard_interactivity(KeyboardInteractivity::None);
    layer.set_exclusive_zone(48);
    layer.set_size(0, 48);
    layer.commit();

    let pool = SlotPool::new(4096 * 64 * 4, &shm).expect("shm pool");

    let mut state = State {
        registry_state: RegistryState::new(&globals),
        output_state: OutputState::new(&globals, &qh),
        seat_state: SeatState::new(&globals, &qh),
        shm,
        layer,
        window,
        _ui: ui,
        pool,
        width: 1920,
        height: 48,
        first_configure: true,
        exit: false,
        frames: 0,
        started: Instant::now(),
        last_report: Instant::now(),
        pixels: Vec::new(),
        png_path,
        animated,
        png_written: false,
    };

    // 先把初始事件（globals + 首个 configure）走完，否则静态模式一帧都不会画。
    event_queue.roundtrip(&mut state).expect("roundtrip");

    let deadline = Instant::now() + Duration::from_secs(seconds);

    while !state.exit {
        if state.animated {
            // 动画模式：阻塞等事件，frame callback 驱动重绘。
            event_queue.blocking_dispatch(&mut state).expect("dispatch");
        } else {
            // 静态模式：没有 commit 就不会有 frame callback，用轮询 + 休眠测空转。
            event_queue.dispatch_pending(&mut state).expect("dispatch");
            let _ = conn.flush();
            std::thread::sleep(Duration::from_millis(16));
        }
        slint::platform::update_timers_and_animations();
        if Instant::now() > deadline {
            state.exit = true;
        }
    }

    let elapsed = state.started.elapsed().as_secs_f64();
    println!(
        "spike 结束：{} 帧 / {:.1}s ≈ {:.1} fps（surface {}x{}）",
        state.frames,
        elapsed,
        state.frames as f64 / elapsed.max(0.001),
        state.width,
        state.height
    );
}

struct State {
    registry_state: RegistryState,
    output_state: OutputState,
    seat_state: SeatState,
    shm: Shm,
    layer: LayerSurface,
    window: Rc<MinimalSoftwareWindow>,
    _ui: Dock,
    pool: SlotPool,
    width: u32,
    height: u32,
    first_configure: bool,
    exit: bool,
    frames: u64,
    started: Instant,
    last_report: Instant,
    pixels: Vec<slint::Rgb8Pixel>,
    png_path: Option<String>,
    animated: bool,
    png_written: bool,
}

impl State {
    fn draw(&mut self, qh: &QueueHandle<Self>) {
        let (width, height) = (self.width.max(1), self.height.max(1));

        // 先把下一帧回调排上，保证即使这帧不用重绘，事件链也不会断。
        self.layer
            .wl_surface()
            .frame(qh, FrameCallbackData(self.layer.wl_surface().clone()));

        self.window.set_size(PhysicalSize::new(width, height));
        if self.animated {
            self.window.request_redraw();
        }

        let mut drawn = false;
        self.pixels.resize(
            width as usize * height as usize,
            slint::Rgb8Pixel::new(0, 0, 0),
        );
        self.window.draw_if_needed(|renderer| {
            renderer.render(&mut self.pixels, width as usize);
            drawn = true;
        });
        if !drawn {
            return;
        }

        let stride = width as i32 * 4;
        let (buffer, canvas) = self
            .pool
            .create_buffer(
                width as i32,
                height as i32,
                stride,
                wl_shm::Format::Argb8888,
            )
            .expect("create buffer");

        for (px, chunk) in self.pixels.iter().zip(canvas.as_chunks_mut::<4>().0) {
            chunk[0] = px.b;
            chunk[1] = px.g;
            chunk[2] = px.r;
            chunk[3] = 0xff;
        }

        if !self.png_written
            && let Some(path) = self.png_path.clone()
        {
            self.png_written = true;
            match save_png(&path, width, height, &self.pixels) {
                Ok(()) => println!("已写出首帧：{path}"),
                Err(e) => eprintln!("写 PNG 失败：{e}"),
            }
        }

        self.layer
            .wl_surface()
            .damage_buffer(0, 0, width as i32, height as i32);
        buffer.attach_to(self.layer.wl_surface()).expect("attach");
        self.layer.commit();

        self.frames += 1;
        if self.frames.is_multiple_of(60) {
            let dt = self.last_report.elapsed().as_secs_f64();
            println!(
                "{:.1} fps · {}x{} · 单帧 {:.1}ms",
                self.frames as f64 / self.started.elapsed().as_secs_f64(),
                width,
                height,
                dt * 1000.0 / 60.0
            );
            self.last_report = Instant::now();
        }
    }
}

impl CompositorHandler for State {
    fn scale_factor_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: i32,
    ) {
    }

    fn transform_changed(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: wl_output::Transform,
    ) {
    }

    fn frame(&mut self, _: &Connection, qh: &QueueHandle<Self>, _: &wl_surface::WlSurface, _: u32) {
        self.draw(qh);
    }

    fn surface_enter(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }

    fn surface_leave(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_surface::WlSurface,
        _: &wl_output::WlOutput,
    ) {
    }
}

impl OutputHandler for State {
    fn output_state(&mut self) -> &mut OutputState {
        &mut self.output_state
    }
    fn new_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn update_output(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
    fn output_destroyed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_output::WlOutput) {}
}

impl LayerShellHandler for State {
    fn closed(&mut self, _: &Connection, _: &QueueHandle<Self>, _: &LayerSurface) {
        self.exit = true;
    }

    fn configure(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        _: &LayerSurface,
        configure: LayerSurfaceConfigure,
        _: u32,
    ) {
        let (w, h) = configure.new_size;
        if let Some(w) = NonZeroU32::new(w) {
            self.width = w.get();
        }
        if let Some(h) = NonZeroU32::new(h) {
            self.height = h.get();
        }
        if self.first_configure {
            self.first_configure = false;
            self.draw(qh);
        }
    }
}

impl SeatHandler for State {
    fn seat_state(&mut self) -> &mut SeatState {
        &mut self.seat_state
    }
    fn new_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
    fn new_capability(
        &mut self,
        _: &Connection,
        qh: &QueueHandle<Self>,
        seat: wl_seat::WlSeat,
        capability: Capability,
    ) {
        if capability == Capability::Pointer {
            let _ = self.seat_state.get_pointer(qh, &seat);
        }
    }
    fn remove_capability(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: wl_seat::WlSeat,
        _: Capability,
    ) {
    }
    fn remove_seat(&mut self, _: &Connection, _: &QueueHandle<Self>, _: wl_seat::WlSeat) {}
}

impl PointerHandler for State {
    fn pointer_frame(
        &mut self,
        _: &Connection,
        _: &QueueHandle<Self>,
        _: &wl_pointer::WlPointer,
        events: &[PointerEvent],
    ) {
        for event in events {
            let pos = LogicalPosition::new(event.position.0 as f32, event.position.1 as f32);
            match &event.kind {
                PointerEventKind::Enter { .. } | PointerEventKind::Motion { .. } => {
                    self.window
                        .dispatch_event(WindowEvent::PointerMoved { position: pos });
                }
                PointerEventKind::Press { .. } => {
                    self.window.dispatch_event(WindowEvent::PointerPressed {
                        position: pos,
                        button: PointerEventButton::Left,
                    });
                }
                PointerEventKind::Release { .. } => {
                    self.window.dispatch_event(WindowEvent::PointerReleased {
                        position: pos,
                        button: PointerEventButton::Left,
                    });
                }
                _ => {}
            }
        }
    }
}

impl ShmHandler for State {
    fn shm_state(&mut self) -> &mut Shm {
        &mut self.shm
    }
}

impl ProvidesRegistryState for State {
    fn registry(&mut self) -> &mut RegistryState {
        &mut self.registry_state
    }
    registry_handlers![OutputState, SeatState];
}

delegate_registry!(State);
smithay_client_toolkit::delegate_dispatch2!(State);

fn save_png(
    path: &str,
    width: u32,
    height: u32,
    pixels: &[slint::Rgb8Pixel],
) -> Result<(), Box<dyn std::error::Error>> {
    let file = std::fs::File::create(path)?;
    let mut encoder = png::Encoder::new(std::io::BufWriter::new(file), width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header()?;
    let mut rgb = Vec::with_capacity(pixels.len() * 3);
    for p in pixels {
        rgb.push(p.r);
        rgb.push(p.g);
        rgb.push(p.b);
    }
    writer.write_image_data(&rgb)?;

    // 同时写一份 PPM，方便无图像库时用脚本检查像素。
    let ppm = format!("{path}.ppm");
    let mut out = Vec::with_capacity(rgb.len() + 32);
    out.extend_from_slice(format!("P6\n{width} {height}\n255\n").as_bytes());
    out.extend_from_slice(&rgb);
    std::fs::write(ppm, out)?;
    Ok(())
}
