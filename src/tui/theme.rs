//! TUI 配色与样式约定：所有颜色集中在此定义，组件不直接硬编码 Color。

use ratatui::style::{Color, Modifier, Style};

use crate::tools::PermissionMode;

/// 主强调色：品牌徽标、聚焦边框、选中项。
pub const ACCENT: Color = Color::Rgb(0x61, 0xaf, 0xef);
/// 次级强调：模型名、链接。
pub const ACCENT_2: Color = Color::Rgb(0x56, 0xb6, 0xc2);
/// 正文默认色（跟随终端）。
pub const TEXT: Color = Color::Reset;
/// 弱化文本：说明、时间、次要信息。
pub const MUTED: Color = Color::Rgb(0x7c, 0x83, 0x90);
/// 边框与分隔线。
pub const BORDER: Color = Color::Rgb(0x3e, 0x44, 0x4f);
/// 成功（工具成功、ReadOnly 模式）。
pub const GOOD: Color = Color::Rgb(0x98, 0xc3, 0x79);
/// 失败 / 错误。
pub const BAD: Color = Color::Rgb(0xe0, 0x6c, 0x75);
/// 警告 / 审批 / Auto 模式。
pub const WARN: Color = Color::Rgb(0xe5, 0xc0, 0x7b);
/// Plan Mode / 特殊状态。
pub const SPECIAL: Color = Color::Rgb(0xc6, 0x78, 0xdd);
/// 表面底色：代码块、弹窗、徽章背景。
pub const SURFACE: Color = Color::Rgb(0x2c, 0x31, 0x3a);
/// 更深的表面色：行内代码。
pub const SURFACE_2: Color = Color::Rgb(0x35, 0x3b, 0x45);

/// 品牌徽标样式：黑字 + 主色底。
pub fn badge() -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(ACCENT)
        .add_modifier(Modifier::BOLD)
}

/// 模式徽章样式：黑字 + 模式语义色底。
pub fn mode_badge(mode: PermissionMode) -> Style {
    Style::default()
        .fg(Color::Black)
        .bg(mode_color(mode))
        .add_modifier(Modifier::BOLD)
}

pub fn mode_color(mode: PermissionMode) -> Color {
    match mode {
        PermissionMode::ReadOnly => GOOD,
        PermissionMode::Plan => SPECIAL,
        PermissionMode::AcceptEdits => ACCENT_2,
        PermissionMode::Auto => WARN,
    }
}

/// 普通边框样式。
pub fn border() -> Style {
    Style::default().fg(BORDER)
}

/// 代码块容器样式（整行底色）。
pub fn code_surface() -> Style {
    Style::default().bg(SURFACE)
}

/// 行内代码样式。
pub fn inline_code() -> Style {
    Style::default().fg(WARN).bg(SURFACE_2)
}

/// Markdown 标题。
pub fn heading(level: usize) -> Style {
    let color = match level {
        1 => ACCENT,
        2 => ACCENT,
        _ => ACCENT_2,
    };
    Style::default().fg(color).add_modifier(Modifier::BOLD)
}

/// 引用块样式。
pub fn quote() -> Style {
    Style::default().fg(MUTED).add_modifier(Modifier::ITALIC)
}
