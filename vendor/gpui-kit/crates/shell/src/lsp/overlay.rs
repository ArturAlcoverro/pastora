// HERDR: the editor's completion menu, hover and diagnostic popovers. gpui-base keeps their state on the
// editor and routes the menu's keys (up, down, enter, escape) to a handler, but draws none of them. This
// view watches the editor and draws them over the window, at the caret or at the word they're about.

use std::{
    cell::{Cell, RefCell},
    ops::Range,
    rc::Rc,
};

use gpui::{
    AnyElement, App, Context, Entity, FontWeight, InteractiveElement as _, IntoElement, KeyBinding, MouseButton,
    ParentElement as _, Pixels, Render, SharedString, StatefulInteractiveElement as _, Styled as _, Subscription,
    Window, anchored, deferred, div, point, prelude::FluentBuilder as _, px,
};
use gpui_base::input::{
    DiagnosticColors, DiagnosticSeverity, EditorState, Enter, Escape, InputOverlayKind, MoveDown, MoveUp,
    ShowCompletions,
};
use lsp_types as lsp;
use serde_json::Value;

use super::{Provider, from_lsp_range, hover_markdown};

/// Rows the completion menu shows at once; the selected one stays among them.
const ROWS: usize = 10;
const ROW_HEIGHT: f32 = 22.;
const TEXT_SIZE: f32 = 12.5;

/// What the menu's key handler and the view share: the items on show and the one selected.
#[derive(Default)]
pub(super) struct Session {
    items: RefCell<Vec<lsp::CompletionItem>>,
    /// The text an accepted item replaces, when it doesn't say.
    range: RefCell<Range<usize>>,
    selected: Cell<usize>,
    revision: Cell<Option<u64>>,
}

pub(super) fn install(state: &mut EditorState, session: Rc<Session>, provider: Rc<Provider>) {
    state.set_overlay_action_handler(move |kind, action, window, cx| {
        let count = session.items.borrow().len();
        if kind != InputOverlayKind::Completion || count == 0 {
            return false;
        }
        let action = action.as_any();
        let selected = session.selected.get();
        if action.is::<MoveUp>() {
            session.selected.set((selected + count - 1) % count);
        } else if action.is::<MoveDown>() {
            session.selected.set((selected + 1) % count);
        } else if action.downcast_ref::<Enter>().is_some_and(|enter| !enter.secondary) {
            let item = session.items.borrow()[selected].clone();
            let range = session.range.borrow().clone();
            let provider = provider.clone();
            // The editor is busy with this key; the item goes in right after.
            cx.defer_in(window, move |state, window, cx| accept(state, &item, range, &provider, window, cx));
        } else if !action.is::<Escape>() {
            return false;
        }
        cx.notify();
        true
    });
}

/// Ctrl-space asks for completions where the caret is.
pub(super) fn bind_keys(cx: &mut App) {
    thread_local!(static BOUND: Cell<bool> = const { Cell::new(false) });
    if !BOUND.replace(true) {
        cx.bind_keys([KeyBinding::new("ctrl-space", ShowCompletions, Some("Input"))]);
    }
}

/// Puts the item in; an import it needs comes with it, or from resolving it.
fn accept(
    state: &mut EditorState,
    item: &lsp::CompletionItem,
    range: Range<usize>,
    provider: &Provider,
    window: &mut Window,
    cx: &mut Context<EditorState>,
) {
    state.insert_completion(item, range, window, cx);
    if let Some(edits) = &item.additional_text_edits {
        apply_edits(state, edits.clone(), window, cx);
        return;
    }
    if item.data.is_none() {
        return;
    }
    let Ok(params) = serde_json::to_value(item) else { return };
    let answer = provider.document.server.request("completionItem/resolve", params);
    cx.spawn_in(window, async move |state, cx| {
        let Ok(resolved) = answer.await.and_then(|value: Value| Ok(serde_json::from_value::<lsp::CompletionItem>(value)?)) else {
            return;
        };
        if let Some(edits) = resolved.additional_text_edits {
            let _ = state.update_in(cx, |state, window, cx| apply_edits(state, edits, window, cx));
        }
    })
    .detach();
}

/// The server's edits, last first so each one's place still holds.
fn apply_edits(state: &mut EditorState, mut edits: Vec<lsp::TextEdit>, window: &mut Window, cx: &mut Context<EditorState>) {
    let text = state.text().clone();
    for edit in &mut edits {
        edit.range = from_lsp_range(&text, edit.range);
    }
    edits.sort_by_key(|edit| std::cmp::Reverse((edit.range.start.line, edit.range.start.character)));
    state.apply_lsp_edits(&edits, window, cx);
}

pub(crate) struct EditorOverlay {
    state: Entity<EditorState>,
    session: Rc<Session>,
    provider: Rc<Provider>,
    diagnostic_colors: DiagnosticColors,
    _observe: Subscription,
}

impl EditorOverlay {
    pub(super) fn new(
        state: Entity<EditorState>,
        session: Rc<Session>,
        provider: Rc<Provider>,
        diagnostic_colors: DiagnosticColors,
        cx: &mut Context<Self>,
    ) -> Self {
        let _observe = cx.observe(&state, |_, _, cx| cx.notify());
        Self { state, session, provider, diagnostic_colors, _observe }
    }

    fn completion_menu(&self, cx: &App) -> Option<AnyElement> {
        let state = self.state.read(cx);
        let menu = state.completion_menu_state();
        if !menu.open || menu.items.is_empty() {
            self.session.items.borrow_mut().clear();
            self.session.revision.set(None);
            return None;
        }
        if self.session.revision.get() != Some(menu.revision()) {
            self.session.revision.set(Some(menu.revision()));
            self.session.selected.set(0);
            self.session.items.replace(menu.items.clone());
        }
        let cursor = state.cursor();
        self.session.range.replace(menu.trigger_start_offset.unwrap_or(cursor).min(cursor)..cursor);
        // The caret's bounds have the horizontal scroll in them but not the vertical one.
        let geometry = state.prepaint_caret_geometry()?;
        let caret = geometry.cursor_bounds();
        let caret_bottom = caret.bottom() + geometry.scroll_offset().y;

        let theme = gpui_base::Theme::global(cx);
        let colors = theme.tokens.colors;
        let items = self.session.items.borrow();
        let selected = self.session.selected.get().min(items.len() - 1);
        let first = (selected + 1).saturating_sub(ROWS);
        let rows = items.iter().enumerate().skip(first).take(ROWS).map(|(index, item)| {
            let (state, provider, item_clone) = (self.state.clone(), self.provider.clone(), item.clone());
            let range = self.session.range.borrow().clone();
            let detail = item.label_details.as_ref().and_then(|details| details.description.clone()).or_else(|| item.detail.clone());
            div()
                .id(("lsp-completion", index))
                .flex()
                .items_center()
                .gap(px(8.))
                .h(px(ROW_HEIGHT))
                .px(px(8.))
                .rounded(px(4.))
                .when(index == selected, |row| row.bg(colors.accent))
                .on_mouse_down(MouseButton::Left, move |_, window, cx| {
                    cx.stop_propagation();
                    state.update(cx, |state, cx| {
                        state.dismiss_completion_overlay(cx);
                        accept(state, &item_clone, range.clone(), &provider, window, cx);
                    });
                })
                .child(div().w(px(14.)).flex_none().text_color(colors.muted_foreground).child(kind_mark(item.kind)))
                .child(div().flex_1().min_w_0().truncate().child(item.label.clone()))
                .when_some(detail, |row, detail| {
                    row.child(div().max_w(px(180.)).flex_none().truncate().text_color(colors.muted_foreground).child(detail))
                })
                .into_any_element()
        });
        let menu = div()
            .w(px(380.))
            .p(px(4.))
            .bg(colors.secondary)
            .border_1()
            .border_color(colors.border)
            .rounded(px(6.))
            .shadow_md()
            .font_family(theme.tokens.typography.mono.clone())
            .text_size(px(TEXT_SIZE))
            .text_color(colors.foreground)
            .children(rows);
        Some(floating(point(caret.left(), caret_bottom + px(2.)), false, menu.into_any_element()))
    }

    fn popovers(&self, cx: &App) -> Vec<AnyElement> {
        let state = self.state.read(cx);
        let theme = gpui_base::Theme::global(cx);
        let colors = theme.tokens.colors;
        let card = || {
            div()
                .max_w(px(560.))
                .px(px(10.))
                .py(px(6.))
                .bg(colors.secondary)
                .border_1()
                .border_color(colors.border)
                .rounded(px(6.))
                .shadow_md()
                .text_size(px(TEXT_SIZE))
                .text_color(colors.foreground)
        };
        let mut popovers = vec![];
        if let Some(hover) = state.hover_popover()
            && let Some(bounds) = state.range_to_bounds(&hover.symbol_range)
        {
            let markdown: SharedString = hover_markdown(&hover.hover).into();
            let body = card().child(
                div()
                    .id("lsp-hover")
                    .max_h(px(320.))
                    .overflow_y_scroll()
                    .child(gpui_base::text::TextView::markdown("lsp-hover-text", markdown)),
            );
            popovers.push(floating(point(bounds.left(), bounds.top() - px(2.)), true, body.into_any_element()));
        }
        if let Some(entry) = state.diagnostic_popover()
            && let Some(bounds) = state.range_to_bounds(&entry.range)
        {
            let color = match entry.diagnostic.severity {
                DiagnosticSeverity::Error => self.diagnostic_colors.error,
                DiagnosticSeverity::Warning => self.diagnostic_colors.warning,
                DiagnosticSeverity::Info => self.diagnostic_colors.info,
                DiagnosticSeverity::Hint => self.diagnostic_colors.hint,
            };
            let source = entry.diagnostic.source.clone().zip(entry.diagnostic.code.clone()).map(|(source, code)| format!("{source}({code})"));
            let body = card()
                .border_color(color)
                .flex()
                .flex_col()
                .gap(px(2.))
                .child(entry.diagnostic.message.clone())
                .when_some(source, |body, source| {
                    body.child(div().text_color(colors.muted_foreground).font_weight(FontWeight::NORMAL).child(source))
                });
            popovers.push(floating(point(bounds.left(), bounds.bottom() + px(2.)), false, body.into_any_element()));
        }
        popovers
    }
}

/// Over everything else, from `at`: below it, or above it when `above`.
fn floating(at: gpui::Point<Pixels>, above: bool, child: AnyElement) -> AnyElement {
    let anchor = if above { gpui::Anchor::BottomLeft } else { gpui::Anchor::TopLeft };
    deferred(anchored().anchor(anchor).position(at).snap_to_window_with_margin(px(8.)).child(child))
        .with_priority(2)
        .into_any_element()
}

/// One letter for what an item is, as VS Code's icons tell it.
fn kind_mark(kind: Option<lsp::CompletionItemKind>) -> &'static str {
    use lsp::CompletionItemKind as K;
    match kind {
        Some(K::METHOD | K::FUNCTION | K::CONSTRUCTOR) => "ƒ",
        Some(K::FIELD | K::PROPERTY) => "◇",
        Some(K::VARIABLE) => "𝑥",
        Some(K::CONSTANT) => "π",
        Some(K::CLASS | K::STRUCT) => "C",
        Some(K::INTERFACE) => "I",
        Some(K::ENUM | K::ENUM_MEMBER) => "E",
        Some(K::MODULE) => "{}",
        Some(K::KEYWORD) => "k",
        Some(K::TYPE_PARAMETER) => "T",
        Some(K::SNIPPET) => "…",
        Some(K::FILE | K::FOLDER) => "/",
        _ => "·",
    }
}

impl Render for EditorOverlay {
    fn render(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        let mut children = self.popovers(cx);
        children.extend(self.completion_menu(cx));
        div().absolute().size_0().children(children)
    }
}
