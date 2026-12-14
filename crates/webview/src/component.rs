//! A native web page in a mod: `WebViewState(url)` owns the page, so what it has loaded, its
//! history and its scroll survive renders; `WebView(state)` places it in the layout.
//!
//!   this.page = WebViewState("http://127.0.0.1:4000/");
//!   WebView(this.page).size_full().on_message((text, cx) => …).on_load((url, cx) => …)
//!   this.page.evaluate_script("receive(" + JSON.stringify(data) + ")");
//!
//! The page talks to the mod with `window.ipc.postMessage(text)`; the mod answers with
//! `evaluate_script`. Only `http` and `https` documents load (and `about:`, which the engine
//! uses while it sets up): never `file:` or an app's URL scheme, by script or by the page's own
//! navigation.
//!
//! Adapted from gpui-component's script binding (Apache-2.0), without its network grants:
//! Pastora's mods are the person's own.

use std::{cell::RefCell, rc::Rc, sync::Arc};

use gpui_shell::{
    ArgumentDescriptor, ArgumentSchema, ComponentArgument, ComponentCallback, ComponentCallbackArgument,
    ComponentDataValue, ComponentDescriptor, ComponentMaterializer, ComponentPayload, ComponentRegistry,
    ConstructorDescriptor, MaterializeRequest, MethodDescriptor, RegistryError, StateDescriptor,
    StateMethodDescriptor, anyhow,
    gpui::{self, AppContext as _, Entity, IntoElement as _, ParentElement as _, Refineable as _, Styled as _, Task},
};

use crate::view::WebView;

/// Events a page may queue before the mod has taken them; later ones are dropped with a warning.
const EVENT_QUEUE: usize = 4096;
/// The largest page message delivered to the mod, in bytes.
const MESSAGE_LIMIT: usize = 8 * 1024 * 1024;

enum PageEvent {
    /// Text the page sent with `window.ipc.postMessage`.
    Message(String),
    /// The URL of a document that finished loading.
    Load(String),
}

/// The mod's listeners from its latest render.
#[derive(Default)]
struct Listeners {
    message: Option<ComponentCallback>,
    load: Option<ComponentCallback>,
    drop: Option<ComponentCallback>,
}

#[derive(Clone)]
struct WebViewHandle {
    view: Entity<WebView>,
    listeners: Rc<RefCell<Listeners>>,
    _events: Rc<Task<()>>,
}

fn may_load(url: &str) -> bool {
    url.starts_with("about:")
        || wry::http::Uri::try_from(url)
            .is_ok_and(|uri| matches!(uri.scheme_str(), Some("http" | "https")) && uri.host().is_some())
}

fn require_url(url: &str, context: &str) -> anyhow::Result<()> {
    anyhow::ensure!(may_load(url), "{context} expects an http or https URL, got `{url}`");
    Ok(())
}

impl WebViewHandle {
    fn new(url: &str, window: &mut gpui::Window, cx: &mut gpui::App) -> anyhow::Result<Self> {
        let (sender, receiver) = async_channel::bounded::<PageEvent>(EVENT_QUEUE);
        let send = move |event| {
            if sender.try_send(event).is_err() {
                tracing::warn!("dropped a WebView event; the mod is not keeping up");
            }
        };
        let builder = wry::WebViewBuilder::new()
            .with_url(url)
            .with_navigation_handler(|url| {
                let allowed = may_load(&url);
                if !allowed {
                    tracing::warn!("blocked a WebView navigation to `{url}`");
                }
                allowed
            })
            .with_on_page_load_handler({
                let send = send.clone();
                move |event, url| {
                    if matches!(event, wry::PageLoadEvent::Finished) && may_load(&url) {
                        send(PageEvent::Load(url));
                    }
                }
            })
            .with_ipc_handler(move |request| {
                let message = request.into_body();
                if message.len() > MESSAGE_LIMIT {
                    tracing::warn!("dropped a {} byte WebView message; the limit is {MESSAGE_LIMIT}", message.len());
                    return;
                }
                send(PageEvent::Message(message));
            })
            .with_devtools(true);
        let view = WebView::build(builder, window, cx)?;
        let view = cx.new(|_| view);

        let listeners = Rc::new(RefCell::new(Listeners::default()));
        // Paths dragged from a panel and dropped on the page: the mod decides what they mean.
        view.read(cx).set_on_drop(Some(Rc::new({
            let listeners = Rc::downgrade(&listeners);
            move |paths: Vec<String>, window: &mut gpui::Window, cx: &mut gpui::App| {
                let listener = listeners.upgrade().and_then(|l| l.borrow().drop.clone());
                if let Some(listener) = listener {
                    let paths = paths.into_iter().map(ComponentCallbackArgument::String).collect();
                    listener.invoke_and_report_with("WebView drop callback failed", &[ComponentCallbackArgument::Array(paths)], window, cx);
                }
            }
        })));
        let events = window.spawn(cx, {
            let listeners = listeners.clone();
            async move |cx| {
                // The senders live in the native page's handlers, so this ends with the page.
                while let Ok(event) = receiver.recv().await {
                    let (listener, context, text) = match event {
                        PageEvent::Message(text) => (listeners.borrow().message.clone(), "WebView message callback failed", text),
                        PageEvent::Load(text) => (listeners.borrow().load.clone(), "WebView load callback failed", text),
                    };
                    let Some(listener) = listener else { continue };
                    let delivered = cx.update(|window, cx| {
                        listener.invoke_and_report_with(context, &[ComponentCallbackArgument::String(text)], window, cx);
                    });
                    if delivered.is_err() {
                        break;
                    }
                }
            }
        });
        Ok(Self { view, listeners, _events: Rc::new(events) })
    }
}

fn string_argument<'a>(arguments: &'a [ComponentDataValue], context: &str) -> anyhow::Result<&'a str> {
    match arguments {
        [ComponentDataValue::String(value)] => Ok(value),
        _ => anyhow::bail!("{context} expects one string"),
    }
}

fn bool_argument(arguments: &[ComponentDataValue], context: &str) -> anyhow::Result<bool> {
    match arguments {
        [ComponentDataValue::Boolean(value)] => Ok(*value),
        _ => anyhow::bail!("{context} expects one boolean"),
    }
}

fn state_methods() -> Vec<StateMethodDescriptor> {
    vec![
        StateMethodDescriptor::new::<WebViewHandle>("load_url", "(url: string): void", |state, arguments, _, cx| {
            let url = string_argument(arguments, "WebViewState.load_url")?;
            require_url(url, "WebViewState.load_url")?;
            state.view.read(cx).raw().load_url(url)?;
            Ok(ComponentDataValue::Null)
        }),
        StateMethodDescriptor::new::<WebViewHandle>("url", "(): string", |state, _, _, cx| {
            Ok(ComponentDataValue::String(state.view.read(cx).raw().url()?))
        })
        .with_readonly(true),
        StateMethodDescriptor::new::<WebViewHandle>("reload", "(): void", |state, _, _, cx| {
            state.view.read(cx).raw().reload()?;
            Ok(ComponentDataValue::Null)
        }),
        StateMethodDescriptor::new::<WebViewHandle>("set_zoom", "(zoom: number): void", |state, arguments, _, cx| {
            let zoom = match arguments {
                [ComponentDataValue::Number(zoom)] if zoom.is_finite() && *zoom > 0.0 => *zoom,
                _ => anyhow::bail!("WebViewState.set_zoom expects a positive number, where 1 is the page's natural size"),
            };
            state.view.read(cx).set_zoom(zoom)?;
            Ok(ComponentDataValue::Null)
        }),
        StateMethodDescriptor::new::<WebViewHandle>("zoom", "(): number", |state, _, _, cx| {
            Ok(ComponentDataValue::Number(state.view.read(cx).zoom()))
        })
        .with_readonly(true),
        StateMethodDescriptor::new::<WebViewHandle>(
            "set_theme",
            "(theme: \"light\" | \"dark\" | \"system\"): void",
            |state, arguments, _, cx| {
                let theme = match string_argument(arguments, "WebViewState.set_theme")? {
                    "light" => wry::Theme::Light,
                    "dark" => wry::Theme::Dark,
                    "system" => wry::Theme::Auto,
                    other => anyhow::bail!("WebViewState.set_theme expects \"light\", \"dark\" or \"system\", got `{other}`"),
                };
                state.view.read(cx).set_theme(theme);
                Ok(ComponentDataValue::Null)
            },
        ),
        StateMethodDescriptor::new::<WebViewHandle>("set_visible", "(visible: boolean): void", |state, arguments, _, cx| {
            let visible = bool_argument(arguments, "WebViewState.set_visible")?;
            state.view.read(cx).set_visible(visible)?;
            Ok(ComponentDataValue::Null)
        }),
        StateMethodDescriptor::new::<WebViewHandle>("focus", "(): void", |state, _, _, cx| {
            state.view.read(cx).focus()?;
            Ok(ComponentDataValue::Null)
        }),
        StateMethodDescriptor::new::<WebViewHandle>("evaluate_script", "(script: string): void", |state, arguments, _, cx| {
            let script = string_argument(arguments, "WebViewState.evaluate_script")?;
            state.view.read(cx).raw().evaluate_script(script)?;
            Ok(ComponentDataValue::Null)
        }),
    ]
}

#[derive(Clone)]
enum Op {
    Message(ComponentArgument),
    Load(ComponentArgument),
    Drop(ComponentArgument),
}

struct Materializer;
impl ComponentMaterializer for Materializer {
    fn materialize(&self, mut request: MaterializeRequest<'_>) -> anyhow::Result<gpui::AnyElement> {
        let argument = request
            .payload()
            .downcast_ref::<ComponentArgument>()
            .ok_or_else(|| anyhow::anyhow!("WebView received an incompatible payload"))?
            .clone();
        anyhow::ensure!(request.children_len() == 0, "WebView does not accept children");
        let mut listeners = Listeners::default();
        let ops: Vec<Op> = request.methods().filter_map(|method| method.payload().downcast_ref::<Op>().cloned()).collect();
        for op in ops {
            match op {
                Op::Message(callback) => listeners.message = Some(request.resolve_callback(&callback)?),
                Op::Load(callback) => listeners.load = Some(request.resolve_callback(&callback)?),
                Op::Drop(callback) => listeners.drop = Some(request.resolve_callback(&callback)?),
            }
        }
        let handle = request.with_state::<WebViewHandle, _>(&argument, |state| {
            // A render that drops a listener stops its delivery.
            *state.listeners.borrow_mut() = listeners;
            state.clone()
        })?;
        // Shrinkable below the page's last size, as a split or dock resizes it.
        let mut container = gpui::div().min_w(gpui::px(0.)).min_h(gpui::px(0.)).child(handle.view);
        container.style().refine(&request.take_style());
        Ok(container.into_any_element())
    }
}

pub(crate) fn register(registry: &mut ComponentRegistry) -> Result<(), RegistryError> {
    registry.register_state(
        StateDescriptor::new(
            "WebViewState",
            "WebViewState",
            vec![ArgumentDescriptor::new("url", ArgumentSchema::String)],
            |args, window, cx| match args {
                [ComponentArgument::String(url)] => {
                    require_url(url, "WebViewState").map_err(|error| error.to_string())?;
                    WebViewHandle::new(url, window, cx)
                        .map(|state| Box::new(state) as _)
                        .map_err(|error| format!("WebViewState could not create a page: {error:#}"))
                }
                _ => Err("WebViewState expects one http or https URL".into()),
            },
        )
        .with_methods(state_methods())
        .with_documentation(
            "A retained native web page (macOS WebKit) loaded from an http or https URL. The page posts text to the mod with `window.ipc.postMessage(text)`; the mod runs code in it with `evaluate_script`.",
        ),
    )?;
    registry.register(
        ComponentDescriptor::new("WebView", Arc::new(Materializer))
            .with_constructors(vec![ConstructorDescriptor::new(
                "WebView",
                vec![ArgumentDescriptor::new("state", ArgumentSchema::Entity("WebViewState"))],
                |args| match args {
                    [argument @ ComponentArgument::Entity { .. }] => Ok(ComponentPayload::new(argument.clone())),
                    _ => Err("WebView expects one WebViewState".into()),
                },
            )])
            .with_methods(vec![
                MethodDescriptor::new(
                    "on_message",
                    vec![ArgumentDescriptor::new("listener", ArgumentSchema::Callback("(message: string, cx: Context) => void"))],
                    |args| match args {
                        [argument @ ComponentArgument::Callback(_)] => Ok(ComponentPayload::new(Op::Message(argument.clone()))),
                        _ => Err("WebView.on_message expects a listener".into()),
                    },
                )
                .with_documentation("Receives the text a page sends with `window.ipc.postMessage(text)`."),
                MethodDescriptor::new(
                    "on_load",
                    vec![ArgumentDescriptor::new("listener", ArgumentSchema::Callback("(url: string, cx: Context) => void"))],
                    |args| match args {
                        [argument @ ComponentArgument::Callback(_)] => Ok(ComponentPayload::new(Op::Load(argument.clone()))),
                        _ => Err("WebView.on_load expects a listener".into()),
                    },
                )
                .with_documentation("Receives the URL of each document that finishes loading."),
                MethodDescriptor::new(
                    "on_drop_paths",
                    vec![ArgumentDescriptor::new("listener", ArgumentSchema::Callback("(paths: string[], cx: Context) => void"))],
                    |args| match args {
                        [argument @ ComponentArgument::Callback(_)] => Ok(ComponentPayload::new(Op::Drop(argument.clone()))),
                        _ => Err("WebView.on_drop_paths expects a listener".into()),
                    },
                )
                .with_documentation(
                    "Receives the paths of files dragged from a panel (`drag_paths`) and dropped on the page. Files dragged from the Finder go to the page itself, as a browser drop.",
                ),
            ])
            .with_documentation(
                "Places a WebViewState's page in the layout; style sizes it, children are rejected. The page is a native view: it is hidden while its tab isn't shown, and cut out where the window draws menus, dialogs or toasts above it.",
            ),
    )?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::may_load;

    #[test]
    fn only_web_documents_load() {
        for allowed in ["http://127.0.0.1:4000/", "https://example.com", "about:blank"] {
            assert!(may_load(allowed), "refused {allowed}");
        }
        for denied in ["", "file:///etc/passwd", "javascript:alert(1)", "data:text/html,<p>x</p>", "https://", "vscode://x"] {
            assert!(!may_load(denied), "accepted {denied}");
        }
    }
}
