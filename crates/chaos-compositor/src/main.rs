//! Chaos Desktop 合成器。
//!
//! 阶段 1.1a：只做「State 骨架 + winit 后端」——在宿主桌面里开一个窗口，
//! 每帧清成背景色，关闭窗口时干净退出。不接协议、不映射客户端。

use std::time::Duration;

use smithay::backend::input::{InputEvent, KeyState, KeyboardKeyEvent};
use smithay::backend::renderer::Color32F;
use smithay::backend::renderer::gles::GlesRenderer;
use smithay::backend::renderer::{Frame as _, Renderer};
use smithay::backend::winit::{self, WinitEvent};
use smithay::utils::{Physical, Rectangle, Transform};
use tracing::info;

/// 背景色：和设计稿的深色底一致。
const CLEAR: Color32F = Color32F::new(0.094, 0.094, 0.145, 1.0);

struct State {
    backend: winit::WinitGraphicsBackend<GlesRenderer>,
    running: bool,
    frames: u64,
    /// Super 是否按住。Mod+Esc 是唯一允许绕过 cdc/IPC 的硬退出。
    mod_held: bool,
}

fn is_modifier(code: u32) -> bool {
    // evdev 125 = KEY_LEFTMETA，126 = KEY_RIGHTMETA；xkb keycode = evdev + 8
    matches!(code, 133 | 134)
}

fn is_hard_exit(code: u32, mod_held: bool) -> bool {
    // evdev 1 = KEY_ESC → xkb keycode 9
    mod_held && code == 9
}

fn main() -> Result<(), Box<dyn std::error::Error>> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "chaos_compositor=info,smithay=warn".into()),
        )
        .init();

    let args: Vec<String> = std::env::args().collect();
    let max_frames = args
        .iter()
        .position(|a| a == "--frames")
        .and_then(|i| args.get(i + 1))
        .and_then(|s| s.parse::<u64>().ok());

    let (backend, winit_loop) = winit::init::<GlesRenderer>()?;
    let size = backend.window_size();
    info!(width = size.w, height = size.h, "winit 后端就绪");

    let mut event_loop: calloop::EventLoop<State> = calloop::EventLoop::try_new()?;
    let handle = event_loop.handle();

    let mut state = State {
        backend,
        running: true,
        frames: 0,
        mod_held: false,
    };

    handle.insert_source(winit_loop, |event, _, state| match event {
        WinitEvent::CloseRequested => {
            info!("收到关闭请求，准备退出");
            state.running = false;
        }
        WinitEvent::Resized { size, scale_factor } => {
            info!(
                width = size.w,
                height = size.h,
                scale_factor,
                "窗口尺寸变化"
            );
        }
        WinitEvent::Input(InputEvent::Keyboard { event }) => {
            let code = event.key_code().raw();
            tracing::debug!(code, state = ?event.state(), "按键");
            if is_modifier(code) {
                state.mod_held = event.state() == KeyState::Pressed;
            } else if is_hard_exit(code, state.mod_held) && event.state() == KeyState::Pressed {
                // 硬退出：在输入层直接判键，不经过命令系统，合成器卡住时也能用。
                info!("Mod+Esc 硬退出");
                state.running = false;
            }
        }
        WinitEvent::Input(_) | WinitEvent::Focus(_) | WinitEvent::Redraw => {}
    })?;

    while state.running {
        event_loop.dispatch(Duration::from_millis(16), &mut state)?;
        render(&mut state)?;
        if max_frames.is_some_and(|n| state.frames >= n) {
            info!(frames = state.frames, "--frames 到达上限，退出");
            state.running = false;
        }
    }

    info!(frames = state.frames, "退出");
    Ok(())
}

fn render(state: &mut State) -> Result<(), Box<dyn std::error::Error>> {
    let size = state.backend.window_size();
    let damage = [Rectangle::<i32, Physical>::from_size(size)];

    {
        let (renderer, mut framebuffer) = state.backend.bind()?;
        let mut frame = renderer.render(&mut framebuffer, size, Transform::Normal)?;
        frame.clear(CLEAR, &damage)?;
    }
    state.backend.submit(Some(&damage))?;

    state.frames += 1;
    if state.frames == 1 {
        info!(width = size.w, height = size.h, "已提交首帧");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hard_exit_needs_mod() {
        assert!(is_hard_exit(9, true));
        assert!(!is_hard_exit(9, false));
        assert!(!is_hard_exit(10, true));
    }

    #[test]
    fn modifiers_are_recognised() {
        assert!(is_modifier(133));
        assert!(is_modifier(134));
        assert!(!is_modifier(9));
    }
}
