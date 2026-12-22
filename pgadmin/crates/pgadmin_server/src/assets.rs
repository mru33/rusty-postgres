//! Static assets embedded into the binary with [`include_str!`].

/// The single-page UI shell.
pub const INDEX_HTML: &str = include_str!("../assets/index.html");
/// Client-side behaviour for the UI shell.
pub const APP_JS: &str = include_str!("../assets/app.js");
/// Stylesheet for the UI shell.
pub const STYLE_CSS: &str = include_str!("../assets/style.css");

/// Returns the content type and body for a named asset, if it exists.
pub fn get(name: &str) -> Option<(&'static str, &'static str)> {
    match name {
        "app.js" => Some(("text/javascript; charset=utf-8", APP_JS)),
        "style.css" => Some(("text/css; charset=utf-8", STYLE_CSS)),
        _ => None,
    }
}
