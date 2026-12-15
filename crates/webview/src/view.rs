//! The native page as a GPUI view: a WKWebView moved to where GPUI lays the element out on every
//! frame.
//!
//! Adapted from gpui-component's `gpui-webview` (Apache-2.0, longbridge/gpui-component), macOS
//! only. There the page is a native view above everything GPUI draws; here it sits below GPUI's
//! view, which leaves it a transparent hole (`Window::paint_clear`), so whatever GPUI draws over
//! it (a menu, a dialog, a toast, a drag's label) shows as anywhere else. The window's last
//! element (`frame_end`) keeps it honest each frame:
//!
//! - a page the frame didn't draw (its tab isn't shown) is hidden;
//! - where the frame draws something that takes the mouse above the page, the mouse goes to
//!   GPUI; elsewhere over the page, GPUI's view lets it through to the page (`macos.rs`).
//!
//! Paths dropped on the page from a GPUI drag (a file panel's) go to the mod.

use std::{
    cell::{Cell, RefCell},
    rc::{Rc, Weak},
};

use gpui_shell::gpui::{
    self, App, Bounds, ContentMask, Element, ElementId, Entity, FocusHandle, Focusable,
    GlobalElementId, Hitbox, HitboxBehavior, HitboxId, InteractiveElement as _, IntoElement, LayoutId,
    MouseDownEvent, ParentElement as _, Pixels, Render, Size, Style, Styled as _, Window, WindowId,
    canvas, div, px,
};
use objc2::rc::Retained;
use objc2_app_kit::NSView;
use wry::Rect;

use crate::macos;

/// Paths dropped on the page from a GPUI drag (a file panel's), for the mod.
pub(crate) type DropListener = Rc<dyn Fn(Vec<String>, &mut Window, &mut App)>;

/// What the view, the window's frame step and the event monitor share about one page.
pub(crate) struct Page {
    pub(crate) webview: wry::WebView,
    window: WindowId,
    /// The caller's choice (`set_visible`); the frame may still hide the page while it's true.
    wanted: Cell<bool>,
    /// Whether the native view is shown now.
    shown: Cell<bool>,
    /// GPUI's view, which the page is below.
    gpui_view: Option<Retained<NSView>>,
    /// The page's hitbox in the last frame that laid it out, its place in the window, and the
    /// part of it the frame shows.
    hitbox: Cell<Option<HitboxId>>,
    place: Cell<Bounds<Pixels>>,
    visible: Cell<Bounds<Pixels>>,
    /// Where GPUI draws something above the page that takes the mouse (window coordinates).
    holes: RefCell<Vec<Bounds<Pixels>>>,
    /// Whether the last geometry update failed, so each failure is logged once until it recovers.
    geometry_failed: Cell<bool>,
}

thread_local! {
    /// Every page, for the frame step of its window.
    static PAGES: RefCell<Vec<Weak<Page>>> = const { RefCell::new(Vec::new()) };
}

impl Page {
    fn show(&self, shown: bool) {
        if self.shown.replace(shown) == shown {
            return;
        }
        if !shown {
            // A hidden page must not keep the keyboard: typing would go nowhere visible.
            macos::release_keyboard(&self.webview);
        }
        let _ = self.webview.set_visible(shown);
    }

    /// Places the page at `document`, or hides it when nothing of it is inside `clip`.
    fn set_geometry(&self, document: Bounds<Pixels>, clip: Bounds<Pixels>) -> anyhow::Result<()> {
        if document.intersect(&clip).is_empty() || !self.wanted.get() {
            self.show(false);
            return Ok(());
        }
        let rect = Rect {
            position: wry::dpi::LogicalPosition::new(f64::from(document.origin.x), f64::from(document.origin.y)).into(),
            size: wry::dpi::LogicalSize::new(f64::from(document.size.width), f64::from(document.size.height)).into(),
        };
        self.webview.set_bounds(rect)?;
        self.show(true);
        Ok(())
    }

    /// Whether the mouse at `position` (window coordinates) goes to the page: it's shown there
    /// and GPUI draws nothing above it there that takes the mouse.
    fn takes_mouse_at(&self, position: gpui::Point<Pixels>) -> bool {
        self.shown.get()
            && self.visible.get().contains(&position)
            && !self.holes.borrow().iter().any(|hole| hole.contains(&position))
    }

    /// The frame is laid out: hide the page if it wasn't drawn, else note what's above it.
    fn end_frame(&self, window: &Window) {
        let above = self.hitbox.get().and_then(|id| window.occluders_above(id, self.place.get()));
        let Some(holes) = above else {
            self.show(false);
            self.holes.borrow_mut().clear();
            return;
        };
        *self.holes.borrow_mut() = holes;
    }
}

/// Whether the mouse at `position` (window coordinates) over `gpui_view` goes to a page below it.
pub(crate) fn passes_to_page(gpui_view: &NSView, position: gpui::Point<Pixels>) -> bool {
    PAGES.with(|pages| {
        pages.borrow().iter().filter_map(Weak::upgrade).any(|page| {
            page.gpui_view.as_deref().is_some_and(|view| std::ptr::eq(view, gpui_view))
                && page.takes_mouse_at(position)
        })
    })
}

/// Runs each page of `window` through the frame's end (see the module's comment), then stacks
/// the shown ones natively in the order the frame drew them. Called by `crate::frame_end`, drawn
/// last.
pub(crate) fn frame_end(window: &mut Window, _cx: &mut App) {
    let id = window.window_handle().window_id();
    let mut shown = Vec::new();
    PAGES.with(|pages| {
        pages.borrow_mut().retain(|page| {
            let Some(page) = page.upgrade() else { return false };
            if page.window == id {
                page.end_frame(window);
                if page.shown.get()
                    && let Some(order) = page.hitbox.get().and_then(|hitbox| window.hitbox_order(hitbox))
                {
                    shown.push((order, page));
                }
            }
            true
        })
    });
    if shown.len() > 1 {
        shown.sort_by_key(|(order, _)| *order);
        let views: Vec<&wry::WebView> = shown.iter().map(|(_, page)| &page.webview).collect();
        macos::stack_pages(&views);
    }
}

pub struct WebView {
    focus_handle: FocusHandle,
    page: Rc<Page>,
    bounds: Bounds<Pixels>,
    zoom: Cell<f64>,
    /// Paths dropped on the page from a GPUI drag.
    on_drop: Rc<RefCell<Option<DropListener>>>,
    /// Gives the keyboard back to the GPUI view when GPUI focus leaves the page.
    _release_keyboard: gpui::Subscription,
    /// Clicks, scrolls and keys AppKit sends to the page that GPUI must see.
    _events: Option<macos::PageEvents>,
}

impl Drop for WebView {
    fn drop(&mut self) {
        self.page.show(false);
    }
}

impl WebView {
    fn new(webview: wry::WebView, window: &mut Window, cx: &mut App) -> Self {
        let gpui_view = macos::place_below_gpui(&webview);
        if gpui_view.is_none() {
            tracing::warn!("WebView: no GPUI view to put the page below");
        }
        let _ = webview.set_bounds(Rect::default());
        let page = Rc::new(Page {
            webview,
            window: window.window_handle().window_id(),
            wanted: Cell::new(true),
            shown: Cell::new(true),
            gpui_view,
            hitbox: Cell::new(None),
            place: Cell::new(Bounds::default()),
            visible: Cell::new(Bounds::default()),
            holes: RefCell::new(Vec::new()),
            geometry_failed: Cell::new(false),
        });
        PAGES.with(|pages| pages.borrow_mut().push(Rc::downgrade(&page)));
        let focus_handle = cx.focus_handle();
        let _events = macos::watch_page(page.clone(), focus_handle.clone(), window, cx);
        // Focus moved from code, or to a GPUI view above the page, does not move the first
        // responder; without this, typing would keep going to the page.
        let _release_keyboard = {
            let page = Rc::downgrade(&page);
            window.on_focus_out(&focus_handle, cx, move |_, _, _| {
                if let Some(page) = page.upgrade() {
                    macos::release_keyboard(&page.webview);
                }
            })
        };
        Self {
            focus_handle,
            page,
            bounds: Bounds::default(),
            zoom: Cell::new(1.0),
            on_drop: Rc::new(RefCell::new(None)),
            _release_keyboard,
            _events,
        }
    }

    /// Builds the page below `window`'s view.
    pub fn build(builder: wry::WebViewBuilder, window: &mut Window, cx: &mut App) -> wry::Result<Self> {
        let webview = builder.build_as_child(&*window)?;
        Ok(Self::new(webview, window, cx))
    }

    /// Shows or hides the page, keeping what it has loaded.
    pub fn set_visible(&self, visible: bool) -> wry::Result<()> {
        self.page.wanted.set(visible);
        self.page.show(visible);
        Ok(())
    }

    pub fn visible(&self) -> bool {
        self.page.wanted.get()
    }

    pub fn bounds(&self) -> Bounds<Pixels> {
        self.bounds
    }

    /// Gives the page the keyboard.
    pub fn focus(&self) -> wry::Result<()> {
        self.page.webview.focus()
    }

    pub fn set_theme(&self, theme: wry::Theme) {
        macos::set_theme(&self.page.webview, theme);
    }

    /// Zooms the page, where `1.0` is its natural size.
    pub fn set_zoom(&self, zoom: f64) -> wry::Result<()> {
        self.zoom.set(zoom);
        self.page.webview.zoom(zoom)
    }

    pub fn zoom(&self) -> f64 {
        self.zoom.get()
    }

    /// Who hears about paths dropped on the page (a file dragged from a panel); `None`: nobody.
    pub(crate) fn set_on_drop(&self, listener: Option<DropListener>) {
        *self.on_drop.borrow_mut() = listener;
    }

    pub fn raw(&self) -> &wry::WebView {
        &self.page.webview
    }
}

impl Focusable for WebView {
    fn focus_handle(&self, _cx: &App) -> FocusHandle {
        self.focus_handle.clone()
    }
}

impl Render for WebView {
    fn render(&mut self, _window: &mut Window, cx: &mut gpui::Context<Self>) -> impl IntoElement {
        let on_drop = self.on_drop.clone();
        // AppKit gives the menu bar's Cut, Copy, Paste and Select All to GPUI, not to the page
        // that has the keyboard, so they are passed on to the page here.
        div()
            .track_focus(&self.focus_handle)
            .on_action(cx.listener(|this, _: &gpui_base::input::Cut, _, _| {
                macos::perform_edit_command(&this.page.webview, objc2::sel!(cut:));
            }))
            .on_action(cx.listener(|this, _: &gpui_base::input::Copy, _, _| {
                macos::perform_edit_command(&this.page.webview, objc2::sel!(copy:));
            }))
            .on_action(cx.listener(|this, _: &gpui_base::input::Paste, _, _| {
                macos::perform_edit_command(&this.page.webview, objc2::sel!(paste:));
            }))
            .on_action(cx.listener(|this, _: &gpui_base::input::SelectAll, _, _| {
                macos::perform_edit_command(&this.page.webview, objc2::sel!(selectAll:));
            }))
            .size_full()
            .min_w(px(0.))
            .min_h(px(0.))
            .relative()
            .child({
                let view = cx.entity();
                canvas(move |bounds, _, cx| view.update(cx, |r, _| r.bounds = bounds), |_, _, _, _| {})
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
            })
            .child(WebViewElement { page: self.page.clone(), parent: cx.entity() })
            // Above the page's own hitbox, so a drag released over the page lands here. It
            // blocks nothing: it's only a drop target.
            .child(
                div()
                    .absolute()
                    .top_0()
                    .left_0()
                    .size_full()
                    .on_drop(move |dragged: &gpui_shell::DraggedPaths, window, cx| {
                        let listener = on_drop.borrow().clone();
                        if let Some(listener) = listener
                            && dragged.on.is_none()
                        {
                            listener(dragged.paths.clone(), window, cx);
                        }
                    }),
            )
    }
}

/// Where the page goes in the layout.
pub struct WebViewElement {
    parent: Entity<WebView>,
    page: Rc<Page>,
}

impl IntoElement for WebViewElement {
    type Element = Self;

    fn into_element(self) -> Self::Element {
        self
    }
}

impl Element for WebViewElement {
    type RequestLayoutState = ();
    type PrepaintState = Option<Hitbox>;

    fn id(&self) -> Option<ElementId> {
        None
    }

    fn source_location(&self) -> Option<&'static std::panic::Location<'static>> {
        None
    }

    fn request_layout(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        window: &mut Window,
        cx: &mut App,
    ) -> (LayoutId, Self::RequestLayoutState) {
        // A zero minimum: the page has no size of its own, so whatever holds it may shrink it
        // (a flex item's automatic minimum would keep the size it has).
        let style = Style {
            size: Size::full(),
            min_size: Size { width: px(0.).into(), height: px(0.).into() },
            flex_shrink: 1.,
            ..Default::default()
        };
        (window.request_layout(style, [], cx), ())
    }

    fn prepaint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        window: &mut Window,
        cx: &mut App,
    ) -> Self::PrepaintState {
        let page = &self.page;
        let _ = self.parent.read(cx);
        page.hitbox.set(None);
        if !page.wanted.get() {
            return None;
        }
        let clip = window.content_mask().bounds;
        if let Err(error) = page.set_geometry(bounds, clip) {
            if !page.geometry_failed.replace(true) {
                tracing::warn!("WebView geometry update failed: {error:#}");
            }
            page.show(false);
            return None;
        }
        page.geometry_failed.set(false);
        let visible = bounds.intersect(&clip);
        if visible.is_empty() {
            return None;
        }
        // The page takes the mouse here, so GPUI content below it must not.
        let hitbox = window.insert_hitbox(visible, HitboxBehavior::BlockMouse);
        page.hitbox.set(Some(hitbox.id));
        page.place.set(bounds);
        page.visible.set(visible);
        Some(hitbox)
    }

    fn paint(
        &mut self,
        _: Option<&GlobalElementId>,
        _: Option<&gpui::InspectorElementId>,
        bounds: Bounds<Pixels>,
        _: &mut Self::RequestLayoutState,
        hitbox: &mut Self::PrepaintState,
        window: &mut Window,
        _cx: &mut App,
    ) {
        let shows = hitbox.is_some();
        let bounds = hitbox.clone().map(|h| h.bounds).unwrap_or(bounds);
        window.with_content_mask(Some(ContentMask { bounds }), |window| {
            // The page shows through what was painted here; what's painted later covers it.
            if shows {
                window.paint_clear(bounds);
            }
            let page = Rc::downgrade(&self.page);
            // A click outside the page gives the keyboard back to GPUI.
            window.on_mouse_event(move |event: &MouseDownEvent, _, _, _| {
                if !bounds.contains(&event.position)
                    && let Some(page) = page.upgrade()
                {
                    macos::release_keyboard(&page.webview);
                }
            });
        });
    }
}
