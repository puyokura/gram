use std::borrow::Cow;
use std::path::Path;
use std::sync::Arc;

use app_actions::{ChangeKeybinding, OpenDocs, OpenDocsAt, OpenGramUrl, docs_search};
use assets::lookup_docs;
use editor::EditorEvent;
use gpui::{
    Action, Entity, EventEmitter, FocusHandle, Focusable, IsZero as _, RetainAllImageCache, ScrollHandle, WeakEntity,
    point, px,
};
use language::LanguageRegistry;
use markdown::{Markdown, MarkdownElement, MarkdownFont, MarkdownOptions, MarkdownStyle};
use markdown_preview::{ScrollDown, ScrollDownByItem, ScrollPageDown, ScrollPageUp, ScrollUp, ScrollUpByItem};
use regex::Regex;
use settings::Settings as _;
use theme::{ActiveTheme as _, ThemeSettings};
use ui::{Tooltip, WithScrollbar as _, prelude::*};
use workspace::{Item, ItemHandle, Workspace};

pub fn init(cx: &mut App) {
    cx.observe_new(DocumentationView::register).detach();
}

pub(crate) struct DocumentationView {
    image_cache: Entity<RetainAllImageCache>,
    focus_handle: FocusHandle,
    markdown: Entity<Markdown>,
    scroll_handle: ScrollHandle,
    current: SharedString,
    back: Vec<SharedString>,
    forward: Vec<SharedString>,
}

impl EventEmitter<EditorEvent> for DocumentationView {}

impl Render for DocumentationView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let theme = cx.theme();
        let markdown = self.markdown.clone();
        let current = self.current.clone();
        v_flex()
            .image_cache(self.image_cache.clone())
            .id("DocumentationView")
            .key_context("MarkdownPreview")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(DocumentationView::scroll_page_up))
            .on_action(cx.listener(DocumentationView::scroll_page_down))
            .on_action(cx.listener(DocumentationView::scroll_up))
            .on_action(cx.listener(DocumentationView::scroll_down))
            .on_action(cx.listener(DocumentationView::scroll_up_by_item))
            .on_action(cx.listener(DocumentationView::scroll_down_by_item))
            .size_full()
            .bg(theme.colors().editor_background)
            .child(self.render_toolbar(window, cx))
            .child(
                div()
                    .id("doc-view-scroll")
                    .flex_grow()
                    .min_h_0()
                    .overflow_y_scroll()
                    .track_scroll(&self.scroll_handle)
                    .restrict_scroll_to_axis()
                    .p_4()
                    .child(
                        MarkdownElement::new(
                            markdown.clone(),
                            MarkdownStyle::themed(MarkdownFont::Editor, window, cx),
                        )
                        .input_focus_handle(self.focus_handle.clone())
                        .scroll_handle(self.scroll_handle.clone())
                        .on_url_click(move |url, window, cx| {
                            if let Some(fragment) = url.strip_prefix('#') {
                                markdown.update(cx, |markdown, cx| {
                                    markdown.scroll_to_heading(fragment, cx);
                                });
                                return;
                            }
                            let resolved = resolve_doc_url(&current, url.as_ref());
                            open_doc_url(resolved.into(), window, cx);
                        }),
                    ),
            )
            .vertical_scrollbar_for(&self.scroll_handle, window, cx)
    }
}

pub fn open_search(window: &mut Window, cx: &mut App) {
    window.dispatch_action(Box::new(docs_search::Toggle), cx);
}

pub fn open_doc_url(url: SharedString, window: &mut Window, cx: &mut App) {
    if url.starts_with("gram://docs/") {
        window.dispatch_action(Box::new(OpenDocsAt { path: url.into() }), cx);
    } else if url.starts_with("gram://kb/") {
        let action = url.strip_prefix("gram://kb/").unwrap().to_string();
        window.dispatch_action(Box::new(ChangeKeybinding { action }), cx);
    } else if url.starts_with("gram://action/") {
        let action = url.strip_prefix("gram://action/").unwrap().to_string();
        window.dispatch_action(Box::new(ChangeKeybinding { action }), cx);
    } else if url.starts_with("gram://") {
        window.dispatch_action(Box::new(OpenGramUrl { url: url.into() }), cx);
    } else if url.starts_with("http://") || url.starts_with("https://") {
        cx.open_url(&url);
    } else {
        let url = url.strip_prefix("./").unwrap_or(&url);
        if url.starts_with('#') {
            return;
        }
        let url = url.split_once('#').map(|s| s.0).unwrap_or(url);
        let url = format!("gram://docs/{url}");
        let url = if url.contains(".md#") {
            url.replace(".md#", "#")
        } else if !url.ends_with(".md") {
            url + ".md"
        } else {
            url
        };
        window.dispatch_action(Box::new(OpenDocsAt { path: url }), cx);
    }
}

fn resolve_doc_url(current: &str, url: &str) -> String {
    if url.starts_with("gram://") || url.starts_with("http://") || url.starts_with("https://") || url.starts_with('#') {
        return url.to_string();
    }
    let (path_part, fragment) = match url.split_once('#') {
        Some((p, frag)) => (p, Some(frag)),
        None => (url, None),
    };
    let mut normalized: Vec<String> = Path::new(current)
        .parent()
        .map(|parent| {
            parent
                .to_string_lossy()
                .split(['/', '\\'])
                .filter(|s| !s.is_empty() && *s != ".")
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default();
    for segment in path_part.split(['/', '\\']) {
        match segment {
            "" | "." => {}
            ".." => {
                normalized.pop();
            }
            other => normalized.push(other.to_string()),
        }
    }
    let text = normalized.join("/");
    match fragment {
        Some(frag) => format!("gram://docs/{text}#{frag}"),
        None => format!("gram://docs/{text}"),
    }
}

impl DocumentationView {
    fn render_toolbar(&self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        v_flex().gap_2().child(
            h_flex()
                .gap_4()
                .child(
                    IconButton::new("doc-view-toc", IconName::Library)
                        .tooltip(Tooltip::text("目次"))
                        .on_click(move |_, window, cx| {
                            open_doc_url("gram://docs/index.md".into(), window, cx);
                        }),
                )
                .child(
                    IconButton::new("doc-view-search", IconName::MagnifyingGlass)
                        .tooltip(Tooltip::text("ドキュメントを検索"))
                        .on_click(move |_, window, cx| {
                            open_search(window, cx);
                        }),
                )
                .child(
                    IconButton::new("doc-view-back", IconName::ArrowLeft)
                        .disabled(self.back.is_empty())
                        .tooltip(Tooltip::text("戻る"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.go_back(window, cx);
                        })),
                )
                .child(
                    IconButton::new("doc-view-forward", IconName::ArrowRight)
                        .disabled(self.forward.is_empty())
                        .tooltip(Tooltip::text("進む"))
                        .on_click(cx.listener(move |this, _, window, cx| {
                            this.go_forward(window, cx);
                        })),
                ),
        )
    }

    pub fn register(workspace: &mut Workspace, _window: Option<&mut Window>, _cx: &mut Context<Workspace>) {
        workspace
            .register_action(move |workspace, _: &OpenDocs, window, cx| {
                DocumentationView::open_documentation_page(workspace, None, window, cx);
                cx.notify();
            })
            .register_action(move |workspace, OpenDocsAt { path }: &OpenDocsAt, window, cx| {
                DocumentationView::open_documentation_page(workspace, Some(path.into()), window, cx);
                cx.notify();
            });
    }

    fn new(
        path: &str,
        _workspace: WeakEntity<Workspace>,
        window: &mut Window,
        language_registry: Arc<LanguageRegistry>,
        cx: &mut Context<Self>,
    ) -> Self {
        let focus_handle = cx.focus_handle();
        cx.on_focus_in(&focus_handle, window, Self::focus_in).detach();

        let markdown = cx.new(|cx| {
            Markdown::new_with_options(
                SharedString::default(),
                Some(language_registry.clone()),
                None,
                MarkdownOptions {
                    parse_html: true,
                    render_mermaid_diagrams: true,
                    parse_heading_slugs: true,
                    render_metadata_blocks: true,
                    ..Default::default()
                },
                cx,
            )
        });

        let mut this = Self {
            focus_handle,
            markdown,
            scroll_handle: ScrollHandle::new(),
            current: SharedString::from(""),
            back: Vec::new(),
            forward: Vec::new(),
            image_cache: RetainAllImageCache::new(cx),
        };
        this.set_path(path, window, cx);
        this
    }

    fn set_path(&mut self, path: &str, window: &mut Window, cx: &mut Context<Self>) {
        if self.current == path {
            return;
        }

        self.current = SharedString::from(path.to_string());
        self.scroll_handle.set_offset(point(px(0.), px(0.)));
        self.reload_markdown(window, cx);
    }

    fn reload_markdown(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let Some(text) = get_docs(&self.current) else {
            return;
        };
        let text: SharedString = if text.contains("{#") {
            preprocess_text(&text, window.available_actions(cx)).into()
        } else {
            text.into_owned().into()
        };
        self.markdown.update(cx, |markdown, cx| {
            markdown.reset(text, cx);
        });
        cx.notify();
    }

    fn line_scroll_amount(&self, cx: &App) -> Pixels {
        let settings = ThemeSettings::get_global(cx);
        settings.buffer_font_size(cx) * settings.buffer_line_height.value()
    }

    fn scroll_by_amount(&self, distance: Pixels) {
        let offset = self.scroll_handle.offset();
        self.scroll_handle.set_offset(point(offset.x, offset.y - distance));
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _window: &mut Window, cx: &mut Context<Self>) {
        let viewport_height = self.scroll_handle.bounds().size.height;
        if viewport_height.is_zero() {
            return;
        }
        self.scroll_by_amount(-viewport_height);
        cx.notify();
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _window: &mut Window, cx: &mut Context<Self>) {
        let viewport_height = self.scroll_handle.bounds().size.height;
        if viewport_height.is_zero() {
            return;
        }
        self.scroll_by_amount(viewport_height);
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, _window: &mut Window, cx: &mut Context<Self>) {
        let amount = self.line_scroll_amount(cx);
        if !amount.is_zero() {
            self.scroll_by_amount(-amount);
        }
        cx.notify();
    }

    fn scroll_down(&mut self, _: &ScrollDown, _window: &mut Window, cx: &mut Context<Self>) {
        let amount = self.line_scroll_amount(cx);
        if !amount.is_zero() {
            self.scroll_by_amount(amount);
        }
        cx.notify();
    }

    fn scroll_up_by_item(&mut self, _: &ScrollUpByItem, _window: &mut Window, cx: &mut Context<Self>) {
        let amount = self.line_scroll_amount(cx) * 3.0;
        if !amount.is_zero() {
            self.scroll_by_amount(-amount);
        }
        cx.notify();
    }

    fn scroll_down_by_item(&mut self, _: &ScrollDownByItem, _window: &mut Window, cx: &mut Context<Self>) {
        let amount = self.line_scroll_amount(cx) * 3.0;
        if !amount.is_zero() {
            self.scroll_by_amount(amount);
        }
        cx.notify();
    }

    fn focus_in(&mut self, window: &mut Window, _cx: &mut Context<Self>) {
        if self.focus_handle.is_focused(window) {}
    }

    pub(crate) fn open_documentation_page(
        workspace: &mut Workspace,
        path: Option<String>,
        window: &mut Window,
        cx: &mut Context<'_, Workspace>,
    ) {
        let language_registry = workspace.project().read(cx).languages().clone();
        let workspace_handle = workspace.weak_handle();
        let path = path.unwrap_or("index.md".into());
        let path = path.strip_prefix("gram://docs/").unwrap_or(&path);
        if let Some(existing) = workspace.item_of_type::<DocumentationView>(cx) {
            let is_active = workspace
                .active_item(cx)
                .is_some_and(|item| item.item_id() == existing.item_id());

            existing.update(cx, |this, cx| this.update_text(path, false, window, cx));
            workspace.activate_item(&existing, true, !is_active, window, cx);
        } else {
            let view = cx.new(|cx| DocumentationView::new(path, workspace_handle, window, language_registry, cx));
            workspace.add_item_to_active_pane(Box::new(view), None, true, window, cx);
        }
    }

    pub(crate) fn update_text(&mut self, path: &str, nav: bool, window: &mut Window, cx: &mut Context<Self>) {
        if self.current != path {
            let current = self.current.clone();
            self.back.push(current);
            if !nav {
                self.forward.clear();
            }
            self.set_path(path, window, cx);
            cx.notify();
        }
    }

    pub(crate) fn go_back(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.back.pop() {
            let current = self.current.clone();
            self.forward.push(current);
            self.set_path(&path, window, cx);
        }
    }

    pub(crate) fn go_forward(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(path) = self.forward.pop() {
            self.set_path(&path, window, cx);
        }
    }
}

fn preprocess_text(text: &str, actions: Vec<Box<dyn Action>>) -> String {
    const TABLE_KEY: &str = "{#ACTIONS_TABLE#}";
    let text = if text.contains(TABLE_KEY) {
        let mut sorted: Vec<String> = actions
            .into_iter()
            .map(|a| format!("- [{}](gram://action/{})", a.name(), a.name()))
            .collect::<Vec<_>>();
        sorted.sort();
        let table_re = Regex::new(r"\{#ACTIONS_TABLE#\}").unwrap();
        table_re.replace_all(text, &sorted.join("\n"))
    } else {
        text.into()
    };
    let kb_re = Regex::new(r"\{\#kb\s+(\w+:+\w+)\s*\}").unwrap();
    let action_re = Regex::new(r"\{\#action\s+(\w+:+\w+)\s*\}").unwrap();
    let text = kb_re.replace_all(&text, "[${1}](gram://kb/${1})");
    let text = action_re.replace_all(&text, "[${1}](gram://action/${1})");
    text.to_string()
}

fn get_docs<'b>(path: &str) -> Option<Cow<'b, str>> {
    if let Some(text) = lookup_docs(path) {
        Some(match text.data {
            Cow::Borrowed(bytes) => Cow::Borrowed(std::str::from_utf8(bytes).unwrap()),
            Cow::Owned(bytes) => Cow::Owned(String::from_utf8(bytes).unwrap()),
        })
    } else {
        None
    }
}

impl Focusable for DocumentationView {
    fn focus_handle(&self, _: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Item for DocumentationView {
    type Event = EditorEvent;

    fn tab_content_text(&self, _detail: usize, _cx: &App) -> SharedString {
        SharedString::from(self.current.strip_suffix(".md").unwrap_or(&self.current).to_string())
    }
}
