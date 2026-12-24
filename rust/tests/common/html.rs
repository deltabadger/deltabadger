//! The page-parity normaliser: turns a response into lines that are equal exactly when 2.x and Rust
//! sent the same page. Both sides go through this same code.
//!
//! The body is parsed as a browser parses it (html5ever), then written one node per line:
//! - an element as `<name attr="value" …>` with its attributes sorted by name, values exact;
//! - text with every run of HTML whitespace (space, tab, line feed, form feed, carriage return)
//!   collapsed to one space; a text node that is only whitespace is kept as one space, so "some
//!   whitespace between two tags" and "none" stay different. A non-breaking space, or any other
//!   character a browser renders, is text and is kept. Inside `pre`, `textarea`, `script` and
//!   `style`, where whitespace is content, nothing is collapsed;
//! - comments and the doctype as they are.
//!
//! Values that differ on every request, or by design, are masked:
//! - the CSRF token (`meta[name=csrf-token]`, `input[name=authenticity_token]`) -> `[csrf]`;
//! - the CSP nonce (`meta[name=csp-nonce]`, any `nonce` attribute) -> `[nonce]`;
//! - an asset fingerprint (`/assets/…-<8 to 64 hex>.<ext>` in any attribute) -> `-[digest]`;
//! - a signed stream name -> `[signed <the stream name inside>]`, so the name is compared and the
//!   signature, which each side makes with its own key, is not.
//!
//! Masking hides whether a token or a signature is genuine, and whether an asset exists.
//! `masked_values` hands them out so the harness can check that first, on each side, with that
//! side's own verifier.
//!
//! `location` does the same for a `Location` header: 2.x sends an absolute URL and this crate a
//! path, and they are equal only when they name the same page of this deployment.
use base64::{engine::general_purpose::STANDARD as B64, Engine};
use scraper::{Html, Node};

/// HTML's own whitespace only: U+00A0 and the other Unicode spaces are characters the reader sees.
fn collapse(text: &str) -> String {
    let mut out = String::new();
    for c in text.chars() {
        if matches!(c, ' ' | '\t' | '\n' | '\x0C' | '\r') {
            if !out.ends_with(' ') { out.push(' '); }
        } else {
            out.push(c);
        }
    }
    out
}

/// Elements whose text is kept exactly.
const VERBATIM: [&str; 4] = ["pre", "textarea", "script", "style"];

fn mask_digest(value: &str) -> String {
    let Some(at) = value.find("/assets/") else { return value.to_string() };
    let (path, query) = value[at..].split_once('?').map_or((&value[at..], ""), |(p, q)| (p, q));
    let Some((stem, extension)) = path.rsplit_once('.') else { return value.to_string() };
    match stem.rsplit_once('-') {
        Some((name, digest)) if (8..=64).contains(&digest.len()) && digest.bytes().all(|b| b.is_ascii_hexdigit()) => {
            format!("{}{name}-[digest].{extension}{}{query}", &value[..at], if query.is_empty() { "" } else { "?" })
        }
        _ => value.to_string(),
    }
}

fn signed_name(value: &str) -> String {
    let name = value.split_once("--")
        .and_then(|(data, _)| B64.decode(data).ok())
        .and_then(|json| serde_json::from_slice::<serde_json::Value>(&json).ok())
        .and_then(|v| v.as_str().map(str::to_string));
    format!("[signed {}]", name.unwrap_or_else(|| format!("UNREADABLE {value}")))
}

fn attribute(element: &scraper::node::Element, name: &str, value: &str) -> String {
    let is = |attr: &str, expected: &str| element.attr(attr) == Some(expected);
    match (element.name(), name) {
        ("meta", "content") if is("name", "csrf-token") => "[csrf]".into(),
        ("input", "value") if is("name", "authenticity_token") => "[csrf]".into(),
        ("meta", "content") if is("name", "csp-nonce") => "[nonce]".into(),
        (_, "nonce") => "[nonce]".into(),
        ("turbo-cable-stream-source", "signed-stream-name") => signed_name(value),
        // D-ACCENT-NAME: 2.x's button--sky is this build's button--accent (the colour is the scheme's accent, not blue).
        (_, "class") => mask_digest(&value.replace("button--sky", "button--accent")),
        _ => mask_digest(value),
    }
}

/// D-FLASH-TOASTS: a flash message is a toast whose ring is its timer and its spinner (flash_stack_controller.js), sent away
/// by its timer, a drag or Escape: 2.x's close button on a flash message and its syncing loader are not drawn, and their
/// stack's and messages' controllers are this build's (`flash-stack`) or gone (`removals`). Taken out of both sides, with
/// the whitespace before them, so the messages still compare line for line.
fn flash_toast_extra(node: ego_tree::NodeRef<'_, Node>) -> bool {
    let class = |n: ego_tree::NodeRef<'_, Node>, name: &str| n.value().as_element().is_some_and(|e| e.has_class(name, scraper::CaseSensitivity::CaseSensitive));
    let within = |name: &str| node.parent().is_some_and(|p| class(p, name));
    (class(node, "loader--syncing") && within("salert")) || (class(node, "modal__close") && within("flash__message"))
}

fn walk(node: ego_tree::NodeRef<'_, Node>, depth: usize, lines: &mut Vec<String>) {
    let indent = "  ".repeat(depth);
    match node.value() {
        Node::Doctype(doctype) => lines.push(format!("{indent}<!DOCTYPE {}>", doctype.name())),
        Node::Comment(comment) => lines.push(format!("{indent}<!--{}-->", &**comment)),
        // D-NO-MENU-LOGO: the whitespace after 2.x's sidebar logo goes with it, so the tiles compare line for line.
        Node::Text(text) if text.trim().is_empty() && node.prev_sibling().and_then(|n| n.value().as_element()).is_some_and(|e| e.has_class("menu__section--logo", scraper::CaseSensitivity::CaseSensitive)) => {}
        Node::Text(text) if text.trim().is_empty() && node.next_sibling().is_some_and(flash_toast_extra) => {}
        Node::Element(_) if flash_toast_extra(node) => {}
        // D-SCREEN-SAVER: the space before its Settings row.
        Node::Text(text) if text.trim().is_empty() && node.next_sibling().and_then(|n| n.value().as_element()).is_some_and(|e| e.attr("id") == Some("update_screen_saver_form")) => {}
        Node::Text(text) => {
            let verbatim = node.ancestors().any(|a| a.value().as_element().is_some_and(|e| VERBATIM.contains(&e.name())));
            let shown = if verbatim { text.to_string() } else { collapse(text) };
            if !shown.is_empty() { lines.push(format!("{indent}{shown:?}")); }
        }
        // Named divergences D-SCHEME-SWITCH (the Settings menu's colour scheme row), D-MODE-SWITCH (its System/Light/Dark row), D-SCREEN-SAVER (its screen saver row) and D-PIXEL-SCENES (the empty states'
        // pixel scenes on the bots, tracker and rules pages): this build's own elements, 2.x has neither. Each is written with no whitespace around it,
        // so the rest of the page still compares line for line.
        Node::Element(element) if element.attr("data-scheme-switch").is_some() || element.attr("data-mode-switch").is_some() || element.attr("data-screen-saver-switch").is_some() || element.attr("data-pixel-scene").is_some() => {}
        // D-SCREEN-SAVER: its row in Settings → Account → Preferences (and the space before it); 2.x had none.
        Node::Element(element) if element.name() == "turbo-frame" && element.attr("id") == Some("update_screen_saver_form") => {}
        // D-TRACKER-EMPTY-IMPORT: the empty tracker's import beside Connect (D-IMPORT-DETECT: a file dropped on the window;
        // asserted present by tracker_index's grid and tests/account_door.rs); 2.x offered Connect only. Written with no
        // whitespace of its own.
        Node::Element(element) if element.name() == "form" && element.attr("data-empty-import").is_some() && element.attr("action").is_some_and(|h| h.ends_with("/tracker/import")) => {}
        // D-NO-MENU-LOGO: the sidebar has no logo above its tiles; 2.x drew one.
        Node::Element(element) if element.has_class("menu__section--logo", scraper::CaseSensitivity::CaseSensitive) => {}
        // D-VERSION-LINK: the Settings sheet's version links to the source repository; 2.x shows the bare text, so the link
        // is unwrapped and its text compares as before.
        Node::Element(element) if element.attr("data-version-link").is_some() => {
            for child in node.children() { walk(child, depth, lines); }
        }
        Node::Element(element) => {
            // D-LIQUIDATION-ONE-LINE: the bot--selling controller on the columns wrapper, each Sell link's target and its asset
            // id; 2.x has none of them.
            let sell = element.attr("data-bot--selling-target") == Some("sell");
            let mut attributes: Vec<(&str, String)> = element.attrs()
                .filter(|(name, value)| {
                    let ours = (sell && matches!(*name, "data-bot--selling-target" | "data-asset")) || (*name == "data-controller" && *value == "bot--selling")
                        // D-FLASH-TOASTS: 2.x's controller on a message, this build's on the stack; nowhere else.
                        || (*name == "data-controller" && ((*value == "removals" && element.has_class("flash__message", scraper::CaseSensitivity::CaseSensitive))
                            || (*value == "flash-stack" && element.has_class("flash-stack", scraper::CaseSensitivity::CaseSensitive))));

                    !ours
                })
                .map(|(name, value)| (name, attribute(element, name, value))).collect();
            attributes.sort();
            let attributes: String = attributes.iter().map(|(name, value)| format!(" {name}={value:?}")).collect();
            lines.push(format!("{indent}<{}{attributes}>", element.name()));
            for child in node.children() { walk(child, depth + 1, lines); }
            lines.push(format!("{indent}</{}>", element.name()));
        }
        _ => for child in node.children() { walk(child, depth, lines); },
    }
}

/// D-FLASH-TOASTS for the suites that compare bytes: 2.x's flash markup as this build writes it, without the close button,
/// the syncing loader and the `removals` controller (`flash_toast_extra` says why), each with the whitespace after it. Given
/// either side, it also takes out this build's `flash-stack` controller.
#[allow(dead_code)]
pub fn flash_toasts_as_rust(v2: &str) -> String {
    let v2 = &sync_status_as_v2(v2);
    let close = regex::Regex::new(r#"(?s)\n([ ]*)<button[^>]*class="modal__close" data-action="removals#remove">.*?</button>\s*"#).unwrap();
    let loader = regex::Regex::new(r#"\n([ ]*)<div class="loader--syncing"></div>\s*"#).unwrap();
    let v2 = v2.replace(" data-controller=\"removals\" role=\"alert\"", " role=\"alert\"").replace("class=\"flash-stack\" data-controller=\"flash-stack\"", "class=\"flash-stack\"");
    // D-SYNC-DONE-TOAST: the import's toast carries the message it turns into (the recordings are English).
    let importing = regex::Regex::new(r#"(<div id="sync-progress" class="flash__message salert salert--syncing")(>\s*(?:<div class="loader--syncing"></div>\s*)?Importing data from ([^<]*?)…)"#).unwrap();
    let v2 = importing.replace_all(&v2, r#"$1 data-done="Imported data from $3."$2"#);
    loader.replace_all(&close.replace_all(&v2, "\n$1"), "\n$1").into_owned()
}

/// D-KNOWN-PRICE-READ-ONLY: a row the app prices by itself shows its price read-only, no longer as the placeholder of a box
/// to type over: 2.x's cell as this build writes it, the same figure (every digit) and unit, its source's tooltip without
/// the sentence that said to type over it. A typed price over one the app has or awaits (`clear_only`: the rows the
/// fixture pins so, each of which must be a typed price on the page) is shown read-only with a Clear button; any other
/// typed price keeps its box, with this build's tooltip (no "ours" to go back to). Only those cells change.
#[allow(dead_code)]
pub fn known_price_as_rust(v2: &str, clear_only: &[i64]) -> String {
    use deltabadger::web::i18n;
    let cell = regex::Regex::new(r#"(<td class="tracker-row__price tracker-row__price--(ours|stated)">\n)      <form data-controller="form--submit" action="(/(?:([a-z]{2})/)?tracker/transactions/(\d+)/price)" accept-charset="UTF-8" method="post"><input type="hidden" name="_method" value="patch" /><input type="hidden" name="authenticity_token" value="([^"]*)" />\n        ([^\n]*)\n        <input type="number" name="price" id="price"( value="([^"]*)")? step="any" min="0" placeholder="([^"]*)" title="([^"]*)" (class="tracker-row__price__input" data-action="change-&gt;form--submit#submit" />\n        ([^\n]*)\n</form>  </td>)"#).unwrap();
    let mut found = vec![];
    let out = cell.replace_all(v2, |m: &regex::Captures| {
        let (open, source, path, locale, id, token, before, title, rest) = (&m[1], &m[2], &m[3], m.get(4).map_or("en", |l| l.as_str()), &m[5], &m[6], &m[7], &m[11], &m[12]);
        let after = if m[13].is_empty() { String::new() } else { format!(" {}", &m[13]) };
        let shown = |title: &str, value: &str| format!("      <span class=\"tracker-row__price__known\" title=\"{title}\">{before}{value}{after}</span>\n");
        if source == "ours" {
            let title = title.split_once(". ").map_or(title.to_string(), |(first, _)| format!("{first}."));
            // Our price as the table shows money (grouped, to the cent from one unit, 8 places below), not 2.x's every digit.
            let value = deltabadger::web::tracker::row::amount_as(&deltabadger::figures::dec::Dec::parse(&m[10]).unwrap(), false).unwrap();
            return format!("{open}{}  </td>", shown(&title, &value));
        }
        let id: i64 = id.parse().unwrap();
        if clear_only.contains(&id) {
            found.push(id);
            format!("{open}{}      <form class=\"tracker-row__price__clear\" action=\"{path}\" accept-charset=\"UTF-8\" method=\"post\"><input type=\"hidden\" name=\"_method\" value=\"patch\" /><input type=\"hidden\" name=\"authenticity_token\" value=\"{token}\" /><input type=\"hidden\" name=\"price\" value=\"\" /><button type=\"submit\" class=\"rbutton rbutton--small\">{}</button></form>\n  </td>",
                shown(&i18n::t(locale, "tracker.price_source.stated_known", &[]), &m[9]), i18n::t(locale, "tracker.price_clear", &[]))
        } else {
            m[0].replace(&format!(" title=\"{title}\" {rest}"), &format!(" title=\"{}\" {rest}", i18n::t(locale, "tracker.price_source.stated", &[])))
        }
    }).into_owned();
    for id in clear_only { assert!(found.contains(id), "D-KNOWN-PRICE-READ-ONLY: row {id} is pinned clear-only but 2.x's page has no typed price on it"); }
    out
}

/// D-ROW-FORM-UNIT: a tracker row's forms carry the unit their figures are shown in (3.0); 2.x's have no such field.
#[allow(dead_code)]
pub fn row_unit_as_v2(body: &str) -> String {
    regex::Regex::new(r#"<input type="hidden" name="currency" value="[A-Z]{3}" />"#).unwrap().replace_all(body, "").into_owned()
}

/// D-BOTS-TABLE (3.0): the dashboard lists the bots as a table by default (each tile laid out as a row, with its tickers,
/// name and exchange as cells of their own and a head above), and the dot menu always offers "Grid mode", even with
/// nothing to merge or split. Taken out of this build's page; 2.x has none of it.
#[allow(dead_code)]
pub fn bots_table_as_v2(body: &str) -> String {
    if !body.contains("bots-table__head") { return body.to_string(); }
    let head = regex::Regex::new(r#"(?s)\s*<div class="bots-table__head" aria-hidden="true">.*?</div>"#).unwrap();
    let cells = regex::Regex::new(r#"(?s)\s*<div class="bot-tile__stack [^>]*>.*?</div>\s*<div class="bot-tile__name">.*?</div>\s*<div class="bot-tile__venue"[^>]*>.*?</div>"#).unwrap();
    let switch = regex::Regex::new(r#"(?s)\s*<label class="dropdown__item dropdown__item--switch" data-dropdown-keep-open>\s*<span>[^<]*</span>\s*<div class="toggle toggle--small">\s*<input type="checkbox" data-controller="bots-view".*?/>\s*<div class="toggle__style"></div>\s*</div>\s*</label>"#).unwrap();
    // A menu left with nothing in it (no merge, no split) is one 2.x does not draw.
    let empty = regex::Regex::new(r#"(?s)\s*<div data-controller="dropdown" data-action="click->dropdown#toggle"[^>]*>\s*<svg.*?</svg>\s*<div class="dropdown">\s*</div>\s*</div>"#).unwrap();
    let body = head.replace_all(body, "");
    let body = cells.replace_all(&body, "");
    let body = switch.replace_all(&body, "");
    let body = empty.replace_all(&body, "");
    body.replace(r#"<div class="itiles itiles--table""#, r#"<div class="itiles""#)
}

/// D-BOTS-TABLE's two figures in a bot's P/L fragment (Invested and Value, the table's; the tiles hide them).
#[allow(dead_code)]
pub fn bot_sums_as_v2(body: &str) -> String {
    let body = regex::Regex::new(r#"<span class="pnl-(?:invested|value)">.*?</span>\n?"#).unwrap().replace_all(body, "");
    regex::Regex::new(r#"(?s)<svg class="pnl-spark [^"]*".*?</svg>\n?"#).unwrap().replace_all(&body, "").into_owned()
}

pub fn normalize(body: &str) -> Vec<String> {
    let body = money_marker_as_v2(body);
    let body = lazy_orders_feed_as_v2(&sync_status_as_v2(&row_unit_as_v2(&bot_sums_as_v2(&bots_table_as_v2(&body)))));
    let body = login_icon_as_v2(&body);
    let body = add_assets_as_v2(&body);
    let mut lines = Vec::new();
    walk(Html::parse_document(&body).tree.root(), 0, &mut lines);
    lines
}

/// Named divergence D-CURRENCY-PULSE (3.0): an amount in the display currency is marked `data-money` (an attribute on a
/// tile's or the headline's amount, a `<span data-money>` around a tracker amount), which a currency switch pulses until
/// its new value lands. 2.x has no mark: taken out.
#[allow(dead_code)]
pub fn money_marker_as_v2(body: &str) -> String {
    let span = regex::Regex::new(r#"(?s)<span data-money>(.*?)</span>"#).unwrap();
    let body = body.replace("<span data-money=\"\">", "<span data-money>");
    span.replace_all(&body, "$1").replace(" data-money=\"\"", "").replace(" data-money>", ">").replace(" data-money ", " ")
        // D-CURRENCY-PULSE: the picker is driven by its own controller (currency_switch_controller.js), not 2.x's pair.
        .replace(r#"data-controller="currency-switch" data-action="segmented:change-&gt;currency-switch#pick""#,
                 r#"data-controller="form--segmented-field form--submit" data-action="segmented:change-&gt;form--segmented-field#set segmented:change-&gt;form--submit#submit""#)
        .replace(r#"data-currency-switch-target="field""#, r#"data-form--segmented-field-target="field""#)
}

/// Named divergence D-ADD-ASSETS (Jan, 12-01): a basket's "Add assets +" (one sheet for assets and indexes) stands where 2.x
/// had "+ Add asset", so the link is taken out of both pages; an asset row's lead (its smaller pill beside its logo, the
/// width an index row's stack takes) is drawn as 2.x's pill. And 2.x's `_index_sliders` wrote its hidden rows' style
/// escaped (`style=&quot;display: none;&quot;`, an attribute no browser reads); this build writes it as meant.
#[allow(dead_code)]
pub fn add_assets_as_v2(body: &str) -> String {
    let add = regex::Regex::new(r#"<a class="sbutton sbutton--link asset-allocation__add"[^>]*>[^<]*</a>"#).unwrap();
    let lead = regex::Regex::new(r#"<div class="asset-allocation__lead">\s*<div class="([^"]*) ticker--small"([^>]*)>([^<]*)</div>\s*(?:<img [^>]*>|<span class="asset-logo"[^>]*></span>)?\s*</div>"#).unwrap();
    let body = add.replace_all(body, "");
    let body = lead.replace_all(&body, r#"<div class="$1"$2>$3</div>"#);
    // The bot menu (D-INDEX-MENU): no Follow index (an index is added from "Add assets +") and no Custom allocation (an
    // index leaves by the row's ×); 2.x's are taken out of its menu.
    let picker = regex::Regex::new(r#"<a class="dropdown__item" data-turbo-frame="modal" href="[^"]*/index/new">[^<]*</a>"#).unwrap();
    let posted = regex::Regex::new(r#"(?s)<div data-controller="converting"[^>]*>.*?/custom_allocation">.*?</form>\s*</div>"#).unwrap();
    let body = picker.replace_all(&body, "");
    let body = posted.replace_all(&body, "");
    let body = picker_as_offer(&body);
    // An index's members are a list only (D-INDEX-MENU): 2.x's "Chart or list" toggle, its pie and the values that remembered
    // the choice are taken out of its page.
    let values = regex::Regex::new(r#"\s*data-index-allocation-(?:bot-id|other-label)-value="[^"]*""#).unwrap();
    let toggle = regex::Regex::new(r#"(?s)<button type="button" class="sbutton sbutton--link" data-action="index-allocation#toggle">.*?</button>"#).unwrap();
    let pie = regex::Regex::new(r#"(?s)<div class="index-pie" data-index-allocation-target="pie"[^>]*>.*?</div>"#).unwrap();
    let list = regex::Regex::new(r#"data-index-allocation-target="assets list" data-action="click-(?:>|&gt;)index-allocation#toggle""#).unwrap();
    let body = values.replace_all(&body, "");
    let body = toggle.replace_all(&body, "");
    let body = pie.replace_all(&body, "");
    let body = list.replace_all(&body, r#"data-index-allocation-target="assets""#);
    body.replace("style=&quot;display: none;&quot;", r#"style="display: none;""#)
}

/// D-INDEX-MENU's picker (Change the index, Follow index): the Index view's rows where 2.x drew its grid of tiles. A picker
/// page is compared by what it offers: where its picks post, the offered indexes in order, and the line saying there are none.
fn picker_as_offer(body: &str) -> String {
    if !body.contains("index-picker-layout") && !body.contains("<form class=\"index-rows") { return body.to_string(); }
    let action = regex::Regex::new(r#"<form class="(?:itiles|index-rows) selectable-options"[^>]*action="([^"]*)""#).unwrap();
    let id = regex::Regex::new(r#"data-index-category-id="([^"]*)""#).unwrap();
    let none = regex::Regex::new(r#"<p class="(?:text-center|index-rows__empty)">([^<]*)</p>"#).unwrap();
    let ids: Vec<&str> = id.captures_iter(body).map(|c| c.get(1).unwrap().as_str()).collect();
    // With nothing offered 2.x draws no form; this build an empty one.
    let action = action.captures(body).filter(|_| !ids.is_empty()).map_or("", |c| c.get(1).unwrap().as_str());
    let none = none.captures(body).map_or("", |c| c.get(1).unwrap().as_str().trim());
    format!("<p>index picker: {action} [{}] {none}</p>", ids.join(", "))
}

/// Named divergence D-SYNC-STATUS-STREAM (Jan, 11-29): every signed-in page follows the import toast's stream
/// (`user_<id>:sync_status`, web::sync_status), which 2.x has not; taken out, so the rest of the page is still compared.
#[allow(dead_code)]
pub fn sync_status_as_v2(body: &str) -> String {
    let source = regex::Regex::new(r#"<turbo-cable-stream-source channel="Turbo::StreamsChannel" signed-stream-name="([^"]*)"></turbo-cable-stream-source>"#).unwrap();
    source.replace_all(body, |c: &regex::Captures| if signed_name(&c[1]).ends_with(":sync_status]") { String::new() } else { c[0].to_string() }).into_owned()
}

/// Named divergence D-LAZY-ORDERS-FEED (Jan, 11-30): the bot page's `orders_pagination` frame and the feed's next-page
/// frame wait to be scrolled into view (`loading="lazy"`), where 2.x loads every page at once; taken out, so the rest is
/// still compared. 2.x never writes it, so its bodies pass through unchanged.
#[allow(dead_code)]
pub fn lazy_orders_feed_as_v2(body: &str) -> String {
    body.replace(r#"<turbo-frame id="orders_pagination" loading="lazy" src="#, r#"<turbo-frame id="orders_pagination" src="#)
}

/// Named divergence D-LOGIN-APP-ICON: the login page (and every other sign-in, sign-up, password, confirmation, two-factor
/// and setup page) shows the app's icon (the desktop intro's image) where 2.x draws the
/// signet; it is put back as the signet 2.x writes there, so the rest of the page is still compared. 2.x never writes
/// the icon, so its bodies pass through unchanged.
fn login_icon_as_v2(body: &str) -> std::borrow::Cow<'_, str> {
    const ICON: &str = "<img class=\"devise__icon\" src=\"";
    let Some(start) = body.find(ICON) else { return body.into() };
    let Some(end) = body[start..].find('>').map(|at| start + at + 1) else { return body.into() };
    format!("{}{}{}", &body[..start], include_str!("../../templates/svg/_40x30_logo.html").trim_end_matches('\n'), &body[end..]).into()
}

/// The `content` of the first `<meta name="NAME">`: how the tests read the nonce a page carries.
pub fn meta(body: &str, name: &str) -> Option<String> {
    let document = Html::parse_document(body);
    let selector = scraper::Selector::parse(&format!("meta[name=\"{name}\"]")).ok()?;
    document.select(&selector).next()?.value().attr("content").map(str::to_string)
}

/// Every value on the page that the masks above hide, unmasked, so a test can check each one is
/// genuine before it is masked.
pub struct Masked {
    pub tokens: Vec<String>,
    /// Signed stream names.
    pub streams: Vec<String>,
    /// Every `/assets/...` path any attribute refers to, without its query.
    pub assets: Vec<String>,
}

pub fn masked_values(body: &str) -> Masked {
    let document = Html::parse_document(body);
    let values = |css: &str, attribute: &str| -> Vec<String> {
        let selector = scraper::Selector::parse(css).expect("a valid selector");
        document.select(&selector).filter_map(|e| e.value().attr(attribute).map(str::to_string)).collect()
    };
    let mut tokens = values("meta[name=\"csrf-token\"]", "content");
    tokens.extend(values("input[name=\"authenticity_token\"]", "value"));
    let everything = scraper::Selector::parse("*").expect("a valid selector");
    let assets = document.select(&everything)
        .flat_map(|element| element.value().attrs().map(|(_, value)| value))
        .filter_map(|value| value.find("/assets/").map(|at| value[at..].split('?').next().unwrap_or_default().to_string()))
        .collect();
    Masked { tokens, streams: values("turbo-cable-stream-source", "signed-stream-name"), assets }
}

/// A `Location` as the comparison sees it. 2.x sends an absolute URL on its own origin and this
/// crate a path: the same page, written as its path. Anything else is marked and kept whole, so it
/// equals nothing local: another origin, and above all a value beginning with `//`, which a browser
/// reads as another host (`//bots` is the host `bots`, not the page `/bots`).
/// Only after that check are repeated slashes inside the path squeezed, as 2.x's router reads them.
pub fn location(value: &str) -> String {
    let path = match value.strip_prefix("http://localhost:3000") {
        Some(rest) if rest.is_empty() || rest.starts_with(['/', '?']) => rest, // an absolute URL on this origin
        None if value.starts_with('/') && !value.starts_with("//") => value,     // a path on this origin
        _ => return format!("[elsewhere] {value}"),
    };
    let (path, query) = path.split_once('?').map_or((path, None), |(path, query)| (path, Some(query)));
    let squeezed = deltabadger::web::normalize_path(&format!("/{path}"));
    query.map_or(squeezed.clone(), |query| format!("{squeezed}?{query}"))
}

/// Where two normalised pages first differ, with a few lines of context from each.
pub fn first_difference(v2: &[String], rust: &[String]) -> Option<String> {
    let at = v2.iter().zip(rust.iter()).position(|(a, b)| a != b).or((v2.len() != rust.len()).then_some(v2.len().min(rust.len())))?;
    let context = |lines: &[String]| lines[at.saturating_sub(3)..(at + 3).min(lines.len())].join("\n    ");
    Some(format!("line {at}\n  2.x:\n    {}\n  rust:\n    {}", context(v2), context(rust)))
}

/// D-A6-STALE: 2.x has no halt token. Validate the one extra hidden field against the actual
/// halt/intent/generation before removing it for whole-page parity; nothing else is normalized away.
pub fn without_rebalance_attestation(body:&str,c:&rusqlite::Connection)->String {
    let forms=regex::Regex::new(r#"(?s)<form[^>]*action="[^"]*/bots/(\d+)/rebalance_resolutions"[^>]*>.*?</form>"#).unwrap();
    let token=regex::Regex::new(r#"<input type="hidden" name="halt_token" value="([0-9a-f]{64})" autocomplete="off" />"#).unwrap();
    forms.replace_all(body,|cap:&regex::Captures<'_>| {
        let id:i64=cap[1].parse().unwrap();
        let bot=deltabadger::engine::model::load_bot(c,id).unwrap();
        let fields=token.captures_iter(&cap[0]).collect::<Vec<_>>();
        assert_eq!(fields.len(),1,"D-A6-STALE: exactly one attestation field per Resume");
        assert_eq!(&fields[0][1],deltabadger::engine::rebalance::resolution_token(&bot));
        token.replace(&cap[0],"").to_string()
    }).into_owned()
}
