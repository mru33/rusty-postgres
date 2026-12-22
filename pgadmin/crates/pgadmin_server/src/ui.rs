//! UI asset resolution.
//!
//! When an Angular build is present it is served from disk; otherwise the
//! embedded shell in [`crate::assets`] is used. The build directory is
//! [`UI_DIST_ENV`] if set, else [`DEFAULT_UI_DIST`] relative to the process
//! working directory.
//!
//! Disk paths are confined to the build root: NUL bytes, absolute paths,
//! `..` components and symlinks that resolve outside the root are rejected.

use std::fs;
use std::path::{Component, Path, PathBuf};

use crate::assets;

/// Environment variable overriding the UI build directory.
pub const UI_DIST_ENV: &str = "PGADMIN_UI_DIST";
/// Default UI build directory, relative to the process working directory.
pub const DEFAULT_UI_DIST: &str = "pgadmin/ui/dist/ui";
/// Largest asset read from disk.
pub const MAX_ASSET_BYTES: u64 = 32 * 1024 * 1024;

const HTML: &str = "text/html; charset=utf-8";
const JS: &str = "text/javascript; charset=utf-8";
const CSS: &str = "text/css; charset=utf-8";
const ICO: &str = "image/x-icon";
const SVG: &str = "image/svg+xml";
const JSON: &str = "application/json";
const WOFF2: &str = "font/woff2";

/// A response body plus its content type.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    /// MIME type including any charset parameter.
    pub content_type: &'static str,
    /// File contents.
    pub body: Vec<u8>,
}

impl Asset {
    /// Creates an asset.
    pub fn new(content_type: &'static str, body: impl Into<Vec<u8>>) -> Self {
        Self {
            content_type,
            body: body.into(),
        }
    }
}

/// Resolves UI requests to the Angular build or the embedded shell.
#[derive(Debug, Clone)]
pub struct UiAssets {
    root: Option<PathBuf>,
}

impl UiAssets {
    /// Uses only the embedded shell.
    pub fn embedded() -> Self {
        Self { root: None }
    }

    /// Serves from `root` when it contains an `index.html`, else falls back to
    /// the embedded shell.
    pub fn discover(root: impl Into<PathBuf>) -> Self {
        let root = root.into();
        if root.join("index.html").is_file() {
            Self::from_directory(root)
        } else {
            Self::embedded()
        }
    }

    /// Configures the build directory from the environment.
    pub fn from_env() -> Self {
        let root = std::env::var(UI_DIST_ENV)
            .ok()
            .filter(|value| !value.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from(DEFAULT_UI_DIST));
        Self::discover(root)
    }

    /// Serves from `root`, falling back to the embedded index if the directory
    /// has no `index.html`.
    pub fn from_directory(root: impl Into<PathBuf>) -> Self {
        Self {
            root: Some(root.into()),
        }
    }

    /// Whether a build directory is configured.
    pub fn is_directory(&self) -> bool {
        self.root.is_some()
    }

    /// Resolves a request path such as `/` or `/assets/main.js`.
    ///
    /// Returns `None` when the path maps to no asset, which the HTTP layer
    /// turns into a `404`.
    pub fn serve(&self, path: &str) -> Option<Asset> {
        if path.contains('\0') || path.starts_with("//") {
            return None;
        }
        let Some(root) = &self.root else {
            return self.serve_embedded(path);
        };
        let relative = path.trim_start_matches('/');
        if relative.is_empty() {
            return Some(self.index());
        }
        if let Some(asset) = read_asset(root, Path::new(relative)) {
            return Some(asset);
        }
        // Single-page application fallback: routes without a file extension
        // are handled by the client router; missing files stay 404.
        if Path::new(relative).extension().is_some() {
            None
        } else {
            Some(self.index())
        }
    }

    fn serve_embedded(&self, path: &str) -> Option<Asset> {
        if path == "/" || path == "/index.html" {
            return Some(self.index());
        }
        let name = path.strip_prefix("/static/")?;
        assets::get(name).map(|(content_type, body)| Asset::new(content_type, body.as_bytes()))
    }

    fn index(&self) -> Asset {
        if let Some(root) = &self.root
            && let Some(asset) = read_asset(root, Path::new("index.html"))
        {
            return asset;
        }
        Asset::new(HTML, assets::INDEX_HTML.as_bytes())
    }
}

impl Default for UiAssets {
    fn default() -> Self {
        Self::from_env()
    }
}

/// Guesses a MIME type from a file extension.
pub fn mime_for(path: &Path) -> &'static str {
    let extension = path
        .extension()
        .and_then(|value| value.to_str())
        .unwrap_or("")
        .to_ascii_lowercase();
    match extension.as_str() {
        "html" | "htm" => HTML,
        "js" | "mjs" => JS,
        "css" => CSS,
        "ico" => ICO,
        "svg" => SVG,
        "json" | "map" => JSON,
        "woff2" => WOFF2,
        "woff" => "font/woff",
        "ttf" => "font/ttf",
        "png" => "image/png",
        "jpg" | "jpeg" => "image/jpeg",
        "webp" => "image/webp",
        "gif" => "image/gif",
        "wasm" => "application/wasm",
        "txt" => "text/plain; charset=utf-8",
        _ => "application/octet-stream",
    }
}

fn read_asset(root: &Path, relative: &Path) -> Option<Asset> {
    if relative.as_os_str().is_empty() || relative.is_absolute() {
        return None;
    }
    if !relative
        .components()
        .all(|component| matches!(component, Component::Normal(_)))
    {
        return None;
    }
    let canonical_root = root.canonicalize().ok()?;
    let canonical = canonical_root.join(relative).canonicalize().ok()?;
    if !canonical.starts_with(&canonical_root) {
        return None;
    }
    let metadata = fs::metadata(&canonical).ok()?;
    if !metadata.is_file() || metadata.len() > MAX_ASSET_BYTES {
        return None;
    }
    let body = fs::read(&canonical).ok()?;
    Some(Asset::new(mime_for(&canonical), body))
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TempDir(PathBuf);

    impl TempDir {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!("pgadmin-ui-{}", crate::random::token(8)));
            fs::create_dir_all(&path).expect("temp dir");
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }

        fn write(&self, name: &str, contents: &[u8]) {
            let path = self.0.join(name);
            if let Some(parent) = path.parent() {
                fs::create_dir_all(parent).expect("parent");
            }
            fs::write(path, contents).expect("write");
        }
    }

    impl Drop for TempDir {
        fn drop(&mut self) {
            let _ = fs::remove_dir_all(&self.0);
        }
    }

    #[test]
    fn embedded_serves_index_and_static() {
        let ui = UiAssets::embedded();
        assert!(!ui.is_directory());
        let index = ui.serve("/").expect("index");
        assert_eq!(index.content_type, HTML);
        assert!(
            String::from_utf8(index.body)
                .unwrap()
                .contains("SQL editor")
        );
        let script = ui.serve("/static/app.js").expect("script");
        assert_eq!(script.content_type, JS);
        let style = ui.serve("/static/style.css").expect("style");
        assert_eq!(style.content_type, CSS);
        assert!(ui.serve("/missing").is_none());
    }

    #[test]
    fn discover_missing_build_falls_back_to_embedded() {
        let ui = UiAssets::discover("/definitely/not/a/ui/build");
        assert!(!ui.is_directory());
        assert!(ui.serve("/").is_some());
    }

    #[test]
    fn discover_existing_build_uses_directory() {
        let dir = TempDir::new();
        dir.write("index.html", b"ANGULAR INDEX");
        let ui = UiAssets::discover(dir.path());
        assert!(ui.is_directory());
        assert_eq!(ui.serve("/").expect("index").body, b"ANGULAR INDEX");
    }

    #[test]
    fn directory_spa_fallback_serves_index_for_routes() {
        let dir = TempDir::new();
        dir.write("index.html", b"ANGULAR INDEX");
        let ui = UiAssets::from_directory(dir.path());
        assert_eq!(
            ui.serve("/dashboard/settings").expect("fallback").body,
            b"ANGULAR INDEX"
        );
        assert!(
            ui.serve("/missing.js").is_none(),
            "files must not fall back"
        );
    }

    #[test]
    fn directory_serves_expected_mime_types() {
        let dir = TempDir::new();
        dir.write("index.html", b"index");
        for name in [
            "main.js",
            "styles.css",
            "favicon.ico",
            "logo.svg",
            "manifest.json",
            "font.woff2",
        ] {
            dir.write(name, b"x");
        }
        let ui = UiAssets::from_directory(dir.path());
        assert_eq!(ui.serve("/main.js").unwrap().content_type, JS);
        assert_eq!(ui.serve("/styles.css").unwrap().content_type, CSS);
        assert_eq!(ui.serve("/favicon.ico").unwrap().content_type, ICO);
        assert_eq!(ui.serve("/logo.svg").unwrap().content_type, SVG);
        assert_eq!(ui.serve("/manifest.json").unwrap().content_type, JSON);
        assert_eq!(ui.serve("/font.woff2").unwrap().content_type, WOFF2);
    }

    #[test]
    fn directory_serves_index_directly() {
        let dir = TempDir::new();
        dir.write("index.html", b"ROOT INDEX");
        let ui = UiAssets::from_directory(dir.path());
        assert_eq!(ui.serve("/index.html").unwrap().body, b"ROOT INDEX");
    }

    #[test]
    fn traversal_and_nul_are_rejected() {
        let dir = TempDir::new();
        dir.write("index.html", b"index");
        let ui = UiAssets::from_directory(dir.path());
        assert!(ui.serve("/../Cargo.toml").is_none());
        assert!(ui.serve("/assets/../../Cargo.toml").is_none());
        assert!(ui.serve("/a\0b.js").is_none());
        assert!(ui.serve("//etc/passwd").is_none());
    }

    #[cfg(unix)]
    #[test]
    fn symlink_escape_is_rejected() {
        let dir = TempDir::new();
        dir.write("index.html", b"index");
        let outside = TempDir::new();
        outside.write("secret.txt", b"secret");
        std::os::unix::fs::symlink(outside.path(), dir.path().join("escape")).expect("symlink");
        let ui = UiAssets::from_directory(dir.path());
        assert!(ui.serve("/escape/secret.txt").is_none());
    }

    #[test]
    fn mime_guessing_covers_unknown_extensions() {
        assert_eq!(mime_for(Path::new("a.unknown")), "application/octet-stream");
        assert_eq!(mime_for(Path::new("a.WOFF2")), WOFF2);
    }
}
