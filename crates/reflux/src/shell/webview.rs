//! Embedded WebView for YouTube and `https://` iframe embeds (`wry`).
//!
//! One active embed plays at a time on the UI thread:
//! - Windows (Win32), macOS (AppKit), and Linux X11 use an inline child WebView positioned by
//!   `El::on_layout_tx` and hidden whenever clipped by the message-list viewport or occluded by
//!   an overlay/modal/popup.
//! - Linux Wayland (`RawWindowHandle::Wayland`, where `build_as_child` is unsupported) opens a
//!   dedicated GTK3/WebKitGTK player window pumped alongside Rune's poll loop.
//! - Falls back to `links::open` when headless, built without `webview`, or creation fails.

use std::cell::{Cell, RefCell};
#[cfg(feature = "webview")]
use std::time::Duration;

#[cfg(feature = "webview")]
use reflux_model::Snowflake;
use rune::Tx;

use super::ShellState;

/// Decision for a WebView navigation request.
#[cfg_attr(not(feature = "webview"), allow(dead_code))]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NavDecision {
    Allow,
    OpenExternal,
    Deny,
}

/// Decides whether a top-level WebView navigation to `target_url` should be allowed,
/// forwarded to the external browser, or denied outright.
#[cfg_attr(not(feature = "webview"), allow(dead_code))]
pub fn navigation_allowed(initial_embed_url: &str, target_url: &str) -> NavDecision {
    let Ok(target) = url::Url::parse(target_url.trim()) else {
        return NavDecision::Deny;
    };
    if target.scheme() != "https" || target.host_str().is_none_or(|h| h.is_empty()) {
        return NavDecision::Deny;
    }
    if let Ok(initial) = url::Url::parse(initial_embed_url.trim())
        && initial.scheme() == "https"
        && let (Some(init_host), Some(tgt_host)) = (initial.host_str(), target.host_str())
        && init_host.eq_ignore_ascii_case(tgt_host)
        && initial.port_or_known_default() == target.port_or_known_default()
        && initial.path() == target.path()
    {
        return NavDecision::Allow;
    }
    NavDecision::OpenExternal
}

/// Validates that `raw` is an `https://` URL with a non-empty host.
/// Rejects `http:`, `javascript:`, `file:`, `data:`, and malformed URLs.
pub fn is_allowed_url(raw: &str) -> bool {
    let Ok(u) = url::Url::parse(raw.trim()) else {
        return false;
    };
    u.scheme() == "https" && u.host_str().is_some_and(|h| !h.is_empty())
}

fn is_valid_youtube_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

/// Extracts a YouTube video ID from standard watch, short, shorts, live, or embed `https://` URLs.
pub fn youtube_id(raw: &str) -> Option<String> {
    let u = url::Url::parse(raw.trim()).ok()?;
    if u.scheme() != "https" {
        return None;
    }
    let host = u.host_str()?.to_ascii_lowercase();
    if host == "youtu.be" {
        let seg = u.path_segments()?.next()?;
        return is_valid_youtube_id(seg).then(|| seg.to_owned());
    }
    let is_yt = matches!(
        host.as_str(),
        "youtube.com" | "www.youtube.com" | "m.youtube.com" | "music.youtube.com" | "youtube-nocookie.com" | "www.youtube-nocookie.com"
    );
    if !is_yt {
        return None;
    }
    let segs: Vec<&str> = u.path_segments()?.filter(|s| !s.is_empty()).collect();
    if segs.first().copied() == Some("watch") {
        let v = u.query_pairs().find(|(k, _)| k == "v").map(|(_, v)| v.into_owned())?;
        return is_valid_youtube_id(&v).then_some(v);
    }
    if segs.len() >= 2 && matches!(segs[0], "embed" | "shorts" | "live" | "v") {
        let id = segs[1];
        return is_valid_youtube_id(id).then(|| id.to_owned());
    }
    None
}

/// Normalizes any supported YouTube `https://` URL to a clean embed URL with autoplay.
pub fn normalize_youtube_url(raw: &str) -> Option<String> {
    let id = youtube_id(raw)?;
    Some(format!("https://www.youtube.com/embed/{id}?autoplay=1"))
}

/// Resolves an embed's video/page URLs into `(target_url, is_youtube)`.
/// Strictly enforces `https://` only.
pub fn resolve_embed_url(video_url: &str, page_url: Option<&str>) -> Option<(String, bool)> {
    if let Some(yt) = normalize_youtube_url(video_url).or_else(|| page_url.and_then(normalize_youtube_url)) {
        return Some((yt, true));
    }
    is_allowed_url(video_url).then(|| (video_url.trim().to_owned(), false))
}

/// Converts a Rune zoomed-point rect `[x, y, w, h]` into unzoomed logical window coordinates.
pub fn zoomed_rect_to_logical(rect: [f32; 4], zoom: f32) -> [f64; 4] {
    let z = if zoom.is_finite() && zoom > 0.0 { zoom as f64 } else { 1.0 };
    [
        (rect[0] as f64 * z).max(0.0),
        (rect[1] as f64 * z).max(0.0),
        (rect[2] as f64 * z).max(1.0),
        (rect[3] as f64 * z).max(1.0),
    ]
}

/// Converts a Rune zoomed-point rect `[x, y, w, h]` into physical pixel coordinates.
#[allow(dead_code)]
pub fn zoomed_rect_to_physical(rect: [f32; 4], zoom: f32, scale: f64) -> [f64; 4] {
    let logical = zoomed_rect_to_logical(rect, zoom);
    let s = if scale.is_finite() && scale > 0.0 { scale } else { 1.0 };
    [logical[0] * s, logical[1] * s, logical[2] * s, logical[3] * s]
}

/// Returns `true` when the embed rect fits inside the chat message-list viewport rect.
#[cfg_attr(not(feature = "webview"), allow(dead_code))]
pub fn is_within_viewport(embed: [f32; 4], viewport: Option<[f32; 4]>) -> bool {
    if embed[2] <= 0.5 || embed[3] <= 0.5 {
        return false;
    }
    let Some(vp) = viewport else {
        return false;
    };
    if vp[2] <= 0.5 || vp[3] <= 0.5 {
        return false;
    }
    const TOL: f32 = 1.0;
    embed[0] >= vp[0] - TOL
        && embed[1] >= vp[1] - TOL
        && embed[0] + embed[2] <= vp[0] + vp[2] + TOL
        && embed[1] + embed[3] <= vp[1] + vp[3] + TOL
}

/// Returns `true` when any modal, lightbox, settings overlay, quick switcher, popup menu,
/// picker, or full-screen view is covering the chat area.
#[cfg_attr(not(feature = "webview"), allow(dead_code))]
pub fn is_obstructed(st: &ShellState) -> bool {
    crate::crash::shown().is_some()
        || (st.guild.is_none() && st.channel.is_none())
        || st.settings.is_some()
        || st.switcher.is_some()
        || st.media_ui.viewer.is_some()
        || st.media_ui.mature_details.is_some()
        || st.media_ui.link_warning.is_some()
        || st.media_ui.badge_list.is_some()
        || st.media_ui.confirm_delete.is_some()
        || st.media_ui.volume_pop.is_some()
        || st.popups.open.is_some()
        || st.expr.target.is_some()
        || st.expr.reactions.is_some()
        || st.expr.confirm_clear.is_some()
        || st.confirm_delete.is_some()
        || st.confirm_unpin.is_some()
        || st.confirm_leave.is_some()
        || st.confirm_trust_all
        || st.dialog.is_some()
        || st.notice.is_some()
        || st.upload_edit.is_some()
        || st.join_confirm.is_some()
        || st.debug.is_some()
        || st.devtools.confirm.is_some()
        || st.account.sudo.is_some()
        || st.account.profile_modal.is_some()
        || st.account.modal.is_some()
        || st.account_gate.claim.is_some()
        || st.account_gate.help.is_some()
        || st.account_gate.bar_confirm.is_some()
        || st.account_gate.recovery_kit
        || st.account_gate.offer
        || st.account_gate.bounced.is_some()
        || st.drop_hover
        || st.voice.stream_fullscreen
        || st.voice.modal.is_some()
        || (st.call.app_fullscreen && st.voice.call_view && st.voice.channel.is_some())
        || (st.voice.call_view && st.voice.channel.is_some_and(|(g, c)| g.is_some() || st.channel == Some(c)))
        || st.social.discovery
        || st.social.mass.is_some()
        || st.social.inbox_open
        || st.social.members.as_ref().is_some_and(|m| Some(m.guild) == st.guild)
        || st.nav.favorites
        || st.nav.crop.is_some()
        || st.nav.timezone
        || st.nav.add_favorite.is_some()
        || st.nav.folder.is_some()
        || st.nav.confirm_purge.is_some()
}

thread_local! {
    static VIEWPORT: Cell<Option<[f32; 4]>> = const { Cell::new(None) };
    static CHAT_RENDERED: Cell<bool> = const { Cell::new(false) };
    static SEEN_ACTIVE: Cell<bool> = const { Cell::new(false) };
    #[cfg(feature = "webview")]
    static ACTIVE: RefCell<Option<Active>> = const { RefCell::new(None) };
    #[cfg(not(feature = "webview"))]
    static ACTIVE_STUB: RefCell<Option<String>> = const { RefCell::new(None) };
    #[cfg(all(feature = "webview", target_os = "linux"))]
    static GTK_INITIALIZED: Cell<bool> = const { Cell::new(false) };
}

#[cfg(feature = "webview")]
enum Backend {
    Child {
        webview: wry::WebView,
        visible: bool,
        last_bounds: Option<[f64; 4]>,
    },
    #[cfg(target_os = "linux")]
    WaylandWindow {
        window: gtk::Window,
        _webview: wry::WebView,
        closed_by_user: std::rc::Rc<Cell<bool>>,
    },
}

#[cfg(feature = "webview")]
struct Active {
    key: String,
    channel: Option<Snowflake>,
    embed_rect: Option<[f32; 4]>,
    obstructed: bool,
    backend: Backend,
}

#[cfg(all(feature = "webview", target_os = "linux"))]
fn ensure_gtk_init() -> Result<(), String> {
    GTK_INITIALIZED.with(|done| {
        if done.get() {
            return Ok(());
        }
        gtk::init().map_err(|e| format!("gtk::init: {e}"))?;
        done.set(true);
        Ok(())
    })
}

#[cfg(feature = "webview")]
fn logical_to_wry_rect(b: [f64; 4]) -> wry::Rect {
    wry::Rect {
        position: wry::dpi::Position::Logical(wry::dpi::LogicalPosition::new(b[0], b[1])),
        size: wry::dpi::Size::Logical(wry::dpi::LogicalSize::new(b[2], b[3])),
    }
}

#[cfg(feature = "webview")]
fn open_external_async(url: String) {
    if !is_allowed_url(&url) {
        return;
    }
    crate::app::update_tx(move |s, tx| {
        crate::shell::links::open(&mut s.app.shell, &url, tx);
    });
}

#[cfg(feature = "webview")]
fn build_webview_attrs<'a>(url: &str, is_youtube: bool) -> wry::WebViewBuilder<'a> {
    let initial_url = url.to_owned();
    let mut builder = wry::WebViewBuilder::new()
        .with_url(url)
        .with_autoplay(true)
        .with_incognito(true)
        .with_devtools(cfg!(debug_assertions))
        .with_navigation_handler(move |nav_url| match navigation_allowed(&initial_url, &nav_url) {
            NavDecision::Allow => true,
            NavDecision::OpenExternal => {
                open_external_async(nav_url);
                false
            }
            NavDecision::Deny => false,
        })
        .with_new_window_req_handler(|req_url, _features| {
            open_external_async(req_url);
            wry::NewWindowResponse::Deny
        });
    if is_youtube {
        let mut headers = wry::http::HeaderMap::new();
        headers.insert(
            wry::http::header::REFERER,
            wry::http::HeaderValue::from_static("https://www.youtube.com/"),
        );
        builder = builder.with_headers(headers);
    }
    builder
}

#[cfg(all(feature = "webview", target_os = "linux"))]
fn open_wayland_window(url: &str, is_youtube: bool, title: Option<&str>, size: (f32, f32)) -> Result<Backend, String> {
    use gtk::prelude::*;
    use std::rc::Rc;
    use wry::WebViewBuilderExtUnix;

    ensure_gtk_init()?;
    let w = (size.0.max(640.0)).round() as i32;
    let aspect = if size.0 > 0.0 { size.1 / size.0 } else { 9.0 / 16.0 };
    let h = ((w as f32) * aspect).max(360.0).round() as i32;

    let window = gtk::Window::new(gtk::WindowType::Toplevel);
    window.set_title(title.filter(|t| !t.is_empty()).unwrap_or("Fluxer Media"));
    window.set_default_size(w, h);

    let vbox = gtk::Box::new(gtk::Orientation::Vertical, 0);
    window.add(&vbox);
    window.show_all();

    let closed_by_user = Rc::new(Cell::new(false));
    let flag = Rc::clone(&closed_by_user);
    window.connect_delete_event(move |_, _| {
        flag.set(true);
        gtk::glib::Propagation::Stop
    });

    let webview = build_webview_attrs(url, is_youtube)
        .build_gtk(&vbox)
        .map_err(|e| e.to_string())?;

    Ok(Backend::WaylandWindow {
        window,
        _webview: webview,
        closed_by_user,
    })
}

#[cfg(feature = "webview")]
fn open_backend(url: &str, is_youtube: bool, title: Option<&str>, size: (f32, f32)) -> Result<Backend, String> {
    let Some(handle) = crate::desktop::window::handle() else {
        return Err("window handle unavailable".into());
    };
    handle.with_raw_handle(|raw| {
        #[cfg(target_os = "linux")]
        {
            use rune::raw_window_handle::RawWindowHandle;
            match raw.as_raw() {
                RawWindowHandle::Wayland(_) => return open_wayland_window(url, is_youtube, title, size),
                RawWindowHandle::Xlib(_) | RawWindowHandle::Xcb(_) => {
                    ensure_gtk_init()?;
                }
                _ => return Err("unsupported Linux window handle".into()),
            }
        }
        #[cfg(not(target_os = "linux"))]
        let _ = (title, size);

        let initial = logical_to_wry_rect([0.0, 0.0, size.0.max(1.0) as f64, size.1.max(1.0) as f64]);
        let webview = build_webview_attrs(url, is_youtube)
            .with_bounds(initial)
            .with_visible(false)
            .build_as_child(&raw)
            .map_err(|e| e.to_string())?;
        Ok(Backend::Child {
            webview,
            visible: false,
            last_bounds: None,
        })
    })?
}

/// Opens the WebView for `key`, or falls back to `links::open` when headless, disabled, or on error.
pub fn open_or_fallback(
    st: &mut ShellState,
    key: String,
    embed_url: String,
    open_url: String,
    title: Option<String>,
    size: (f32, f32),
    tx: &mut Tx,
) {
    if rune::is_headless() {
        super::links::open(st, &open_url, tx);
        return;
    }
    #[cfg(not(feature = "webview"))]
    {
        let _ = (key, embed_url, title, size);
        super::links::open(st, &open_url, tx);
    }
    #[cfg(feature = "webview")]
    {
        let Some((resolved, is_yt)) = resolve_embed_url(&embed_url, Some(&open_url)) else {
            super::links::open(st, &open_url, tx);
            return;
        };
        close();
        match open_backend(&resolved, is_yt, title.as_deref(), size) {
            Ok(backend) => {
                ACTIVE.with(|slot| {
                    *slot.borrow_mut() = Some(Active {
                        key,
                        channel: st.channel,
                        embed_rect: None,
                        obstructed: is_obstructed(st),
                        backend,
                    });
                });
                SEEN_ACTIVE.with(|s| s.set(true));
                tx.wake_after(Duration::from_millis(16));
            }
            Err(e) => {
                eprintln!("reflux: webview fallback: {e}");
                super::links::open(st, &open_url, tx);
            }
        }
    }
}

/// Closes any active WebView (inline child or Wayland pop-out window).
pub fn close() {
    #[cfg(feature = "webview")]
    ACTIVE.with(|slot| {
        if let Some(active) = slot.borrow_mut().take() {
            #[cfg(target_os = "linux")]
            if let Backend::WaylandWindow { window, .. } = active.backend {
                use gtk::prelude::*;
                // SAFETY: called on the UI thread; we own this top-level GTK window.
                unsafe { window.destroy(); }
            }
            #[cfg(not(target_os = "linux"))]
            let _ = active;
        }
    });
    #[cfg(not(feature = "webview"))]
    ACTIVE_STUB.with(|slot| {
        slot.borrow_mut().take();
    });
}

/// `App::on_display_close`: tears down any active WebView and clears the window handle.
pub fn teardown() {
    close();
    #[cfg(all(feature = "webview", target_os = "linux"))]
    if GTK_INITIALIZED.with(|done| done.get()) {
        while gtk::events_pending() {
            gtk::main_iteration_do(false);
        }
    }
    crate::desktop::window::clear_handle();
}

/// Focuses the Wayland pop-out player window if active.
pub fn focus() {
    #[cfg(all(feature = "webview", target_os = "linux"))]
    ACTIVE.with(|slot| {
        if let Some(Active { backend: Backend::WaylandWindow { window, .. }, .. }) = &*slot.borrow() {
            use gtk::prelude::*;
            window.present();
        }
    });
}

/// Returns `true` if `key` is the currently active WebView embed.
pub fn is_active(key: &str) -> bool {
    #[cfg(feature = "webview")]
    {
        ACTIVE.with(|slot| slot.borrow().as_ref().is_some_and(|a| a.key == key))
    }
    #[cfg(not(feature = "webview"))]
    {
        let _ = key;
        false
    }
}

/// Returns `true` if `key` is active in a Wayland pop-out GTK window (rather than inline child).
pub fn is_popout(key: &str) -> bool {
    #[cfg(all(feature = "webview", target_os = "linux"))]
    {
        ACTIVE.with(|slot| {
            slot.borrow().as_ref().is_some_and(|a| {
                a.key == key && matches!(a.backend, Backend::WaylandWindow { .. })
            })
        })
    }
    #[cfg(not(all(feature = "webview", target_os = "linux")))]
    {
        let _ = key;
        false
    }
}

/// Marks that `chat::messages` rendered a frame, so virtualized-out embeds can be detected.
pub fn mark_chat_rendered() {
    CHAT_RENDERED.with(|c| c.set(true));
}

/// Marks `key` as rendered in the current chat view pass.
pub fn mark_seen(key: &str) {
    if is_active(key) {
        SEEN_ACTIVE.with(|s| s.set(true));
    }
}

/// Records the chat message-list viewport rect from `El::on_layout_any`.
pub fn set_viewport(rect: [f32; 4]) {
    VIEWPORT.with(|v| v.set(Some(rect)));
    #[cfg(feature = "webview")]
    ACTIVE.with(|slot| {
        if let Some(active) = &mut *slot.borrow_mut() {
            sync_child_geometry(active);
        }
    });
}

/// Updates the active child WebView bounds from `El::on_layout_any`.
pub fn update_bounds(key: &str, rect: [f32; 4], _tx: &mut Tx) {
    #[cfg(feature = "webview")]
    ACTIVE.with(|slot| {
        if let Some(active) = &mut *slot.borrow_mut()
            && active.key == key
        {
            active.embed_rect = Some(rect);
            sync_child_geometry(active);
        }
    });
    #[cfg(not(feature = "webview"))]
    let _ = (key, rect);
}

#[cfg(feature = "webview")]
fn sync_child_geometry(active: &mut Active) {
    #[cfg_attr(not(target_os = "linux"), allow(irrefutable_let_patterns))]
    let Backend::Child { webview, visible, last_bounds } = &mut active.backend else {
        return;
    };
    let should_show = !active.obstructed
        && active.embed_rect.is_some_and(|r| is_within_viewport(r, VIEWPORT.with(|v| v.get())));
    if should_show && let Some(rect) = active.embed_rect {
        let logical = zoomed_rect_to_logical(rect, crate::desktop::window::zoom());
        if *last_bounds != Some(logical) {
            let _ = webview.set_bounds(logical_to_wry_rect(logical));
            *last_bounds = Some(logical);
        }
    }
    if *visible != should_show {
        let _ = webview.set_visible(should_show);
        *visible = should_show;
    }
}

/// Per-frame upkeep: pumps GTK events when active on Linux, updates z-order visibility,
/// and closes if scrolled out of the virtualized list or Wayland window was closed.
pub fn poll(st: &ShellState, tx: &mut Tx) -> bool {
    let chat_ran = CHAT_RENDERED.with(|c| c.replace(false));
    let seen = SEEN_ACTIVE.with(|s| s.replace(false));

    #[cfg(not(feature = "webview"))]
    {
        let _ = (st, tx, chat_ran, seen);
        false
    }
    #[cfg(feature = "webview")]
    {
        #[cfg(target_os = "linux")]
        let has_gtk = ACTIVE.with(|slot| slot.borrow().is_some());
        #[cfg(target_os = "linux")]
        if has_gtk {
            while gtk::events_pending() {
                gtk::main_iteration_do(false);
            }
            tx.wake_after(Duration::from_millis(16));
        }
        #[cfg(not(target_os = "linux"))]
        let _ = tx;

        let mut close_now = false;
        let obstructed = is_obstructed(st);
        ACTIVE.with(|slot| {
            let mut guard = slot.borrow_mut();
            let Some(active) = guard.as_mut() else {
                return;
            };
            if active.channel != st.channel {
                close_now = true;
                return;
            }
            if chat_ran && !seen {
                close_now = true;
                return;
            }
            #[cfg(target_os = "linux")]
            if let Backend::WaylandWindow { closed_by_user, .. } = &active.backend
                && closed_by_user.get()
            {
                close_now = true;
                return;
            }
            if active.obstructed != obstructed {
                active.obstructed = obstructed;
                sync_child_geometry(active);
            }
        });
        if close_now {
            close();
            return true;
        }
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn https_scheme_allowlist_rejects_unsafe_schemes() {
        assert!(is_allowed_url("https://www.youtube.com/embed/dQw4w9WgXcQ"));
        assert!(is_allowed_url("https://player.vimeo.com/video/123456"));
        assert!(!is_allowed_url("http://www.youtube.com/watch?v=dQw4w9WgXcQ"));
        assert!(!is_allowed_url("javascript:alert(1)"));
        assert!(!is_allowed_url("file:///etc/passwd"));
        assert!(!is_allowed_url("data:text/html,<script>alert(1)</script>"));
        assert!(!is_allowed_url("not a url"));
        assert!(!is_allowed_url("https://"));
    }

    #[test]
    fn youtube_url_variants_normalize() {
        let expected = Some("https://www.youtube.com/embed/dQw4w9WgXcQ?autoplay=1".to_string());
        assert_eq!(normalize_youtube_url("https://www.youtube.com/watch?v=dQw4w9WgXcQ"), expected);
        assert_eq!(normalize_youtube_url("https://youtube.com/watch?v=dQw4w9WgXcQ&t=42s"), expected);
        assert_eq!(normalize_youtube_url("https://m.youtube.com/watch?v=dQw4w9WgXcQ"), expected);
        assert_eq!(normalize_youtube_url("https://youtu.be/dQw4w9WgXcQ?t=10"), expected);
        assert_eq!(normalize_youtube_url("https://www.youtube.com/shorts/dQw4w9WgXcQ"), expected);
        assert_eq!(normalize_youtube_url("https://www.youtube.com/live/dQw4w9WgXcQ"), expected);
        assert_eq!(normalize_youtube_url("https://www.youtube.com/embed/dQw4w9WgXcQ?si=abc"), expected);
        assert_eq!(normalize_youtube_url("https://www.youtube-nocookie.com/embed/dQw4w9WgXcQ"), expected);
        assert_eq!(normalize_youtube_url("http://www.youtube.com/watch?v=dQw4w9WgXcQ"), None);
        assert_eq!(normalize_youtube_url("https://www.youtube.com/watch?v=../bad"), None);
        assert_eq!(normalize_youtube_url("https://example.com/watch?v=dQw4w9WgXcQ"), None);
    }

    #[test]
    fn resolve_embed_url_prefers_youtube_and_allows_https_iframes() {
        assert_eq!(
            resolve_embed_url("https://www.youtube.com/embed/abc_123-XYZ", Some("https://www.youtube.com/watch?v=abc_123-XYZ")),
            Some(("https://www.youtube.com/embed/abc_123-XYZ?autoplay=1".into(), true))
        );
        assert_eq!(
            resolve_embed_url("https://player.vimeo.com/video/76979871", Some("https://vimeo.com/76979871")),
            Some(("https://player.vimeo.com/video/76979871".into(), false))
        );
        assert_eq!(resolve_embed_url("javascript:alert(1)", None), None);
        assert_eq!(resolve_embed_url("http://player.vimeo.com/video/1", None), None);
    }

    #[test]
    fn viewport_clipping_detects_in_bounds_and_clipped() {
        let vp = Some([100.0, 50.0, 600.0, 500.0]);
        assert!(is_within_viewport([120.0, 80.0, 400.0, 225.0], vp));
        // Clipped by header (top edge)
        assert!(!is_within_viewport([120.0, 40.0, 400.0, 225.0], vp));
        // Clipped by composer (bottom edge)
        assert!(!is_within_viewport([120.0, 400.0, 400.0, 225.0], vp));
        // Clipped horizontally
        assert!(!is_within_viewport([90.0, 80.0, 400.0, 225.0], vp));
        assert!(!is_within_viewport([350.0, 80.0, 400.0, 225.0], vp));
        // Missing viewport or zero size
        assert!(!is_within_viewport([120.0, 80.0, 400.0, 225.0], None));
        assert!(!is_within_viewport([120.0, 80.0, 0.0, 225.0], vp));
    }

    #[test]
    fn zoom_and_scale_coordinate_conversion() {
        assert_eq!(zoomed_rect_to_logical([100.0, 200.0, 400.0, 225.0], 1.5), [150.0, 300.0, 600.0, 337.5]);
        assert_eq!(zoomed_rect_to_physical([100.0, 200.0, 400.0, 225.0], 1.5, 2.0), [300.0, 600.0, 1200.0, 675.0]);
        assert_eq!(zoomed_rect_to_logical([10.0, 20.0, 0.0, 0.0], f32::NAN), [10.0, 20.0, 1.0, 1.0]);
    }

    #[test]
    fn navigation_handler_blocks_external_and_unsafe_urls() {
        let initial = "https://www.youtube.com/embed/dQw4w9WgXcQ?autoplay=1";
        assert_eq!(navigation_allowed(initial, initial), NavDecision::Allow);
        assert_eq!(
            navigation_allowed(initial, "https://WWW.YOUTUBE.COM/embed/dQw4w9WgXcQ?autoplay=1&enablejsapi=1"),
            NavDecision::Allow
        );
        assert_eq!(
            navigation_allowed(initial, "https://www.youtube.com/watch?v=dQw4w9WgXcQ"),
            NavDecision::OpenExternal
        );
        assert_eq!(
            navigation_allowed(initial, "https://example.com/some-page"),
            NavDecision::OpenExternal
        );
        assert_eq!(navigation_allowed(initial, "javascript:alert(1)"), NavDecision::Deny);
        assert_eq!(navigation_allowed(initial, "file:///etc/passwd"), NavDecision::Deny);
        assert_eq!(navigation_allowed(initial, "data:text/html,<script>alert(1)</script>"), NavDecision::Deny);
        assert_eq!(navigation_allowed(initial, "blob:https://www.youtube.com/123"), NavDecision::Deny);
        assert_eq!(navigation_allowed(initial, "http://www.youtube.com/watch?v=dQw4w9WgXcQ"), NavDecision::Deny);
        assert_eq!(navigation_allowed(initial, "not a url"), NavDecision::Deny);
    }
}
