// A release build on Windows is a GUI app: no console window behind it.
#![cfg_attr(all(windows, not(debug_assertions)), windows_subsystem = "windows")]

mod app;
mod audio_share;
mod compose;
mod crash;
mod desktop;
mod file_picker;
mod guild;
mod camera;
mod gst;
#[cfg(windows)]
mod mf;
mod handoff;
mod i18n;
mod keybinds;
mod look;
mod icons;
mod login;
mod media;
mod nav;
mod passkey;
mod popout;
mod quick_css;
mod quick_css_syntax;
mod restrict;
mod session;
mod settings;
mod shell;
mod synced;
mod social;
mod theme;
#[allow(dead_code, unused_imports)] // the kit exposes variants the screens don't use yet
mod ui;
mod voice_input;

use rune::{AppSpec, Cx, El};

#[derive(Default)]
struct State {
    login: login::Login,
    app: app::App,
    desktop: desktop::Desktop,
    /// Dev-only component gallery (`--gallery`).
    gallery: Option<ui::gallery::Gallery>,
    /// Dev-only shell over a fixture store (`--shell-demo`).
    shell_demo: Option<shell::demo::Demo>,
}

fn init() -> State {
    // Headless snapshots stay English unless asked (`REFLUX_LOCALE=ko`); `app::boot` picks the
    // saved or system language in a real run.
    if let Ok(l) = std::env::var("REFLUX_LOCALE") {
        i18n::set_locale(&l);
    }
    // Headless zoom checks (`REFLUX_ZOOM=1.5`); a real run takes the saved zoom in `app::boot`.
    if let Some(z) = std::env::var("REFLUX_ZOOM").ok().and_then(|z| z.parse().ok()) {
        desktop::window::set_zoom(z);
    }
    let gallery = rune::extra_args().iter().any(|a| a == "--gallery").then(ui::gallery::Gallery::screen);
    let shell_demo = rune::extra_args().iter().any(|a| a == "--shell-demo").then(shell::demo::Demo::new);
    State { gallery, shell_demo, ..State::default() }
}

fn view(s: &State, cx: &mut Cx<State>) -> El {
    // Popups left by a view that bailed (a crash) don't belong to this frame.
    ui::reset_late();
    let scale = cx.env().scale;
    s.app.shell.media.set_scale(scale);
    if let Some(d) = &s.shell_demo {
        d.shell.media.set_scale(scale);
    }
    let sh = s.shell_demo.as_ref().map_or(&s.app.shell, |d| &d.shell);
    let (a, b) = sh.composer.range();
    compose::CARET.set(if sh.composer.focused && a != b {
        let rects = cx.field_selection_rects("composer");
        if rects.is_empty() {
            cx.caret("composer")
        } else {
            let x0 = rects.iter().map(|r| r[0]).fold(f32::INFINITY, f32::min);
            let y0 = rects.iter().map(|r| r[1]).fold(f32::INFINITY, f32::min);
            let x1 = rects.iter().map(|r| r[0] + r[2]).fold(f32::NEG_INFINITY, f32::max);
            let y1 = rects.iter().map(|r| r[1] + r[3]).fold(f32::NEG_INFINITY, f32::max);
            Some([x0, y0, (x1 - x0).max(1.0), (y1 - y0).max(1.0)])
        }
    } else {
        None
    });
    quick_css_syntax::CARET.set(if sh.form.text.get("quick-css").is_some_and(|e| e.focused) { cx.caret("quick-css") } else { None });
    let content = crash::shown().is_none().then(|| {
        crash::guard(|| match (&s.gallery, &s.shell_demo) {
            (Some(g), _) => ui::gallery::view(g, cx),
            (_, Some(d)) => shell::demo::view(d),
            _ => app::view(s, cx),
        })
    });
    let content = match content.flatten() {
        Some(c) => c,
        None => {
            let look = &s.app.saved.desktop.look;
            let p = theme::custom::effective(look.theme(&s.app.store.settings.theme), cx.system_dark(), look.saturation, &look.theme_css());
            crash::view(&crash::shown().unwrap_or_default(), s.desktop.update.as_ref(), &p)
        }
    };
    let dark = cx.system_dark();
    let look = &s.app.saved.desktop.look;
    let content = match desktop::window::titlebar(cx, || theme::custom::effective(look.theme(&s.app.store.settings.theme), dark, look.saturation, &look.theme_css())) {
        Some(band) => rune::col().w_full().h_full().child(band).child(rune::col().w_full().grow(1.0).child(content)),
        None => content,
    };
    desktop::window::root(cx, content)
}

fn main() {
    // `--import-fluxer-session`: copy the official desktop app's session into ours and exit.
    if std::env::args().any(|a| a == "--import-fluxer-session") {
        let db = session::fluxer_desktop_db().expect("config dir");
        match session::import_fluxer_desktop(&db) {
            Ok(s) => {
                session::save(&s);
                println!("Imported the Fluxer desktop session for {}.", s.instance);
            }
            Err(e) => {
                eprintln!("reflux: {e}");
                std::process::exit(1);
            }
        }
        return;
    }
    // Windows and Linux: one process (`requestSingleInstanceLock`); a later launch hands its link
    // to it (`on_open_url`) or reopens it (`on_reopen`), then returns here.
    let windowed = !rune::is_headless() && !rune::extra_args().iter().any(|a| a == "--gallery" || a == "--shell-demo");
    if windowed && app::live::scene().is_none() && !rune::single_instance("app.fluxer.reflux") {
        return;
    }
    // `app.setAppUserModelId`: toasts post under this app's name and icon, not PowerShell's.
    #[cfg(windows)]
    if windowed {
        let mut id = rune_notify::Identity::new(desktop::notify::APP_USER_MODEL_ID, "Fluxer");
        if let Some(icon) = desktop::app_icon() {
            id = id.icon(icon);
        }
        if let Err(e) = rune_notify::register(&id) {
            eprintln!("reflux: notification identity: {e}");
        }
    }
    // The window and taskbar take the exe's icon (`build.rs`); MSVC builds only carry it.
    #[cfg(all(windows, target_env = "msvc"))]
    rune::set_app_icon_resource(1);
    if !rune::is_headless() {
        crash::install();
        // Starts GStreamer's init in the background, ready by the time a view asks.
        gst::available();
    }
    // The remembered size, and a launch at login with "Start minimized" stays in the tray.
    let prefs = if rune::is_headless() { desktop::Prefs::default() } else { session::load().desktop };
    let app = rune::App::new(AppSpec {
        fonts: theme::app_fonts(),
        families: theme::FAMILIES,
        scenes: ui::gallery::SCENES,
        poll: Some(|s: &mut State, _, tx| {
            if crash::shown().is_some() {
                crash::poll(s);
                return false;
            }
            crash::guard(|| match &mut s.shell_demo {
                Some(d) => {
                    let older = d.serve_older(tx);
                    let resized = d.shell.desktop.width != s.desktop.size[0];
                    d.shell.desktop.width = s.desktop.size[0];
                    shell::poll_shell(&d.store, &mut d.shell, tx) || resized || older
                }
                None => app::poll(s, tx),
            })
            .unwrap_or(true)
        }),
        on_key: Some(keybinds::on_key),
        setup: Some(|s, waker| {
            ui::gallery::setup(s, waker.clone());
            s.app.shell.default_avatars = shell::load_default_avatars(waker.clone());
            let live = app::live::scene().is_some();
            s.app.shell.media.setup(waker.clone(), live.then_some(app::live::fetch_image as media::Fixture));
            shell::demo::setup(s, waker);
            app::live::wait(s);
        }),
        ..AppSpec::new("Fluxer", desktop::window::initial_size(&prefs, (1280.0, 800.0)), init, view)
    })
    .keep_running()
    .modifier_keys()
    .on_close(desktop::on_close)
    .on_quit(desktop::on_quit)
    // Fluxer's own titlebar on Windows and macOS (`useNativeTitleBar` off); Linux keeps its frame.
    .titlebar(rune::Titlebar::new(desktop::window::TITLEBAR))
    // Windows, Linux and macOS hand us `fluxer://` links; Fluxer's `second-instance` focuses first.
    .on_open_url(|s, url, _| {
        app::show_window();
        desktop::open_link(s, url)
    })
    .on_reopen(desktop::on_reopen)
    .on_visibility(|_, shown, _| app::set_window_shown(shown))
    .on_focus(|s, focused, _| {
        s.desktop.focused = focused;
        s.app.shell.desktop.unfocused = !focused;
    })
    .on_window(desktop::window::on_window)
    .on_placement(desktop::window::on_placement)
    .wheel_glide(prefs.look.smooth_scrolling)
    .on_display_close(shell::webview::teardown);
    let mut app = if prefs.remember_window && !rune::is_headless() {
        if let Some(pl) = prefs.placement.filter(|p| p.is_valid()) {
            app.window_placement(pl.into())
        } else {
            app
        }
    } else {
        app
    };
    app = desktop::menu::install(app);
    quick_css::register(&mut app);
    if desktop::autostart::start_hidden(&prefs) && !rune::is_headless() {
        app = app.windowless();
    }
    // Headless snapshots stay offline and show the logged-out screens, unless `--live`.
    if app::live::scene().is_some() {
        reflux_net::force_readonly();
        app::live::capture();
        app::start(app.handle());
    } else if windowed {
        desktop::start(&app.handle());
        app::start(app.handle());
    }
    app.run();
}
