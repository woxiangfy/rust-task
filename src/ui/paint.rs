//! 面板的 GDI 自绘。
//!
//! 整体走双缓冲：先画到内存 DC，最后一次性 `BitBlt` 到窗口 DC。这样重绘时不会
//! 出现「先白底再画卡片」的闪烁。
//!
//! 坐标系约定：除 [`Layout`] 里的逻辑像素外，这里所有矩形在传入 GDI 前都已
//! 乘以 DPI 比例，避免 125%/150% 缩放下文字与边框错位。
//!
//! 双缓冲位图、6 个字体句柄与应用图标缓存在 [`Surface`] 里，按「客户区尺寸 + DPI」
//! 复用：鼠标在按钮之间滑动时每次悬停变化都会整屏重绘，若每帧新建（600×388×4
//! ≈ 930 KiB 位图 + 6 个字体）churn 相当可观。面板尺寸固定、进程又是 system-DPI-aware
//! 的（跨屏不会改 DPI），所以这份缓存在整个窗口生命周期内基本只建一次，
//! `WM_DESTROY` 时由 [`release_surface`] 释放。

use std::sync::Mutex;

use windows_sys::Win32::Foundation::{HWND, RECT};
use windows_sys::Win32::Graphics::Dwm::{DwmSetWindowAttribute, DWMWA_USE_IMMERSIVE_DARK_MODE};
use windows_sys::Win32::Graphics::Gdi::{
    BeginPaint, BitBlt, CreateCompatibleBitmap, CreateCompatibleDC, CreateFontW, CreatePen,
    CreateSolidBrush, DeleteDC, DeleteObject, DrawTextW, Ellipse, EndPaint, FillRect,
    GetStockObject, RoundRect, SelectObject, SetBkMode, SetTextColor, CLEARTYPE_QUALITY,
    CLIP_DEFAULT_PRECIS, DEFAULT_CHARSET, DEFAULT_PITCH, DT_CENTER, DT_END_ELLIPSIS, DT_NOPREFIX,
    DT_RIGHT, DT_SINGLELINE, DT_VCENTER, FF_DONTCARE, FW_NORMAL, FW_SEMIBOLD, HBITMAP, HBRUSH, HDC,
    HFONT, HGDIOBJ, NULL_BRUSH, NULL_PEN, OUT_DEFAULT_PRECIS, PAINTSTRUCT, PS_SOLID, SRCCOPY,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    DrawIconEx, LoadImageW, DI_NORMAL, IMAGE_ICON, LR_SHARED,
};

use super::actions::{Action, Status};
use super::model::{self, App};
use super::scm::ServiceState;
use super::style::{Layout, Rect, Rgb, Theme, CLIENT_H, CLIENT_W, DARK};

/// GDI 的 `SetBkMode(TRANSPARENT)`：文字背景不填充，否则每个字后面会有个底色块
const TRANSPARENT: i32 = 1;
/// 主字体。Win7 之后的系统都自带，缺失时 GDI 会自行字体替换
const FACE: &str = "Microsoft YaHei UI";
/// 版本号是个编译期常量，别在每帧重绘里 `format!` 一次
const VERSION_LABEL: &str = concat!("v", env!("CARGO_PKG_VERSION"));

/// 一屏绘制要复用的 GDI 资源。
///
/// `memory` / `bitmap` 在 GDI 资源创建失败时会退化为空句柄，此时绘制直接落到
/// 窗口 DC（最多闪一下，不会白屏），不影响功能。
struct Surface {
    memory: HDC,
    bitmap: HBITMAP,
    /// `memory` 原本选中的位图，释放前必须换回去，否则位图删不掉
    previous: HGDIOBJ,
    width: i32,
    height: i32,
    scale: i32,
    fonts: Fonts,
    icon: Option<*mut std::ffi::c_void>,
}

/// 面板只有一块窗口，缓存放全局即可（`Mutex` 只是为了让借用检查器满意，
/// 单线程下永远不争用）。
static SURFACE: Mutex<Option<Surface>> = Mutex::new(None);

// SAFETY: `Surface` 只持有 GDI 句柄（裸指针）与字体集合，窗口过程是单线程的，
// 这些句柄不会被跨线程使用；把它们放进 `static Mutex` 需要 `Send` 只是类型系统的
// 要求，不表示真的会跨线程传递。
unsafe impl Send for Surface {}

/// 一屏的绘制入口：`WM_PAINT` 里调用。
pub fn paint(hwnd: HWND) {
    let mut ps: PAINTSTRUCT = unsafe { std::mem::zeroed() };
    let screen = unsafe { BeginPaint(hwnd, &mut ps) };
    if screen.is_null() {
        return;
    }

    // DPI 比例读面板缓存（`App::scale`），不再每帧 `GetDC` + `GetDeviceCaps` 问一次
    let layout = model::with(|app| app.layout());
    let (width, height) = layout.client_size();

    with_surface(screen, width, height, layout.scale, |surface| {
        model::with(|app| surface.present(screen, app, &layout));
    });

    unsafe { EndPaint(hwnd, &ps) };
}

/// 释放缓存的 GDI 资源（`WM_DESTROY` 调用）。
///
/// 进程随后就会退出，系统本会回收；显式释放是为了让 GDI 对象数在窗口消失时立刻
/// 回落，也避免将来窗口可重复打开时变成隐性泄漏。
pub fn release_surface() {
    *SURFACE.lock().unwrap_or_else(|poison| poison.into_inner()) = None;
}

/// 缓存与当前窗口是否不匹配。抽成纯函数：GDI 资源在无桌面的测试环境不一定能建，
/// 但「什么时候该重建」的判断可以单测。
fn needs_rebuild(current: Option<(i32, i32, i32)>, width: i32, height: i32, scale: i32) -> bool {
    match current {
        Some((cached_w, cached_h, cached_scale)) => {
            cached_w != width || cached_h != height || cached_scale != scale
        }
        None => true,
    }
}

fn with_surface<R>(
    screen: HDC,
    width: i32,
    height: i32,
    scale: i32,
    paint_with: impl FnOnce(&Surface) -> R,
) -> R {
    let mut slot = SURFACE.lock().unwrap_or_else(|poison| poison.into_inner());
    let current = slot
        .as_ref()
        .map(|surface| (surface.width, surface.height, surface.scale));

    if needs_rebuild(current, width, height, scale) {
        // 先丢弃旧的再建新的：两块 930 KiB 的背景位图没有理由同时在场
        *slot = None;
        *slot = Some(Surface::new(screen, width, height, scale));
    }

    paint_with(slot.as_ref().expect("Surface 刚创建，必然存在"))
}

impl Surface {
    fn new(screen: HDC, width: i32, height: i32, scale: i32) -> Self {
        let memory = unsafe { CreateCompatibleDC(screen) };
        let bitmap = if memory.is_null() {
            std::ptr::null_mut()
        } else {
            unsafe { CreateCompatibleBitmap(screen, width, height) }
        };

        if memory.is_null() || bitmap.is_null() {
            // 建不出双缓冲就直画窗口 DC：宁可闪一下，也不要拿着空句柄画出一片白
            unsafe {
                if !bitmap.is_null() {
                    DeleteObject(bitmap);
                }
                if !memory.is_null() {
                    DeleteDC(memory);
                }
            }
            return Self {
                memory: std::ptr::null_mut(),
                bitmap: std::ptr::null_mut(),
                previous: std::ptr::null_mut(),
                width,
                height,
                scale,
                fonts: Fonts::new(scale),
                icon: None,
            };
        }

        Self {
            memory,
            bitmap,
            previous: unsafe { SelectObject(memory, bitmap) },
            width,
            height,
            scale,
            fonts: Fonts::new(scale),
            icon: load_app_icon(icon_size(scale)),
        }
    }

    /// 这一帧往哪个 DC 画：正常是内存 DC，退化时是窗口 DC
    fn target(&self, screen: HDC) -> HDC {
        if self.memory.is_null() {
            screen
        } else {
            self.memory
        }
    }

    /// 画完一整屏并一次性拷到窗口
    fn present(&self, screen: HDC, app: &App, layout: &Layout) {
        draw(self.target(screen), app, layout, &self.fonts, self.icon);
        if !self.memory.is_null() {
            unsafe {
                BitBlt(
                    screen,
                    0,
                    0,
                    self.width,
                    self.height,
                    self.memory,
                    0,
                    0,
                    SRCCOPY,
                );
            }
        }
    }
}

impl Drop for Surface {
    fn drop(&mut self) {
        if self.memory.is_null() {
            return;
        }
        unsafe {
            SelectObject(self.memory, self.previous);
            DeleteObject(self.bitmap);
            DeleteDC(self.memory);
        }
    }
}

/// 无边框窗口的 DWM 装饰：Win11 圆角 + 深色边框/阴影。
///
/// 窗口自己去掉了系统标题栏，如果只剩一块直角矩形，贴到浅色桌面上会显得很硬；
/// 圆角属性（Win11 22000+）在不支持的旧系统上调用失败，忽略即可。
pub fn apply_window_decorations(hwnd: HWND, theme: &Theme) {
    // `DWMWA_WINDOW_CORNER_PREFERENCE` / `DWMWCP_ROUND`：windows-sys 各版本里
    // 常量名不完全一致，这里按 Win11 SDK 原值声明，省掉一次 feature 开关。
    const DWMWA_WINDOW_CORNER_PREFERENCE: u32 = 33;
    const DWMWCP_ROUND: i32 = 2;

    let dark: i32 = i32::from(theme.dark_titlebar);
    let round = DWMWCP_ROUND;
    unsafe {
        // 没有标题栏时这个属性能影响系统绘制的边框与阴影颜色
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_USE_IMMERSIVE_DARK_MODE as u32,
            &dark as *const i32 as *const std::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
        DwmSetWindowAttribute(
            hwnd,
            DWMWA_WINDOW_CORNER_PREFERENCE,
            &round as *const i32 as *const std::ffi::c_void,
            std::mem::size_of::<i32>() as u32,
        );
    }
}

/// 系统 DPI 换算成百分比（96 DPI = 100%）。整数除法正好落在 125/150/175/200。
pub fn dpi_scale(hwnd: HWND) -> i32 {
    use windows_sys::Win32::Graphics::Gdi::{GetDC, GetDeviceCaps, ReleaseDC, LOGPIXELSY};

    let dc = unsafe { GetDC(hwnd) };
    if dc.is_null() {
        return 100;
    }
    let dpi = unsafe { GetDeviceCaps(dc, LOGPIXELSY as i32) };
    unsafe { ReleaseDC(hwnd, dc) };
    (dpi * 100 / 96).clamp(100, 400)
}

/// 绘制整套界面。`app` 是这一刻的状态快照，不改它。
fn draw(dc: HDC, app: &App, layout: &Layout, fonts: &Fonts, icon: Option<*mut std::ffi::c_void>) {
    let theme = &DARK;
    let s = layout.scale;

    // 背景
    fill(dc, Rect::new(0, 0, CLIENT_W, CLIENT_H).scaled(s), theme.bg);

    header(dc, app, layout, theme, fonts, icon);
    state_card(dc, app, layout, theme, fonts);
    detail_card(dc, app, layout, theme, fonts);
    button_row(dc, app, layout, theme, fonts);
    footer(dc, app, layout, theme, fonts);
}

fn header(
    dc: HDC,
    app: &App,
    layout: &Layout,
    theme: &Theme,
    fonts: &Fonts,
    icon: Option<*mut std::ffi::c_void>,
) {
    let s = layout.scale;
    // 40px 档：图标按原尺寸请求最清晰，缩放交给系统反而发虚
    let icon_rect = Rect::new(20, 12, 40, 40).scaled(s);

    // 应用图标取自 exe 资源（build.rs 嵌入）。没有资源时画个圆角块兜底，
    // 开发环境没跑过 rc.exe 也不至于空一块。
    match icon {
        Some(hicon) => unsafe {
            DrawIconEx(
                dc,
                icon_rect.x,
                icon_rect.y,
                hicon,
                icon_rect.w,
                icon_rect.h,
                0,
                std::ptr::null_mut(),
                DI_NORMAL,
            );
        },
        None => {
            round_fill(dc, icon_rect, 12 * s / 100, theme.accent);
            text(
                dc,
                &fonts.title,
                icon_rect,
                "R",
                theme.on_accent,
                DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | 0x1, // DT_CENTER
            );
        }
    }

    text(
        dc,
        &fonts.title,
        scale_rect(72, 8, 260, 26, s),
        "rust-task",
        theme.text,
        TEXT_LEFT,
    );
    text(
        dc,
        &fonts.small,
        scale_rect(72, 32, 260, 16, s),
        "任务调度器 · Windows 服务管理",
        theme.text_dim,
        TEXT_LEFT,
    );
    // 版本号收在「刷新」左边的一小条里，右侧两个按钮要留给窗口控件
    text(
        dc,
        &fonts.small,
        Rect::new(layout.refresh.x - 8 - 112, 16, 112, 22).scaled(s),
        VERSION_LABEL,
        theme.text_faint,
        TEXT_RIGHT,
    );

    // 刷新按钮：状态不会自己轮询，用户改完 tasks.toml 后点一下即可
    let refresh = layout.refresh.scaled(s);
    let hovered = app.hover == Some(Action::Refresh);
    round_fill(
        dc,
        refresh,
        8 * s / 100,
        if hovered {
            theme.button_hover
        } else {
            theme.button
        },
    );
    text(
        dc,
        &fonts.small,
        refresh,
        Action::Refresh.label(),
        if hovered { theme.text } else { theme.text_dim },
        TEXT_CENTER,
    );

    // 关闭按钮：系统标题栏已经去掉，这是鼠标能点到的唯一出口（另一个是 Esc）
    let close = layout.close.scaled(s);
    let close_hovered = app.hover == Some(Action::Close);
    round_fill(
        dc,
        close,
        8 * s / 100,
        if close_hovered {
            theme.error
        } else {
            theme.button
        },
    );
    text(
        dc,
        &fonts.glyph,
        close,
        "×",
        if close_hovered {
            theme.text
        } else {
            theme.text_dim
        },
        TEXT_CENTER,
    );
}

/// 状态卡：左边一个彩色圆点 + 状态文案，右边 PID；第二行是启动类型与开机自启。
fn state_card(dc: HDC, app: &App, layout: &Layout, theme: &Theme, fonts: &Fonts) {
    let s = layout.scale;
    card(dc, layout.status_card, s, theme);

    dot(
        dc,
        scale_point(44, 92, s),
        6 * s / 100,
        state_color(&app.status, theme),
    );

    text(
        dc,
        &fonts.state,
        scale_rect(60, 80, 300, 26, s),
        &app.status.label(),
        state_color(&app.status, theme),
        TEXT_LEFT,
    );

    let snapshot = app.status.snapshot();
    let pid = snapshot
        .and_then(|snapshot| snapshot.pid)
        .map(|pid| format!("PID {pid}"))
        .unwrap_or_default();
    text(
        dc,
        &fonts.small,
        scale_rect(364, 84, 196, 20, s),
        &pid,
        theme.text_dim,
        TEXT_RIGHT,
    );

    text(
        dc,
        &fonts.small,
        scale_rect(48, 114, 66, 20, s),
        "启动类型",
        theme.text_faint,
        TEXT_LEFT,
    );
    let start_type = snapshot
        .filter(|snapshot| snapshot.is_installed())
        .map(|snapshot| snapshot.start_type.label())
        .unwrap_or("—");
    text(
        dc,
        &fonts.body,
        scale_rect(110, 111, 200, 22, s),
        start_type,
        theme.text,
        TEXT_LEFT,
    );

    // 开机自启只在「自动」时有意义，其余显示「否」并压暗
    let auto = snapshot.map(|snapshot| snapshot.start_type.is_auto());
    let (auto_text, auto_color) = match auto {
        Some(true) => ("开机自启 · 是", theme.ok),
        Some(false) => ("开机自启 · 否", theme.text_faint),
        None => ("开机自启 · —", theme.text_faint),
    };
    text(
        dc,
        &fonts.small,
        scale_rect(364, 114, 196, 20, s),
        auto_text,
        auto_color,
        TEXT_RIGHT,
    );
}

/// 详情卡：四行「标签 / 值 / 右侧备注」。
fn detail_card(dc: HDC, app: &App, layout: &Layout, theme: &Theme, fonts: &Fonts) {
    let s = layout.scale;
    card(dc, layout.detail_card, s, theme);

    let snapshot = app.status.snapshot();
    let name = snapshot
        .map(|snapshot| snapshot.display_name.as_str())
        .filter(|name| !name.is_empty())
        .unwrap_or("—");
    let bin_path = snapshot
        .map(|snapshot| snapshot.bin_path.as_str())
        .filter(|path| !path.is_empty())
        .unwrap_or("—");

    let config_text = app
        .config
        .as_ref()
        .map(|path| path.display().to_string())
        .unwrap_or_else(|| "未找到 tasks.toml".to_string());
    let config_note = if app.config.is_some() {
        ("已就绪", theme.ok)
    } else {
        ("缺失", theme.warn)
    };

    let rows = [
        Row::new("服务名称", name),
        Row::new("程序路径", bin_path),
        Row::new("配置文件", &config_text).with_note(config_note),
        // 日志目录在面板启动时就算好了（见 `App::logs_dir`）：这里每帧都要用，
        // 而 `current_exe()` 是系统调用
        Row::new("日志目录", &app.logs_dir),
    ];

    for (index, row) in rows.iter().enumerate() {
        // 卡片高 124，四行按 27 的间距铺开：首行中心 176，末行中心 257，
        // 上下留白各约 10px，视觉上不偏
        let center = 176 + index as i32 * 27;
        text(
            dc,
            &fonts.small,
            scale_rect(36, center - 11, 64, 22, s),
            row.label,
            theme.text_faint,
            TEXT_LEFT,
        );
        text(
            dc,
            &fonts.body,
            scale_rect(104, center - 12, 296, 24, s),
            row.value,
            theme.text,
            TEXT_LEFT,
        );
        if let Some((note_text, color)) = row.note {
            text(
                dc,
                &fonts.small,
                scale_rect(410, center - 11, 150, 22, s),
                note_text,
                color,
                TEXT_RIGHT,
            );
        }
    }
}

/// 详情卡的一行：标签 + 值 + 可选的右侧备注（如「已就绪」）
struct Row<'a> {
    label: &'static str,
    value: &'a str,
    note: Option<(&'static str, Rgb)>,
}

impl<'a> Row<'a> {
    fn new(label: &'static str, value: &'a str) -> Self {
        Self {
            label,
            value,
            note: None,
        }
    }

    fn with_note(mut self, note: (&'static str, Rgb)) -> Self {
        self.note = Some(note);
        self
    }
}

/// 主按钮行：五个状态操作。禁用态不隐藏，只压暗——用户能看见「有这个功能」，
/// 点下去会在底部说明为什么不能用。
fn button_row(dc: HDC, app: &App, layout: &Layout, theme: &Theme, fonts: &Fonts) {
    let s = layout.scale;
    for (action, rect) in Action::ROW.iter().zip(layout.buttons) {
        let enabled = app.is_enabled(*action);
        let hovered = app.hover == Some(*action) && enabled;
        let pressed = app.pressed == Some(*action) && hovered;
        draw_button(
            dc,
            &fonts.button,
            rect.scaled(s),
            action.label(),
            if !enabled {
                ButtonStyle::Disabled
            } else if action.is_primary(&app.status) {
                ButtonStyle::Primary { pressed }
            } else {
                ButtonStyle::Normal {
                    hovered,
                    pressed,
                    accent_border: false,
                }
            },
            theme,
            s,
        );
    }
}

fn footer(dc: HDC, app: &App, layout: &Layout, theme: &Theme, fonts: &Fonts) {
    let s = layout.scale;
    // 右侧留给提权按钮/权限标记，提示文字不许压过去（超长自动省略号）
    let message = Rect::new(
        layout.footer.x,
        layout.footer.y,
        layout.footer.w - 152,
        layout.footer.h,
    );
    text(
        dc,
        &fonts.small,
        message.scaled(s),
        &app.message.text(app),
        app.message.color(theme),
        TEXT_LEFT,
    );

    if app.elevated {
        text(
            dc,
            &fonts.small,
            scale_rect(430, 344, 150, 26, s),
            "已获管理员权限",
            theme.text_faint,
            TEXT_RIGHT,
        );
        return;
    }

    // 未提权：右下角常驻提权入口，替代「点了才知道没权限」
    let button = layout.elevate.scaled(s);
    let hovered = app.hover == Some(Action::Elevate) && app.busy.is_none();
    let pressed = app.pressed == Some(Action::Elevate) && hovered;
    draw_button(
        dc,
        &fonts.small,
        button,
        Action::Elevate.label(),
        ButtonStyle::Normal {
            hovered,
            pressed,
            accent_border: true,
        },
        theme,
        s,
    );
}

#[derive(Clone, Copy)]
enum ButtonStyle {
    Primary {
        pressed: bool,
    },
    Normal {
        hovered: bool,
        pressed: bool,
        accent_border: bool,
    },
    Disabled,
}

fn draw_button(
    dc: HDC,
    font: &Font,
    rect: Rect,
    label: &str,
    style: ButtonStyle,
    theme: &Theme,
    scale: i32,
) {
    let radius = 10 * scale / 100;
    match style {
        ButtonStyle::Primary { pressed } => {
            let color = if pressed {
                theme.accent_hover
            } else {
                theme.accent
            };
            round_fill(dc, rect, radius, color);
            text(
                dc,
                font,
                rect,
                label,
                theme.on_accent,
                TEXT_CENTER | DT_END_ELLIPSIS,
            );
        }
        ButtonStyle::Normal {
            hovered,
            pressed,
            accent_border,
        } => {
            let fill_color = if pressed {
                theme.button_pressed
            } else if hovered {
                theme.button_hover
            } else {
                theme.button
            };
            round_fill(dc, rect, radius, fill_color);
            let border = if accent_border {
                theme.accent
            } else {
                theme.button_border
            };
            round_stroke(dc, rect, radius, border, scale);
            text(
                dc,
                font,
                rect,
                label,
                if accent_border {
                    theme.accent
                } else {
                    theme.text
                },
                TEXT_CENTER | DT_END_ELLIPSIS,
            );
        }
        ButtonStyle::Disabled => {
            round_fill(dc, rect, radius, theme.card);
            text(dc, font, rect, label, theme.text_faint, TEXT_CENTER);
        }
    }
}

/// 卡片底板：圆角填充 + 一圈细边框。
fn card(dc: HDC, rect: Rect, scale: i32, theme: &Theme) {
    let rect = rect.scaled(scale);
    let radius = 14 * scale / 100;
    round_fill(dc, rect, radius, theme.card);
    round_stroke(dc, rect, radius, theme.border, scale);
}

const TEXT_LEFT: u32 = DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX | DT_END_ELLIPSIS;
const TEXT_RIGHT: u32 = TEXT_LEFT | DT_RIGHT;
const TEXT_CENTER: u32 = TEXT_LEFT | DT_CENTER;

fn scale_rect(x: i32, y: i32, w: i32, h: i32, scale: i32) -> Rect {
    Rect::new(x, y, w, h).scaled(scale)
}

fn scale_point(x: i32, y: i32, scale: i32) -> (i32, i32) {
    (x * scale / 100, y * scale / 100)
}

fn state_color(status: &Status, theme: &Theme) -> Rgb {
    match status {
        Status::Unread => theme.text_dim,
        Status::Failed(_) => theme.error,
        Status::Ready(snapshot) => match snapshot.state {
            ServiceState::Running => theme.ok,
            ServiceState::Stopped | ServiceState::Paused => theme.text_dim,
            ServiceState::NotInstalled => theme.text_faint,
            ServiceState::StartPending
            | ServiceState::StopPending
            | ServiceState::ContinuePending
            | ServiceState::PausePending
            | ServiceState::Unknown(_) => theme.warn,
        },
    }
}

// ---- GDI 小工具 ----

fn fill(dc: HDC, rect: Rect, color: Rgb) {
    let brush: HBRUSH = unsafe { CreateSolidBrush(color.colorref()) };
    let raw = to_rect(rect);
    unsafe {
        FillRect(dc, &raw, brush);
        DeleteObject(brush);
    }
}

fn round_fill(dc: HDC, rect: Rect, radius: i32, color: Rgb) {
    let brush = unsafe { CreateSolidBrush(color.colorref()) };
    let pen = unsafe { GetStockObject(NULL_PEN) };
    unsafe {
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, pen);
        RoundRect(
            dc,
            rect.x,
            rect.y,
            rect.right(),
            rect.bottom(),
            radius * 2,
            radius * 2,
        );
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        DeleteObject(brush);
    }
}

fn round_stroke(dc: HDC, rect: Rect, radius: i32, color: Rgb, scale: i32) {
    let width = (scale / 100).max(1);
    let pen = unsafe { CreatePen(PS_SOLID, width, color.colorref()) };
    let brush = unsafe { GetStockObject(NULL_BRUSH) };
    unsafe {
        let old_pen = SelectObject(dc, pen);
        let old_brush = SelectObject(dc, brush);
        RoundRect(
            dc,
            rect.x,
            rect.y,
            rect.right(),
            rect.bottom(),
            radius * 2,
            radius * 2,
        );
        SelectObject(dc, old_pen);
        SelectObject(dc, old_brush);
        DeleteObject(pen);
    }
}

fn dot(dc: HDC, center: (i32, i32), radius: i32, color: Rgb) {
    let brush = unsafe { CreateSolidBrush(color.colorref()) };
    let pen = unsafe { GetStockObject(NULL_PEN) };
    unsafe {
        let old_brush = SelectObject(dc, brush);
        let old_pen = SelectObject(dc, pen);
        Ellipse(
            dc,
            center.0 - radius,
            center.1 - radius,
            center.0 + radius,
            center.1 + radius,
        );
        SelectObject(dc, old_brush);
        SelectObject(dc, old_pen);
        DeleteObject(brush);
    }
}

fn text(dc: HDC, font: &Font, rect: Rect, content: &str, color: Rgb, format: u32) {
    let wide = crate::wchar::to_wide(content);
    let mut raw = to_rect(rect);
    unsafe {
        let old = SelectObject(dc, font.handle);
        SetTextColor(dc, color.colorref());
        SetBkMode(dc, TRANSPARENT);
        DrawTextW(dc, wide.as_ptr(), -1, &mut raw, format);
        SelectObject(dc, old);
    }
}

fn to_rect(rect: Rect) -> RECT {
    RECT {
        left: rect.x,
        top: rect.y,
        right: rect.right(),
        bottom: rect.bottom(),
    }
}

/// 从指定模块加载资源 ID 1 的组图标
fn load_icon_from(module: *mut std::ffi::c_void, size: i32) -> Option<*mut std::ffi::c_void> {
    if module.is_null() {
        return None;
    }
    // 资源 ID 1 是 build.rs 里 `1 ICON "icon.ico"` 的组图标。
    // 这里刻意把整数当指针用，对应 Win32 的 MAKEINTRESOURCE：
    // 资源名是「低位为 ID 的伪指针」，不是真的要解引用。
    #[allow(clippy::manual_dangling_ptr)]
    let name = 1usize as *const u16;
    let handle = unsafe { LoadImageW(module, name, IMAGE_ICON, size, size, LR_SHARED) };
    (!handle.is_null()).then_some(handle)
}

fn load_app_icon(size: i32) -> Option<*mut std::ffi::c_void> {
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    load_icon_from(unsafe { GetModuleHandleW(std::ptr::null()) }, size)
}

/// 头部应用图标的像素边长：40 逻辑像素随 DPI 放大，下限 16 避免缩放取整后为 0
fn icon_size(scale: i32) -> i32 {
    (40 * scale / 100).max(16)
}

/// 一组 GDI 字体。`Drop` 负责 `DeleteObject`，否则每重绘一次漏几个字体句柄。
struct Fonts {
    title: Font,
    state: Font,
    body: Font,
    button: Font,
    small: Font,
    /// 窗口控件图标（关闭按钮的 `×`）。比正文大一号，点起来才有手感
    glyph: Font,
}

impl Fonts {
    fn new(scale: i32) -> Self {
        let px = |logical: i32| (logical * scale / 100).max(8);
        Self {
            title: Font::new(px(18), FW_SEMIBOLD),
            state: Font::new(px(16), FW_SEMIBOLD),
            body: Font::new(px(13), FW_NORMAL),
            button: Font::new(px(13), FW_NORMAL),
            small: Font::new(px(11), FW_NORMAL),
            glyph: Font::new(px(15), FW_NORMAL),
        }
    }
}

struct Font {
    handle: HFONT,
    /// 字体名必须比 `CreateFontW` 活得久，GDI 不会拷贝它
    face: Vec<u16>,
}

impl Font {
    fn new(size: i32, weight: u32) -> Self {
        let face = crate::wchar::to_wide(FACE);
        let handle = unsafe {
            CreateFontW(
                -size,
                0,
                0,
                0,
                weight as i32,
                0,
                0,
                0,
                DEFAULT_CHARSET as u32,
                OUT_DEFAULT_PRECIS as u32,
                CLIP_DEFAULT_PRECIS as u32,
                CLEARTYPE_QUALITY as u32,
                (DEFAULT_PITCH | FF_DONTCARE) as u32,
                face.as_ptr(),
            )
        };
        Self { handle, face }
    }
}

impl Drop for Font {
    fn drop(&mut self) {
        if !self.handle.is_null() {
            unsafe { DeleteObject(self.handle) };
        }
        // face 只为了让指针存活，这里显式读一下避免未使用字段告警
        debug_assert!(!self.face.is_empty());
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// 把界面渲染成 BMP，供人工检查排版。
    ///
    /// 走的是和窗口完全相同的 `draw`，所以看到的就是真机效果；窗口本身在沙箱里
    /// 截不到图，这张图就是排版回归的唯一依据。
    ///
    /// `cargo test --lib preview_panel -- --ignored --nocapture`
    #[test]
    #[ignore = "手动渲染预览图"]
    fn preview_panel() {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        };

        let (width, height) = (CLIENT_W, CLIENT_H);
        let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            // 正数表示自底向上，和 BMP 的存储顺序一致，导出时不用翻转
            biHeight: height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };

        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(
                dc,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            )
        };
        assert!(!bitmap.is_null(), "CreateDIBSection 失败");
        let previous = unsafe { SelectObject(dc, bitmap) };

        let stride = (width * 4) as usize;
        let pixels =
            unsafe { std::slice::from_raw_parts(bits as *const u8, stride * height as usize) };
        let dir = std::path::Path::new("target/tmp");
        std::fs::create_dir_all(dir).unwrap();

        // 三种典型状态各出一张，排版问题一眼能看出来
        for (name, app) in [
            ("panel-running.bmp", demo_app(ServiceState::Running, true)),
            ("panel-stopped.bmp", demo_app(ServiceState::Stopped, true)),
            ("panel-new.bmp", demo_app(ServiceState::NotInstalled, false)),
        ] {
            draw(dc, &app, &Layout::new(100), &Fonts::new(100), exe_icon(48));
            std::fs::write(dir.join(name), encode_bmp(width, height, pixels)).unwrap();
        }

        unsafe {
            SelectObject(dc, previous);
            DeleteObject(bitmap);
            DeleteDC(dc);
        }
    }

    /// 预览用的图标：从已构建的 exe 里取，取不到就返回 None（画兜底方块）
    fn exe_icon(size: i32) -> Option<*mut std::ffi::c_void> {
        use windows_sys::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_AS_DATAFILE};

        let exe = std::path::Path::new("target/debug/rust-task.exe");
        if !exe.exists() {
            return None;
        }
        let path = crate::wchar::to_wide(&exe.to_string_lossy());
        let module = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_AS_DATAFILE,
            )
        };
        load_icon_from(module, size)
    }

    /// 造一个用于预览的面板状态。
    fn demo_app(state: ServiceState, elevated: bool) -> App {
        let mut app = App::new();
        let installed = state != ServiceState::NotInstalled;
        app.status = Status::Ready(crate::ui::scm::ServiceSnapshot {
            installed,
            state,
            start_type: if installed {
                crate::ui::scm::StartType::Auto
            } else {
                crate::ui::scm::StartType::Unknown(u32::MAX)
            },
            pid: (state == ServiceState::Running).then_some(692),
            bin_path: if installed {
                r#""C:\rust-task\rust-task.exe" --run-as-service"#.to_string()
            } else {
                String::new()
            },
            display_name: if installed {
                "Rust Task Scheduler".to_string()
            } else {
                String::new()
            },
        });
        app.config = Some(std::path::PathBuf::from(r"C:\rust-task\tasks.toml"));
        app.elevated = elevated;
        app
    }

    /// 单独验证「exe 里嵌的图标能不能被加载出来」。
    ///
    /// 预览测试跑在测试二进制里，那里没有图标资源，只能画兜底方块；真机 exe 才有。
    /// 这个测试把目标 exe 当数据文件打开、取出图标、画到黑底上，再统计非黑像素占比，
    /// 既能确认资源嵌入成功，也能确认 `LoadImageW` 的参数写对了。
    ///
    /// `cargo test --lib preview_icon -- --ignored --nocapture`
    #[test]
    #[ignore = "需要先 cargo build，手动验证图标资源"]
    fn preview_icon() {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateCompatibleDC, CreateDIBSection, DeleteDC, DeleteObject, SelectObject, BITMAPINFO,
            BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        };
        use windows_sys::Win32::System::LibraryLoader::{LoadLibraryExW, LOAD_LIBRARY_AS_DATAFILE};

        let exe = std::path::Path::new("target/debug/rust-task.exe");
        assert!(exe.exists(), "先跑 cargo build 生成 exe");

        let path = crate::wchar::to_wide(&exe.to_string_lossy());
        let module = unsafe {
            LoadLibraryExW(
                path.as_ptr(),
                std::ptr::null_mut(),
                LOAD_LIBRARY_AS_DATAFILE,
            )
        };
        assert!(!module.is_null(), "无法以数据文件方式打开 exe");

        #[allow(clippy::manual_dangling_ptr)]
        let icon_id = 1usize as *const u16;
        let size = 48;
        let hicon = unsafe { LoadImageW(module, icon_id, IMAGE_ICON, size, size, LR_SHARED) };
        assert!(
            !hicon.is_null(),
            "exe 里加载不到图标（build.rs 没编进去？）"
        );

        // 画到一张黑底方形图上
        let dc = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: size,
            biHeight: size,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(
                dc,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            )
        };
        let previous = unsafe { SelectObject(dc, bitmap) };

        unsafe {
            DrawIconEx(
                dc,
                0,
                0,
                hicon,
                size,
                size,
                0,
                std::ptr::null_mut(),
                DI_NORMAL,
            );
        }

        let pixels = unsafe {
            std::slice::from_raw_parts(bits as *const u8, (size * size * 4) as usize).to_vec()
        };
        let painted = pixels
            .as_chunks::<4>()
            .0
            .iter()
            .filter(|pixel| pixel[0] as u32 + pixel[1] as u32 + pixel[2] as u32 > 30)
            .count();
        let ratio = painted as f64 / (size * size) as f64;
        println!("图标非空像素占比：{ratio:.2}");

        let dir = std::path::Path::new("target/tmp");
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(dir.join("icon-check.bmp"), encode_bmp(size, size, &pixels)).unwrap();

        assert!(ratio > 0.25, "图标几乎全黑，加载或绘制有问题：{ratio:.2}");

        unsafe {
            SelectObject(dc, previous);
            DeleteObject(bitmap);
            DeleteDC(dc);
        }
    }

    /// 32bpp 无压缩 BMP：14 字节文件头 + 40 字节信息头 + 原始 BGRA 像素。
    fn encode_bmp(width: i32, height: i32, pixels: &[u8]) -> Vec<u8> {
        let image_size = pixels.len() as u32;
        let mut out = Vec::with_capacity(54 + pixels.len());
        out.extend_from_slice(b"BM");
        out.extend_from_slice(&(54 + image_size).to_le_bytes());
        out.extend_from_slice(&[0, 0, 0, 0]);
        out.extend_from_slice(&54u32.to_le_bytes());
        out.extend_from_slice(&40u32.to_le_bytes());
        out.extend_from_slice(&width.to_le_bytes());
        out.extend_from_slice(&height.to_le_bytes());
        out.extend_from_slice(&1u16.to_le_bytes());
        out.extend_from_slice(&32u16.to_le_bytes());
        out.extend_from_slice(&0u32.to_le_bytes());
        out.extend_from_slice(&image_size.to_le_bytes());
        for _ in 0..4 {
            out.extend_from_slice(&0u32.to_le_bytes());
        }
        out.extend_from_slice(pixels);
        out
    }

    #[test]
    fn test_text_flags_are_single_line() {
        // 少了 DT_SINGLELINE 会让 DrawText 自动折行，长路径会把卡片顶破
        assert_ne!(TEXT_LEFT & DT_SINGLELINE, 0);
        assert_ne!(TEXT_LEFT & DT_VCENTER, 0);
        assert_ne!(TEXT_RIGHT & DT_RIGHT, 0);
        assert_ne!(TEXT_CENTER & 0x1, 0);
    }

    /// 验证双缓冲缓存的行为：尺寸与 DPI 不变时必须复用同一块后台位图，
    /// 且 `present` 确实把界面画进了内存 DC 并拷到了目标 DC（不是白画）。
    ///
    /// 这是 `WM_PAINT` 真正走的那条路（`with_surface` + `present`），
    /// `preview_panel` 只覆盖到 `draw`，覆盖不到 GDI 资源的创建/复用。
    ///
    /// `cargo test --lib preview_surface -- --ignored --nocapture`
    #[test]
    #[ignore = "手动验证 GDI 双缓冲缓存"]
    fn preview_surface() {
        use windows_sys::Win32::Graphics::Gdi::{
            CreateDIBSection, GetPixel, BITMAPINFO, BITMAPINFOHEADER, BI_RGB, DIB_RGB_COLORS,
        };

        let layout = Layout::new(100);
        let (width, height) = layout.client_size();
        let app = demo_app(ServiceState::Running, true);

        // 用一个 32bpp DIB 顶替窗口 DC。不能只建 `CreateCompatibleDC(NULL)`：
        // 那个 DC 默认是 1bpp 单色，会派生出单色后台位图（整个界面变黑白），
        // 而真实窗口 DC 一定是彩色的。
        let screen = unsafe { CreateCompatibleDC(std::ptr::null_mut()) };
        let mut info: BITMAPINFO = unsafe { std::mem::zeroed() };
        info.bmiHeader = BITMAPINFOHEADER {
            biSize: std::mem::size_of::<BITMAPINFOHEADER>() as u32,
            biWidth: width,
            biHeight: height,
            biPlanes: 1,
            biBitCount: 32,
            biCompression: BI_RGB,
            biSizeImage: 0,
            biXPelsPerMeter: 0,
            biYPelsPerMeter: 0,
            biClrUsed: 0,
            biClrImportant: 0,
        };
        let mut bits: *mut std::ffi::c_void = std::ptr::null_mut();
        let bitmap = unsafe {
            CreateDIBSection(
                screen,
                &info,
                DIB_RGB_COLORS,
                &mut bits,
                std::ptr::null_mut(),
                0,
            )
        };
        assert!(!bitmap.is_null(), "CreateDIBSection 失败");
        let previous = unsafe { SelectObject(screen, bitmap) };

        let mut first = std::ptr::null_mut();
        let mut corner = u32::MAX;
        with_surface(screen, width, height, 100, |surface| {
            first = surface.memory;
            assert!(!first.is_null(), "双缓冲后台 DC 没建起来");
            surface.present(screen, &app, &layout);
            // 左上角只有背景填充，读到背景色说明这一帧确实画进了后台位图
            corner = unsafe { GetPixel(surface.memory, 4, 4) };
        });

        let mut second = std::ptr::null_mut();
        with_surface(screen, width, height, 100, |surface| {
            second = surface.memory
        });
        let blitted = unsafe { GetPixel(screen, 4, 4) };

        release_surface();
        unsafe {
            SelectObject(screen, previous);
            DeleteObject(bitmap);
            DeleteDC(screen);
        }

        assert_eq!(
            second, first,
            "尺寸与 DPI 未变时应复用后台位图，而不是每帧重建"
        );
        assert_eq!(
            corner,
            DARK.bg.colorref(),
            "后台位图左上角应为背景色，读到 {corner:#08x} 说明这一帧没画进去"
        );
        assert_eq!(
            blitted,
            DARK.bg.colorref(),
            "BitBlt 没把后台位图拷到目标 DC，读到 {blitted:#08x}"
        );
    }

    #[test]
    fn test_state_color_maps_running_to_ok() {
        let theme = &DARK;
        let running = Status::Ready(crate::ui::scm::ServiceSnapshot {
            installed: true,
            state: ServiceState::Running,
            start_type: crate::ui::scm::StartType::Auto,
            pid: Some(1),
            bin_path: String::new(),
            display_name: String::new(),
        });
        assert_eq!(state_color(&running, theme), theme.ok);
        assert_eq!(
            state_color(
                &Status::Failed(crate::ui::scm::ScmError::QueryStatus(5)),
                theme
            ),
            theme.error
        );
    }

    #[test]
    fn test_surface_rebuild_only_on_size_or_dpi_change() {
        // 没有缓存 → 必须建
        assert!(needs_rebuild(None, 600, 388, 100));
        // 尺寸与 DPI 都没变 → 复用（鼠标悬停重绘走这条路，不新建位图/字体）
        assert!(!needs_rebuild(Some((600, 388, 100)), 600, 388, 100));
        // 任一变化都要重建
        assert!(needs_rebuild(Some((600, 388, 100)), 900, 582, 100));
        assert!(needs_rebuild(Some((600, 388, 100)), 600, 388, 150));
    }
}
