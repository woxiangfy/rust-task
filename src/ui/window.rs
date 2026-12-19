//! Win32 窗口：注册窗口类、跑消息循环、把鼠标/键盘事件翻译成面板操作。
//!
//! 所有会阻塞的操作（启停服务最多等 8 秒）都丢到工作线程，完成后 `PostMessage`
//! 回来重绘——否则点「重启服务」后窗口会假死，用户以为程序崩了。
//!
//! 面板是**纯管理者**：它只通过 SCM 下发指令、只读查询状态，自身不承载调度器。
//! 因此关窗口（`WM_CLOSE` → `WM_DESTROY` → 消息循环退出 → 进程结束）与服务
//! 完全解耦——正在跑的任务属于服务进程，面板退出不影响它。
//!
//! 这条路径不创建 tokio 运行时（见 `app::run_from_cli`），窗口本身只是一条
//! `GetMessage` 循环 + 一个 600×388 的 GDI 后台位图。

use anyhow::{Context, Result};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, WPARAM};
use windows_sys::Win32::Graphics::Gdi::{InvalidateRect, UpdateWindow};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::{
    ReleaseCapture, TrackMouseEvent, TME_LEAVE, TRACKMOUSEEVENT, VK_ESCAPE, VK_F5,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DestroyWindow, DispatchMessageW, GetMessageW,
    GetSystemMetrics, KillTimer, LoadCursorW, LoadImageW, MessageBoxW, PostMessageW,
    PostQuitMessage, RegisterClassW, SendMessageW, SetCursor, SetForegroundWindow,
    SetProcessDPIAware, SetTimer, ShowWindow, TranslateMessage, CS_HREDRAW, CS_VREDRAW, HTCAPTION,
    IDC_ARROW, IDC_HAND, IMAGE_ICON, LR_SHARED, MB_ICONERROR, MB_OK, MSG, SM_CXSCREEN, SM_CYSCREEN,
    SW_SHOW, WM_ACTIVATE, WM_APP, WM_CLOSE, WM_CREATE, WM_DESTROY, WM_ERASEBKGND, WM_KEYDOWN,
    WM_LBUTTONDOWN, WM_LBUTTONUP, WM_MOUSEMOVE, WM_NCLBUTTONDOWN, WM_PAINT, WM_SETCURSOR, WM_TIMER,
    WNDCLASSW, WS_POPUP,
};

use super::actions::{self, Action, Status};
use super::model::{self, Message};
use super::paint;
use super::scm;
use super::style::{Layout, DARK};

/// 工作线程完成后通知 UI 线程
const WM_OPERATION_DONE: u32 = WM_APP + 1;

/// 状态还在过渡态时用的定时器 id（`SetTimer` 只用得到这一个槽位）
const TIMER_SETTLE: usize = 1;
const SETTLE_TIMER_MS: u32 = 400;
/// 定时器最多追 15 秒（400ms × 38）：再久就不是「每次重绘前读一次」能救的了
const SETTLE_TIMER_GIVE_UP: u32 = 38;

/// `WM_MOUSELEAVE` 定义在 windows-sys 的 `Win32_UI_Controls`（0x02A3）。
/// 为了一个常量多开一个 feature 不划算，这里按原值声明并注明来源。
const WM_MOUSELEAVE: u32 = 0x02A3;

const WINDOW_TITLE: &str = "rust-task · 服务管理";

/// 工作线程的返回值。用全局 `Mutex` 而不是 `PostMessage` 的 `lparam` 传指针：
/// 指针跨线程传递需要额外保证内存归属，而这里每屏只会有一个操作在跑。
static OUTCOME: Mutex<Option<Outcome>> = Mutex::new(None);

/// 过渡态定时器已经跑了几次（到上限就放弃，不让它无限轮询）
static SETTLE_TICKS: AtomicU32 = AtomicU32::new(0);

struct Outcome {
    action: Action,
    result: std::result::Result<(), String>,
}

pub fn run() -> Result<()> {
    unsafe { SetProcessDPIAware() };

    let instance = unsafe { GetModuleHandleW(std::ptr::null()) };
    let class_name = crate::wchar::to_wide("RustTaskPanelWindow");

    // 缩放比例要在建窗口前算好：客户区尺寸乘完才是真实像素
    let scale = paint::dpi_scale(std::ptr::null_mut());
    let layout = Layout::new(scale);
    let (client_w, client_h) = layout.client_size();

    let mut window_class: WNDCLASSW = unsafe { std::mem::zeroed() };
    window_class.style = CS_HREDRAW | CS_VREDRAW;
    window_class.lpfnWndProc = Some(wnd_proc);
    window_class.hInstance = instance;
    window_class.hCursor = unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) };
    // 资源 ID 1（组图标）以 MAKEINTRESOURCE 形式传入：低位是 ID 的伪指针
    #[allow(clippy::manual_dangling_ptr)]
    let icon_id = 1usize as *const u16;
    window_class.hIcon = unsafe { LoadImageW(instance, icon_id, IMAGE_ICON, 0, 0, LR_SHARED) as _ };
    window_class.lpszClassName = class_name.as_ptr();

    if unsafe { RegisterClassW(&window_class) } == 0 {
        let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        // 类已存在（同一进程重复调用）不算错误
        const ERROR_CLASS_ALREADY_EXISTS: u32 = 1410;
        if code != ERROR_CLASS_ALREADY_EXISTS {
            anyhow::bail!("注册窗口类失败（错误码 {code}）");
        }
    }

    // 无边框面板：不要系统标题栏，也就没有最小化/最大化按钮和可拉伸的边框。
    // `WS_POPUP` 下客户区即整窗，不需要 `AdjustWindowRectEx` 再补边框。
    let style = WS_POPUP;
    let frame_w = client_w;
    let frame_h = client_h;

    // 屏幕居中；多显示器下 GetSystemMetrics 只给主屏尺寸，够用了
    let screen_w = unsafe { GetSystemMetrics(SM_CXSCREEN) };
    let screen_h = unsafe { GetSystemMetrics(SM_CYSCREEN) };
    let x = ((screen_w - frame_w) / 2).max(0);
    let y = ((screen_h - frame_h) / 2).max(0);

    let title = crate::wchar::to_wide(WINDOW_TITLE);
    let hwnd = unsafe {
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            title.as_ptr(),
            style,
            x,
            y,
            frame_w,
            frame_h,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            instance,
            std::ptr::null_mut(),
        )
    };
    if hwnd.is_null() {
        let code = unsafe { windows_sys::Win32::Foundation::GetLastError() };
        anyhow::bail!("创建窗口失败（错误码 {code}）");
    }

    unsafe {
        ShowWindow(hwnd, SW_SHOW);
        // 无边框窗口不会自动抢焦点，双击后可能被压在别的窗口后面，看着像「没反应」
        SetForegroundWindow(hwnd);
        UpdateWindow(hwnd);
    }
    message_loop();
    Ok(())
}

fn message_loop() {
    let mut message: MSG = unsafe { std::mem::zeroed() };
    loop {
        let result = unsafe { GetMessageW(&mut message, std::ptr::null_mut(), 0, 0) };
        if result <= 0 {
            // 0 = WM_QUIT，-1 = 出错：两种情况都该退出
            break;
        }
        unsafe {
            TranslateMessage(&message);
            DispatchMessageW(&message);
        }
    }
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    message: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match message {
        WM_CREATE => {
            paint::apply_window_decorations(hwnd, &DARK);
            // DPI 比例只在这里问一次系统，之后命中测试与绘制都读缓存
            let scale = paint::dpi_scale(hwnd);
            model::with(|app| {
                app.scale = scale;
                app.elevated = scm::is_elevated();
                app.refresh();
            });
            // 打开面板时服务可能正停在「启动中/停止中」，让定时器自己追平
            arm_settle_timer(hwnd);
            0
        }
        WM_PAINT => {
            paint::paint(hwnd);
            0
        }
        // 切回面板时重读一次：用户可能刚在 services.msc 或命令行里动过服务，
        // 不刷新就会拿一个几小时前的状态误导他
        WM_ACTIVATE => {
            if model::with(|app| app.busy.is_none()) {
                model::with(|app| app.refresh());
                arm_settle_timer(hwnd);
                repaint(hwnd);
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_SETTLE {
                on_settle_timer(hwnd);
            }
            0
        }
        // 双缓冲已经盖满整块客户区，不需要系统再擦一次背景（否则会闪）
        WM_ERASEBKGND => 1,
        WM_MOUSEMOVE => {
            on_mouse_move(hwnd, lparam);
            0
        }
        WM_MOUSELEAVE => {
            model::with(|app| {
                app.hover = None;
                app.tracking = false;
            });
            repaint(hwnd);
            0
        }
        WM_LBUTTONDOWN => {
            let (x, y) = split(lparam);
            let hit = model::with(|app| app.layout()).hit(x, y);
            match hit {
                Some(action) => model::with(|app| app.pressed = Some(action)),
                // 空白处按下就是拖窗口：没有系统标题栏，只能自己把这一下转成
                // 非客户区拖动（`HTCAPTION`），系统会接管移动与吸附，
                // 比手算 `SetWindowPos` 稳，也不会在 DPI 切换时抖一下。
                None => {
                    model::with(|app| {
                        app.pressed = None;
                        app.hover = None;
                    });
                    unsafe {
                        ReleaseCapture();
                        SendMessageW(hwnd, WM_NCLBUTTONDOWN, HTCAPTION as WPARAM, 0);
                    }
                }
            }
            0
        }
        WM_LBUTTONUP => {
            let (x, y) = split(lparam);
            let hit = model::with(|app| app.layout()).hit(x, y);
            // 必须「按下和抬起在同一个按钮上」才算点击，防止误触
            let pressed = model::with(|app| app.pressed.take());
            if let (Some(pressed), Some(hit)) = (pressed, hit) {
                if pressed == hit {
                    activate(hwnd, hit);
                }
            }
            0
        }
        WM_SETCURSOR => {
            let clickable = model::with(|app| app.hover.is_some());
            let cursor = if clickable {
                unsafe { LoadCursorW(std::ptr::null_mut(), IDC_HAND) }
            } else {
                unsafe { LoadCursorW(std::ptr::null_mut(), IDC_ARROW) }
            };
            unsafe { SetCursor(cursor) };
            1
        }
        WM_KEYDOWN => {
            match wparam as u16 {
                VK_ESCAPE => {
                    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                }
                VK_F5 => activate(hwnd, Action::Refresh),
                _ => {}
            }
            0
        }
        WM_OPERATION_DONE => {
            finish_operation(hwnd);
            repaint(hwnd);
            0
        }
        WM_CLOSE => {
            unsafe { DestroyWindow(hwnd) };
            0
        }
        WM_DESTROY => {
            // 面板进程到此为止：先把手里的 GDI 资源还回去，再让消息循环退出。
            // 这里**只**关窗口——服务是 SCM 里的独立进程，关面板既不会发停止控制，
            // 也不会释放任何与服务相关的句柄（面板从头到尾没持有过）。
            paint::release_surface();
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => unsafe { DefWindowProcW(hwnd, message, wparam, lparam) },
    }
}

fn on_mouse_move(hwnd: HWND, lparam: LPARAM) {
    let (x, y) = split(lparam);
    // 命中测试读缓存的 DPI 与布局：鼠标每次移动都建一次 Layout / 问一次系统 DPI
    // 是没有必要的（`Layout::new` 本身很便宜，昂贵的是 `GetDeviceCaps`）
    let hit = model::with(|app| app.layout()).hit(x, y);

    let (changed, request_tracking) = model::with(|app| {
        let changed = app.hover != hit;
        app.hover = hit;
        // 只请求一次 WM_MOUSELEAVE，鼠标移出后会自动失效
        let request = !app.tracking;
        app.tracking = true;
        (changed, request)
    });

    if request_tracking {
        let mut track = TRACKMOUSEEVENT {
            cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
            dwFlags: TME_LEAVE,
            hwndTrack: hwnd,
            dwHoverTime: 0,
        };
        unsafe { TrackMouseEvent(&mut track) };
    }
    if changed {
        repaint(hwnd);
    }
}

/// 用户点了一个按钮：先判定能不能做，再做。
fn activate(hwnd: HWND, action: Action) {
    let chosen = model::with(|app| {
        app.hover = Some(action);
        app.activate(action)
    });

    let Some(action) = chosen else {
        repaint(hwnd);
        return;
    };

    match action {
        Action::Refresh => {
            model::with(|app| {
                app.refresh();
                // 读取失败时提示行已经在 `refresh` 里写明原因，不能再报一句「已刷新」
                if matches!(&app.status, Status::Ready(_)) {
                    app.message = Message::Ok("已刷新".to_string());
                }
            });
            repaint(hwnd);
        }
        Action::Elevate => {
            match scm::relaunch_as_admin() {
                // 提权后的实例接管；当前这个没有管理员权限，直接收尾
                Ok(()) => {
                    unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
                }
                Err(error) => {
                    model::with(|app| app.message = Message::Error(format!("{error}")));
                    repaint(hwnd);
                }
            };
        }
        Action::Close => {
            unsafe { PostMessageW(hwnd, WM_CLOSE, 0, 0) };
        }
        _ => start_operation(hwnd, action),
    }
}

/// 把耗时的服务操作丢到工作线程，窗口保持可响应。
fn start_operation(hwnd: HWND, action: Action) {
    let label = action.label();
    let already_running = model::with(|app| {
        let busy = app.busy.is_some();
        if !busy {
            app.busy = Some(label);
            app.message = Message::Hint;
        }
        busy
    });
    if already_running {
        return;
    }
    repaint(hwnd);

    let hwnd_value = hwnd as isize;
    std::thread::spawn(move || {
        // 面板是唯一能看到服务状态的地方：工作线程要是 panic，`OUTCOME` 永远不会被
        // 填上，整排按钮就会一直停在「正在执行」，用户只能杀掉进程。把 panic 收敛
        // 成一条错误提示，至少「刷新」和「关闭」还能用。
        let result = std::panic::catch_unwind(|| actions::perform(action))
            .unwrap_or_else(|_| Err(anyhow::anyhow!("操作线程异常退出")));
        let result = result.map_err(|error| format!("{error:#}"));
        *OUTCOME.lock().unwrap_or_else(|poison| poison.into_inner()) =
            Some(Outcome { action, result });
        unsafe { PostMessageW(hwnd_value as HWND, WM_OPERATION_DONE, 0, 0) };
    });
}

/// 工作线程回来了：更新提示行、重读状态。
fn finish_operation(hwnd: HWND) {
    let outcome = OUTCOME
        .lock()
        .unwrap_or_else(|poison| poison.into_inner())
        .take();
    let Some(outcome) = outcome else {
        return;
    };

    model::with(|app| {
        app.busy = None;
        app.refresh();
        // 接口返回成功只代表 SCM 受理了请求。服务起不来（配置错、端口被占）时
        // 状态会自己弹回 Stopped，这时说一句「启动服务完成」就是在骗人。
        app.message = match (&outcome.result, &app.status) {
            (Err(error), _) => Message::Error(format!("{}失败：{error}", outcome.action.label())),
            // 操作没报错但状态读不回来：把读取失败的原因留下，别报「完成」
            (Ok(()), Status::Failed(error)) => Message::Error(error.guidance()),
            (Ok(()), _) if !arrived(outcome.action, app) => Message::Warn(format!(
                "{}已下发，但服务还没进入预期状态；稍后点「刷新」或查看日志",
                outcome.action.label()
            )),
            (Ok(()), _) => Message::Ok(format!("{}完成", outcome.action.label())),
        };
    });
    // 万一只等到 StopPending（服务本身收敛得慢），让定时器接着追，不用用户按 F5
    arm_settle_timer(hwnd);

    // 失败原因通常带一长串 SCM 错误码，底部一行放不下，用对话框给全
    if let Err(error) = &outcome.result {
        show_error(&format!("{}失败\n\n{error}", outcome.action.label()));
    }
}

/// 这次操作是否真的把服务带到了它想要的状态。
///
/// 状态读失败时按「说不清」处理——宁可提示用户刷新，也不要报一句没根据的「完成」。
fn arrived(action: Action, app: &model::App) -> bool {
    app.status
        .snapshot()
        .is_some_and(|snapshot| actions::settled(action, snapshot))
}

/// 服务还处于过渡态时开一个定时器自动追平。
///
/// SCM 的状态切换是异步的：重启一个服务可能几百毫秒才稳定。面板不轮询的话，
/// 这段时间里界面会一直停在「停止中/启动中」，看起来就是「点了没反应」。
fn arm_settle_timer(hwnd: HWND) {
    let pending = model::with(|app| {
        app.status
            .snapshot()
            .is_some_and(|snapshot| snapshot.state.is_pending())
    });
    if !pending {
        return;
    }
    SETTLE_TICKS.store(0, Ordering::Relaxed);
    unsafe {
        SetTimer(hwnd, TIMER_SETTLE, SETTLE_TIMER_MS, None);
    }
}

/// 定时器到点：重读状态并重绘，直到进入稳定态（或追满 15 秒放弃）。
fn on_settle_timer(hwnd: HWND) {
    let pending = model::with(|app| {
        app.refresh();
        app.status
            .snapshot()
            .is_some_and(|snapshot| snapshot.state.is_pending())
    });
    repaint(hwnd);

    let ticks = SETTLE_TICKS.fetch_add(1, Ordering::Relaxed) + 1;
    if !pending || ticks >= SETTLE_TIMER_GIVE_UP {
        unsafe {
            KillTimer(hwnd, TIMER_SETTLE);
        }
        SETTLE_TICKS.store(0, Ordering::Relaxed);
    }
}

fn show_error(detail: &str) {
    let text = crate::wchar::to_wide(detail);
    let title = crate::wchar::to_wide("rust-task");
    unsafe {
        MessageBoxW(
            std::ptr::null_mut(),
            text.as_ptr(),
            title.as_ptr(),
            MB_OK | MB_ICONERROR,
        );
    }
}

fn repaint(hwnd: HWND) {
    unsafe { InvalidateRect(hwnd, std::ptr::null(), 0) };
}

/// 从 `lparam` 里取出鼠标坐标（低 16 位 x、高 16 位 y，有符号）
fn split(lparam: LPARAM) -> (i32, i32) {
    let x = (lparam & 0xFFFF) as u16 as i16 as i32;
    let y = ((lparam >> 16) & 0xFFFF) as u16 as i16 as i32;
    (x, y)
}

/// 面板入口：把致命错误用对话框显示出来——双击启动时没有控制台，
/// 只往 stderr 写等于让用户面对一个「什么都没发生」的桌面。
pub fn run_with_dialog() -> Result<()> {
    run().context("面板启动失败").map_err(|error| {
        show_error(&format!("{error:#}"));
        error
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_split_recovers_negative_coordinates() {
        // WM_MOUSEMOVE 在窗口左上方时坐标是负数，必须按有符号解析
        let packed = ((-5i32 as u32 & 0xFFFF) | ((-9i32 as u32 & 0xFFFF) << 16)) as isize;
        assert_eq!(split(packed), (-5, -9));

        let positive = ((320u32) | (240u32 << 16)) as isize;
        assert_eq!(split(positive), (320, 240));
    }
}
