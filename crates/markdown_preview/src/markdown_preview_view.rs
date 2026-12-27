use std::cell::RefCell;
use std::cmp::min;
use std::collections::HashSet;
use std::rc::Rc;
use std::sync::Arc;
use std::time::Duration;
use std::{ops::Range, path::PathBuf};

use anyhow::Result;
use editor::scroll::Autoscroll;
use editor::{Editor, EditorEvent, MultiBufferOffset, SelectionEffects};
use gpui::{
    App, BorderStyle, Bounds, ClickEvent, ClipboardItem, ContentMask, Context, CursorStyle, DispatchPhase, Edges,
    Element, ElementId, Entity, EventEmitter, FocusHandle, Focusable, GlobalElementId, Hitbox, HitboxBehavior, Hsla,
    InspectorElementId, InteractiveElement, IntoElement, IsZero, LayoutId, List, ListOffset, ListPrepaintState,
    ListState, MouseButton, MouseDownEvent, MouseMoveEvent, MouseUpEvent, ParentElement, Pixels, Point, Render,
    RetainAllImageCache, Styled, Subscription, Task, WeakEntity, Window, list, point, px, quad,
};
use language::LanguageRegistry;
use settings::Settings;
use theme::{ActiveTheme, ThemeSettings};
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
    markdown_renderer::{RenderContext, RenderedTextSegment, extract_block_text_segments, render_markdown_block},
};
use crate::{ScrollDown, ScrollDownByItem, ScrollToBottom, ScrollToTop, ScrollUp, ScrollUpByItem};

const REPARSE_DEBOUNCE: Duration = Duration::from_millis(200);

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct SelectionPoint {
    block_ix: usize,
    segment_ix: usize,
    byte_offset: usize,
}

impl SelectionPoint {
    const START: Self = Self {
        block_ix: 0,
        segment_ix: 0,
        byte_offset: 0,
    };

    fn key(self) -> (usize, usize) {
        (self.block_ix, self.segment_ix)
    }
}

#[derive(Default)]
struct PreviewSelection {
    anchor: Option<SelectionPoint>,
    head: Option<SelectionPoint>,
    dragging: bool,
}

impl PreviewSelection {
    fn clear(&mut self) {
        self.anchor = None;
        self.head = None;
        self.dragging = false;
    }

    fn ordered(&self) -> Option<(SelectionPoint, SelectionPoint)> {
        let anchor = self.anchor?;
        let head = self.head?;
        if anchor <= head {
            Some((anchor, head))
        } else {
            Some((head, anchor))
        }
    }
}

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
    selection: Rc<RefCell<PreviewSelection>>,
    rendered_texts: Rc<RefCell<Vec<RenderedTextSegment>>>,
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
                selection: Rc::new(RefCell::new(PreviewSelection::default())),
                rendered_texts: Rc::new(RefCell::new(Vec::new())),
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

        self.selection.borrow_mut().clear();
        self.rendered_texts.borrow_mut().clear();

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
                if !is_same_source {
                    view.selection.borrow_mut().clear();
                }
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

    fn last_selectable_point(&self) -> Option<SelectionPoint> {
        let contents = self.contents.as_ref()?;
        for (block_ix, block) in contents.children.iter().enumerate().rev() {
            let segments = extract_block_text_segments(block);
            if let Some((segment_ix, text)) = segments.iter().enumerate().next_back() {
                return Some(SelectionPoint {
                    block_ix,
                    segment_ix,
                    byte_offset: text.len(),
                });
            }
        }
        None
    }

    fn selected_text(&self) -> Option<String> {
        let (start, end) = self.selection.borrow().ordered()?;
        if start >= end {
            return None;
        }
        let contents = self.contents.as_ref()?;
        if contents.children.is_empty() {
            return None;
        }

        let start_key = start.key();
        let end_key = end.key();
        let start_block = start.block_ix;
        let end_block = end.block_ix.min(contents.children.len() - 1);
        let mut pieces: Vec<(usize, String)> = Vec::new();

        for block_ix in start_block..=end_block {
            let Some(block) = contents.children.get(block_ix) else {
                continue;
            };
            for (segment_ix, text) in extract_block_text_segments(block).into_iter().enumerate() {
                let key = (block_ix, segment_ix);
                if key < start_key || key > end_key {
                    continue;
                }
                let len = text.len();
                let raw_start = if key == start_key { start.byte_offset } else { 0 };
                let raw_end = if key == end_key { end.byte_offset } else { len };
                let from = floor_char_boundary(&text, raw_start.min(len));
                let to = floor_char_boundary(&text, raw_end.min(len));
                if from < to {
                    pieces.push((block_ix, text[from..to].to_string()));
                }
            }
        }

        if pieces.is_empty() {
            return None;
        }
        let mut result = String::new();
        let mut previous_block = None;
        for (block_ix, piece) in pieces {
            if let Some(previous_block) = previous_block {
                if previous_block == block_ix {
                    result.push('\n');
                } else {
                    result.push_str("\n\n");
                }
            }
            result.push_str(&piece);
            previous_block = Some(block_ix);
        }
        Some(result)
    }

    fn copy(&mut self, _: &markdown::Copy, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(text) = self.selected_text() {
            cx.write_to_clipboard(ClipboardItem::new_string(text));
        }
    }

    fn select_all(&mut self, _: &editor::actions::SelectAll, _window: &mut Window, cx: &mut Context<Self>) {
        if let Some(end) = self.last_selectable_point() {
            let mut selection = self.selection.borrow_mut();
            selection.anchor = Some(SelectionPoint::START);
            selection.head = Some(end);
            selection.dragging = false;
        }
        cx.notify();
    }
}

fn floor_char_boundary(text: &str, index: usize) -> usize {
    let mut index = index.min(text.len());
    while index > 0 && !text.is_char_boundary(index) {
        index -= 1;
    }
    index
}

fn surrounding_line_range(text: &str, byte_index: usize) -> Range<usize> {
    let index = floor_char_boundary(text, byte_index);
    let start = text[..index].rfind('\n').map_or(0, |newline| newline + 1);
    let mut end = text[index..].find('\n').map_or(text.len(), |newline| index + newline);
    if end > start && text.as_bytes()[end - 1] == b'\r' {
        end -= 1;
    }
    start..end
}

fn previous_char_boundary(text: &str, index: usize) -> usize {
    if index == 0 {
        return 0;
    }
    text[..index.min(text.len())]
        .char_indices()
        .next_back()
        .map(|(ix, _)| ix)
        .unwrap_or(0)
}

fn surrounding_word_range(text: &str, byte_index: usize) -> Range<usize> {
    if text.is_empty() {
        return 0..0;
    }
    let mut index = floor_char_boundary(text, byte_index);
    let character = if index < text.len() {
        let character = text[index..].chars().next().unwrap();
        if character.is_whitespace() && index > 0 {
            let previous_start = previous_char_boundary(text, index);
            let previous = text[previous_start..].chars().next().unwrap();
            if !previous.is_whitespace() {
                index = previous_start;
                previous
            } else {
                character
            }
        } else {
            character
        }
    } else {
        let previous_start = previous_char_boundary(text, index);
        if previous_start == index {
            return index..index;
        }
        index = previous_start;
        text[index..].chars().next().unwrap()
    };

    if character.is_whitespace() {
        return index..index + character.len_utf8();
    }

    let mut start = index;
    while start > 0 {
        let previous = previous_char_boundary(text, start);
        let character = text[previous..].chars().next().unwrap();
        if character.is_whitespace() {
            break;
        }
        start = previous;
    }

    let mut end = index + character.len_utf8();
    while end < text.len() {
        let character = text[end..].chars().next().unwrap();
        if character.is_whitespace() {
            break;
        }
        end += character.len_utf8();
    }

    start..end
}

fn hit_test_segment_exact(
    segments: &[RenderedTextSegment],
    position: Point<Pixels>,
) -> Option<(&RenderedTextSegment, usize)> {
    for segment in segments {
        if segment.text.is_empty() {
            continue;
        }
        if segment.layout.bounds().contains(&position) {
            let index = match segment.layout.index_for_position(position) {
                Ok(index) | Err(index) => index,
            };
            return Some((segment, index));
        }
    }
    None
}

fn hit_test_segment_nearest(
    segments: &[RenderedTextSegment],
    position: Point<Pixels>,
) -> Option<(&RenderedTextSegment, usize)> {
    let mut best: Option<(&RenderedTextSegment, (f32, f32, f32))> = None;
    for segment in segments {
        if segment.text.is_empty() {
            continue;
        }
        let bounds = segment.layout.bounds();
        let dx = if position.x < bounds.left() {
            f32::from(bounds.left() - position.x)
        } else if position.x > bounds.right() {
            f32::from(position.x - bounds.right())
        } else {
            0.
        };
        let dy = if position.y < bounds.top() {
            f32::from(bounds.top() - position.y)
        } else if position.y > bounds.bottom() {
            f32::from(position.y - bounds.bottom())
        } else {
            0.
        };
        let score = (dx * dx + dy * dy, dy, dx);
        if best.is_none_or(|(_, best_score)| score < best_score) {
            best = Some((segment, score));
        }
    }

    let (segment, _) = best?;
    let index = match segment.layout.index_for_position(position) {
        Ok(index) | Err(index) => index,
    };
    Some((segment, index))
}

fn filter_visible_segments(
    raw: &[RenderedTextSegment],
    list_state: &ListState,
    viewport: Bounds<Pixels>,
) -> Vec<RenderedTextSegment> {
    let mut seen = HashSet::new();
    let mut filtered = Vec::new();
    for segment in raw.iter().rev() {
        if !seen.insert((segment.block_ix, segment.segment_ix)) {
            continue;
        }
        let Some(item_bounds) = list_state.bounds_for_item(segment.block_ix) else {
            continue;
        };
        if !item_bounds.intersects(&viewport) {
            continue;
        }
        filtered.push(segment.clone());
    }
    filtered.reverse();
    filtered
}

fn paint_segment_selection(
    layout: &gpui::TextLayout,
    start: usize,
    end: usize,
    clip_bounds: Bounds<Pixels>,
    color: Hsla,
    window: &mut Window,
) {
    let Some(start_position) = layout.position_for_index(start) else {
        return;
    };
    let Some(end_position) = layout.position_for_index(end) else {
        return;
    };
    let layout_bounds = layout.bounds();
    let line_height = layout.line_height();
    let clip_bounds = clip_bounds.intersect(&layout_bounds);

    let paint_rect = |window: &mut Window, top_left: Point<Pixels>, bottom_right: Point<Pixels>| {
        let rect = Bounds::from_corners(top_left, bottom_right).intersect(&clip_bounds);
        if rect.size.width > px(0.) && rect.size.height > px(0.) {
            window.paint_quad(quad(
                rect,
                Pixels::ZERO,
                color,
                Edges::default(),
                Hsla::transparent_black(),
                BorderStyle::default(),
            ));
        }
    };

    if start_position.y == end_position.y {
        if end_position.x > start_position.x {
            paint_rect(
                window,
                start_position,
                point(end_position.x, end_position.y + line_height),
            );
        }
    } else if end_position.y > start_position.y {
        paint_rect(
            window,
            start_position,
            point(layout_bounds.right(), start_position.y + line_height),
        );
        if end_position.y > start_position.y + line_height {
            paint_rect(
                window,
                point(layout_bounds.left(), start_position.y + line_height),
                point(layout_bounds.right(), end_position.y),
            );
        }
        paint_rect(
            window,
            point(layout_bounds.left(), end_position.y),
            point(end_position.x, end_position.y + line_height),
        );
    }
}

fn paint_selection_overlay(
    segments: &[RenderedTextSegment],
    start: SelectionPoint,
    end: SelectionPoint,
    clip_bounds: Bounds<Pixels>,
    color: Hsla,
    window: &mut Window,
) {
    if start >= end {
        return;
    }
    let start_key = start.key();
    let end_key = end.key();
    for segment in segments {
        let key = (segment.block_ix, segment.segment_ix);
        if key < start_key || key > end_key {
            continue;
        }
        let text = segment.text.as_ref();
        if text.is_empty() {
            continue;
        }
        let start_offset = if key == start_key { start.byte_offset } else { 0 };
        let end_offset = if key == end_key { end.byte_offset } else { text.len() };
        let from = floor_char_boundary(text, start_offset.min(text.len()));
        let to = floor_char_boundary(text, end_offset.min(text.len()));
        if from >= to {
            continue;
        }
        paint_segment_selection(&segment.layout, from, to, clip_bounds, color, window);
    }
}

struct PreviewSelectionLayer {
    inner: List,
    selection: Rc<RefCell<PreviewSelection>>,
    rendered_texts: Rc<RefCell<Vec<RenderedTextSegment>>>,
    list_state: ListState,
    focus_handle: FocusHandle,
}

struct PreviewSelectionPrepaintState {
    hitbox: Hitbox,
    segment_hitboxes: Vec<Hitbox>,
    segments: Rc<Vec<RenderedTextSegment>>,
    list_prepaint: ListPrepaintState,
    bounds: Bounds<Pixels>,
}

impl IntoElement for PreviewSelectionLayer {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for PreviewSelectionLayer {
    type RequestLayoutState = ();
    type PrepaintState = PreviewSelectionPrepaintState;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        self.inner.request_layout(id, inspector_id, window, cx)
    }

    fn prepaint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        self.rendered_texts.borrow_mut().clear();
        let hitbox = window.insert_hitbox(bounds, HitboxBehavior::Normal);
        let list_prepaint = self
            .inner
            .prepaint(id, inspector_id, bounds, request_layout, window, cx);

        let filtered = {
            let raw = self.rendered_texts.borrow();
            filter_visible_segments(&raw, &self.list_state, bounds)
        };
        *self.rendered_texts.borrow_mut() = filtered.clone();
        let segments = Rc::new(filtered);

        let mut segment_hitboxes = Vec::new();
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            for segment in segments.iter() {
                if segment.text.is_empty() {
                    continue;
                }
                let segment_bounds = segment.layout.bounds().intersect(&bounds);
                if segment_bounds.size.width > px(0.) && segment_bounds.size.height > px(0.) {
                    segment_hitboxes.push(window.insert_hitbox(segment_bounds, HitboxBehavior::Normal));
                }
            }
        });

        PreviewSelectionPrepaintState {
            hitbox,
            segment_hitboxes,
            segments,
            list_prepaint,
            bounds,
        }
    }

    fn paint(
        &mut self,
        id: Option<&GlobalElementId>,
        inspector_id: Option<&InspectorElementId>,
        _bounds: Bounds<Pixels>,
        request_layout: &mut Self::RequestLayoutState,
        prepaint: &mut Self::PrepaintState,
        window: &mut Window,
        cx: &mut App,
    ) {
        for hitbox in &prepaint.segment_hitboxes {
            window.set_cursor_style(CursorStyle::IBeam, hitbox);
        }

        self.inner.paint(
            id,
            inspector_id,
            prepaint.bounds,
            request_layout,
            &mut prepaint.list_prepaint,
            window,
            cx,
        );

        let current_view = window.current_view();
        let segments = prepaint.segments.clone();
        let layer_bounds = prepaint.bounds;

        window.on_mouse_event({
            let selection_state = self.selection.clone();
            let segments = segments.clone();
            let hitbox = prepaint.hitbox.clone();
            let focus_handle = self.focus_handle.clone();
            move |event: &MouseDownEvent, phase, window, cx| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                if !hitbox.is_hovered(window) || event.modifiers.secondary() {
                    return;
                }
                let (anchor, head, stop_propagation) = if event.click_count >= 2 {
                    let Some((segment, index)) = hit_test_segment_exact(&segments, event.position) else {
                        return;
                    };
                    let text = segment.text.as_ref();
                    let index = floor_char_boundary(text, index.min(text.len()));
                    if event.click_count == 2 {
                        let range = surrounding_word_range(text, index);
                        (
                            SelectionPoint {
                                block_ix: segment.block_ix,
                                segment_ix: segment.segment_ix,
                                byte_offset: range.start,
                            },
                            SelectionPoint {
                                block_ix: segment.block_ix,
                                segment_ix: segment.segment_ix,
                                byte_offset: range.end,
                            },
                            true,
                        )
                    } else {
                        let range = surrounding_line_range(text, index);
                        (
                            SelectionPoint {
                                block_ix: segment.block_ix,
                                segment_ix: segment.segment_ix,
                                byte_offset: range.start,
                            },
                            SelectionPoint {
                                block_ix: segment.block_ix,
                                segment_ix: segment.segment_ix,
                                byte_offset: range.end,
                            },
                            true,
                        )
                    }
                } else {
                    let Some((segment, index)) = hit_test_segment_nearest(&segments, event.position) else {
                        return;
                    };
                    let text = segment.text.as_ref();
                    let byte_offset = floor_char_boundary(text, index.min(text.len()));
                    let point = SelectionPoint {
                        block_ix: segment.block_ix,
                        segment_ix: segment.segment_ix,
                        byte_offset,
                    };
                    (point, point, false)
                };
                {
                    let mut selection = selection_state.borrow_mut();
                    selection.anchor = Some(anchor);
                    selection.head = Some(head);
                    selection.dragging = true;
                }
                window.focus(&focus_handle, cx);
                if stop_propagation {
                    cx.stop_propagation();
                }
                cx.notify(current_view);
            }
        });

        window.on_mouse_event({
            let selection_state = self.selection.clone();
            let segments = segments.clone();
            move |event: &MouseMoveEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble || !event.dragging() {
                    return;
                }
                if !selection_state.borrow().dragging {
                    return;
                }
                let Some((segment, index)) = hit_test_segment_nearest(&segments, event.position) else {
                    return;
                };
                let byte_offset = floor_char_boundary(segment.text.as_ref(), index.min(segment.text.len()));
                let head = SelectionPoint {
                    block_ix: segment.block_ix,
                    segment_ix: segment.segment_ix,
                    byte_offset,
                };
                let changed = {
                    let mut selection = selection_state.borrow_mut();
                    if selection.head == Some(head) {
                        false
                    } else {
                        selection.head = Some(head);
                        true
                    }
                };
                if changed {
                    cx.notify(current_view);
                }
            }
        });

        window.on_mouse_event({
            let selection_state = self.selection.clone();
            move |event: &MouseUpEvent, phase, _window, cx| {
                if phase != DispatchPhase::Bubble || event.button != MouseButton::Left {
                    return;
                }
                let was_dragging = {
                    let mut selection = selection_state.borrow_mut();
                    let was_dragging = selection.dragging;
                    selection.dragging = false;
                    was_dragging
                };
                if was_dragging {
                    cx.notify(current_view);
                }
            }
        });

        if let Some((start, end)) = self.selection.borrow().ordered() {
            let color = cx.theme().colors().element_selection_background;
            window.with_content_mask(Some(ContentMask { bounds: layer_bounds }), |window| {
                paint_selection_overlay(&segments, start, end, layer_bounds, color, window);
            });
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
            .on_action(cx.listener(MarkdownPreviewView::copy))
            .on_action(cx.listener(MarkdownPreviewView::select_all))
            .size_full()
            .bg(cx.theme().colors().editor_background)
            .p_4()
            .text_size(buffer_size)
            .line_height(relative(buffer_line_height.value()))
            .child(div().flex_grow().child({
                let selection = self.selection.clone();
                let rendered_texts = self.rendered_texts.clone();
                let list_state = self.list_state.clone();
                let focus_handle = self.focus_handle.clone();
                let inner = list(
                    self.list_state.clone(),
                    cx.processor(|this, ix, window, cx| {
                        let Some(contents) = &this.contents else {
                            return div().into_any();
                        };

                        let mut render_cx =
                            RenderContext::new(Some(this.workspace.clone()), &this.mermaid_state, window, cx)
                                .with_text_selection_collector(ix, this.rendered_texts.clone())
                                .with_fragment_jump_callback(cx.listener(move |this, id: &str, window, cx| {
                                    this.scroll_to_heading(id, window, cx);
                                    cx.notify();
                                }))
                                .with_checkbox_clicked_callback(cx.listener(
                                    move |this, e: &CheckboxClickedEvent, window, cx| {
                                        if let Some(editor) = this.active_editor.as_ref().map(|s| s.editor.clone()) {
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
                                        MultiBufferOffset(source_range.start)..MultiBufferOffset(source_range.start),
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
                .size_full();
                PreviewSelectionLayer {
                    inner,
                    selection,
                    rendered_texts,
                    list_state,
                    focus_handle,
                }
            }))
            .vertical_scrollbar_for(&self.list_state, window, cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use gpui::{
        ListAlignment, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, ScrollDelta, ScrollWheelEvent,
        TestAppContext, VisualTestContext, point, px, size,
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

    fn focus_preview(preview: &Entity<MarkdownPreviewView>, visual: &mut VisualTestContext) {
        let focus_handle = preview.read_with(visual, |view, _| view.focus_handle.clone());
        visual.update(|window, cx| {
            window.focus(&focus_handle, cx);
        });
        visual.run_until_parked();
    }

    fn selection_markdown() -> &'static str {
        "# 見出しタイトル\n\nこんにちは世界 with ASCII words\n\n```\nfn main() { println!(\"hello\"); }\n```\n\n| ColA | ColB |\n| --- | --- |\n| CellX | CellY |\n"
    }

    fn segment_text(
        preview: &Entity<MarkdownPreviewView>,
        visual: &VisualTestContext,
        block_ix: usize,
        segment_ix: usize,
    ) -> String {
        preview.read_with(visual, |view, _| {
            let block = &view.contents.as_ref().expect("expected contents to be parsed").children[block_ix];
            extract_block_text_segments(block)[segment_ix].clone()
        })
    }

    fn segment_position(
        preview: &Entity<MarkdownPreviewView>,
        visual: &VisualTestContext,
        block_ix: usize,
        segment_ix: usize,
        byte_offset: usize,
    ) -> gpui::Point<Pixels> {
        preview.read_with(visual, |view, _| {
            let segments = view.rendered_texts.borrow();
            let segment = segments
                .iter()
                .find(|segment| segment.block_ix == block_ix && segment.segment_ix == segment_ix)
                .unwrap_or_else(|| {
                    panic!(
                        "expected rendered segment block {block_ix} segment {segment_ix} to be visible, rendered={:?}",
                        segments
                            .iter()
                            .map(|segment| (segment.block_ix, segment.segment_ix))
                            .collect::<Vec<_>>()
                    )
                });
            let position = segment
                .layout
                .position_for_index(byte_offset)
                .unwrap_or_else(|| panic!("expected position for offset {byte_offset}"));
            point(position.x, position.y + segment.layout.line_height() / 2.)
        })
    }

    fn segment_position_to_right_of_line(
        preview: &Entity<MarkdownPreviewView>,
        visual: &VisualTestContext,
        block_ix: usize,
        segment_ix: usize,
        byte_offset: usize,
    ) -> gpui::Point<Pixels> {
        preview.read_with(visual, |view, _| {
            let segments = view.rendered_texts.borrow();
            let segment = segments
                .iter()
                .find(|segment| segment.block_ix == block_ix && segment.segment_ix == segment_ix)
                .expect("expected rendered segment to be visible");
            let position = segment
                .layout
                .position_for_index(byte_offset)
                .unwrap_or_else(|| panic!("expected position for offset {byte_offset}"));
            let bounds = segment.layout.bounds();
            point(bounds.right() - px(1.), position.y + segment.layout.line_height() / 2.)
        })
    }

    fn drag_select(visual: &mut VisualTestContext, from: gpui::Point<Pixels>, to: gpui::Point<Pixels>) {
        visual.simulate_mouse_down(from, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(to, Some(MouseButton::Left), Modifiers::default());
        visual.simulate_mouse_up(to, MouseButton::Left, Modifiers::default());
    }

    async fn render_selection_preview(
        cx: &mut TestAppContext,
        markdown: &str,
    ) -> (Entity<MarkdownPreviewView>, VisualTestContext) {
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let (preview, mut visual) = build_preview_view(cx, markdown, language_registry).await;
        visual.draw(
            point(px(0.), px(0.)),
            size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)),
            |_, _| preview.clone().into_any_element(),
        );
        visual.run_until_parked();
        (preview, visual)
    }

    #[gpui::test]
    async fn test_drag_selection_copies_ascii_and_japanese_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (preview, mut visual) = render_selection_preview(cx, selection_markdown()).await;
        let paragraph = segment_text(&preview, &visual, 1, 0);
        assert_eq!(paragraph, "こんにちは世界 with ASCII words");

        let japanese = "こんにちは";
        let japanese_start = paragraph.find(japanese).unwrap();
        let japanese_end = japanese_start + japanese.len();
        let from = segment_position(&preview, &visual, 1, 0, japanese_start);
        let to = segment_position(&preview, &visual, 1, 0, japanese_end);
        drag_select(&mut visual, from, to);
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(japanese),
            "expected multibyte Japanese drag selection to copy exact characters"
        );

        let ascii = "ASCII";
        let ascii_start = paragraph.find(ascii).unwrap();
        let ascii_end = ascii_start + ascii.len();
        let from = segment_position(&preview, &visual, 1, 0, ascii_start);
        let to = segment_position(&preview, &visual, 1, 0, ascii_end);
        drag_select(&mut visual, from, to);
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(ascii),
            "expected ASCII drag selection to copy exact word"
        );
    }

    #[gpui::test]
    async fn test_drag_selection_copies_code_block_text(cx: &mut TestAppContext) {
        init_test(cx);
        let (preview, mut visual) = render_selection_preview(cx, selection_markdown()).await;
        let code = segment_text(&preview, &visual, 2, 0);
        assert_eq!(code, "fn main() { println!(\"hello\"); }");

        let snippet = "println!";
        let start = code.find(snippet).unwrap();
        let end = start + snippet.len();
        let from = segment_position(&preview, &visual, 2, 0, start);
        let to = segment_position(&preview, &visual, 2, 0, end);
        drag_select(&mut visual, from, to);
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(snippet),
            "expected drag selection inside code block to copy the exact snippet"
        );
    }

    #[gpui::test]
    async fn test_multi_block_drag_selection_copies_both_blocks(cx: &mut TestAppContext) {
        init_test(cx);
        let (preview, mut visual) = render_selection_preview(cx, selection_markdown()).await;
        let heading = segment_text(&preview, &visual, 0, 0);
        assert_eq!(heading, "見出しタイトル");
        let paragraph = segment_text(&preview, &visual, 1, 0);
        let japanese = "こんにちは世界";
        let end_offset = paragraph.find(japanese).unwrap() + japanese.len();

        let from = segment_position(&preview, &visual, 0, 0, 0);
        let to = segment_position(&preview, &visual, 1, 0, end_offset);
        drag_select(&mut visual, from, to);
        visual.dispatch_action(markdown::Copy);

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("見出しタイトル\n\nこんにちは世界"),
            "expected multi-block drag selection to join heading and paragraph with a blank line"
        );
    }

    #[gpui::test]
    async fn test_double_click_selects_japanese_word_and_copies(cx: &mut TestAppContext) {
        init_test(cx);
        let (preview, mut visual) = render_selection_preview(cx, selection_markdown()).await;
        let position = segment_position(&preview, &visual, 1, 0, 12);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 2,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("こんにちは世界"),
            "expected double click in Japanese text to select a UTF-8 safe word"
        );
    }

    #[gpui::test]
    async fn test_triple_click_selects_entire_segment_and_copies(cx: &mut TestAppContext) {
        init_test(cx);
        let (preview, mut visual) = render_selection_preview(cx, selection_markdown()).await;
        let paragraph = segment_text(&preview, &visual, 1, 0);
        let position = segment_position(&preview, &visual, 1, 0, 6);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(paragraph.as_str()),
            "expected triple click to select and copy the entire line segment"
        );
    }

    #[gpui::test]
    async fn test_triple_click_in_multiline_code_block_copies_only_clicked_line(cx: &mut TestAppContext) {
        init_test(cx);
        let line_1 = "longer first line of the code block";
        let line_2 = "short";
        let line_3 = "日本語のコード行";
        let markdown = format!("```\n{line_1}\n{line_2}\n{line_3}\n```");
        let (preview, mut visual) = render_selection_preview(cx, &markdown).await;
        let code = segment_text(&preview, &visual, 0, 0);
        assert_eq!(code, format!("{line_1}\n{line_2}\n{line_3}"));

        let line_1_start = code.find(line_1).unwrap();
        let line_2_start = code.find(line_2).unwrap();
        let line_3_start = code.find(line_3).unwrap();

        let position = segment_position(&preview, &visual, 0, 0, line_1_start + 3);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(line_1),
            "expected triple click on code line 1 to copy only that line"
        );

        let position = segment_position_to_right_of_line(&preview, &visual, 0, 0, line_2_start);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(line_2),
            "expected triple click to the right of the short code line to copy only that line"
        );

        let position = segment_position(&preview, &visual, 0, 0, line_3_start + 3);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(line_3),
            "expected triple click on the Japanese code line to copy only that line"
        );
    }

    #[gpui::test]
    async fn test_triple_click_on_paragraph_hard_break_copies_only_clicked_line(cx: &mut TestAppContext) {
        init_test(cx);
        let markdown = "first\\\nsecond";
        let (preview, mut visual) = render_selection_preview(cx, markdown).await;
        let paragraph = segment_text(&preview, &visual, 0, 0);
        assert_eq!(paragraph, "first\nsecond");

        let position = segment_position(&preview, &visual, 0, 0, 7);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("second"),
            "expected triple click on the second hard-break line to copy only that line"
        );

        let position = segment_position(&preview, &visual, 0, 0, 2);
        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 3,
        });
        visual.dispatch_action(markdown::Copy);
        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some("first"),
            "expected triple click on the first hard-break line to copy only that line"
        );
    }

    #[gpui::test]
    async fn test_drag_selection_across_wrapped_lines_copies_exact_text(cx: &mut TestAppContext) {
        init_test(cx);
        let paragraph = "wrapping words ".repeat(80);
        let markdown = paragraph.trim_end().to_string();
        let (preview, mut visual) = render_selection_preview(cx, &markdown).await;
        let rendered = segment_text(&preview, &visual, 0, 0);
        assert_eq!(rendered, markdown);

        let layout_lines = preview.read_with(&visual, |view, _| {
            let segments = view.rendered_texts.borrow();
            let segment = segments
                .iter()
                .find(|segment| segment.block_ix == 0 && segment.segment_ix == 0)
                .expect("expected rendered paragraph");
            let bounds = segment.layout.bounds();
            bounds.size.height / segment.layout.line_height()
        });
        assert!(
            layout_lines > 2.,
            "expected the test paragraph to wrap across multiple lines, got {layout_lines} lines"
        );

        let from = segment_position(&preview, &visual, 0, 0, 0);
        let to = segment_position(&preview, &visual, 0, 0, rendered.len());
        drag_select(&mut visual, from, to);
        visual.dispatch_action(markdown::Copy);

        assert_eq!(
            cx.read_from_clipboard().and_then(|item| item.text()).as_deref(),
            Some(rendered.as_str()),
            "expected wrapped multiline drag selection to copy the full paragraph"
        );
    }

    #[gpui::test]
    async fn test_table_drag_selection_copies_text(cx: &mut TestAppContext) {
        init_test(cx);
        let markdown = "| Alpha | Beta |\n| --- | --- |\n| Gamma | Delta |\n";
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let (preview, mut visual) = build_preview_view(cx, markdown, language_registry).await;
        visual.draw(
            point(px(0.), px(0.)),
            size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)),
            |_, _| preview.clone().into_any_element(),
        );
        visual.run_until_parked();

        let cell = visual
            .debug_bounds("markdown-table-first-cell")
            .expect("expected the table's first cell to be rendered");
        let y = cell.origin.y + cell.size.height / 2.;
        let start = point(cell.origin.x + px(10.), y);
        let end = point(cell.right() - px(4.), y);

        visual.simulate_mouse_down(start, MouseButton::Left, Modifiers::default());
        visual.simulate_mouse_move(end, Some(MouseButton::Left), Modifiers::default());
        visual.simulate_mouse_up(end, MouseButton::Left, Modifiers::default());
        visual.dispatch_action(markdown::Copy);

        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert!(
            clipboard.as_deref().unwrap_or("").contains("Alpha"),
            "expected copied text to contain Alpha, got {clipboard:?}"
        );
    }

    #[gpui::test]
    async fn test_table_double_click_selects_word_and_copies(cx: &mut TestAppContext) {
        init_test(cx);
        let markdown = "| Alpha | Beta |\n| --- | --- |\n| Gamma | Delta |\n";
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let (preview, mut visual) = build_preview_view(cx, markdown, language_registry).await;
        visual.draw(
            point(px(0.), px(0.)),
            size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)),
            |_, _| preview.clone().into_any_element(),
        );
        visual.run_until_parked();

        let cell = visual
            .debug_bounds("markdown-table-first-cell")
            .expect("expected the table's first cell to be rendered");
        let position = point(cell.origin.x + px(12.), cell.origin.y + cell.size.height / 2.);

        visual.simulate_event(MouseDownEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 2,
            first_mouse: false,
        });
        visual.simulate_event(MouseUpEvent {
            position,
            modifiers: Modifiers::default(),
            button: MouseButton::Left,
            click_count: 2,
        });
        visual.dispatch_action(markdown::Copy);

        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        assert_eq!(
            clipboard.as_deref(),
            Some("Alpha"),
            "expected double click to select and copy the exact word Alpha"
        );
    }

    #[gpui::test]
    async fn test_select_all_and_copy_includes_offscreen_blocks(cx: &mut TestAppContext) {
        init_test(cx);
        let markdown = markdown_with_paragraphs(30);
        let language_registry = Arc::new(LanguageRegistry::test(cx.executor()));
        let (preview, mut visual) = build_preview_view(cx, &markdown, language_registry).await;
        visual.draw(
            point(px(0.), px(0.)),
            size(px(PREVIEW_WIDTH), px(PREVIEW_HEIGHT)),
            |_, _| preview.clone().into_any_element(),
        );
        visual.run_until_parked();
        focus_preview(&preview, &mut visual);

        visual.dispatch_action(editor::actions::SelectAll);
        visual.dispatch_action(markdown::Copy);

        let clipboard = cx.read_from_clipboard().and_then(|item| item.text());
        let clipboard = clipboard.unwrap_or_default();
        let mut expected_parts = Vec::new();
        for i in 0..30 {
            expected_parts.push(format!("Heading {i}"));
            expected_parts.push(format!("Paragraph {i} with enough text to render a block."));
        }
        let expected = expected_parts.join("\n\n");
        assert_eq!(
            clipboard, expected,
            "expected SelectAll + Copy to include every block including off-screen ones"
        );
    }

    #[test]
    fn test_surrounding_line_range_single_line() {
        assert_eq!(surrounding_line_range("hello", 0), 0..5);
        assert_eq!(surrounding_line_range("hello", 2), 0..5);
        assert_eq!(surrounding_line_range("hello", 5), 0..5);
    }

    #[test]
    fn test_surrounding_line_range_multiline_code_lines() {
        let code = "longest line here\nshort\nthird line";
        assert_eq!(surrounding_line_range(code, 0), 0..17);
        assert_eq!(surrounding_line_range(code, 5), 0..17);

        let short_start = code.find("short").unwrap();
        let short_end = short_start + "short".len();
        assert_eq!(surrounding_line_range(code, short_start + 2), short_start..short_end);

        let newline_after_short = short_end;
        assert_eq!(
            surrounding_line_range(code, newline_after_short),
            short_start..short_end
        );

        let third_start = code.find("third line").unwrap();
        assert_eq!(surrounding_line_range(code, third_start + 3), third_start..code.len());
    }

    #[test]
    fn test_surrounding_line_range_at_newline_and_empty_lines() {
        assert_eq!(surrounding_line_range("one\ntwo", 3), 0..3);
        assert_eq!(surrounding_line_range("one\ntwo", 4), 4..7);
        assert_eq!(surrounding_line_range("\n\n", 0), 0..0);
        assert_eq!(surrounding_line_range("\n\n", 1), 1..1);
        assert_eq!(surrounding_line_range("\n\n", 2), 2..2);
        assert_eq!(surrounding_line_range("a\n\nb", 2), 2..2);
    }

    #[test]
    fn test_surrounding_line_range_crlf() {
        let text = "first\r\nsecond";
        assert_eq!(surrounding_line_range(text, 1), 0..5);
        assert_eq!(surrounding_line_range(text, 6), 0..5);
        assert_eq!(surrounding_line_range(text, 8), 7..13);
        assert_eq!(surrounding_line_range(text, 13), 7..13);
    }

    #[test]
    fn test_surrounding_line_range_japanese_multibyte() {
        let text = "こんにちは\n世界";
        assert_eq!(surrounding_line_range(text, 0), 0..15);
        assert_eq!(surrounding_line_range(text, 6), 0..15);
        assert_eq!(surrounding_line_range(text, 15), 0..15);
        assert_eq!(surrounding_line_range(text, 18), 16..22);
        assert_eq!(surrounding_line_range(text, 999), 16..22);
    }
}
