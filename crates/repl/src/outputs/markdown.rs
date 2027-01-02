use gpui::{App, ClipboardItem, Context, Entity, RetainAllImageCache, Window, prelude::*};
use language::Buffer;
use markdown::{Markdown, MarkdownElement, MarkdownOptions, MarkdownStyle};
use ui::v_flex;

use crate::outputs::OutputContent;

pub struct MarkdownView {
    raw_text: String,
    image_cache: Entity<RetainAllImageCache>,
    markdown: Entity<Markdown>,
}

impl MarkdownView {
    pub fn from(text: String, cx: &mut Context<Self>) -> Self {
        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                text.clone().into(),
                None,
                None,
                MarkdownOptions {
                    parse_html: true,
                    render_mermaid_diagrams: true,
                    parse_heading_slugs: true,
                    ..Default::default()
                },
                cx,
            )
        });

        Self {
            raw_text: text,
            image_cache: RetainAllImageCache::new(cx),
            markdown,
        }
    }
}

impl OutputContent for MarkdownView {
    fn clipboard_content(&self, _window: &Window, _cx: &App) -> Option<ClipboardItem> {
        Some(ClipboardItem::new_string(self.raw_text.clone()))
    }

    fn has_clipboard_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn has_buffer_content(&self, _window: &Window, _cx: &App) -> bool {
        true
    }

    fn buffer_content(&mut self, _: &mut Window, cx: &mut App) -> Option<Entity<Buffer>> {
        let buffer = cx.new(|cx| {
            // TODO: Bring in the language registry so we can set the language to markdown
            let mut buffer = Buffer::local(self.raw_text.clone(), cx).with_language(language::PLAIN_TEXT.clone(), cx);
            buffer.set_capability(language::Capability::ReadOnly, cx);
            buffer
        });
        Some(buffer)
    }
}

impl Render for MarkdownView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex()
            .image_cache(self.image_cache.clone())
            .gap_3()
            .py_4()
            .child(
                MarkdownElement::new(self.markdown.clone(), MarkdownStyle::hover(window, cx))
                    .on_url_click(|url, _, cx| cx.open_url(&url)),
            )
            .into_any_element()
    }
}
