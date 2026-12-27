use std::cmp::min;
use std::sync::Arc;
use std::time::Duration;
use std::{ops::Range, path::PathBuf};

use anyhow::Result;
use editor::scroll::Autoscroll;
use editor::{Editor, EditorEvent, MultiBufferOffset, SelectionEffects};
use gpui::{
    App, ClickEvent, Context, Entity, EventEmitter, FocusHandle, Focusable, InteractiveElement, IntoElement, IsZero,
    ListOffset, ListState, ParentElement, Render, RetainAllImageCache, Styled, Subscription, Task, WeakEntity, Window,
    list,
};
use language::LanguageRegistry;
use settings::Settings;
use theme::ThemeSettings;
use ui::{WithScrollbar, prelude::*};
use workspace::item::{Item, ItemHandle};
use workspace::{Pane, Workspace};

use crate::markdown_elements::{
    MarkdownParagraphChunk, ParsedMarkdownElement, ParsedMarkdownHeading, ParsedMarkdownText,
};
use crate::markdown_renderer::{CheckboxClickedEvent, MermaidState};
use crate::{
    OpenFollowingPreview, OpenPreview, OpenPreviewToTheSide, ScrollPageDown, ScrollPageUp,
    markdown_elements::ParsedMarkdown,
    markdown_parser::{parse_markdown, parse_markdown_sync},
    markdown_renderer::{RenderContext, render_markdown_block},
};
use crate::{ScrollDown, ScrollDownByItem, ScrollToBottom, ScrollToTop, ScrollUp, ScrollUpByItem};

const REPARSE_DEBOUNCE: Duration = Duration::from_millis(200);

pub struct MarkdownPreviewView {
    workspace: WeakEntity<Workspace>,
    image_cache: Entity<RetainAllImageCache>,
    active_editor: Option<EditorState>,
    focus_handle: FocusHandle,
    contents: Option<ParsedMarkdown>,
    source_text: Option<String>,
    selected_block: usize,
    list_state: ListState,
    language_registry: Arc<LanguageRegistry>,
    mermaid_state: MermaidState,
    parsing_markdown_task: Option<Task<Result<()>>>,
    mode: MarkdownPreviewMode,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MarkdownPreviewMode {
    /// The preview will always show the contents of the provided editor.
    Default,
    /// The preview will "follow" the currently active editor.
    Follow,
}

struct EditorState {
    editor: Entity<Editor>,
    _subscription: Subscription,
}

impl MarkdownPreviewView {
    pub fn register(workspace: &mut Workspace, _window: &mut Window, _cx: &mut Context<Workspace>) {
        workspace.register_action(move |workspace, _: &OpenPreview, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_markdown_editor(workspace, cx) {
                let active_pane = workspace.active_pane().clone();
                let existing_view_idx = {
                    let pane = active_pane.read(cx);
                    Self::find_existing_independent_preview_item_idx(pane, &editor, cx)
                };
                if let Some(existing_view_idx) = existing_view_idx {
                    active_pane.update(cx, |pane, cx| {
                        pane.activate_item(existing_view_idx, true, true, window, cx);
                    });
                } else {
                    let view = Self::create_markdown_view(workspace, editor, window, cx);
                    active_pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(view.clone()), true, true, None, window, cx)
                    });
                }
                cx.notify();
            }
        });

        workspace.register_action(move |workspace, _: &OpenPreviewToTheSide, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_markdown_editor(workspace, cx) {
                let pane = workspace
                    .find_pane_in_direction(workspace::SplitDirection::Right, cx)
                    .unwrap_or_else(|| {
                        let active_pane = workspace.active_pane().clone();
                        workspace.split_pane(active_pane, workspace::SplitDirection::Right, window, cx)
                    });
                let existing_view_idx = {
                    let pane = pane.read(cx);
                    Self::find_existing_independent_preview_item_idx(pane, &editor, cx)
                };
                if let Some(existing_view_idx) = existing_view_idx {
                    pane.update(cx, |pane, cx| {
                        pane.activate_item(existing_view_idx, true, true, window, cx);
                    });
                } else {
                    let view = Self::create_markdown_view(workspace, editor.clone(), window, cx);
                    pane.update(cx, |pane, cx| {
                        pane.add_item(Box::new(view.clone()), false, false, None, window, cx)
                    });
                }
                editor.focus_handle(cx).focus(window, cx);
                cx.notify();
            }
        });

        workspace.register_action(move |workspace, _: &OpenFollowingPreview, window, cx| {
            if let Some(editor) = Self::resolve_active_item_as_markdown_editor(workspace, cx) {
                // Check if there's already a following preview
                let existing_follow_view_idx = {
                    let active_pane = workspace.active_pane().read(cx);
                    active_pane
                        .items_of_type::<MarkdownPreviewView>()
                        .find(|view| view.read(cx).mode == MarkdownPreviewMode::Follow)
                        .and_then(|view| active_pane.index_for_item(&view))
                };

                if let Some(existing_follow_view_idx) = existing_follow_view_idx {
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.activate_item(existing_follow_view_idx, true, true, window, cx);
                    });
                } else {
                    let view = Self::create_following_markdown_view(workspace, editor, window, cx);
                    workspace.active_pane().update(cx, |pane, cx| {
                        pane.add_item(Box::new(view.clone()), true, true, None, window, cx)
                    });
                }
                cx.notify();
            }
        });
    }

    fn find_existing_independent_preview_item_idx(pane: &Pane, editor: &Entity<Editor>, cx: &App) -> Option<usize> {
        pane.items_of_type::<MarkdownPreviewView>()
            .find(|view| {
                let view_read = view.read(cx);
                // Only look for independent (Default mode) previews, not Follow previews
                view_read.mode == MarkdownPreviewMode::Default
                    && view_read
                        .active_editor
                        .as_ref()
                        .is_some_and(|active_editor| active_editor.editor == *editor)
            })
            .and_then(|view| pane.index_for_item(&view))
    }

    pub fn resolve_active_item_as_markdown_editor(
        workspace: &Workspace,
        cx: &mut Context<Workspace>,
    ) -> Option<Entity<Editor>> {
        if let Some(editor) = workspace.active_item(cx).and_then(|item| item.act_as::<Editor>(cx))
            && Self::is_markdown_file(&editor, cx)
        {
            return Some(editor);
        }
        None
    }

    fn create_markdown_view(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<MarkdownPreviewView> {
        let language_registry = workspace.project().read(cx).languages().clone();
        let workspace_handle = workspace.weak_handle();
        MarkdownPreviewView::new(
            MarkdownPreviewMode::Default,
            editor,
            workspace_handle,
            language_registry,
            window,
            cx,
        )
    }

    fn create_following_markdown_view(
        workspace: &mut Workspace,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<MarkdownPreviewView> {
        let language_registry = workspace.project().read(cx).languages().clone();
        let workspace_handle = workspace.weak_handle();
        MarkdownPreviewView::new(
            MarkdownPreviewMode::Follow,
            editor,
            workspace_handle,
            language_registry,
            window,
            cx,
        )
    }

    pub fn new(
        mode: MarkdownPreviewMode,
        active_editor: Entity<Editor>,
        workspace: WeakEntity<Workspace>,
        language_registry: Arc<LanguageRegistry>,
        window: &mut Window,
        cx: &mut Context<Workspace>,
    ) -> Entity<Self> {
        cx.new(|cx| {
            let list_state = ListState::new(0, gpui::ListAlignment::Top, px(1000.));

            let mut this = Self {
                selected_block: 0,
                active_editor: None,
                focus_handle: cx.focus_handle(),
                workspace: workspace.clone(),
                contents: None,
                source_text: None,
                list_state,
                language_registry,
                mermaid_state: Default::default(),
                parsing_markdown_task: None,
                image_cache: RetainAllImageCache::new(cx),
                mode,
            };

            this.set_editor(active_editor, window, cx);

            if mode == MarkdownPreviewMode::Follow {
                if let Some(workspace) = &workspace.upgrade() {
                    cx.observe_in(workspace, window, |this, workspace, window, cx| {
                        let item = workspace.read(cx).active_item(cx);
                        this.workspace_updated(item, window, cx);
                    })
                    .detach();
                } else {
                    log::error!("Failed to listen to workspace updates");
                }
            }

            this
        })
    }

    fn workspace_updated(
        &mut self,
        active_item: Option<Box<dyn ItemHandle>>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(item) = active_item
            && item.item_id() != cx.entity_id()
            && let Some(editor) = item.act_as::<Editor>(cx)
            && Self::is_markdown_file(&editor, cx)
        {
            self.set_editor(editor, window, cx);
        }
    }

    pub fn is_markdown_file<V>(editor: &Entity<Editor>, cx: &mut Context<V>) -> bool {
        let buffer = editor.read(cx).buffer().read(cx);
        if let Some(buffer) = buffer.as_singleton()
            && let Some(language) = buffer.read(cx).language()
        {
            return language.name() == "Markdown".into();
        }
        false
    }

    fn set_editor(&mut self, editor: Entity<Editor>, window: &mut Window, cx: &mut Context<Self>) {
        if let Some(active) = &self.active_editor
            && active.editor == editor
        {
            return;
        }

        let subscription = cx.subscribe_in(&editor, window, |this, editor, event: &EditorEvent, window, cx| {
            match event {
                EditorEvent::Edited { .. }
                | EditorEvent::BufferEdited
                | EditorEvent::DirtyChanged
                | EditorEvent::ExcerptsEdited { .. } => {
                    this.parse_markdown_from_active_editor(true, window, cx);
                }
                EditorEvent::SelectionsChanged { .. } => {
                    let selection_range = editor.update(cx, |editor, cx| {
                        editor
                            .selections
                            .last::<MultiBufferOffset>(&editor.display_snapshot(cx))
                            .range()
                    });
                    this.selected_block = this.get_block_index_under_cursor(selection_range);
                    this.list_state.scroll_to_reveal_item(this.selected_block);
                    cx.notify();
                }
                _ => {}
            };
        });

        self.active_editor = Some(EditorState {
            editor: editor.clone(),
            _subscription: subscription,
        });

        self.parsing_markdown_task = None;

        let (source_text, file_location) = {
            let editor = editor.read(cx);
            let source_text = editor.buffer().read(cx).snapshot(cx).text();
            let file_location = Self::get_folder_for_active_editor(editor, cx);
            (source_text, file_location)
        };
        let initial_contents = parse_markdown_sync(&source_text, file_location);
        let needs_highlighting = initial_contents.has_highlighted_code_blocks();
        let markdown_blocks_count = initial_contents.children.len();
        self.mermaid_state.update(&initial_contents, cx);
        self.contents = Some(initial_contents);
        self.source_text = Some(source_text);
        let old_count = self.list_state.item_count();
        self.list_state.splice(0..old_count, markdown_blocks_count);

        if needs_highlighting {
            self.parse_markdown_from_active_editor(false, window, cx);
        }
        cx.notify();
    }

    fn parse_markdown_from_active_editor(
        &mut self,
        wait_for_debounce: bool,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if let Some(state) = &self.active_editor {
            // if there is already a task to update the ui and the current task is also debounced (not high priority), do nothing
            if wait_for_debounce && self.parsing_markdown_task.is_some() {
                return;
            }
            self.parsing_markdown_task =
                Some(self.parse_markdown_in_background(wait_for_debounce, state.editor.clone(), window, cx));
        }
    }

    fn parse_markdown_in_background(
        &mut self,
        wait_for_debounce: bool,
        editor: Entity<Editor>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> Task<Result<()>> {
        let language_registry = self.language_registry.clone();

        cx.spawn_in(window, async move |view, cx| {
            if wait_for_debounce {
                // Wait for the user to stop typing
                cx.background_executor().timer(REPARSE_DEBOUNCE).await;
            }

            let (contents, file_location) = view.update(cx, |_, cx| {
                let editor = editor.read(cx);
                let contents = editor.buffer().read(cx).snapshot(cx).text();
                let file_location = MarkdownPreviewView::get_folder_for_active_editor(editor, cx);
                (contents, file_location)
            })?;

            let source_text = contents.clone();
            let parsing_task =
                cx.background_spawn(
                    async move { parse_markdown(&contents, file_location, Some(language_registry)).await },
                );
            let contents = parsing_task.await;

            view.update(cx, move |view, cx| {
                view.mermaid_state.update(&contents, cx);
                let markdown_blocks_count = contents.children.len();
                let is_same_source = view.source_text.as_deref() == Some(source_text.as_str());
                let old_count = view.list_state.item_count();
                let scroll_top = view.list_state.logical_scroll_top();
                view.contents = Some(contents);
                view.source_text = Some(source_text);
                if is_same_source {
                    // Highlight-only refresh for the exact same document snapshot.
                } else if old_count == 0 {
                    view.list_state.splice(0..0, markdown_blocks_count);
                } else if old_count == markdown_blocks_count {
                    view.list_state.splice(0..old_count, markdown_blocks_count);
                    view.list_state.scroll_to(scroll_top);
                } else {
                    view.list_state.reset(markdown_blocks_count);
                    view.list_state.scroll_to(scroll_top);
                }
                view.parsing_markdown_task = None;
                cx.notify();
            })
        })
    }

    fn move_cursor_to_block(&self, window: &mut Window, cx: &mut Context<Self>, selection: Range<MultiBufferOffset>) {
        if let Some(state) = &self.active_editor {
            state.editor.update(cx, |editor, cx| {
                editor.change_selections(
                    SelectionEffects::scroll(Autoscroll::center()),
                    window,
                    cx,
                    |selections| selections.select_ranges(vec![selection]),
                );
                window.focus(&editor.focus_handle(cx), cx);
            });
        }
    }

    /// The absolute path of the file that is currently being previewed.
    fn get_folder_for_active_editor(editor: &Editor, cx: &App) -> Option<PathBuf> {
        if let Some(file) = editor.file_at(MultiBufferOffset(0), cx) {
            if let Some(file) = file.as_local() {
                file.abs_path(cx).parent().map(|p| p.to_path_buf())
            } else {
                None
            }
        } else {
            None
        }
    }

    fn get_block_index_under_cursor(&self, selection_range: Range<MultiBufferOffset>) -> usize {
        let mut block_index = None;
        let cursor = selection_range.start.0;

        let mut last_end = 0;
        if let Some(content) = &self.contents {
            for (i, block) in content.children.iter().enumerate() {
                let Some(Range { start, end }) = block.source_range() else {
                    continue;
                };

                // Check if the cursor is between the last block and the current block
                if last_end <= cursor && cursor < start {
                    block_index = Some(i.saturating_sub(1));
                    break;
                }

                if start <= cursor && end >= cursor {
                    block_index = Some(i);
                    break;
                }
                last_end = end;
            }

            if block_index.is_none() && last_end < cursor {
                block_index = Some(content.children.len().saturating_sub(1));
            }
        }

        block_index.unwrap_or_default()
    }

    fn should_apply_padding_between(
        current_block: &ParsedMarkdownElement,
        next_block: Option<&ParsedMarkdownElement>,
    ) -> bool {
        !(current_block.is_list_item() && next_block.map(|b| b.is_list_item()).unwrap_or(false))
    }

    fn scroll_page_up(&mut self, _: &ScrollPageUp, _window: &mut Window, cx: &mut Context<Self>) {
        let viewport_height = self.list_state.viewport_bounds().size.height;
        if viewport_height.is_zero() {
            return;
        }

        self.list_state.scroll_by(-viewport_height);
        cx.notify();
    }

    fn scroll_page_down(&mut self, _: &ScrollPageDown, _window: &mut Window, cx: &mut Context<Self>) {
        let viewport_height = self.list_state.viewport_bounds().size.height;
        if viewport_height.is_zero() {
            return;
        }

        self.list_state.scroll_by(viewport_height);
        cx.notify();
    }

    fn scroll_up(&mut self, _: &ScrollUp, window: &mut Window, cx: &mut Context<Self>) {
        let scroll_top = self.list_state.logical_scroll_top();
        if let Some(bounds) = self.list_state.bounds_for_item(scroll_top.item_ix) {
            let item_height = bounds.size.height;
            // Scroll no more than the rough equivalent of a large headline
            let max_height = window.rem_size() * 2;
            let scroll_height = min(item_height, max_height);
            self.list_state.scroll_by(-scroll_height);
        }
        cx.notify();
    }

    fn scroll_down(&mut self, _: &ScrollDown, window: &mut Window, cx: &mut Context<Self>) {
        let scroll_top = self.list_state.logical_scroll_top();
        if let Some(bounds) = self.list_state.bounds_for_item(scroll_top.item_ix) {
            let item_height = bounds.size.height;
            // Scroll no more than the rough equivalent of a large headline
            let max_height = window.rem_size() * 2;
            let scroll_height = min(item_height, max_height);
            self.list_state.scroll_by(scroll_height);
        }
        cx.notify();
    }

    fn scroll_up_by_item(&mut self, _: &ScrollUpByItem, _window: &mut Window, cx: &mut Context<Self>) {
        let scroll_top = self.list_state.logical_scroll_top();
        if let Some(bounds) = self.list_state.bounds_for_item(scroll_top.item_ix) {
            self.list_state.scroll_by(-bounds.size.height);
        }
        cx.notify();
    }

    fn scroll_down_by_item(&mut self, _: &ScrollDownByItem, _window: &mut Window, cx: &mut Context<Self>) {
        let scroll_top = self.list_state.logical_scroll_top();
        if let Some(bounds) = self.list_state.bounds_for_item(scroll_top.item_ix) {
            self.list_state.scroll_by(bounds.size.height);
        }
        cx.notify();
    }

    fn scroll_to_top(&mut self, _: &ScrollToTop, _window: &mut Window, cx: &mut Context<Self>) {
        self.list_state.scroll_to(ListOffset {
            item_ix: 0,
            offset_in_item: px(0.),
        });
        cx.notify();
    }

    fn scroll_to_bottom(&mut self, _: &ScrollToBottom, _window: &mut Window, cx: &mut Context<Self>) {
        let count = self.list_state.item_count();
        if count > 0 {
            self.list_state.scroll_to(ListOffset {
                item_ix: count - 1,
                offset_in_item: px(0.),
            });
        }
        cx.notify();
    }

    fn scroll_to_heading(&mut self, id: &str, _window: &mut Window, _cx: &mut Context<Self>) {
        if let Some(contents) = &self.contents {
            let id = &id[1..];
            // Fid index of header that matches the ID
            if let Some((idx, _)) = contents.children.iter().enumerate().find(|(_, child)| match child {
                ParsedMarkdownElement::Heading(ParsedMarkdownHeading { contents, .. }) => {
                    contents.iter().any(|content| match content {
                        MarkdownParagraphChunk::Text(ParsedMarkdownText { contents, .. }) => {
                            contents.to_lowercase().replace(" ", "-").contains(id)
                        }
                        _ => false,
                    })
                }
                _ => false,
            }) {
                self.list_state.scroll_to_reveal_item(idx);
            }
        }
    }
}

impl Focusable for MarkdownPreviewView {
    fn focus_handle(&self, _: &App) -> gpui::FocusHandle {
        self.focus_handle.clone()
    }
}

impl EventEmitter<()> for MarkdownPreviewView {}

impl Item for MarkdownPreviewView {
    type Event = ();

    fn tab_icon(&self, _window: &Window, _cx: &App) -> Option<Icon> {
        Some(Icon::new(IconName::FileDoc))
    }

    fn tab_content_text(&self, _detail: usize, cx: &App) -> SharedString {
        self.active_editor
            .as_ref()
            .and_then(|editor_state| {
                let buffer = editor_state.editor.read(cx).buffer().read(cx);
                let buffer = buffer.as_singleton()?;
                let file = buffer.read(cx).file()?;
                let local_file = file.as_local()?;
                local_file
                    .abs_path(cx)
                    .file_name()
                    .map(|name| format!("プレビュー: {}", name.to_string_lossy()).into())
            })
            .unwrap_or_else(|| SharedString::from("Markdown プレビュー"))
    }

    fn to_item_events(_event: &Self::Event, _f: impl FnMut(workspace::item::ItemEvent)) {}
}

impl Render for MarkdownPreviewView {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let buffer_size = ThemeSettings::get_global(cx).buffer_font_size(cx);
        let buffer_line_height = ThemeSettings::get_global(cx).buffer_line_height;

        v_flex()
            .image_cache(self.image_cache.clone())
            .id("MarkdownPreview")
            .key_context("MarkdownPreview")
            .track_focus(&self.focus_handle(cx))
            .on_action(cx.listener(MarkdownPreviewView::scroll_page_up))
            .on_action(cx.listener(MarkdownPreviewView::scroll_page_down))
            .on_action(cx.listener(MarkdownPreviewView::scroll_up))
            .on_action(cx.listener(MarkdownPreviewView::scroll_down))
            .on_action(cx.listener(MarkdownPreviewView::scroll_up_by_item))
            .on_action(cx.listener(MarkdownPreviewView::scroll_down_by_item))
            .on_action(cx.listener(MarkdownPreviewView::scroll_to_top))
            .on_action(cx.listener(MarkdownPreviewView::scroll_to_bottom))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .p_4()
            .text_size(buffer_size)
            .line_height(relative(buffer_line_height.value()))
            .child(div().flex_grow().map(|this| {
                this.child(
                    list(
                        self.list_state.clone(),
                        cx.processor(|this, ix, window, cx| {
                            let Some(contents) = &this.contents else {
                                return div().into_any();
                            };

                            let mut render_cx =
                                RenderContext::new(Some(this.workspace.clone()), &this.mermaid_state, window, cx)
                                    .with_fragment_jump_callback(cx.listener(move |this, id: &str, window, cx| {
                                        this.scroll_to_heading(id, window, cx);
                                        cx.notify();
                                    }))
                                    .with_checkbox_clicked_callback(cx.listener(
                                        move |this, e: &CheckboxClickedEvent, window, cx| {
                                            if let Some(editor) = this.active_editor.as_ref().map(|s| s.editor.clone())
                                            {
                                                editor.update(cx, |editor, cx| {
                                                    let task_marker = if e.checked() { "[x]" } else { "[ ]" };

                                                    editor.edit(
                                                        [(
                                                            MultiBufferOffset(e.source_range().start)
                                                                ..MultiBufferOffset(e.source_range().end),
                                                            task_marker,
                                                        )],
                                                        cx,
                                                    );
                                                });
                                                this.parse_markdown_from_active_editor(false, window, cx);
                                                cx.notify();
                                            }
                                        },
                                    ));

                            let block = contents.children.get(ix).unwrap();
                            let rendered_block = render_markdown_block(block, &mut render_cx, window, cx);

                            let should_apply_padding =
                                Self::should_apply_padding_between(block, contents.children.get(ix + 1));

                            let selected_block = this.selected_block;
                            let scaled_rems = render_cx.scaled_rems(1.0);
                            div()
                                .id(ix)
                                .when(should_apply_padding, |this| this.pb(render_cx.scaled_rems(0.75)))
                                .group("markdown-block")
                                .on_click(cx.listener(move |this, event: &ClickEvent, window, cx| {
                                    if event.click_count() == 2
                                        && let Some(source_range) = this
                                            .contents
                                            .as_ref()
                                            .and_then(|c| c.children.get(ix))
                                            .and_then(|block: &ParsedMarkdownElement| block.source_range())
                                    {
                                        this.move_cursor_to_block(
                                            window,
                                            cx,
                                            MultiBufferOffset(source_range.start)
                                                ..MultiBufferOffset(source_range.start),
                                        );
                                    }
                                }))
                                .map(move |container| {
                                    let indicator = div()
                                        .h_full()
                                        .w(px(4.0))
                                        .when(ix == selected_block, |this| this.bg(cx.theme().colors().border))
                                        .group_hover("markdown-block", |s| {
                                            if ix == selected_block {
                                                s
                                            } else {
                                                s.bg(cx.theme().colors().border_variant)
                                            }
                                        })
                                        .rounded_xs();

                                    container.child(
                                        div()
                                            .relative()
                                            .child(div().pl(scaled_rems).child(rendered_block))
                                            .child(indicator.absolute().left_0().top_0()),
                                    )
                                })
                                .into_any()
                        }),
                    )
                    .size_full(),
                )
            }))
            .vertical_scrollbar_for(&self.list_state, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        ListAlignment, Modifiers, MouseButton, ScrollDelta, ScrollWheelEvent, TestAppContext, VisualTestContext, point,
        px, size,
    };
    use settings::SettingsStore;
    use std::cell::{Cell, RefCell};
    use std::rc::Rc;

    const PREVIEW_WIDTH: f32 = 800.;
    const PREVIEW_HEIGHT: f32 = 400.;
    const ITEM_HEIGHT: f32 = 100.;
    const ITEM_COUNT: usize = 40;

    fn init_test(cx: &mut TestAppContext) {
        cx.update(|cx| {
            let settings = SettingsStore::test(cx);
            cx.set_global(settings);
            theme::init(theme::LoadThemes::JustBase, cx);
        });
    }

    #[derive(Clone)]
    struct RenderedItems {
        indices: Rc<RefCell<Vec<usize>>>,
        render_count: Rc<Cell<usize>>,
    }

    impl RenderedItems {
        fn new() -> Self {
            Self {
                indices: Rc::new(RefCell::new(Vec::new())),
                render_count: Rc::new(Cell::new(0)),
            }
        }

        fn begin_render(&self) {
            self.indices.borrow_mut().clear();
            self.render_count.set(self.render_count.get() + 1);
        }

        fn record(&self, ix: usize) {
            self.indices.borrow_mut().push(ix);
        }

        fn indices(&self) -> Vec<usize> {
            self.indices.borrow().clone()
        }

        fn render_count(&self) -> usize {
            self.render_count.get()
        }
    }

    struct TestMarkdownPreviewLayout {
        list_state: ListState,
        rendered_items: RenderedItems,
        table: Option<Rc<ParsedMarkdown>>,
    }

    impl Render for TestMarkdownPreviewLayout {
        fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
            // Mirrors MarkdownPreviewView::render's container layout.
            self.rendered_items.begin_render();
            let rendered_items = self.rendered_items.clone();
            let table = self.table.clone();
            v_flex()
                .id("MarkdownPreview")
                .size_full()
                .p_4()
                .child(div().flex_grow().map(|this| {
                    this.child(
                        list(self.list_state.clone(), move |ix, window, cx| {
                            rendered_items.record(ix);
                            if ix == 0
                                && let Some(table) = table.as_ref()
                            {
                                let mermaid_state = MermaidState::default();
                                let mut render_cx = RenderContext::new(None, &mermaid_state, window, cx);
                                div()
                                    .id(ix)
                                    .child(div().relative().child(
                                        div().pl(render_cx.scaled_rems(1.0)).child(render_markdown_block(
                                            &table.children[0],
                                            &mut render_cx,
                                            window,
                                            cx,
                                        )),
                                    ))
                                    .into_any()
                            } else {
                                div().h(px(ITEM_HEIGHT)).w_full().into_any()
                            }
                        })
                        .size_full(),
                    )
                }))
                .vertical_scrollbar_for(&self.list_state, window, cx)
        }
    }

    fn run_layout_test(cx: &mut TestAppContext, test: impl FnOnce(&mut VisualTestContext, ListState, RenderedItems)) {
        init_test(cx);
        let state = ListState::new(ITEM_COUNT, ListAlignment::Top, px(1000.));
        let rendered_items = RenderedItems::new();
        let state_for_view = state.clone();
        let rendered_items_for_view = rendered_items.clone();
        let (_view, cx) = cx.add_window_view(move |_, _| TestMarkdownPreviewLayout {
            list_state: state_for_view,
            rendered_items: rendered_items_for_view,
            table: None,
        });
        cx.simulate_resize(size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)));
        cx.run_until_parked();
        test(cx, state, rendered_items);
    }

    fn wide_table_markdown() -> String {
        let column_count = 100;
        let row_count = 2;
        let mut markdown = String::new();
        for col in 0..column_count {
            markdown.push_str(&format!(
                "| WideTableColumnHeader{col:02}AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA "
            ));
        }
        markdown.push_str("|\n");
        for _ in 0..column_count {
            markdown.push_str("| --- ");
        }
        markdown.push_str("|\n");
        for row in 0..row_count {
            for col in 0..column_count {
                markdown.push_str(&format!("| Cell{row:02}Col{col:02}BBBBBBBBBBBBBBBBBBBBBBBBBBBBBBBB "));
            }
            markdown.push_str("|\n");
        }
        markdown
    }

    #[gpui::test]
    fn test_preview_layout_viewport_and_scroll_range(cx: &mut TestAppContext) {
        run_layout_test(cx, |_cx, state, rendered_items| {
            let viewport = state.viewport_bounds();
            assert!(
                viewport.size.height > px(0.),
                "expected positive list viewport height, got {:?}",
                viewport
            );
            assert!(
                viewport.size.height <= px(PREVIEW_HEIGHT),
                "expected list viewport height to be bounded by the {}px preview viewport, got {:?}",
                PREVIEW_HEIGHT,
                viewport
            );
            assert!(
                state.max_offset_for_scrollbar().height > px(0.),
                "expected scrollable content, got max offset {:?}",
                state.max_offset_for_scrollbar()
            );
            let rendered = rendered_items.indices();
            assert!(
                rendered.contains(&0),
                "expected the initial frame to render the first item, got {rendered:?}"
            );
        });
    }

    #[gpui::test]
    fn test_preview_scroll_wheel_lines_with_smooth_scroll_disabled(cx: &mut TestAppContext) {
        run_layout_test(cx, |cx, state, rendered_items| {
            assert!(state.max_offset_for_scrollbar().height > px(0.));
            assert_eq!(state.logical_scroll_top().item_ix, 0);

            let position = point(px(100.), px(100.));
            cx.simulate_mouse_move(position, None, Modifiers::default());
            cx.run_until_parked();
            let render_count_before = rendered_items.render_count();

            cx.simulate_event(ScrollWheelEvent {
                position,
                delta: ScrollDelta::Lines(point(0., -3.)),
                ..Default::default()
            });
            cx.run_until_parked();

            let offset = state.logical_scroll_top();
            assert!(
                offset.item_ix > 0 || offset.offset_in_item > px(0.),
                "expected list to scroll down, got {offset:?}"
            );
            assert!(
                state.scroll_px_offset_for_scrollbar().y < px(0.),
                "expected scrollbar offset to move down, got {:?}",
                state.scroll_px_offset_for_scrollbar()
            );
            assert!(
                rendered_items.render_count() > render_count_before,
                "expected the real window to automatically redraw after wheel scrolling"
            );
            let rendered = rendered_items.indices();
            assert!(!rendered.is_empty(), "expected the redrawn view to render list items");
        });
    }

    #[gpui::test]
    fn test_preview_scroll_wheel_pixels(cx: &mut TestAppContext) {
        run_layout_test(cx, |cx, state, rendered_items| {
            assert!(state.max_offset_for_scrollbar().height > px(0.));
            assert_eq!(state.logical_scroll_top().item_ix, 0);

            let position = point(px(100.), px(100.));
            cx.simulate_mouse_move(position, None, Modifiers::default());
            cx.run_until_parked();
            let render_count_before = rendered_items.render_count();

            cx.simulate_event(ScrollWheelEvent {
                position,
                delta: ScrollDelta::Pixels(point(px(0.), px(-100.))),
                ..Default::default()
            });
            cx.run_until_parked();

            let offset = state.logical_scroll_top();
            assert!(
                offset.item_ix > 0 || offset.offset_in_item > px(0.),
                "expected list to scroll down, got {offset:?}"
            );
            assert!(
                state.scroll_px_offset_for_scrollbar().y < px(0.),
                "expected scrollbar offset to move down, got {:?}",
                state.scroll_px_offset_for_scrollbar()
            );
            assert!(
                rendered_items.render_count() > render_count_before,
                "expected the real window to automatically redraw after precise scroll"
            );
            assert!(
                !rendered_items.indices().is_empty(),
                "expected the redrawn view to render list items"
            );
        });
    }

    #[gpui::test]
    fn test_preview_scrollbar_thumb_drag(cx: &mut TestAppContext) {
        run_layout_test(cx, |cx, state, rendered_items| {
            assert!(state.viewport_bounds().size.height <= px(PREVIEW_HEIGHT));
            assert!(state.max_offset_for_scrollbar().height > px(0.));
            assert_eq!(state.logical_scroll_top().item_ix, 0);
            assert!(
                rendered_items.indices().contains(&0),
                "expected the first item to be rendered initially"
            );

            let thumb_x = px(PREVIEW_WIDTH - 8.);
            let drag_start = point(thumb_x, px(30.));
            let drag_end = point(thumb_x, px(300.));
            let modifiers = Modifiers::default();

            cx.simulate_mouse_move(drag_start, None, modifiers);
            cx.run_until_parked();
            cx.simulate_mouse_down(drag_start, MouseButton::Left, modifiers);
            cx.run_until_parked();
            let render_count_before_drag = rendered_items.render_count();
            cx.simulate_mouse_move(drag_end, MouseButton::Left, modifiers);
            cx.run_until_parked();
            cx.simulate_mouse_up(drag_end, MouseButton::Left, modifiers);
            cx.run_until_parked();

            let offset = state.logical_scroll_top();
            assert!(
                offset.item_ix > 0 || offset.offset_in_item > px(0.),
                "expected scrollbar drag to scroll the list down, got {offset:?}"
            );
            let dragged_offset = state.scroll_px_offset_for_scrollbar();
            assert!(
                dragged_offset.y < px(0.),
                "expected scrollbar offset to move down after drag, got {dragged_offset:?}"
            );

            // No manual draw: the real window lifecycle must redraw on its own.
            assert!(
                rendered_items.render_count() > render_count_before_drag,
                "expected the real window to automatically redraw the preview during scrollbar drag"
            );
            let rendered = rendered_items.indices();
            let expected_item_ix = offset.item_ix;
            assert!(
                expected_item_ix > 0,
                "expected the drag to move past the first item, got {offset:?}"
            );
            assert!(
                rendered.contains(&expected_item_ix),
                "expected rendered items {rendered:?} to include the scrolled-to item {expected_item_ix}"
            );
            assert!(
                !rendered.contains(&0),
                "expected the first item to be scrolled out of the rendered range after dragging, got {rendered:?}"
            );
        });
    }

    #[gpui::test]
    async fn test_markdown_table_vertical_wheel_scrolls_preview_not_table(cx: &mut TestAppContext) {
        init_test(cx);
        let parsed = Rc::new(parse_markdown(&wide_table_markdown(), None, None).await);
        assert!(
            matches!(parsed.children.first(), Some(ParsedMarkdownElement::Table(_))),
            "expected the test markdown to parse as a table"
        );

        let state = ListState::new(ITEM_COUNT, ListAlignment::Top, px(1000.));
        let state_for_view = state.clone();
        let (_view, cx) = cx.add_window_view(move |_, _| TestMarkdownPreviewLayout {
            list_state: state_for_view,
            rendered_items: RenderedItems::new(),
            table: Some(parsed),
        });
        cx.simulate_resize(size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)));
        cx.run_until_parked();

        let first_cell_before = cx
            .debug_bounds("markdown-table-first-cell")
            .expect("expected the table's first cell to be rendered");
        let table_position = point(
            first_cell_before.origin.x + px(100.),
            first_cell_before.origin.y + px(200.),
        );
        cx.simulate_mouse_move(table_position, None, Modifiers::default());
        cx.run_until_parked();

        cx.simulate_event(ScrollWheelEvent {
            position: table_position,
            delta: ScrollDelta::Lines(point(0., -3.)),
            ..Default::default()
        });
        cx.run_until_parked();

        let offset = state.logical_scroll_top();
        assert!(
            offset.item_ix > 0 || offset.offset_in_item > px(0.),
            "expected vertical wheel over the table to scroll the outer preview list, got {offset:?}"
        );
        let first_cell_after_vertical = cx
            .debug_bounds("markdown-table-first-cell")
            .expect("expected the table's first cell to stay rendered");
        assert_eq!(
            first_cell_after_vertical.origin.x, first_cell_before.origin.x,
            "expected vertical wheel over the table not to scroll the table horizontally"
        );

        cx.simulate_event(ScrollWheelEvent {
            position: table_position,
            delta: ScrollDelta::Pixels(point(px(-50.), px(0.))),
            ..Default::default()
        });
        cx.run_until_parked();

        let first_cell_after_horizontal = cx
            .debug_bounds("markdown-table-first-cell")
            .expect("expected the table's first cell to stay rendered");
        assert!(
            first_cell_after_horizontal.origin.x < first_cell_before.origin.x,
            "expected horizontal wheel over the table to scroll it horizontally, before={first_cell_before:?}, after={first_cell_after_horizontal:?}"
        );
    }

    fn markdown_language() -> Arc<language::Language> {
        Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "Markdown".into(),
                ..Default::default()
            },
            None,
        ))
    }

    fn rust_language() -> Arc<language::Language> {
        Arc::new(language::Language::new(
            language::LanguageConfig {
                name: "Rust".into(),
                matcher: language::LanguageMatcher {
                    path_suffixes: vec!["rs".into()],
                    ..Default::default()
                },
                ..Default::default()
            },
            None,
        ))
    }

    fn markdown_with_paragraphs(count: usize) -> String {
        let mut markdown = String::new();
        for i in 0..count {
            markdown.push_str(&format!(
                "# Heading {i}\n\nParagraph {i} with enough text to render a block.\n\n"
            ));
        }
        markdown
    }

    fn has_code_block_highlights(parsed: &ParsedMarkdown) -> bool {
        parsed.children.iter().any(|element| {
            matches!(
                element,
                ParsedMarkdownElement::CodeBlock(code_block) if code_block.highlights.is_some()
            )
        })
    }

    struct PreviewHost {
        preview: Entity<MarkdownPreviewView>,
    }

    impl Render for PreviewHost {
        fn render(&mut self, _window: &mut Window, _cx: &mut Context<Self>) -> impl IntoElement {
            self.preview.clone().into_any_element()
        }
    }

    async fn build_preview_view(
        cx: &mut TestAppContext,
        markdown: &str,
        language_registry: Arc<LanguageRegistry>,
    ) -> (Entity<MarkdownPreviewView>, VisualTestContext) {
        let fs = fs::FakeFs::new(cx.executor());
        let project = project::Project::test(fs, [], cx).await;
        let window = cx.add_window(|window, cx| Workspace::test_new(project, window, cx));
        let mut visual = VisualTestContext::from_window(*window, cx);
        let workspace = window.root(&mut visual).unwrap();
        let buffer = visual.update(|_, cx| {
            cx.new(|cx| language::Buffer::local(markdown.to_string(), cx).with_language(markdown_language(), cx))
        });
        let editor = window.build_entity(&mut visual, |window, cx| Editor::for_buffer(buffer, None, window, cx));
        let preview = workspace.update_in(&mut visual, |workspace, window, cx| {
            MarkdownPreviewView::new(
                MarkdownPreviewMode::Default,
                editor.clone(),
                workspace.weak_handle(),
                language_registry,
                window,
                cx,
            )
        });
        visual.update(|window, cx| {
            window.replace_root(cx, |_, _| PreviewHost {
                preview: preview.clone(),
            });
        });
        (preview, visual)
    }

    #[gpui::test]
    async fn test_sync_initial_preview_populates_list_and_scrolls_on_frame_zero(cx: &mut TestAppContext) {
        init_test(cx);
        let markdown = markdown_with_paragraphs(30);
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let (preview, mut visual) = build_preview_view(cx, &markdown, language_registry).await;

        let (has_contents, item_count, has_parsing_task) = preview.read_with(&visual, |view, _| {
            (
                view.contents.is_some(),
                view.list_state.item_count(),
                view.parsing_markdown_task.is_some(),
            )
        });
        assert!(has_contents, "expected contents to be populated synchronously");
        assert!(
            item_count > 0,
            "expected list items to be populated synchronously, got {item_count}"
        );
        assert!(
            !has_parsing_task,
            "expected plain markdown not to spawn a background parse task"
        );

        visual.draw(
            point(px(0.), px(0.)),
            size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)),
            |_, _| preview.clone().into_any_element(),
        );

        let (initial_offset, max_offset) = preview.read_with(&visual, |view, _| {
            (
                view.list_state.logical_scroll_top(),
                view.list_state.max_offset_for_scrollbar(),
            )
        });
        assert!(
            max_offset.height > px(0.),
            "expected scrollable content on frame 0, got max offset {max_offset:?}"
        );
        assert_eq!(initial_offset.item_ix, 0);
        assert_eq!(initial_offset.offset_in_item, px(0.));

        let position = point(px(100.), px(100.));
        visual.simulate_mouse_move(position, None, Modifiers::default());
        visual.simulate_event(ScrollWheelEvent {
            position,
            delta: ScrollDelta::Lines(point(0., -3.)),
            ..Default::default()
        });

        let offset = preview.read_with(&visual, |view, _| view.list_state.logical_scroll_top());
        assert!(
            offset.item_ix > 0 || offset.offset_in_item > px(0.),
            "expected an immediate frame-0 wheel event to scroll the preview, got {offset:?}"
        );
    }

    #[gpui::test]
    async fn test_highlight_only_update_does_not_drop_scroll_wheel_event(cx: &mut TestAppContext) {
        init_test(cx);
        let mut markdown = markdown_with_paragraphs(30);
        markdown.push_str("```rust\nfn main() {}\n```\n");
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        language_registry.add(rust_language());
        let (preview, mut visual) = build_preview_view(cx, &markdown, language_registry).await;

        let (has_contents, has_parsing_task, initial_highlights) = preview.read_with(&visual, |view, _| {
            (
                view.contents.is_some(),
                view.parsing_markdown_task.is_some(),
                view.contents.as_ref().is_some_and(has_code_block_highlights),
            )
        });
        assert!(has_contents, "expected contents to be populated synchronously");
        assert!(
            has_parsing_task,
            "expected a background parse task for highlighted code blocks"
        );
        assert!(
            !initial_highlights,
            "expected initial sync contents to omit syntax highlights"
        );

        visual.draw(
            point(px(0.), px(0.)),
            size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)),
            |_, _| preview.clone().into_any_element(),
        );

        let position = point(px(100.), px(100.));
        // Moving the mouse runs the pending background executor, completing the
        // highlight-only refresh before the next paint.
        visual.simulate_mouse_move(position, None, Modifiers::default());

        let (has_parsing_task, highlighted, offset_before) = preview.read_with(&visual, |view, _| {
            (
                view.parsing_markdown_task.is_some(),
                view.contents.as_ref().is_some_and(has_code_block_highlights),
                view.list_state.logical_scroll_top(),
            )
        });
        assert!(!has_parsing_task, "expected the background highlight parse to finish");
        assert!(
            highlighted,
            "expected the highlight-only update to replace the contents"
        );
        assert_eq!(offset_before.item_ix, 0);
        assert_eq!(offset_before.offset_in_item, px(0.));

        visual.simulate_event(ScrollWheelEvent {
            position,
            delta: ScrollDelta::Lines(point(0., -3.)),
            ..Default::default()
        });

        let offset_after = preview.read_with(&visual, |view, _| view.list_state.logical_scroll_top());
        assert!(
            offset_after.item_ix > 0 || offset_after.offset_in_item > px(0.),
            "expected a highlight-only refresh not to drop the next wheel event before paint, got {offset_after:?}"
        );
    }
}
