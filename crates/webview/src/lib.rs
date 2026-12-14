//! Pastora's own mod components, imported from `"gpui-component"` (the name the generated
//! typings declare them under): for now a native web page (`WebView`, `WebViewState`), on macOS.

use gpui_shell::{COMPONENT_REGISTRY_API_VERSION, ComponentRegistry, DEFAULT_COMPONENT_MODULE, FrozenComponentRegistry};

#[cfg(target_os = "macos")]
mod component;
#[cfg(target_os = "macos")]
mod macos;
#[cfg(target_os = "macos")]
mod view;

/// What mods import from.
pub const MODULE: &str = DEFAULT_COMPONENT_MODULE;

/// The catalog the script runtime is started with. Empty where there's nothing to offer yet.
pub fn components() -> FrozenComponentRegistry {
    #[cfg(target_os = "macos")]
    {
        let build = || -> Result<FrozenComponentRegistry, gpui_shell::RegistryError> {
            let mut registry = ComponentRegistry::new(COMPONENT_REGISTRY_API_VERSION, MODULE)?;
            component::register(&mut registry)?;
            registry.freeze()
        };
        match build() {
            Ok(registry) => return registry,
            Err(error) => tracing::error!("Pastora's components could not be registered: {error:?}"),
        }
    }
    let _ = (COMPONENT_REGISTRY_API_VERSION, ComponentRegistry::new);
    FrozenComponentRegistry::default()
}

/// The window's last element: once everything else in a frame is laid out, each native page of
/// the window is hidden if the frame didn't draw it (a tab that isn't shown), and cut where the
/// frame draws something above it (menus, dialogs, toasts). Put it last in the window's root.
pub fn frame_end() -> impl gpui_shell::gpui::IntoElement {
    use gpui_shell::gpui::{Styled as _, canvas, deferred};
    // Deferred, at the top priority: drawn after the window's deferred layers (popovers, menus),
    // so their hitboxes are in the frame by then.
    deferred(
        canvas(|_, _, _| {}, |_, _, _window, _cx| {
            #[cfg(target_os = "macos")]
            view::frame_end(_window, _cx);
        })
        .size_0(),
    )
    .with_priority(usize::MAX)
}
