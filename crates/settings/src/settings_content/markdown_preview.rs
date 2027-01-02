use gpui::{FontWeight, Pixels};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use settings_macros::{MergeFrom, with_fallible_options};

use crate::{FontFamilyName, FontSize, PixelSetting, ThemeSelection};

/// Gram の既定値: プレビュー本文をペイン幅いっぱいに表示する。
pub const DEFAULT_MARKDOWN_PREVIEW_LIMIT_CONTENT_WIDTH: bool = false;
/// Gram の既定値: 幅制限を有効にした場合の最大幅（ピクセル）。
pub const DEFAULT_MARKDOWN_PREVIEW_MAX_WIDTH: f32 = 1200.0;
/// 見出し (H1〜H6) の既定フォントウェイト（CSS 単位）。
pub const DEFAULT_MARKDOWN_PREVIEW_HEADING_FONT_WEIGHT: FontWeight = FontWeight::SEMIBOLD;

/// The settings for the markdown preview.
#[with_fallible_options]
#[derive(Clone, Debug, Serialize, Deserialize, JsonSchema, MergeFrom, Default, PartialEq)]
pub struct MarkdownPreviewSettingsContent {
    /// The name of a font to use for rendering in the markdown preview.
    /// Falls back to the UI font if unset.
    pub font_family: Option<FontFamilyName>,
    /// The name of a font to use for code (code blocks and inline code) in the
    /// markdown preview. Falls back to the buffer font if unset.
    pub code_font_family: Option<FontFamilyName>,
    /// The font size to use for rendering in the markdown preview.
    /// Falls back to the UI font size if unset.
    pub font_size: Option<FontSize>,
    /// The theme to use for the markdown preview.
    /// Falls back to the main editor theme if unset.
    pub theme: Option<ThemeSelection>,
    /// The weight of headings (H1 through H6) in the markdown preview, in CSS
    /// units from 100 to 900.
    ///
    /// Default: 600
    pub heading_font_weight: Option<FontWeight>,
    /// Whether to automatically open Markdown files in the preview.
    ///
    /// Default: false
    pub open_markdown_files_in_preview: Option<bool>,
    /// Whether to limit the width of the rendered markdown content. When
    /// enabled, content is constrained to `max_width` and centered
    /// horizontally within the preview pane, for optimal readability.
    ///
    /// Default: false (Gram では既定で全幅表示)
    pub limit_content_width: Option<bool>,
    /// The maximum width, in pixels, of the rendered markdown content when
    /// `limit_content_width` is enabled.
    ///
    /// Default: 1200.0
    pub max_width: Option<PixelSetting>,
}

impl MarkdownPreviewSettingsContent {
    /// 幅制限が有効かどうか。未設定時は Gram 既定の `false`（全幅）。
    pub fn limit_content_width(&self) -> bool {
        self.limit_content_width
            .unwrap_or(DEFAULT_MARKDOWN_PREVIEW_LIMIT_CONTENT_WIDTH)
    }

    /// 幅制限時に適用する最大幅。未設定時は Gram 既定の 1200px。
    pub fn max_width_pixels(&self) -> Pixels {
        self.max_width
            .map(|width| width.0.max(0.0))
            .unwrap_or(DEFAULT_MARKDOWN_PREVIEW_MAX_WIDTH)
            .into()
    }

    /// 幅制限が有効な場合のみ最大幅を返す。
    pub fn effective_max_width(&self) -> Option<Pixels> {
        self.limit_content_width().then(|| self.max_width_pixels())
    }

    /// 見出しフォントウェイト。未設定時は 600 (SEMIBOLD)。
    pub fn heading_font_weight(&self) -> FontWeight {
        self.heading_font_weight
            .unwrap_or(DEFAULT_MARKDOWN_PREVIEW_HEADING_FONT_WEIGHT)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::px;

    #[test]
    fn defaults_follow_gram_wide_layout() {
        let content = MarkdownPreviewSettingsContent::default();
        assert!(!content.limit_content_width());
        assert_eq!(content.max_width_pixels(), px(1200.0));
        assert_eq!(content.effective_max_width(), None);
        assert_eq!(content.heading_font_weight(), FontWeight::SEMIBOLD);
    }

    #[test]
    fn width_limit_applies_max_width_only_when_enabled() {
        let content = MarkdownPreviewSettingsContent {
            limit_content_width: Some(true),
            max_width: Some(PixelSetting(900.0)),
            ..Default::default()
        };
        assert!(content.limit_content_width());
        assert_eq!(content.effective_max_width(), Some(px(900.0)));

        let content = MarkdownPreviewSettingsContent {
            limit_content_width: Some(false),
            max_width: Some(PixelSetting(900.0)),
            ..Default::default()
        };
        assert_eq!(content.effective_max_width(), None);
    }

    #[test]
    fn deserializes_zed_compatible_keys() {
        let content: MarkdownPreviewSettingsContent = serde_json::from_str(
            r#"{
                "font_family": "Noto Sans JP",
                "code_font_family": "JetBrains Mono",
                "font_size": 15.0,
                "heading_font_weight": 700,
                "open_markdown_files_in_preview": true,
                "limit_content_width": true,
                "max_width": 1000.0
            }"#,
        )
        .unwrap();
        assert_eq!(content.font_family.as_ref().unwrap().0.as_ref(), "Noto Sans JP");
        assert_eq!(content.code_font_family.as_ref().unwrap().0.as_ref(), "JetBrains Mono");
        assert_eq!(content.font_size, Some(15.0.into()));
        assert_eq!(content.heading_font_weight(), FontWeight::BOLD);
        assert_eq!(content.open_markdown_files_in_preview, Some(true));
        assert_eq!(content.effective_max_width(), Some(px(1000.0)));
    }
}
