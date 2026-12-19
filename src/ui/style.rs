//! 面板的视觉常量与几何布局。
//!
//! 布局全部用「96 DPI 下的逻辑像素」描述，绘制前统一乘以 DPI 比例——
//! 这样 125% / 150% 缩放下不会出现字变大了、框没变大的错位。
//!
//! 命中测试与绘制共用同一个 [`Layout`]，按钮的矩形只在这里算一次。

use super::actions::Action;

/// 一块矩形（逻辑像素，左上角原点）。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rect {
    pub x: i32,
    pub y: i32,
    pub w: i32,
    pub h: i32,
}

impl Rect {
    pub const fn new(x: i32, y: i32, w: i32, h: i32) -> Self {
        Self { x, y, w, h }
    }

    pub fn contains(self, x: i32, y: i32) -> bool {
        x >= self.x && x < self.x + self.w && y >= self.y && y < self.y + self.h
    }

    pub fn right(self) -> i32 {
        self.x + self.w
    }

    pub fn bottom(self) -> i32 {
        self.y + self.h
    }

    /// 按比例缩放，得到设备像素矩形
    pub fn scaled(self, scale: i32) -> Self {
        let f = |v: i32| v * scale / 100;
        Self {
            x: f(self.x),
            y: f(self.y),
            w: f(self.w),
            h: f(self.h),
        }
    }
}

/// 客户区逻辑尺寸。窗口无边框（`WS_POPUP`），所以这就是整个窗口的大小。
pub const CLIENT_W: i32 = 600;
pub const CLIENT_H: i32 = 388;

const PAD: i32 = 20;
const CARD_W: i32 = CLIENT_W - PAD * 2;

/// 顶栏右上角三个控件的尺寸。没有系统标题栏，关闭按钮要自己画。
const CLOSE_SIZE: i32 = 26;
const REFRESH_W: i32 = 76;
const REFRESH_H: i32 = 24;
/// 关闭按钮与「刷新」之间的间隙
const CONTROL_GAP: i32 = 8;

/// 深色主题。取值参照 Windows 11 深色模式，避免和系统窗口标题栏格格不入。
pub struct Theme {
    pub bg: Rgb,
    pub card: Rgb,
    pub border: Rgb,
    pub text: Rgb,
    pub text_dim: Rgb,
    pub text_faint: Rgb,
    pub accent: Rgb,
    pub accent_hover: Rgb,
    pub ok: Rgb,
    pub warn: Rgb,
    pub error: Rgb,
    pub button: Rgb,
    pub button_hover: Rgb,
    pub button_pressed: Rgb,
    pub button_border: Rgb,
    pub on_accent: Rgb,
    /// 窗口标题栏也用深色（`DwmSetWindowAttribute`）
    pub dark_titlebar: bool,
}

/// `COLORREF` 是 0x00BBGGRR，不是 RGB——写反了会得到一片诡异的蓝紫色。
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rgb(pub u8, pub u8, pub u8);

impl Rgb {
    pub const fn colorref(self) -> u32 {
        (self.2 as u32) << 16 | (self.1 as u32) << 8 | self.0 as u32
    }
}

pub const DARK: Theme = Theme {
    bg: Rgb(0x1B, 0x1D, 0x21),
    card: Rgb(0x24, 0x26, 0x2B),
    border: Rgb(0x32, 0x35, 0x3C),
    text: Rgb(0xE8, 0xEA, 0xED),
    text_dim: Rgb(0x9A, 0xA0, 0xA9),
    text_faint: Rgb(0x63, 0x69, 0x72),
    accent: Rgb(0x38, 0xBD, 0xF8),
    accent_hover: Rgb(0x5C, 0xCB, 0xFA),
    ok: Rgb(0x3F, 0xB9, 0x50),
    warn: Rgb(0xD2, 0x99, 0x22),
    error: Rgb(0xF8, 0x51, 0x49),
    button: Rgb(0x2C, 0x2F, 0x36),
    button_hover: Rgb(0x36, 0x3A, 0x42),
    button_pressed: Rgb(0x40, 0x45, 0x4E),
    button_border: Rgb(0x3E, 0x42, 0x4A),
    on_accent: Rgb(0x0B, 0x1B, 0x24),
    dark_titlebar: true,
};

/// 一次布局得到的全部矩形。绘制与命中测试都读它。
#[derive(Debug, Clone, Copy)]
pub struct Layout {
    pub scale: i32,
    pub refresh: Rect,
    /// 右上角关闭按钮（系统标题栏已去掉，这是唯一的关闭入口，另一个是 Esc）
    pub close: Rect,
    /// 主按钮行，顺序同 [`Action::ROW`]
    pub buttons: [Rect; 5],
    pub status_card: Rect,
    pub detail_card: Rect,
    pub elevate: Rect,
    pub footer: Rect,
}

impl Layout {
    pub fn new(scale: i32) -> Self {
        let scale = scale.clamp(100, 400);
        // 主按钮：等宽铺满卡片，间隙 10 → 5×104 + 4×10 = 560 = CARD_W
        let gap = 10;
        let button_w = (CARD_W - gap * 4) / 5;
        let buttons = std::array::from_fn(|index| {
            Rect::new(PAD + index as i32 * (button_w + gap), 292, button_w, 40)
        });

        let close = Rect::new(CLIENT_W - PAD - CLOSE_SIZE, 14, CLOSE_SIZE, CLOSE_SIZE);
        let refresh = Rect::new(close.x - CONTROL_GAP - REFRESH_W, 15, REFRESH_W, REFRESH_H);

        Self {
            scale,
            refresh,
            close,
            buttons,
            status_card: Rect::new(PAD, 68, CARD_W, 78),
            detail_card: Rect::new(PAD, 156, CARD_W, 124),
            elevate: Rect::new(CLIENT_W - PAD - 144, 344, 144, 26),
            footer: Rect::new(PAD, 344, CARD_W, 26),
        }
    }

    pub fn client_size(&self) -> (i32, i32) {
        (CLIENT_W * self.scale / 100, CLIENT_H * self.scale / 100)
    }

    /// 设备像素下的命中测试。返回命中的操作，不判断是否可用——
    /// 点禁用按钮要给「为什么不能用」的提示，不能像没点一样。
    pub fn hit(&self, x: i32, y: i32) -> Option<Action> {
        // 先乘后除：反过来会把 0..scale 的坐标全压成 0，点击全部失效
        let point = (x * 100 / self.scale.max(1), y * 100 / self.scale.max(1));
        for (action, rect) in Action::ROW.iter().zip(self.buttons) {
            if rect.contains(point.0, point.1) {
                return Some(*action);
            }
        }
        if self.refresh.contains(point.0, point.1) {
            return Some(Action::Refresh);
        }
        if self.close.contains(point.0, point.1) {
            return Some(Action::Close);
        }
        if self.elevate.contains(point.0, point.1) {
            return Some(Action::Elevate);
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_colorref_is_bgr() {
        // 纯红必须是 0x000000FF，写反就成蓝了
        assert_eq!(Rgb(0xFF, 0, 0).colorref(), 0x0000_00FF);
        assert_eq!(Rgb(0, 0xFF, 0).colorref(), 0x0000_FF00);
        assert_eq!(Rgb(0, 0, 0xFF).colorref(), 0x00FF_0000);
    }

    #[test]
    fn test_buttons_fill_card_without_overflow() {
        let layout = Layout::new(100);
        let first = layout.buttons[0];
        let last = layout.buttons[4];
        assert_eq!(first.x, PAD);
        assert_eq!(last.right(), PAD + CARD_W);
        // 相邻按钮不重叠
        for pair in layout.buttons.windows(2) {
            assert!(pair[0].right() < pair[1].x);
        }
    }

    #[test]
    fn test_hit_test_matches_button_centers() {
        let layout = Layout::new(100);
        for (action, rect) in Action::ROW.iter().zip(layout.buttons) {
            assert_eq!(layout.hit(rect.x + 2, rect.y + 2), Some(*action));
        }
        // 按钮之间的缝隙不命中
        assert_eq!(layout.hit(PAD + 104 + 5, 300), None);
        // 空白区域不命中（空白区留给「拖拽移动窗口」）
        assert_eq!(layout.hit(10, 60), None);
        // 右上角两个窗口控件各归各位
        assert_eq!(
            layout.hit(layout.refresh.x + 2, layout.refresh.y + 2),
            Some(Action::Refresh)
        );
        assert_eq!(
            layout.hit(layout.close.x + 2, layout.close.y + 2),
            Some(Action::Close)
        );
    }

    #[test]
    fn test_header_controls_do_not_overlap_each_other() {
        let layout = Layout::new(100);
        assert!(layout.refresh.right() <= layout.close.x);
        // 关闭按钮贴右上角，但不出界、不压到卡片
        assert_eq!(layout.close.right(), CLIENT_W - PAD);
        assert!(layout.close.bottom() <= layout.status_card.y);
        // 版本号文字区在「刷新」左边，不和控件叠在一起
        assert!(layout.refresh.x > PAD + 240);
    }

    #[test]
    fn test_hit_test_scales_with_dpi() {
        // 150% 缩放下同一物理位置要命中同一个按钮
        let layout = Layout::new(150);
        let rect = layout.buttons[2].scaled(150);
        assert_eq!(
            layout.hit(rect.x + rect.w / 2, rect.y + rect.h / 2),
            Some(Action::ROW[2])
        );
    }

    #[test]
    fn test_cards_do_not_overlap() {
        let layout = Layout::new(100);
        assert!(layout.refresh.bottom() <= layout.status_card.y);
        assert!(layout.status_card.bottom() <= layout.detail_card.y);
        assert!(layout.detail_card.bottom() <= layout.buttons[0].y);
        assert!(layout.buttons[0].bottom() <= layout.footer.y);
        assert!(layout.footer.bottom() <= CLIENT_H);
    }
}
