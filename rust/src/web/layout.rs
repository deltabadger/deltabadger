//! Rendering: the per-request context handlers and templates read (`Ctx`), the devise layout and
//! turbo-rails' frame layout, redirects, and the answer for pages this build does not serve.
//! Templates live in rust/templates and were written from 2.x's rendered output.
use super::auth::{Current, User};
use super::session::Session;
use super::{assets, csrf, flash, header_text, i18n, locale, normalize_path, turbo, App, Params, WebError};
use askama::Template;
use axum::extract::Request;
use axum::http::{header, HeaderMap, HeaderValue, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use std::sync::Arc;

/// One request, as handlers and templates see it.
#[derive(Clone)]
pub struct Ctx {
    pub app: App,
    pub params: Arc<Params>,
    pub session: Session,
    pub current: Current,
    /// The request's method after `_method` was applied.
    pub method: Method,
    /// I18n.locale for this request (switch_locale).
    pub locale: &'static str,
    /// The value of `<meta name="csp-nonce">` and of the policy header.
    pub nonce: String,
    pub now: DateTime<Utc>,
    /// The id in a `Turbo-Frame` request header.
    pub turbo_frame: Option<String>,
    /// The request's Accept names `text/vnd.turbo-stream.html` (Turbo's fetch, and the redirect it follows).
    pub stream: bool,
    /// D-SCHEME-SWITCH: the colour scheme the `scheme` cookie names ("space", "warm", "ember" or "forest"), "" for the default. The menu sets
    /// the cookie in the browser; the layouts put it on `<html data-scheme>` so the page paints in it at once.
    pub scheme: &'static str,
    /// D-MODE-SWITCH: "light" or "dark" when the `mode` cookie names one, "" for System (the OS decides). On `<html data-mode>`.
    pub mode: &'static str,
    /// D-SCREEN-SAVER: the bots list's screen saver, after "1", "5" or "15" idle minutes or "never", as the
    /// `screen_saver` cookie names it; "" when it names none (one minute).
    pub screen_saver: &'static str,
}

/// The `scheme` cookie's value when it is one this build draws; anything else is the default.
pub fn scheme(headers: &HeaderMap) -> &'static str {
    cookie(headers, "scheme=", &["space", "warm", "ember", "forest"])
}

/// The `mode` cookie's value when it is "light" or "dark"; anything else is System.
pub fn mode(headers: &HeaderMap) -> &'static str {
    cookie(headers, "mode=", &["light", "dark"])
}

/// The dashboard's layout (3.0): the bots as tiles when the `bots_view` cookie says "grid", else as a table. The dot menu
/// sets it in the browser (bots-view).
pub fn bots_grid(headers: &HeaderMap) -> bool {
    cookie(headers, "bots_view=", &["grid"]) == "grid"
}

/// The `screen_saver` cookie's value when it is one the Settings menu offers; anything else is the default.
pub fn screen_saver(headers: &HeaderMap) -> &'static str {
    cookie(headers, "screen_saver=", &SCREEN_SAVER)
}

/// D-SCREEN-SAVER: the Settings menu's choices, in its order.
pub const SCREEN_SAVER: [&str; 4] = ["never", "1", "5", "15"];

fn cookie(headers: &HeaderMap, prefix: &str, known: &[&'static str]) -> &'static str {
    headers.get_all(header::COOKIE).iter()
        .filter_map(|line| line.to_str().ok())
        .flat_map(|line| line.split(';'))
        .find_map(|pair| pair.trim().strip_prefix(prefix))
        .and_then(|value| known.iter().copied().find(|k| *k == value))
        .unwrap_or("")
}

pub struct Language {
    pub href: String,
    pub label: &'static str,
}

/// layouts/_language_dropdown.html.erb: the names are not translated, and English comes first.
pub(super) const LANGUAGES: [(&str, &str); 15] = [
    ("en", "🇬🇧 English"), ("de", "🇩🇪 Deutsch"), ("nl", "🇳🇱 Nederlands"), ("fr", "🇫🇷 Français"), ("es", "🇪🇸 Español"),
    ("pt", "🇵🇹 Português"), ("it", "🇮🇹 Italiano"), ("pl", "🇵🇱 Polski"), ("ru", "🇷🇺 Русский"), ("cs", "🇨🇿 Čeština"),
    ("sk", "🇸🇰 Slovenčina"), ("da", "🇩🇰 Dansk"), ("sv", "🇸🇪 Svenska"), ("el", "🇬🇷 Ελληνικά"), ("bg", "🇧🇬 Български"),
];

impl Ctx {
    pub fn new(app: App, params: Arc<Params>, session: Session, current: Current, nonce: String, now: DateTime<Utc>, request: &Request) -> Self {
        let locale = locale::switch(params.locale(), current.user().and_then(|u| u.locale.as_deref()));
        let turbo_frame = turbo::frame(request.headers()).map(str::to_string);
        let stream = turbo::accepts_stream(request.headers());
        let (scheme, mode) = (scheme(request.headers()), mode(request.headers()));
        let screen_saver = screen_saver(request.headers());
        Self { app, params, session, current, method: request.method().clone(), locale, nonce, now, turbo_frame, stream, scheme, mode, screen_saver }
    }

    /// The Settings menu's chosen System/Light/Dark option (D-MODE-SWITCH).
    pub fn mode_option(&self) -> &'static str {
        if self.mode.is_empty() { "system" } else { self.mode }
    }

    /// The Settings menu's chosen screen saver option (D-SCREEN-SAVER).
    pub fn screen_saver_option(&self) -> &'static str {
        if self.screen_saver.is_empty() { "1" } else { self.screen_saver }
    }

    pub fn user(&self) -> Option<&User> {
        self.current.user()
    }

    /// The view helper `t` in this request's locale.
    pub fn t(&self, key: &str) -> String {
        i18n::t(self.locale, key, &[])
    }

    /// The desktop app's pages (DELTABADGER_PLATFORM=desktop).
    pub fn desktop(&self) -> bool { self.app.update_platform == crate::jobs::app_update::Platform::Desktop }

    /// The desktop app's launch token (PLAN-B7 r3.4): the app answers only a page that carries the token of the engine
    /// it started. Nothing elsewhere.
    pub fn desktop_launch_meta(&self) -> String {
        match crate::web::refused::ready_token() {
            Some(token) if self.desktop() => format!("<meta name=\"desktop-launch\" content=\"{}\">", i18n::escape(token)),
            _ => String::new(),
        }
    }

    /// The desktop app's update banner (PLAN-B7 §5.2, r4.5), hidden: every state's line is carried here once, and
    /// tauri.js shows the one the app's update agent is in — here and in the Settings row. Nothing elsewhere.
    pub fn desktop_update_banner(&self) -> String {
        if !self.desktop() {
            return String::new();
        }
        const LINES: [&str; 18] = [
            "about", "about_check_only", "downloading", "downloading_percent", "ready", "ready_more", "critical_ready",
            "critical_downloading", "critical_downloading_percent", "failed_download", "failed_verify", "failed_space",
            "failed_install", "deb", "manual", "restart", "try_again", "download_page",
        ];
        // U2/U3's second line names where Quit is (PLAN-B7 r6 Q6): the app menu on macOS, the tray icon's menu elsewhere.
        let key = |k: &str| if k == "ready_more" && !cfg!(target_os = "macos") { "ready_more_tray".to_string() } else { k.to_string() };
        let mut texts: String = LINES.iter().map(|k| format!(" data-text-{}=\"{}\"", k.replace('_', "-"), self.t(&format!("desktop_update.{}", key(k))))).collect();
        for (name, key) in [("checking", "checking"), ("up-to-date", "up_to_date"), ("check-failed", "check_failed"), ("check-now", "check_now")] {
            texts.push_str(&format!(" data-text-{name}=\"{}\"", self.t(&format!("settings.app_update.{key}"))));
        }
        format!(
            "<div id=\"desktop_update\" class=\"salert salert--download hidden\" role=\"status\" data-desktop-update-banner{texts}>\n  <p data-desktop-update-line></p>\n  <p data-desktop-update-more></p>\n  <div>\n    <button type=\"button\" class=\"rbutton rbutton--secondary hidden\" data-desktop-update-action></button>\n    <a class=\"hidden\" target=\"_blank\" rel=\"noopener\" href=\"{}\" data-desktop-update-link>{}</a>\n  </div>\n</div>\n",
            crate::jobs::app_update::RELEASES_URL,
            self.t("desktop_update.download_page")
        )
    }

    /// `t(key, count: n)`.
    pub fn t_count(&self, key: &str, n: i64) -> String {
        i18n::t(self.locale, key, &[("count", i18n::Arg::Count(n))])
    }

    /// A route helper's path under default_url_options: prefixed unless the locale is the default.
    pub fn path(&self, path: &str) -> String {
        locale::path(self.locale, path)
    }

    pub fn asset(&self, logical: &str) -> &'static str {
        assets::path(logical)
    }

    /// SettingsHelper#settings_reopen_src: `?settings=<section>` on a page opens the settings dialog over it
    /// (how a language change comes back to the page it was made on). Only a real section.
    pub fn settings_reopen_src(&self) -> Option<String> {
        let section = self.params.query("settings")?;
        crate::web::settings::SECTIONS.contains(&section).then(|| self.path(&format!("/settings/{section}")))
    }

    /// `current_page?(some_path)`: a GET whose path is exactly what the route helper generates now.
    /// So `/en/bots`, and `/bots` for a user whose saved locale is not English, are not "current".
    pub fn current_page(&self, path: &str) -> bool {
        matches!(self.method, Method::GET | Method::HEAD) && self.path(path) == self.params.full_path
    }

    /// The masked CSRF token for this response; the session gets its token on first use, as in 2.x.
    pub fn csrf_token(&self) -> String {
        let mut session = self.session.lock();
        csrf::masked(session.csrf.get_or_insert_with(csrf::new_token))
    }
    /// `csrf_token` for a page drawn for `scope` and `binding` (`csrf::masked_for`), checked by `csrf::drawn_for`.
    pub fn csrf_token_for(&self, scope: &str, binding: &str) -> String {
        let token = self.session.lock().csrf.get_or_insert_with(csrf::new_token).clone();
        csrf::masked_for(&token, &self.app.keys.session, scope, binding)
    }

    pub fn csrf_verified(&self, headers: &HeaderMap) -> bool {
        let [own, request] = self.app.config.form_origins(headers);
        csrf::verified(self.session.lock().csrf.as_deref(), headers, self.params.authenticity_token(), &[own.as_deref(), request.as_deref()])
    }

    /// The entries of the language dropdown. Which one is left out follows `params[:locale]`, not
    /// the locale in effect: without the parameter English is hidden, whatever the page is in.
    pub fn languages(&self) -> Vec<Language> {
        let query = locale::switch_query(&self.params.query.iter().filter(|(key,_)|!locale::sensitive_query(key)).cloned().collect::<Vec<_>>());
        self.languages_to(|code| locale::switch_path(code, &self.params.route_path, &query))
    }

    /// The dropdown's entries with `href` building each link (`languages` for a locale-scoped page).
    pub fn languages_to(&self, href: impl Fn(&str) -> String) -> Vec<Language> {
        let param = self.params.locale();
        LANGUAGES.iter()
            .filter(|(code, _)| if *code == "en" { param.is_some_and(|p| p != "en") } else { param != Some(code) })
            .map(|(code, label)| Language { href: href(code), label })
            .collect()
    }

    /// layouts/_language_dropdown_full.html.erb's label: the name of the locale in effect, without its flag.
    pub fn language_name(&self) -> &'static str {
        locale::native_name(self.locale)
    }
}

/// A redirect with an empty body. 2.x sends an absolute URL; a path is the same resource and does
/// not depend on knowing the public host.
pub fn redirect(status: StatusCode, location: &str) -> Response {
    let safe=locale::without_secret_query(location);
    let location=safe.as_ref();
    let mut response = (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8")]).into_response();
    if let Ok(value) = HeaderValue::from_str(location) {
        response.headers_mut().insert(header::LOCATION, value);
    }
    response
}

/// A redirect issued by a filter that runs before ApplicationController#set_no_cache, so it carries
/// Rack's `no-cache` even for a signed-in user.
pub fn early_redirect(status: StatusCode, location: &str) -> Response {
    let mut response = redirect(status, location);
    response.headers_mut().insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

/// ApplicationController#handle_unverified_request: say so and go back. Nobody is signed out. The
/// check runs before switch_locale, so the message is English and the fallback is the unprefixed root.
pub fn unverified_request(ctx: &Ctx, headers: &HeaderMap) -> Response {
    flash::set(&ctx.session, flash::ALERT, i18n::text(i18n::DEFAULT, "errors.unverified_request", &[]));
    early_redirect(StatusCode::FOUND, &back(&ctx.app.config, headers).unwrap_or_else(|| "/".to_string()))
}

/// `redirect_back`: the referer's path and query, when the referer is a page of this deployment's
/// own origin (scheme, host and port; 2.x compares the host alone). The path is squeezed first, so
/// the result begins with exactly one slash: a `Location` of `//evil.test/path` would name another host.
pub fn back(config: &super::Config, headers: &HeaderMap) -> Option<String> {
    let referer = header_text(headers, "referer")?;
    let rest = referer.strip_prefix(config.origin(headers)?.as_str())?;
    // "http://bot.example" is also how "http://bot.example.evil.test/" and "http://bot.example@evil.test/" begin.
    // A browser reads a backslash in a Location as a slash, so `/\evil.test` would be `//evil.test`,
    // and it drops tabs and line breaks from a URL before reading it, so `/<tab>/evil.test` would be too.
    if !(rest.is_empty() || rest.starts_with(['/', '?'])) || rest.contains(|c: char| c == '\\' || c.is_ascii_control()) {
        return None;
    }
    let (path, query) = rest.split_once('?').map_or((rest, None), |(path, query)| (path, Some(query)));
    let path = normalize_path(&format!("/{path}"));
    Some(query.map_or(path.clone(), |query| format!("{path}?{query}")))
}

#[derive(Template)]
#[template(path = "layouts/devise.html")]
struct DeviseLayout<'a> {
    v: &'a Ctx,
    csrf: &'a str,
    flash: &'a str,
    body: &'a str,
    /// D-DEVISE-STABLE-TOP: an onboarding page's name (`language`, `setup`), "" for every other devise page.
    onboarding: &'a str,
}

#[derive(Template)]
#[template(path = "layouts/frame.html")]
struct FrameLayout<'a> {
    csrf: &'a str,
    body: &'a str,
}

#[derive(Template)]
#[template(path = "not_ported.html")]
struct NotPorted<'a> {
    frame: &'a str,
    method: &'a str,
    path: &'a str,
    note: Option<&'a str>,
}

#[derive(Template)]
#[template(path = "not_ported_message.html")]
struct NotPortedMessage<'a> {
    method: &'a str,
    path: &'a str,
    /// One line for the owner under the request (PLAN-A23 Q4: why a legacy bot stays as it is).
    note: Option<&'a str>,
}

/// A rendered view on its way into a layout.
pub struct Page<'a> {
    pub status: StatusCode,
    pub body: String,
    /// `flash.now`: shown in this response only.
    pub flash_now: Vec<(&'a str, String)>,
}

pub(super) fn html(status: StatusCode, body: String) -> Response {
    (status, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response()
}

/// A request made for a Turbo frame gets turbo-rails' frame layout: the CSRF meta tags and the view,
/// nothing else. The flash is not rendered, so it stays for the next full page.
pub(crate) fn frame(csrf: &str, page: &Page) -> Result<Response, WebError> {
    Ok(html(page.status, FrameLayout { csrf, body: &page.body }.render()?))
}

/// layouts/devise.html.erb.
pub fn devise(ctx: &Ctx, csrf: &str, page: Page) -> Result<Response, WebError> {
    onboarding(ctx, csrf, page, "")
}

/// The devise layout for an onboarding page (D-DEVISE-STABLE-TOP): `devise--onboarding devise--<name>` on its root, which
/// anchors the block's top where its untouched height would be centred, and Montserrat preloaded (the step is a first visit).
pub fn onboarding(ctx: &Ctx, csrf: &str, page: Page, name: &str) -> Result<Response, WebError> {
    if ctx.turbo_frame.is_some() {
        return frame(csrf, &page);
    }
    let flash = flash::render(&flash::take(&ctx.session, &page.flash_now))?;
    Ok(html(page.status, DeviseLayout { v: ctx, csrf, flash: &flash, body: &page.body, onboarding: name }.render()?))
}

/// The answer for everything 2.x serves and this build does not yet: 501, naming the request.
/// Never a redirect, so a missing page cannot pass for a working one. The message sits in a
/// `<turbo-frame>` with the id the request asked for, so Turbo shows it where the content would have gone. A frame
/// request that also accepts a Turbo Stream (the redirect a nested frame's form submission follows: Turbo renders a stream
/// before it looks at the status, and loads a failed submission into the frame that holds the form) gets the message as a
/// stream that updates that frame instead.
pub fn not_ported_response(method: &Method, path: &str, frame: Option<&str>, stream: bool) -> Response { noted(method, path, frame, stream, None) }

fn noted(method: &Method, path: &str, frame: Option<&str>, stream: bool, note: Option<&str>) -> Response {
    let safe=locale::without_secret_query(path);
    if let (Some(frame), true) = (frame, stream) {
        return match (NotPortedMessage { method: method.as_str(), path: &safe, note }).render() {
            Ok(inner) => (StatusCode::NOT_IMPLEMENTED, [(header::CONTENT_TYPE, turbo::CONTENT_TYPE)], turbo::stream("update", frame, &inner)).into_response(),
            Err(error) => WebError::from(error).into_response(),
        };
    }
    let page = NotPorted { frame: frame.unwrap_or("not-ported"), method: method.as_str(), path:&safe, note };
    match page.render() {
        Ok(body) => html(StatusCode::NOT_IMPLEMENTED, body),
        Err(error) => WebError::from(error).into_response(),
    }
}

/// `not_ported_response` for the request `ctx` holds.
pub fn not_ported_for(ctx: &Ctx) -> Response { not_ported_response(&ctx.method, &ctx.params.fullpath, ctx.turbo_frame.as_deref(), ctx.stream) }

/// ActionController::ParameterMissing: 400 with public/400.html, made below the controllers.
pub fn bad_request() -> Response {
    let body = assets::find("/400.html").map_or(&b"Bad Request"[..], |file| file.body);
    let mut response = (StatusCode::BAD_REQUEST, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response();
    response.extensions_mut().insert(super::headers::BelowControllers);
    response
}

/// A record that is not there for this user, where 2.x lets ActiveRecord::RecordNotFound through:
/// 404 with public/404.html. (2.x in production then redirects to the root; a page that is not
/// there is not made to look like one that is.)
pub fn missing() -> Response {
    let body = assets::find("/404.html").map_or(&b"Not Found"[..], |file| file.body);
    let mut response = (StatusCode::NOT_FOUND, [(header::CONTENT_TYPE, "text/html; charset=utf-8")], body).into_response();
    response.extensions_mut().insert(super::headers::BelowControllers);
    response
}

/// The same answer from a handler that knows why it does not serve a page 2.x serves. The reason
/// goes to the log: the page names the request, which is what its reader can act on.
pub fn refused(ctx: &Ctx, reason: &str) -> Response {
    crate::eline!("deltabadger: {} {} is not served: {reason}", ctx.method, super::hook::mask_hook_path(&locale::without_secret_query(&ctx.params.fullpath)));
    not_ported_for(ctx)
}

/// `refused` with one line for the owner on the page (PLAN-A23 Q4).
pub fn refused_noted(ctx: &Ctx, reason: &str, note: &str) -> Response {
    crate::eline!("deltabadger: {} {} is not served: {reason}", ctx.method, super::hook::mask_hook_path(&locale::without_secret_query(&ctx.params.fullpath)));
    noted(&ctx.method, &ctx.params.fullpath, ctx.turbo_frame.as_deref(), ctx.stream, Some(note))
}

/// The answer to a failed read of a bot: the 501 page when it failed on a stored number this build
/// does not read (`bot::Unreadable`), and the failure itself otherwise.
pub fn or_refused(ctx: &Ctx, error: WebError) -> Result<Response, WebError> {
    if super::bot::unreadable(&error) { Ok(refused(ctx, super::bot::UNREADABLE)) } else { Err(error) }
}

pub async fn not_ported(request: Request) -> Response {
    // The path as it was requested: `entry` has taken the locale prefix off the URI by now. Under /oauth/ and
    // /.well-known/ without its query, where an OAuth client's secret or token may stand under a name the page's
    // redaction (locale::SENSITIVE, 2.x's list) does not know (`client_secret`, `bearer_token`).
    let path = request.extensions().get::<Arc<Params>>().map_or_else(|| request.uri().path().to_string(), |params| {
        // `/de/oauth/…` too: those paths keep their locale segment (locale::UNSCOPED).
        let oauth = params.route_path.split('/').skip(1).take(2).any(|segment| segment == "oauth" || segment == ".well-known");
        if oauth { params.full_path.clone() } else { params.fullpath.clone() }
    });
    not_ported_response(request.method(), &path, header_text(request.headers(), "turbo-frame"), turbo::accepts_stream(request.headers()))
}
