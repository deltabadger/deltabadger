//! What Turbo and the compiled JS expect from the server: `<turbo-stream>` elements exactly as
//! turbo-rails' tag builder writes them, the app's custom actions (`redirect`, `reload`, `add_class`,
//! `remove_class`, rust/web/javascript/controllers/application.js), and frame requests.
use super::i18n::escape;
use axum::http::HeaderMap;

/// `Mime[:turbo_stream]`, with the charset 2.x adds to a response.
pub const CONTENT_TYPE: &str = "text/vnd.turbo-stream.html; charset=utf-8";

/// replace, update, append, prepend: `content` is trusted markup, `target` is escaped.
pub fn stream(action: &str, target: &str, content: &str) -> String {
    format!("<turbo-stream action=\"{}\" target=\"{}\"><template>{content}</template></turbo-stream>", escape(action), escape(target))
}

/// `replace` of whatever matches a CSS selector, for an element without an id. A response's only: the cable's mailbox
/// reads one target.
pub fn replace_all(targets: &str, content: &str) -> String {
    format!("<turbo-stream action=\"replace\" targets=\"{}\"><template>{content}</template></turbo-stream>", escape(targets))
}

/// `replace` with `method="morph"`: the target is morphed into `content`, so a controller on it stays connected. Written
/// after the target, so the mailbox still reads it as a `replace` of that target (`cable::replaced_target`).
pub fn morph(target: &str, content: &str) -> String {
    format!("<turbo-stream action=\"replace\" target=\"{}\" method=\"morph\"><template>{content}</template></turbo-stream>", escape(target))
}

pub fn remove(target: &str) -> String {
    format!("<turbo-stream action=\"remove\" target=\"{}\"></turbo-stream>", escape(target))
}

/// SharedHelper#turbo_stream_page_refresh.
pub fn refresh() -> &'static str {
    "<turbo-stream action=\"refresh\"></turbo-stream>"
}

/// SharedHelper#turbo_stream_redirect: the target is the URL to visit.
pub fn redirect(url: &str) -> String {
    stream("redirect", url, "")
}

/// SharedHelper#turbo_stream_reload: a full page load of the URL, so no permanent node survives it.
pub fn reload(url: &str) -> String {
    stream("reload", url, "")
}

/// SharedHelper#turbo_stream_prepend_flash; `flash` is the markup of flash::render.
pub fn prepend_flash(flash: &str) -> String {
    stream("prepend", "flash", flash)
}

fn class_action(action: &str, target: &str, class_name: &str) -> String {
    format!("<turbo-stream class-name=\"{}\" action=\"{action}\" target=\"{}\"><template></template></turbo-stream>", escape(class_name), escape(target))
}

pub fn add_class(target: &str, class_name: &str) -> String {
    class_action("add_class", target, class_name)
}

pub fn remove_class(target: &str, class_name: &str) -> String {
    class_action("remove_class", target, class_name)
}

/// The id of the frame a request was made for; such a request gets turbo-rails' minimal frame layout.
/// Whether the request's Accept names a Turbo Stream (`request.format.turbo_stream?`'s media type).
pub fn accepts_stream(headers: &HeaderMap) -> bool {
    headers.get_all(axum::http::header::ACCEPT).iter().filter_map(|v| v.to_str().ok()).any(|v| v.split(',').any(|m| m.split(';').next().is_some_and(|m| m.trim() == "text/vnd.turbo-stream.html")))
}

pub fn frame(headers: &HeaderMap) -> Option<&str> {
    headers.get("turbo-frame").and_then(|v| v.to_str().ok())
}
