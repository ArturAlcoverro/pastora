//! AppKit calls the page needs. Copied from gpui-component's `gpui-webview` (Apache-2.0).

use std::{cell::Cell, ptr::NonNull, rc::Rc, sync::Once};

use block2::RcBlock;
use gpui_shell::gpui::{
    App, FocusHandle, Keystroke, Modifiers, MouseButton, MouseDownEvent, MouseUpEvent, PlatformInput,
    Window, point, px,
};
use objc2::{
    ClassType as _, MainThreadMarker,
    rc::Retained,
    runtime::{AnyClass, AnyObject, Bool, Imp, Sel},
};
use objc2_app_kit::{NSEvent, NSEventMask, NSEventModifierFlags, NSEventType, NSView, NSWindowOrderingMode};
use objc2_foundation::{NSObjectProtocol as _, NSPoint};
use wry::WebViewExtMacOS as _;

use crate::view::Page;

/// Puts the page below GPUI's view, in the window's content view, and returns GPUI's view. GPUI
/// draws over the page and leaves it a transparent hole (`Window::paint_clear`); its view lets
/// the mouse through to the page there ([`hit_test`]). wry made the page a child of GPUI's view.
pub(crate) fn place_below_gpui(webview: &wry::WebView) -> Option<Retained<NSView>> {
    let page = webview.webview();
    // SAFETY: on the main thread, where wry built the page.
    let gpui_view = unsafe { page.superview() }?;
    // SAFETY: as above.
    let content = unsafe { gpui_view.superview() }?;
    // wry keeps the page alive: taking it out of GPUI's view doesn't free it.
    page.removeFromSuperview();
    content.addSubview_positioned_relativeTo(&page, NSWindowOrderingMode::Below, Some(&gpui_view));
    install_hit_test(&gpui_view);
    Some(gpui_view)
}

/// Puts the pages (bottom to top, the order GPUI draws them in) in that order among the window's
/// views, all below GPUI's view: a page in a floating window must be above the one it floats
/// over, whichever was made first. A page that moves keeps the keyboard if it had it.
pub(crate) fn stack_pages(pages: &[&wry::WebView]) {
    for pair in pages.windows(2) {
        let (below, above) = (pair[0].webview(), pair[1].webview());
        // SAFETY: on the main thread, where wry built the pages.
        let Some(content) = (unsafe { above.superview() }) else { continue };
        let subviews = content.subviews();
        let index = |view: &NSView| subviews.iter().position(|v| std::ptr::eq(&*v, view));
        let (Some(b), Some(a)) = (index(&below), index(&above)) else { continue };
        if a > b {
            continue;
        }
        let window = above.window();
        let responder = window.as_ref().and_then(|w| w.firstResponder());
        let had_keyboard = responder
            .as_ref()
            .and_then(|r| r.downcast_ref::<NSView>())
            .is_some_and(|view| view.isDescendantOf(&above));
        content.addSubview_positioned_relativeTo(&above, NSWindowOrderingMode::Above, Some(&below));
        if had_keyboard && let (Some(window), Some(responder)) = (window, responder) {
            window.makeFirstResponder(Some(&responder));
        }
    }
}

/// Gives GPUI's view class a `hitTest:` that passes the mouse to a page below it (see
/// [`hit_test`]). GPUI's class doesn't implement one, so this adds the method to it and calls
/// NSView's own.
fn install_hit_test(gpui_view: &NSView) {
    static INSTALLED: Once = Once::new();
    INSTALLED.call_once(|| {
        let class = gpui_view.class();
        if class == NSView::class() {
            return;
        }
        let imp = hit_test as extern "C-unwind" fn(&NSView, Sel, NSPoint) -> *mut NSView;
        // SAFETY: `hit_test` has `hitTest:`'s signature (an object from a point), matching the
        // type encoding; `class` is GPUI's view class, which inherits NSView's method and adds
        // none of its own, so this overrides it for GPUI's views only.
        unsafe {
            let imp: Imp = std::mem::transmute(imp);
            objc2::ffi::class_addMethod(
                class as *const _ as *mut _,
                objc2::sel!(hitTest:),
                imp,
                c"@@:{CGPoint=dd}".as_ptr(),
            );
        }
    });
}

/// GPUI's view's `hitTest:`: nothing (so AppKit looks at the views below, the page among them)
/// where a page shows through GPUI's drawing and GPUI draws nothing above it that takes the
/// mouse; else what NSView's own says. `at` is in the superview's coordinates.
extern "C-unwind" fn hit_test(this: &NSView, cmd: Sel, at: NSPoint) -> *mut NSView {
    let Some(method) = NSView::class().instance_method(cmd) else { return std::ptr::null_mut() };
    // SAFETY: NSView's `hitTest:` has this signature.
    let own: extern "C-unwind" fn(&NSView, Sel, NSPoint) -> *mut NSView =
        unsafe { std::mem::transmute(method.implementation()) };
    let hit = own(this, cmd, at);
    if !std::ptr::eq(hit, this) {
        return hit;
    }
    // SAFETY: AppKit hit-tests on the main thread.
    let superview = unsafe { this.superview() };
    let local = this.convertPoint_fromView(at, superview.as_deref());
    let y = if this.isFlipped() { local.y } else { this.frame().size.height - local.y };
    if crate::view::passes_to_page(this, point(px(local.x as f32), px(y as f32))) {
        std::ptr::null_mut()
    } else {
        hit
    }
}

/// Watches what AppKit sends straight to the page and GPUI must see too: clicks on the page, and
/// the shortcuts with Control or a function key, which AppKit never offers GPUI while the page
/// has the keyboard. Dropping the value stops watching.
pub(crate) struct PageEvents {
    monitor: Retained<AnyObject>,
}

impl Drop for PageEvents {
    fn drop(&mut self) {
        // SAFETY: `monitor` was returned by `addLocalMonitorForEventsMatchingMask:handler:`.
        unsafe { NSEvent::removeMonitor(&self.monitor) };
    }
}

/// See [`PageEvents`]. A click on the page also moves GPUI focus to it and is dispatched to
/// GPUI (as `linux::forward_mouse_down` does on Linux), so clicks outside a GPUI popover close it.
pub(crate) fn watch_page(page: Rc<Page>, focus_handle: FocusHandle, window: &Window, cx: &App) -> Option<PageEvents> {
    let view = page.webview.webview();
    let handle = window.window_handle();
    let cx = cx.to_async();
    // The buttons pressed on the page whose release GPUI has not received yet.
    let pressed = Cell::new(0u64);
    // The last key WebKit took as a key equivalent (page_key_equivalent): one the page didn't
    // use comes back (WebKit sends it to the app again), and goes no further.
    let offered: std::cell::RefCell<Option<Retained<NSEvent>>> = std::cell::RefCell::new(None);
    let block = RcBlock::new(move |event: NonNull<NSEvent>| -> *mut NSEvent {
        // SAFETY: AppKit passes a valid event and runs local monitors on the main thread.
        let ns_event = unsafe { event.as_ref() };
        if ns_event.r#type() == NSEventType::KeyDown {
            if offered.borrow().as_deref().is_some_and(|e| std::ptr::eq(e, ns_event)) {
                offered.borrow_mut().take();
                return std::ptr::null_mut();
            }
            let mut cx = cx.clone();
            return if shortcut_to_gpui(&view, ns_event, |keystroke| {
                handle.update(&mut cx, |_, window, cx| window.dispatch_keystroke(keystroke, cx)).unwrap_or(false)
            }) || page_key_equivalent(&view, ns_event).then(|| {
                // SAFETY: AppKit's event, valid here; retained, it outlives this call.
                *offered.borrow_mut() = unsafe { Retained::retain(event.as_ptr()) };
            }).is_some()
            {
                std::ptr::null_mut()
            } else {
                event.as_ptr()
            };
        }
        if let Some((input, focus)) = page_input(&view, ns_event, true, &pressed) {
            let focus_handle = focus.then(|| focus_handle.clone());
            // The monitor runs inside AppKit's event dispatch; update GPUI once it is done.
            cx.spawn(async move |cx| {
                handle.update(cx, |_, window, cx| {
                    if let Some(input) = input {
                        window.dispatch_event(input, cx);
                    }
                    // The page has the keyboard now. GPUI focus follows it, so the window's
                    // edit commands reach the page, and moving GPUI focus elsewhere later
                    // gives the keyboard back to the GPUI view.
                    if let Some(focus_handle) = focus_handle {
                        window.focus(&focus_handle, cx);
                    }
                })
            })
            .detach();
        }
        event.as_ptr()
    });
    let mask = NSEventMask::LeftMouseDown
        | NSEventMask::RightMouseDown
        | NSEventMask::OtherMouseDown
        | NSEventMask::LeftMouseUp
        | NSEventMask::RightMouseUp
        | NSEventMask::OtherMouseUp
        | NSEventMask::KeyDown;
    // SAFETY: the handler returns the event it was given (or nil, to drop it), which AppKit
    // keeps alive.
    let monitor = unsafe { NSEvent::addLocalMonitorForEventsMatchingMask_handler(mask, &block) }?;
    Some(PageEvents { monitor })
}

/// A shortcut AppKit gives the page, which has the keyboard, and never offers GPUI: one with
/// Control (not Command: AppKit offers those to GPUI first), or a function key. `dispatch` runs
/// it through GPUI's key bindings and says whether one took it; then the page doesn't get it.
fn shortcut_to_gpui(page: &NSView, event: &NSEvent, dispatch: impl FnOnce(Keystroke) -> bool) -> bool {
    if !page_has_keyboard(page) {
        return false;
    }
    let flags = event.modifierFlags();
    let Some(key) = event.charactersIgnoringModifiers().and_then(|chars| key_name(&chars.to_string())) else {
        return false;
    };
    let function = key.starts_with('f') && key.len() > 1 && key[1..].chars().all(|c| c.is_ascii_digit());
    let control = flags.contains(NSEventModifierFlags::Control);
    if flags.contains(NSEventModifierFlags::Command) || !(control || function) {
        return false;
    }
    let mut text = String::new();
    for (on, name) in [
        (control, "ctrl-"),
        (flags.contains(NSEventModifierFlags::Option), "alt-"),
        (flags.contains(NSEventModifierFlags::Shift), "shift-"),
    ] {
        if on {
            text.push_str(name);
        }
    }
    text.push_str(&key);
    match Keystroke::parse(&text) {
        Ok(keystroke) => dispatch(keystroke),
        Err(_) => false,
    }
}

/// Whether the page has the keyboard (it, or a view inside it, is the first responder).
fn page_has_keyboard(page: &NSView) -> bool {
    page.window()
        .and_then(|window| window.firstResponder())
        .is_some_and(|responder| responder.downcast_ref::<NSView>().is_some_and(|view| view.isDescendantOf(page)))
}

/// A key without Command that AppKit offers as a key equivalent (the arrows, Home, End, Page
/// Up/Down, forward Delete: the function keys), run through WKWebView's own
/// `performKeyEquivalent:`, which is where WebKit takes them; true when it did, and then the
/// event goes no further. Wry's page (a child page) answers NO to every key equivalent, so that
/// the app's menu gets its shortcuts, and these keys then reached the page as text: an arrow
/// typed a private-use character (U+F700…) into an input.
fn page_key_equivalent(page: &NSView, event: &NSEvent) -> bool {
    let flags = event.modifierFlags();
    if !flags.contains(NSEventModifierFlags::Function) || flags.contains(NSEventModifierFlags::Command) {
        return false;
    }
    if !page_has_keyboard(page) {
        return false;
    }
    let Some(class) = AnyClass::get(c"WKWebView") else { return false };
    let object: &AnyObject = page;
    // SAFETY: the page is a WKWebView (wry's subclass of it), on the main thread, and
    // `performKeyEquivalent:` takes an event and returns a BOOL.
    let handled: Bool = unsafe { objc2::msg_send![super(object, class), performKeyEquivalent: event] };
    handled.as_bool()
}

/// GPUI's name for a key from AppKit's `charactersIgnoringModifiers`.
fn key_name(chars: &str) -> Option<String> {
    let c = chars.chars().next()?;
    Some(match c as u32 {
        0x09 | 0x19 => "tab".into(),
        0x0d | 0x03 => "enter".into(),
        0x1b => "escape".into(),
        0x20 => "space".into(),
        0x7f | 0x08 => "backspace".into(),
        0xf700 => "up".into(),
        0xf701 => "down".into(),
        0xf702 => "left".into(),
        0xf703 => "right".into(),
        0xf728 => "delete".into(),
        0xf729 => "home".into(),
        0xf72b => "end".into(),
        0xf72c => "pageup".into(),
        0xf72d => "pagedown".into(),
        n @ 0xf704..=0xf726 => format!("f{}", n - 0xf704 + 1),
        n if n < 0x20 => return None,
        _ => c.to_lowercase().collect(),
    })
}

/// What a mouse event means for GPUI: the input to dispatch, if any, and whether GPUI focus
/// moves to the page. `pressed` holds the buttons pressed on the page and not yet released.
fn page_input(
    page: &NSView,
    event: &NSEvent,
    forward_input: bool,
    pressed: &Cell<u64>,
) -> Option<(Option<PlatformInput>, bool)> {
    let (button, down) = match event.r#type() {
        NSEventType::LeftMouseDown => (MouseButton::Left, true),
        NSEventType::RightMouseDown => (MouseButton::Right, true),
        NSEventType::OtherMouseDown => (MouseButton::Middle, true),
        NSEventType::LeftMouseUp => (MouseButton::Left, false),
        NSEventType::RightMouseUp => (MouseButton::Right, false),
        NSEventType::OtherMouseUp => (MouseButton::Middle, false),
        _ => return None,
    };
    let bit = 1u64.checked_shl(event.buttonNumber() as u32).unwrap_or(0);
    let mtm = MainThreadMarker::new()?;
    let window = event.window(mtm)?;
    if page.window().as_deref().map(|w| w as *const _) != Some(&*window as *const _) {
        return None;
    }
    let content = window.contentView()?;
    let location = event.locationInWindow();
    if down {
        // SAFETY: runs on the main thread; the content view's superview is the window's frame
        // view.
        let frame = unsafe { content.superview() };
        let in_frame = frame.map_or(location, |frame| {
            frame.convertPoint_fromView(location, None)
        });
        if !content.hitTest(in_frame)?.isDescendantOf(page) {
            return None;
        }
        if !forward_input {
            return Some((None, true));
        }
        pressed.set(pressed.get() | bit);
    } else {
        if !forward_input || pressed.get() & bit == 0 {
            return None;
        }
        pressed.set(pressed.get() & !bit);
    }
    let local = content.convertPoint_fromView(location, None);
    let y = if content.isFlipped() {
        local.y
    } else {
        content.frame().size.height - local.y
    };
    let position = point(px(local.x as f32), px(y as f32));
    let modifiers = modifiers(event.modifierFlags());
    let click_count = event.clickCount().max(1) as usize;
    let input = if down {
        PlatformInput::MouseDown(MouseDownEvent {
            button,
            position,
            modifiers,
            click_count,
            first_mouse: false,
        })
    } else {
        PlatformInput::MouseUp(MouseUpEvent {
            button,
            position,
            modifiers,
            click_count,
        })
    };
    Some((Some(input), down))
}

fn modifiers(flags: NSEventModifierFlags) -> Modifiers {
    Modifiers {
        control: flags.contains(NSEventModifierFlags::Control),
        alt: flags.contains(NSEventModifierFlags::Option),
        shift: flags.contains(NSEventModifierFlags::Shift),
        platform: flags.contains(NSEventModifierFlags::Command),
        function: flags.contains(NSEventModifierFlags::Function),
    }
}

/// Give the keyboard back to the GPUI view, if the page has it.
///
/// Wry's `focus_parent` makes the GPUI view the first responder unconditionally, so it would
/// also take the keyboard from another page in the same window.
pub(crate) fn release_keyboard(webview: &wry::WebView) {
    let page = webview.webview();
    let has_keyboard = page
        .window()
        .and_then(|window| window.firstResponder())
        .is_some_and(|responder| {
            responder
                .downcast_ref::<NSView>()
                .is_some_and(|view| view.isDescendantOf(&page))
        });
    if has_keyboard {
        let _ = webview.focus_parent();
    }
}

/// Run a standard AppKit edit command, such as `copy:`, on the page.
pub(crate) fn perform_edit_command(webview: &wry::WebView, command: Sel) {
    let page = webview.webview();
    if page.respondsToSelector(command) {
        // SAFETY: the page responds to `command`, an `NSResponder` edit action taking a sender.
        let _: *mut AnyObject = unsafe {
            objc2::msg_send![&*page, performSelector: command, withObject: None::<&AnyObject>]
        };
    }
}

/// Give the page an appearance of its own; `None` inherits the window's again.
pub(crate) fn set_theme(webview: &wry::WebView, theme: wry::Theme) {
    use objc2_app_kit::{
        NSAppearance, NSAppearanceCustomization as _, NSAppearanceNameAqua,
        NSAppearanceNameDarkAqua,
    };
    use wry::WebViewExtMacOS as _;

    let name = match theme {
        wry::Theme::Dark => Some(unsafe { NSAppearanceNameDarkAqua }),
        wry::Theme::Light => Some(unsafe { NSAppearanceNameAqua }),
        _ => None,
    };
    let appearance = name.and_then(NSAppearance::appearanceNamed);
    webview.webview().setAppearance(appearance.as_deref());
}
