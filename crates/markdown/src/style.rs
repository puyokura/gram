//! Compatibility re-exports for callers that use `markdown::style::MarkdownStyle`.
//!
//! The Zed-derived markdown engine defines [`MarkdownStyle`] in the crate root.
//! This module keeps the historical `markdown::style` path and the legacy
//! `hover` / `diagnostics` / `preview` constructors used by Gram call sites.

pub use crate::{BlockQuoteKindColors, HeadingLevelStyles, MarkdownFont, MarkdownStyle};

use gpui::{App, Window};

impl MarkdownStyle {
    /// Style for Markdown rendered in the main editor/hover popovers.
    pub fn hover(window: &Window, cx: &App) -> Self {
        Self::themed(MarkdownFont::Editor, window, cx)
    }

    /// Style for Markdown rendered in diagnostics and other compact UI.
    pub fn diagnostics(window: &Window, cx: &App) -> Self {
        let mut style = Self::themed(MarkdownFont::Editor, window, cx);
        style.height_is_multiple_of_line_height = true;
        style
    }

    /// Style for the Markdown preview.
    pub fn preview(window: &Window, cx: &App) -> Self {
        Self::themed(MarkdownFont::Preview, window, cx)
    }
}
