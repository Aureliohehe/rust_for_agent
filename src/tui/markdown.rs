//! 轻量 Markdown 渲染：将助手输出的纯文本转成带样式的 `Line`。
//!
//! 支持的语法：ATX 标题、 fenced/缩进代码块、无序与有序列表、引用、
//! 行内 `代码`、**加粗**、[链接](url)。不支持的语法按原文输出。

use ratatui::{
    style::{Color, Modifier, Style},
    text::{Line, Span},
};

use super::theme;

/// 将一段 Markdown 文本渲染为样式化行序列。
pub fn render_markdown(text: &str) -> Vec<Line<'static>> {
    let mut lines = Vec::new();
    let mut in_code = false;
    for raw in text.lines() {
        let line = raw.trim_end();
        let trimmed = line.trim_start();
        if trimmed.starts_with("```") {
            in_code = !in_code;
            // 围栏本身不显示，但给代码块一个起止节奏：空一行表面色。
            lines.push(Line::from(Span::styled(" ", theme::code_surface())));
            continue;
        }
        if in_code {
            lines.push(render_code_line(line));
            continue;
        }
        lines.extend(render_line(line));
    }
    lines
}

/// 渲染单个 Markdown 行（代码块之外）。
fn render_line(line: &str) -> Vec<Line<'static>> {
    let indent_len = line.len() - line.trim_start().len();
    let indent = &line[..indent_len];
    let trimmed = line.trim_start();

    if let Some(level) = heading_level(trimmed) {
        let content = inline_spans(&trimmed[level..], theme::heading(level));
        let mut spans = vec![Span::styled(
            format!("{indent}{}", "#".repeat(level.min(3))),
            theme::heading(level),
        )];
        if level > 3 {
            spans.push(Span::styled(" ", theme::heading(level)));
        }
        spans.extend(content);
        return vec![Line::from(spans)];
    }

    if trimmed.starts_with("> ") || trimmed == ">" {
        let content = trimmed.strip_prefix('>').unwrap_or("").trim_start();
        return vec![Line::from(vec![
            Span::styled(format!("{indent}▌ "), theme::quote()),
            Span::styled(content.to_string(), theme::quote()),
        ])];
    }

    // 列表：保持原符号（-/*），数字列表对齐原编号。
    for prefix in ["- ", "* ", "+ "] {
        if let Some(content) = trimmed.strip_prefix(prefix) {
            let mut spans = vec![Span::styled(
                format!("{indent}  • "),
                Style::default().fg(theme::ACCENT),
            )];
            spans.extend(inline_spans(content, Style::default().fg(theme::TEXT)));
            return vec![Line::from(spans)];
        }
    }
    if let Some(dot) = ordered_list_marker(trimmed) {
        let mut spans = vec![Span::styled(
            format!("{indent}  {dot} "),
            Style::default().fg(theme::ACCENT),
        )];
        spans.extend(inline_spans(
            &trimmed[dot.len()..],
            Style::default().fg(theme::TEXT),
        ));
        return vec![Line::from(spans)];
    }

    if trimmed.is_empty() {
        return vec![Line::from("")];
    }
    vec![Line::from({
        let mut spans = vec![Span::raw(indent.to_string())];
        spans.extend(inline_spans(trimmed, Style::default().fg(theme::TEXT)));
        spans
    })]
}

/// 提取有序列表标记（如 "1."），返回标记串。
fn ordered_list_marker(s: &str) -> Option<String> {
    let digits: usize = s.chars().take_while(|c| c.is_ascii_digit()).count();
    if digits == 0 || digits > 4 {
        return None;
    }
    let rest = &s[digits..];
    if rest.starts_with(". ") || rest.starts_with(") ") {
        Some(s[..digits + 1].to_string())
    } else {
        None
    }
}

fn heading_level(s: &str) -> Option<usize> {
    let level = s.bytes().take_while(|b| *b == b'#').count();
    if (1..=6).contains(&level) && s[level..].starts_with(' ') {
        Some(level)
    } else {
        None
    }
}

/// 渲染代码块内的一行（保留原始缩进，整行底色）。
fn render_code_line(line: &str) -> Line<'static> {
    Line::from(Span::styled(
        format!(" {line} "),
        Style::default()
            .fg(Color::Rgb(0xab, 0xb2, 0xbf))
            .bg(theme::SURFACE),
    ))
}

/// 行内解析：**加粗**、`代码`、[链接](url)。其余按原文。
pub fn inline_spans(text: &str, base: Style) -> Vec<Span<'static>> {
    let mut spans = Vec::new();
    let mut rest = text;
    while !rest.is_empty() {
        // 找最近的特殊语法起点。
        let next_code = rest.find('`');
        let next_bold = rest.find("**");
        let next_link = rest.find('[');
        let candidates = [next_code, next_bold, next_link]
            .into_iter()
            .flatten()
            .min();
        let Some(pos) = candidates else {
            spans.push(Span::styled(rest.to_string(), base));
            break;
        };
        if pos > 0 {
            spans.push(Span::styled(rest[..pos].to_string(), base));
        }
        let tail = &rest[pos..];
        if tail.starts_with('`') {
            if let Some(after) = tail.strip_prefix('`')
                && let Some(end) = after.find('`')
            {
                spans.push(Span::styled(after[..end].to_string(), theme::inline_code()));
                rest = &after[end + 1..];
                continue;
            }
            spans.push(Span::styled(tail.to_string(), base));
            break;
        }
        if tail.starts_with("**") {
            if let Some(after) = tail.strip_prefix("**")
                && let Some(end) = after.find("**")
            {
                spans.push(Span::styled(
                    after[..end].to_string(),
                    base.add_modifier(Modifier::BOLD),
                ));
                rest = &after[end + 2..];
                continue;
            }
            spans.push(Span::styled(tail.to_string(), base));
            break;
        }
        // 链接：[text](url)
        if let Some(close) = tail.find(']')
            && tail[close..].starts_with("](")
            && let Some(url_end) = tail[close + 2..].find(')')
        {
            let label = &tail[1..close];
            spans.push(Span::styled(
                label.to_string(),
                Style::default()
                    .fg(theme::ACCENT_2)
                    .add_modifier(Modifier::UNDERLINED),
            ));
            rest = &tail[close + 2 + url_end + 1..];
            continue;
        }
        spans.push(Span::styled("[".to_string(), base));
        rest = &tail[1..];
    }
    spans
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_heading_with_style() {
        let lines = render_markdown("## Hello");
        assert_eq!(lines.len(), 1);
        assert_eq!(lines[0].spans[0].content, "##");
    }

    #[test]
    fn renders_inline_code_and_bold() {
        let spans = inline_spans("use `cargo test` and **bold**", Style::default());
        let joined: String = spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(joined, "use cargo test and bold");
    }

    #[test]
    fn code_fence_toggles_surface_lines() {
        let md = "```\nfn main() {}\n```";
        let lines = render_markdown(md);
        assert_eq!(lines.len(), 3);
        assert!(lines[1].spans[0].style.bg.is_some());
    }

    #[test]
    fn unordered_list_uses_bullet() {
        let lines = render_markdown("- item one");
        assert_eq!(lines[0].spans[0].content, "  • ");
        assert_eq!(lines[0].spans[1].content, "item one");
    }

    #[test]
    fn link_renders_label_underlined() {
        let spans = inline_spans("[docs](https://example.com)", Style::default());
        assert_eq!(spans[0].content, "docs");
    }
}
